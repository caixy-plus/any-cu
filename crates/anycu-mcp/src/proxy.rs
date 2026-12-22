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

const MAX_STARTUP_LOG_BYTES: u64 = 2 * 1024 * 1024;

fn open_bounded_startup_log(path: &Path, max_bytes: u64) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        let existed = parent.exists();
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            let is_anycu_dir = parent.file_name().is_some_and(|n| n == ".anycu");
            if is_anycu_dir || !existed {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    #[cfg(unix)]
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to open startup log symlink",
        ));
    }
    let truncate = std::fs::symlink_metadata(path).is_ok_and(|m| m.len() > max_bytes);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn open_daemon_startup_stderr() -> Stdio {
    let log_path = anycu_daemon::default_ipc_socket_path()
        .parent()
        .map(|dir| dir.join("daemon-startup.log"));
    if let Some(path) = log_path
        && let Ok(file) = open_bounded_startup_log(&path, MAX_STARTUP_LOG_BYTES)
    {
        return Stdio::from(file);
    }
    Stdio::null()
}

#[cfg(any(target_os = "macos", test))]
fn resolve_macos_daemon_bundle(
    current_exe: &Path,
    installed_bundle: &Path,
    use_current_exe_override: bool,
) -> Option<std::path::PathBuf> {
    if let Some(bundle) = anycu_daemon::updater::canonical_macos_app_bundle(current_exe) {
        return Some(bundle);
    }
    if !use_current_exe_override && installed_bundle.join("Contents/MacOS/anycu").is_file() {
        return Some(installed_bundle.to_path_buf());
    }
    None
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

    #[cfg(target_os = "macos")]
    let spawn_res = {
        let installed_bundle = std::env::var_os("ANYCU_APP_DEST")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/Applications/anyCu.app"));
        let use_current_exe = std::env::var_os("ANYCU_DAEMON_USE_CURRENT_EXE").is_some();
        if let Some(bundle) =
            resolve_macos_daemon_bundle(&exe, &installed_bundle, use_current_exe)
        {
            std::process::Command::new("open")
                .args(["-g", "-a"])
                .arg(&bundle)
                .args(["--args", "--background"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        } else {
            std::process::Command::new(exe)
                .arg("--background")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(open_daemon_startup_stderr())
                .spawn()
        }
    };

    #[cfg(not(target_os = "macos"))]
    let spawn_res = {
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
        cmd.spawn()
    };

    if let Err(e) = spawn_res {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn open_bounded_startup_log_appends_below_limit_and_truncates_above() {
        let dir = std::env::temp_dir().join(format!("anycu-proxy-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = dir.join("daemon-startup.log");

        {
            let mut f = open_bounded_startup_log(&log, 64).unwrap();
            f.write_all(b"line1\n").unwrap();
        }
        {
            let mut f = open_bounded_startup_log(&log, 64).unwrap();
            f.write_all(b"line2\n").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "line1\nline2\n");

        std::fs::write(&log, vec![b'x'; 128]).unwrap();
        {
            let mut f = open_bounded_startup_log(&log, 64).unwrap();
            f.write_all(b"fresh\n").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "fresh\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn open_bounded_startup_log_rejects_symlink() {
        let dir = std::env::temp_dir().join(format!("anycu-proxy-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.log");
        let link = dir.join("daemon-startup.log");
        std::fs::write(&target, b"keep-me\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = open_bounded_startup_log(&link, 64).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep-me\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_macos_daemon_bundle_prefers_signed_app_over_bare_binary() {
        let dir = std::env::temp_dir().join(format!("anycu-proxy-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let installed = dir.join("anyCu.app");
        let installed_bin = installed.join("Contents").join("MacOS").join("anycu");
        std::fs::create_dir_all(installed_bin.parent().unwrap()).unwrap();
        std::fs::write(&installed_bin, b"stub").unwrap();

        let bare = dir.join("target").join("release").join("anycu");
        assert_eq!(
            resolve_macos_daemon_bundle(&bare, &installed, false).as_deref(),
            Some(installed.as_path())
        );
        assert_eq!(resolve_macos_daemon_bundle(&bare, &installed, true), None);
        assert_eq!(
            resolve_macos_daemon_bundle(&installed_bin, &installed, true).as_deref(),
            Some(installed.as_path())
        );

        let missing = dir.join("Missing.app");
        assert_eq!(resolve_macos_daemon_bundle(&bare, &missing, false), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
