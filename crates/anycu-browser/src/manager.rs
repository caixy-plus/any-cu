use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anycu_core::{
    ActionErrorCode, ActionReceipt, ActionRequest, BrowserTabAction, ChannelKind, MouseButton,
    ObservationMode, Point, Rect, TargetId, TargetLocator, TargetSummary, UiTree,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::actions::{
    dispatch_humanized_click, dispatch_insert_text, dispatch_key_sequence, dispatch_scroll,
    eval_in_isolated_world, focus_backend_node, handle_js_dialog, set_file_input_files,
};
use crate::discovery::{BrowserDiscovery, LaunchedBrowser, LaunchMode};
use crate::dom::{build_tree_from_ax_json, get_dom_box_rect};
use crate::transport::{BrowserError, CdpClient};

#[derive(Debug, Clone)]
pub struct BrowserSessionInfo {
    pub browser_id: String,
    pub mode: LaunchMode,
}

#[derive(Debug, Clone)]
pub struct BrowserObserveData {
    pub tree: Option<UiTree>,
    pub png_bytes: Option<Vec<u8>>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct TargetInfoRaw {
    #[serde(rename = "targetId")]
    target_id: String,
    #[serde(rename = "type")]
    target_type: String,
    title: String,
    url: String,
}

struct ConnectedBrowser {
    browser_id: String,
    mode: LaunchMode,
    client: Arc<CdpClient>,
    _child: Option<tokio::process::Child>,
    tab_sessions: HashMap<String, String>,
}

pub struct BrowserManager {
    browsers: Mutex<Vec<ConnectedBrowser>>,
    connecting: Mutex<()>,
    failed_ws_backoff: Mutex<HashMap<String, Instant>>,
}

impl Default for BrowserManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserManager {
    pub fn new() -> Self {
        Self {
            browsers: Mutex::new(Vec::new()),
            connecting: Mutex::new(()),
            failed_ws_backoff: Mutex::new(HashMap::new()),
        }
    }

    async fn prune_dead(&self) {
        let mut guard = self.browsers.lock().await;
        guard.retain(|b| b.client.is_alive());
    }

    pub async fn connected_count(&self) -> usize {
        self.prune_dead().await;
        self.browsers.lock().await.len()
    }

    pub async fn connected_sessions(&self) -> Vec<BrowserSessionInfo> {
        self.prune_dead().await;
        self.browsers
            .lock()
            .await
            .iter()
            .map(|b| BrowserSessionInfo {
                browser_id: b.browser_id.clone(),
                mode: b.mode.clone(),
            })
            .collect()
    }

    pub async fn connect_native_chrome(&self) -> Result<BrowserSessionInfo, BrowserError> {
        let _connect_guard = self.connecting.lock().await;
        self.prune_dead().await;
        {
            let guard = self.browsers.lock().await;
            if let Some(existing) = guard
                .iter()
                .find(|b| b.mode == LaunchMode::NativeRealProfile)
                .or_else(|| guard.first())
            {
                return Ok(BrowserSessionInfo {
                    browser_id: existing.browser_id.clone(),
                    mode: existing.mode.clone(),
                });
            }
        }

        let ws = BrowserDiscovery::discover_native_devtools_ws()
            .ok_or_else(|| BrowserError::NotFound("native Chrome debugging port not active".into()))?;
        let client = CdpClient::connect_ws_with_timeout(&ws, Duration::from_secs(30)).await?;
        self.failed_ws_backoff.lock().await.remove(&ws);

        let info = BrowserSessionInfo {
            browser_id: "chrome-native".to_string(),
            mode: LaunchMode::NativeRealProfile,
        };
        let mut guard = self.browsers.lock().await;
        guard.push(ConnectedBrowser {
            browser_id: info.browser_id.clone(),
            mode: info.mode.clone(),
            client,
            _child: None,
            tab_sessions: HashMap::new(),
        });
        Ok(info)
    }

    pub async fn launch_stealth_zero_prompt(&self) -> Result<BrowserSessionInfo, BrowserError> {
        let _connect_guard = self.connecting.lock().await;
        self.prune_dead().await;
        {
            let guard = self.browsers.lock().await;
            if let Some(existing) = guard.iter().find(|b| b.mode == LaunchMode::StealthPipeProfile) {
                return Ok(BrowserSessionInfo {
                    browser_id: existing.browser_id.clone(),
                    mode: existing.mode.clone(),
                });
            }
        }

        let LaunchedBrowser {
            client,
            mode,
            child,
            profile_dir: _,
        } = BrowserDiscovery::launch_default_stealth().await?;
        let info = BrowserSessionInfo {
            browser_id: "chrome-stealth".to_string(),
            mode,
        };
        let mut guard = self.browsers.lock().await;
        guard.push(ConnectedBrowser {
            browser_id: info.browser_id.clone(),
            mode: info.mode.clone(),
            client,
            _child: child,
            tab_sessions: HashMap::new(),
        });
        Ok(info)
    }

    pub async fn ensure_connected(&self) -> Result<BrowserSessionInfo, BrowserError> {
        let _connect_guard = self.connecting.lock().await;
        self.prune_dead().await;
        {
            let guard = self.browsers.lock().await;
            if let Some(first) = guard.first() {
                return Ok(BrowserSessionInfo {
                    browser_id: first.browser_id.clone(),
                    mode: first.mode.clone(),
                });
            }
        }

        let prefer_stealth = std::env::var("ANYCU_BROWSER_MODE")
            .map(|v| v.eq_ignore_ascii_case("stealth"))
            .unwrap_or(false);

        let LaunchedBrowser {
            client,
            mode,
            child,
            profile_dir: _,
        } = if prefer_stealth {
            BrowserDiscovery::launch_default_stealth().await?
        } else {
            BrowserDiscovery::connect_or_launch_stealth().await?
        };

        self.failed_ws_backoff.lock().await.clear();

        let browser_id = match mode {
            LaunchMode::NativeRealProfile => "chrome-native".to_string(),
            LaunchMode::StealthPipeProfile => "chrome-stealth".to_string(),
        };

        let mut guard = self.browsers.lock().await;
        guard.push(ConnectedBrowser {
            browser_id: browser_id.clone(),
            mode: mode.clone(),
            client,
            _child: child,
            tab_sessions: HashMap::new(),
        });

        Ok(BrowserSessionInfo { browser_id, mode })
    }

    /// Returns currently connected browser count without triggering unsolicited Chrome debugging prompts.
    pub async fn try_discover_native_only(&self) -> Result<usize, BrowserError> {
        Ok(self.connected_count().await)
    }

    pub async fn list_tabs(&self) -> Vec<TargetSummary> {
        self.prune_dead().await;
        let clients: Vec<(String, Arc<CdpClient>)> = {
            let guard = self.browsers.lock().await;
            guard
                .iter()
                .map(|b| (b.browser_id.clone(), Arc::clone(&b.client)))
                .collect()
        };

        let mut out = Vec::new();
        for (browser_id, client) in clients {
            let Ok(Ok(res)) = tokio::time::timeout(
                Duration::from_secs(2),
                client.send("Target.getTargets", None, None),
            )
            .await
            else {
                continue;
            };
            let Some(infos) = res.get("targetInfos").and_then(|v| v.as_array()) else {
                continue;
            };
            for item in infos {
                if let Ok(info) = serde_json::from_value::<TargetInfoRaw>(item.clone())
                    && info.target_type == "page"
                {
                    out.push(TargetSummary {
                        target: TargetId::BrowserTab {
                            browser_id: browser_id.clone(),
                            tab_id: info.target_id,
                        },
                        label: browser_id.clone(),
                        title: info.title,
                        channel: ChannelKind::Dom,
                        url: Some(info.url),
                        bounds: None,
                        is_minimized: false,
                    });
                }
            }
        }
        out
    }

    async fn session_for_tab(
        &self,
        browser_id: &str,
        tab_id: &str,
    ) -> Result<(Arc<CdpClient>, String), BrowserError> {
        let mut guard = self.browsers.lock().await;
        let browser = guard
            .iter_mut()
            .find(|b| b.browser_id == browser_id)
            .ok_or_else(|| BrowserError::NotFound(format!("browser '{browser_id}' not connected")))?;

        if let Some(session) = browser.tab_sessions.get(tab_id) {
            return Ok((browser.client.clone(), session.clone()));
        }

        let res = browser
            .client
            .send(
                "Target.attachToTarget",
                Some(json!({ "targetId": tab_id, "flatten": true })),
                None,
            )
            .await?;
        let session_id = res
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BrowserError::InvalidResponse("missing sessionId".into()))?
            .to_string();

        // Enable only passive Page/DOM/Accessibility domains; never Runtime.enable or Console.enable.
        let _ = browser
            .client
            .send("Page.enable", None, Some(&session_id))
            .await;
        let _ = browser
            .client
            .send("DOM.enable", None, Some(&session_id))
            .await;
        let _ = browser
            .client
            .send("Accessibility.enable", None, Some(&session_id))
            .await;

        browser
            .tab_sessions
            .insert(tab_id.to_string(), session_id.clone());
        Ok((browser.client.clone(), session_id))
    }

    pub async fn observe_tab(
        &self,
        browser_id: &str,
        tab_id: &str,
        mode: ObservationMode,
    ) -> Result<BrowserObserveData, BrowserError> {
        let (client, session_id) = self.session_for_tab(browser_id, tab_id).await?;

        let tree = if matches!(mode, ObservationMode::Tree | ObservationMode::Full) {
            let meta = eval_in_isolated_world(
                &client,
                Some(&session_id),
                "({ title: document.title, url: location.href })",
            )
            .await
            .unwrap_or_else(|_| json!({ "title": "", "url": null }));
            let title = meta
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let url = meta
                .get("url")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);

            let ax = client
                .send("Accessibility.getFullAXTree", None, Some(&session_id))
                .await?;
            Some(build_tree_from_ax_json(title, url, ax)?)
        } else {
            None
        };

        let png_bytes = if matches!(mode, ObservationMode::Image | ObservationMode::Full) {
            let shot = client
                .send(
                    "Page.captureScreenshot",
                    Some(json!({ "format": "png" })),
                    Some(&session_id),
                )
                .await?;
            let b64 = shot
                .get("data")
                .and_then(|v| v.as_str())
                .ok_or_else(|| BrowserError::InvalidResponse("missing screenshot data".into()))?;
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| BrowserError::InvalidResponse(e.to_string()))?;
            Some(bytes)
        } else {
            None
        };

        Ok(BrowserObserveData {
            tree,
            png_bytes,
            width: None,
            height: None,
        })
    }

    pub async fn capture_tab_preview_jpeg(
        &self,
        browser_id: &str,
        tab_id: &str,
    ) -> Result<Vec<u8>, BrowserError> {
        let (client, session_id) = self.session_for_tab(browser_id, tab_id).await?;
        let shot = client
            .send(
                "Page.captureScreenshot",
                Some(json!({ "format": "jpeg", "quality": 50 })),
                Some(&session_id),
            )
            .await?;
        let b64 = shot
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BrowserError::InvalidResponse("missing screenshot data".into()))?;
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| BrowserError::InvalidResponse(e.to_string()))
    }

    pub async fn open_tab(&self, url: &str) -> Result<TargetId, BrowserError> {
        let info = self.ensure_connected().await?;
        let client = {
            let guard = self.browsers.lock().await;
            guard
                .iter()
                .find(|b| b.browser_id == info.browser_id)
                .map(|b| b.client.clone())
                .ok_or_else(|| BrowserError::NotFound("browser disappeared".into()))?
        };

        let created = client
            .send(
                "Target.createTarget",
                Some(json!({ "url": url, "background": true })),
                None,
            )
            .await?;
        let tab_id = created
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BrowserError::InvalidResponse("missing targetId".into()))?
            .to_string();

        Ok(TargetId::BrowserTab {
            browser_id: info.browser_id,
            tab_id,
        })
    }

    pub async fn execute_action(
        &self,
        req: &ActionRequest,
        resolved_backend_node_id: Option<i64>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        let start = Instant::now();
        let res: Result<Option<Value>, BrowserError> = async {
            match req {
                ActionRequest::Click {
                    target: TargetId::BrowserTab { browser_id, tab_id },
                    locator,
                    button,
                    count,
                    hold_ms,
                    ..
                } => {
                    let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                    let center = self
                        .resolve_point(
                            &client,
                            &session,
                            locator,
                            resolved_backend_node_id,
                            resolved_rect,
                        )
                        .await?;
                    dispatch_humanized_click(
                        &client,
                        Some(&session),
                        center.x,
                        center.y,
                        *button,
                        *count,
                        *hold_ms,
                    )
                    .await?;
                    Ok(None)
                }
                ActionRequest::TypeText {
                    target: TargetId::BrowserTab { browser_id, tab_id },
                    locator,
                    text,
                    clear,
                    submit,
                } => {
                    let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                    if let Some(node_id) = resolved_backend_node_id {
                        let _ = focus_backend_node(&client, Some(&session), node_id).await;
                    } else if let Some(loc) = locator {
                        let center = self
                            .resolve_point(&client, &session, loc, None, resolved_rect)
                            .await?;
                        dispatch_humanized_click(
                            &client,
                            Some(&session),
                            center.x,
                            center.y,
                            MouseButton::Left,
                            1,
                            30,
                        )
                        .await?;
                    }
                    if *clear {
                        let select_all = if cfg!(target_os = "macos") {
                            "cmd+a backspace"
                        } else {
                            "ctrl+a backspace"
                        };
                        dispatch_key_sequence(&client, Some(&session), select_all).await?;
                    }
                    dispatch_insert_text(&client, Some(&session), text).await?;
                    if *submit {
                        dispatch_key_sequence(&client, Some(&session), "Enter").await?;
                    }
                    Ok(None)
                }
                ActionRequest::SetValue {
                    target: TargetId::BrowserTab { browser_id, tab_id },
                    locator,
                    value,
                    autosubmit,
                } => {
                    let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                    if let Some(node_id) = resolved_backend_node_id {
                        focus_backend_node(&client, Some(&session), node_id).await?;
                    } else {
                        let center = self
                            .resolve_point(&client, &session, locator, None, resolved_rect)
                            .await?;
                        dispatch_humanized_click(
                            &client,
                            Some(&session),
                            center.x,
                            center.y,
                            MouseButton::Left,
                            1,
                            30,
                        )
                        .await?;
                    }
                    let select_all = if cfg!(target_os = "macos") {
                        "cmd+a backspace"
                    } else {
                        "ctrl+a backspace"
                    };
                    dispatch_key_sequence(&client, Some(&session), select_all).await?;
                    dispatch_insert_text(&client, Some(&session), value).await?;
                    if *autosubmit {
                        dispatch_key_sequence(&client, Some(&session), "Enter").await?;
                    }
                    Ok(None)
                }
                ActionRequest::Paste {
                    target: TargetId::BrowserTab { browser_id, tab_id },
                    text,
                    ..
                } => {
                    let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                    dispatch_insert_text(&client, Some(&session), text).await?;
                    Ok(None)
                }
                ActionRequest::PressKey {
                    target: TargetId::BrowserTab { browser_id, tab_id },
                    keys,
                } => {
                    let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                    dispatch_key_sequence(&client, Some(&session), keys).await?;
                    Ok(None)
                }
                ActionRequest::Scroll {
                    target: TargetId::BrowserTab { browser_id, tab_id },
                    locator,
                    page,
                    dx,
                    dy,
                } => {
                    let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                    let pt = if let Some(loc) = locator {
                        self.resolve_point(&client, &session, loc, resolved_backend_node_id, resolved_rect)
                            .await
                            .unwrap_or(Point { x: 200.0, y: 200.0 })
                    } else {
                        Point { x: 200.0, y: 200.0 }
                    };
                    let delta_y = dy.unwrap_or_else(|| -page.unwrap_or(-1.0) * 600.0);
                    let delta_x = dx.unwrap_or(0.0);
                    dispatch_scroll(&client, Some(&session), pt.x, pt.y, delta_x, delta_y).await?;
                    Ok(None)
                }
                ActionRequest::BrowserEval {
                    target: TargetId::BrowserTab { browser_id, tab_id },
                    code,
                } => {
                    let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                    let val = eval_in_isolated_world(&client, Some(&session), code).await?;
                    Ok(Some(val))
                }
                ActionRequest::BrowserTab { tab_action } => {
                    self.handle_tab_action(tab_action, resolved_backend_node_id).await
                }
                _ => Err(BrowserError::InvalidResponse(
                    "unsupported action or non-browser target".into(),
                )),
            }
        }
        .await;

        let elapsed = start.elapsed().as_millis() as u64;
        match res {
            Ok(data) => {
                let mut receipt = ActionReceipt::success(ChannelKind::Dom, elapsed, true);
                receipt.data = data;
                receipt
            }
            Err(BrowserError::StealthPolicyBlocked(m)) => ActionReceipt::failure(
                ChannelKind::Dom,
                elapsed,
                ActionErrorCode::StealthPolicyBlocked,
                format!("Stealth CDP policy blocked `{m}`"),
            ),
            Err(BrowserError::NotFound(m)) => ActionReceipt::failure(
                ChannelKind::Dom,
                elapsed,
                ActionErrorCode::TargetNotFound,
                m,
            ),
            Err(e) => ActionReceipt::failure(
                ChannelKind::Dom,
                elapsed,
                ActionErrorCode::InternalError,
                e.to_string(),
            ),
        }
    }

    async fn resolve_point(
        &self,
        client: &CdpClient,
        session: &str,
        locator: &TargetLocator,
        resolved_backend_node_id: Option<i64>,
        resolved_rect: Option<Rect>,
    ) -> Result<Point, BrowserError> {
        if let Some(rect) = resolved_rect {
            return Ok(rect.center());
        }
        if let Some(node_id) = resolved_backend_node_id {
            let rect = get_dom_box_rect(client, Some(session), node_id).await?;
            return Ok(rect.center());
        }
        match locator {
            TargetLocator::Coords { x, y, .. } => Ok(Point { x: *x, y: *y }),
            TargetLocator::Semantic { css: Some(sel), .. } => {
                let doc = client.send("DOM.getDocument", Some(json!({ "depth": 1 })), Some(session)).await?;
                let root_id = doc
                    .pointer("/root/nodeId")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| BrowserError::InvalidResponse("missing DOM root".into()))?;
                let queried = client
                    .send(
                        "DOM.querySelector",
                        Some(json!({ "nodeId": root_id, "selector": sel })),
                        Some(session),
                    )
                    .await?;
                let node_id = queried
                    .get("nodeId")
                    .and_then(|v| v.as_i64())
                    .filter(|id| *id > 0)
                    .ok_or_else(|| BrowserError::NotFound(format!("selector not found: {sel}")))?;
                let desc = client
                    .send("DOM.describeNode", Some(json!({ "nodeId": node_id })), Some(session))
                    .await?;
                let backend_id = desc
                    .pointer("/node/backendNodeId")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| BrowserError::InvalidResponse("missing backendNodeId".into()))?;
                let rect = get_dom_box_rect(client, Some(session), backend_id).await?;
                Ok(rect.center())
            }
            _ => Err(BrowserError::NotFound(
                "element ref or bounding box required for click".into(),
            )),
        }
    }

    async fn handle_tab_action(
        &self,
        tab_action: &BrowserTabAction,
        resolved_backend_node_id: Option<i64>,
    ) -> Result<Option<Value>, BrowserError> {
        match tab_action {
            BrowserTabAction::Open { url } => {
                let target = self.open_tab(url).await?;
                Ok(Some(serde_json::to_value(target).unwrap_or(Value::Null)))
            }
            BrowserTabAction::Attach { tab_id } => {
                let info = self.ensure_connected().await?;
                let _ = self.session_for_tab(&info.browser_id, tab_id).await?;
                Ok(Some(json!({ "attached": true, "tab_id": tab_id })))
            }
            BrowserTabAction::Goto {
                target: TargetId::BrowserTab { browser_id, tab_id },
                url,
            } => {
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                let res = client
                    .send("Page.navigate", Some(json!({ "url": url })), Some(&session))
                    .await?;
                Ok(Some(res))
            }
            BrowserTabAction::Back {
                target: TargetId::BrowserTab { browser_id, tab_id },
            } => {
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                eval_in_isolated_world(&client, Some(&session), "history.back()").await?;
                Ok(None)
            }
            BrowserTabAction::Forward {
                target: TargetId::BrowserTab { browser_id, tab_id },
            } => {
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                eval_in_isolated_world(&client, Some(&session), "history.forward()").await?;
                Ok(None)
            }
            BrowserTabAction::Reload {
                target: TargetId::BrowserTab { browser_id, tab_id },
            } => {
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                client.send("Page.reload", None, Some(&session)).await?;
                Ok(None)
            }
            BrowserTabAction::Close {
                target: TargetId::BrowserTab { browser_id, tab_id },
            } => {
                let mut guard = self.browsers.lock().await;
                let browser = guard
                    .iter_mut()
                    .find(|b| b.browser_id == *browser_id)
                    .ok_or_else(|| BrowserError::NotFound("browser not connected".into()))?;
                browser.tab_sessions.remove(tab_id);
                browser
                    .client
                    .send("Target.closeTarget", Some(json!({ "targetId": tab_id })), None)
                    .await?;
                Ok(None)
            }
            BrowserTabAction::HandleDialog {
                target: TargetId::BrowserTab { browser_id, tab_id },
                accept,
                prompt_text,
            } => {
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                handle_js_dialog(&client, Some(&session), *accept, prompt_text.as_deref()).await?;
                Ok(None)
            }
            BrowserTabAction::UploadFile {
                target: TargetId::BrowserTab { browser_id, tab_id },
                files,
                ..
            } => {
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                let node_id = resolved_backend_node_id.ok_or_else(|| {
                    BrowserError::NotFound("upload_file requires a grounded file input ref".into())
                })?;
                set_file_input_files(&client, Some(&session), node_id, files).await?;
                Ok(None)
            }
            BrowserTabAction::WaitFor {
                target: TargetId::BrowserTab { browser_id, tab_id },
                text,
                text_gone,
                selector,
                timeout_ms,
            } => {
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                let deadline =
                    Instant::now() + Duration::from_millis(timeout_ms.unwrap_or(10_000).min(45_000));
                loop {
                    let check_js = format!(
                        "(() => {{
                            const bodyText = document.body ? document.body.innerText : '';
                            const wantText = {want_text};
                            const goneText = {gone_text};
                            const sel = {sel};
                            if (wantText !== null && !bodyText.includes(wantText)) return false;
                            if (goneText !== null && bodyText.includes(goneText)) return false;
                            if (sel !== null && !document.querySelector(sel)) return false;
                            return true;
                        }})()",
                        want_text = serde_json::to_string(text).unwrap_or("null".into()),
                        gone_text = serde_json::to_string(text_gone).unwrap_or("null".into()),
                        sel = serde_json::to_string(selector).unwrap_or("null".into()),
                    );
                    if let Ok(Value::Bool(true)) =
                        eval_in_isolated_world(&client, Some(&session), &check_js).await
                    {
                        return Ok(Some(json!({ "ok": true, "timed_out": false })));
                    }
                    if Instant::now() >= deadline {
                        return Ok(Some(json!({ "ok": false, "timed_out": true })));
                    }
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
            _ => Err(BrowserError::InvalidResponse(
                "invalid browser target for tab action".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[tokio::test]
    async fn browser_manager_is_passive_when_idle_and_prunes_dead_connections() {
        let mgr = BrowserManager::new();
        assert_eq!(mgr.connected_count().await, 0);
        assert!(mgr.list_tabs().await.is_empty());
        assert_eq!(mgr.try_discover_native_only().await.unwrap(), 0);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = accept_async(stream).await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            drop(ws);
        });

        let client = CdpClient::connect_ws(&format!("ws://{addr}")).await.unwrap();
        assert!(client.is_alive());
        mgr.browsers.lock().await.push(ConnectedBrowser {
            browser_id: "chrome-native".into(),
            mode: LaunchMode::NativeRealProfile,
            client: Arc::clone(&client),
            _child: None,
            tab_sessions: HashMap::new(),
        });
        assert_eq!(mgr.connected_count().await, 1);

        let _ = server.await;
        for _ in 0..20 {
            if !client.is_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!client.is_alive());
        assert_eq!(mgr.connected_count().await, 0);
    }
}
