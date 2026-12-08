#[cfg(target_os = "macos")]
use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::sync::{Mutex, OnceLock};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

#[cfg(not(target_os = "macos"))]
use tauri::{LogicalPosition, LogicalSize, Position, Size};
use tauri::WebviewWindow;

pub fn ease_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

pub fn ease_in_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

pub fn lerp_rect_coords(
    start: (f64, f64, f64, f64),
    target: (f64, f64, f64, f64),
    eased_t: f64,
) -> (f64, f64, f64, f64) {
    let t = eased_t.clamp(0.0, 1.0);
    (
        start.0 + (target.0 - start.0) * t,
        start.1 + (target.1 - start.1) * t,
        start.2 + (target.2 - start.2) * t,
        start.3 + (target.3 - start.3) * t,
    )
}

#[cfg(target_os = "macos")]
fn vis_gen_map() -> &'static Mutex<HashMap<usize, u64>> {
    static MAP: OnceLock<Mutex<HashMap<usize, u64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(target_os = "macos")]
fn resize_gen_map() -> &'static Mutex<HashMap<usize, u64>> {
    static MAP: OnceLock<Mutex<HashMap<usize, u64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(target_os = "macos")]
fn next_gen(map: &Mutex<HashMap<usize, u64>>, key: usize) -> u64 {
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    let next = guard.get(&key).copied().unwrap_or(0).wrapping_add(1);
    guard.insert(key, next);
    next
}

#[cfg(target_os = "macos")]
fn current_gen(map: &Mutex<HashMap<usize, u64>>, key: usize) -> u64 {
    map.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied()
        .unwrap_or(0)
}

/// Configures the floating HUD Tauri WebviewWindow as an always-on-top non-activating panel
/// so clicking the capsule/preview never steals keyboard focus from the user's active app.
pub fn configure_nonactivating_floating_panel(window: &WebviewWindow) {
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = window;
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let win = window.clone();
        let _ = window.run_on_main_thread(move || {
        #[cfg(target_os = "macos")]
        unsafe {
            use objc2::runtime::AnyObject;
            use objc2_app_kit::{
                NSColor, NSFloatingWindowLevel, NSWindow, NSWindowCollectionBehavior,
            };
            let Ok(raw) = win.ns_window() else {
                return;
            };
            if raw.is_null() {
                return;
            }
            let ns_win: &NSWindow = &*(raw as *const NSWindow);
            ns_win.setLevel(NSFloatingWindowLevel);
            ns_win.setHidesOnDeactivate(false);
            ns_win.setOpaque(false);
            ns_win.setHasShadow(false);
            ns_win.setBackgroundColor(Some(&NSColor::clearColor()));
            ns_win.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::Stationary,
            );
            let _: () = objc2::msg_send![
                raw as *mut AnyObject,
                setMovableByWindowBackground: true
            ];
        }

        #[cfg(target_os = "windows")]
        unsafe {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                GWL_EXSTYLE, GetWindowLongPtrW, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOSIZE, SetWindowLongPtrW, SetWindowPos, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST,
            };
            if let Ok(hwnd) = win.hwnd() {
                let hwnd = HWND(hwnd.0 as *mut _);
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let next = ex
                    | (WS_EX_NOACTIVATE.0 as isize)
                    | (WS_EX_TOPMOST.0 as isize)
                    | (WS_EX_TOOLWINDOW.0 as isize);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        });
    }
}

/// Configures the full-screen L1 Leave Privacy Curtain Tauri WebviewWindow (`NSWindow`, not `NSPanel`)
/// so it covers the primary screen cleanly above normal windows without app-chrome chrome.
pub fn configure_privacy_curtain_window(window: &WebviewWindow) {
    let win = window.clone();
    let _ = window.run_on_main_thread(move || {
        #[cfg(target_os = "macos")]
        unsafe {
            use objc2::MainThreadMarker;
            use objc2_app_kit::{NSColor, NSScreen, NSWindow, NSWindowCollectionBehavior};
            let Ok(raw) = win.ns_window() else {
                return;
            };
            if raw.is_null() {
                return;
            }
            let ns_win: &NSWindow = &*(raw as *const NSWindow);
            // Screen-saver-adjacent window level (above floating windows & dock) using standard NSWindow API.
            ns_win.setLevel(1000);
            ns_win.setHidesOnDeactivate(false);
            ns_win.setOpaque(false);
            ns_win.setHasShadow(false);
            ns_win.setBackgroundColor(Some(&NSColor::clearColor()));
            ns_win.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::Stationary,
            );
            if let Some(mtm) = MainThreadMarker::new()
                && let Some(screen) = NSScreen::mainScreen(mtm)
            {
                ns_win.setFrame_display(screen.frame(), true);
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = win.set_fullscreen(true);
        }
    });
}

/// Places the HUD capsule at the top-right of the primary monitor (logical coords).
pub fn position_hud_top_right(window: &WebviewWindow, width: f64, height: f64) {
    #[cfg(target_os = "macos")]
    {
        let win = window.clone();
        let _ = window.run_on_main_thread(move || {
            use objc2::MainThreadMarker;
            use objc2_app_kit::{NSScreen, NSWindow};
            use objc2_foundation::NSPoint;
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let Ok(raw) = win.ns_window() else {
                return;
            };
            if raw.is_null() {
                return;
            }
            if let Some(screen) = NSScreen::mainScreen(mtm) {
                let vf = screen.visibleFrame();
                let x = (vf.origin.x + vf.size.width - width - 24.0).max(vf.origin.x);
                let y = (vf.origin.y + vf.size.height - height - 14.0).max(vf.origin.y);
                let ns_win: &NSWindow = unsafe { &*(raw as *const NSWindow) };
                ns_win.setFrameOrigin(NSPoint::new(x, y));
            }
        });
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = height;
        if let Ok(Some(monitor)) = window.primary_monitor() {
            let scale = monitor.scale_factor().max(1.0);
            let pos = monitor.position();
            let sz = monitor.size();
            let logical_origin_x = (pos.x as f64) / scale;
            let logical_origin_y = (pos.y as f64) / scale;
            let logical_w = (sz.width as f64) / scale;
            let x = (logical_origin_x + logical_w - width - 24.0).max(logical_origin_x);
            let y = logical_origin_y + 38.0;
            let _ = window.set_position(Position::Logical(LogicalPosition::new(x, y)));
        }
    }
}

pub fn set_hud_visible_animated(window: &WebviewWindow, visible: bool) {
    #[cfg(target_os = "macos")]
    {
        let Ok(raw) = window.ns_window() else {
            return;
        };
        if raw.is_null() {
            return;
        }
        let key = raw as usize;
        let token = next_gen(vis_gen_map(), key);
        let win = window.clone();

        tauri::async_runtime::spawn(async move {
            let (tx, rx) = tokio::sync::oneshot::channel::<f64>();
            let win_init = win.clone();
            let _ = win.run_on_main_thread(move || {
                use objc2_app_kit::NSWindow;
                let Ok(ptr) = win_init.ns_window() else {
                    let _ = tx.send(-1.0);
                    return;
                };
                let ns_win: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
                if visible {
                    if !ns_win.isVisible() {
                        ns_win.setAlphaValue(0.0);
                        ns_win.orderFrontRegardless();
                    }
                    let _ = tx.send(ns_win.alphaValue().clamp(0.0, 1.0));
                } else {
                    if !ns_win.isVisible() {
                        let _ = tx.send(-1.0);
                        return;
                    }
                    let _ = tx.send(ns_win.alphaValue().clamp(0.0, 1.0));
                }
            });
            let Ok(start_alpha) = rx.await else {
                return;
            };
            if start_alpha < 0.0 {
                return;
            }
            if visible && (1.0 - start_alpha).abs() < 0.01 {
                let win_end = win.clone();
                let _ = win.run_on_main_thread(move || {
                    use objc2_app_kit::NSWindow;
                    if let Ok(ptr) = win_end.ns_window() {
                        let ns_win: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
                        ns_win.setAlphaValue(1.0);
                    }
                });
                return;
            }
            if !visible && start_alpha <= 0.01 {
                let win_end = win.clone();
                let _ = win.run_on_main_thread(move || {
                    use objc2_app_kit::NSWindow;
                    if let Ok(ptr) = win_end.ns_window() {
                        let ns_win: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
                        ns_win.orderOut(None);
                        ns_win.setAlphaValue(1.0);
                    }
                });
                return;
            }

            let dur = if visible {
                Duration::from_millis(180)
            } else {
                Duration::from_millis(200)
            };
            let started = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(12)).await;
                if current_gen(vis_gen_map(), key) != token {
                    return;
                }
                let t = (started.elapsed().as_secs_f64() / dur.as_secs_f64()).clamp(0.0, 1.0);
                let alpha = if visible {
                    start_alpha + (1.0 - start_alpha) * ease_out_cubic(t)
                } else {
                    start_alpha * (1.0 - ease_in_out_cubic(t))
                };
                let done = t >= 1.0;
                let win_step = win.clone();
                let _ = win.run_on_main_thread(move || {
                    use objc2_app_kit::NSWindow;
                    if current_gen(vis_gen_map(), key) != token {
                        return;
                    }
                    let Ok(ptr) = win_step.ns_window() else {
                        return;
                    };
                    let ns_win: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
                    if done {
                        if visible {
                            ns_win.setAlphaValue(1.0);
                        } else {
                            ns_win.orderOut(None);
                            ns_win.setAlphaValue(1.0);
                        }
                    } else {
                        ns_win.setAlphaValue(alpha);
                    }
                });
                if done {
                    return;
                }
            }
        });
    }

    #[cfg(not(target_os = "macos"))]
    {
        if visible {
            let _ = window.show();
        } else {
            let _ = window.hide();
        }
    }
}

pub fn resize_hud_anchored_top(window: &WebviewWindow, new_width: f64, new_height: f64) {
    #[cfg(target_os = "macos")]
    {
        let Ok(raw) = window.ns_window() else {
            return;
        };
        if raw.is_null() {
            return;
        }
        let key = raw as usize;
        let token = next_gen(resize_gen_map(), key);
        let win = window.clone();

        tauri::async_runtime::spawn(async move {
            let (tx, rx) = tokio::sync::oneshot::channel::<Option<(f64, f64, f64, f64, f64, f64, f64, f64)>>();
            let win_init = win.clone();
            let _ = win.run_on_main_thread(move || {
                use objc2_app_kit::NSWindow;
                let Ok(ptr) = win_init.ns_window() else {
                    let _ = tx.send(None);
                    return;
                };
                let ns_win: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
                let start = ns_win.frame();
                let top = start.origin.y + start.size.height;
                let right = start.origin.x + start.size.width;
                let mut x = right - new_width;
                let mut y = top - new_height;
                if let Some(screen) = ns_win.screen() {
                    let vf = screen.visibleFrame();
                    x = x.clamp(
                        vf.origin.x,
                        (vf.origin.x + vf.size.width - new_width).max(vf.origin.x),
                    );
                    y = y.clamp(
                        vf.origin.y,
                        (vf.origin.y + vf.size.height - new_height).max(vf.origin.y),
                    );
                }
                if (start.origin.x - x).abs() < 0.5
                    && (start.origin.y - y).abs() < 0.5
                    && (start.size.width - new_width).abs() < 0.5
                    && (start.size.height - new_height).abs() < 0.5
                {
                    let _ = tx.send(None);
                    return;
                }
                let _ = tx.send(Some((
                    start.origin.x,
                    start.origin.y,
                    start.size.width,
                    start.size.height,
                    x,
                    y,
                    new_width,
                    new_height,
                )));
            });

            let Ok(Some((sx, sy, sw, sh, tx_x, tx_y, tx_w, tx_h))) = rx.await else {
                return;
            };
            let start_coords = (sx, sy, sw, sh);
            let target_coords = (tx_x, tx_y, tx_w, tx_h);
            let started = Instant::now();
            let dur = Duration::from_millis(190);
            loop {
                tokio::time::sleep(Duration::from_millis(12)).await;
                if current_gen(resize_gen_map(), key) != token {
                    return;
                }
                let t = (started.elapsed().as_secs_f64() / dur.as_secs_f64()).clamp(0.0, 1.0);
                let done = t >= 1.0;
                let (cx, cy, cw, ch) = if done {
                    target_coords
                } else {
                    lerp_rect_coords(start_coords, target_coords, ease_out_cubic(t))
                };
                let win_step = win.clone();
                let _ = win.run_on_main_thread(move || {
                    use objc2_app_kit::NSWindow;
                    use objc2_foundation::{NSPoint, NSRect, NSSize};
                    if current_gen(resize_gen_map(), key) != token {
                        return;
                    }
                    if let Ok(ptr) = win_step.ns_window() {
                        let ns_win: &NSWindow = unsafe { &*(ptr as *const NSWindow) };
                        let frame = NSRect::new(NSPoint::new(cx, cy), NSSize::new(cw, ch));
                        ns_win.setFrame_display_animate(frame, true, false);
                    }
                });
                if done {
                    return;
                }
            }
        });
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = window.set_size(Size::Logical(LogicalSize::new(new_width, new_height)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_stays_in_unit_bounds_and_monotonic() {
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert_eq!(ease_in_out_cubic(0.0), 0.0);
        assert_eq!(ease_in_out_cubic(1.0), 1.0);
        let mut prev_out = 0.0;
        let mut prev_in_out = 0.0;
        for step in 1..=20 {
            let t = step as f64 / 20.0;
            let o = ease_out_cubic(t);
            let io = ease_in_out_cubic(t);
            assert!((0.0..=1.0).contains(&o));
            assert!((0.0..=1.0).contains(&io));
            assert!(o >= prev_out);
            assert!(io >= prev_in_out);
            prev_out = o;
            prev_in_out = io;
        }
    }

    #[test]
    fn lerp_rect_coords_preserves_top_right_anchor() {
        let start = (100.0, 500.0, 360.0, 44.0);
        let target = (100.0, 220.0, 360.0, 324.0);
        let mid = lerp_rect_coords(start, target, 0.5);
        assert!((mid.0 - 100.0).abs() < 1e-6);
        assert!((mid.1 - 360.0).abs() < 1e-6);
        assert!((mid.2 - 360.0).abs() < 1e-6);
        assert!((mid.3 - 184.0).abs() < 1e-6);
        // Top edge (y + h) stays anchored at 544.0 throughout interpolation
        assert!(((mid.1 + mid.3) - 544.0).abs() < 1e-6);
    }
}
