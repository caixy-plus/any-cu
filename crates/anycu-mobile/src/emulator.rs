use std::collections::{HashMap, HashSet};

use anycu_core::{
    EmulatorKind, LinkedEmulatorWindow, MobileDeviceInfo, MobileDeviceType, MobilePlatform,
    Point, Rect, WindowInfo,
};

/// Minimum window dimensions to exclude emulator auxiliary toolbars / floating palettes.
const MIN_EMULATOR_WINDOW_DIM: f64 = 200.0;

#[derive(Debug, Clone, Copy)]
struct ChromeInsets {
    top: f64,
    right: f64,
    bottom: f64,
    left: f64,
}

fn chrome_insets_for(kind: EmulatorKind, win_bounds: Rect) -> ChromeInsets {
    // Only reserve side toolbar width when the window is wide enough to host one.
    let has_side = win_bounds.width >= 360.0;
    match kind {
        EmulatorKind::AndroidStudioAvd => ChromeInsets {
            top: 32.0,
            right: if has_side { 44.0 } else { 0.0 },
            bottom: 0.0,
            left: 0.0,
        },
        EmulatorKind::MuMu
        | EmulatorKind::LdPlayer
        | EmulatorKind::BlueStacks
        | EmulatorKind::Nox
        | EmulatorKind::Genymotion => ChromeInsets {
            top: 36.0,
            right: if has_side { 42.0 } else { 0.0 },
            bottom: 0.0,
            left: 0.0,
        },
        EmulatorKind::Scrcpy | EmulatorKind::Wsa => ChromeInsets {
            top: 30.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        },
        EmulatorKind::IosSimulator => ChromeInsets {
            top: 28.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        },
        EmulatorKind::Unknown => ChromeInsets {
            top: 30.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        },
    }
}

/// Estimates the **window-local** Android/iOS display viewport `Rect` inside an emulator host
/// window, excluding title bars / side toolbars and aspect-fitting `device_size`.
pub fn estimate_emulator_viewport(
    kind: EmulatorKind,
    win_bounds: Rect,
    device_size: Option<(u32, u32)>,
) -> Rect {
    if win_bounds.width <= 0.0 || win_bounds.height <= 0.0 {
        return Rect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
    }

    let insets = chrome_insets_for(kind, win_bounds);
    let content_x = insets.left.min(win_bounds.width * 0.25);
    let content_y = insets.top.min(win_bounds.height * 0.25);
    let avail_w = (win_bounds.width - content_x - insets.right.min(win_bounds.width * 0.25)).max(1.0);
    let avail_h =
        (win_bounds.height - content_y - insets.bottom.min(win_bounds.height * 0.25)).max(1.0);

    let Some((dev_w, dev_h)) = device_size.filter(|&(w, h)| w > 0 && h > 0) else {
        return Rect {
            x: content_x,
            y: content_y,
            width: avail_w,
            height: avail_h,
        };
    };

    let dev_aspect = f64::from(dev_w) / f64::from(dev_h);
    let avail_aspect = avail_w / avail_h;

    let (vp_w, vp_h) = if avail_aspect > dev_aspect {
        // Available space is wider than device display -> fit height, center horizontally
        let h = avail_h;
        let w = (h * dev_aspect).min(avail_w);
        (w, h)
    } else {
        // Available space is taller than device display -> fit width, center vertically
        let w = avail_w;
        let h = (w / dev_aspect).min(avail_h);
        (w, h)
    };

    Rect {
        x: content_x + (avail_w - vp_w) / 2.0,
        y: content_y + (avail_h - vp_h) / 2.0,
        width: vp_w,
        height: vp_h,
    }
}

/// Rebases a previously calibrated/estimated `LinkedEmulatorWindow` viewport to live window bounds.
/// Preserves window-local offsets on translation and scales proportionally on resize.
pub fn rebase_viewport(linked: &LinkedEmulatorWindow, live_window_bounds: Rect) -> Rect {
    if live_window_bounds.width <= 0.0 || live_window_bounds.height <= 0.0 {
        return Rect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
    }
    if linked.window_bounds.width <= 0.0 || linked.window_bounds.height <= 0.0 {
        return linked.viewport_rect;
    }
    let sx = live_window_bounds.width / linked.window_bounds.width;
    let sy = live_window_bounds.height / linked.window_bounds.height;
    Rect {
        x: linked.viewport_rect.x * sx,
        y: linked.viewport_rect.y * sy,
        width: linked.viewport_rect.width * sx,
        height: linked.viewport_rect.height * sy,
    }
}

/// Maps a point in device pixel coordinates (`0..device_w, 0..device_h`) to **global desktop screen
/// coordinates** expected by `DesktopBackend` (`post_click` / `post_drag` / `post_scroll`).
pub fn device_to_desktop_screen(
    pt: Point,
    device_size: (u32, u32),
    live_window_bounds: Rect,
    live_viewport: Rect,
) -> Point {
    let dev_w = f64::from(device_size.0.max(1));
    let dev_h = f64::from(device_size.1.max(1));
    Point {
        x: live_window_bounds.x + live_viewport.x + pt.x * (live_viewport.width / dev_w),
        y: live_window_bounds.y + live_viewport.y + pt.y * (live_viewport.height / dev_h),
    }
}

/// Inverse mapping: maps a **global desktop screen** coordinate back into device pixel space.
pub fn desktop_screen_to_device(
    screen_pt: Point,
    live_window_bounds: Rect,
    live_viewport: Rect,
    device_size: (u32, u32),
) -> Option<Point> {
    if device_size.0 == 0
        || device_size.1 == 0
        || live_viewport.width <= 0.0
        || live_viewport.height <= 0.0
    {
        return None;
    }
    let local_x = screen_pt.x - (live_window_bounds.x + live_viewport.x);
    let local_y = screen_pt.y - (live_window_bounds.y + live_viewport.y);
    if local_x < 0.0
        || local_y < 0.0
        || local_x > live_viewport.width
        || local_y > live_viewport.height
    {
        return None;
    }
    Some(Point {
        x: local_x * (f64::from(device_size.0) / live_viewport.width),
        y: local_y * (f64::from(device_size.1) / live_viewport.height),
    })
}

pub fn classify_window_emulator_kind(win: &WindowInfo) -> Option<EmulatorKind> {
    let app_id = win.target.app_identifier().to_ascii_lowercase();
    let app_name = win.app_name.to_ascii_lowercase();
    let title = win.title.to_ascii_lowercase();
    let combined_proc = format!("{app_id} {app_name}");

    if combined_proc.contains("scrcpy") {
        return Some(EmulatorKind::Scrcpy);
    }
    if combined_proc.contains("mumuplayer")
        || combined_proc.contains("nemuplayer")
        || combined_proc.contains("mumuvmmheadless")
        || title.contains("mumu")
    {
        return Some(EmulatorKind::MuMu);
    }
    if combined_proc.contains("dnplayer") || combined_proc.contains("ldplayer") {
        return Some(EmulatorKind::LdPlayer);
    }
    if combined_proc.contains("hd-player") || combined_proc.contains("bluestacks") {
        return Some(EmulatorKind::BlueStacks);
    }
    if combined_proc.contains("nox") && !combined_proc.contains("notepad") {
        return Some(EmulatorKind::Nox);
    }
    if combined_proc.contains("genymotion")
        || (combined_proc.contains("player") && title.contains("genymotion"))
    {
        return Some(EmulatorKind::Genymotion);
    }
    if combined_proc.contains("wsaclient") {
        return Some(EmulatorKind::Wsa);
    }
    if combined_proc.contains("iphonesimulator")
        || app_id == "simulator"
        || app_id == "simulator.exe"
        || (app_name == "simulator" && !title.is_empty())
    {
        return Some(EmulatorKind::IosSimulator);
    }
    if combined_proc.contains("qemu-system")
        || combined_proc.contains("emulator")
        || title.contains("android emulator")
    {
        return Some(EmulatorKind::AndroidStudioAvd);
    }
    None
}

fn aspect_proximity_score(win_bounds: Rect, kind: EmulatorKind, device_size: Option<(u32, u32)>) -> i32 {
    let Some((dw, dh)) = device_size.filter(|&(w, h)| w > 0 && h > 0) else {
        return 0;
    };
    let vp = estimate_emulator_viewport(kind, win_bounds, Some((dw, dh)));
    if vp.height <= 0.0 || win_bounds.height <= 0.0 {
        return 0;
    }
    let dev_aspect = f64::from(dw) / f64::from(dh);
    let win_aspect = win_bounds.width / win_bounds.height;
    let ratio_diff = (win_aspect - dev_aspect).abs();
    // Main display window closely mirrors the phone/tablet aspect ratio;
    // narrow sidebars / wide extended-control panels diverge significantly.
    if ratio_diff < 0.25 {
        30
    } else if ratio_diff < 0.55 {
        15
    } else {
        -20
    }
}

fn is_auxiliary_window_title(title_lc: &str) -> bool {
    title_lc.contains("extended controls")
        || title_lc.contains("toolbar")
        || (title_lc.contains("settings") && title_lc.contains("emulator"))
}

fn extract_emulator_port(device_id: &str) -> Option<&str> {
    if let Some(port) = device_id.strip_prefix("emulator-") {
        return Some(port);
    }
    device_id.rsplit_once(':').map(|(_, port)| port)
}

fn extract_avd_short_name(name: &str) -> &str {
    name.split(" (").next().unwrap_or(name).trim()
}

fn score_window_for_device(
    device: &MobileDeviceInfo,
    win: &WindowInfo,
    kind: EmulatorKind,
) -> Option<i32> {
    if win.is_minimized
        || win.bounds.width < MIN_EMULATOR_WINDOW_DIM
        || win.bounds.height < MIN_EMULATOR_WINDOW_DIM
    {
        return None;
    }

    let title_lc = win.title.to_ascii_lowercase();
    if is_auxiliary_window_title(&title_lc) {
        return None;
    }

    let id_lc = device.device_id.to_ascii_lowercase();
    let short_name_lc = extract_avd_short_name(&device.name).to_ascii_lowercase();

    // Platform compatibility check
    match device.platform {
        MobilePlatform::Ios if kind != EmulatorKind::IosSimulator => return None,
        MobilePlatform::Android if kind == EmulatorKind::IosSimulator => return None,
        _ => {}
    }

    // Real Android devices only link to Scrcpy windows
    if device.device_type == MobileDeviceType::Real && kind != EmulatorKind::Scrcpy {
        return None;
    }

    let mut score = 10;

    // Port / serial / name affinity
    if title_lc.contains(&id_lc) {
        score += 100;
    } else if let Some(port) = extract_emulator_port(&device.device_id)
        && (title_lc.contains(&format!(":{port}")) || title_lc.contains(port))
    {
        score += 80;
    }

    if !short_name_lc.is_empty() && title_lc.contains(&short_name_lc) {
        score += 75;
    }

    // Known third-party port <-> process affinity
    if ((id_lc.ends_with(":16384") || id_lc.ends_with(":7555")) && kind == EmulatorKind::MuMu)
        || (id_lc.ends_with(":62001") && kind == EmulatorKind::Nox)
        || (id_lc.ends_with(":58526") && kind == EmulatorKind::Wsa)
    {
        score += 60;
    } else if (id_lc.starts_with("emulator-") && kind == EmulatorKind::AndroidStudioAvd)
        || (id_lc.ends_with(":5555")
            && matches!(
                kind,
                EmulatorKind::BlueStacks | EmulatorKind::LdPlayer | EmulatorKind::MuMu
            ))
        || (kind == EmulatorKind::IosSimulator && device.platform == MobilePlatform::Ios)
    {
        score += 45;
    } else if kind == EmulatorKind::Scrcpy && device.device_type == MobileDeviceType::Real {
        score += 40;
    }

    score += aspect_proximity_score(win.bounds, kind, device.screen_size);
    // Prefer larger main surface when scores tie
    let area_bonus = ((win.bounds.width * win.bounds.height) / 100_000.0).min(20.0) as i32;
    score += area_bonus;

    (score > 0).then_some(score)
}

/// Correlates online mobile devices / emulators with desktop windows for R2 zero-hijack input.
/// Offline / unauthorized devices are never linked.
pub fn match_emulator_windows(
    devices: &[MobileDeviceInfo],
    windows: &[WindowInfo],
) -> HashMap<String, LinkedEmulatorWindow> {
    let mut candidate_windows: Vec<(&WindowInfo, EmulatorKind)> = windows
        .iter()
        .filter_map(|w| classify_window_emulator_kind(w).map(|k| (w, k)))
        .collect();

    // If a single PID owns multiple windows (e.g., QEMU main display + auxiliary toolbar),
    // filter to non-toolbar windows with >= 200x200 bounds.
    candidate_windows.retain(|(w, _)| {
        !w.is_minimized
            && w.bounds.width >= MIN_EMULATOR_WINDOW_DIM
            && w.bounds.height >= MIN_EMULATOR_WINDOW_DIM
    });

    // Build scored candidate pairs (score, device_idx, win_idx) and greedily assign 1-to-1
    let mut pairs: Vec<(i32, usize, usize)> = Vec::new();
    for (d_idx, dev) in devices.iter().enumerate() {
        if dev.state != "online" {
            continue;
        }
        for (w_idx, (win, kind)) in candidate_windows.iter().enumerate() {
            if let Some(score) = score_window_for_device(dev, win, *kind) {
                pairs.push((score, d_idx, w_idx));
            }
        }
    }

    pairs.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut used_devices: HashSet<usize> = HashSet::new();
    let mut used_windows: HashSet<usize> = HashSet::new();
    let mut result = HashMap::new();

    for (_score, d_idx, w_idx) in pairs {
        if used_devices.contains(&d_idx) || used_windows.contains(&w_idx) {
            continue;
        }
        let dev = &devices[d_idx];
        let (win, kind) = candidate_windows[w_idx];
        let viewport_rect = estimate_emulator_viewport(kind, win.bounds, dev.screen_size);
        result.insert(
            dev.device_id.clone(),
            LinkedEmulatorWindow {
                window_target: win.target.clone(),
                emulator_kind: kind,
                window_bounds: win.bounds,
                viewport_rect,
                calibrated: false,
            },
        );
        used_devices.insert(d_idx);
        used_windows.insert(w_idx);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use anycu_core::TargetId;

    fn desktop_win(
        app_id: &str,
        app_name: &str,
        title: &str,
        pid: u32,
        window_id: u64,
        bounds: Rect,
    ) -> WindowInfo {
        WindowInfo {
            target: TargetId::DesktopWindow {
                app_id: app_id.into(),
                pid,
                window_id,
            },
            app_name: app_name.into(),
            title: title.into(),
            bounds,
            is_minimized: false,
            is_focused: false,
        }
    }

    fn android_emu(device_id: &str, name: &str, size: (u32, u32)) -> MobileDeviceInfo {
        MobileDeviceInfo {
            device_id: device_id.into(),
            name: name.into(),
            platform: MobilePlatform::Android,
            device_type: MobileDeviceType::Emulator,
            os_version: "14".into(),
            state: "online".into(),
            screen_size: Some(size),
            linked_window: None,
        }
    }

    #[test]
    fn matches_qemu_avd_and_filters_auxiliary_toolbar_window() {
        let dev = android_emu(
            "emulator-5554",
            "twinklebot_e2e (sdk_gphone64_x86_64)",
            (1080, 2400),
        );
        // Tiny toolbar window from same PID (must be ignored)
        let toolbar = desktop_win(
            "qemu-system-x86_64.exe",
            "qemu-system-x86_64",
            "Extended controls",
            4001,
            10,
            Rect {
                x: 50.0,
                y: 50.0,
                width: 60.0,
                height: 500.0,
            },
        );
        // Main phone display window
        let main_win = desktop_win(
            "qemu-system-x86_64.exe",
            "qemu-system-x86_64",
            "Android Emulator - twinklebot_e2e:5554",
            4001,
            11,
            Rect {
                x: 100.0,
                y: 80.0,
                width: 450.0,
                height: 932.0,
            },
        );

        let linked = match_emulator_windows(&[dev], &[toolbar, main_win]);
        let info = linked.get("emulator-5554").expect("should link main window");
        assert_eq!(info.emulator_kind, EmulatorKind::AndroidStudioAvd);
        assert_eq!(
            info.window_target,
            TargetId::DesktopWindow {
                app_id: "qemu-system-x86_64.exe".into(),
                pid: 4001,
                window_id: 11
            }
        );
        assert!(info.viewport_rect.width > 300.0);
        assert!(info.viewport_rect.height > 700.0);
    }

    #[test]
    fn matches_mumu_ldplayer_bluestacks_nox_and_scrcpy() {
        let mumu = android_emu("127.0.0.1:16384", "MuMu", (1080, 1920));
        let nox = android_emu("127.0.0.1:62001", "Nox", (720, 1280));
        let real_scrcpy = MobileDeviceInfo {
            device_id: "R5CX123456".into(),
            name: "Pixel 8".into(),
            platform: MobilePlatform::Android,
            device_type: MobileDeviceType::Real,
            os_version: "14".into(),
            state: "online".into(),
            screen_size: Some((1080, 2400)),
            linked_window: None,
        };

        let w_mumu = desktop_win(
            "MuMuPlayer.exe",
            "MuMuPlayer",
            "MuMu Player 12",
            5001,
            1,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 500.0,
                height: 850.0,
            },
        );
        let w_nox = desktop_win(
            "Nox.exe",
            "Nox",
            "NoxPlayer",
            5002,
            2,
            Rect {
                x: 600.0,
                y: 0.0,
                width: 450.0,
                height: 800.0,
            },
        );
        let w_scrcpy = desktop_win(
            "scrcpy.exe",
            "scrcpy",
            "Pixel 8 (R5CX123456)",
            5003,
            3,
            Rect {
                x: 1100.0,
                y: 0.0,
                width: 420.0,
                height: 920.0,
            },
        );

        let linked = match_emulator_windows(&[mumu, nox, real_scrcpy], &[w_mumu, w_nox, w_scrcpy]);
        assert_eq!(linked["127.0.0.1:16384"].emulator_kind, EmulatorKind::MuMu);
        assert_eq!(linked["127.0.0.1:62001"].emulator_kind, EmulatorKind::Nox);
        assert_eq!(linked["R5CX123456"].emulator_kind, EmulatorKind::Scrcpy);
    }

    #[test]
    fn device_to_desktop_screen_and_inverse_round_trip_and_rebase() {
        let win_bounds = Rect {
            x: 100.0,
            y: 50.0,
            width: 444.0,
            height: 832.0,
        };
        let device_size = (1080, 2400);
        let vp = estimate_emulator_viewport(EmulatorKind::AndroidStudioAvd, win_bounds, Some(device_size));

        let dev_pt = Point { x: 540.0, y: 1200.0 };
        let screen_pt = device_to_desktop_screen(dev_pt, device_size, win_bounds, vp);
        assert!(screen_pt.x > win_bounds.x && screen_pt.x < win_bounds.x + win_bounds.width);
        assert!(screen_pt.y > win_bounds.y && screen_pt.y < win_bounds.y + win_bounds.height);

        let back = desktop_screen_to_device(screen_pt, win_bounds, vp, device_size).unwrap();
        assert!((back.x - dev_pt.x).abs() < 1e-6);
        assert!((back.y - dev_pt.y).abs() < 1e-6);

        // Outside viewport returns None
        assert!(
            desktop_screen_to_device(Point { x: 10.0, y: 10.0 }, win_bounds, vp, device_size)
                .is_none()
        );

        // Rebase on resize doubles viewport dimensions
        let linked = LinkedEmulatorWindow {
            window_target: TargetId::DesktopWindow {
                app_id: "qemu".into(),
                pid: 1,
                window_id: 2,
            },
            emulator_kind: EmulatorKind::AndroidStudioAvd,
            window_bounds: win_bounds,
            viewport_rect: vp,
            calibrated: true,
        };
        let resized = Rect {
            x: 200.0,
            y: 100.0,
            width: win_bounds.width * 2.0,
            height: win_bounds.height * 2.0,
        };
        let rebased = rebase_viewport(&linked, resized);
        assert!((rebased.width - vp.width * 2.0).abs() < 1e-6);
        assert!((rebased.height - vp.height * 2.0).abs() < 1e-6);
    }
}
