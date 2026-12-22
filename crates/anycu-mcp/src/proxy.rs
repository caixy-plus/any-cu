use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anycu_core::{DaemonRequest, DaemonResponse};
use anycu_daemon::{AnyCuEngine, send_ipc_request};
use rmcp::{ServiceExt, transport::io::stdio};

use crate::server::{AnyCuMcpServer, DaemonClient, InProcessDaemonClient, IpcDaemonClient};

static RECONNECT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

async fn ping_daemon(socket_path: Option<&Path>) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            send_ipc_request(socket_path, &DaemonRequest::Ping),
        )
        .await,
        Ok(Ok(DaemonResponse::Pong { .. }))
    )
}

fn open_daemon_startup_stderr() -> Stdio {
    let log_path = anycu_daemon::default_ipc_socket_path()
        .parent()
        .map(|dir| dir.join("daemon-startup.log"));
    if let Some(path) = log_path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            return Stdio::from(file);
        }
    }
    Stdio::null()
}

pub(crate) async fn ensure_daemon_running() -> bool {
    if ping_daemon(None).await {
        return true;
    }

    let _guard = RECONNECT_LOCK.lock().await;
    if ping_daemon(None).await {
        return true;
    }

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(open_daemon_startup_stderr());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Err(e) = cmd.spawn() {
        tracing::warn!("failed to spawn anyCu daemon --background: {e}");
        return false;
    }

    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if ping_daemon(None).await {
            return true;
        }
    }
    false
}
