use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};

use crate::transport::{BrowserError, CdpClient};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    NativeRealProfile,
    StealthPipeProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NativeDevToolsDiscovery {
    Active { ws_url: String, source: String },
    PermissionDenied { path: PathBuf, message: String },
    StaleOrUnreachable { path: PathBuf, port: u16 },
    NotEnabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedBrowser {
    pub name: String,
    pub executable: PathBuf,
    pub native_ws_endpoint: Option<String>,
}

pub struct LaunchedBrowser {
    pub client: Arc<CdpClient>,
    pub mode: LaunchMode,
    pub child: Option<Child>,
    pub profile_dir: Option<PathBuf>,
}

pub struct BrowserDiscovery;

impl BrowserDiscovery {
    pub fn default_stealth_profile_dir() -> PathBuf {
        dirs::data_local_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("anycu")
            .join("browser-profile")
    }

    pub fn detect_installed_browsers() -> Vec<DetectedBrowser> {
        let mut results = Vec::new();

        if let Ok(custom) = std::env::var("ANYCU_CHROME_PATH") {
            let p = PathBuf::from(&custom);
            if p.exists() {
                results.push(DetectedBrowser {
                    name: "Custom Chrome".into(),
                    executable: p,
                    native_ws_endpoint: None,
                });
            }
        }

        for (name, path) in Self::os_candidate_executables() {
            if path.exists() && !results.iter().any(|r| r.executable == path) {
                results.push(DetectedBrowser {
                    name: name.to_string(),
                    executable: path,
                    native_ws_endpoint: None,
                });
            }
        }

        for bin in ["google-chrome", "chromium", "chromium-browser", "microsoft-edge", "brave-browser"] {
            if let Some(found) = find_in_path(bin)
                && !results.iter().any(|r| r.executable == found)
            {
                results.push(DetectedBrowser {
                    name: bin.to_string(),
                    executable: found,
                    native_ws_endpoint: None,
                });
            }
        }

        let active_ws = Self::discover_native_devtools_ws();
        if let Some(ws) = active_ws
            && let Some(first) = results.first_mut()
        {
            first.native_ws_endpoint = Some(ws);
        }

        results
    }

    /// Discovers an active native Chrome 144+ `chrome://inspect/#remote-debugging` endpoint
    /// via `DevToolsActivePort` in standard user data directories without requiring any extension.
    /// Distinguishes active endpoints from macOS App Data `PermissionDenied` and stale ports.
    pub fn discover_native_devtools_status() -> NativeDevToolsDiscovery {
        let explicit_env = std::env::var("ANYCU_CDP_WS_URL").ok();
        let cfg_path = Self::default_native_ws_config_path();
        Self::discover_native_devtools_status_in(
            &Self::os_user_data_dirs(),
            explicit_env.as_deref(),
            cfg_path.as_deref(),
        )
    }

    pub fn default_native_ws_config_path() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".anycu").join("chrome-devtools-ws"))
    }

    pub fn discover_native_devtools_status_in(
        dirs: &[PathBuf],
        explicit_env: Option<&str>,
        config_file: Option<&Path>,
    ) -> NativeDevToolsDiscovery {
        if let Some(explicit) = explicit_env.map(str::trim).filter(|s| !s.is_empty())
            && (explicit.starts_with("ws://") || explicit.starts_with("wss://"))
        {
            return NativeDevToolsDiscovery::Active {
                ws_url: explicit.to_string(),
                source: "env:ANYCU_CDP_WS_URL".to_string(),
            };
        }

        if let Some(cfg) = config_file
            && let Ok(raw) = std::fs::read_to_string(cfg)
            && let Some(line) = raw.lines().map(str::trim).find(|l| !l.is_empty())
            && is_valid_loopback_devtools_ws(line)
        {
            return NativeDevToolsDiscovery::Active {
                ws_url: line.to_string(),
                source: cfg.display().to_string(),
            };
        }

        let mut first_denied: Option<NativeDevToolsDiscovery> = None;
        let mut first_stale: Option<NativeDevToolsDiscovery> = None;

        for dir in dirs {
            let port_file = dir.join("DevToolsActivePort");
            match read_active_port_file(&port_file) {
                Ok(Some((port, ws_path))) => {
                    if is_local_port_reachable(port) {
                        return NativeDevToolsDiscovery::Active {
                            ws_url: format!("ws://127.0.0.1:{port}{ws_path}"),
                            source: port_file.display().to_string(),
                        };
                    }
                    if first_stale.is_none() {
                        first_stale = Some(NativeDevToolsDiscovery::StaleOrUnreachable {
                            path: port_file,
                            port,
                        });
                    }
                }
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    if first_denied.is_none() {
                        first_denied = Some(NativeDevToolsDiscovery::PermissionDenied {
                            path: port_file,
                            message: e.to_string(),
                        });
                    }
                }
                Err(_) => {}
            }
        }

        first_denied
            .or(first_stale)
            .unwrap_or(NativeDevToolsDiscovery::NotEnabled)
    }

    pub fn discover_native_devtools_ws() -> Option<String> {
        match Self::discover_native_devtools_status() {
            NativeDevToolsDiscovery::Active { ws_url, .. } => Some(ws_url),
            _ => None,
        }
    }

    pub async fn connect_or_launch_stealth() -> Result<LaunchedBrowser, BrowserError> {
        if let Some(ws_url) = Self::discover_native_devtools_ws()
            && let Ok(client) = CdpClient::connect_ws(&ws_url).await
        {
            return Ok(LaunchedBrowser {
                client,
                mode: LaunchMode::NativeRealProfile,
                child: None,
                profile_dir: None,
            });
        }

        Self::launch_default_stealth().await
    }

    /// Launches a dedicated persistent stealth browser profile over `--remote-debugging-pipe`
    /// with zero permission dialogs.
    pub async fn launch_default_stealth() -> Result<LaunchedBrowser, BrowserError> {
        let browsers = Self::detect_installed_browsers();
        let browser = browsers.into_iter().next().ok_or_else(|| {
            BrowserError::NotFound("no Chromium-based browser executable found on PATH or standard locations".into())
        })?;
        Self::launch_stealth_profile(&browser.executable, None).await
    }

    /// Gracefully stops browser processes still bound to anyCu's own `profile` directory
    /// (left behind by a previous daemon whose pipe is gone). Only matches processes launched
    /// with `--user-data-dir=<profile>`, so the user's everyday browser profile is never touched.
    /// Returns the number of processes signalled.
    pub async fn terminate_orphan_profile_processes(profile: &Path) -> usize {
        #[cfg(unix)]
        {
            let needle = format!("--user-data-dir={}", profile.display());
            let own_pid = std::process::id() as i32;
            let pattern = format!("{}( |$)", regex_escape(&needle));
            let Ok(out) = std::process::Command::new("pgrep")
                .arg("-f")
                .arg("--")
                .arg(pattern)
                .output()
            else {
                return 0;
            };
            let pids: Vec<i32> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|l| l.trim().parse::<i32>().ok())
                .filter(|p| *p > 0 && *p != own_pid)
                .collect();
            if pids.is_empty() {
                return 0;
            }
            for pid in &pids {
                // SAFETY: plain signal delivery to a pid we just enumerated.
                unsafe { libc::kill(*pid, libc::SIGTERM) };
            }
            // Wait up to 3s for Chrome to flush state and release its SingletonLock.
            for _ in 0..30 {
                // SAFETY: signal 0 only probes process existence.
                if pids.iter().all(|p| unsafe { libc::kill(*p, 0) } != 0) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            for pid in &pids {
                // SAFETY: as above; force-stop stragglers only.
                if unsafe { libc::kill(*pid, 0) } == 0 {
                    unsafe { libc::kill(*pid, libc::SIGKILL) };
                }
            }
            pids.len()
        }
        #[cfg(not(unix))]
        {
            let _ = profile;
            0
        }
    }

    /// Launches a real system browser cleanly without `--enable-automation` or exposed TCP ports (on Unix).
    pub async fn launch_stealth_profile(
        executable: &Path,
        profile_dir: Option<PathBuf>,
    ) -> Result<LaunchedBrowser, BrowserError> {
        let profile = profile_dir.unwrap_or_else(Self::default_stealth_profile_dir);
        let _ = std::fs::create_dir_all(&profile);

        #[cfg(unix)]
        {
            Self::launch_unix_pipe(executable, profile).await
        }

        #[cfg(not(unix))]
        {
            Self::launch_ws_fallback(executable, profile).await
        }
    }

    /// Chromium launch arguments that prevent occluded/background windows from throttling input
    /// ACKs (~5s stall) or stalling `Page.captureScreenshot` without stealing focus or adding
    /// automation detection flags.
    pub fn stealth_launch_extra_args() -> &'static [&'static str] {
        #[cfg(target_os = "windows")]
        {
            &[
                "--disable-backgrounding-occluded-windows",
                "--disable-renderer-backgrounding",
                "--disable-background-timer-throttling",
                "--disable-features=CalculateNativeWinOcclusion",
            ]
        }
        #[cfg(not(target_os = "windows"))]
        {
            &[
                "--disable-backgrounding-occluded-windows",
                "--disable-renderer-backgrounding",
                "--disable-background-timer-throttling",
            ]
        }
    }

    #[cfg(unix)]
    async fn launch_unix_pipe(
        executable: &Path,
        profile: PathBuf,
    ) -> Result<LaunchedBrowser, BrowserError> {
        use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};

        // Chromium `--remote-debugging-pipe` reads commands on fd 3 and writes responses on fd 4.
        let (cmd_read, cmd_write) = create_cloexec_pipe()?;
        let (evt_read, evt_write) = create_cloexec_pipe()?;

        let child_cmd_read_fd = cmd_read.as_raw_fd();
        let child_evt_write_fd = evt_write.as_raw_fd();

        let mut cmd = Command::new(executable);
        cmd.arg("--remote-debugging-pipe")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .args(Self::stealth_launch_extra_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        // SAFETY: `pre_exec` runs in the forked child before `exec`; only async-signal-safe
        // libc calls (`fcntl`, `dup2`, `close`) are used.
        unsafe {
            cmd.pre_exec(move || {
                let mut src_cmd_read = child_cmd_read_fd;
                let mut src_evt_write = child_evt_write_fd;

                // Relocate any source fd already occupying 3 or 4 to >= 5 first so
                // subsequent `dup2` calls cannot clobber the other pipe end.
                if src_cmd_read == 3 || src_cmd_read == 4 {
                    let relocated = libc::fcntl(src_cmd_read, libc::F_DUPFD_CLOEXEC, 5);
                    if relocated < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    src_cmd_read = relocated;
                }
                if src_evt_write == 3 || src_evt_write == 4 {
                    let relocated = libc::fcntl(src_evt_write, libc::F_DUPFD_CLOEXEC, 5);
                    if relocated < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    src_evt_write = relocated;
                }

                if libc::dup2(src_cmd_read, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(src_evt_write, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }

                if src_cmd_read != child_cmd_read_fd {
                    libc::close(src_cmd_read);
                }
                if src_evt_write != child_evt_write_fd {
                    libc::close(src_evt_write);
                }

                // Explicitly ensure fds 3 and 4 do not carry FD_CLOEXEC across `exec`.
                if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(4, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .map_err(|e| BrowserError::Transport(format!("failed to spawn browser: {e}")))?;

        drop(cmd_read);
        drop(evt_write);

        // SAFETY: `cmd_write` and `evt_read` are valid open file descriptors owned exclusively by this process.
        let std_write = unsafe { std::fs::File::from_raw_fd(OwnedFd::into_raw_fd(cmd_write)) };
        let std_read = unsafe { std::fs::File::from_raw_fd(OwnedFd::into_raw_fd(evt_read)) };
        let client = CdpClient::from_pipe_files(
            tokio::fs::File::from_std(std_read),
            tokio::fs::File::from_std(std_write),
        );

        Ok(LaunchedBrowser {
            client,
            mode: LaunchMode::StealthPipeProfile,
            child: Some(child),
            profile_dir: Some(profile),
        })
    }

    #[cfg(not(unix))]
    async fn launch_ws_fallback(
        executable: &Path,
        profile: PathBuf,
    ) -> Result<LaunchedBrowser, BrowserError> {
        let port_file = profile.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&port_file);

        let mut child = Command::new(executable)
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .args(Self::stealth_launch_extra_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| BrowserError::Transport(format!("failed to spawn browser: {e}")))?;

        for _ in 0..40 {
            if let Ok(Some((port, ws_path))) = read_active_port_file(&port_file) {
                let ws_url = format!("ws://127.0.0.1:{port}{ws_path}");
                if let Ok(client) = CdpClient::connect_ws(&ws_url).await {
                    return Ok(LaunchedBrowser {
                        client,
                        mode: LaunchMode::StealthPipeProfile,
                        child: Some(child),
                        profile_dir: Some(profile),
                    });
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        let _ = child.kill().await;
        let _ = child.wait().await;
        Err(BrowserError::Timeout)
    }

    #[cfg(target_os = "macos")]
    fn os_candidate_executables() -> Vec<(&'static str, PathBuf)> {
        vec![
            (
                "Google Chrome",
                PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            ),
            (
                "Google Chrome Canary",
                PathBuf::from(
                    "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
                ),
            ),
            (
                "Microsoft Edge",
                PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
            ),
            (
                "Brave Browser",
                PathBuf::from("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
            ),
            (
                "Arc",
                PathBuf::from("/Applications/Arc.app/Contents/MacOS/Arc"),
            ),
        ]
    }

    #[cfg(target_os = "windows")]
    fn os_candidate_executables() -> Vec<(&'static str, PathBuf)> {
        let mut out = Vec::new();
        for base in [
            std::env::var_os("ProgramFiles"),
            std::env::var_os("ProgramFiles(x86)"),
            std::env::var_os("LOCALAPPDATA"),
        ]
        .into_iter()
        .flatten()
        {
            let root = PathBuf::from(base);
            out.push(("Google Chrome", root.join("Google\\Chrome\\Application\\chrome.exe")));
            out.push(("Microsoft Edge", root.join("Microsoft\\Edge\\Application\\msedge.exe")));
            out.push(("Brave Browser", root.join("BraveSoftware\\Brave-Browser\\Application\\brave.exe")));
        }
        out
    }

    #[cfg(target_os = "linux")]
    fn os_candidate_executables() -> Vec<(&'static str, PathBuf)> {
        vec![
            ("Google Chrome", PathBuf::from("/usr/bin/google-chrome")),
            ("Chromium", PathBuf::from("/usr/bin/chromium")),
            ("Chromium Browser", PathBuf::from("/usr/bin/chromium-browser")),
            ("Microsoft Edge", PathBuf::from("/usr/bin/microsoft-edge")),
            ("Brave Browser", PathBuf::from("/usr/bin/brave-browser")),
        ]
    }

    #[cfg(target_os = "macos")]
    fn os_user_data_dirs() -> Vec<PathBuf> {
        let Some(support) = dirs::data_dir() else {
            return vec![];
        };
        vec![
            support.join("Google/Chrome"),
            support.join("Google/Chrome Canary"),
            support.join("Microsoft Edge"),
            support.join("BraveSoftware/Brave-Browser"),
        ]
    }

    #[cfg(target_os = "windows")]
    fn os_user_data_dirs() -> Vec<PathBuf> {
        let Some(local) = dirs::data_local_dir() else {
            return vec![];
        };
        vec![
            local.join("Google\\Chrome\\User Data"),
            local.join("Microsoft\\Edge\\User Data"),
            local.join("BraveSoftware\\Brave-Browser\\User Data"),
        ]
    }

    #[cfg(target_os = "linux")]
    fn os_user_data_dirs() -> Vec<PathBuf> {
        let Some(cfg) = dirs::config_dir() else {
            return vec![];
        };
        vec![
            cfg.join("google-chrome"),
            cfg.join("chromium"),
            cfg.join("microsoft-edge"),
            cfg.join("BraveSoftware/Brave-Browser"),
        ]
    }
}

#[cfg(unix)]
fn regex_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        if matches!(
            ch,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(unix)]
fn create_cloexec_pipe() -> Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd), BrowserError> {
    use std::os::fd::FromRawFd;
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element stack buffer for `libc::pipe`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(BrowserError::Transport(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    for fd in fds {
        // SAFETY: `fd` is a newly created descriptor returned by `libc::pipe`.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: Both descriptors are valid and not yet wrapped in `OwnedFd`.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(BrowserError::Transport(err.to_string()));
        }
    }
    // SAFETY: Both descriptors returned by `pipe` are newly created and owned.
    Ok(unsafe {
        (
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        )
    })
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn read_active_port_file(path: &Path) -> Result<Option<(u16, String)>, std::io::Error> {
    let raw = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Err(e),
        Err(_) => return Ok(None),
    };
    let mut lines = raw.lines();
    let Some(port) = lines.next().and_then(|s| s.trim().parse::<u16>().ok()) else {
        return Ok(None);
    };
    let Some(ws_path) = lines.next().map(str::trim) else {
        return Ok(None);
    };
    if ws_path.starts_with('/') {
        Ok(Some((port, ws_path.to_string())))
    } else {
        Ok(None)
    }
}

pub fn parse_active_port_file(path: &Path) -> Option<(u16, String)> {
    read_active_port_file(path).ok().flatten()
}

pub fn is_valid_loopback_devtools_ws(ws_url: &str) -> bool {
    let trimmed = ws_url.trim();
    let Some(rest) = trimmed.strip_prefix("ws://") else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    let full_path = format!("/{path}");
    let Some(browser_id) = full_path.strip_prefix("/devtools/browser/") else {
        return false;
    };
    if browser_id.trim().is_empty() || browser_id.contains(char::is_whitespace) {
        return false;
    }
    let port_str = if let Some(after_v6) = authority.strip_prefix("[::1]:") {
        after_v6
    } else if let Some(after_v4) = authority.strip_prefix("127.0.0.1:") {
        after_v4
    } else if let Some(after_lh) = authority.strip_prefix("localhost:") {
        after_lh
    } else {
        return false;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        return false;
    };
    is_local_port_reachable(port)
}

pub fn is_local_port_reachable(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(80)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn stale_devtools_active_port_is_ignored_and_live_port_is_detected() {
        let dir = std::env::temp_dir().join(format!("anycu-port-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("DevToolsActivePort");

        // Closed port must not report as reachable
        let unused_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = unused_listener.local_addr().unwrap().port();
        drop(unused_listener);
        std::fs::write(&file, format!("{closed_port}\n/devtools/browser/test\n")).unwrap();
        let (p, path) = parse_active_port_file(&file).unwrap();
        assert_eq!(p, closed_port);
        assert_eq!(path, "/devtools/browser/test");
        assert!(!is_local_port_reachable(p));

        // Open port must report as reachable
        let live_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let open_port = live_listener.local_addr().unwrap().port();
        std::fs::write(&file, format!("{open_port}\n/devtools/browser/live\n")).unwrap();
        let (p2, path2) = parse_active_port_file(&file).unwrap();
        assert_eq!(p2, open_port);
        assert_eq!(path2, "/devtools/browser/live");
        assert!(is_local_port_reachable(p2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stealth_launch_flags_prevent_occlusion_without_automation_markers() {
        let args = BrowserDiscovery::stealth_launch_extra_args();
        assert!(args.contains(&"--disable-backgrounding-occluded-windows"));
        assert!(args.contains(&"--disable-renderer-backgrounding"));
        assert!(args.contains(&"--disable-background-timer-throttling"));
        assert!(!args.iter().any(|a| a.contains("enable-automation")));
        #[cfg(target_os = "windows")]
        assert!(args.contains(&"--disable-features=CalculateNativeWinOcclusion"));
    }

    #[cfg(unix)]
    #[test]
    fn discovery_surfaces_permission_denied_and_supports_config_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("anycu-tcc-disc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let denied_dir = base.join("chrome-denied");
        std::fs::create_dir_all(&denied_dir).unwrap();
        let port_file = denied_dir.join("DevToolsActivePort");
        std::fs::write(&port_file, "51235\n/devtools/browser/abc\n").unwrap();
        std::fs::set_permissions(&port_file, std::fs::Permissions::from_mode(0o000)).unwrap();

        // PermissionDenied must be preserved instead of misreporting NotEnabled.
        // Note: when running as root (uid 0), chmod 000 is bypassed, so only assert Denied for non-root.
        let status = BrowserDiscovery::discover_native_devtools_status_in(
            std::slice::from_ref(&denied_dir),
            None,
            None,
        );
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                matches!(status, NativeDevToolsDiscovery::PermissionDenied { .. }),
                "expected PermissionDenied, got {status:?}"
            );
        }

        // Config file fallback rescues discovery when DevToolsActivePort is inaccessible
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg_file = base.join("chrome-devtools-ws");
        std::fs::write(&cfg_file, format!("ws://127.0.0.1:{port}/devtools/browser/cfg-id\n")).unwrap();
        let rescued = BrowserDiscovery::discover_native_devtools_status_in(
            std::slice::from_ref(&denied_dir),
            None,
            Some(&cfg_file),
        );
        assert_eq!(
            rescued,
            NativeDevToolsDiscovery::Active {
                ws_url: format!("ws://127.0.0.1:{port}/devtools/browser/cfg-id"),
                source: cfg_file.display().to_string(),
            }
        );

        let _ = std::fs::set_permissions(&port_file, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::remove_dir_all(&base);
    }
}
