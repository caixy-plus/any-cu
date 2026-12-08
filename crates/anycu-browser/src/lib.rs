pub mod actions;
pub mod discovery;
pub mod dom;
pub mod manager;
pub mod transport;

pub use discovery::{BrowserDiscovery, DetectedBrowser, LaunchMode};
pub use manager::{BrowserManager, BrowserObserveData, BrowserSessionInfo};
pub use transport::{BrowserError, CdpClient, FORBIDDEN_CDP_METHODS};
