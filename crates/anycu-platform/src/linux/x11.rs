use std::collections::HashSet;
use std::io::Cursor;
use std::thread;
use std::time::Duration;

use anycu_core::{AppInfo, MouseButton, Point, Rect, TargetId, WindowInfo};
use image::{
    ImageBuffer, ImageEncoder, Rgba,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ButtonPressEvent, ButtonReleaseEvent, ConnectionExt as _, EventMask,
    ImageFormat, KeyButMask, KeyPressEvent, KeyReleaseEvent, MotionNotifyEvent, Window,
};

use crate::PlatformError;

fn intern(conn: &impl Connection, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
}

fn read_prop_string(conn: &impl Connection, win: Window, atom: u32) -> Option<String> {
    let reply = conn
        .get_property(false, win, atom, AtomEnum::ANY, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&reply.value)
        .trim_end_matches('\0')
        .to_string();
    if text.is_empty() { None } else { Some(text) }
}

fn read_prop_u32(conn: &impl Connection, win: Window, atom: u32) -> Option<u32> {
    let reply = conn
        .get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    reply.value32()?.next()
}

pub fn list_x11_windows(
    display_name: Option<&str>,
    app_filter: Option<&str>,
    workspace_id: Option<&str>,
) -> Result<Vec<WindowInfo>, PlatformError> {
    let (conn, screen_num) = x11rb::connect(display_name)
        .map_err(|e| PlatformError::Internal(format!("X11 connect failed: {e}")))?;
    let root = conn.setup().roots[screen_num].root;

    let atom_client_list = intern(&conn, b"_NET_CLIENT_LIST");
    let atom_utf8_name = intern(&conn, b"_NET_WM_NAME");
    let atom_pid = intern(&conn, b"_NET_WM_PID");
    let atom_active = intern(&conn, b"_NET_ACTIVE_WINDOW");

    let active_win = atom_active
        .and_then(|a| conn.get_property(false, root, a, AtomEnum::WINDOW, 0, 1).ok()?.reply().ok())
        .and_then(|r| r.value32()?.next())
        .unwrap_or(0);

    let windows: Vec<u32> = if let Some(atom) = atom_client_list
        && let Ok(cookie) = conn.get_property(false, root, atom, AtomEnum::WINDOW, 0, 4096)
        && let Ok(reply) = cookie.reply()
        && let Some(iter) = reply.value32()
    {
        let v: Vec<u32> = iter.collect();
        if !v.is_empty() {
            v
        } else {
            conn.query_tree(root)
                .map_err(|e| PlatformError::Internal(e.to_string()))?
                .reply()
                .map(|r| r.children)
                .unwrap_or_default()
        }
    } else {
        conn.query_tree(root)
            .map_err(|e| PlatformError::Internal(e.to_string()))?
            .reply()
            .map(|r| r.children)
            .unwrap_or_default()
    };

    let filter_lc = app_filter.map(|f| f.to_ascii_lowercase());
    let own_pid = std::process::id();
    let mut out = Vec::new();

    for wid in windows {
        let Ok(geom_cookie) = conn.get_geometry(wid) else {
            continue;
        };
        let Ok(geom) = geom_cookie.reply() else {
            continue;
        };
        if geom.width < 20 || geom.height < 20 {
            continue;
        }
        let pid = atom_pid.and_then(|a| read_prop_u32(&conn, wid, a)).unwrap_or(0);
        if pid == own_pid {
            continue;
        }
        let title = atom_utf8_name
            .and_then(|a| read_prop_string(&conn, wid, a))
            .or_else(|| read_prop_string(&conn, wid, AtomEnum::WM_NAME.into()))
            .unwrap_or_default();
        let wm_class = read_prop_string(&conn, wid, AtomEnum::WM_CLASS.into())
            .unwrap_or_else(|| format!("x11:{wid}"));
        let app_name = wm_class.split('\0').next_back().unwrap_or(&wm_class).to_string();

        if let Some(ref f) = filter_lc
            && !app_name.to_ascii_lowercase().contains(f)
            && !title.to_ascii_lowercase().contains(f)
        {
            continue;
        }

        let (x, y) = conn
            .translate_coordinates(wid, root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (f64::from(r.dst_x), f64::from(r.dst_y)))
            .unwrap_or((f64::from(geom.x), f64::from(geom.y)));

        let target = match workspace_id {
            Some(ws) => TargetId::WorkspaceWindow {
                workspace_id: ws.to_string(),
                window_id: u64::from(wid),
            },
            None => TargetId::DesktopWindow {
                app_id: app_name.clone(),
                pid,
                window_id: u64::from(wid),
            },
        };

        out.push(WindowInfo {
            target,
            app_name,
            title,
            bounds: Rect {
                x,
                y,
                width: f64::from(geom.width),
                height: f64::from(geom.height),
            },
            is_minimized: false,
            is_focused: wid == active_win,
        });
    }

    Ok(out)
}

pub fn list_x11_apps(display_name: Option<&str>) -> Result<Vec<AppInfo>, PlatformError> {
    let wins = list_x11_windows(display_name, None, None)?;
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for w in wins {
        if let TargetId::DesktopWindow { app_id, pid, .. } = w.target
            && seen.insert((app_id.clone(), pid))
        {
            apps.push(AppInfo {
                app_id,
                name: w.app_name,
                pid,
                is_running: true,
            });
        }
    }
    Ok(apps)
}

pub fn window_bounds(display_name: Option<&str>, window_id: u64) -> Option<Rect> {
    let wid = u32::try_from(window_id).ok()?;
    let (conn, screen_num) = x11rb::connect(display_name).ok()?;
    let root = conn.setup().roots[screen_num].root;
    let geom = conn.get_geometry(wid).ok()?.reply().ok()?;
    let (x, y) = conn
        .translate_coordinates(wid, root, 0, 0)
        .ok()?
        .reply()
        .ok()
        .map(|r| (f64::from(r.dst_x), f64::from(r.dst_y)))
        .unwrap_or((f64::from(geom.x), f64::from(geom.y)));
    Some(Rect {
        x,
        y,
        width: f64::from(geom.width),
        height: f64::from(geom.height),
    })
}

pub type X11CaptureOutput = (Vec<u8>, Option<Vec<u8>>, u32, u32);

pub fn capture_x11_window(
    display_name: Option<&str>,
    window_id: u64,
    crop: Option<Rect>,
    include_raw_rgba: bool,
) -> Result<X11CaptureOutput, PlatformError> {
    let wid = u32::try_from(window_id)
        .map_err(|_| PlatformError::NotFound(format!("invalid X11 window id {window_id}")))?;
    let (conn, _) = x11rb::connect(display_name)
        .map_err(|e| PlatformError::Internal(format!("X11 connect failed: {e}")))?;

    let _ = conn.composite_redirect_window(wid, composite::Redirect::AUTOMATIC);
    let geom = conn
        .get_geometry(wid)
        .map_err(|e| PlatformError::NotFound(e.to_string()))?
        .reply()
        .map_err(|e| PlatformError::NotFound(e.to_string()))?;
    if geom.width < 2 || geom.height < 2 {
        return Err(PlatformError::WindowMinimized);
    }

    let img_reply = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            wid,
            0,
            0,
            geom.width,
            geom.height,
            u32::MAX,
        )
        .map_err(|e| PlatformError::Internal(format!("X11 GetImage failed: {e}")))?
        .reply()
        .map_err(|e| PlatformError::Internal(format!("X11 GetImage reply failed: {e}")))?;

    let w = u32::from(geom.width);
    let h = u32::from(geom.height);
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| PlatformError::Internal("X11 frame dimension overflow".into()))?;
    if img_reply.data.len() < expected {
        return Err(PlatformError::Internal("unexpected X11 ZPixmap pixel depth".into()));
    }

    let mut rgba = vec![0u8; expected];
    for (dst, src) in rgba.chunks_exact_mut(4).zip(img_reply.data[..expected].chunks_exact(4)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }

    let (fw, fh, final_rgba) = if let Some(c) = crop {
        let x0 = c.x.round() as i64;
        let y0 = c.y.round() as i64;
        let x1 = (c.x + c.width).round() as i64;
        let y1 = (c.y + c.height).round() as i64;
        let sx = x0.clamp(0, i64::from(w)) as u32;
        let sy = y0.clamp(0, i64::from(h)) as u32;
        let ex = x1.clamp(0, i64::from(w)) as u32;
        let ey = y1.clamp(0, i64::from(h)) as u32;
        if sx >= w || sy >= h || ex <= sx || ey <= sy {
            return Err(PlatformError::NotFound(
                "crop outside captured window".into(),
            ));
        }
        let sw = ex - sx;
        let sh = ey - sy;
        let buf: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(w, h, rgba)
            .ok_or_else(|| PlatformError::Internal("invalid X11 buffer dimensions".into()))?;
        (sw, sh, image::imageops::crop_imm(&buf, sx, sy, sw, sh).to_image().into_raw())
    } else {
        (w, h, rgba)
    };

    let mut png_bytes = Vec::new();
    let encoder = PngEncoder::new_with_quality(
        Cursor::new(&mut png_bytes),
        CompressionType::Fast,
        FilterType::Sub,
    );
    encoder
        .write_image(&final_rgba, fw, fh, image::ExtendedColorType::Rgba8)
        .map_err(|e| PlatformError::Internal(format!("PNG encode failed: {e}")))?;

    Ok((
        png_bytes,
        if include_raw_rgba { Some(final_rgba) } else { None },
        fw,
        fh,
    ))
}

fn x11_local_xy(
    conn: &impl Connection,
    root: Window,
    wid: Window,
    screen_pt: Point,
) -> (i16, i16) {
    let win_origin = conn
        .translate_coordinates(wid, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x, r.dst_y))
        .unwrap_or((0, 0));
    (
        (screen_pt.x.round() as i32 - i32::from(win_origin.0)).clamp(i16::MIN as i32, i16::MAX as i32)
            as i16,
        (screen_pt.y.round() as i32 - i32::from(win_origin.1)).clamp(i16::MIN as i32, i16::MAX as i32)
            as i16,
    )
}

pub fn send_x11_click(
    display_name: Option<&str>,
    window_id: u64,
    pt: Point,
    button: MouseButton,
    count: u8,
    hold_ms: u64,
) -> Result<(), PlatformError> {
    let wid = u32::try_from(window_id)
        .map_err(|_| PlatformError::NotFound(format!("invalid X11 window id {window_id}")))?;
    let (conn, screen_num) = x11rb::connect(display_name)
        .map_err(|e| PlatformError::Internal(format!("X11 connect failed: {e}")))?;
    let root = conn.setup().roots[screen_num].root;
    let (lx, ly) = x11_local_xy(&conn, root, wid, pt);
    let rx = pt.x.round() as i16;
    let ry = pt.y.round() as i16;
    let btn_detail = match button {
        MouseButton::Left => 1u8,
        MouseButton::Middle => 2u8,
        MouseButton::Right => 3u8,
    };

    for _ in 0..count.clamp(1, 3) {
        let press = ButtonPressEvent {
            response_type: xproto::BUTTON_PRESS_EVENT,
            detail: btn_detail,
            sequence: 0,
            time: 0,
            root,
            event: wid,
            child: 0,
            root_x: rx,
            root_y: ry,
            event_x: lx,
            event_y: ly,
            state: KeyButMask::from(0u16),
            same_screen: true,
        };
        conn.send_event(false, wid, EventMask::BUTTON_PRESS, press)
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        let _ = conn.flush();
        thread::sleep(Duration::from_millis(hold_ms.clamp(15, 300)));

        let release = ButtonReleaseEvent {
            response_type: xproto::BUTTON_RELEASE_EVENT,
            detail: btn_detail,
            ..press
        };
        conn.send_event(false, wid, EventMask::BUTTON_RELEASE, release)
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        let _ = conn.flush();
    }
    Ok(())
}

pub fn send_x11_drag(
    display_name: Option<&str>,
    window_id: u64,
    from: Point,
    to: Point,
    steps: u16,
) -> Result<(), PlatformError> {
    let wid = u32::try_from(window_id)
        .map_err(|_| PlatformError::NotFound(format!("invalid X11 window id {window_id}")))?;
    let (conn, screen_num) = x11rb::connect(display_name)
        .map_err(|e| PlatformError::Internal(format!("X11 connect failed: {e}")))?;
    let root = conn.setup().roots[screen_num].root;

    let (sx, sy) = x11_local_xy(&conn, root, wid, from);
    let press = ButtonPressEvent {
        response_type: xproto::BUTTON_PRESS_EVENT,
        detail: 1,
        sequence: 0,
        time: 0,
        root,
        event: wid,
        child: 0,
        root_x: from.x.round() as i16,
        root_y: from.y.round() as i16,
        event_x: sx,
        event_y: sy,
        state: KeyButMask::from(0u16),
        same_screen: true,
    };
    conn.send_event(false, wid, EventMask::BUTTON_PRESS, press)
        .map_err(|e| PlatformError::Internal(e.to_string()))?;
    let _ = conn.flush();
    thread::sleep(Duration::from_millis(16));

    let n = steps.clamp(4, 60) as usize;
    for i in 1..=n {
        let t = (i as f64) / (n as f64);
        let e = if t < 0.5 {
            4.0 * t * t * t
        } else {
            1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
        };
        let pt = Point {
            x: from.x + (to.x - from.x) * e,
            y: from.y + (to.y - from.y) * e,
        };
        let (lx, ly) = x11_local_xy(&conn, root, wid, pt);
        let motion = MotionNotifyEvent {
            response_type: xproto::MOTION_NOTIFY_EVENT,
            detail: 0u8.into(),
            sequence: 0,
            time: 0,
            root,
            event: wid,
            child: 0,
            root_x: pt.x.round() as i16,
            root_y: pt.y.round() as i16,
            event_x: lx,
            event_y: ly,
            state: KeyButMask::BUTTON1,
            same_screen: true,
        };
        let _ = conn.send_event(false, wid, EventMask::POINTER_MOTION, motion);
        let _ = conn.flush();
        thread::sleep(Duration::from_millis(8));
    }

    let (ex, ey) = x11_local_xy(&conn, root, wid, to);
    let release = ButtonReleaseEvent {
        response_type: xproto::BUTTON_RELEASE_EVENT,
        detail: 1,
        sequence: 0,
        time: 0,
        root,
        event: wid,
        child: 0,
        root_x: to.x.round() as i16,
        root_y: to.y.round() as i16,
        event_x: ex,
        event_y: ey,
        state: KeyButMask::BUTTON1,
        same_screen: true,
    };
    conn.send_event(false, wid, EventMask::BUTTON_RELEASE, release)
        .map_err(|e| PlatformError::Internal(e.to_string()))?;
    let _ = conn.flush();
    Ok(())
}

pub fn send_x11_scroll(
    display_name: Option<&str>,
    window_id: u64,
    pt: Point,
    dy: i32,
) -> Result<(), PlatformError> {
    let wid = u32::try_from(window_id)
        .map_err(|_| PlatformError::NotFound(format!("invalid X11 window id {window_id}")))?;
    let (conn, screen_num) = x11rb::connect(display_name)
        .map_err(|e| PlatformError::Internal(format!("X11 connect failed: {e}")))?;
    let root = conn.setup().roots[screen_num].root;
    let (lx, ly) = x11_local_xy(&conn, root, wid, pt);
    let btn = if dy > 0 { 4u8 } else { 5u8 };
    let ticks = (dy.abs() / 35).clamp(1, 10);
    for _ in 0..ticks {
        let press = ButtonPressEvent {
            response_type: xproto::BUTTON_PRESS_EVENT,
            detail: btn,
            sequence: 0,
            time: 0,
            root,
            event: wid,
            child: 0,
            root_x: pt.x.round() as i16,
            root_y: pt.y.round() as i16,
            event_x: lx,
            event_y: ly,
            state: KeyButMask::from(0u16),
            same_screen: true,
        };
        conn.send_event(false, wid, EventMask::BUTTON_PRESS, press)
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        let release = ButtonReleaseEvent {
            response_type: xproto::BUTTON_RELEASE_EVENT,
            ..press
        };
        conn.send_event(false, wid, EventMask::BUTTON_RELEASE, release)
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
    }
    let _ = conn.flush();
    Ok(())
}

pub fn send_x11_key_sequence(
    display_name: Option<&str>,
    window_id: u64,
    keys: &str,
) -> Result<(), PlatformError> {
    let wid = u32::try_from(window_id)
        .map_err(|_| PlatformError::NotFound(format!("invalid X11 window id {window_id}")))?;
    let (conn, screen_num) = x11rb::connect(display_name)
        .map_err(|e| PlatformError::Internal(format!("X11 connect failed: {e}")))?;
    let root = conn.setup().roots[screen_num].root;

    for token in keys.split_whitespace() {
        let parts: Vec<&str> = token.split('+').collect();
        let main_key = parts.last().copied().unwrap_or("");
        let mut mask = 0u16;
        for m in &parts[..parts.len().saturating_sub(1)] {
            match m.to_ascii_lowercase().as_str() {
                "shift" => mask |= u16::from(KeyButMask::SHIFT),
                "ctrl" | "control" => mask |= u16::from(KeyButMask::CONTROL),
                "alt" | "option" => mask |= u16::from(KeyButMask::MOD1),
                _ => {}
            }
        }
        let keycode = map_x11_keycode(main_key)
            .ok_or_else(|| PlatformError::Internal(format!("unsupported X11 key `{main_key}`")))?;
        let press = KeyPressEvent {
            response_type: xproto::KEY_PRESS_EVENT,
            detail: keycode,
            sequence: 0,
            time: 0,
            root,
            event: wid,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: KeyButMask::from(mask),
            same_screen: true,
        };
        conn.send_event(false, wid, EventMask::KEY_PRESS, press)
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        let release = KeyReleaseEvent {
            response_type: xproto::KEY_RELEASE_EVENT,
            ..press
        };
        conn.send_event(false, wid, EventMask::KEY_RELEASE, release)
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        let _ = conn.flush();
        thread::sleep(Duration::from_millis(8));
    }
    Ok(())
}

fn map_x11_keycode(key: &str) -> Option<u8> {
    let code = match key.to_ascii_lowercase().as_str() {
        "esc" | "escape" => 9,
        "backspace" => 22,
        "delete" => 119,
        "tab" => 23,
        "return" | "enter" => 36,
        "space" => 65,
        "up" | "arrowup" => 111,
        "left" | "arrowleft" => 113,
        "right" | "arrowright" => 114,
        "down" | "arrowdown" => 116,
        _ => return None,
    };
    Some(code)
}
