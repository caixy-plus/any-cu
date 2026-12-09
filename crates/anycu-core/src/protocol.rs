use serde::{Deserialize, Serialize};

use crate::permissions::{PermissionKind, SystemPermissionsReport};
use crate::tree::{ObservationOutput, UiTree};
use crate::types::{
    AppInfo, ChannelKind, ObservationMode, ObservationView, Point, Rect, ScreenshotId, SnapshotId,
    TargetId, TargetSummary,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl Default for MouseButton {
    fn default() -> Self {
        Self::Left
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PasteFormat {
    Text,
    Md,
    Html,
    Files,
}

impl Default for PasteFormat {
    fn default() -> Self {
        Self::Text
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionChannelPreference {
    Auto,
    Public,
    BgMsg,
    Skylight,
}

impl Default for ActionChannelPreference {
    fn default() -> Self {
        Self::Auto
    }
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
    Goto { target: TargetId, url: String },
    Back { target: TargetId },
    Forward { target: TargetId },
    Reload { target: TargetId },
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
    pub tree: Option<UiTree>,
    pub image_png_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_mime: Option<String>,
    pub image_width: Option<u32>,
    pub image_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_roi_norm: Option<Rect>,
    pub screen_locked: bool,
    pub window_minimized: bool,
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
    },
    WaitSettled {
        target: TargetId,
        #[serde(default = "default_min_quiet_ms")]
        min_quiet_ms: u64,
        #[serde(default = "default_settle_timeout_ms")]
        timeout_ms: u64,
    },
    ExecuteAction {
        request: ActionRequest,
    },
    RunScript {
        code: String,
        scope: Option<String>,
        timeout_ms: Option<u64>,
    },
    ResetScript,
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
    },
    Targets {
        apps: Vec<AppInfo>,
        targets: Vec<TargetSummary>,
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
