use std::ffi::c_void;
use std::thread;
use std::time::Duration;

use anycu_core::{MouseButton, Point, Rect};
use core_foundation::base::{CFRelease, TCFType};
use core_foundation::data::{CFData, CFDataRef};
use core_graphics::event::{CGEvent, CGEventFlags, CGEventType, CGKeyCode};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;

use crate::PlatformError;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

fn keyboard_status() -> Result<Option<i32>, PlatformError> {
    if super::capture::is_screen_locked() {
        return Err(PlatformError::ScreenLocked);
    }
    // The session dictionary can have a stale owner, or none during a handoff.
    // SAFETY: Carbon's read-only status query takes no arguments.
    if unsafe { IsSecureEventInputEnabled() } != 0 {
        return Ok(Some(super::capture::secure_event_input_pid().unwrap_or(0)));
    }
    Ok(None)
}

fn wait_for_keyboard_with(
    mut check: impl FnMut() -> Result<Option<i32>, PlatformError>,
    interval: Duration,
) -> Result<(), PlatformError> {
    for _ in 0..12 {
        if check()?.is_none() {
            return Ok(());
        }
        thread::sleep(interval);
    }
    match check()? {
        None => Ok(()),
        Some(pid) => Err(PlatformError::SecureInputActive(pid)),
    }
}

/// Only wait before delivery. Never replay a partially delivered sequence.
pub(super) fn wait_for_keyboard() -> Result<(), PlatformError> {
    wait_for_keyboard_with(keyboard_status, Duration::from_millis(50))
}

pub(super) fn check_keyboard() -> Result<(), PlatformError> {
    match keyboard_status()? {
        Some(pid) => Err(PlatformError::SecureInputActive(pid)),
        None => Ok(()),
    }
}

const FIELD_MOUSE_CLICK_STATE: u32 = 1;
const FIELD_EVENT_WINDOW_ID: u32 = 51;
const FIELD_WINDOW_UNDER_CURSOR: u32 = 91;
const FIELD_WINDOW_UNDER_CURSOR_HANDLING: u32 = 92;

const CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const CG_EVENT_MOUSE_MOVED: u32 = 5;
const CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const CG_EVENT_OTHER_MOUSE_UP: u32 = 26;

const CG_MOUSE_BUTTON_LEFT: u32 = 0;
const CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const CG_MOUSE_BUTTON_CENTER: u32 = 2;

const CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateMouseEvent(
        source: *const c_void,
        mouse_type: u32,
        pos: CGPoint,
        button: u32,
    ) -> *mut c_void;
    fn CGEventCreateScrollWheelEvent2(
        source: *const c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> *mut c_void;
    fn CGEventSetLocation(event: *mut c_void, location: CGPoint);
    fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    fn CGEventCreateData(allocator: *const c_void, event: *mut c_void) -> CFDataRef;
    fn CGEventCreateFromData(allocator: *const c_void, data: CFDataRef) -> *mut c_void;
    fn CGEventPostToPid(pid: libc::pid_t, event: *mut c_void);
}

struct RawCgEvent(*mut c_void);

impl Drop for RawCgEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` owns one CF retain count.
            unsafe { CFRelease(self.0.cast()) };
        }
    }
}

fn patch_cgevent_window_local_bytes(
    buf: &mut [u8],
    window_id: u64,
    screen_pt: CGPoint,
    window_bounds: Rect,
) -> bool {
    if buf.len() < 80 {
        return false;
    }
    let hdr_wid = u32::from_be_bytes([buf[76], buf[77], buf[78], buf[79]]);
    if hdr_wid != window_id as u32 {
        return false;
    }
    // `CGEventCreateMouseEvent` clamps points outside physical display bounds, so stamp both the
    // requested global screen coordinates (`32..40`) and window-local coordinates (`44..52`).
    buf[32..36].copy_from_slice(&(screen_pt.x as f32).to_be_bytes());
    buf[36..40].copy_from_slice(&(screen_pt.y as f32).to_be_bytes());
    let local_x = (screen_pt.x - window_bounds.x) as f32;
    let local_y = (screen_pt.y - window_bounds.y) as f32;
    buf[44..48].copy_from_slice(&local_x.to_be_bytes());
    buf[48..52].copy_from_slice(&local_y.to_be_bytes());
    true
}

fn stamp_event_window_and_local_coords(
    ev: RawCgEvent,
    window_id: u64,
    screen_pt: CGPoint,
    window_bounds: Option<Rect>,
) -> RawCgEvent {
    if window_id == 0 {
        return ev;
    }
    let wid = window_id as i64;
    // SAFETY: `ev.0` is a valid non-null CGEventRef.
    unsafe {
        CGEventSetIntegerValueField(ev.0, FIELD_EVENT_WINDOW_ID, wid);
        CGEventSetIntegerValueField(ev.0, FIELD_WINDOW_UNDER_CURSOR, wid);
        CGEventSetIntegerValueField(ev.0, FIELD_WINDOW_UNDER_CURSOR_HANDLING, wid);
    }

    let Some(bounds) = window_bounds else {
        return ev;
    };

    // SAFETY: `CGEventCreateData` returns an owned CFDataRef or null.
    let data_ref = unsafe { CGEventCreateData(std::ptr::null(), ev.0) };
    if data_ref.is_null() {
        return ev;
    }
    let data = unsafe { CFData::wrap_under_create_rule(data_ref) };
    let mut buf = data.bytes().to_vec();
    if !patch_cgevent_window_local_bytes(&mut buf, window_id, screen_pt, bounds) {
        return ev;
    }

    let patched_data = CFData::from_buffer(&buf);
    // SAFETY: `CGEventCreateFromData` returns an owned CGEventRef or null.
    let patched_ptr =
        unsafe { CGEventCreateFromData(std::ptr::null(), patched_data.as_concrete_TypeRef()) };
    if patched_ptr.is_null() {
        ev
    } else {
        RawCgEvent(patched_ptr)
    }
}

fn make_source() -> Result<CGEventSource, PlatformError> {
    CGEventSource::new(CGEventSourceStateID::Private)
        .map_err(|_| PlatformError::Internal("failed to create CGEventSource".into()))
}

/// Sends a keyboard chord or whitespace-separated key sequence directly to a background `pid`
/// via `CGEventPostToPid`. Physical cursor and foreground focus are never modified.
/// Emits `FlagsChanged` modifier press/release transitions around modified chords so Qt and
/// Electron/Chromium background windows recognize `Cmd+V`, `Cmd+A`, `Cmd+N`, etc.
pub fn post_key_sequence_to_pid(
    pid: u32,
    window_id: u64,
    keys: &str,
) -> Result<(), PlatformError> {
    post_key_sequence_with(window_id, keys, check_keyboard, |event| {
        event.post_to_pid(pid as libc::pid_t);
    })
}

fn post_key_sequence_with(
    window_id: u64,
    keys: &str,
    mut check: impl FnMut() -> Result<(), PlatformError>,
    mut post: impl FnMut(&CGEvent),
) -> Result<(), PlatformError> {
    let source = make_source()?;
    let event = |code, down, flags, modifier| {
        let key = CGEvent::new_keyboard_event(source.clone(), code, down)
            .map_err(|_| PlatformError::Internal("CGEvent::new_keyboard_event failed".into()))?;
        if modifier {
            key.set_type(CGEventType::FlagsChanged);
        }
        key.set_flags(flags);
        if window_id != 0 {
            key.set_integer_value_field(FIELD_EVENT_WINDOW_ID, window_id as i64);
        }
        Ok::<_, PlatformError>(key)
    };
    for token in keys.split_whitespace() {
        let parts: Vec<&str> = token.split('+').collect();
        let main_key = parts.last().copied().unwrap_or("");
        let mut flags = CGEventFlags::empty();
        let mut mod_steps: Vec<(CGKeyCode, CGEventFlags)> = Vec::new();
        for mod_str in &parts[..parts.len().saturating_sub(1)] {
            let pair = match mod_str.to_ascii_lowercase().as_str() {
                "cmd" | "command" | "meta" | "super" => Some((55, CGEventFlags::CGEventFlagCommand)),
                "ctrl" | "control" => Some((59, CGEventFlags::CGEventFlagControl)),
                "alt" | "option" => Some((58, CGEventFlags::CGEventFlagAlternate)),
                "shift" => Some((56, CGEventFlags::CGEventFlagShift)),
                _ => None,
            };
            if let Some((vk, flag)) = pair
                && !flags.contains(flag)
            {
                flags |= flag;
                mod_steps.push((vk, flag));
            }
        }

        let keycode = map_keycode(main_key).ok_or_else(|| {
            PlatformError::Internal(format!("unsupported macOS key token `{main_key}`"))
        })?;

        // Prepare each release before pressing. If protection switches on
        // mid-chord, unwind only the modifiers that were actually sent.
        let mut releases = Vec::with_capacity(mod_steps.len());
        let send = (|| -> Result<(), PlatformError> {
            let mut active = CGEventFlags::empty();
            for (code, flag) in mod_steps {
                let release = event(code, false, active, true)?;
                active |= flag;
                let press = event(code, true, active, true)?;
                check()?;
                post(&press);
                releases.push(release);
                thread::sleep(Duration::from_millis(8));
            }
            let down = event(keycode, true, flags, false)?;
            let up = event(keycode, false, flags, false)?;
            check()?;
            post(&down);
            thread::sleep(Duration::from_millis(10));
            post(&up);
            Ok(())
        })();
        for release in releases.iter().rev() {
            thread::sleep(Duration::from_millis(8));
            post(release);
        }
        send?;
        thread::sleep(Duration::from_millis(12));
    }
    Ok(())
}

/// Posts Unicode text directly to a background `pid` using `CGEvent::set_string` + `CGEventPostToPid`.
pub fn post_unicode_text_to_pid(
    pid: u32,
    window_id: u64,
    text: &str,
) -> Result<(), PlatformError> {
    let source = make_source()?;
    for ch in text.chars() {
        let mut buf = [0u16; 2];
        let utf16 = ch.encode_utf16(&mut buf);
        let down = CGEvent::new_keyboard_event(source.clone(), 0, true)
            .map_err(|_| PlatformError::Internal("new_keyboard_event failed".into()))?;
        down.set_string_from_utf16_unchecked(utf16);
        if window_id != 0 {
            down.set_integer_value_field(FIELD_EVENT_WINDOW_ID, window_id as i64);
        }
        let up = CGEvent::new_keyboard_event(source.clone(), 0, false)
            .map_err(|_| PlatformError::Internal("new_keyboard_event failed".into()))?;
        up.set_string_from_utf16_unchecked(utf16);
        if window_id != 0 {
            up.set_integer_value_field(FIELD_EVENT_WINDOW_ID, window_id as i64);
        }
        check_keyboard()?;
        down.post_to_pid(pid as libc::pid_t);
        up.post_to_pid(pid as libc::pid_t);
        thread::sleep(Duration::from_millis(6));
    }
    Ok(())
}

/// Dispatches a background mouse click targeted at `pid` + `window_id` via `CGEventPostToPid`,
/// stamping window ID field `51` and window-local coordinates without moving the physical cursor
/// or activating the window.
pub fn post_mouse_click_to_pid(
    pid: u32,
    window_id: u64,
    window_bounds: Option<Rect>,
    point: Point,
    button: MouseButton,
    count: u8,
    hold_ms: u64,
) -> Result<(), PlatformError> {
    let pt = CGPoint::new(point.x, point.y);

    // Pre-position pointer coordinates inside the target PID's event stream without moving the physical cursor.
    let move_ptr = unsafe { CGEventCreateMouseEvent(std::ptr::null(), CG_EVENT_MOUSE_MOVED, pt, CG_MOUSE_BUTTON_LEFT) };
    if !move_ptr.is_null() {
        let move_ev = stamp_event_window_and_local_coords(RawCgEvent(move_ptr), window_id, pt, window_bounds);
        unsafe { CGEventPostToPid(pid as libc::pid_t, move_ev.0) };
        thread::sleep(Duration::from_millis(10));
    }

    let (down_ty, up_ty, cg_btn) = match button {
        MouseButton::Left => (
            CG_EVENT_LEFT_MOUSE_DOWN,
            CG_EVENT_LEFT_MOUSE_UP,
            CG_MOUSE_BUTTON_LEFT,
        ),
        MouseButton::Right => (
            CG_EVENT_RIGHT_MOUSE_DOWN,
            CG_EVENT_RIGHT_MOUSE_UP,
            CG_MOUSE_BUTTON_RIGHT,
        ),
        MouseButton::Middle => (
            CG_EVENT_OTHER_MOUSE_DOWN,
            CG_EVENT_OTHER_MOUSE_UP,
            CG_MOUSE_BUTTON_CENTER,
        ),
    };

    for idx in 1..=count.clamp(1, 3) {
        let down_ptr = unsafe { CGEventCreateMouseEvent(std::ptr::null(), down_ty, pt, cg_btn) };
        if down_ptr.is_null() {
            return Err(PlatformError::Internal("CGEventCreateMouseEvent failed".into()));
        }
        unsafe {
            CGEventSetIntegerValueField(down_ptr, FIELD_MOUSE_CLICK_STATE, i64::from(idx));
        }
        let down = stamp_event_window_and_local_coords(RawCgEvent(down_ptr), window_id, pt, window_bounds);
        unsafe { CGEventPostToPid(pid as libc::pid_t, down.0) };

        thread::sleep(Duration::from_millis(hold_ms.clamp(15, 500)));

        let up_ptr = unsafe { CGEventCreateMouseEvent(std::ptr::null(), up_ty, pt, cg_btn) };
        if up_ptr.is_null() {
            return Err(PlatformError::Internal("CGEventCreateMouseEvent failed".into()));
        }
        unsafe {
            CGEventSetIntegerValueField(up_ptr, FIELD_MOUSE_CLICK_STATE, i64::from(idx));
        }
        let up = stamp_event_window_and_local_coords(RawCgEvent(up_ptr), window_id, pt, window_bounds);
        unsafe { CGEventPostToPid(pid as libc::pid_t, up.0) };
    }

    Ok(())
}

/// Computes cubic ease-in-out drag waypoints between `from` and `to`.
pub fn interpolate_drag_points(from: Point, to: Point, steps: u16) -> Vec<Point> {
    let n = steps.clamp(4, 60) as usize;
    let mut pts = Vec::with_capacity(n);
    for i in 1..=n {
        if i == n {
            pts.push(to);
        } else {
            let t = (i as f64) / (n as f64);
            let e = if t < 0.5 {
                4.0 * t * t * t
            } else {
                1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
            };
            pts.push(Point {
                x: from.x + (to.x - from.x) * e,
                y: from.y + (to.y - from.y) * e,
            });
        }
    }
    pts
}

/// Dispatches a background mouse drag (`MouseMoved` -> `LeftMouseDown` -> interpolated
/// `LeftMouseDragged` -> `LeftMouseUp`) targeted at `pid` + `window_id` via `CGEventPostToPid`,
/// keeping physical pointer and window focus completely untouched.
pub fn post_mouse_drag_to_pid(
    pid: u32,
    window_id: u64,
    window_bounds: Option<Rect>,
    from: Point,
    to: Point,
    steps: u16,
) -> Result<(), PlatformError> {
    let start_pt = CGPoint::new(from.x, from.y);
    let end_pt = CGPoint::new(to.x, to.y);

    let move_ptr = unsafe {
        CGEventCreateMouseEvent(std::ptr::null(), CG_EVENT_MOUSE_MOVED, start_pt, CG_MOUSE_BUTTON_LEFT)
    };
    if !move_ptr.is_null() {
        let ev = stamp_event_window_and_local_coords(
            RawCgEvent(move_ptr),
            window_id,
            start_pt,
            window_bounds,
        );
        unsafe { CGEventPostToPid(pid as libc::pid_t, ev.0) };
        thread::sleep(Duration::from_millis(8));
    }

    let down_ptr = unsafe {
        CGEventCreateMouseEvent(
            std::ptr::null(),
            CG_EVENT_LEFT_MOUSE_DOWN,
            start_pt,
            CG_MOUSE_BUTTON_LEFT,
        )
    };
    if down_ptr.is_null() {
        return Err(PlatformError::Internal("CGEventCreateMouseEvent(down) failed".into()));
    }
    unsafe {
        CGEventSetIntegerValueField(down_ptr, FIELD_MOUSE_CLICK_STATE, 1);
    }
    let down_ev = stamp_event_window_and_local_coords(
        RawCgEvent(down_ptr),
        window_id,
        start_pt,
        window_bounds,
    );
    unsafe { CGEventPostToPid(pid as libc::pid_t, down_ev.0) };
    thread::sleep(Duration::from_millis(16));

    for wp in interpolate_drag_points(from, to, steps) {
        let pt = CGPoint::new(wp.x, wp.y);
        let drag_ptr = unsafe {
            CGEventCreateMouseEvent(
                std::ptr::null(),
                CG_EVENT_LEFT_MOUSE_DRAGGED,
                pt,
                CG_MOUSE_BUTTON_LEFT,
            )
        };
        if drag_ptr.is_null() {
            return Err(PlatformError::Internal("CGEventCreateMouseEvent(drag) failed".into()));
        }
        let drag_ev =
            stamp_event_window_and_local_coords(RawCgEvent(drag_ptr), window_id, pt, window_bounds);
        unsafe { CGEventPostToPid(pid as libc::pid_t, drag_ev.0) };
        thread::sleep(Duration::from_millis(8));
    }

    let up_ptr = unsafe {
        CGEventCreateMouseEvent(
            std::ptr::null(),
            CG_EVENT_LEFT_MOUSE_UP,
            end_pt,
            CG_MOUSE_BUTTON_LEFT,
        )
    };
    if up_ptr.is_null() {
        return Err(PlatformError::Internal("CGEventCreateMouseEvent(up) failed".into()));
    }
    unsafe {
        CGEventSetIntegerValueField(up_ptr, FIELD_MOUSE_CLICK_STATE, 1);
    }
    let up_ev = stamp_event_window_and_local_coords(
        RawCgEvent(up_ptr),
        window_id,
        end_pt,
        window_bounds,
    );
    unsafe { CGEventPostToPid(pid as libc::pid_t, up_ev.0) };

    Ok(())
}

fn eased_scroll_deltas(total: i32, steps: usize) -> Vec<i32> {
    let steps = steps.max(1);
    if total == 0 {
        return vec![0; steps];
    }
    if steps == 1 {
        return vec![total];
    }
    let mut out = Vec::with_capacity(steps);
    let mut prev_cum = 0i32;
    let total_f = total as f64;
    for i in 1..=steps {
        let cum = if i == steps {
            total
        } else {
            let t = (i as f64) / (steps as f64);
            let eased = 1.0 - (1.0 - t).powi(3);
            (total_f * eased).round() as i32
        };
        out.push(cum - prev_cum);
        prev_cum = cum;
    }
    out
}

pub fn post_scroll_to_pid(
    pid: u32,
    window_id: u64,
    window_bounds: Option<Rect>,
    location: Option<(f64, f64)>,
    dx: i32,
    dy: i32,
) -> Result<(), PlatformError> {
    let max_mag = dx.abs().max(dy.abs());
    let steps = if max_mag >= 40 {
        ((max_mag / 35) as usize).clamp(6, 16)
    } else {
        1
    };

    let screen_pt = location
        .map(|(lx, ly)| CGPoint::new(lx, ly))
        .unwrap_or_else(|| CGPoint::new(0.0, 0.0));

    if location.is_some() {
        // Pre-position pointer coordinates inside the target PID's event stream so split panes /
        // scroll views hit-test the target pane instead of the previous mouse location.
        let move_ptr = unsafe {
            CGEventCreateMouseEvent(std::ptr::null(), CG_EVENT_MOUSE_MOVED, screen_pt, CG_MOUSE_BUTTON_LEFT)
        };
        if !move_ptr.is_null() {
            let move_ev =
                stamp_event_window_and_local_coords(RawCgEvent(move_ptr), window_id, screen_pt, window_bounds);
            unsafe { CGEventPostToPid(pid as libc::pid_t, move_ev.0) };
            thread::sleep(Duration::from_millis(6));
        }
    }

    let dx_steps = eased_scroll_deltas(dx, steps);
    let dy_steps = eased_scroll_deltas(dy, steps);
    for i in 0..steps {
        let step_x = dx_steps[i];
        let step_y = dy_steps[i];
        if step_x == 0 && step_y == 0 {
            continue;
        }

        let ev_ptr = unsafe {
            CGEventCreateScrollWheelEvent2(
                std::ptr::null(),
                CG_SCROLL_EVENT_UNIT_PIXEL,
                2,
                step_y,
                step_x,
                0,
            )
        };
        if ev_ptr.is_null() {
            return Err(PlatformError::Internal("CGEventCreateScrollWheelEvent2 failed".into()));
        }
        if let Some((lx, ly)) = location {
            unsafe { CGEventSetLocation(ev_ptr, CGPoint::new(lx, ly)) };
        }
        let ev = stamp_event_window_and_local_coords(RawCgEvent(ev_ptr), window_id, screen_pt, window_bounds);
        unsafe { CGEventPostToPid(pid as libc::pid_t, ev.0) };

        if i + 1 < steps {
            thread::sleep(Duration::from_millis(11));
        }
    }
    Ok(())
}

/// Crash-isolated optional SkyLight SPI probe (`SLPSPostEventRecordTo`).
/// Dynamically resolves the symbol via `dlopen` so missing/changed private SPIs on future macOS
/// releases gracefully degrade to standard public channels without crashing.
pub mod skylight {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    static SKYLIGHT_AVAILABLE: OnceLock<bool> = OnceLock::new();

    pub fn is_available() -> bool {
        *SKYLIGHT_AVAILABLE.get_or_init(|| {
            let path = b"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight\0";
            let sym = b"SLPSPostEventRecordTo\0";
            // SAFETY: Read-only symbol presence check with `RTLD_LAZY | RTLD_NOLOAD`.
            unsafe {
                let handle = libc::dlopen(
                    path.as_ptr().cast(),
                    libc::RTLD_LAZY | libc::RTLD_NOLOAD,
                );
                if handle.is_null() {
                    return false;
                }
                let fn_ptr: *mut c_void = libc::dlsym(handle, sym.as_ptr().cast());
                !fn_ptr.is_null()
            }
        })
    }
}

fn map_keycode(key: &str) -> Option<CGKeyCode> {
    let lc = key.to_ascii_lowercase();
    let code = match lc.as_str() {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "-" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "]" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "[" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "return" | "enter" => 0x24,
        "l" => 0x25,
        "j" => 0x26,
        "k" => 0x28,
        "n" => 0x2D,
        "m" => 0x2E,
        "tab" => 0x30,
        "space" => 0x31,
        "backspace" | "delete" => 0x33,
        "esc" | "escape" => 0x35,
        "left" | "arrowleft" => 0x7B,
        "right" | "arrowright" => 0x7C,
        "down" | "arrowdown" => 0x7D,
        "up" | "arrowup" => 0x7E,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_secure_input_waits_but_persistent_ownership_blocks_delivery() {
        let mut owners = [Some(11), Some(12), None].into_iter();
        assert!(wait_for_keyboard_with(|| Ok(owners.next().unwrap()), Duration::ZERO).is_ok());
        assert!(matches!(
            wait_for_keyboard_with(|| Ok(Some(12)), Duration::ZERO),
            Err(PlatformError::SecureInputActive(12))
        ));
        assert!(matches!(
            wait_for_keyboard_with(|| Err(PlatformError::ScreenLocked), Duration::ZERO),
            Err(PlatformError::ScreenLocked)
        ));
    }

    #[test]
    fn secure_input_after_command_releases_command_without_pasting_or_replaying() {
        let secured = std::cell::Cell::new(false);
        let mut posted = Vec::new();
        let result = post_key_sequence_with(
            42,
            "cmd+v return",
            || {
                if secured.get() {
                    Err(PlatformError::SecureInputActive(77))
                } else {
                    Ok(())
                }
            },
            |event| {
                posted.push((event.get_type() as u32, event.get_flags()));
                secured.set(true);
            },
        );
        assert!(matches!(result, Err(PlatformError::SecureInputActive(77))));
        assert_eq!(
            posted,
            [
                (
                    CGEventType::FlagsChanged as u32,
                    CGEventFlags::CGEventFlagCommand,
                ),
                (CGEventType::FlagsChanged as u32, CGEventFlags::empty()),
            ]
        );
    }

    #[test]
    fn patch_cgevent_window_local_bytes_validates_header_and_writes_local_xy() {
        let mut buf = vec![0u8; 248];
        let pt = CGPoint::new(130.0, 301.0);
        let bounds = Rect {
            x: 100.0,
            y: 34.0,
            width: 500.0,
            height: 891.0,
        };
        let wid: u64 = 44524;
        buf[32..36].copy_from_slice(&130.0f32.to_be_bytes());
        buf[36..40].copy_from_slice(&301.0f32.to_be_bytes());
        buf[76..80].copy_from_slice(&(wid as u32).to_be_bytes());

        assert!(patch_cgevent_window_local_bytes(&mut buf, wid, pt, bounds));
        let local_x = f32::from_be_bytes([buf[44], buf[45], buf[46], buf[47]]);
        let local_y = f32::from_be_bytes([buf[48], buf[49], buf[50], buf[51]]);
        assert!((local_x - 30.0).abs() < 1e-4);
        assert!((local_y - 267.0).abs() < 1e-4);

        // Rejects mismatched window id or header coordinates without mutating offsets 44..52.
        buf[44..52].fill(0);
        assert!(!patch_cgevent_window_local_bytes(&mut buf, 99999, pt, bounds));
        assert_eq!(&buf[44..52], &[0u8; 8]);
    }

    #[test]
    fn eased_scroll_deltas_preserves_exact_total_and_decelerates() {
        for total in [-550i32, 550, -120, 41, 0] {
            let steps = if total.abs() >= 40 { 12 } else { 1 };
            let deltas = eased_scroll_deltas(total, steps);
            assert_eq!(deltas.len(), steps);
            assert_eq!(deltas.iter().sum::<i32>(), total);
            if total.abs() >= 120 {
                assert!(deltas[0].abs() >= deltas[deltas.len() - 1].abs());
                assert!(deltas.iter().all(|&d| d == 0 || d.signum() == total.signum()));
            }
        }
        let zero_axis = eased_scroll_deltas(0, 12);
        assert_eq!(zero_axis.len(), 12);
        assert!(zero_axis.iter().all(|&d| d == 0));
    }

    #[test]
    fn drag_interpolation_stamps_window_id_and_local_coords() {
        let from = Point { x: 120.0, y: 80.0 };
        let to = Point { x: 320.0, y: 240.0 };
        assert_eq!(interpolate_drag_points(from, to, 1).len(), 4);
        assert_eq!(interpolate_drag_points(from, to, 200).len(), 60);

        let pts = interpolate_drag_points(from, to, 12);
        assert_eq!(pts.len(), 12);
        assert_eq!(pts.last().copied(), Some(to));

        let bounds = Rect {
            x: 100.0,
            y: 50.0,
            width: 500.0,
            height: 400.0,
        };
        let wid = 9876u64;
        let mut prev_x = from.x;
        for pt in pts {
            assert!(pt.x >= prev_x - 1e-6);
            prev_x = pt.x;
            let mut buf = vec![0u8; 128];
            let cg_pt = CGPoint::new(pt.x, pt.y);
            buf[32..36].copy_from_slice(&(cg_pt.x as f32).to_be_bytes());
            buf[36..40].copy_from_slice(&(cg_pt.y as f32).to_be_bytes());
            buf[76..80].copy_from_slice(&(wid as u32).to_be_bytes());
            assert!(patch_cgevent_window_local_bytes(&mut buf, wid, cg_pt, bounds));
            let lx = f32::from_be_bytes([buf[44], buf[45], buf[46], buf[47]]);
            let ly = f32::from_be_bytes([buf[48], buf[49], buf[50], buf[51]]);
            assert!((lx - (pt.x - bounds.x) as f32).abs() < 1e-3);
            assert!((ly - (pt.y - bounds.y) as f32).abs() < 1e-3);
        }
    }

    #[test]
    fn offscreen_tucked_mouse_event_preserves_window_local_coords() {
        let pt = CGPoint::new(9999.0, 9999.0);
        let ptr = unsafe {
            CGEventCreateMouseEvent(std::ptr::null(), CG_EVENT_LEFT_MOUSE_DOWN, pt, CG_MOUSE_BUTTON_LEFT)
        };
        assert!(!ptr.is_null());
        let wid = 54321u64;
        let bounds = Rect {
            x: 9900.0,
            y: 9850.0,
            width: 800.0,
            height: 600.0,
        };
        let stamped = stamp_event_window_and_local_coords(RawCgEvent(ptr), wid, pt, Some(bounds));
        let data_ref = unsafe { CGEventCreateData(std::ptr::null(), stamped.0) };
        assert!(!data_ref.is_null());
        let data = unsafe { CFData::wrap_under_create_rule(data_ref) };
        let bytes = data.bytes();
        let gx = f32::from_be_bytes([bytes[32], bytes[33], bytes[34], bytes[35]]);
        let gy = f32::from_be_bytes([bytes[36], bytes[37], bytes[38], bytes[39]]);
        let lx = f32::from_be_bytes([bytes[44], bytes[45], bytes[46], bytes[47]]);
        let ly = f32::from_be_bytes([bytes[48], bytes[49], bytes[50], bytes[51]]);
        assert!((gx - 9999.0).abs() < 1.0, "expected global x=9999, got {gx}");
        assert!((gy - 9999.0).abs() < 1.0, "expected global y=9999, got {gy}");
        assert!((lx - 99.0).abs() < 1.0, "expected local x=99, got {lx}");
        assert!((ly - 149.0).abs() < 1.0, "expected local y=149, got {ly}");
    }
}
