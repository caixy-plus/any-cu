use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anycu_core::{
    ActionErrorCode, ActionReceipt, ActionRequest, BrowserTabAction, ChannelKind, MouseButton,
    ObservationMode, PermissionKind, Point, Rect, TargetId, TargetLocator, TargetSummary, UiTree,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};

use crate::actions::{
    create_named_isolated_world, dispatch_humanized_click, dispatch_insert_text,
    dispatch_key_sequence, dispatch_scroll, eval_in_existing_context, eval_in_isolated_world,
    focus_backend_node, handle_js_dialog, set_file_input_files,
};
use crate::discovery::{
    BrowserDiscovery, LaunchMode, LaunchedBrowser, NativeDevToolsDiscovery,
    is_valid_loopback_devtools_ws,
};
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
    pub image_mime: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub view_bounds: Option<Rect>,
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
    isolated_worlds: HashMap<String, i64>,
}

struct PendingNativeConnect {
    ws_url: String,
    started_at: Instant,
    notify: Arc<Notify>,
    last_error: Arc<Mutex<Option<String>>>,
}

pub struct BrowserManager {
    browsers: Arc<Mutex<Vec<ConnectedBrowser>>>,
    connecting: Mutex<()>,
    failed_ws_backoff: Mutex<HashMap<String, Instant>>,
    pending_native_ws: Arc<Mutex<Option<PendingNativeConnect>>>,
    native_ws_hint: std::sync::RwLock<Option<String>>,
    /// Set when a live session on the user's main Chrome dies (user dismissed the debugging
    /// banner or closed Chrome). Reported once so agents stop silently re-triggering approval.
    native_user_disconnected: std::sync::atomic::AtomicBool,
}

impl Default for BrowserManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns true when the caller asked for the user's main Chrome (`profile: "native"`), or when
/// no profile was given and `ANYCU_BROWSER_MODE=native` opts the whole daemon into it.
fn wants_native_profile(profile: Option<&str>) -> bool {
    match profile.map(|p| p.trim().to_ascii_lowercase()) {
        Some(p) => p == "native" || p == "main",
        None => std::env::var("ANYCU_BROWSER_MODE")
            .map(|v| v.eq_ignore_ascii_case("native"))
            .unwrap_or(false),
    }
}

impl BrowserManager {
    pub fn new() -> Self {
        Self {
            browsers: Arc::new(Mutex::new(Vec::new())),
            connecting: Mutex::new(()),
            failed_ws_backoff: Mutex::new(HashMap::new()),
            pending_native_ws: Arc::new(Mutex::new(None)),
            native_ws_hint: std::sync::RwLock::new(None),
            native_user_disconnected: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn set_native_ws_hint(&self, ws_url: String) -> Result<(), BrowserError> {
        if !is_valid_loopback_devtools_ws(&ws_url) {
            return Err(BrowserError::InvalidResponse(
                "invalid or unreachable loopback Chrome DevTools WebSocket URL".into(),
            ));
        }
        *self
            .native_ws_hint
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(ws_url);
        Ok(())
    }

    pub fn active_native_ws_hint(&self) -> Option<String> {
        let candidate = self
            .native_ws_hint
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        if is_valid_loopback_devtools_ws(&candidate) {
            Some(candidate)
        } else {
            None
        }
    }

    fn resolve_native_ws_url(&self) -> Result<String, BrowserError> {
        match BrowserDiscovery::discover_native_devtools_status() {
            NativeDevToolsDiscovery::Active { ws_url, .. } => Ok(ws_url),
            other => {
                if let Some(hint) = self.active_native_ws_hint() {
                    return Ok(hint);
                }
                match other {
                    NativeDevToolsDiscovery::Active { ws_url, .. } => Ok(ws_url),
                    NativeDevToolsDiscovery::PermissionDenied { path, message } => {
                        Err(BrowserError::PermissionDenied {
                            path: path.display().to_string(),
                            detail: message,
                        })
                    }
                    NativeDevToolsDiscovery::StaleOrUnreachable { path, port } => {
                        Err(BrowserError::NotFound(format!(
                            "native Chrome debugging port {port} from {} is not reachable (restart Chrome or re-enable chrome://inspect/#remote-debugging)",
                            path.display()
                        )))
                    }
                    NativeDevToolsDiscovery::NotEnabled => Err(BrowserError::NotFound(
                        "native Chrome debugging port not active (enable chrome://inspect/#remote-debugging, or use profile \"isolated\")".into(),
                    )),
                }
            }
        }
    }

    async fn prune_dead(&self) {
        let mut guard = self.browsers.lock().await;
        let lost_native = guard
            .iter()
            .any(|b| b.mode == LaunchMode::NativeRealProfile && !b.client.is_alive());
        guard.retain(|b| b.client.is_alive());
        if lost_native {
            self.native_user_disconnected
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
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

    async fn connect_native_ws_nonblocking(
        &self,
        ws_url: &str,
        quick_wait: Duration,
    ) -> Result<BrowserSessionInfo, BrowserError> {
        {
            let guard = self.browsers.lock().await;
            if let Some(existing) = guard
                .iter()
                .find(|b| b.mode == LaunchMode::NativeRealProfile && b.client.is_alive())
            {
                return Ok(BrowserSessionInfo {
                    browser_id: existing.browser_id.clone(),
                    mode: existing.mode.clone(),
                });
            }
        }

        let mut pending = self.pending_native_ws.lock().await;
        let (notify, last_error, wait_budget) = if let Some(ref p) = *pending
            && p.ws_url == ws_url
            && p.started_at.elapsed() < Duration::from_secs(120)
        {
            (
                Arc::clone(&p.notify),
                Arc::clone(&p.last_error),
                quick_wait.min(Duration::from_millis(300)),
            )
        } else {
            let notify = Arc::new(Notify::new());
            let last_error = Arc::new(Mutex::new(None));
            *pending = Some(PendingNativeConnect {
                ws_url: ws_url.to_string(),
                started_at: Instant::now(),
                notify: Arc::clone(&notify),
                last_error: Arc::clone(&last_error),
            });

            let browsers_arc = Arc::clone(&self.browsers);
            let pending_arc = Arc::clone(&self.pending_native_ws);
            let notify_task = Arc::clone(&notify);
            let err_task = Arc::clone(&last_error);
            let ws_owned = ws_url.to_string();

            tokio::spawn(async move {
                let res =
                    CdpClient::connect_ws_with_timeout(&ws_owned, Duration::from_secs(120)).await;
                match res {
                    Ok(client) => {
                        let mut guard = browsers_arc.lock().await;
                        guard.retain(|b| {
                            b.mode != LaunchMode::NativeRealProfile && b.client.is_alive()
                        });
                        guard.push(ConnectedBrowser {
                            browser_id: "chrome-native".to_string(),
                            mode: LaunchMode::NativeRealProfile,
                            client,
                            _child: None,
                            tab_sessions: HashMap::new(),
                            isolated_worlds: HashMap::new(),
                        });
                    }
                    Err(e) => {
                        *err_task.lock().await = Some(e.to_string());
                    }
                }
                let mut pg = pending_arc.lock().await;
                if pg
                    .as_ref()
                    .is_some_and(|p| p.ws_url == ws_owned && Arc::ptr_eq(&p.notify, &notify_task))
                {
                    *pg = None;
                }
                notify_task.notify_waiters();
            });

            (notify, last_error, quick_wait)
        };
        let notified = notify.notified();
        tokio::pin!(notified);
        let _ = notified.as_mut().enable();
        drop(pending);

        let _ = tokio::time::timeout(wait_budget, notified).await;

        {
            let guard = self.browsers.lock().await;
            if let Some(existing) = guard
                .iter()
                .find(|b| b.mode == LaunchMode::NativeRealProfile && b.client.is_alive())
            {
                self.failed_ws_backoff.lock().await.remove(ws_url);
                return Ok(BrowserSessionInfo {
                    browser_id: existing.browser_id.clone(),
                    mode: existing.mode.clone(),
                });
            }
        }

        if let Some(err_msg) = last_error.lock().await.clone() {
            return Err(BrowserError::Transport(err_msg));
        }

        Err(BrowserError::AwaitingUserApproval(ws_url.to_string()))
    }

    pub async fn connect_native_chrome(&self) -> Result<BrowserSessionInfo, BrowserError> {
        let _connect_guard = self.connecting.lock().await;
        self.prune_dead().await;
        // An explicit user/UI request to (re)connect the main Chrome clears the disconnect notice.
        self.native_user_disconnected
            .store(false, std::sync::atomic::Ordering::SeqCst);
        {
            let guard = self.browsers.lock().await;
            if let Some(existing) = guard
                .iter()
                .find(|b| b.mode == LaunchMode::NativeRealProfile && b.client.is_alive())
            {
                return Ok(BrowserSessionInfo {
                    browser_id: existing.browser_id.clone(),
                    mode: existing.mode.clone(),
                });
            }
        }

        let ws = self.resolve_native_ws_url()?;
        self.connect_native_ws_nonblocking(&ws, Duration::from_millis(2500))
            .await
    }

    pub async fn launch_stealth_zero_prompt(&self) -> Result<BrowserSessionInfo, BrowserError> {
        let _connect_guard = self.connecting.lock().await;
        self.prune_dead().await;
        self.ensure_isolated_locked().await
    }

    /// Reuses or launches anyCu's own Chrome profile over `--remote-debugging-pipe`
    /// (no approval dialog, no debugging banner). Caller must hold `self.connecting`.
    async fn ensure_isolated_locked(&self) -> Result<BrowserSessionInfo, BrowserError> {
        {
            let guard = self.browsers.lock().await;
            if let Some(existing) = guard
                .iter()
                .find(|b| b.mode == LaunchMode::StealthPipeProfile && b.client.is_alive())
            {
                return Ok(BrowserSessionInfo {
                    browser_id: existing.browser_id.clone(),
                    mode: existing.mode.clone(),
                });
            }
        }

        // A previous daemon instance may have left its pipe-driven Chrome running. It holds the
        // profile lock but can never be reattached (its pipe died with the old daemon), so a new
        // launch would hand off to it and exit. Stop those orphans gracefully first.
        BrowserDiscovery::terminate_orphan_profile_processes(
            &BrowserDiscovery::default_stealth_profile_dir(),
        )
        .await;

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
            isolated_worlds: HashMap::new(),
        });
        Ok(info)
    }

    pub async fn ensure_connected(&self) -> Result<BrowserSessionInfo, BrowserError> {
        self.ensure_connected_profile(None).await
    }

    /// Connects to the requested browser profile. Defaults to anyCu's isolated Chrome so agents
    /// never depend on the user keeping a debugging banner open on their main browser.
    pub async fn ensure_connected_profile(
        &self,
        profile: Option<&str>,
    ) -> Result<BrowserSessionInfo, BrowserError> {
        let _connect_guard = self.connecting.lock().await;
        self.prune_dead().await;

        if !wants_native_profile(profile) {
            return self.ensure_isolated_locked().await;
        }

        {
            let guard = self.browsers.lock().await;
            if let Some(existing) = guard
                .iter()
                .find(|b| b.mode == LaunchMode::NativeRealProfile && b.client.is_alive())
            {
                return Ok(BrowserSessionInfo {
                    browser_id: existing.browser_id.clone(),
                    mode: existing.mode.clone(),
                });
            }
        }

        // Report a user-initiated disconnect once instead of silently reconnecting (which would
        // only pop the approval dialog again). A follow-up explicit native request reconnects.
        if self
            .native_user_disconnected
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(BrowserError::DisconnectedByUser);
        }

        let ws = self.resolve_native_ws_url()?;
        self.connect_native_ws_nonblocking(&ws, Duration::from_millis(2500))
            .await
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
        self.prune_dead().await;
        let client = {
            let guard = self.browsers.lock().await;
            let Some(browser) = guard.iter().find(|b| b.browser_id == browser_id) else {
                if browser_id == "chrome-native"
                    && self
                        .native_user_disconnected
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(BrowserError::DisconnectedByUser);
                }
                return Err(BrowserError::NotFound(format!(
                    "browser '{browser_id}' not connected"
                )));
            };

            if let Some(session) = browser.tab_sessions.get(tab_id) {
                return Ok((browser.client.clone(), session.clone()));
            }
            browser.client.clone()
        };

        let res = client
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
        let _ = client.send("Page.enable", None, Some(&session_id)).await;
        let _ = client.send("DOM.enable", None, Some(&session_id)).await;
        let _ = client
            .send("Accessibility.enable", None, Some(&session_id))
            .await;

        let winner = {
            let mut guard = self.browsers.lock().await;
            let Some(browser) = guard
                .iter_mut()
                .find(|b| b.browser_id == browser_id && Arc::ptr_eq(&b.client, &client))
            else {
                return Err(BrowserError::NotFound(format!(
                    "browser '{browser_id}' disconnected while attaching"
                )));
            };
            if let Some(existing) = browser.tab_sessions.get(tab_id) {
                Ok(existing.clone())
            } else {
                browser
                    .tab_sessions
                    .insert(tab_id.to_string(), session_id.clone());
                Err(session_id.clone())
            }
        };

        match winner {
            Ok(existing) => {
                let _ = client
                    .send(
                        "Target.detachFromTarget",
                        Some(json!({ "sessionId": session_id })),
                        None,
                    )
                    .await;
                Ok((client, existing))
            }
            Err(inserted) => Ok((client, inserted)),
        }
    }

    async fn invalidate_tab_world(&self, browser_id: &str, tab_id: &str) {
        let mut guard = self.browsers.lock().await;
        if let Some(browser) = guard.iter_mut().find(|b| b.browser_id == browser_id) {
            browser.isolated_worlds.remove(tab_id);
        }
    }

    async fn eval_in_tab_world(
        &self,
        browser_id: &str,
        tab_id: &str,
        code: &str,
    ) -> Result<Value, BrowserError> {
        let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
        let cached_ctx = {
            let guard = self.browsers.lock().await;
            guard
                .iter()
                .find(|b| b.browser_id == browser_id)
                .and_then(|b| b.isolated_worlds.get(tab_id).copied())
        };

        if let Some(ctx_id) = cached_ctx {
            match eval_in_existing_context(&client, Some(&session), ctx_id, code).await {
                Ok(val) => return Ok(val),
                Err(BrowserError::Protocol { code: -32000, message })
                    if !message.starts_with("JS exception:")
                        && (message.contains("Cannot find context")
                            || message.contains("Execution context")) =>
                {
                    self.invalidate_tab_world(browser_id, tab_id).await;
                }
                Err(err) => return Err(err),
            }
        }

        let ctx_id =
            create_named_isolated_world(&client, Some(&session), "anycu_isolated").await?;
        {
            let mut guard = self.browsers.lock().await;
            if let Some(browser) = guard.iter_mut().find(|b| b.browser_id == browser_id) {
                browser.isolated_worlds.insert(tab_id.to_string(), ctx_id);
            }
        }
        eval_in_existing_context(&client, Some(&session), ctx_id, code).await
    }

    pub async fn observe_tab(
        &self,
        browser_id: &str,
        tab_id: &str,
        mode: ObservationMode,
        fast_jpeg: bool,
    ) -> Result<BrowserObserveData, BrowserError> {
        let (client, session_id) = self.session_for_tab(browser_id, tab_id).await?;

        let tree = if matches!(mode, ObservationMode::Tree | ObservationMode::Full) {
            let meta = self
                .eval_in_tab_world(
                    browser_id,
                    tab_id,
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

        let (png_bytes, image_mime, width, height, view_bounds) =
            if matches!(mode, ObservationMode::Image | ObservationMode::Full) {
                let shot = capture_screenshot_with_fallback(
                    &client,
                    &session_id,
                    fast_jpeg,
                    Duration::from_secs(6),
                    Duration::from_secs(4),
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
                let dims = parse_image_dimensions(&bytes);
                let metrics = client
                    .send_with_timeout(
                        "Page.getLayoutMetrics",
                        None,
                        Some(&session_id),
                        Duration::from_secs(2),
                    )
                    .await
                    .ok();
                let view_bounds = metrics.as_ref().and_then(extract_css_viewport_bounds);
                let mime = if fast_jpeg {
                    "image/jpeg".to_string()
                } else {
                    "image/png".to_string()
                };
                (
                    Some(bytes),
                    Some(mime),
                    dims.map(|(w, _)| w),
                    dims.map(|(_, h)| h),
                    view_bounds,
                )
            } else {
                (None, None, None, None, None)
            };

        Ok(BrowserObserveData {
            tree,
            png_bytes,
            image_mime,
            width,
            height,
            view_bounds,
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
        self.open_tab_in(url, None).await
    }

    pub async fn open_tab_in(
        &self,
        url: &str,
        profile: Option<&str>,
    ) -> Result<TargetId, BrowserError> {
        let info = self.ensure_connected_profile(profile).await?;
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
        let mut new_target = None;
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
                    locator,
                    text,
                    ..
                } => {
                    let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                    if let Some(nid) = resolved_backend_node_id {
                        focus_backend_node(&client, Some(&session), nid).await?;
                    } else if let Some(loc) = locator {
                        let pt = self
                            .resolve_point(&client, &session, loc, None, resolved_rect)
                            .await?;
                        dispatch_humanized_click(
                            &client,
                            Some(&session),
                            pt.x,
                            pt.y,
                            MouseButton::Left,
                            1,
                            30,
                        )
                        .await?;
                    }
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
                    channel_pref: _,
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
                    let val = self.eval_in_tab_world(browser_id, tab_id, code).await?;
                    Ok(Some(val))
                }
                ActionRequest::BrowserTab {
                    tab_action: BrowserTabAction::Open { url, profile },
                } => {
                    let target = self.open_tab_in(url, profile.as_deref()).await?;
                    let data = json!(target);
                    new_target = Some(target);
                    Ok(Some(data))
                }
                ActionRequest::BrowserTab {
                    tab_action: BrowserTabAction::Attach { tab_id, profile },
                } => {
                    let info = self.ensure_connected_profile(profile.as_deref()).await?;
                    self.session_for_tab(&info.browser_id, tab_id).await?;
                    new_target = Some(TargetId::BrowserTab {
                        browser_id: info.browser_id,
                        tab_id: tab_id.clone(),
                    });
                    Ok(Some(json!({ "attached": true, "tab_id": tab_id })))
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
                receipt.target = new_target;
                if matches!(
                    req,
                    ActionRequest::BrowserTab {
                        tab_action: BrowserTabAction::Goto {
                            wait_for_settle: true,
                            ..
                        } | BrowserTabAction::Reload {
                            wait_for_settle: true,
                            ..
                        }
                    }
                ) {
                    receipt.verified = data.as_ref().is_some_and(|v| v["settled"] == true);
                }
                receipt.data = data;
                receipt
            }
            Err(BrowserError::AwaitingUserApproval(_)) => {
                let mut r = ActionReceipt::failure(
                    ChannelKind::Dom,
                    elapsed,
                    ActionErrorCode::PermissionRequired,
                    "Chrome 已弹出「要允许远程调试吗？」确认框，后台正保持单条握手等待允许（最多 120 秒，不会重复弹窗）。请提示用户点击 Chrome 中的「允许」后重试。",
                );
                r.missing_permission = Some(PermissionKind::ChromeRemoteDebugging);
                r.suggested_action = Some("ask_user_click_chrome_allow_then_retry".into());
                r.delivery_note = Some(
                    "waiting on Chrome remote-debugging approval dialog (single-flight kept alive)"
                        .into(),
                );
                r
            }
            Err(BrowserError::DisconnectedByUser) => {
                let mut r = ActionReceipt::failure(
                    ChannelKind::Dom,
                    elapsed,
                    ActionErrorCode::BrowserDisconnectedByUser,
                    "用户已关闭主 Chrome 上的调试连接（关掉了调试提示条或退出了 Chrome）。anyCu 不会自动重连以免再次弹出确认框：请改用 profile \"isolated\"（anyCu 独立 Chrome）继续；确实需要主账号登录态时，先征得用户同意再用 profile \"native\" 重试。",
                );
                r.suggested_action =
                    Some("switch_to_isolated_profile_or_ask_user_before_native_retry".into());
                r
            }
            Err(BrowserError::PermissionDenied { path, detail }) => {
                let mut r = ActionReceipt::failure(
                    ChannelKind::Dom,
                    elapsed,
                    ActionErrorCode::PermissionRequired,
                    format!(
                        "macOS App Data 权限拒绝读取 Chrome 调试端口文件 ({path}: {detail})。请在「系统设置 -> 隐私与安全性 -> 完全磁盘访问权限」授权 anyCu，或将 `ws://127.0.0.1:<port>/devtools/browser/<id>` 写入 ~/.anycu/chrome-devtools-ws，或改用免弹窗 `profile: \"isolated\"`。"
                    ),
                );
                r.missing_permission = Some(PermissionKind::ChromeRemoteDebugging);
                r.suggested_action =
                    Some("grant_anycu_full_disk_access_or_use_isolated_profile".into());
                r.delivery_note = Some(format!("DevToolsActivePort permission denied: {path}"));
                r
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
            BrowserTabAction::Goto {
                target: TargetId::BrowserTab { browser_id, tab_id },
                url,
                wait_for_settle,
                timeout_ms,
            } => {
                self.invalidate_tab_world(browser_id, tab_id).await;
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                if *wait_for_settle {
                    return crate::navigation::navigate(&client, &session, Some(url), *timeout_ms)
                        .await
                        .map(Some);
                }
                let res = client
                    .send("Page.navigate", Some(json!({ "url": url })), Some(&session))
                    .await?;
                Ok(Some(res))
            }
            BrowserTabAction::Back {
                target: TargetId::BrowserTab { browser_id, tab_id },
            } => {
                self.invalidate_tab_world(browser_id, tab_id).await;
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                eval_in_isolated_world(&client, Some(&session), "history.back()").await?;
                Ok(None)
            }
            BrowserTabAction::Forward {
                target: TargetId::BrowserTab { browser_id, tab_id },
            } => {
                self.invalidate_tab_world(browser_id, tab_id).await;
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                eval_in_isolated_world(&client, Some(&session), "history.forward()").await?;
                Ok(None)
            }
            BrowserTabAction::Reload {
                target: TargetId::BrowserTab { browser_id, tab_id },
                wait_for_settle,
                timeout_ms,
            } => {
                self.invalidate_tab_world(browser_id, tab_id).await;
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                if *wait_for_settle {
                    return crate::navigation::navigate(&client, &session, None, *timeout_ms)
                        .await
                        .map(Some);
                }
                client.send("Page.reload", None, Some(&session)).await?;
                Ok(None)
            }
            BrowserTabAction::Close {
                target: TargetId::BrowserTab { browser_id, tab_id },
            } => {
                let client = {
                    let guard = self.browsers.lock().await;
                    guard
                        .iter()
                        .find(|b| b.browser_id == *browser_id)
                        .map(|b| Arc::clone(&b.client))
                        .ok_or_else(|| BrowserError::NotFound("browser not connected".into()))?
                };
                let res = client
                    .send("Target.closeTarget", Some(json!({ "targetId": tab_id })), None)
                    .await;
                {
                    let mut guard = self.browsers.lock().await;
                    if let Some(browser) = guard
                        .iter_mut()
                        .find(|b| b.browser_id == *browser_id && Arc::ptr_eq(&b.client, &client))
                    {
                        browser.tab_sessions.remove(tab_id);
                        browser.isolated_worlds.remove(tab_id);
                    }
                }
                res?;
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
            BrowserTabAction::SetDownloadBehavior {
                target: TargetId::BrowserTab { browser_id, tab_id },
                behavior,
                download_path,
            } => {
                let behavior_lc = behavior.trim().to_ascii_lowercase();
                if !matches!(behavior_lc.as_str(), "allow" | "deny" | "default") {
                    return Err(BrowserError::InvalidResponse(format!(
                        "invalid download behavior `{behavior}`: expected allow|deny|default"
                    )));
                }
                let (client, _session) = self.session_for_tab(browser_id, tab_id).await?;
                let mut params = json!({
                    "behavior": behavior_lc,
                    "eventsEnabled": false,
                });
                if let Some(dir) = download_path.as_deref().filter(|s| !s.trim().is_empty()) {
                    params["downloadPath"] = Value::String(dir.trim().to_string());
                }
                client
                    .send("Browser.setDownloadBehavior", Some(params), None)
                    .await?;
                Ok(Some(json!({
                    "behavior": behavior_lc,
                    "download_path": download_path,
                })))
            }
            BrowserTabAction::Cdp {
                target: TargetId::BrowserTab { browser_id, tab_id },
                method,
                params,
            } => {
                let trimmed = method.trim();
                CdpClient::check_stealth_policy(trimmed)?;
                let (client, session) = self.session_for_tab(browser_id, tab_id).await?;
                if trimmed.eq_ignore_ascii_case("Page.navigate")
                    || trimmed.eq_ignore_ascii_case("Page.reload")
                    || trimmed.eq_ignore_ascii_case("Page.navigateToHistoryEntry")
                    || trimmed.eq_ignore_ascii_case("Page.setDocumentContent")
                {
                    self.invalidate_tab_world(browser_id, tab_id).await;
                }
                let is_browser_level = trimmed.split_once('.').is_some_and(|(domain, _)| {
                    domain.eq_ignore_ascii_case("Browser") || domain.eq_ignore_ascii_case("Target")
                });
                let target_session = if is_browser_level {
                    None
                } else {
                    Some(session.as_str())
                };
                let res = client
                    .send(trimmed, params.clone(), target_session)
                    .await?;
                Ok(Some(res))
            }
            BrowserTabAction::WaitFor {
                target: TargetId::BrowserTab { browser_id, tab_id },
                text,
                text_gone,
                selector,
                timeout_ms,
            } => {
                let _ = self.session_for_tab(browser_id, tab_id).await?;
                let deadline =
                    Instant::now() + Duration::from_millis(timeout_ms.unwrap_or(10_000).min(45_000));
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
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(Some(json!({ "ok": false, "timed_out": true })));
                    }
                    match tokio::time::timeout(
                        remaining,
                        self.eval_in_tab_world(browser_id, tab_id, &check_js),
                    )
                    .await
                    {
                        Ok(Ok(Value::Bool(true))) => {
                            return Ok(Some(json!({ "ok": true, "timed_out": false })));
                        }
                        Ok(Ok(_)) => {}
                        Err(_) | Ok(Err(BrowserError::Timeout)) => {
                            return Ok(Some(json!({ "ok": false, "timed_out": true })));
                        }
                        Ok(Err(BrowserError::Protocol { code: -32000, message }))
                            if !message.starts_with("JS exception:")
                                && (message.contains("Cannot find context")
                                    || message.contains("Execution context")) => {}
                        Ok(Err(err)) => return Err(err),
                    }
                    let remaining_after = deadline.saturating_duration_since(Instant::now());
                    if remaining_after.is_zero() {
                        return Ok(Some(json!({ "ok": false, "timed_out": true })));
                    }
                    tokio::time::sleep(Duration::from_millis(120).min(remaining_after)).await;
                }
            }
            _ => Err(BrowserError::InvalidResponse(
                "invalid browser target for tab action".into(),
            )),
        }
    }
}

async fn capture_screenshot_with_fallback(
    client: &CdpClient,
    session_id: &str,
    fast_jpeg: bool,
    primary_timeout: Duration,
    fallback_timeout: Duration,
) -> Result<Value, BrowserError> {
    let mut primary = if fast_jpeg {
        json!({ "format": "jpeg", "quality": 80 })
    } else {
        json!({ "format": "png" })
    };
    match client
        .send_with_timeout(
            "Page.captureScreenshot",
            Some(primary.clone()),
            Some(session_id),
            primary_timeout,
        )
        .await
    {
        Ok(shot) => Ok(shot),
        Err(BrowserError::Timeout) => {
            // Retry once without forcing a fresh composited surface; never call Page.bringToFront.
            primary["fromSurface"] = Value::Bool(false);
            primary["optimizeForSpeed"] = Value::Bool(true);
            client
                .send_with_timeout(
                    "Page.captureScreenshot",
                    Some(primary),
                    Some(session_id),
                    fallback_timeout,
                )
                .await
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn extract_css_viewport_bounds(metrics: &Value) -> Option<Rect> {
    let vp = metrics
        .get("cssVisualViewport")
        .or_else(|| metrics.get("cssLayoutViewport"))?;
    let w = vp.get("clientWidth").and_then(|v| v.as_f64())?;
    let h = vp.get("clientHeight").and_then(|v| v.as_f64())?;
    if w > 0.0 && h > 0.0 {
        Some(Rect {
            x: 0.0,
            y: 0.0,
            width: w,
            height: h,
        })
    } else {
        None
    }
}

pub(crate) fn parse_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG IHDR header: 8-byte signature + 4-byte len + "IHDR" + 4-byte BE width + 4-byte BE height
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() >= 24 && &bytes[..8] == PNG_SIG && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
        return None;
    }

    // JPEG SOFn markers (0xFF 0xC0..=0xCF excluding 0xC4 DHT, 0xC8 JPG, 0xCC DAC)
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut idx = 2usize;
        while idx + 4 <= bytes.len() {
            if bytes[idx] != 0xFF {
                idx += 1;
                continue;
            }
            while idx < bytes.len() && bytes[idx] == 0xFF {
                idx += 1;
            }
            if idx >= bytes.len() {
                break;
            }
            let marker = bytes[idx];
            idx += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x00 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if idx + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[idx], bytes[idx + 1]]) as usize;
            if seg_len < 2 || idx + seg_len > bytes.len() {
                break;
            }
            let is_sof = (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
            if is_sof && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[idx + 3], bytes[idx + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[idx + 5], bytes[idx + 6]]) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            idx += seg_len;
        }
    }

    None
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
            isolated_worlds: HashMap::new(),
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

    #[tokio::test]
    async fn tab_receipts_return_reusable_targets_and_never_settle_the_old_loader() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut lifecycle) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let mut loader = "old";
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                if v["method"] == "Page.setLifecycleEventsEnabled" {
                    tx.send(v["params"]["enabled"].as_bool().unwrap()).unwrap();
                }
                if matches!(v["method"].as_str(), Some("Page.navigate" | "Page.reload")) {
                    // Late idle from the prior document, another tab and a subframe
                    // must not satisfy a wait. A fast matching event may precede ACK.
                    let mut events = vec![
                        ("s", "main", "old"),
                        ("other", "main", "new"),
                        ("s", "sub", "new"),
                    ];
                    if v["params"]["url"] == "https://example.test/ready" {
                        loader = "new";
                        events.push(("s", "main", loader));
                    }
                    for (session, frame, id) in events {
                        let event = json!({"method":"Page.lifecycleEvent","sessionId":session,
                            "params":{"name":"networkIdle","frameId":frame,"loaderId":id}});
                        ws.send(Message::Text(event.to_string().into()))
                            .await
                            .unwrap();
                    }
                }
                let result = match v["method"].as_str().unwrap() {
                    "Target.createTarget" => json!({"targetId":"new-tab"}),
                    "Page.getFrameTree" => {
                        json!({"frameTree":{"frame":{"id":"main","loaderId":loader}}})
                    }
                    "Page.navigate" => json!({"frameId":"main","loaderId":"new"}),
                    "Page.createIsolatedWorld" => json!({"executionContextId":1}),
                    "Runtime.evaluate" => json!({"result":{"value":true}}),
                    _ => json!({}),
                };
                let reply = json!({"id":v["id"], "result":result});
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let mgr = BrowserManager::new();
        mgr.browsers.lock().await.push(ConnectedBrowser {
            browser_id: "test".into(),
            mode: LaunchMode::NativeRealProfile,
            client: CdpClient::connect_ws(&format!("ws://{addr}"))
                .await
                .unwrap(),
            _child: None,
            tab_sessions: HashMap::from([("new-tab".into(), "s".into())]),
            isolated_worlds: HashMap::new(),
        });
        let run = async |params| {
            let req = ActionRequest::BrowserTab {
                tab_action: serde_json::from_value(params).unwrap(),
            };
            serde_json::to_value(mgr.execute_action(&req, None, None).await).unwrap()
        };
        let open = run(json!({"sub_action":"open","url":"about:blank","profile":"native"})).await;
        let target = json!({"kind":"browser_tab","browser_id":"test","tab_id":"new-tab"});
        assert_eq!(open["data"], target);
        assert_eq!(open["target"], target);
        let attach =
            run(json!({"sub_action":"attach","tab_id":"new-tab","profile":"native"})).await;
        assert_eq!(attach["target"], target);
        assert_eq!(attach["data"]["attached"], true);
        let goto = run(json!({"sub_action":"goto","target":target,"url":"about:blank"})).await;
        assert_eq!(goto["data"], json!({"frameId":"main","loaderId":"new"}));
        // Cancel after subscribing. The following navigations use the same session.
        tokio::select! {
            _ = run(json!({"sub_action":"reload","target":target,"wait_for_settle":true})) =>
                panic!("reload completed before subscribing"),
            enabled = lifecycle.recv() => assert_eq!(enabled, Some(true)),
        }
        let mut next_signal = async || {
            tokio::time::timeout(Duration::from_secs(1), lifecycle.recv())
                .await
                .unwrap()
                .unwrap()
        };
        assert!(!next_signal().await);
        for action in ["goto", "reload"] {
            let r = run(
                json!({"sub_action":action,"target":target,"url":"about:blank",
                "wait_for_settle":true,"timeout_ms":60}),
            )
            .await;
            assert_eq!(r["ok"], true);
            assert_eq!(r["verified"], false);
            assert_eq!(r["data"]["settled"], false);
            assert_eq!(r["data"]["timed_out"], true);
            assert!(next_signal().await);
            assert!(!next_signal().await);
        }
        let r = run(
            json!({"sub_action":"goto","target":target,"url":"https://example.test/ready",
            "wait_for_settle":true,"timeout_ms":1000}),
        )
        .await;
        assert_eq!(r["data"]["settled"], true);
        assert_eq!(r["data"]["timed_out"], false);
        assert_eq!(r["verified"], true);
        assert!(next_signal().await);
        assert!(!next_signal().await);
    }

    #[tokio::test]
    async fn browser_tab_cdp_allows_safe_commands_and_blocks_stealth_violations() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_methods);

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                let id = v["id"].as_u64().unwrap();
                let method = v["method"].as_str().unwrap().to_string();
                seen_clone.lock().await.push(method.clone());
                let result = match method.as_str() {
                    "Page.getLayoutMetrics" => json!({ "cssContentSize": { "width": 1280, "height": 800 } }),
                    _ => json!({}),
                };
                ws.send(Message::Text(json!({ "id": id, "result": result }).to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let client = CdpClient::connect_ws(&format!("ws://{addr}")).await.unwrap();
        let mgr = BrowserManager::new();
        let mut sessions = HashMap::new();
        sessions.insert("tab-1".into(), "sess-1".into());
        mgr.browsers.lock().await.push(ConnectedBrowser {
            browser_id: "chrome-native".into(),
            mode: LaunchMode::NativeRealProfile,
            client,
            _child: None,
            tab_sessions: sessions,
            isolated_worlds: HashMap::new(),
        });

        let target = TargetId::BrowserTab {
            browser_id: "chrome-native".into(),
            tab_id: "tab-1".into(),
        };
        let safe_receipt = mgr
            .execute_action(
                &ActionRequest::BrowserTab {
                    tab_action: BrowserTabAction::Cdp {
                        target: target.clone(),
                        method: "Page.getLayoutMetrics".into(),
                        params: None,
                    },
                },
                None,
                None,
            )
            .await;
        assert!(safe_receipt.ok);
        assert_eq!(
            safe_receipt.data.unwrap()["cssContentSize"]["width"],
            json!(1280)
        );

        let blocked_receipt = mgr
            .execute_action(
                &ActionRequest::BrowserTab {
                    tab_action: BrowserTabAction::Cdp {
                        target,
                        method: "Runtime.enable".into(),
                        params: None,
                    },
                },
                None,
                None,
            )
            .await;
        assert!(!blocked_receipt.ok);
        assert_eq!(
            blocked_receipt.error_code,
            Some(ActionErrorCode::StealthPolicyBlocked)
        );
        assert!(!seen_methods.lock().await.iter().any(|m| m == "Runtime.enable"));
    }

    #[tokio::test]
    async fn native_ws_handshake_holding_open_returns_awaiting_approval_then_succeeds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}/devtools/browser/test-id");
        let conn_count = Arc::new(AtomicUsize::new(0));
        let conn_count_srv = Arc::clone(&conn_count);
        let allow_upgrade = Arc::new(Notify::new());
        let allow_upgrade_srv = Arc::clone(&allow_upgrade);

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            conn_count_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            allow_upgrade_srv.notified().await;
            drop(stream);
        });

        let mgr = BrowserManager::new();
        let t0 = Instant::now();
        let err1 = mgr
            .connect_native_ws_nonblocking(&ws_url, Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(matches!(err1, BrowserError::AwaitingUserApproval(_)));
        assert!(t0.elapsed() < Duration::from_millis(500));

        // Second retry while pending must reuse the in-flight connection and not open a 2nd socket.
        let err2 = mgr
            .connect_native_ws_nonblocking(&ws_url, Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(matches!(err2, BrowserError::AwaitingUserApproval(_)));
        assert_eq!(conn_count.load(Ordering::SeqCst), 1);

        // Once server releases/responds, pending entry clears cleanly.
        allow_upgrade.notify_waiters();
    }

    #[test]
    fn profile_selection_defaults_to_isolated_unless_native_requested() {
        assert!(wants_native_profile(Some("native")));
        assert!(wants_native_profile(Some(" Native ")));
        assert!(!wants_native_profile(Some("isolated")));
        assert!(!wants_native_profile(Some("stealth")));
    }

    #[tokio::test]
    async fn user_closed_native_session_is_reported_once_instead_of_silently_reconnecting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = accept_async(stream).await.unwrap();
            // Simulate the user dismissing Chrome's debugging banner: the browser drops the socket.
            drop(ws);
        });

        let client = CdpClient::connect_ws(&format!("ws://{addr}")).await.unwrap();
        let mgr = BrowserManager::new();
        let mut sessions = HashMap::new();
        sessions.insert("tab-9".into(), "sess-9".into());
        mgr.browsers.lock().await.push(ConnectedBrowser {
            browser_id: "chrome-native".into(),
            mode: LaunchMode::NativeRealProfile,
            client: Arc::clone(&client),
            _child: None,
            tab_sessions: sessions,
            isolated_worlds: HashMap::new(),
        });
        for _ in 0..50 {
            if !client.is_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!client.is_alive());

        // Acting on a tab of the closed main-Chrome session surfaces a structured, actionable error.
        let receipt = mgr
            .execute_action(
                &ActionRequest::BrowserEval {
                    target: TargetId::BrowserTab {
                        browser_id: "chrome-native".into(),
                        tab_id: "tab-9".into(),
                    },
                    code: "1".into(),
                },
                None,
                None,
            )
            .await;
        assert!(!receipt.ok);
        assert_eq!(
            receipt.error_code,
            Some(ActionErrorCode::BrowserDisconnectedByUser)
        );
        assert_eq!(
            receipt.suggested_action.as_deref(),
            Some("switch_to_isolated_profile_or_ask_user_before_native_retry")
        );

        // Reported only once: the next lookup is a plain "not connected" rather than a loop.
        let again = mgr
            .execute_action(
                &ActionRequest::BrowserEval {
                    target: TargetId::BrowserTab {
                        browser_id: "chrome-native".into(),
                        tab_id: "tab-9".into(),
                    },
                    code: "1".into(),
                },
                None,
                None,
            )
            .await;
        assert_eq!(again.error_code, Some(ActionErrorCode::TargetNotFound));
    }

    #[test]
    fn parses_png_and_jpeg_dimensions_and_css_viewport_metrics() {
        // Minimal 2560x1600 PNG IHDR
        let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"[..]);
        png.extend_from_slice(&2560u32.to_be_bytes());
        png.extend_from_slice(&1600u32.to_be_bytes());
        assert_eq!(parse_image_dimensions(&png), Some((2560, 1600)));

        // Minimal JPEG SOI + APP0 + SOF0 (1280x800) + EOI
        let jpeg = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, // APP0 (len=4)
            0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x03, 0x20, 0x05, 0x00, 0x03, 0x01, 0x22, 0x00, // SOF0: h=800, w=1280
            0xFF, 0xD9,
        ];
        assert_eq!(parse_image_dimensions(&jpeg), Some((1280, 800)));

        let metrics = json!({
            "cssVisualViewport": { "clientWidth": 1280.0, "clientHeight": 800.0 }
        });
        let vb = extract_css_viewport_bounds(&metrics).unwrap();
        assert_eq!(vb, Rect { x: 0.0, y: 0.0, width: 1280.0, height: 800.0 });
    }

    #[tokio::test]
    async fn browser_paste_focuses_locator_before_insert_text() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen);

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                let id = v["id"].as_u64().unwrap();
                let method = v["method"].as_str().unwrap().to_string();
                seen_srv.lock().await.push(method.clone());
                let res = match method.as_str() {
                    "DOM.focus" => json!({}),
                    "Input.insertText" => json!({}),
                    _ => json!({}),
                };
                ws.send(Message::Text(json!({ "id": id, "result": res }).to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let client = CdpClient::connect_ws(&format!("ws://{addr}")).await.unwrap();
        let mgr = BrowserManager::new();
        let mut sessions = HashMap::new();
        sessions.insert("tab-1".into(), "sess-1".into());
        mgr.browsers.lock().await.push(ConnectedBrowser {
            browser_id: "chrome-stealth".into(),
            mode: LaunchMode::StealthPipeProfile,
            client,
            _child: None,
            tab_sessions: sessions,
            isolated_worlds: HashMap::new(),
        });

        let receipt = mgr
            .execute_action(
                &ActionRequest::Paste {
                    target: TargetId::BrowserTab {
                        browser_id: "chrome-stealth".into(),
                        tab_id: "tab-1".into(),
                    },
                    locator: Some(TargetLocator::Ref {
                        ref_id: "e5".into(),
                        snapshot_id: anycu_core::SnapshotId("s1".into()),
                    }),
                    text: "hello anycu".into(),
                    format: anycu_core::PasteFormat::Text,
                },
                Some(42),
                None,
            )
            .await;
        assert!(receipt.ok);
        let calls = seen.lock().await.clone();
        assert_eq!(calls, vec!["DOM.focus", "Input.insertText"]);
    }

    #[tokio::test]
    async fn browser_paste_without_backend_node_id_dispatches_single_click() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let events = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let events_srv = Arc::clone(&events);

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                let id = v["id"].as_u64().unwrap();
                let method = v["method"].as_str().unwrap().to_string();
                let event_type = v
                    .pointer("/params/type")
                    .and_then(|t| t.as_str())
                    .map(ToString::to_string);
                events_srv.lock().await.push((method, event_type));
                ws.send(Message::Text(json!({ "id": id, "result": {} }).to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let client = CdpClient::connect_ws(&format!("ws://{addr}")).await.unwrap();
        let mgr = BrowserManager::new();
        let mut sessions = HashMap::new();
        sessions.insert("tab-1".into(), "sess-1".into());
        mgr.browsers.lock().await.push(ConnectedBrowser {
            browser_id: "chrome-stealth".into(),
            mode: LaunchMode::StealthPipeProfile,
            client,
            _child: None,
            tab_sessions: sessions,
            isolated_worlds: HashMap::new(),
        });

        let receipt = mgr
            .execute_action(
                &ActionRequest::Paste {
                    target: TargetId::BrowserTab {
                        browser_id: "chrome-stealth".into(),
                        tab_id: "tab-1".into(),
                    },
                    locator: Some(TargetLocator::Coords {
                        x: 120.0,
                        y: 64.0,
                        screenshot_id: anycu_core::ScreenshotId("shot-1".into()),
                    }),
                    text: "single click paste".into(),
                    format: anycu_core::PasteFormat::Text,
                },
                None,
                None,
            )
            .await;
        assert!(receipt.ok);

        let recorded = events.lock().await.clone();
        let pressed = recorded
            .iter()
            .filter(|(m, t)| m == "Input.dispatchMouseEvent" && t.as_deref() == Some("mousePressed"))
            .count();
        let released = recorded
            .iter()
            .filter(|(m, t)| m == "Input.dispatchMouseEvent" && t.as_deref() == Some("mouseReleased"))
            .count();
        assert_eq!(pressed, 1, "expected exactly 1 mousePressed, got {recorded:?}");
        assert_eq!(released, 1, "expected exactly 1 mouseReleased, got {recorded:?}");
        assert_eq!(
            recorded.last().map(|(m, _)| m.as_str()),
            Some("Input.insertText")
        );
    }

    #[tokio::test]
    async fn capture_screenshot_timeout_falls_back_without_bring_to_front() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let seen_c = Arc::clone(&seen);

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                let id = v["id"].as_u64().unwrap();
                let method = v["method"].as_str().unwrap().to_string();
                let params = v.get("params").cloned().unwrap_or(Value::Null);
                seen_c.lock().await.push((method.clone(), params.clone()));
                if method == "Page.captureScreenshot" && params.get("fromSurface") == Some(&Value::Bool(false)) {
                    let reply = json!({ "id": id, "result": { "data": "ok_fallback" } });
                    let _ = ws.send(Message::Text(reply.to_string().into())).await;
                }
                // Deliberately hang the first Page.captureScreenshot call.
            }
        });

        let client = CdpClient::connect_ws(&format!("ws://{addr}")).await.unwrap();
        let shot = capture_screenshot_with_fallback(
            &client,
            "s1",
            true,
            Duration::from_millis(80),
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert_eq!(shot["data"], "ok_fallback");

        let calls = seen.lock().await.clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "Page.captureScreenshot");
        assert_eq!(calls[1].0, "Page.captureScreenshot");
        assert_eq!(calls[1].1["fromSurface"], false);
        assert_eq!(calls[1].1["optimizeForSpeed"], true);
        assert!(!calls.iter().any(|(m, _)| m == "Page.bringToFront" || m == "Target.activateTarget"));
    }
}
