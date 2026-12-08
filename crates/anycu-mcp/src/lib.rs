pub mod instructions;
pub mod proxy;
pub mod server;

pub use instructions::{MCP_GUIDE_MARKDOWN, MCP_INSTRUCTIONS};
pub use proxy::run_stdio_mcp;
pub use server::{AnyCuMcpServer, DaemonClient, InProcessDaemonClient, IpcDaemonClient};
