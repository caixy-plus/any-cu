pub mod commands;
pub mod hud_state;
pub mod mcp_snippets;
pub mod panel_ext;
pub mod pip_layout;
pub mod tray;

#[cfg(target_os = "macos")]
pub mod macos_permission_guide;
#[cfg(target_os = "macos")]
pub mod macos_pip_panel;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anycu_core::{HudEvent, HudStateKind};
use anycu_daemon::AnyCuEngine;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent, Wry};
use tokio::sync::broadcast::error::RecvError;

#[cfg(target_os = "macos")]
use crate::commands::push_pip_preview_frame;
use crate::commands::{
    AppUiState, hide_permission_guide_window, hide_pip_preview, open_or_focus_dashboard,
    set_pip_paused, show_pip_preview, tick_handoff_impl,
};
#[cfg(not(target_os = "macos"))]
use crate::commands::{PreviewFramePayload, encode_rgba_to_png_base64};
#[cfg(not(target_os = "macos"))]
use crate::hud_state::{HUD_COLLAPSED_HEIGHT, HUD_WIDTH};
use crate::hud_state::RecentActionRow;
#[cfg(not(target_os = "macos"))]
use crate::panel_ext::{configure_nonactivating_floating_panel, position_hud_top_right};
use crate::panel_ext::{configure_privacy_curtain_window, set_hud_visible_animated};

pub use mcp_snippets::{McpClientKind, render_mcp_config_json};

const EMBEDDED_WINDOW_ICON_PNG: &[u8] = include_bytes!("../icons/128x128@2x.png");
#[cfg(target_os = "macos")]
const EMBEDDED_DOCK_ICON_PNG: &[u8] = include_bytes!("../icons/512x512.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardTab {
    Overview,
    Permissions,
    Targets,
    Mcp,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run_gui_app(engine: Arc<AnyCuEngine>, open_dashboard_on_start: bool) {
    let ui_state = AppUiState::new(Arc::clone(&engine));

    let app = tauri::Builder::default()
        .manage(ui_state)
        .invoke_handler(tauri::generate_handler![
            commands::get_bootstrap_state,
            commands::refresh_targets,
            commands::recheck_permissions,
            commands::probe_permission,
            commands::probe_all_permissions,
            commands::connect_native_browser,
            commands::launch_stealth_browser,
            commands::connect_mobile_adb,
            commands::disconnect_mobile_device,
            commands::launch_mobile_emulator,
            commands::get_mcp_config_for_client,
            commands::open_permission_settings,
            commands::open_permission_guide,
            commands::request_permission,
            commands::reveal_app_in_finder,
            commands::trigger_hud_permission_guide,
            commands::toggle_pause,
            commands::emergency_stop,
            commands::copy_text,
            commands::preview_target,
            commands::set_hud_expanded,
            commands::open_dashboard,
            commands::hide_dashboard,
            commands::set_privacy_curtain,
            commands::trigger_curtain_relock,
            commands::check_for_updates,
            commands::install_update,
            commands::restart_app,
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            {
                let policy = if open_dashboard_on_start {
                    tauri::ActivationPolicy::Regular
                } else {
                    tauri::ActivationPolicy::Accessory
                };
                app.set_activation_policy(policy);
                install_macos_dock_icon();
            }

            let handle = app.handle().clone();
            let state = handle.state::<AppUiState>();
            let initial_perms = state.engine.check_permissions();
            let initial_paused = state.engine.is_paused();

            let tray_handles = tray::init_tray(&handle, &initial_perms, initial_paused)
                .expect("initialize system tray icon");
            *state.tray.lock().unwrap_or_else(|e| e.into_inner()) = Some(tray_handles);

            // Non-activating floating HUD capsule (Windows/Linux; macOS uses native menu bar status & ScreenCaptureKit preview).
            #[cfg(not(target_os = "macos"))]
            {
                let hud_win = WebviewWindowBuilder::new(
                    &handle,
                    "hud",
                    WebviewUrl::App("index.html?view=hud".into()),
                )
                .title("anyCu HUD")
                .inner_size(HUD_WIDTH, HUD_COLLAPSED_HEIGHT)
                .decorations(false)
                .transparent(true)
                .visible(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .resizable(false)
                .focused(false)
                .build()?;

                configure_nonactivating_floating_panel(&hud_win);
                position_hud_top_right(&hud_win, HUD_WIDTH, HUD_COLLAPSED_HEIGHT);
            }

            // Klip Light Glass Control Center Dashboard.
            let initial_tab = if open_dashboard_on_start
                && !initial_perms.missing_desktop_permissions().is_empty()
            {
                "permissions"
            } else {
                "overview"
            };
            let dash_url = format!("index.html?view=dashboard&tab={initial_tab}");
            let mut dash_builder =
                WebviewWindowBuilder::new(&handle, "dashboard", WebviewUrl::App(dash_url.into()))
                    .title("anyCu")
                    .inner_size(640.0, 540.0)
                    .min_inner_size(580.0, 480.0)
                    .center()
                    .visible(open_dashboard_on_start)
                    .focused(open_dashboard_on_start);
            if let Ok(win_icon) = tauri::image::Image::from_bytes(EMBEDDED_WINDOW_ICON_PNG) {
                dash_builder = dash_builder.icon(win_icon)?;
            }

            #[cfg(target_os = "macos")]
            {
                dash_builder = dash_builder
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true);
            }

            let dash_win = dash_builder.build()?;
            let dash_win_for_close = dash_win.clone();
            dash_win.on_window_event(move |ev| {
                if let WindowEvent::CloseRequested { api, .. } = ev {
                    api.prevent_close();
                    let _ = dash_win_for_close.hide();
                }
            });

            // Event-driven HUD/tray bridge: blocks on `hud_rx.recv()` with 0% idle CPU.
            spawn_hud_event_bridge(handle.clone(), Arc::clone(&engine));

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("build anyCu Tauri application");

    app.run(|_app_handle, _event| {});
}

fn spawn_hud_event_bridge(app: AppHandle<Wry>, engine: Arc<AnyCuEngine>) {
    let mut hud_rx = engine.subscribe_hud();

    tauri::async_runtime::spawn(async move {
        loop {
            let state = app.state::<AppUiState>();
            let (expired, needs_timer) = {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                let expired = guard
                    .handoff_flow
                    .cancel_if_expired(anycu_core::permissions::DEFAULT_HANDOFF_TIMEOUT);
                (
                    expired,
                    guard.visibility.visible || guard.handoff_flow.target_kind.is_some(),
                )
            };
            if expired {
                hide_permission_guide_window(&app);
            }

            if needs_timer {
                tokio::select! {
                    recv = hud_rx.recv() => {
                        if !handle_recv_result(&app, &state, recv) {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {
                        tick_idle_checks(&app, &state);
                    }
                }
            } else {
                match hud_rx.recv().await {
                    Ok(ev) => apply_hud_event(&app, &state, ev),
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
        }
    });
}

fn handle_recv_result(
    app: &AppHandle<Wry>,
    state: &AppUiState,
    res: Result<HudEvent, RecvError>,
) -> bool {
    match res {
        Ok(ev) => {
            apply_hud_event(app, state, ev);
            true
        }
        Err(RecvError::Lagged(_)) => true,
        Err(RecvError::Closed) => false,
    }
}

fn tick_idle_checks(app: &AppHandle<Wry>, state: &AppUiState) {
    tick_handoff_impl(app, state);

    let should_hide = {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        if guard.visibility.should_auto_hide(Instant::now()) {
            guard.visibility.mark_hidden();
            guard.state = HudStateKind::Idle;
            Some(guard.snapshot())
        } else {
            None
        }
    };

    if let Some(snap) = should_hide {
        if let Some(hud_win) = app.get_webview_window("hud") {
            set_hud_visible_animated(&hud_win, false);
        }
        hide_pip_preview(app, state);
        if let Some(tray) = state
            .tray
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            tray.set_state(HudStateKind::Idle);
            tray.set_tooltip("anyCu — 零抢占 Computer Use");
        }
        let _ = app.emit("anycu://hud-status", snap);
    }
}

fn apply_hud_event(app: &AppHandle<Wry>, state: &AppUiState, event: HudEvent) {
    let now = Instant::now();
    let tray_opt = state
        .tray
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    match event {
        HudEvent::OpenDashboard => {
            let perms = state.engine.check_permissions();
            if let Some(tray) = &tray_opt {
                tray.update_permissions(&perms);
            }
            let _ = app.emit("anycu://permissions-updated", perms.clone());
            let need_perms_tab = !perms.missing_desktop_permissions().is_empty()
                || perms.items.iter().any(|i| {
                    i.kind == anycu_core::PermissionKind::Accessibility
                        && i.evidence
                            .as_deref()
                            .is_some_and(|e| e.contains("all_apps=false"))
                });
            open_or_focus_dashboard(app, if need_perms_tab { Some("permissions") } else { None });
        }
        HudEvent::PermissionsUpdated(report) => {
            if let Some(tray) = &tray_opt {
                tray.update_permissions(&report);
            }
            let maybe_snap = {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(kind) = guard.missing_permission
                    && report.is_granted(kind)
                {
                    guard.missing_permission = None;
                    guard.state = HudStateKind::Idle;
                    guard.summary = "权限已就绪".into();
                    guard.visibility.set_permission_alert(false, now);
                    Some(guard.snapshot())
                } else {
                    None
                }
            };
            let _ = app.emit("anycu://permissions-updated", report);
            if let Some(snap) = maybe_snap {
                let _ = app.emit("anycu://hud-status", snap);
            }
        }
        HudEvent::PermissionRequired { kind, action_label } => {
            if let Some(tray) = &tray_opt {
                tray.set_state(HudStateKind::PermissionAlert);
            }
            let (became_visible, snap) = {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                guard.state = HudStateKind::PermissionAlert;
                guard.missing_permission = Some(kind);
                guard.summary = format!("{action_label}需要{}，点此授权", kind.display_name());
                let became_visible = guard.visibility.set_permission_alert(true, now);
                (became_visible, guard.snapshot())
            };
            if became_visible && let Some(hud_win) = app.get_webview_window("hud") {
                set_hud_visible_animated(&hud_win, true);
            }
            let _ = app.emit("anycu://hud-status", snap);
        }
        HudEvent::PausedChanged(p) => {
            if let Some(tray) = &tray_opt {
                tray.set_paused(p);
                tray.set_state(if p {
                    HudStateKind::Paused
                } else {
                    HudStateKind::Idle
                });
            }
            let (became_visible, snap) = {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                guard.paused = p;
                guard.state = if p {
                    HudStateKind::Paused
                } else {
                    HudStateKind::Idle
                };
                let became_visible = if p {
                    guard.visibility.on_work_activity(now)
                } else {
                    guard.visibility.on_idle_status(now);
                    false
                };
                (became_visible, guard.snapshot())
            };
            if became_visible && let Some(hud_win) = app.get_webview_window("hud") {
                set_hud_visible_animated(&hud_win, true);
            }
            if p {
                hide_pip_preview(app, state);
            } else {
                set_pip_paused(app, false);
            }
            let _ = app.emit("anycu://hud-status", snap);
        }
        HudEvent::PrivacyCurtainChanged(enabled) => {
            if let Some(tray) = &tray_opt {
                tray.set_privacy_curtain(enabled);
            }
            let _ = app.emit("anycu://privacy-curtain", enabled);
            let app_clone = app.clone();
            let _ = app.run_on_main_thread(move || {
                if enabled {
                    let win = if let Some(existing) = app_clone.get_webview_window("curtain") {
                        existing
                    } else {
                        match WebviewWindowBuilder::new(
                            &app_clone,
                            "curtain",
                            WebviewUrl::App("index.html?view=curtain".into()),
                        )
                        .title("anyCu 离开隐私保护")
                        .decorations(false)
                        .transparent(true)
                        .always_on_top(true)
                        .skip_taskbar(true)
                        .resizable(false)
                        .visible(false)
                        .build()
                        {
                            Ok(w) => w,
                            Err(_) => return,
                        }
                    };
                    configure_privacy_curtain_window(&win);
                    let _ = win.show();
                    let _ = win.set_focus();
                } else if let Some(existing) = app_clone.get_webview_window("curtain") {
                    let _ = existing.hide();
                }
            });
        }
        HudEvent::StatusChanged {
            state: next_state,
            target_label,
            channel,
            summary,
            elapsed_ms,
            highlight_norm,
        } => {
            if let Some(tray) = &tray_opt {
                tray.set_state(next_state);
                let tip = match next_state {
                    HudStateKind::ActiveDesktop | HudStateKind::ActiveBrowser => {
                        if let Some(lbl) = &target_label {
                            format!("anyCu · {lbl} · {summary}")
                        } else {
                            format!("anyCu · {summary}")
                        }
                    }
                    HudStateKind::PermissionAlert => format!("anyCu · {summary}"),
                    HudStateKind::Paused => "anyCu — 已暂停".into(),
                    HudStateKind::Idle => "anyCu — 零抢占 Computer Use".into(),
                };
                tray.set_tooltip(&tip);
            }
            let pip_title = target_label
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("anyCu 自动化中")
                .to_string();
            let (became_visible, paused_now, snap) = {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                guard.state = next_state;
                guard.target_label = target_label;
                guard.active_channel = channel;
                guard.summary = summary.clone();
                guard.elapsed_ms = elapsed_ms;
                guard.highlight_norm = highlight_norm;
                if next_state != HudStateKind::PermissionAlert {
                    guard.missing_permission = None;
                    guard.visibility.set_permission_alert(false, now);
                }
                if guard.recent_rows.len() >= 10 {
                    guard.recent_rows.pop_back();
                }
                guard.recent_rows.push_front(RecentActionRow {
                    channel,
                    summary,
                    elapsed_ms,
                });
                let became_visible = match next_state {
                    HudStateKind::ActiveDesktop | HudStateKind::ActiveBrowser => {
                        guard.visibility.on_work_activity(now)
                    }
                    HudStateKind::PermissionAlert => {
                        guard.visibility.set_permission_alert(true, now);
                        guard.visibility.on_work_activity(now)
                    }
                    HudStateKind::Idle | HudStateKind::Paused => {
                        guard.visibility.on_idle_status(now);
                        false
                    }
                };
                (became_visible, guard.paused, guard.snapshot())
            };
            if matches!(
                next_state,
                HudStateKind::ActiveDesktop | HudStateKind::ActiveBrowser
            ) {
                show_pip_preview(app, state, pip_title, paused_now);
            } else if next_state == HudStateKind::Paused {
                hide_pip_preview(app, state);
            }
            if became_visible && let Some(hud_win) = app.get_webview_window("hud") {
                set_hud_visible_animated(&hud_win, true);
            }
            let _ = app.emit("anycu://hud-status", snap);
        }
        HudEvent::PreviewFrame(frame) => {
            let expanded = {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                guard.active_target = Some(frame.target.clone());
                guard.highlight_norm = frame.highlight_norm;
                guard.visibility.expanded
            };
            #[cfg(target_os = "macos")]
            {
                let _ = expanded;
                push_pip_preview_frame(app, state, frame);
            }
            #[cfg(not(target_os = "macos"))]
            if expanded
                && frame.width > 0
                && frame.height > 0
                && let Some(png_base64) =
                    encode_rgba_to_png_base64(frame.width, frame.height, frame.rgba)
            {
                let payload = PreviewFramePayload {
                    target: frame.target,
                    width: frame.width,
                    height: frame.height,
                    png_base64,
                    highlight_norm: frame.highlight_norm,
                };
                let _ = app.emit("anycu://preview-frame", payload);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn install_macos_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let icon_dir = dirs::home_dir()
        .map(|h| h.join(".anycu"))
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&icon_dir);
    let icon_path = icon_dir.join("anycu-dock-icon.png");
    let needs_write = std::fs::metadata(&icon_path)
        .map(|m| m.len() != EMBEDDED_DOCK_ICON_PNG.len() as u64)
        .unwrap_or(true);
    if needs_write && std::fs::write(&icon_path, EMBEDDED_DOCK_ICON_PNG).is_err() {
        return;
    }
    let Some(path_str) = icon_path.to_str() else {
        return;
    };
    let ns_path = NSString::from_str(path_str);
    if let Some(ns_img) = NSImage::initWithContentsOfFile(NSImage::alloc(), &ns_path) {
        let ns_app = NSApplication::sharedApplication(mtm);
        // SAFETY: Called on main thread during Tauri setup with a valid retained `NSImage`.
        unsafe {
            ns_app.setApplicationIconImage(Some(&ns_img));
        }
    }
}
