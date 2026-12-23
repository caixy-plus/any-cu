use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anycu_browser::BrowserDiscovery;
use anycu_core::{DaemonRequest, DaemonResponse};
#[cfg(target_os = "macos")]
use anycu_core::PermissionKind;
use anycu_daemon::{
    AnyCuEngine, AuditEntry, acquire_single_instance_lock, acquire_single_instance_lock_with_wait,
    bind_ipc_listener_with_retry, default_audit_log_path, default_ipc_socket_path,
    read_recent_audit_entries, relaunch_lock_wait_timeout, send_ipc_request, serve_ipc_listener,
};
use anycu_ui::{McpClientKind, render_mcp_config_json};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "anycu",
    version,
    about = "Cross-platform zero-hijack Rust + Tauri Computer Use & Stealth DOM MCP runtime"
)]
struct Cli {
    /// Start silently with only tray + floating HUD capsule (skip opening Control Panel)
    #[arg(long)]
    background: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run MCP stdio server (auto-connects/launches GUI daemon unless --headless is passed)
    Mcp {
        #[arg(long)]
        headless: bool,
    },
    /// Run background IPC daemon without GUI
    Daemon {
        #[arg(long)]
        headless: bool,
    },
    /// Diagnose OS permissions, stealth browsers, and IPC health
    Doctor,
    /// Request missing OS permissions from the running anyCu.app daemon
    RequestPermissions {
        /// Reset stale Accessibility entry for com.anycu.app before prompting
        #[arg(long)]
        reset: bool,
    },
    /// Print ready-to-paste MCP configuration for an AI coding client
    InstallMcp {
        #[arg(long, default_value = "claude")]
        client: String,
    },
    /// Download/verify Windows PP-OCRv5 ONNX models & DirectML runtime and warm up sessions
    InitOcr,
    /// Benchmark Windows OCR engines (PP-OCRv5 vs WinRT fallback) on a local screenshot image
    BenchOcr {
        image: PathBuf,
        #[arg(long, default_value_t = 3)]
        runs: usize,
    },
    /// Check for new GitHub Releases and self-update the anycu binary (SHA-256 verified)
    Update {
        /// Only check for updates without downloading or installing
        #[arg(long)]
        check: bool,
        /// Reinstall the latest release even if already on the same version
        #[arg(long)]
        force: bool,
    },
    /// Optional macOS L3 LockScreenGuardian (`AuthorizationPlugin`) helper
    LockHelper {
        #[command(subcommand)]
        action: LockHelperAction,
    },
}

#[derive(Subcommand)]
enum LockHelperAction {
    /// Inspect current bundle & system.login.screensaver status (read-only)
    Status,
    /// Install AnyCuLockGuardian.bundle into /Library/Security/SecurityAgentPlugins (requires sudo + --confirm-system-auth)
    Install {
        #[arg(long)]
        dylib: Option<PathBuf>,
        #[arg(long)]
        confirm_system_auth: bool,
    },
    /// Restore system.login.screensaver and uninstall AnyCuLockGuardian.bundle (requires sudo)
    Uninstall,
}

fn main() {
    #[cfg(target_os = "windows")]
    anycu_platform::windows::win32::ensure_per_monitor_v2_dpi_awareness();
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    match cli.command {
        None => run_gui_with_daemon(!cli.background),
        Some(Commands::Mcp { headless }) => {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            if let Err(e) = rt.block_on(anycu_mcp::run_stdio_mcp(headless)) {
                eprintln!("anycu mcp error: {e}");
                std::process::exit(1);
            }
        }
        Some(Commands::Daemon { headless: _ }) => {
            let _instance_guard = match acquire_startup_instance_lock(false) {
                Ok(Some(g)) => g,
                Ok(None) => {
                    tracing::info!("anyCu is already running; reusing existing instance");
                    eprintln!("anyCu is already running; reusing existing instance");
                    return;
                }
                Err(e) => {
                    eprintln!("failed to acquire single-instance lock: {e}");
                    std::process::exit(1);
                }
            };
            anycu_daemon::updater::cleanup_stale_old_binary();
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(async {
                let engine = AnyCuEngine::new_default();
                let listener = match bind_ipc_listener_with_retry(
                    None,
                    std::time::Duration::from_secs(3),
                )
                .await
                {
                    Ok(l) => l,
                    Err(e) => {
                        eprintln!("anycu daemon bind error: {e}");
                        std::process::exit(1);
                    }
                };
                if let Err(e) = serve_ipc_listener(engine, listener).await {
                    eprintln!("anycu daemon error: {e}");
                    std::process::exit(1);
                }
            });
        }
        Some(Commands::Doctor) => run_doctor(),
        Some(Commands::RequestPermissions { reset }) => run_request_permissions(reset),
        Some(Commands::InstallMcp { client }) => run_install_mcp(&client),
        Some(Commands::InitOcr) => run_init_ocr(),
        Some(Commands::BenchOcr { image, runs }) => run_bench_ocr(&image, runs),
        Some(Commands::Update { check, force }) => run_update(check, force),
        Some(Commands::LockHelper { action }) => run_lock_helper(action),
    }
}

fn acquire_startup_instance_lock(
    open_dashboard: bool,
) -> Result<Option<anycu_daemon::SingleInstanceGuard>, anycu_daemon::IpcError> {
    let relaunch_wait = relaunch_lock_wait_timeout();
    if !relaunch_wait.is_zero() {
        if let Some(guard) = acquire_single_instance_lock_with_wait(relaunch_wait)? {
            return Ok(Some(guard));
        }
        if open_dashboard && let Ok(rt) = tokio::runtime::Runtime::new() {
            let _ = rt.block_on(async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    send_ipc_request(None, &DaemonRequest::ShowDashboard),
                )
                .await
            });
        }
        return Ok(None);
    }

    if let Some(guard) = acquire_single_instance_lock()? {
        return Ok(Some(guard));
    }

    let req = if open_dashboard {
        DaemonRequest::ShowDashboard
    } else {
        DaemonRequest::Ping
    };
    let ipc_alive = tokio::runtime::Runtime::new().ok().is_some_and(|rt| {
        let probe_res = rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                send_ipc_request(None, &req),
            )
            .await
        });
        matches!(
            probe_res,
            Ok(Ok(DaemonResponse::Ack { .. } | DaemonResponse::Pong { .. }))
        )
    });
    let legacy_win_update = anycu_daemon::updater::stale_old_binary_exists();
    if !ipc_alive || legacy_win_update {
        return acquire_single_instance_lock_with_wait(std::time::Duration::from_secs(3));
    }
    Ok(None)
}

fn run_gui_with_daemon(open_dashboard: bool) {
    let _instance_guard = match acquire_startup_instance_lock(open_dashboard) {
        Ok(Some(g)) => g,
        Ok(None) => {
            tracing::info!("anyCu is already running; reusing existing instance");
            eprintln!("anyCu is already running; reusing existing instance");
            return;
        }
        Err(e) => {
            eprintln!("failed to acquire single-instance lock: {e}");
            std::process::exit(1);
        }
    };
    anycu_daemon::updater::cleanup_stale_old_binary();

    let rt = tokio::runtime::Runtime::new().expect("daemon tokio runtime");
    let listener = match rt.block_on(bind_ipc_listener_with_retry(
        None,
        std::time::Duration::from_secs(3),
    )) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind IPC listener: {e}");
            std::process::exit(1);
        }
    };

    let engine = AnyCuEngine::new_default();
    engine.set_runtime_handle(rt.handle().clone());
    let engine_bg = Arc::clone(&engine);

    std::thread::Builder::new()
        .name("anycu-daemon".into())
        .spawn(move || {
            rt.block_on(async move {
                if let Err(e) = serve_ipc_listener(engine_bg, listener).await {
                    tracing::error!("IPC server stopped: {e}");
                }
            });
        })
        .expect("spawn daemon thread");

    anycu_ui::run_gui_app(engine, open_dashboard);
}

#[cfg(target_os = "macos")]
fn run_request_permissions(reset: bool) {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let info = match rt.block_on(send_ipc_request(None, &DaemonRequest::ServiceInfo)) {
        Ok(DaemonResponse::ServiceInfo { permissions, .. }) => permissions,
        Ok(other) => {
            eprintln!("unexpected daemon response: {other:?}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!(
                "anyCu daemon is not running ({e}). Please launch /Applications/anyCu.app first."
            );
            std::process::exit(1);
        }
    };

    let mut needs_user_confirmation = false;

    if let Some(ax) = info
        .items
        .iter()
        .find(|i| i.kind == PermissionKind::Accessibility)
    {
        let scoped_only = ax
            .evidence
            .as_deref()
            .is_some_and(|e| e.contains("all_apps=false"));
        if !ax.granted || scoped_only || reset {
            println!(
                "Requesting Accessibility (控制整台 Mac 和所有 App){} from daemon...",
                if reset { " [resetting com.anycu.app TCC entry]" } else { "" }
            );
            match rt.block_on(send_ipc_request(
                None,
                &DaemonRequest::RequestPermission {
                    kind: PermissionKind::Accessibility,
                    reset_stale: reset,
                },
            )) {
                Ok(DaemonResponse::Ack { ok: true, .. }) => {
                    println!("  [✓] Accessibility granted.");
                }
                Ok(DaemonResponse::Ack { ok: false, .. }) => {
                    needs_user_confirmation = true;
                    println!(
                        "  [!] System prompt triggered (or awaiting user approval in System Settings -> Privacy & Security -> 系统与 App 保护覆盖)."
                    );
                }
                Ok(other) => {
                    needs_user_confirmation = true;
                    println!("  [!] Unexpected response: {other:?}");
                }
                Err(e) => {
                    eprintln!("failed to request Accessibility permission: {e}");
                    std::process::exit(1);
                }
            }
        } else {
            println!("  [✓] Accessibility already granted for all applications.");
        }
    }

    if let Some(sc) = info
        .items
        .iter()
        .find(|i| i.kind == PermissionKind::ScreenRecording)
    {
        if !sc.granted {
            println!("Requesting Screen Recording from daemon...");
            match rt.block_on(send_ipc_request(
                None,
                &DaemonRequest::RequestPermission {
                    kind: PermissionKind::ScreenRecording,
                    reset_stale: false,
                },
            )) {
                Ok(DaemonResponse::Ack { ok: true, .. }) => {
                    println!("  [✓] Screen Recording granted.");
                }
                Ok(DaemonResponse::Ack { ok: false, .. }) => {
                    needs_user_confirmation = true;
                    println!(
                        "  [!] Screen Recording prompt triggered (or awaiting user approval in System Settings -> Privacy & Security -> 录屏与系统录音)."
                    );
                }
                Ok(other) => {
                    needs_user_confirmation = true;
                    println!("  [!] Unexpected response: {other:?}");
                }
                Err(e) => {
                    eprintln!("failed to request Screen Recording permission: {e}");
                    std::process::exit(1);
                }
            }
        } else {
            println!("  [✓] Screen Recording already granted.");
        }
    }

    if let Some(chrome) = info
        .items
        .iter()
        .find(|i| i.kind == PermissionKind::ChromeRemoteDebugging)
        && !chrome.granted
        && chrome
            .evidence
            .as_deref()
            .is_some_and(|e| e.starts_with("permission_denied:"))
    {
        needs_user_confirmation = true;
        println!(
            "  [!] Full Disk Access required for Chrome DevToolsActivePort: open System Settings -> Privacy & Security -> 完全磁盘访问权限, click +, and select /Applications/anyCu.app."
        );
    }

    if needs_user_confirmation {
        let _ = rt.block_on(send_ipc_request(None, &DaemonRequest::ShowDashboard));
        println!("Opened anyCu Dashboard (Permissions tab) alongside system authorization.");
    } else {
        println!("All required permissions are ready.");
    }
}

#[cfg(not(target_os = "macos"))]
fn run_request_permissions(_reset: bool) {
    #[cfg(target_os = "windows")]
    {
        println!(
            "Windows does not require macOS-style Accessibility/Screen Recording TCC approvals.\nRun `anycu doctor` to inspect UIPI integrity level, OCR engines, and browser status."
        );
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        println!(
            "Interactive TCC permission prompts are macOS-only.\nRun `anycu doctor` to inspect AT-SPI/portal capabilities and browser status."
        );
    }
}

fn run_doctor() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let engine = AnyCuEngine::new_default();
    let perms = engine.check_permissions();
    let browsers = BrowserDiscovery::detect_installed_browsers();
    let daemon_info = rt
        .block_on(send_ipc_request(None, &DaemonRequest::ServiceInfo))
        .ok();
    let ipc_live = daemon_info.is_some();

    println!("anyCu Doctor (v{})", env!("CARGO_PKG_VERSION"));
    println!("  OS / Arch       : {} / {}", std::env::consts::OS, std::env::consts::ARCH);
    println!("  Zero-Hijack     : ENFORCED (NO_GLOBAL_HID_INJECTION, NO_VIRTUAL_CURSOR_OVERLAY)");
    println!("  IPC Socket      : {} ({})", default_ipc_socket_path().display(), if ipc_live { "running" } else { "idle" });
    let upd_status = rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            anycu_daemon::updater::check_for_updates(),
        )
        .await
    });
    match upd_status {
        Ok(Ok(info)) if info.update_available => {
            println!(
                "  Version Check   : v{} -> v{} available (run `anycu update` | {})",
                info.current_version, info.latest_version, info.release_url
            );
        }
        Ok(Ok(info)) => {
            println!("  Version Check   : v{} (up to date)", info.current_version);
        }
        Ok(Err(e)) => {
            println!("  Version Check   : v{} (check skipped: {e})", env!("CARGO_PKG_VERSION"));
        }
        Err(_) => {
            println!("  Version Check   : v{} (check skipped: timed out)", env!("CARGO_PKG_VERSION"));
        }
    }

    #[cfg(target_os = "macos")]
    {
        println!(
            "  macOS SkyLight  : {}",
            if anycu_platform::macos::input::skylight::is_available() {
                "available (optional)"
            } else {
                "unavailable (using public AX + CGEventPostToPid)"
            }
        );
        let lh = anycu_macos_lock_helper::installer::status();
        println!(
            "  L3 Lock Guardian: {}",
            if lh.bundle_installed && lh.mechanism_registered {
                "installed (AnyCuLockGuardian active)"
            } else {
                "not installed (optional; L1/L2 unprivileged lock-screen modes active)"
            }
        );
    }

    #[cfg(target_os = "windows")]
    {
        let tok = anycu_platform::windows::win32::current_process_token_info();
        let child = anycu_platform::windows::child_session::probe_child_session_support();
        let disp = anycu_platform::windows::win32::probe_display_topology();
        let ppocr_cached = anycu_platform::windows::ocr_models::verified_assets_if_ready().is_some();
        let ocr_dir = anycu_platform::windows::ocr_models::default_model_cache_dir();
        println!("  Windows Capture : WGC (3s Burst Pool, borderless) + PrintWindow fallback");
        println!(
            "  Windows UIA     : CacheRequest (TreeScope_Subtree) + PP-OCRv5 ({})",
            if ppocr_cached {
                format!("cached @ {}", ocr_dir.display())
            } else {
                format!("WinRT zh-Hans-CN fallback; run `anycu init-ocr` -> {}", ocr_dir.display())
            }
        );
        if let Some(DaemonResponse::ServiceInfo { ocr_engine: Some(ref eng), .. }) = daemon_info {
            println!("  Daemon OCR      : {eng}");
        }
        println!(
            "  Windows UIPI    : Integrity={}, uiAccess={}",
            tok.integrity_label, tok.ui_access
        );
        println!(
            "  Child Sessions  : {} ({})",
            if child.policy_enabled { "enabled" } else { "disabled" },
            child.detail
        );
        println!(
            "  Display Adapter : {} active displays / {}",
            disp.active_displays,
            if disp.iddcx_virtual_detected {
                "IddCx virtual display detected"
            } else {
                "no IddCx virtual display"
            }
        );
    }

    println!("\nPermissions:");
    for p in &perms.items {
        let icon = if !p.granted {
            "○"
        } else if p.inherited_from.is_some() {
            "继承"
        } else {
            "✓"
        };
        println!("  [{icon}] {} — {}", p.kind.display_name(), p.detail);
        if let Some(ev) = &p.evidence {
            println!("       evidence: {ev}");
        }
    }
    if let Some(DaemonResponse::ServiceInfo { permissions, .. }) = daemon_info {
        for daemon_p in &permissions.items {
            let local_p = perms.items.iter().find(|i| i.kind == daemon_p.kind);
            let differs = local_p.is_none_or(|l| {
                l.granted != daemon_p.granted
                    || l.inherited_from != daemon_p.inherited_from
                    || l.evidence != daemon_p.evidence
            });
            if differs {
                println!(
                    "  [Daemon {}] granted={} ({})",
                    daemon_p.kind.display_name(),
                    daemon_p.granted,
                    daemon_p.evidence.as_deref().unwrap_or(&daemon_p.detail)
                );
            }
        }
    }

    println!("\nDetected Browsers (No-Extension Stealth CDP):");
    if browsers.is_empty() {
        println!("  (none detected on standard paths or PATH; set ANYCU_CHROME_PATH if custom)");
    } else {
        for b in &browsers {
            let ws = b
                .native_ws_endpoint
                .as_deref()
                .unwrap_or("stealth --remote-debugging-pipe ready");
            println!("  - {} ({}) [{}]", b.name, b.executable.display(), ws);
        }
    }

    println!("\nMobile / ADB / Emulators:");
    let mobile_probe = rt.block_on(async {
        let mgr = anycu_mobile::MobileManager::system();
        let env = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            mgr.discover_environment(&[]),
        )
        .await
        .ok()?;
        let adb_ver = if let Some(ref adb) = env.adb_path {
            use anycu_mobile::CommandRunner as _;
            let runner = anycu_mobile::TokioCommandRunner::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                runner.run(adb, &["version"], std::time::Duration::from_secs(2)),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .and_then(|out| {
                out.stdout_lossy()
                    .lines()
                    .next()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
        } else {
            None
        };
        Some((env, adb_ver))
    });
    match mobile_probe {
        None => {
            println!("  (mobile environment probe timed out)");
        }
        Some((env, adb_ver)) => {
            match (&env.adb_path, &adb_ver) {
                (Some(path), Some(ver)) => println!("  ADB             : {path} ({ver})"),
                (Some(path), None) => println!("  ADB             : {path} (version unavailable)"),
                (None, _) => println!("  ADB             : not found (install Android platform-tools or set ANYCU_ADB_PATH)"),
            }
            println!(
                "  Emulator CLI    : {}",
                env.emulator_path
                    .as_deref()
                    .unwrap_or("not found (optional; set ANYCU_EMULATOR_PATH or ANDROID_HOME)")
            );
            #[cfg(target_os = "macos")]
            println!(
                "  iOS simctl      : {}",
                if env.simctl_available {
                    "available (Xcode Command Line Tools)"
                } else {
                    "unavailable"
                }
            );
            if env.devices.is_empty() {
                println!("  Devices         : (none connected)");
            } else {
                println!("  Devices ({}):", env.devices.len());
                for d in &env.devices {
                    let size = d
                        .screen_size
                        .map(|(w, h)| format!("{w}x{h}"))
                        .unwrap_or_else(|| "-".into());
                    let os = if d.os_version.is_empty() {
                        "-"
                    } else {
                        d.os_version.as_str()
                    };
                    println!(
                        "    - {} ({}) [{} / {:?} / state={} / os={} / {}]",
                        d.device_id,
                        d.name,
                        d.platform.as_str(),
                        d.device_type,
                        d.state,
                        os,
                        size
                    );
                }
            }
            if env.offline_emulators.is_empty() {
                println!("  Offline AVDs    : (none)");
            } else {
                println!("  Offline AVDs ({}):", env.offline_emulators.len());
                for e in &env.offline_emulators {
                    println!(
                        "    - {} [{} / {:?}]",
                        e.name,
                        e.platform.as_str(),
                        e.emulator_kind
                    );
                }
            }
        }
    }

    let audit_path = default_audit_log_path();
    let recent = read_recent_audit_entries(&audit_path, 2000);
    println!("\nRecent Daemon Audit ({}):", audit_path.display());
    if recent.is_empty() {
        println!("  (no audit entries recorded yet)");
    } else {
        let interesting: Vec<_> = recent
            .iter()
            .filter(|e| {
                !e.ok
                    || e.verified == Some(false)
                    || e.elapsed_ms >= 500
                    || e.stall_tag.is_some()
            })
            .collect();
        let shown: Vec<_> = if interesting.is_empty() {
            recent.iter().rev().take(5).collect()
        } else {
            interesting.into_iter().rev().take(10).collect()
        };
        println!(
            "  loaded {} recent entries (showing {} slow>=500ms / failed / stalled / latest):",
            recent.len(),
            shown.len()
        );
        for e in shown.into_iter().rev() {
            println!(
                "  - op={} ok={} verified={:?} elapsed={}ms ch={} target={} stall={} err={} note={}",
                e.op,
                e.ok,
                e.verified,
                e.elapsed_ms,
                e.channel.as_deref().unwrap_or("-"),
                e.target.as_deref().unwrap_or("-"),
                e.stall_tag.as_deref().unwrap_or("-"),
                e.error_code.as_deref().unwrap_or("-"),
                e.delivery_note.as_deref().unwrap_or("-"),
            );
        }
        print!("\n{}", format_bottleneck_digest(&recent));
    }
}

fn percentile_ms(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len() * pct).div_ceil(100).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

fn format_bottleneck_digest(entries: &[AuditEntry]) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    let _ = writeln!(out, "Bottleneck Digest (window={} entries):", entries.len());

    // 1. (op, channel) latency percentiles
    let mut groups: BTreeMap<(String, String), Vec<u64>> = BTreeMap::new();
    let mut err_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut stall_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut script_subcalls = 0usize;

    let mut lock_sum = 0u64;
    let mut lock_n = 0u64;
    let mut ax_sum = 0u64;
    let mut ax_n = 0u64;
    let mut cap_sum = 0u64;
    let mut cap_n = 0u64;
    let mut ocr_sum = 0u64;
    let mut ocr_n = 0u64;
    let mut enc_sum = 0u64;
    let mut enc_n = 0u64;

    for e in entries {
        groups
            .entry((
                e.op.clone(),
                e.channel.as_deref().unwrap_or("-").to_string(),
            ))
            .or_default()
            .push(e.elapsed_ms);

        if let Some(code) = &e.error_code {
            *err_counts.entry(code.clone()).or_insert(0) += 1;
        }
        if let Some(tag) = &e.stall_tag {
            let target = e.target.as_deref().unwrap_or("_global").to_string();
            *stall_counts.entry((target, tag.clone())).or_insert(0) += 1;
        }
        if e.via_script == Some(true) {
            script_subcalls += 1;
        }
        if e.op == "observe"
            && let Some(st) = &e.stages_ms
        {
            if let Some(v) = st.lock_wait_ms {
                lock_sum += v;
                lock_n += 1;
            }
            if let Some(v) = st.ax_ms {
                ax_sum += v;
                ax_n += 1;
            }
            if let Some(v) = st.capture_ms {
                cap_sum += v;
                cap_n += 1;
            }
            if let Some(v) = st.ocr_ms {
                ocr_sum += v;
                ocr_n += 1;
            }
            if let Some(v) = st.encode_ms {
                enc_sum += v;
                enc_n += 1;
            }
        }
    }

    let mut group_rows: Vec<_> = groups
        .into_iter()
        .map(|((op, ch), mut times)| {
            times.sort_unstable();
            let n = times.len();
            let p50 = percentile_ms(&times, 50);
            let p95 = percentile_ms(&times, 95);
            let max = *times.last().unwrap_or(&0);
            (op, ch, n, p50, p95, max)
        })
        .collect();
    group_rows.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| b.2.cmp(&a.2)));

    let _ = writeln!(out, "  Ops (n / p50 / p95 / max):");
    for (op, ch, n, p50, p95, max) in group_rows.into_iter().take(10) {
        let _ = writeln!(
            out,
            "    - {op} [{ch}]: n={n} p50={p50}ms p95={p95}ms max={max}ms"
        );
    }

    if ax_n > 0 || cap_n > 0 || ocr_n > 0 || enc_n > 0 || lock_n > 0 {
        let avg = |sum: u64, n: u64| -> String {
            sum.checked_div(n)
                .map_or_else(|| "-".into(), |v| format!("{v}ms"))
        };
        let _ = writeln!(
            out,
            "  Observe Stage Avg: lock={} ax={} capture={} ocr={} encode={}",
            avg(lock_sum, lock_n),
            avg(ax_sum, ax_n),
            avg(cap_sum, cap_n),
            avg(ocr_sum, ocr_n),
            avg(enc_sum, enc_n),
        );
    }

    if script_subcalls > 0 {
        let _ = writeln!(out, "  Script Subcalls (via_script=true): {script_subcalls}");
    }

    if !err_counts.is_empty() {
        let mut errs: Vec<_> = err_counts.into_iter().collect();
        errs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let summary: Vec<_> = errs
            .into_iter()
            .take(5)
            .map(|(k, c)| format!("{k}={c}"))
            .collect();
        let _ = writeln!(out, "  Top Errors: {}", summary.join(", "));
    }

    if !stall_counts.is_empty() {
        let mut stalls: Vec<_> = stall_counts.into_iter().collect();
        stalls.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let _ = writeln!(out, "  Top Stall Hotspots (target / stall_tag):");
        for ((target, tag), c) in stalls.into_iter().take(5) {
            let _ = writeln!(out, "    - {target} / {tag}: {c}");
        }
    }

    out
}

fn run_install_mcp(client_str: &str) {
    let Some(client) = McpClientKind::from_cli(client_str) else {
        eprintln!("Unsupported client `{client_str}`. Choose: claude, cursor, codex, antigravity, opencode");
        std::process::exit(2);
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("anycu"));
    println!("# {} MCP Configuration", client.label());
    println!("{}", render_mcp_config_json(client, &exe));
}

#[cfg(target_os = "macos")]
fn default_lock_helper_dylib_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("libanycu_macos_lock_helper.dylib");
        if sibling.is_file() {
            return sibling;
        }
        let deps = dir.join("deps").join("libanycu_macos_lock_helper.dylib");
        if deps.is_file() {
            return deps;
        }
    }
    PathBuf::from("target/release/libanycu_macos_lock_helper.dylib")
}

#[cfg(target_os = "macos")]
fn run_lock_helper(action: LockHelperAction) {
    use anycu_macos_lock_helper::installer;
    match action {
        LockHelperAction::Status => {
            let st = installer::status();
            println!("anyCu L3 LockScreenGuardian Status (macOS AuthorizationPlugin)");
            println!("  Bundle Path          : {}", st.bundle_path);
            println!("  Bundle Installed     : {}", st.bundle_installed);
            println!("  AuthDB Registered    : {}", st.mechanism_registered);
            println!("  AuthDB Readable      : {}", st.authdb_available);
            println!("  Effective Root       : {}", st.is_root);
            if !st.bundle_installed || !st.mechanism_registered {
                println!(
                    "\nNote: L1 (WakeAssertionGuard + Privacy Curtain) and L2 (Stealth CDP + AX lock-screen degradation)\n      already work unprivileged. To opt into system-level L3 LockScreenGuardian:\n        cargo build --release -p anycu-macos-lock-helper\n        sudo {} lock-helper install --confirm-system-auth",
                    std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "anycu".into())
                );
            } else {
                println!(
                    "\nTo uninstall cleanly and restore system.login.screensaver:\n  sudo {} lock-helper uninstall",
                    std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "anycu".into())
                );
            }
        }
        LockHelperAction::Install {
            dylib,
            confirm_system_auth,
        } => {
            let path = dylib.unwrap_or_else(default_lock_helper_dylib_path);
            match installer::install(&path, confirm_system_auth) {
                Ok(msg) => println!("{msg}"),
                Err(e) => {
                    eprintln!("lock-helper install error: {e}");
                    std::process::exit(1);
                }
            }
        }
        LockHelperAction::Uninstall => match installer::uninstall() {
            Ok(msg) => println!("{msg}"),
            Err(e) => {
                eprintln!("lock-helper uninstall error: {e}");
                std::process::exit(1);
            }
        },
    }
}

#[cfg(not(target_os = "macos"))]
fn run_lock_helper(_action: LockHelperAction) {
    println!("anycu lock-helper is only applicable on macOS (Windows/Linux use native CreateDesktopW / Weston / Xvfb workspaces).");
}

fn run_init_ocr() {
    #[cfg(target_os = "windows")]
    {
        println!(
            "Downloading and verifying PP-OCRv5 Mobile ONNX models + ONNX Runtime DirectML into {} ...",
            anycu_platform::windows::ocr_models::default_model_cache_dir().display()
        );
        match anycu_platform::windows::ppocr::warm_up_ppocr_sync() {
            Ok((kind, paths)) => {
                println!("PP-OCRv5 ready!");
                println!("  Active Engine : {}", kind.as_str());
                println!("  Det Model     : {}", paths.det_model.display());
                println!("  Rec Model     : {}", paths.rec_model.display());
                println!("  Dictionary    : {}", paths.dict_file.display());
                println!("  ORT Runtime   : {}", paths.ort_dll.display());
            }
            Err(e) => {
                eprintln!("anycu init-ocr failed: {e}");
                std::process::exit(1);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        println!("macOS uses built-in Apple Vision (ANE-accelerated); no model download required.");
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        println!("init-ocr is only required on Windows.");
    }
}

fn run_update(check_only: bool, force: bool) {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    println!("Checking for anyCu updates (current: v{})...", env!("CARGO_PKG_VERSION"));
    let check = match rt.block_on(anycu_daemon::updater::check_for_updates()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("anycu update check failed: {e}");
            std::process::exit(1);
        }
    };

    println!("  Current Version : v{}", check.current_version);
    println!("  Latest Release  : v{}", check.latest_version);
    println!("  Release URL     : {}", check.release_url);
    if let Some(ref asset) = check.asset_name {
        let size_kb = check.asset_size.unwrap_or(0) / 1024;
        println!("  Platform Asset  : {asset} ({size_kb} KB)");
    } else {
        println!(
            "  Platform Asset  : (none for {}/{})",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    }

    if check.update_available {
        println!("  Status          : update available (v{} -> v{})", check.current_version, check.latest_version);
    } else {
        println!("  Status          : up to date");
    }

    if check_only || (!check.update_available && !force) {
        return;
    }

    println!("Downloading and verifying SHA-256 checksum...");
    match rt.block_on(anycu_daemon::updater::download_and_install_update(&check, force)) {
        Ok(res) => {
            println!("Update complete: {}", res.message);
            if let Some(ref p) = res.installed_path {
                println!("  Installed Path  : {p}");
            }
            if res.restart_required {
                println!("Please restart any running `anycu` daemon/GUI process to use the new version.");
            }
        }
        Err(e) => {
            eprintln!("anycu update failed: {e}");
            std::process::exit(1);
        }
    }
}

fn run_bench_ocr(image: &std::path::Path, runs: usize) {
    let iters = runs.clamp(1, 20);
    let (rgba, width, height) = match anycu_platform::decode_image_file_rgba(image) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("bench-ocr image error: {e}");
            std::process::exit(2);
        }
    };
    let bounds = anycu_core::Rect {
        x: 0.0,
        y: 0.0,
        width: f64::from(width),
        height: f64::from(height),
    };
    println!(
        "Benchmarking OCR on {} ({width}x{height}, {iters} runs)...",
        image.display()
    );

    #[cfg(target_os = "windows")]
    {
        for use_dml in [true, false] {
            let label = if use_dml { "pp-ocrv5-dml" } else { "pp-ocrv5-cpu" };
            match anycu_platform::windows::ppocr::benchmark_ppocr_mode(
                &rgba, width, height, bounds, use_dml, iters,
            ) {
                Ok(report) => {
                    let kind = report.engine_kind;
                    let runs_out = report.runs;
                    let last_nodes = report.nodes;
                    let mut warm_sum = 0u128;
                    let mut warm_cnt = 0u128;
                    for (idx, (ms, st)) in runs_out.iter().enumerate() {
                        if idx > 0 || iters == 1 {
                            warm_sum += *ms;
                            warm_cnt += 1;
                        }
                        println!(
                            "  [{}] run {}: {}ms [det_pre={}ms det_ort={}ms det_post={}ms rec_pre={}ms rec_ort={}ms rec_ctc={}ms | boxes={} batches={} max_rec_w={} seq={} cls={}]",
                            kind.as_str(),
                            idx + 1,
                            ms,
                            st.det_pre_ms,
                            st.det_ort_ms,
                            st.det_post_ms,
                            st.rec_pre_ms,
                            st.rec_ort_ms,
                            st.rec_ctc_ms,
                            st.box_count,
                            st.rec_batches,
                            st.max_rec_w,
                            st.max_seq_len,
                            st.num_classes,
                        );
                    }
                    let avg = warm_sum.checked_div(warm_cnt).unwrap_or(0);
                    println!(
                        "  {} avg (excl. cold warmup if runs>1): {}ms ({} lines in last run)",
                        kind.as_str(),
                        avg,
                        last_nodes.len(),
                    );
                    for n in last_nodes.iter().take(12) {
                        println!("    - {}", n.name.as_deref().unwrap_or(""));
                    }
                }
                Err(e) => eprintln!("  [{label}] unavailable ({e}); skipping."),
            }
        }

        let t_winrt = std::time::Instant::now();
        match anycu_platform::windows::ocr::recognize_window_text_nodes_with_winrt(
            &rgba, width, height, bounds,
        ) {
            Ok(nodes) => {
                println!(
                    "  [winrt] {}ms ({} lines)",
                    t_winrt.elapsed().as_millis(),
                    nodes.len()
                );
                for n in nodes.iter().take(12) {
                    println!("    - {}", n.name.as_deref().unwrap_or(""));
                }
            }
            Err(e) => eprintln!("  [winrt] failed: {e}"),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (&rgba, bounds, iters);
        println!("bench-ocr targets Windows PP-OCRv5 vs WinRT comparison; run this command on Windows.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anycu_daemon::ObserveStageTimings;

    #[test]
    fn bottleneck_digest_summarizes_percentiles_stages_errors_and_stalls() {
        let entries = vec![
            AuditEntry {
                op: "observe".into(),
                target: Some("com.tencent.xinWeChat".into()),
                channel: Some("ax".into()),
                ok: true,
                elapsed_ms: 120,
                stages_ms: Some(ObserveStageTimings {
                    lock_wait_ms: Some(2),
                    ax_ms: Some(40),
                    capture_ms: Some(30),
                    ocr_ms: Some(10),
                    encode_ms: Some(38),
                }),
                ..Default::default()
            },
            AuditEntry {
                op: "observe".into(),
                target: Some("com.tencent.xinWeChat".into()),
                channel: Some("ax".into()),
                ok: true,
                elapsed_ms: 520,
                stages_ms: Some(ObserveStageTimings {
                    lock_wait_ms: Some(4),
                    ax_ms: Some(100),
                    capture_ms: Some(90),
                    ocr_ms: Some(200),
                    encode_ms: Some(126),
                }),
                stall_tag: Some("slow_observe".into()),
                via_script: Some(true),
                ..Default::default()
            },
            AuditEntry {
                op: "click".into(),
                target: Some("com.tencent.xinWeChat".into()),
                channel: Some("bg_msg".into()),
                ok: false,
                elapsed_ms: 15,
                error_code: Some("StaleSnapshot".into()),
                stall_tag: Some("stale_id_loop".into()),
                ..Default::default()
            },
        ];

        let digest = format_bottleneck_digest(&entries);
        assert!(digest.contains("window=3 entries"));
        assert!(digest.contains("observe [ax]: n=2 p50=120ms p95=520ms max=520ms"));
        assert!(digest.contains("Observe Stage Avg: lock=3ms ax=70ms capture=60ms ocr=105ms encode=82ms"));
        assert!(digest.contains("Script Subcalls (via_script=true): 1"));
        assert!(digest.contains("Top Errors: StaleSnapshot=1"));
        assert!(digest.contains("com.tencent.xinWeChat / stale_id_loop: 1"));
    }
}
