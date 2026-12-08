use serde::{Deserialize, Serialize};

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
        }
    }

    pub fn app_identifier(&self) -> &str {
        match self {
            Self::DesktopWindow { app_id, .. } => app_id,
            Self::BrowserTab { browser_id, .. } => browser_id,
            Self::WorkspaceWindow { workspace_id, .. } => workspace_id,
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
        }
    }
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
