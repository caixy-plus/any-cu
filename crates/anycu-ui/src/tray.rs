use anycu_core::{DaemonRequest, HudStateKind, SystemPermissionsReport};
#[cfg(target_os = "macos")]
use anycu_platform::macos::window_tuck::{WindowMode, global_window_tucker};
use tauri::image::Image;
#[cfg(target_os = "macos")]
use tauri::menu::{CheckMenuItem, Submenu};
use tauri::menu::{MenuBuilder, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::commands;

#[derive(Clone)]
pub struct TrayHandles {
    tray: TrayIcon<Wry>,
    item_toggle_hud: Option<MenuItem<Wry>>,
    item_toggle_pip: Option<MenuItem<Wry>>,
    item_privacy_curtain: MenuItem<Wry>,
    item_pause: MenuItem<Wry>,
    item_perm_summary: MenuItem<Wry>,
}

impl TrayHandles {
    pub fn set_hud_pinned(&self, pinned: bool) {
        if let Some(item) = &self.item_toggle_hud {
            let _ = item.set_text(if pinned {
                "悬浮胶囊：已固定显示 ✓"
            } else {
                "悬浮胶囊：仅工作时自动显示"
            });
        }
    }

    pub fn set_pip_enabled(&self, enabled: bool) {
        if let Some(item) = &self.item_toggle_pip {
            let _ = item.set_text(if enabled {
                "自动化画中画小窗 ✓"
            } else {
                "自动化画中画小窗"
            });
        }
    }

    pub fn set_tooltip(&self, tip: &str) {
        let _ = self.tray.set_tooltip(Some(tip));
    }

    pub fn set_privacy_curtain(&self, enabled: bool) {
        let _ = self.item_privacy_curtain.set_text(if enabled {
            "离开模式（隐私遮罩）：已开启 ✓"
        } else {
            "离开模式（遮罩锁屏继续运行）"
        });
    }

    pub fn set_state(&self, state: HudStateKind) {
        let _ = self.tray.set_icon(Some(build_status_icon(state)));
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.item_pause.set_text(if paused {
            "恢复任务执行"
        } else {
            "暂停任务执行"
        });
    }

    pub fn update_permissions(&self, perms: &SystemPermissionsReport) {
        let _ = self.item_perm_summary.set_text(format_perm_summary(perms));
    }
}

pub fn init_tray(
    app: &AppHandle<Wry>,
    perms: &SystemPermissionsReport,
    paused: bool,
) -> Result<TrayHandles, String> {
    let item_open_dashboard =
        MenuItem::with_id(app, "open_dashboard", "打开主控面板", true, None::<&str>)
            .map_err(|e| e.to_string())?;
    #[cfg(not(target_os = "macos"))]
    let item_toggle_hud = Some(
        MenuItem::with_id(
            app,
            "toggle_hud",
            "悬浮胶囊：仅工作时自动显示",
            true,
            None::<&str>,
        )
        .map_err(|e| e.to_string())?,
    );
    #[cfg(target_os = "macos")]
    let item_toggle_hud: Option<MenuItem<Wry>> = None;
    #[cfg(target_os = "macos")]
    let item_toggle_pip = Some(
        MenuItem::with_id(
            app,
            "toggle_pip",
            "自动化画中画小窗 ✓",
            true,
            None::<&str>,
        )
        .map_err(|e| e.to_string())?,
    );
    #[cfg(not(target_os = "macos"))]
    let item_toggle_pip: Option<MenuItem<Wry>> = None;
    let item_privacy_curtain = MenuItem::with_id(
        app,
        "toggle_curtain",
        "离开模式（遮罩锁屏继续运行）",
        true,
        None::<&str>,
    )
    .map_err(|e| e.to_string())?;
    let item_pause = MenuItem::with_id(
        app,
        "toggle_pause",
        if paused {
            "恢复任务执行"
        } else {
            "暂停任务执行"
        },
        true,
        None::<&str>,
    )
    .map_err(|e| e.to_string())?;
    let item_stop_all = MenuItem::with_id(
        app,
        "emergency_stop",
        "紧急停止全部任务",
        true,
        None::<&str>,
    )
    .map_err(|e| e.to_string())?;
    let item_perm_summary = MenuItem::with_id(
        app,
        "perm_summary",
        format_perm_summary(perms),
        true,
        None::<&str>,
    )
    .map_err(|e| e.to_string())?;
    let item_mcp_config = MenuItem::with_id(
        app,
        "mcp_config",
        "MCP 接入配置...",
        true,
        None::<&str>,
    )
    .map_err(|e| e.to_string())?;
    let item_check_updates = MenuItem::with_id(
        app,
        "check_updates",
        "检查更新...",
        true,
        None::<&str>,
    )
    .map_err(|e| e.to_string())?;
    let item_quit = MenuItem::with_id(app, "quit", "退出 anyCu", true, None::<&str>)
        .map_err(|e| e.to_string())?;

    let sep1 = PredefinedMenuItem::separator(app).map_err(|e| e.to_string())?;
    let sep2 = PredefinedMenuItem::separator(app).map_err(|e| e.to_string())?;

    let mut menu_builder = MenuBuilder::new(app).item(&item_open_dashboard);
    #[cfg(target_os = "macos")]
    let (placement_menu, placement_items) = {
        let current = global_window_tucker().mode();
        let item = |id: &str, title: &str, mode| {
            CheckMenuItem::with_id(app, id, title, true, current == mode, None::<&str>)
                .map(|item| (item, mode))
                .map_err(|e| e.to_string())
        };
        let items = [
            item("window_in_place", "原位后台（推荐）", WindowMode::InPlace)?,
            item("window_smart", "智能收边", WindowMode::Smart)?,
            item("window_forced", "强制收边", WindowMode::Forced)?,
        ];
        let submenu = Submenu::with_items(
            app,
            "后台窗口模式",
            true,
            &[&items[0].0, &items[1].0, &items[2].0],
        )
        .map_err(|e| e.to_string())?;
        menu_builder = menu_builder.item(&submenu);
        (submenu, items)
    };
    if let Some(toggle_hud) = &item_toggle_hud {
        menu_builder = menu_builder.item(toggle_hud);
    }
    if let Some(toggle_pip) = &item_toggle_pip {
        menu_builder = menu_builder.item(toggle_pip);
    }
    let menu = menu_builder
        .item(&item_privacy_curtain)
        .item(&item_pause)
        .item(&item_stop_all)
        .item(&sep1)
        .item(&item_perm_summary)
        .item(&item_mcp_config)
        .item(&item_check_updates)
        .item(&sep2)
        .item(&item_quit)
        .build()
        .map_err(|e| e.to_string())?;

    let initial_state = if paused {
        HudStateKind::Paused
    } else {
        HudStateKind::Idle
    };

    let tray = TrayIconBuilder::with_id("anycu-tray")
        .icon(build_status_icon(initial_state))
        .menu(&menu)
        .tooltip("anyCu — 零抢占 Computer Use")
        .show_menu_on_left_click(true)
        .on_menu_event(move |app, event| {
            #[cfg(target_os = "macos")]
            if let Some((_, mode)) = placement_items
                .iter()
                .find(|(item, _)| item.id() == event.id())
            {
                let tucker = global_window_tucker();
                let title = match tucker.set_mode(*mode) {
                    Ok(()) => "后台窗口模式",
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        "后台窗口模式（操作中，请稍后重选）"
                    }
                    Err(err) => {
                        tracing::warn!("Window placement change: {err}");
                        if tucker.mode() == *mode {
                            "后台窗口模式（部分窗口未恢复，重选以重试）"
                        } else {
                            "后台窗口模式（保存失败）"
                        }
                    }
                };
                let _ = placement_menu.set_text(title);
                let current = tucker.mode();
                for (item, mode) in &placement_items {
                    let _ = item.set_checked(*mode == current);
                }
                return;
            }
            let state = app.state::<commands::AppUiState>();
            match event.id().as_ref() {
                "open_dashboard" => commands::open_or_focus_dashboard(app, None),
                "toggle_hud" => {
                    commands::toggle_hud_pinned_impl(app, &state);
                }
                "toggle_pip" => {
                    commands::toggle_pip_enabled_impl(app, &state);
                }
                "toggle_curtain" => {
                    let next = !state.engine.is_privacy_curtain_active();
                    state
                        .engine
                        .spawn_dispatch(DaemonRequest::SetPrivacyCurtain { enabled: next });
                }
                "toggle_pause" => {
                    let next = !state.engine.is_paused();
                    state
                        .engine
                        .spawn_dispatch(DaemonRequest::SetPaused { paused: next });
                }
                "emergency_stop" => {
                    state.engine.spawn_dispatch(DaemonRequest::EmergencyStop);
                }
                "perm_summary" => commands::open_or_focus_dashboard(app, Some("permissions")),
                "mcp_config" => commands::open_or_focus_dashboard(app, Some("mcp")),
                "check_updates" => {
                    commands::open_or_focus_dashboard(app, Some("overview"));
                    if let Some(win) = app.get_webview_window("dashboard") {
                        let _ = win.emit("anycu://trigger-update-check", ());
                    }
                }
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .build(app)
        .map_err(|e| format!("failed to build system tray icon: {e}"))?;

    Ok(TrayHandles {
        tray,
        item_toggle_hud,
        item_toggle_pip,
        item_privacy_curtain,
        item_pause,
        item_perm_summary,
    })
}

fn format_perm_summary(perms: &SystemPermissionsReport) -> String {
    let missing = perms.missing_desktop_permissions().len();
    if missing > 0 {
        format!("权限：缺失 {missing} 项 (点击授权)")
    } else if perms.has_inherited_desktop_permissions() {
        "权限：宿主继承 (点击查看)".into()
    } else {
        "权限：独立就绪 ✓".into()
    }
}

fn build_status_icon(state: HudStateKind) -> Image<'static> {
    let (cr, cg, cb) = match state {
        HudStateKind::Idle => (148u8, 163u8, 184u8),
        HudStateKind::ActiveDesktop => (52u8, 211u8, 153u8),
        HudStateKind::ActiveBrowser => (56u8, 189u8, 248u8),
        HudStateKind::PermissionAlert => (251u8, 191u8, 36u8),
        HudStateKind::Paused => (248u8, 113u8, 113u8),
    };

    // Retina 36x36 (@2x 18pt) anti-aliased stacked-glass + optical lens + crystal diamond icon
    let size = 36u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let c = (size as f32 - 1.0) / 2.0;

    let smoothstep = |edge0: f32, edge1: f32, x: f32| -> f32 {
        let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let sd_round_box = |px: f32, py: f32, bx: f32, by: f32, r: f32| -> f32 {
        let qx = px.abs() - bx + r;
        let qy = py.abs() - by + r;
        let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
        let inside = qx.max(qy).min(0.0);
        out + inside - r
    };

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let idx = ((y * size + x) * 4) as usize;

            // Back parallel window rim (subtle top/bottom offset card)
            let d_back = sd_round_box(dx, dy, 10.5, 13.8, 3.6);
            let a_back_stroke = smoothstep(1.15, 0.25, d_back.abs());

            // Front main glass window frame
            let d_front = sd_round_box(dx, dy, 13.5, 10.6, 3.8);
            let a_front_fill = smoothstep(0.6, -0.6, d_front) * 0.16;
            let a_front_stroke = smoothstep(1.25, 0.30, d_front.abs());

            // Optical lens ring
            let r = (dx * dx + dy * dy).sqrt();
            let a_ring = smoothstep(1.15, 0.25, (r - 7.1).abs());

            // Faceted crystal prism diamond core (status-colored)
            let diamond_d = dx.abs() / 3.5 + dy.abs() / 4.8;
            let a_core = smoothstep(1.12, 0.78, diamond_d);

            let frame_alpha = (a_front_stroke
                .max(a_back_stroke * 0.55)
                .max(a_ring * 0.92)
                .max(a_front_fill))
            .clamp(0.0, 1.0);

            if a_core > 0.01 || frame_alpha > 0.01 {
                // Blend bright frosted white-silver frame with vivid status crystal core
                let out_a = (a_core + frame_alpha * (1.0 - a_core)).clamp(0.0, 1.0);
                let fr = 238.0f32;
                let fg = 244.0f32;
                let fb = 252.0f32;
                // Subtle facet highlight on upper-left half of crystal
                let facet_boost = if dx + dy * 0.5 < 0.0 { 26.0 } else { 0.0 };
                let sr = (cr as f32 + facet_boost).min(255.0);
                let sg = (cg as f32 + facet_boost).min(255.0);
                let sb = (cb as f32 + facet_boost).min(255.0);

                let premul_r = sr * a_core + fr * frame_alpha * (1.0 - a_core);
                let premul_g = sg * a_core + fg * frame_alpha * (1.0 - a_core);
                let premul_b = sb * a_core + fb * frame_alpha * (1.0 - a_core);

                rgba[idx] = (premul_r / out_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (premul_g / out_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (premul_b / out_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    Image::new_owned(rgba, size, size)
}
