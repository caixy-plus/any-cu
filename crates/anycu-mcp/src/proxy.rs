use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anycu_core::DaemonRequest;
use anycu_daemon::{AnyCuEngine, send_ipc_request};
use rmcp::{ServiceExt, transport::io::stdio};

use crate::server::{AnyCuMcpServer, DaemonClient, InProcessDaemonClient, IpcDaemonClient};

/// Serves anyCu MCP over stdio.
/// When `headless` is false, connects to the live GUI/tray daemon via IPC (auto-launching it
/// detached if not yet running so the floating HUD and tray reflect every agent action).
pub async fn run_stdio_mcp(headless: bool) -> Result<(), Box<dyn std::error::Error>> {
    let client: Arc<dyn DaemonClient> = if headless {
        Arc::new(InProcessDaemonClient::new(AnyCuEngine::new_default()))
    } else if ensure_daemon_running().await {
        Arc::new(IpcDaemonClient::new(None))
    } else {
        tracing::warn!("could not reach GUI daemon IPC; falling back to in-process headless engine");
        Arc::new(InProcessDaemonClient::new(AnyCuEngine::new_default()))
    };

    let server = AnyCuMcpServer::new(client);
    let running = server.serve(stdio()).await?;
    running.waiting().await?;
    Ok(())
}

async fn ensure_daemon_running() -> bool {
    if send_ipc_request(None, &DaemonRequest::Ping).await.is_ok() {
        return true;
    }

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };

    let spawn_res = std::process::Command::new(exe)
        .arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if spawn_res.is_err() {
        return false;
    }

    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if send_ipc_request(None, &DaemonRequest::Ping).await.is_ok() {
            return true;
        }
    }
    false
}
