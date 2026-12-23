use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MobilePlatform {
    Android,
    Ios,
}

impl MobilePlatform {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::Ios => "ios",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MobileDeviceType {
    Emulator,
    Simulator,
    Real,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EmulatorKind {
    AndroidStudioAvd,
    MuMu,
    LdPlayer,
    BlueStacks,
    Nox,
    Genymotion,
    Scrcpy,
    Wsa,
    IosSimulator,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetId {
    DesktopWindow {
        app_id: String,
        pid: u32,
        window_id: u64,
    },
    BrowserTab {
        browser_id: String,
        tab_id: String,
    },
    WorkspaceWindow {
        workspace_id: String,
        window_id: u64,
    },
    MobileDevice {
        device_id: String,
        platform: MobilePlatform,
    },
}

impl TargetId {
    pub fn key(&self) -> String {
        match self {
            Self::DesktopWindow {
                app_id,
                pid,
                window_id,
            } => format!("desktop:{app_id}:{pid}:{window_id}"),
            Self::BrowserTab { browser_id, tab_id } => format!("browser:{browser_id}:{tab_id}"),
            Self::WorkspaceWindow {
                workspace_id,
                window_id,
            } => format!("workspace:{workspace_id}:{window_id}"),
            Self::MobileDevice {
                device_id,
                platform,
            } => format!("mobile:{}:{device_id}", platform.as_str()),
        }
    }

    pub fn app_identifier(&self) -> &str {
        match self {
            Self::DesktopWindow { app_id, .. } => app_id,
            Self::BrowserTab { browser_id, .. } => browser_id,
            Self::WorkspaceWindow { workspace_id, .. } => workspace_id,
            Self::MobileDevice { device_id, .. } => device_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SnapshotId(pub String);

impl SnapshotId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScreenshotId(pub String);

impl ScreenshotId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn center(&self) -> Point {
        Point {
            x: self.x + self.width / 2.0,
            y: self.y + self.height / 2.0,
        }
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.x <= self.x + self.width && p.y >= self.y && p.y <= self.y + self.height
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ObservationMode {
    Tree,
    Image,
    #[default]
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ObservationView {
    #[default]
    Compact,
    Interactive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Dom,
    Ax,
    Uia,
    AtSpi,
    BgMsg,
    Isolated,
    Adb,
    Mobile,
}

impl ChannelKind {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::Dom => "DOM",
            Self::Ax => "AX",
            Self::Uia => "UIA",
            Self::AtSpi => "AT-SPI",
            Self::BgMsg => "MSG",
            Self::Isolated => "ISO",
            Self::Adb => "ADB",
            Self::Mobile => "MOBILE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LinkedEmulatorWindow {
    pub window_target: TargetId,
    pub emulator_kind: EmulatorKind,
    pub window_bounds: Rect,
    /// Window-local Android/iOS display viewport (excludes emulator titlebar/toolbars).
    pub viewport_rect: Rect,
    pub calibrated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MobileDeviceInfo {
    pub device_id: String,
    pub name: String,
    pub platform: MobilePlatform,
    pub device_type: MobileDeviceType,
    pub os_version: String,
    pub state: String,
    pub screen_size: Option<(u32, u32)>,
    pub linked_window: Option<LinkedEmulatorWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OfflineEmulatorProfile {
    pub name: String,
    pub platform: MobilePlatform,
    pub emulator_kind: EmulatorKind,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MobileEnvironmentStatus {
    pub adb_path: Option<String>,
    pub emulator_path: Option<String>,
    pub simctl_available: bool,
    pub devices: Vec<MobileDeviceInfo>,
    pub offline_emulators: Vec<OfflineEmulatorProfile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppInfo {
    pub app_id: String,
    pub name: String,
    pub pid: u32,
    pub is_running: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub target: TargetId,
    pub app_name: String,
    pub title: String,
    pub bounds: Rect,
    pub is_minimized: bool,
    pub is_focused: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetSummary {
    pub target: TargetId,
    pub label: String,
    pub title: String,
    pub channel: ChannelKind,
    pub url: Option<String>,
    pub bounds: Option<Rect>,
    pub is_minimized: bool,
}
