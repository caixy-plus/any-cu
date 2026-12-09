use std::path::PathBuf;
use std::sync::Arc;

use anycu_browser::BrowserDiscovery;
use anycu_core::DaemonRequest;
use anycu_daemon::{
    AnyCuEngine, acquire_single_instance_lock, bind_ipc_listener, default_audit_log_path,
    default_ipc_socket_path, read_recent_audit_entries, send_ipc_request, serve_ipc_listener,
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
    /// Print ready-to-paste MCP configuration for an AI coding client
    InstallMcp {
        #[arg(long, default_value = "claude")]
        client: String,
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
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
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
            let _instance_guard = match acquire_single_instance_lock() {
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
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(async {
                let engine = AnyCuEngine::new_default();
                let listener = match bind_ipc_listener(None).await {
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
        Some(Commands::InstallMcp { client }) => run_install_mcp(&client),
        Some(Commands::LockHelper { action }) => run_lock_helper(action),
    }
}

fn run_gui_with_daemon(open_dashboard: bool) {
    let _instance_guard = match acquire_single_instance_lock() {
        Ok(Some(g)) => g,
        Ok(None) => {
            if open_dashboard
                && let Ok(rt) = tokio::runtime::Runtime::new()
            {
                let _ = rt.block_on(send_ipc_request(None, &DaemonRequest::ShowDashboard));
            }
            tracing::info!("anyCu is already running; reusing existing instance");
            eprintln!("anyCu is already running; reusing existing instance");
            return;
        }
        Err(e) => {
            eprintln!("failed to acquire single-instance lock: {e}");
            std::process::exit(1);
        }
    };

    let rt = tokio::runtime::Runtime::new().expect("daemon tokio runtime");
    let listener = match rt.block_on(bind_ipc_listener(None)) {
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

fn run_doctor() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let engine = AnyCuEngine::new_default();
    let perms = engine.check_permissions();
    let browsers = BrowserDiscovery::detect_installed_browsers();
    let ipc_live = rt
        .block_on(send_ipc_request(None, &DaemonRequest::Ping))
        .is_ok();

    println!("anyCu Doctor (v{})", env!("CARGO_PKG_VERSION"));
    println!("  OS / Arch       : {} / {}", std::env::consts::OS, std::env::consts::ARCH);
    println!("  Zero-Hijack     : ENFORCED (NO_GLOBAL_HID_INJECTION, NO_VIRTUAL_CURSOR_OVERLAY)");
    println!("  IPC Socket      : {} ({})", default_ipc_socket_path().display(), if ipc_live { "running" } else { "idle" });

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
        println!("  Windows Capture : WGC (3s Burst Pool, borderless) + PrintWindow fallback");
        println!("  Windows UIA     : CacheRequest (TreeScope_Subtree) + Windows.Media.Ocr");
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

    let audit_path = default_audit_log_path();
    let recent = read_recent_audit_entries(&audit_path, 200);
    println!("\nRecent Daemon Audit ({}):", audit_path.display());
    if recent.is_empty() {
        println!("  (no audit entries recorded yet)");
    } else {
        let interesting: Vec<_> = recent
            .iter()
            .filter(|e| !e.ok || e.verified == Some(false) || e.elapsed_ms >= 500)
            .collect();
        let shown: Vec<_> = if interesting.is_empty() {
            recent.iter().rev().take(5).collect()
        } else {
            interesting.into_iter().rev().take(10).collect()
        };
        println!(
            "  loaded {} recent entries (showing {} slow>=500ms / failed / latest):",
            recent.len(),
            shown.len()
        );
        for e in shown.into_iter().rev() {
            println!(
                "  - op={} ok={} verified={:?} elapsed={}ms ch={} target={} err={} note={}",
                e.op,
                e.ok,
                e.verified,
                e.elapsed_ms,
                e.channel.as_deref().unwrap_or("-"),
                e.target.as_deref().unwrap_or("-"),
                e.error_code.as_deref().unwrap_or("-"),
                e.delivery_note.as_deref().unwrap_or("-"),
            );
        }
    }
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
