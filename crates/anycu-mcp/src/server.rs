use std::path::PathBuf;
use std::sync::Arc;

use anycu_core::{
    ActionChannelPreference, ActionRequest, BrowserTabAction, DaemonRequest, DaemonResponse,
    MobileAction, MobileBatchStep, MouseButton, ObservationMode, ObservationView, PasteFormat,
    Point, Rect, ScreenshotId, SnapshotId, TargetId, TargetLocator, WorkspaceAction,
    normalize_scroll_axes, sanitize_inline_image_base64,
};
use anycu_daemon::{AnyCuEngine, IpcError, send_ipc_request};
use async_trait::async_trait;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    schemars,
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use serde::Deserialize;

use crate::instructions::{MCP_GUIDE_MARKDOWN, MCP_INSTRUCTIONS};

#[async_trait]
pub trait DaemonClient: Send + Sync {
    async fn send(&self, req: DaemonRequest) -> Result<DaemonResponse, String>;
}

pub struct InProcessDaemonClient {
    engine: Arc<AnyCuEngine>,
}

impl InProcessDaemonClient {
    pub fn new(engine: Arc<AnyCuEngine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl DaemonClient for InProcessDaemonClient {
    async fn send(&self, req: DaemonRequest) -> Result<DaemonResponse, String> {
        Ok(self.engine.dispatch(req).await)
    }
}

pub struct IpcDaemonClient {
    socket_path: Option<PathBuf>,
}

impl IpcDaemonClient {
    pub fn new(socket_path: Option<PathBuf>) -> Self {
        Self { socket_path }
    }
}

fn is_idempotent_probe(req: &DaemonRequest) -> bool {
    matches!(
        req,
        DaemonRequest::Ping | DaemonRequest::ServiceInfo | DaemonRequest::ListTargets { .. }
    )
}

fn is_connect_level_error(err: &IpcError) -> bool {
    matches!(err, IpcError::Connect(_))
}

#[async_trait]
impl DaemonClient for IpcDaemonClient {
    async fn send(&self, req: DaemonRequest) -> Result<DaemonResponse, String> {
        match send_ipc_request(self.socket_path.as_deref(), &req).await {
            Ok(resp) => Ok(resp),
            Err(err) => {
                let can_retry = self.socket_path.is_none()
                    && (is_idempotent_probe(&req) || is_connect_level_error(&err));
                if !can_retry {
                    return Err(err.to_string());
                }
                tracing::warn!("IPC request failed ({err}); checking daemon and retrying once");
                if !crate::proxy::ensure_daemon_running().await {
                    return Err(err.to_string());
                }
                send_ipc_request(self.socket_path.as_deref(), &req)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }
}

#[derive(Clone)]
pub struct AnyCuMcpServer {
    client: Arc<dyn DaemonClient>,
    pub tool_router: ToolRouter<Self>,
}

impl AnyCuMcpServer {
    pub fn new(client: Arc<dyn DaemonClient>) -> Self {
        Self {
            client,
            tool_router: Self::tool_router(),
        }
    }

    async fn call_daemon(&self, req: DaemonRequest) -> Result<DaemonResponse, McpError> {
        self.client
            .send(req)
            .await
            .map_err(|e| McpError::internal_error(format!("anyCu daemon IPC error: {e}"), None))
    }

    async fn sync_native_browser_hint_if_available(&self) {
        if let Some(ws_url) = anycu_browser::BrowserDiscovery::discover_native_devtools_ws() {
            let _ = self
                .call_daemon(DaemonRequest::RegisterNativeBrowserHint { ws_url })
                .await;
        }
    }

    async fn finish_action_response(
        &self,
        target: TargetId,
        resp: DaemonResponse,
        observe_after: Option<bool>,
        wait: WaitOptions,
        can_promote_verified: bool,
    ) -> Result<CallToolResult, McpError> {
        if observe_after != Some(true)
            || !matches!(&resp, DaemonResponse::Action(r) if r.ok || r.data.as_ref().is_some_and(
                |d| d["delivered"] == true || d["delivery_unknown"] == true
            ))
        {
            return daemon_result(&resp);
        }

        let stable = matches!(wait.settle, Some(Settle::Stable));
        let settle = match self
            .call_daemon(DaemonRequest::WaitSettled {
                target: target.clone(),
                stable,
                min_quiet_ms: if stable { 120 } else { 28 },
                timeout_ms: wait.timeout_ms.unwrap_or(if stable { 1500 } else { 220 }),
            })
            .await
        {
            Ok(DaemonResponse::Action(r)) => r.data,
            _ => Some(serde_json::json!({"settled":false,"unavailable":true})),
        };

        let after = self
            .call_daemon(DaemonRequest::Observe {
                target,
                mode: ObservationMode::Tree,
                view: ObservationView::Compact,
                filter: None,
                rect: None,
                disable_diff: stable,
                offset: 0,
                limit: if stable { 180 } else { 100 },
                fast_jpeg: false,
                include_ocr: None,
                som: false,
                include_offscreen: Some(false),
                wait_for_ms: None,
                wait_gone: false,
            })
            .await;

        let is_err = is_daemon_error(&resp);
        let mut action_val = serde_json::to_value(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let settle_changed = settle.as_ref().is_some_and(|s| {
            s["changed"] == true || s["visual_changed"] == true || s["ax_changed"] == true
        });
        let obs_changed = matches!(
            &after,
            Ok(DaemonResponse::Observed(obs))
                if obs.observation.as_ref().and_then(|o| o.diff.as_ref()).is_some_and(|d| !d.unchanged)
        );
        if can_promote_verified
            && matches!(
                &resp,
                DaemonResponse::Action(r)
                    if r.ok && !r.verified && r.data.as_ref().is_none_or(|d| d["pending"] != true)
            )
            && (settle_changed || obs_changed)
        {
            action_val["verified"] = serde_json::Value::Bool(true);
            let updated_note = match action_val.get("delivery_note").and_then(|v| v.as_str()) {
                Some(existing) if !existing.is_empty() => {
                    format!("{existing}; confirmed by post-action settle/observe change")
                }
                _ => "confirmed by post-action settle/observe change".to_string(),
            };
            action_val["delivery_note"] = serde_json::Value::String(updated_note);
        }

        action_val["after_observe"] = match after {
            Ok(DaemonResponse::Observed(obs)) => serde_json::json!({
                "snapshot_id": obs.snapshot_id,
                "dirty_roi_norm": obs.dirty_roi_norm,
                "observation": obs.observation,
                "tree_space": obs.tree_space,
                "settle": settle,
            }),
            Ok(DaemonResponse::Error { message, .. }) => {
                serde_json::json!({"settle":settle,"error":message})
            }
            _ => serde_json::json!({"settle":settle,"error":"observation unavailable"}),
        };
        json_result_with_error(&action_val, is_err)
    }
}

#[cfg(target_os = "macos")]
fn home_dir_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn is_macos_protected_user_folder(path: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    let check = |candidate: &std::path::Path| -> bool {
        if let Some(h) = home {
            for sub in ["Downloads", "Desktop", "Documents", "Library/Mobile Documents"] {
                if candidate.starts_with(h.join(sub)) {
                    return true;
                }
            }
        }
        let mut comps = candidate.components().filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        });
        matches!(
            (comps.next(), comps.next(), comps.next()),
            (Some("Users"), Some(_), Some("Downloads" | "Desktop" | "Documents"))
        )
    };
    if check(path) {
        return true;
    }
    path.canonicalize().is_ok_and(|canon| check(&canon))
}

#[cfg(target_os = "macos")]
fn prune_old_staging_dirs(staging_root: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(staging_root) else {
        return;
    };
    let max_age = std::time::Duration::from_secs(600);
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
            && modified.elapsed().is_ok_and(|age| age > max_age)
        {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

#[cfg(target_os = "macos")]
fn stage_paste_files_with_roots(
    raw: &str,
    home: Option<&std::path::Path>,
    staging_root: Option<&std::path::Path>,
) -> String {
    let trimmed = raw.trim();
    let is_json = trimmed.starts_with('[');
    let inputs: Vec<String> = if is_json {
        match serde_json::from_str::<Vec<String>>(trimmed) {
            Ok(list) => list
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            Err(_) => return raw.to_string(),
        }
    } else {
        raw.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    if inputs.is_empty() {
        return raw.to_string();
    }

    let owned_root = staging_root
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".anycu").join("paste-staging")));
    let Some(root) = owned_root else {
        return raw.to_string();
    };

    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();
    let mut staged_any = false;
    let mut out_paths = Vec::with_capacity(inputs.len());

    for (idx, item) in inputs.iter().enumerate() {
        let src = PathBuf::from(item);
        if is_macos_protected_user_folder(&src, home)
            && src.is_file()
            && let Some(fname) = src.file_name()
        {
            if !staged_any {
                prune_old_staging_dirs(&root);
            }
            let dir = root.join(format!("{unix_ms}_{pid}_{idx}"));
            if std::fs::create_dir_all(&dir).is_ok() {
                let dst = dir.join(fname);
                match std::fs::copy(&src, &dst) {
                    Ok(_) => {
                        staged_any = true;
                        out_paths.push(dst.to_string_lossy().to_string());
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "failed to stage paste file {} -> {}: {e}",
                            src.display(),
                            dst.display()
                        );
                        let _ = std::fs::remove_file(&dst);
                        let _ = std::fs::remove_dir(&dir);
                    }
                }
            }
        }
        out_paths.push(item.clone());
    }

    if !staged_any {
        return raw.to_string();
    }
    if is_json {
        serde_json::to_string(&out_paths).unwrap_or_else(|_| raw.to_string())
    } else {
        out_paths.join("\n")
    }
}

#[cfg(target_os = "macos")]
fn stage_paste_files_for_daemon(raw: &str) -> String {
    let home = home_dir_path();
    stage_paste_files_with_roots(raw, home.as_deref(), None)
}

#[cfg(not(target_os = "macos"))]
fn stage_paste_files_for_daemon(raw: &str) -> String {
    raw.to_string()
}

fn is_daemon_error(resp: &DaemonResponse) -> bool {
    matches!(
        resp,
        DaemonResponse::Error { .. }
            | DaemonResponse::Ack { ok: false, .. }
            | DaemonResponse::Launched { ok: false, .. }
    ) || matches!(resp, DaemonResponse::Action(r) if !r.ok)
}

fn json_result_with_error(
    val: &impl serde::Serialize,
    is_error: bool,
) -> Result<CallToolResult, McpError> {
    let text =
        serde_json::to_string(val).map_err(|e| McpError::internal_error(e.to_string(), None))?;
    let content = vec![ContentBlock::text(text)];
    if is_error {
        Ok(CallToolResult::error(content))
    } else {
        Ok(CallToolResult::success(content))
    }
}

fn daemon_result(resp: &DaemonResponse) -> Result<CallToolResult, McpError> {
    json_result_with_error(resp, is_daemon_error(resp))
}

fn build_locator(
    ref_id: Option<String>,
    snapshot_id: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    screenshot_id: Option<String>,
    selector: Option<String>,
) -> Result<TargetLocator, McpError> {
    let has_ref = ref_id.is_some() || snapshot_id.is_some();
    let has_coords = x.is_some() || y.is_some() || screenshot_id.is_some();
    let has_selector = selector.is_some();
    if usize::from(has_ref) + usize::from(has_coords) + usize::from(has_selector) > 1 {
        return Err(McpError::invalid_params(
            "conflicting locators: provide only one of (ref_id + snapshot_id), (x + y + screenshot_id), or selector",
            None,
        ));
    }
    if let (Some(r), Some(s)) = (ref_id, snapshot_id) {
        return Ok(TargetLocator::Ref {
            ref_id: r,
            snapshot_id: SnapshotId(s),
        });
    }
    if let (Some(px), Some(py), Some(shot)) = (x, y, screenshot_id) {
        return Ok(TargetLocator::Coords {
            x: px,
            y: py,
            screenshot_id: ScreenshotId(shot),
        });
    }
    if let Some(css) = selector {
        return Ok(TargetLocator::Semantic {
            role: None,
            name: None,
            label: None,
            placeholder: None,
            css: Some(css),
        });
    }
    Err(McpError::invalid_params(
        "grounded locator required: provide (ref_id + snapshot_id) OR (x + y + screenshot_id) OR selector",
        None,
    ))
}

fn validate_swipe_grounding(
    x: Option<f64>,
    y: Option<f64>,
    screenshot_id: Option<&ScreenshotId>,
) -> Result<(), McpError> {
    if x.is_some() || y.is_some() {
        if x.is_none() || y.is_none() {
            return Err(McpError::invalid_params(
                "mobile swipe requires both x and y when specifying coordinates",
                None,
            ));
        }
        if x.is_some_and(|v| !v.is_finite()) || y.is_some_and(|v| !v.is_finite()) {
            return Err(McpError::invalid_params(
                "mobile swipe coordinates must be finite numbers",
                None,
            ));
        }
        if screenshot_id.is_none_or(|s| s.as_str().trim().is_empty()) {
            return Err(McpError::invalid_params(
                "mobile swipe with x or y coordinates requires a non-empty screenshot_id",
                None,
            ));
        }
    }
    Ok(())
}

fn validate_mobile_action(action: &MobileAction) -> Result<(), McpError> {
    match action {
        MobileAction::Swipe {
            x,
            y,
            screenshot_id,
            ..
        } => validate_swipe_grounding(*x, *y, screenshot_id.as_ref()),
        MobileAction::Batch { steps, .. } => {
            for step in steps {
                if let MobileBatchStep::Swipe {
                    x,
                    y,
                    screenshot_id,
                    ..
                } = step
                {
                    validate_swipe_grounding(*x, *y, screenshot_id.as_ref())?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct ListTargetsParams {
    /// If true (default), lists only running apps alongside windows, browser tabs, and workspaces.
    pub running_only: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LaunchAppParams {
    /// Bundle ID, executable name, or path of the app to launch in background.
    pub app_id: String,
    /// Launch inside an isolated background workspace instead of host desktop.
    pub isolated: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ObserveParams {
    pub target: TargetId,
    /// "tree" | "image" | "full" (default "full").
    pub mode: Option<ObservationMode>,
    /// "compact" | "interactive" (default "compact").
    pub view: Option<ObservationView>,
    /// Prefixes: role:checkbox interactive:true dialog:true context:1; then literal text, A|B or re:pattern.
    pub filter: Option<String>,
    pub rect: Option<Rect>,
    pub disable_diff: Option<bool>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    /// Fast JPEG Q80 encoding (1280px max width, ~45KB, <4ms) via sliding burst stream.
    pub fast_jpeg: Option<bool>,
    /// None = auto ANE/WinRT OCR fallback when AX/UIA tree is sparse (< 6 interactive nodes); Some(true/false) forces or skips OCR.
    pub include_ocr: Option<bool>,
    /// Annotate screenshot with numbered Set-of-Mark badges `[N]` matching node refs.
    pub som: Option<bool>,
    /// Include nodes scrolled outside the viewport (default false when unfiltered, true when `filter` is set).
    pub include_offscreen: Option<bool>,
    /// Poll in tree mode up to `wait_for_ms` (max 30000) until `filter` matches (or disappears when `wait_gone: true`).
    pub wait_for_ms: Option<u64>,
    /// Invert `wait_for_ms` condition: wait until `filter` matches no nodes.
    pub wait_gone: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Settle {
    Stable,
    Quick,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct WaitOptions {
    pub settle: Option<Settle>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClickParams {
    pub target: TargetId,
    /// Desired AX checkbox/switch value; pass name (+role) or ref_id + snapshot_id.
    pub checked: Option<bool>,
    pub role: Option<String>,
    pub name: Option<String>,
    #[serde(alias = "ref")]
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub screenshot_id: Option<String>,
    pub selector: Option<String>,
    pub button: Option<MouseButton>,
    pub count: Option<u8>,
    pub hold_ms: Option<u64>,
    pub channel_pref: Option<ActionChannelPreference>,
    /// Return a fresh tree. settle:"stable" waits up to timeout_ms (default 1500).
    pub observe_after: Option<bool>,
    #[serde(flatten)]
    pub wait: WaitOptions,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TypeTextParams {
    pub target: TargetId,
    pub text: String,
    #[serde(alias = "ref")]
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub screenshot_id: Option<String>,
    pub selector: Option<String>,
    pub clear: Option<bool>,
    pub submit: Option<bool>,
    pub observe_after: Option<bool>,
    #[serde(flatten)]
    pub wait: WaitOptions,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetValueParams {
    pub target: TargetId,
    #[serde(alias = "ref")]
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub screenshot_id: Option<String>,
    pub selector: Option<String>,
    pub value: String,
    pub autosubmit: Option<bool>,
    pub observe_after: Option<bool>,
    #[serde(flatten)]
    pub wait: WaitOptions,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PasteParams {
    pub target: TargetId,
    pub text: String,
    pub format: Option<PasteFormat>,
    #[serde(alias = "ref")]
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub screenshot_id: Option<String>,
    pub selector: Option<String>,
    pub observe_after: Option<bool>,
    #[serde(flatten)]
    pub wait: WaitOptions,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PressKeyParams {
    pub target: TargetId,
    /// Key chord or space-separated sequence, e.g. "cmd+f" or "ctrl+a backspace".
    pub keys: String,
    pub observe_after: Option<bool>,
    #[serde(flatten)]
    pub wait: WaitOptions,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScrollParams {
    pub target: TargetId,
    #[serde(alias = "ref")]
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    /// Target X pixel coordinate in the referenced `screenshot_id` image.
    pub x: Option<f64>,
    /// Target Y pixel coordinate in the referenced `screenshot_id` image.
    pub y: Option<f64>,
    /// Fresh `screenshot_id` from `observe` (required when passing `x` and `y`).
    pub screenshot_id: Option<String>,
    pub selector: Option<String>,
    /// Explicit scroll direction: `"up"` (toward top/newer items), `"down"` (toward bottom/older items), `"left"`, or `"right"`. Recommended to avoid sign ambiguity.
    pub direction: Option<String>,
    /// Pages to scroll: positive (`+1`) scrolls UP toward top; negative (`-1`, default) scrolls DOWN toward bottom.
    pub page: Option<f64>,
    /// Horizontal pixel delta (DOM `deltaX` convention: `-dx` left, `+dx` right).
    pub dx: Option<f64>,
    /// Vertical pixel delta (DOM `deltaY` convention across desktop & browser: `-dy` scrolls UP toward top, `+dy` scrolls DOWN toward bottom).
    pub dy: Option<f64>,
    #[serde(default)]
    pub channel_pref: Option<ActionChannelPreference>,
    pub observe_after: Option<bool>,
    #[serde(flatten)]
    pub wait: WaitOptions,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SelectParams {
    pub target: TargetId,
    #[serde(alias = "ref")]
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub selector: Option<String>,
    pub value: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DragParams {
    pub target: TargetId,
    pub from: Point,
    pub to: Point,
    pub screenshot_id: String,
    pub steps: Option<u16>,
    #[serde(default)]
    pub channel_pref: Option<ActionChannelPreference>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MobileParams {
    #[serde(flatten)]
    pub action: MobileAction,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BrowserTabParams {
    #[serde(flatten)]
    pub action: BrowserTabAction,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BrowserEvalParams {
    pub target: TargetId,
    /// JavaScript expression evaluated inside an isolated world (no Runtime.enable leak).
    pub code: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkspaceParams {
    #[serde(flatten)]
    pub action: WorkspaceAction,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunScriptParams {
    /// JavaScript code executed in embedded QuickJS kernel with `anycu` async SDK.
    pub code: String,
    /// "persistent" (default) or "cell" (lock-free parallel execution).
    pub scope: Option<String>,
    /// Execution timeout in milliseconds (default 30000, max 45000).
    pub timeout_ms: Option<u64>,
    /// Optional isolated persistent session ID (defaults to "default"; distinct IDs run in parallel).
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ResetScriptParams {
    /// Optional persistent session ID to reset; omit to reset all persistent sessions.
    #[serde(default)]
    pub session_id: Option<String>,
}

#[tool_router]
impl AnyCuMcpServer {
    #[tool(description = "List running apps, desktop windows, connected browser tabs, isolated workspaces, and mobile devices/emulators.")]
    pub async fn list_targets(
        &self,
        Parameters(p): Parameters<ListTargetsParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ListTargets {
                running_only: p.running_only.unwrap_or(true),
            })
            .await?;
        daemon_result(&resp)
    }

    #[tool(description = "Launch an app in the background without stealing focus, or inside an isolated workspace.")]
    async fn launch_app(
        &self,
        Parameters(p): Parameters<LaunchAppParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::LaunchApp {
                app_id: p.app_id,
                isolated: p.isolated.unwrap_or(false),
            })
            .await?;
        daemon_result(&resp)
    }

    #[tool(description = "Observe a desktop window, browser tab, or mobile device/emulator (UI tree + diff + occlusion-safe screenshot). Returns snapshot_id and screenshot_id for grounded actions.")]
    pub async fn observe(
        &self,
        Parameters(p): Parameters<ObserveParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::Observe {
                target: p.target,
                mode: p.mode.unwrap_or_default(),
                view: p.view.unwrap_or_default(),
                filter: p.filter,
                rect: p.rect,
                disable_diff: p.disable_diff.unwrap_or(false),
                offset: p.offset.unwrap_or(0),
                limit: p.limit.unwrap_or(300),
                fast_jpeg: p.fast_jpeg.unwrap_or(false),
                include_ocr: p.include_ocr,
                som: p.som.unwrap_or(false),
                include_offscreen: p.include_offscreen,
                wait_for_ms: p.wait_for_ms,
                wait_gone: p.wait_gone.unwrap_or(false),
            })
            .await?;

        match resp {
            DaemonResponse::Observed(mut obs) => {
                let img = obs.image_png_base64.take();
                if obs.observation.is_some() {
                    obs.tree = None;
                }
                let mime = obs
                    .image_mime
                    .clone()
                    .unwrap_or_else(|| "image/png".to_string());
                let mut blocks = Vec::new();
                let summary = serde_json::to_string(&obs)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                blocks.push(ContentBlock::text(summary));
                if let Some(b64) = img
                    && !b64.is_empty()
                {
                    blocks.push(ContentBlock::image(b64, mime));
                }
                Ok(CallToolResult::success(blocks))
            }
            other => daemon_result(&other),
        }
    }

    #[tool(description = "Click a grounded UI/DOM/mobile element by ref_id+snapshot_id, x+y+screenshot_id, or selector without moving physical mouse or stealing focus.")]
    pub async fn click(
        &self,
        Parameters(p): Parameters<ClickParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = if p.name.is_some() || p.role.is_some() {
            if p.ref_id.is_some()
                || p.snapshot_id.is_some()
                || p.x.is_some()
                || p.y.is_some()
                || p.screenshot_id.is_some()
                || p.selector.is_some()
                || p.name.as_deref().is_none_or(|s| s.trim().is_empty())
            {
                return Err(McpError::invalid_params(
                    "use one exact name (+role) or one grounded locator",
                    None,
                ));
            }
            TargetLocator::Semantic {
                role: p.role,
                name: p.name,
                label: None,
                placeholder: None,
                css: None,
            }
        } else {
            build_locator(
                p.ref_id,
                p.snapshot_id,
                p.x,
                p.y,
                p.screenshot_id,
                p.selector,
            )?
        };
        let target_for_obs = p.target.clone();
        let request = if let Some(checked) = p.checked {
            if p.count.unwrap_or(1) != 1
                || p.button.unwrap_or_default() != MouseButton::Left
                || p.hold_ms.is_some()
            {
                return Err(McpError::invalid_params(
                    "checked requires a single default left click",
                    None,
                ));
            }
            DaemonRequest::Check {
                target: p.target,
                locator,
                checked,
                channel_pref: p.channel_pref.unwrap_or_default(),
            }
        } else {
            DaemonRequest::ExecuteAction {
                request: ActionRequest::Click {
                    target: p.target,
                    locator,
                    button: p.button.unwrap_or_default(),
                    count: p.count.unwrap_or(1),
                    hold_ms: p.hold_ms.unwrap_or(35),
                    channel_pref: p.channel_pref.unwrap_or_default(),
                },
            }
        };
        let resp = self.call_daemon(request).await?;
        self.finish_action_response(
            target_for_obs,
            resp,
            p.observe_after,
            p.wait,
            p.checked.is_none(),
        )
        .await
    }

    #[tool(description = "Type text in the background into a grounded target or current target focus.")]
    pub async fn type_text(
        &self,
        Parameters(p): Parameters<TypeTextParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = if p.ref_id.is_some()
            || p.snapshot_id.is_some()
            || p.x.is_some()
            || p.y.is_some()
            || p.screenshot_id.is_some()
            || p.selector.is_some()
        {
            Some(build_locator(
                p.ref_id,
                p.snapshot_id,
                p.x,
                p.y,
                p.screenshot_id,
                p.selector,
            )?)
        } else {
            None
        };
        let target_for_obs = p.target.clone();
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::TypeText {
                    target: p.target,
                    locator,
                    text: p.text,
                    clear: p.clear.unwrap_or(false),
                    submit: p.submit.unwrap_or(false),
                },
            })
            .await?;
        self.finish_action_response(target_for_obs, resp, p.observe_after, p.wait, false)
            .await
    }

    #[tool(description = "Directly replace value of a grounded input/control via AX/UIA/DOM without typing keystrokes.")]
    async fn set_value(
        &self,
        Parameters(p): Parameters<SetValueParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = build_locator(
            p.ref_id,
            p.snapshot_id,
            p.x,
            p.y,
            p.screenshot_id,
            p.selector,
        )?;
        let target_for_obs = p.target.clone();
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::SetValue {
                    target: p.target,
                    locator,
                    value: p.value,
                    autosubmit: p.autosubmit.unwrap_or(false),
                },
            })
            .await?;
        self.finish_action_response(target_for_obs, resp, p.observe_after, p.wait, false)
            .await
    }

    #[tool(description = "Clipboard-guarded background paste supporting Unicode/CJK/Markdown/HTML/files without overwriting user's newer copies. Optionally focuses a grounded ref or (x, y, screenshot_id) point before pasting.")]
    async fn paste(
        &self,
        Parameters(p): Parameters<PasteParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = if p.ref_id.is_some()
            || p.snapshot_id.is_some()
            || p.x.is_some()
            || p.y.is_some()
            || p.screenshot_id.is_some()
            || p.selector.is_some()
        {
            Some(build_locator(
                p.ref_id,
                p.snapshot_id,
                p.x,
                p.y,
                p.screenshot_id,
                p.selector,
            )?)
        } else {
            None
        };
        let format = p.format.unwrap_or_default();
        let text = if format == PasteFormat::Files {
            stage_paste_files_for_daemon(&p.text)
        } else {
            p.text
        };
        let target_for_obs = p.target.clone();
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Paste {
                    target: p.target,
                    locator,
                    text,
                    format,
                },
            })
            .await?;
        self.finish_action_response(target_for_obs, resp, p.observe_after, p.wait, false)
            .await
    }

    #[tool(description = "Send keyboard shortcuts or key sequences (e.g. 'cmd+f' or 'ctrl+a backspace') to a background target.")]
    pub async fn press_key(
        &self,
        Parameters(p): Parameters<PressKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        let target_for_obs = p.target.clone();
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::PressKey {
                    target: p.target,
                    keys: p.keys,
                },
            })
            .await?;
        self.finish_action_response(target_for_obs, resp, p.observe_after, p.wait, false)
            .await
    }

    #[tool(description = "Scroll a background window, browser tab, or mobile device (`direction: 'up'|'down'|'left'|'right'`, `page: +1 up / -1 down`, or `dy: -px up / +px down`), optionally at a grounded ref or (x, y, screenshot_id) point. Supports `channel_pref` (e.g. 'bg_msg' on linked emulators).")]
    pub async fn scroll(
        &self,
        Parameters(p): Parameters<ScrollParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = if p.ref_id.is_some()
            || p.snapshot_id.is_some()
            || p.x.is_some()
            || p.y.is_some()
            || p.screenshot_id.is_some()
            || p.selector.is_some()
        {
            Some(build_locator(
                p.ref_id,
                p.snapshot_id,
                p.x,
                p.y,
                p.screenshot_id,
                p.selector,
            )?)
        } else {
            None
        };
        let (page, dx, dy) =
            normalize_scroll_axes(p.direction.as_deref(), p.page, p.dx, p.dy)
                .map_err(|msg| McpError::invalid_params(msg, None))?;
        let target_for_obs = p.target.clone();
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Scroll {
                    target: p.target,
                    locator,
                    page,
                    dx,
                    dy,
                    channel_pref: p.channel_pref.unwrap_or_default(),
                },
            })
            .await?;
        self.finish_action_response(target_for_obs, resp, p.observe_after, p.wait, false)
            .await
    }

    #[tool(description = "Select an option or item on a grounded control.")]
    async fn select(
        &self,
        Parameters(p): Parameters<SelectParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = build_locator(p.ref_id, p.snapshot_id, None, None, None, p.selector)?;
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Select {
                    target: p.target,
                    locator,
                    value: p.value,
                },
            })
            .await?;
        daemon_result(&resp)
    }

    #[tool(description = "Drag between screenshot coordinates on a grounded target. Supports `channel_pref` (e.g. 'bg_msg' on linked emulators).")]
    pub async fn drag(
        &self,
        Parameters(p): Parameters<DragParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Drag {
                    target: p.target,
                    from: p.from,
                    to: p.to,
                    screenshot_id: ScreenshotId(p.screenshot_id),
                    steps: p.steps.unwrap_or(12),
                    channel_pref: p.channel_pref.unwrap_or_default(),
                },
            })
            .await?;
        daemon_result(&resp)
    }

    #[tool(description = "Manage and control mobile devices & Android/iOS emulators (connect/disconnect ADB, launch_emulator, link_window, apps, open_url, press_button, swipe, orientation/fold/location/clipboard, logs/crashes/recording, and grounded batch).")]
    pub async fn mobile(
        &self,
        Parameters(p): Parameters<MobileParams>,
    ) -> Result<CallToolResult, McpError> {
        validate_mobile_action(&p.action)?;
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Mobile {
                    mobile_action: p.action,
                },
            })
            .await?;
        daemon_result(&resp)
    }

    #[tool(
        description = "Manage background tabs. open/attach return target. goto/reload: wait_for_settle:true waits for network and DOM quiet; check data.settled, data.timed_out."
    )]
    async fn browser_tab(
        &self,
        Parameters(p): Parameters<BrowserTabParams>,
    ) -> Result<CallToolResult, McpError> {
        let wants_native = matches!(
            &p.action,
            BrowserTabAction::Open { profile, .. } | BrowserTabAction::Attach { profile, .. }
                if profile.as_deref().is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "native" | "main"))
                    || (profile.is_none()
                        && std::env::var("ANYCU_BROWSER_MODE")
                            .map(|v| v.eq_ignore_ascii_case("native"))
                            .unwrap_or(false))
        );
        if wants_native {
            self.sync_native_browser_hint_if_available().await;
        }
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::BrowserTab {
                    tab_action: p.action,
                },
            })
            .await?;
        daemon_result(&resp)
    }

    #[tool(description = "Evaluate JavaScript inside an isolated world in a browser tab without triggering Runtime.enable anti-bot leaks.")]
    async fn browser_eval(
        &self,
        Parameters(p): Parameters<BrowserEvalParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::BrowserEval {
                    target: p.target,
                    code: p.code,
                },
            })
            .await?;
        daemon_result(&resp)
    }

    #[tool(description = "Create, list, launch into, or stop isolated background workspaces for stubborn desktop apps.")]
    async fn workspace(
        &self,
        Parameters(p): Parameters<WorkspaceParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Workspace {
                    workspace_action: p.action,
                },
            })
            .await?;
        daemon_result(&resp)
    }

    #[tool(description = "Inspect anyCu runtime version, OS permissions status, connected stealth browsers, and zero-hijack enforcement status.")]
    pub async fn service_info(&self) -> Result<CallToolResult, McpError> {
        self.sync_native_browser_hint_if_available().await;
        let resp = self.call_daemon(DaemonRequest::ServiceInfo).await?;
        daemon_result(&resp)
    }

    #[tool(description = "Run multi-step async JavaScript inside the embedded QuickJS kernel with `anycu` SDK and automatic `_meta.receipts` auditing.")]
    pub async fn run_script(
        &self,
        Parameters(p): Parameters<RunScriptParams>,
    ) -> Result<CallToolResult, McpError> {
        match p.scope.as_deref() {
            None | Some("persistent") | Some("cell") => {}
            Some(other) => {
                return Err(McpError::invalid_params(
                    format!("invalid script scope `{other}`: expected \"persistent\" or \"cell\""),
                    None,
                ));
            }
        }
        if p.code.contains("native")
            || std::env::var("ANYCU_BROWSER_MODE")
                .map(|v| v.eq_ignore_ascii_case("native"))
                .unwrap_or(false)
        {
            self.sync_native_browser_hint_if_available().await;
        }
        let resp = self
            .call_daemon(DaemonRequest::RunScript {
                code: p.code,
                scope: p.scope,
                timeout_ms: p.timeout_ms,
                session_id: p.session_id,
            })
            .await?;

        match resp {
            DaemonResponse::ScriptResult {
                ok,
                console,
                value,
                images_png_base64,
                meta,
                error,
            } => {
                let mut blocks = Vec::new();
                let payload = serde_json::json!({
                    "ok": ok,
                    "console": console,
                    "value": value,
                    "error": error,
                    "_meta": meta,
                });
                blocks.push(ContentBlock::text(
                    serde_json::to_string_pretty(&payload).unwrap_or_default(),
                ));
                for b64 in images_png_base64 {
                    if let Some((clean_b64, mime)) = sanitize_inline_image_base64(&b64) {
                        blocks.push(ContentBlock::image(clean_b64, mime));
                    }
                }
                if ok {
                    Ok(CallToolResult::success(blocks))
                } else {
                    Ok(CallToolResult::error(blocks))
                }
            }
            other => daemon_result(&other),
        }
    }

    #[tool(description = "Reset persistent QuickJS script kernel state (all sessions, or one `session_id`).")]
    pub async fn reset_script(
        &self,
        Parameters(p): Parameters<ResetScriptParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ResetScript {
                session_id: p.session_id,
            })
            .await?;
        daemon_result(&resp)
    }
}

#[tool_handler]
impl ServerHandler for AnyCuMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("anycu", env!("CARGO_PKG_VERSION")))
        .with_instructions(MCP_INSTRUCTIONS)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult::with_all_items(vec![
            Resource::new("anycu://guide", "anyCu Agent Guide")
                .with_description("Complete guide for anyCu 4-channel zero-hijack automation & QuickJS SDK")
                .with_mime_type("text/markdown"),
            Resource::new("anycu://status", "anyCu Live Status")
                .with_description("Current OS permissions, paused state, and connected stealth browser count")
                .with_mime_type("application/json"),
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        match request.uri.as_str() {
            "anycu://guide" => Ok(ReadResourceResult::new(vec![
                ResourceContents::TextResourceContents {
                    uri: request.uri,
                    mime_type: Some("text/markdown".into()),
                    text: MCP_GUIDE_MARKDOWN.into(),
                    meta: None,
                },
            ])
            .into()),
            "anycu://status" => {
                let info = self.call_daemon(DaemonRequest::ServiceInfo).await?;
                let text = serde_json::to_string_pretty(&info)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                Ok(ReadResourceResult::new(vec![
                    ResourceContents::TextResourceContents {
                        uri: request.uri,
                        mime_type: Some("application/json".into()),
                        text,
                        meta: None,
                    },
                ])
                .into())
            }
            other => Err(McpError::resource_not_found(other.to_string(), None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use anycu_core::sanitize_inline_image_base64;

    #[test]
    fn mcp_script_image_sanitizer_strips_data_uri_infers_magic_mime_and_drops_garbage() {
        assert_eq!(
            sanitize_inline_image_base64("data:image/jpeg;base64,/9j/4AAQ"),
            Some(("/9j/4AAQ".to_string(), "image/jpeg"))
        );
        assert_eq!(
            sanitize_inline_image_base64("/9j/4AAQ"),
            Some(("/9j/4AAQ".to_string(), "image/jpeg"))
        );
        assert_eq!(
            sanitize_inline_image_base64("iVBORw0KGgo="),
            Some(("iVBORw0KGgo=".to_string(), "image/png"))
        );
        assert_eq!(
            sanitize_inline_image_base64("UklGRh4="),
            Some(("UklGRh4=".to_string(), "image/webp"))
        );
        assert_eq!(sanitize_inline_image_base64("截图失败"), None);
        assert_eq!(sanitize_inline_image_base64("not-a-valid-image"), None);
        assert_eq!(sanitize_inline_image_base64("   "), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn stage_paste_files_preserves_cjk_basename_and_leaves_unprotected_paths_untouched() {
        let base = std::env::temp_dir().join(format!("anycu_stage_test_{}", std::process::id()));
        let fake_home = base.join("home");
        let downloads = fake_home.join("Downloads");
        let outside = base.join("outside");
        let staging_root = fake_home.join(".anycu").join("paste-staging");
        std::fs::create_dir_all(&downloads).expect("create fake Downloads");
        std::fs::create_dir_all(&outside).expect("create outside dir");

        let protected_file = downloads.join("交友与维持长期友谊最佳实践教学指南.docx");
        let outside_file = outside.join("plain.txt");
        std::fs::write(&protected_file, b"docx payload").expect("write protected file");
        std::fs::write(&outside_file, b"outside payload").expect("write outside file");

        // Single protected file -> staged copy with identical CJK basename
        let staged_single = super::stage_paste_files_with_roots(
            &protected_file.to_string_lossy(),
            Some(&fake_home),
            Some(&staging_root),
        );
        let staged_path = std::path::PathBuf::from(&staged_single);
        assert!(staged_path.starts_with(&staging_root));
        assert_eq!(
            staged_path.file_name().and_then(|n| n.to_str()),
            Some("交友与维持长期友谊最佳实践教学指南.docx")
        );
        assert_eq!(
            std::fs::read(&staged_path).expect("read staged file"),
            b"docx payload"
        );

        // JSON array containing protected + unprotected files -> only protected path staged
        let json_in = serde_json::to_string(&vec![
            protected_file.to_string_lossy().to_string(),
            outside_file.to_string_lossy().to_string(),
        ])
        .expect("serialize json input");
        let staged_json = super::stage_paste_files_with_roots(
            &json_in,
            Some(&fake_home),
            Some(&staging_root),
        );
        let parsed: Vec<String> = serde_json::from_str(&staged_json).expect("parse json output");
        assert_eq!(parsed.len(), 2);
        assert!(std::path::Path::new(&parsed[0]).starts_with(&staging_root));
        assert_eq!(parsed[1], outside_file.to_string_lossy());

        // Single unprotected file -> untouched
        let untouched = super::stage_paste_files_with_roots(
            &outside_file.to_string_lossy(),
            Some(&fake_home),
            Some(&staging_root),
        );
        assert_eq!(untouched, outside_file.to_string_lossy());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn mcp_observe_slims_duplicate_tree_while_run_script_keeps_find_nodes() {
        use std::sync::Arc;
        use anycu_core::{
            ObservationMode, ObservationView, TargetId, UiNode, UiTree,
        };
        use anycu_daemon::AnyCuEngine;
        use anycu_platform::{DesktopBackend, DesktopObserveData, PlatformError};
        use rmcp::handler::server::wrapper::Parameters;

        struct StubDesktop;

        #[async_trait::async_trait]
        impl DesktopBackend for StubDesktop {
            async fn list_apps(&self, _: bool) -> Result<Vec<anycu_core::AppInfo>, PlatformError> {
                Ok(Vec::new())
            }
            async fn list_windows(&self, _: Option<&str>) -> Result<Vec<anycu_core::WindowInfo>, PlatformError> {
                Ok(Vec::new())
            }
            async fn launch_app_background(&self, _: &str) -> Result<(), PlatformError> {
                Ok(())
            }
            async fn observe_window(
                &self,
                _: u32,
                _: u64,
                mode: ObservationMode,
                _: Option<anycu_core::Rect>,
                _: bool,
            ) -> Result<DesktopObserveData, PlatformError> {
                let tree = if matches!(mode, ObservationMode::Tree | ObservationMode::Full) {
                    Some(UiTree {
                        title: "StubWin".into(),
                        url: None,
                        roots: vec![UiNode {
                            ref_id: "e1".into(),
                            role: "AXWindow".into(),
                            name: Some("StubWin".into()),
                            value: None,
                            description: None,
                            url: None,
                            identifier: None,
                            placeholder: None,
                            bounds: Some(anycu_core::Rect { x: 0.0, y: 0.0, width: 400.0, height: 300.0 }),
                            enabled: true,
                            focused: false,
                            checked: None,
                            actions: vec![],
                            children: vec![UiNode {
                                ref_id: "e2".into(),
                                role: "AXButton".into(),
                                name: Some("SendBtn".into()),
                                value: None,
                                description: None,
                                url: None,
                                identifier: None,
                                placeholder: None,
                                bounds: Some(anycu_core::Rect { x: 100.0, y: 100.0, width: 80.0, height: 30.0 }),
                                enabled: true,
                                focused: false,
                                checked: None,
                                actions: vec!["AXPress".into()],
                                children: vec![],
                                backend_key: Some("0.0".into()),
                            }],
                            backend_key: Some("0".into()),
                        }],
                    })
                } else {
                    None
                };
                Ok(DesktopObserveData {
                    capture: None,
                    tree,
                    png_bytes: None,
                    image_mime: None,
                    rgba_bytes: None,
                    width: 400,
                    height: 300,
                    screen_locked: false,
                    window_minimized: false,
                    timings: None,
                })
            }
            async fn capture_window_preview(&self, _: u32, _: u64, _: u32) -> Result<anycu_platform::DesktopPreviewFrame, PlatformError> {
                Err(PlatformError::NotFound("unused".into()))
            }
            async fn execute_action(
                &self,
                _: &anycu_core::ActionRequest,
                _: Option<&str>,
                _: Option<anycu_core::Rect>,
            ) -> anycu_core::ActionReceipt {
                anycu_core::ActionReceipt::success(anycu_core::ChannelKind::Ax, 1, true)
            }
            fn check_permissions(&self) -> anycu_core::SystemPermissionsReport {
                anycu_core::SystemPermissionsReport::default()
            }
            async fn probe_permission_live(&self, _: anycu_core::PermissionKind) -> (bool, String) {
                (true, "ok".into())
            }
            fn open_permission_settings(&self, _: anycu_core::PermissionKind) -> Result<(), PlatformError> {
                Ok(())
            }
            fn request_system_permission(&self, _: anycu_core::PermissionKind) -> bool {
                true
            }
            fn is_system_settings_active(&self) -> bool {
                false
            }
            fn is_screen_locked(&self) -> bool {
                false
            }
            fn window_bounds(&self, _: u64) -> Option<anycu_core::Rect> {
                Some(anycu_core::Rect { x: 0.0, y: 0.0, width: 400.0, height: 300.0 })
            }
        }

        let engine = AnyCuEngine::new(
            Arc::new(StubDesktop),
            Arc::new(anycu_browser::BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
        );
        let server = super::AnyCuMcpServer::new(Arc::new(super::InProcessDaemonClient::new(engine)));
        let target = TargetId::DesktopWindow {
            app_id: "com.example.stub".into(),
            pid: 99,
            window_id: 1,
        };

        // 1) MCP `observe` keeps compact `observation` and omits redundant `tree`.
        let obs_res = server
            .observe(Parameters(super::ObserveParams {
                target: target.clone(),
                mode: Some(ObservationMode::Tree),
                view: Some(ObservationView::Compact),
                filter: None,
                rect: None,
                disable_diff: None,
                offset: None,
                limit: None,
                fast_jpeg: None,
                include_ocr: None,
                som: None,
                include_offscreen: None,
                wait_for_ms: None,
                wait_gone: None,
            }))
            .await
            .unwrap();
        let text = obs_res.content[0].as_text().unwrap().text.as_str();
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        assert!(parsed.get("observation").is_some());
        assert!(parsed.get("tree").is_none(), "MCP observe should omit redundant tree JSON: {text}");

        // 2) `run_script` still receives `obs.tree` so `anycu.findNodes` works identically.
        let script_res = server
            .run_script(Parameters(super::RunScriptParams {
                code: r#"
                    const obs = await anycu.observe({
                        target: { kind: 'desktop_window', app_id: 'com.example.stub', pid: 99, window_id: 1 },
                        mode: 'tree'
                    });
                    return anycu.findNodes(obs, { name: 'SendBtn' }).map(n => n.ref_id);
                "#
                .into(),
                scope: Some("cell".into()),
                timeout_ms: Some(3000),
                session_id: None,
            }))
            .await
            .unwrap();
        let script_json: serde_json::Value =
            serde_json::from_str(&script_res.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(script_json["value"], serde_json::json!(["e2"]));

        // 3) `observe_after: true` on action returns compact `after_observe` with `snapshot_id` & no raw `tree`.
        let obs_parsed = parsed;
        let snap_id = obs_parsed["snapshot_id"].as_str().unwrap().to_string();
        let click_plain = server
            .click(Parameters(super::ClickParams {
                target: target.clone(),
                checked: None,
                role: None,
                name: None,
                wait: Default::default(),
                ref_id: Some("e2".into()),
                snapshot_id: Some(snap_id.clone()),
                x: None,
                y: None,
                screenshot_id: None,
                selector: None,
                button: None,
                count: None,
                hold_ms: None,
                channel_pref: None,
                observe_after: Some(false),
            }))
            .await
            .unwrap();
        let plain_json: serde_json::Value =
            serde_json::from_str(&click_plain.content[0].as_text().unwrap().text).unwrap();
        assert!(plain_json.get("after_observe").is_none());

        let guarded = server
            .click(Parameters(
                serde_json::from_value(serde_json::json!({
                    "target":target, "ref_id":"e2", "snapshot_id":snap_id, "checked":true
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        let guarded: serde_json::Value =
            serde_json::from_str(&guarded.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(
            guarded["resp"], "error",
            "never turn check on a button into a click"
        );

        let stable = server
            .click(Parameters(
                serde_json::from_value(serde_json::json!({
                    "target":target, "ref_id":"e2", "snapshot_id":snap_id,
                    "observe_after":true, "settle":"stable", "timeout_ms":1200
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        let stable: serde_json::Value =
            serde_json::from_str(&stable.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(stable["after_observe"]["settle"]["settled"], true);

        let mut uncertain = anycu_core::ActionReceipt::failure(
            anycu_core::ChannelKind::Ax,
            20,
            anycu_core::ActionErrorCode::BackgroundDeliveryUnsupported,
            "AX reply lost",
        );
        uncertain.data = Some(serde_json::json!({"delivery_unknown": true}));
        let observed_res = server
            .finish_action_response(
                target.clone(),
                super::DaemonResponse::Action(uncertain),
                Some(true),
                Default::default(),
                false,
            )
            .await
            .unwrap();
        assert_eq!(observed_res.is_error, Some(true));
        let observed: serde_json::Value =
            serde_json::from_str(&observed_res.content[0].as_text().unwrap().text).unwrap();
        assert!(observed["after_observe"]["snapshot_id"].is_string());
        assert_eq!(observed["ok"], false);
        assert_ne!(observed["data"]["delivered"], true);

        let click_with_obs = server
            .click(Parameters(super::ClickParams {
                target,
                checked: None,
                role: None,
                name: None,
                wait: Default::default(),
                ref_id: Some("e2".into()),
                snapshot_id: Some(snap_id),
                x: None,
                y: None,
                screenshot_id: None,
                selector: None,
                button: None,
                count: None,
                hold_ms: None,
                channel_pref: None,
                observe_after: Some(true),
            }))
            .await
            .unwrap();
        let obs_after_json: serde_json::Value =
            serde_json::from_str(&click_with_obs.content[0].as_text().unwrap().text).unwrap();
        assert!(obs_after_json["after_observe"]["snapshot_id"].as_str().is_some());
        assert!(obs_after_json["after_observe"]["observation"]["tree_text"].as_str().is_some());
        assert!(obs_after_json["after_observe"].get("tree").is_none());

        // 4) Non-toggle click promotes verified=true when settle reports change; pending/text do not.
        struct ChangedSettleClient;
        #[async_trait::async_trait]
        impl super::DaemonClient for ChangedSettleClient {
            async fn send(&self, req: super::DaemonRequest) -> Result<super::DaemonResponse, String> {
                match req {
                    super::DaemonRequest::WaitSettled { .. } => {
                        let mut r = anycu_core::ActionReceipt::success(anycu_core::ChannelKind::Ax, 105, true);
                        r.data = Some(serde_json::json!({"settled": true, "changed": true, "visual_changed": true}));
                        Ok(super::DaemonResponse::Action(r))
                    }
                    super::DaemonRequest::Observe { target, .. } => Ok(super::DaemonResponse::Observed(Box::new(
                        anycu_core::ObserveResult {
                            target,
                            channel: anycu_core::ChannelKind::Ax,
                            snapshot_id: Some(anycu_core::SnapshotId("snap_after".into())),
                            screenshot_id: None,
                            observation: Some(anycu_core::ObservationOutput {
                                tree_text: "- Button \"Run\" [ref=e1]".into(),
                                total_lines: 1,
                                offset: 0,
                                limit: 100,
                                has_more: false,
                                next_offset: None,
                                truncated: false,
                                diff: None,
                            }),
                            tree: None,
                            image_png_base64: None,
                            image_mime: None,
                            image_width: None,
                            image_height: None,
                            screen_bounds: None,
                            window_bounds: None,
                            image_bounds: None,
                            scale_factor: None,
                            tree_space: Some("window_pt".into()),
                            dirty_roi_norm: None,
                            screen_locked: false,
                            window_minimized: false,
                            wait_matched: None,
                        },
                    ))),
                    _ => Err("unexpected".into()),
                }
            }
        }
        let promo_server = super::AnyCuMcpServer::new(Arc::new(ChangedSettleClient));
        let dummy_target = anycu_core::TargetId::DesktopWindow {
            app_id: "xunpu.exe".into(),
            pid: 1,
            window_id: 2,
        };
        let mut unverified_click = anycu_core::ActionReceipt::success(anycu_core::ChannelKind::BgMsg, 221, false);
        unverified_click.delivery_note = Some("delivered via PostMessageW".into());
        let promoted_res = promo_server
            .finish_action_response(
                dummy_target.clone(),
                super::DaemonResponse::Action(unverified_click.clone()),
                Some(true),
                Default::default(),
                true,
            )
            .await
            .unwrap();
        let promoted: serde_json::Value =
            serde_json::from_str(&promoted_res.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(promoted["verified"], true);
        assert!(promoted["delivery_note"].as_str().unwrap().contains("confirmed by post-action settle/observe change"));

        // Toggle / pending must NOT promote.
        let mut pending_toggle = unverified_click.clone();
        pending_toggle.data = Some(serde_json::json!({"pending": true}));
        let not_promoted_pending = promo_server
            .finish_action_response(
                dummy_target.clone(),
                super::DaemonResponse::Action(pending_toggle),
                Some(true),
                Default::default(),
                true,
            )
            .await
            .unwrap();
        let not_promoted_pending: serde_json::Value =
            serde_json::from_str(&not_promoted_pending.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(not_promoted_pending["verified"], false);

        // Text actions (can_promote_verified=false) must NOT promote.
        let not_promoted_text = promo_server
            .finish_action_response(
                dummy_target,
                super::DaemonResponse::Action(unverified_click),
                Some(true),
                Default::default(),
                false,
            )
            .await
            .unwrap();
        let not_promoted_text: serde_json::Value =
            serde_json::from_str(&not_promoted_text.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(not_promoted_text["verified"], false);

        // ObserveParams deserializes new optional fields cleanly.
        let obs_params: super::ObserveParams = serde_json::from_value(serde_json::json!({
            "target": { "kind": "desktop_window", "app_id": "a", "pid": 1, "window_id": 2 },
            "filter": "Done",
            "include_offscreen": true,
            "wait_for_ms": 2000,
            "wait_gone": true
        }))
        .unwrap();
        assert_eq!(obs_params.include_offscreen, Some(true));
        assert_eq!(obs_params.wait_for_ms, Some(2000));
        assert_eq!(obs_params.wait_gone, Some(true));
    }

    #[test]
    fn ref_alias_and_daemon_result_error_mapping() {
        use anycu_core::{ActionErrorCode, ActionReceipt, ChannelKind, DaemonResponse};

        let tt: super::TypeTextParams = serde_json::from_value(serde_json::json!({
            "target": { "kind": "desktop_window", "app_id": "a", "pid": 1, "window_id": 2 },
            "text": "hi",
            "ref": "e7",
            "snapshot_id": "snap_1"
        }))
        .expect("type_text should accept ref alias");
        assert_eq!(tt.ref_id.as_deref(), Some("e7"));
        assert_eq!(tt.snapshot_id.as_deref(), Some("snap_1"));

        let sv: super::SetValueParams = serde_json::from_value(serde_json::json!({
            "target": { "kind": "desktop_window", "app_id": "a", "pid": 1, "window_id": 2 },
            "ref": "e2", "snapshot_id": "s", "value": "v"
        }))
        .unwrap();
        assert_eq!(sv.ref_id.as_deref(), Some("e2"));
        let pa: super::PasteParams = serde_json::from_value(serde_json::json!({
            "target": { "kind": "desktop_window", "app_id": "a", "pid": 1, "window_id": 2 },
            "ref": "e3", "snapshot_id": "s", "text": "t"
        }))
        .unwrap();
        assert_eq!(pa.ref_id.as_deref(), Some("e3"));
        let sc: super::ScrollParams = serde_json::from_value(serde_json::json!({
            "target": { "kind": "desktop_window", "app_id": "a", "pid": 1, "window_id": 2 },
            "ref": "e4", "snapshot_id": "s"
        }))
        .unwrap();
        assert_eq!(sc.ref_id.as_deref(), Some("e4"));
        let sel: super::SelectParams = serde_json::from_value(serde_json::json!({
            "target": { "kind": "desktop_window", "app_id": "a", "pid": 1, "window_id": 2 },
            "ref": "e5", "snapshot_id": "s", "value": "opt"
        }))
        .unwrap();
        assert_eq!(sel.ref_id.as_deref(), Some("e5"));

        // Conflicting locators must be rejected with invalid_params.
        let conflict_ref_xy = super::build_locator(
            Some("e1".into()),
            Some("s1".into()),
            Some(10.0),
            Some(20.0),
            None,
            None,
        );
        assert_eq!(
            conflict_ref_xy.unwrap_err().code,
            rmcp::model::ErrorCode::INVALID_PARAMS
        );
        let conflict_ids = super::build_locator(
            None,
            Some("s1".into()),
            None,
            None,
            Some("img1".into()),
            None,
        );
        assert_eq!(
            conflict_ids.unwrap_err().code,
            rmcp::model::ErrorCode::INVALID_PARAMS
        );

        let err_resp = DaemonResponse::Error {
            code: ActionErrorCode::StaleSnapshot,
            message: "stale".into(),
            missing_permission: None,
            suggested_action: None,
        };
        assert_eq!(super::daemon_result(&err_resp).unwrap().is_error, Some(true));

        let ack_fail = DaemonResponse::Ack {
            ok: false,
            message: Some("no".into()),
        };
        assert_eq!(super::daemon_result(&ack_fail).unwrap().is_error, Some(true));

        let ack_ok = DaemonResponse::Ack {
            ok: true,
            message: None,
        };
        assert_eq!(super::daemon_result(&ack_ok).unwrap().is_error, Some(false));

        let action_fail = DaemonResponse::Action(ActionReceipt::failure(
            ChannelKind::Ax,
            5,
            ActionErrorCode::TargetNotFound,
            "missing",
        ));
        assert_eq!(super::daemon_result(&action_fail).unwrap().is_error, Some(true));

        let action_ok = DaemonResponse::Action(ActionReceipt::success(ChannelKind::Ax, 5, true));
        assert_eq!(super::daemon_result(&action_ok).unwrap().is_error, Some(false));

        let launched_fail = DaemonResponse::Launched {
            ok: false,
            message: "boom".into(),
        };
        assert_eq!(super::daemon_result(&launched_fail).unwrap().is_error, Some(true));

        // Reconnect retry guards.
        assert!(super::is_idempotent_probe(&anycu_core::DaemonRequest::Ping));
        assert!(super::is_idempotent_probe(&anycu_core::DaemonRequest::ServiceInfo));
        assert!(super::is_idempotent_probe(&anycu_core::DaemonRequest::ListTargets { running_only: true }));
        assert!(super::is_connect_level_error(&anycu_daemon::IpcError::Connect(
            std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
        )));
        assert!(super::is_connect_level_error(&anycu_daemon::IpcError::Connect(
            std::io::Error::from(std::io::ErrorKind::NotFound),
        )));
        assert!(!super::is_connect_level_error(&anycu_daemon::IpcError::Io(
            std::io::Error::from(std::io::ErrorKind::BrokenPipe),
        )));
        assert!(!super::is_connect_level_error(&anycu_daemon::IpcError::Io(
            std::io::Error::from(std::io::ErrorKind::ConnectionReset),
        )));
    }

    #[tokio::test]
    async fn orphan_snapshot_id_and_invalid_scope_return_invalid_params() {
        use std::sync::Arc;
        use anycu_core::TargetId;
        use anycu_daemon::AnyCuEngine;
        use rmcp::handler::server::wrapper::Parameters;

        let server = super::AnyCuMcpServer::new(Arc::new(super::InProcessDaemonClient::new(
            AnyCuEngine::new_default(),
        )));
        let target = TargetId::DesktopWindow {
            app_id: "com.example.stub".into(),
            pid: 1,
            window_id: 2,
        };

        let tt_err = server
            .type_text(Parameters(serde_json::from_value(serde_json::json!({
                "target": target, "text": "hello", "snapshot_id": "snap_only"
            })).unwrap()))
            .await
            .unwrap_err();
        assert_eq!(tt_err.code, rmcp::model::ErrorCode::INVALID_PARAMS);

        let paste_err = server
            .paste(Parameters(serde_json::from_value(serde_json::json!({
                "target": target, "text": "hello", "snapshot_id": "snap_only"
            })).unwrap()))
            .await
            .unwrap_err();
        assert_eq!(paste_err.code, rmcp::model::ErrorCode::INVALID_PARAMS);

        let scroll_err = server
            .scroll(Parameters(serde_json::from_value(serde_json::json!({
                "target": target, "snapshot_id": "snap_only", "direction": "down"
            })).unwrap()))
            .await
            .unwrap_err();
        assert_eq!(scroll_err.code, rmcp::model::ErrorCode::INVALID_PARAMS);

        let scope_err = server
            .run_script(Parameters(super::RunScriptParams {
                code: "return 1;".into(),
                scope: Some("invalid".into()),
                timeout_ms: None,
                session_id: None,
            }))
            .await
            .unwrap_err();
        assert_eq!(scope_err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }
}
