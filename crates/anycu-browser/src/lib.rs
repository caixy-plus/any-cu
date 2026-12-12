pub mod actions;
pub mod discovery;
pub mod dom;
pub mod manager;
mod navigation;
pub mod transport;

pub use discovery::{
    BrowserDiscovery, DetectedBrowser, LaunchMode, NativeDevToolsDiscovery,
    is_valid_loopback_devtools_ws, read_active_port_file,
};
pub use manager::{BrowserManager, BrowserObserveData, BrowserSessionInfo};
pub use transport::{BrowserError, CdpClient, FORBIDDEN_CDP_METHODS};
