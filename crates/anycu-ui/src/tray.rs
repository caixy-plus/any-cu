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
    let (rgba, width, height) = render_status_icon_rgba(state);
    Image::new_owned(rgba, width, height)
}

#[derive(Clone, Copy)]
struct StatusPalette {
    core_light: (f32, f32, f32),
    core_vivid: (f32, f32, f32),
    core_deep: (f32, f32, f32),
    badge: Option<(f32, f32, f32)>,
}

fn status_palette(state: HudStateKind) -> StatusPalette {
    match state {
        HudStateKind::Idle => StatusPalette {
            core_light: (224.0, 242.0, 254.0),
            core_vivid: (56.0, 189.0, 248.0),
            core_deep: (2.0, 132.0, 199.0),
            badge: None,
        },
        HudStateKind::ActiveDesktop => StatusPalette {
            core_light: (209.0, 250.0, 229.0),
            core_vivid: (16.0, 185.0, 129.0),
            core_deep: (4.0, 120.0, 87.0),
            badge: Some((52.0, 211.0, 153.0)),
        },
        HudStateKind::ActiveBrowser => StatusPalette {
            core_light: (207.0, 250.0, 254.0),
            core_vivid: (6.0, 182.0, 212.0),
            core_deep: (14.0, 116.0, 144.0),
            badge: Some((34.0, 211.0, 238.0)),
        },
        HudStateKind::PermissionAlert => StatusPalette {
            core_light: (254.0, 243.0, 199.0),
            core_vivid: (245.0, 158.0, 11.0),
            core_deep: (180.0, 83.0, 9.0),
            badge: Some((251.0, 191.0, 36.0)),
        },
        HudStateKind::Paused => StatusPalette {
            core_light: (254.0, 226.0, 226.0),
            core_vivid: (239.0, 68.0, 68.0),
            core_deep: (185.0, 28.0, 28.0),
            badge: Some((248.0, 113.0, 113.0)),
        },
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn lerp_rgb(a: (f32, f32, f32), b: (f32, f32, f32), t: f32) -> (f32, f32, f32) {
    (lerp(a.0, b.0, t), lerp(a.1, b.1, t), lerp(a.2, b.2, t))
}

fn over_rgb(dst: (f32, f32, f32), src: (f32, f32, f32), alpha: f32) -> (f32, f32, f32) {
    lerp_rgb(dst, src, alpha.clamp(0.0, 1.0))
}

/// Renders the full-bleed 64x64 sapphire-glass system tray status icon as straight RGBA.
/// Windows downsamples it to SM_CXSMICON..32px and macOS scales it into an 18x18pt Retina slot.
pub(crate) fn render_status_icon_rgba(state: HudStateKind) -> (Vec<u8>, u32, u32) {
    let pal = status_palette(state);
    let size = 64u32;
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

            // Layer 1: Full-bleed rounded squircle badge (high contrast on both Light & Dark bars)
            let d_badge = sd_round_box(dx, dy, 29.5, 29.5, 14.2);
            let badge_alpha = smoothstep(0.85, -0.55, d_badge);

            let mut badge_rgb = (0.0f32, 0.0f32, 0.0f32);
            if badge_alpha > 0.002 {
                // Deep midnight-sapphire diagonal base gradient
                let diag_t = ((dx + dy) / 118.0 + 0.5).clamp(0.0, 1.0);
                let mut col = lerp_rgb((16.0, 42.0, 96.0), (5.0, 13.0, 34.0), diag_t);

                // Radial status-tinted ambient chamber glow behind the optical ring
                let r = (dx * dx + dy * dy).sqrt();
                let glow = smoothstep(25.0, 0.0, r).powf(1.4) * 0.34;
                col = over_rgb(col, pal.core_vivid, glow);

                // Subtle upper glass sheen reflection
                let sheen_t = smoothstep(2.0, -28.0, dy) * smoothstep(32.0, 4.0, dx.abs());
                col = over_rgb(col, (148.0, 206.0, 255.0), sheen_t * 0.14);

                // Layer 2: Stacked zero-hijack glass window cards
                let d_back = sd_round_box(dx, dy, 16.5, 22.2, 5.6);
                let peek_mask = smoothstep(14.5, 17.5, dy.abs());
                let back_fill = smoothstep(0.8, -0.8, d_back) * peek_mask * 0.14;
                let back_stroke = smoothstep(1.6, 0.35, d_back.abs()) * peek_mask * 0.58;
                col = over_rgb(col, (132.0, 198.0, 252.0), back_fill);
                col = over_rgb(col, (172.0, 222.0, 255.0), back_stroke);

                let d_front = sd_round_box(dx, dy, 22.0, 17.2, 5.8);
                let front_fill = smoothstep(0.8, -0.8, d_front) * 0.15;
                let front_stroke = smoothstep(1.75, 0.45, d_front.abs()) * 0.90;
                let card_tint = lerp_rgb((196.0, 232.0, 255.0), pal.core_light, 0.25);
                col = over_rgb(col, (110.0, 182.0, 248.0), front_fill);
                col = over_rgb(col, card_tint, front_stroke);

                // Layer 3: Luminous optical capture ring + soft status halo
                let ring_d = (r - 12.2).abs();
                let ring_halo = smoothstep(4.8, 0.8, ring_d) * 0.44;
                let ring_core = smoothstep(1.65, 0.45, ring_d) * 0.96;
                col = over_rgb(col, pal.core_vivid, ring_halo);
                let ring_rgb = lerp_rgb((224.0, 246.0, 255.0), pal.core_light, 0.32);
                col = over_rgb(col, ring_rgb, ring_core);

                // Layer 4: Bold 4-quadrant faceted crystal prism core
                let diamond_d = dx.abs() / 6.8 + dy.abs() / 9.0;
                let core_alpha = smoothstep(1.08, 0.88, diamond_d);
                if core_alpha > 0.002 {
                    let mut gem = if dx < 0.0 && dy < 0.0 {
                        lerp_rgb(pal.core_light, (255.0, 255.0, 255.0), 0.35)
                    } else if dy < 0.0 {
                        lerp_rgb(pal.core_light, pal.core_vivid, 0.45)
                    } else if dx < 0.0 {
                        lerp_rgb(pal.core_vivid, pal.core_light, 0.14)
                    } else {
                        lerp_rgb(pal.core_deep, pal.core_vivid, 0.35)
                    };
                    // Crisp vertical facet ridge glint down the center of the crystal
                    let ridge = smoothstep(1.3, 0.0, dx.abs()) * smoothstep(8.2, 0.0, dy.abs());
                    gem = over_rgb(gem, (255.0, 255.0, 255.0), ridge * 0.36);
                    col = over_rgb(col, gem, core_alpha);
                }

                // Dual-contrast squircle border: luminous inner rim (Dark bar) + dark outer anchor (Light bar)
                let rim_t = ((dx + dy) / 60.0 + 0.5).clamp(0.0, 1.0);
                let rim_base = lerp_rgb((175.0, 230.0, 255.0), (56.0, 128.0, 206.0), rim_t);
                let rim_rgb = lerp_rgb(rim_base, pal.core_vivid, 0.28);
                let inner_rim = smoothstep(1.25, 0.15, (d_badge + 1.85).abs()) * 0.72;
                col = over_rgb(col, rim_rgb, inner_rim);

                let outer_anchor = smoothstep(0.95, -0.15, (d_badge + 0.35).abs()) * 0.85;
                col = over_rgb(col, (3.0, 8.0, 22.0), outer_anchor);

                badge_rgb = col;
            }

            // Layer 5: Bottom-right status jewel badge for active/alert/paused states
            let mut out_rgb = badge_rgb;
            let mut out_a = badge_alpha;
            if let Some(dot_rgb) = pal.badge {
                let bx = dx - 20.5;
                let by = dy - 20.5;
                let br = (bx * bx + by * by).sqrt();

                let cutout_a = smoothstep(9.9, 8.7, br);
                if cutout_a > 0.002 {
                    let dot_a = smoothstep(7.3, 6.2, br);
                    let spec_r = ((dx - 18.5).powi(2) + (dy - 18.5).powi(2)).sqrt();
                    let spec = smoothstep(4.2, 0.0, spec_r) * 0.52;
                    let shaded_dot = over_rgb(dot_rgb, (255.0, 255.0, 255.0), spec);

                    let jewel_rgb = over_rgb((4.0, 10.0, 26.0), shaded_dot, dot_a);
                    let combined_a = cutout_a + out_a * (1.0 - cutout_a);
                    if combined_a > 0.001 {
                        out_rgb = (
                            (jewel_rgb.0 * cutout_a + out_rgb.0 * out_a * (1.0 - cutout_a))
                                / combined_a,
                            (jewel_rgb.1 * cutout_a + out_rgb.1 * out_a * (1.0 - cutout_a))
                                / combined_a,
                            (jewel_rgb.2 * cutout_a + out_rgb.2 * out_a * (1.0 - cutout_a))
                                / combined_a,
                        );
                        out_a = combined_a;
                    }
                }
            }

            if out_a > 0.002 {
                rgba[idx] = out_rgb.0.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = out_rgb.1.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = out_rgb.2.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    (rgba, size, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_STATES: [HudStateKind; 5] = [
        HudStateKind::Idle,
        HudStateKind::ActiveDesktop,
        HudStateKind::ActiveBrowser,
        HudStateKind::PermissionAlert,
        HudStateKind::Paused,
    ];

    fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> (u8, u8, u8, u8) {
        let i = ((y * width + x) * 4) as usize;
        (rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3])
    }

    fn rgb_dist(a: (f32, f32, f32), b: (f32, f32, f32)) -> f32 {
        let dr = a.0 - b.0;
        let dg = a.1 - b.1;
        let db = a.2 - b.2;
        (dr * dr + dg * dg + db * db).sqrt()
    }

    fn composite_over(px: (u8, u8, u8, u8), bg: (f32, f32, f32)) -> (f32, f32, f32) {
        let a = px.3 as f32 / 255.0;
        (
            px.0 as f32 * a + bg.0 * (1.0 - a),
            px.1 as f32 * a + bg.1 * (1.0 - a),
            px.2 as f32 * a + bg.2 * (1.0 - a),
        )
    }

    #[test]
    fn status_icon_fills_64x64_canvas_with_full_bleed_squircle() {
        let (rgba, w, h) = render_status_icon_rgba(HudStateKind::Idle);
        assert_eq!((w, h), (64, 64));
        assert_eq!(rgba.len(), 64 * 64 * 4);

        for (cx, cy) in [(0, 0), (63, 0), (0, 63), (63, 63)] {
            assert_eq!(
                pixel_at(&rgba, w, cx, cy).3,
                0,
                "outer corner ({cx}, {cy}) must stay transparent"
            );
        }

        let (mut min_x, mut max_x, mut min_y, mut max_y) = (w, 0u32, h, 0u32);
        for y in 0..h {
            for x in 0..w {
                if pixel_at(&rgba, w, x, y).3 >= 200 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(min_x <= 3, "min_x={min_x} should be <= 3");
        assert!(max_x >= 60, "max_x={max_x} should be >= 60");
        assert!(min_y <= 3, "min_y={min_y} should be <= 3");
        assert!(max_y >= 60, "max_y={max_y} should be >= 60");
    }

    #[test]
    fn status_icon_has_high_contrast_on_light_and_dark_taskbars() {
        let light_bg = (240.0, 243.0, 249.0);
        let dark_bg = (28.0, 31.0, 38.0);

        for state in ALL_STATES {
            let (rgba, w, h) = render_status_icon_rgba(state);
            let total = (w * h) as f32;
            let mut light_high = 0u32;
            let mut dark_high = 0u32;
            for y in 0..h {
                for x in 0..w {
                    let px = pixel_at(&rgba, w, x, y);
                    if rgb_dist(composite_over(px, light_bg), light_bg) >= 140.0 {
                        light_high += 1;
                    }
                    if rgb_dist(composite_over(px, dark_bg), dark_bg) >= 105.0 {
                        dark_high += 1;
                    }
                }
            }
            let light_ratio = light_high as f32 / total;
            let dark_ratio = dark_high as f32 / total;
            assert!(
                light_ratio >= 0.45,
                "{state:?} light taskbar contrast ratio {light_ratio:.3} < 0.45"
            );
            assert!(
                dark_ratio >= 0.12,
                "{state:?} dark taskbar contrast ratio {dark_ratio:.3} < 0.12"
            );
        }
    }

    #[test]
    fn status_icon_distinguishes_all_five_states_and_active_corner_badges() {
        let rendered: Vec<(HudStateKind, Vec<u8>, u32, u32)> = ALL_STATES
            .iter()
            .map(|&s| {
                let (rgba, w, h) = render_status_icon_rgba(s);
                (s, rgba, w, h)
            })
            .collect();

        for i in 0..rendered.len() {
            for j in (i + 1)..rendered.len() {
                assert_ne!(
                    rendered[i].1, rendered[j].1,
                    "{:?} and {:?} must render distinct icons",
                    rendered[i].0, rendered[j].0
                );
            }
        }

        let (_, idle_rgba, idle_w, _) = &rendered[0];
        let idle_px = pixel_at(idle_rgba, *idle_w, 52, 52);
        let idle_rgb = (idle_px.0 as f32, idle_px.1 as f32, idle_px.2 as f32);

        for (state, rgba, w, _) in &rendered[1..] {
            let px = pixel_at(rgba, *w, 52, 52);
            assert!(
                px.3 >= 240,
                "{state:?} corner badge at (52,52) alpha {} < 240",
                px.3
            );
            let dist = rgb_dist((px.0 as f32, px.1 as f32, px.2 as f32), idle_rgb);
            assert!(
                dist >= 90.0,
                "{state:?} corner badge distance from Idle {dist:.1} < 90.0"
            );
        }
    }
}
