use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::permissions::{PermissionKind, SystemPermissionsReport};
use crate::tree::{ObservationOutput, UiTree};
use crate::types::{
    AppInfo, ChannelKind, MobileEnvironmentStatus, MobilePlatform, ObservationMode,
    ObservationView, Point, Rect, ScreenshotId, SnapshotId, TargetId, TargetSummary,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PasteFormat {
    #[default]
    Text,
    Md,
    Html,
    Files,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionChannelPreference {
    #[default]
    Auto,
    Public,
    BgMsg,
    Skylight,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TargetLocator {
    Ref {
        ref_id: String,
        snapshot_id: SnapshotId,
    },
    Coords {
        x: f64,
        y: f64,
        screenshot_id: ScreenshotId,
    },
    Semantic {
        role: Option<String>,
        name: Option<String>,
        label: Option<String>,
        placeholder: Option<String>,
        css: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ActionRequest {
    Click {
        target: TargetId,
        locator: TargetLocator,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_one")]
        count: u8,
        #[serde(default = "default_hold_ms")]
        hold_ms: u64,
        #[serde(default)]
        channel_pref: ActionChannelPreference,
    },
    TypeText {
        target: TargetId,
        locator: Option<TargetLocator>,
        text: String,
        #[serde(default)]
        clear: bool,
        #[serde(default)]
        submit: bool,
    },
    SetValue {
        target: TargetId,
        locator: TargetLocator,
        value: String,
        #[serde(default)]
        autosubmit: bool,
    },
    Paste {
        target: TargetId,
        locator: Option<TargetLocator>,
        text: String,
        #[serde(default)]
        format: PasteFormat,
    },
    PressKey {
        target: TargetId,
        keys: String,
    },
    Scroll {
        target: TargetId,
        locator: Option<TargetLocator>,
        page: Option<f64>,
        dx: Option<f64>,
        dy: Option<f64>,
        #[serde(default)]
        channel_pref: ActionChannelPreference,
    },
    Select {
        target: TargetId,
        locator: TargetLocator,
        value: String,
    },
    Drag {
        target: TargetId,
        from: Point,
        to: Point,
        screenshot_id: ScreenshotId,
        #[serde(default = "default_drag_steps")]
        steps: u16,
        #[serde(default)]
        channel_pref: ActionChannelPreference,
    },
    BrowserTab {
        tab_action: BrowserTabAction,
    },
    BrowserEval {
        target: TargetId,
        code: String,
    },
    Workspace {
        workspace_action: WorkspaceAction,
    },
    Mobile {
        mobile_action: MobileAction,
    },
}

fn default_one() -> u8 {
    1
}
fn default_hold_ms() -> u64 {
    35
}
fn default_drag_steps() -> u16 {
    12
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "sub_action", rename_all = "snake_case")]
pub enum BrowserTabAction {
    /// `profile`: "isolated" (default, anyCu's own Chrome profile: no approval dialog, no debugging
    /// banner) or "native" (the user's main Chrome via chrome://inspect; needs one-time approval).
    Open {
        url: String,
        #[serde(default)]
        profile: Option<String>,
    },
    Attach {
        tab_id: String,
        #[serde(default)]
        profile: Option<String>,
    },
    Goto {
        target: TargetId,
        url: String,
        #[serde(default)]
        wait_for_settle: bool,
        timeout_ms: Option<u64>,
    },
    Back { target: TargetId },
    Forward { target: TargetId },
    Reload {
        target: TargetId,
        #[serde(default)]
        wait_for_settle: bool,
        timeout_ms: Option<u64>,
    },
    Close { target: TargetId },
    WaitFor {
        target: TargetId,
        text: Option<String>,
        text_gone: Option<String>,
        selector: Option<String>,
        timeout_ms: Option<u64>,
    },
    HandleDialog {
        target: TargetId,
        accept: bool,
        prompt_text: Option<String>,
    },
    UploadFile {
        target: TargetId,
        locator: TargetLocator,
        files: Vec<String>,
    },
    SetDownloadBehavior {
        target: TargetId,
        /// One of "allow", "deny", or "default".
        behavior: String,
        download_path: Option<String>,
    },
    /// Executes an arbitrary CDP command guarded by the Stealth CDP policy (blocks Runtime.enable,
    /// Console.enable, Page.bringToFront, Target.activateTarget).
    Cdp {
        target: TargetId,
        method: String,
        params: Option<serde_json::Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "sub_action", rename_all = "snake_case")]
pub enum WorkspaceAction {
    List,
    Create { name: Option<String> },
    Launch { workspace_id: String, command: String, args: Vec<String> },
    Stop { workspace_id: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MobileBatchStep {
    Click {
        locator: TargetLocator,
        #[serde(default = "default_one")]
        count: u8,
        #[serde(default = "default_hold_ms")]
        hold_ms: u64,
        #[serde(default)]
        channel_pref: ActionChannelPreference,
    },
    TypeText {
        text: String,
        locator: Option<TargetLocator>,
        #[serde(default)]
        clear: bool,
        #[serde(default)]
        submit: bool,
    },
    PressButton {
        button: String,
    },
    Swipe {
        direction: String,
        x: Option<f64>,
        y: Option<f64>,
        screenshot_id: Option<ScreenshotId>,
        distance: Option<f64>,
        #[serde(default)]
        channel_pref: ActionChannelPreference,
    },
    Drag {
        from: Point,
        to: Point,
        screenshot_id: ScreenshotId,
        #[serde(default = "default_drag_steps")]
        steps: u16,
        #[serde(default)]
        channel_pref: ActionChannelPreference,
    },
    LaunchApp {
        package_name: String,
    },
    TerminateApp {
        package_name: String,
    },
    OpenUrl {
        url: String,
    },
    Delay {
        milliseconds: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "sub_action", rename_all = "snake_case")]
pub enum MobileAction {
    ListDevices,
    Connect {
        address: String,
    },
    Disconnect {
        address: String,
    },
    LaunchEmulator {
        name: String,
        platform: Option<MobilePlatform>,
        headless: Option<bool>,
    },
    LinkWindow {
        device_id: String,
        window_target: Option<TargetId>,
        viewport: Option<Rect>,
    },
    ListApps {
        device_id: String,
    },
    ForegroundApp {
        device_id: String,
    },
    LaunchApp {
        device_id: String,
        package_name: String,
        locale: Option<String>,
        arguments: Option<Vec<String>>,
        environment: Option<BTreeMap<String, String>>,
    },
    TerminateApp {
        device_id: String,
        package_name: String,
    },
    ClearAppData {
        device_id: String,
        package_name: String,
    },
    InstallApp {
        device_id: String,
        path: String,
    },
    UninstallApp {
        device_id: String,
        package_name: String,
    },
    OpenUrl {
        device_id: String,
        url: String,
    },
    PressButton {
        device_id: String,
        button: String,
    },
    Swipe {
        device_id: String,
        direction: String,
        x: Option<f64>,
        y: Option<f64>,
        screenshot_id: Option<ScreenshotId>,
        distance: Option<f64>,
        #[serde(default)]
        channel_pref: ActionChannelPreference,
    },
    GetOrientation {
        device_id: String,
    },
    SetOrientation {
        device_id: String,
        orientation: String,
    },
    Fold {
        device_id: String,
        posture: Option<String>,
        angle: Option<f64>,
    },
    SetLocation {
        device_id: String,
        latitude: Option<f64>,
        longitude: Option<f64>,
    },
    Clipboard {
        device_id: String,
        text: Option<String>,
    },
    GetLogs {
        device_id: String,
        limit: Option<usize>,
        filter: Option<Vec<String>>,
        save_to: Option<String>,
    },
    SaveScreenshot {
        device_id: String,
        save_to: String,
        max_size: Option<u32>,
    },
    StartRecording {
        device_id: String,
        output: Option<String>,
        time_limit: Option<u64>,
    },
    StopRecording {
        device_id: String,
    },
    ListCrashes {
        device_id: String,
    },
    GetCrash {
        device_id: String,
        id: String,
    },
    Batch {
        device_id: String,
        steps: Vec<MobileBatchStep>,
        stop_on_error: Option<bool>,
        observe_after: Option<bool>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionErrorCode {
    PermissionRequired,
    StaleSnapshot,
    StaleScreenshot,
    TargetNotFound,
    BackgroundDeliveryUnsupported,
    ScreenLocked,
    SecureInputActive,
    WindowMinimized,
    PolicyDenied,
    PausedByUser,
    StealthPolicyBlocked,
    BrowserDisconnectedByUser,
    InternalError,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub ok: bool,
    /// A newly opened or attached target, directly reusable by the next tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetId>,
    pub channel: ChannelKind,
    pub elapsed_ms: u64,
    pub verified: bool,
    /// Hard invariant: physical cursor is never moved by anyCu.
    pub cursor_moved: bool,
    /// Hard invariant: foreground focus is never stolen by anyCu.
    pub foreground_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ActionErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_permission: Option<PermissionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl ActionReceipt {
    pub fn success(channel: ChannelKind, elapsed_ms: u64, verified: bool) -> Self {
        Self {
            ok: true,
            target: None,
            channel,
            elapsed_ms,
            verified,
            cursor_moved: false,
            foreground_changed: false,
            error_code: None,
            missing_permission: None,
            suggested_action: None,
            delivery_note: None,
            data: None,
        }
    }

    pub fn failure(
        channel: ChannelKind,
        elapsed_ms: u64,
        code: ActionErrorCode,
        note: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            target: None,
            channel,
            elapsed_ms,
            verified: false,
            cursor_moved: false,
            foreground_changed: false,
            error_code: Some(code),
            missing_permission: None,
            suggested_action: None,
            delivery_note: Some(note.into()),
            data: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptReceipt {
    pub method: String,
    pub target: Option<String>,
    pub elapsed_ms: u64,
    pub ok: bool,
    pub verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptMeta {
    pub receipts: Vec<ScriptReceipt>,
    pub omitted_steps: usize,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserveResult {
    pub target: TargetId,
    pub channel: ChannelKind,
    pub snapshot_id: Option<SnapshotId>,
    pub screenshot_id: Option<ScreenshotId>,
    pub observation: Option<ObservationOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<UiTree>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_png_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_mime: Option<String>,
    pub image_width: Option<u32>,
    pub image_height: Option<u32>,
    /// Extent of this observation in desktop points, window-local points and image pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_bounds: Option<Rect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<Rect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_bounds: Option<Rect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_factor: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_space: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_roi_norm: Option<Rect>,
    pub screen_locked: bool,
    pub window_minimized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_matched: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "req", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    ServiceInfo,
    ListTargets {
        #[serde(default = "default_true")]
        running_only: bool,
    },
    LaunchApp {
        app_id: String,
        #[serde(default)]
        isolated: bool,
    },
    Observe {
        target: TargetId,
        #[serde(default)]
        mode: ObservationMode,
        #[serde(default)]
        view: ObservationView,
        filter: Option<String>,
        rect: Option<Rect>,
        #[serde(default)]
        disable_diff: bool,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_limit")]
        limit: usize,
        #[serde(default)]
        fast_jpeg: bool,
        #[serde(default)]
        include_ocr: Option<bool>,
        #[serde(default)]
        som: bool,
        #[serde(default)]
        include_offscreen: Option<bool>,
        #[serde(default)]
        wait_for_ms: Option<u64>,
        #[serde(default)]
        wait_gone: bool,
    },
    WaitSettled {
        target: TargetId,
        #[serde(default)]
        stable: bool,
        #[serde(default = "default_min_quiet_ms")]
        min_quiet_ms: u64,
        #[serde(default = "default_settle_timeout_ms")]
        timeout_ms: u64,
    },
    /// Kept distinct on the wire so an older daemon cannot treat a check as a blind click.
    Check {
        target: TargetId,
        locator: TargetLocator,
        checked: bool,
        #[serde(default)]
        channel_pref: ActionChannelPreference,
    },
    ExecuteAction {
        request: ActionRequest,
    },
    RunScript {
        code: String,
        scope: Option<String>,
        timeout_ms: Option<u64>,
        #[serde(default)]
        session_id: Option<String>,
    },
    ResetScript {
        #[serde(default)]
        session_id: Option<String>,
    },
    SetPaused {
        paused: bool,
    },
    SetPrivacyCurtain {
        enabled: bool,
    },
    EmergencyStop,
    SetPreviewSubscription {
        target: Option<TargetId>,
        enabled: bool,
    },
    CheckPermissions,
    OpenPermissionSettings {
        kind: PermissionKind,
    },
    RequestPermission {
        kind: PermissionKind,
        #[serde(default)]
        reset_stale: bool,
    },
    RegisterNativeBrowserHint {
        ws_url: String,
    },
    ShowDashboard,
}

fn default_true() -> bool {
    true
}
fn default_limit() -> usize {
    120
}
fn default_min_quiet_ms() -> u64 {
    28
}
fn default_settle_timeout_ms() -> u64 {
    450
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "resp", rename_all = "snake_case")]
pub enum DaemonResponse {
    Pong { version: String },
    ServiceInfo {
        version: String,
        os: String,
        paused: bool,
        permissions: SystemPermissionsReport,
        connected_browsers: usize,
        zero_hijack_enforced: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ocr_engine: Option<String>,
    },
    Targets {
        apps: Vec<AppInfo>,
        targets: Vec<TargetSummary>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mobile: Option<MobileEnvironmentStatus>,
    },
    Launched {
        ok: bool,
        message: String,
    },
    Observed(Box<ObserveResult>),
    Action(ActionReceipt),
    ScriptResult {
        ok: bool,
        console: String,
        value: serde_json::Value,
        images_png_base64: Vec<String>,
        meta: ScriptMeta,
        error: Option<String>,
    },
    Permissions(SystemPermissionsReport),
    Ack {
        ok: bool,
        message: Option<String>,
    },
    Error {
        code: ActionErrorCode,
        message: String,
        missing_permission: Option<PermissionKind>,
        suggested_action: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudStateKind {
    Idle,
    ActiveDesktop,
    ActiveBrowser,
    PermissionAlert,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewFrame {
    pub target: TargetId,
    pub width: u32,
    pub height: u32,
    /// Raw RGBA bytes encoded as base64 when sent over JSON IPC, or direct in-process.
    pub rgba: Vec<u8>,
    /// Normalized 0..1 highlight box inside the preview (never rendered on user's desktop).
    pub highlight_norm: Option<Rect>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HudEvent {
    StatusChanged {
        state: HudStateKind,
        target_label: Option<String>,
        channel: Option<ChannelKind>,
        summary: String,
        elapsed_ms: Option<u64>,
        highlight_norm: Option<Rect>,
    },
    PermissionRequired {
        kind: PermissionKind,
        action_label: String,
    },
    PermissionsUpdated(SystemPermissionsReport),
    PreviewFrame(PreviewFrame),
    PausedChanged(bool),
    PrivacyCurtainChanged(bool),
    OpenDashboard,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DaemonEvent {
    Hud(HudEvent),
}

/// Normalized `(page, dx, dy)` scroll axes in unified DOM `deltaX`/`deltaY` direction.
pub type NormalizedScrollAxes = (Option<f64>, Option<f64>, Option<f64>);

/// Normalizes optional `direction` (`"up" | "down" | "left" | "right"`) into `(page, dx, dy)`
/// using the unified cross-platform convention:
/// - `page > 0` scrolls UP toward top, `page < 0` scrolls DOWN toward bottom
/// - `dy < 0` scrolls UP toward top, `dy > 0` scrolls DOWN toward bottom (DOM `deltaY` convention)
/// - `dx < 0` scrolls LEFT, `dx > 0` scrolls RIGHT (DOM `deltaX` convention)
pub fn normalize_scroll_axes(
    direction: Option<&str>,
    page: Option<f64>,
    dx: Option<f64>,
    dy: Option<f64>,
) -> Result<NormalizedScrollAxes, String> {
    if page.is_some_and(|v| !v.is_finite())
        || dx.is_some_and(|v| !v.is_finite())
        || dy.is_some_and(|v| !v.is_finite())
    {
        return Err("scroll values must be finite numbers".into());
    }
    let Some(dir_raw) = direction.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((page, dx, dy));
    };
    let vertical_mag = dy
        .map(f64::abs)
        .filter(|v| *v > 0.0)
        .or_else(|| page.map(|p| p.abs() * 400.0).filter(|v| *v > 0.0))
        .unwrap_or(480.0);
    let horizontal_mag = dx
        .map(f64::abs)
        .filter(|v| *v > 0.0)
        .or_else(|| page.map(|p| p.abs() * 400.0).filter(|v| *v > 0.0))
        .unwrap_or(480.0);
    match dir_raw.to_ascii_lowercase().as_str() {
        "up" => Ok((None, Some(dx.unwrap_or(0.0)), Some(-vertical_mag))),
        "down" => Ok((None, Some(dx.unwrap_or(0.0)), Some(vertical_mag))),
        "left" => Ok((None, Some(-horizontal_mag), Some(dy.unwrap_or(0.0)))),
        "right" => Ok((None, Some(horizontal_mag), Some(dy.unwrap_or(0.0)))),
        other => Err(format!(
            "invalid scroll direction `{other}`: expected \"up\", \"down\", \"left\", or \"right\""
        )),
    }
}

fn is_valid_base64_str(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 4 || bytes.len() % 4 == 1 {
        return false;
    }
    let mut padding = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'=' {
            padding += 1;
            if padding > 2 {
                return false;
            }
            if idx < bytes.len().saturating_sub(2) {
                return false;
            }
        } else {
            if padding > 0 {
                return false;
            }
            if !(b.is_ascii_alphanumeric() || b == b'+' || b == b'/') {
                return false;
            }
        }
    }
    padding == 0 || bytes.len().is_multiple_of(4)
}

/// Maximum accepted raw inline image string length (32 MiB) to guard against OOM allocations.
const MAX_INLINE_IMAGE_BASE64_BYTES: usize = 32 * 1024 * 1024;

/// Strip optional `data:<mime>;base64,` URI prefixes and ASCII whitespace, validate base64 syntax,
/// and verify the image magic header, returning `(clean_base64, mime_type)`.
pub fn sanitize_inline_image_base64(raw: &str) -> Option<(String, &'static str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_INLINE_IMAGE_BASE64_BYTES {
        return None;
    }
    let trimmed_bytes = trimmed.as_bytes();
    let (declared_mime, payload) =
        if trimmed_bytes.len() >= 5 && trimmed_bytes[..5].eq_ignore_ascii_case(b"data:") {
            let lower = trimmed.to_ascii_lowercase();
            let idx = lower.find(";base64,")?;
            let header = lower[5..idx]
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            (Some(header), &trimmed[idx + ";base64,".len()..])
        } else {
            (None, trimmed)
        };

    let cleaned: String = payload
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if !is_valid_base64_str(&cleaned) {
        return None;
    }

    let mime = if cleaned.starts_with("/9j/") {
        "image/jpeg"
    } else if cleaned.starts_with("iVBOR") {
        "image/png"
    } else if cleaned.starts_with("UklGR") {
        "image/webp"
    } else if cleaned.starts_with("R0lGOD") {
        "image/gif"
    } else if cleaned.starts_with("Qk0")
        || cleaned.starts_with("Qk1")
        || cleaned.starts_with("Qk2")
        || cleaned.starts_with("Qk3")
    {
        "image/bmp"
    } else if declared_mime.as_deref() == Some("image/svg+xml")
        && (cleaned.starts_with("PHN2Zw")
            || cleaned.starts_with("PHN2Zy")
            || cleaned.starts_with("PHN2Zz")
            || cleaned.starts_with("PD94bWw"))
    {
        "image/svg+xml"
    } else {
        return None;
    };

    Some((cleaned, mime))
}

#[cfg(test)]
mod tests {
    use super::{normalize_scroll_axes, sanitize_inline_image_base64};

    #[test]
    fn normalize_scroll_axes_unifies_directions_and_magnitudes() {
        assert_eq!(
            normalize_scroll_axes(Some("up"), None, None, Some(1500.0)).unwrap(),
            (None, Some(0.0), Some(-1500.0))
        );
        assert_eq!(
            normalize_scroll_axes(Some("down"), Some(2.0), None, None).unwrap(),
            (None, Some(0.0), Some(800.0))
        );
        assert_eq!(
            normalize_scroll_axes(Some("left"), None, Some(300.0), None).unwrap(),
            (None, Some(-300.0), Some(0.0))
        );
        assert_eq!(
            normalize_scroll_axes(None, Some(1.0), None, None).unwrap(),
            (Some(1.0), None, None)
        );
        assert!(normalize_scroll_axes(Some("diagonal"), None, None, None).is_err());
        // Horizontal magnitude must not leak into vertical axis or be dropped when dy=0.
        assert_eq!(
            normalize_scroll_axes(Some("left"), None, Some(300.0), Some(0.0)).unwrap(),
            (None, Some(-300.0), Some(0.0))
        );
        assert_eq!(
            normalize_scroll_axes(Some("up"), None, Some(120.0), None).unwrap(),
            (None, Some(120.0), Some(-480.0))
        );
        assert!(normalize_scroll_axes(None, None, None, Some(f64::INFINITY)).is_err());
        assert!(normalize_scroll_axes(Some("down"), None, None, Some(f64::NAN)).is_err());
        assert!(normalize_scroll_axes(Some("down"), None, None, Some(f64::INFINITY)).is_err());
    }

    #[test]
    fn sanitize_inline_image_base64_validates_magic_strips_prefix_and_avoids_utf8_panic() {
        assert_eq!(
            sanitize_inline_image_base64("data:image/png;base64,/9j/4AAQ\nSkZJ"),
            Some(("/9j/4AAQSkZJ".to_string(), "image/jpeg"))
        );
        assert_eq!(
            sanitize_inline_image_base64("iVBORw0KGgo="),
            Some(("iVBORw0KGgo=".to_string(), "image/png"))
        );
        assert_eq!(
            sanitize_inline_image_base64("UklGRh4="),
            Some(("UklGRh4=".to_string(), "image/webp"))
        );
        assert_eq!(
            sanitize_inline_image_base64("R0lGODlh"),
            Some(("R0lGODlh".to_string(), "image/gif"))
        );
        assert_eq!(
            sanitize_inline_image_base64("Qk06AAAA"),
            Some(("Qk06AAAA".to_string(), "image/bmp"))
        );
        assert_eq!(
            sanitize_inline_image_base64("data:image/svg+xml;base64,PHN2Zz4="),
            Some(("PHN2Zz4=".to_string(), "image/svg+xml"))
        );

        // Multi-byte UTF-8 strings must never panic and must return None.
        assert_eq!(sanitize_inline_image_base64("截图失败"), None);
        assert_eq!(sanitize_inline_image_base64("你好世界"), None);

        // Invalid base64, non-image payloads, and malformed data URIs must be rejected.
        assert_eq!(sanitize_inline_image_base64("not-a-valid-image-at-all"), None);
        assert_eq!(sanitize_inline_image_base64("AAAAAAAA"), None);
        assert_eq!(sanitize_inline_image_base64("data:image/png,iVBORw0KGgo="), None);
        assert_eq!(sanitize_inline_image_base64("   "), None);
    }

    #[test]
    fn mobile_protocol_round_trips_and_backward_compat_deserialization() {
        use super::*;
        use crate::types::{MobilePlatform, TargetId};

        // Backward-compatible Scroll/Drag without channel_pref
        let legacy_scroll = r#"{"action":"scroll","target":{"kind":"desktop_window","app_id":"a","pid":1,"window_id":2},"locator":null,"page":1.0,"dx":null,"dy":null}"#;
        let parsed_scroll: ActionRequest = serde_json::from_str(legacy_scroll).unwrap();
        assert!(matches!(
            parsed_scroll,
            ActionRequest::Scroll {
                channel_pref: ActionChannelPreference::Auto,
                ..
            }
        ));

        let legacy_drag = r#"{"action":"drag","target":{"kind":"desktop_window","app_id":"a","pid":1,"window_id":2},"from":{"x":1.0,"y":2.0},"to":{"x":3.0,"y":4.0},"screenshot_id":"scr_1"}"#;
        let parsed_drag: ActionRequest = serde_json::from_str(legacy_drag).unwrap();
        assert!(matches!(
            parsed_drag,
            ActionRequest::Drag {
                channel_pref: ActionChannelPreference::Auto,
                steps: 12,
                ..
            }
        ));

        // Legacy Targets without mobile field
        let legacy_targets = r#"{"resp":"targets","apps":[],"targets":[]}"#;
        let parsed_targets: DaemonResponse = serde_json::from_str(legacy_targets).unwrap();
        assert!(matches!(
            parsed_targets,
            DaemonResponse::Targets { mobile: None, .. }
        ));

        // MobileAction::Batch round-trip
        let batch_req = ActionRequest::Mobile {
            mobile_action: MobileAction::Batch {
                device_id: "emulator-5554".into(),
                steps: vec![
                    MobileBatchStep::LaunchApp {
                        package_name: "com.android.settings".into(),
                    },
                    MobileBatchStep::Swipe {
                        direction: "up".into(),
                        x: Some(500.0),
                        y: Some(1200.0),
                        screenshot_id: Some(ScreenshotId("scr_9".into())),
                        distance: Some(400.0),
                        channel_pref: ActionChannelPreference::BgMsg,
                    },
                    MobileBatchStep::Delay { milliseconds: 250 },
                ],
                stop_on_error: Some(true),
                observe_after: Some(true),
            },
        };
        let json = serde_json::to_string(&batch_req).unwrap();
        let round: ActionRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(round, batch_req);

        let target = TargetId::MobileDevice {
            device_id: "emulator-5554".into(),
            platform: MobilePlatform::Android,
        };
        assert_eq!(target.key(), "mobile:android:emulator-5554");
        assert_eq!(target.app_identifier(), "emulator-5554");
        assert_eq!(ChannelKind::Adb.badge(), "ADB");
        assert_eq!(ChannelKind::Mobile.badge(), "MOBILE");
    }
}
