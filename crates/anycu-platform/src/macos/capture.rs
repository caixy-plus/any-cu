use std::io::Cursor;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anycu_core::{PermissionKind, Rect};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionaryRef;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use image::{
    ImageBuffer, ImageEncoder, Rgba,
    codecs::{jpeg::JpegEncoder, png::{CompressionType, FilterType, PngEncoder}},
};
use screencapturekit::prelude::*;
use screencapturekit::screenshot_manager::{CGImageExt, SCScreenshotManager};

use crate::{DesktopPreviewFrame, PlatformError};
use crate::macos::permissions::has_screen_recording_permission;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
}

pub fn is_screen_locked() -> bool {
    // SAFETY: `CGSessionCopyCurrentDictionary` returns NULL or a retained CFDictionaryRef.
    unsafe {
        let dict_ref = CGSessionCopyCurrentDictionary();
        if dict_ref.is_null() {
            return false;
        }
        let dict = core_foundation::dictionary::CFDictionary::<CFString, core_foundation::base::CFType>::wrap_under_create_rule(dict_ref);
        let key = CFString::new("CGSSessionScreenIsLocked");
        if let Some(val) = dict.find(&key)
            && let Some(b) = val.downcast::<CFBoolean>()
        {
            return bool::from(b);
        }
        false
    }
}

/// Returns the PID currently holding macOS Secure Event Input (`kCGSSessionSecureInputPID`), if any.
pub fn secure_event_input_pid() -> Option<i32> {
    // SAFETY: `CGSessionCopyCurrentDictionary` returns NULL or a retained CFDictionaryRef.
    unsafe {
        let dict_ref = CGSessionCopyCurrentDictionary();
        if dict_ref.is_null() {
            return None;
        }
        let dict = core_foundation::dictionary::CFDictionary::<CFString, core_foundation::base::CFType>::wrap_under_create_rule(dict_ref);
        let key = CFString::new("kCGSSessionSecureInputPID");
        if let Some(val) = dict.find(&key)
            && let Some(num) = val.downcast::<CFNumber>()
            && let Some(pid) = num.to_i32()
            && pid > 0
        {
            return Some(pid);
        }
        None
    }
}

pub struct CapturedWindowImage {
    pub image_bytes: Vec<u8>,
    pub image_mime: &'static str,
    pub rgba_bytes: Option<Vec<u8>>,
    pub width: u32,
    pub height: u32,
}

const SC_CONTENT_TTL: Duration = Duration::from_secs(30);
static SC_CONTENT_CACHE: OnceLock<Mutex<Option<(Instant, SCShareableContent)>>> = OnceLock::new();

pub(crate) fn fetch_shareable_content(on_screen_only: bool) -> Result<SCShareableContent, PlatformError> {
    SCShareableContent::create()
        .with_on_screen_windows_only(on_screen_only)
        .with_exclude_desktop_windows(true)
        .get()
        .map_err(|e| {
            if !has_screen_recording_permission() {
                PlatformError::PermissionRequired(PermissionKind::ScreenRecording)
            } else {
                PlatformError::Internal(format!("SCShareableContent failed: {e}"))
            }
        })
}

pub(crate) fn with_shareable_content<R>(
    force_refresh: bool,
    f: impl FnOnce(&SCShareableContent) -> R,
) -> Result<R, PlatformError> {
    let cache = SC_CONTENT_CACHE.get_or_init(|| Mutex::new(None));
    if !force_refresh {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ts, content)) = guard.as_ref()
            && ts.elapsed() < SC_CONTENT_TTL
        {
            return Ok(f(content));
        }
    }

    let fresh = fetch_shareable_content(true)?;

    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((Instant::now(), fresh));
    let (_, stored) = guard
        .as_ref()
        .expect("shareable content was just inserted");
    Ok(f(stored))
}

fn build_window_filter_and_frame(
    content: &SCShareableContent,
    window_id: u64,
) -> Result<(SCContentFilter, Rect), PlatformError> {
    let windows = content.windows();
    let window = windows
        .iter()
        .find(|w| u64::from(w.window_id()) == window_id)
        .ok_or_else(|| PlatformError::NotFound(format!("window_id {window_id} not found")))?;

    let sc_frame = window.frame();
    let live_rect = crate::macos::apps::window_bounds_by_id(window_id).unwrap_or(Rect {
        x: sc_frame.origin.x,
        y: sc_frame.origin.y,
        width: sc_frame.size.width,
        height: sc_frame.size.height,
    });
    if live_rect.width <= 1.0 || live_rect.height <= 1.0 {
        return Err(PlatformError::WindowMinimized);
    }

    let filter = SCContentFilter::create()
        .with_window(window)
        .build()
        .map_err(|e| PlatformError::Internal(format!("SCContentFilter build failed: {e}")))?;

    Ok((filter, live_rect))
}

fn capture_with_filter(
    filter: &SCContentFilter,
    frame: Rect,
    max_width: Option<u32>,
) -> Result<(Vec<u8>, u32, u32, f64), PlatformError> {
    let scale = screencapturekit::shareable_content::SCShareableContentInfo::for_filter(filter)
        .map(|info| info.point_pixel_scale() as f64)
        .unwrap_or(2.0)
        .max(1.0);

    let px_w = ((frame.width * scale).round() as usize).max(2);
    let px_h = ((frame.height * scale).round() as usize).max(2);

    let (target_w, target_h) = match max_width {
        Some(max_w) if px_w > max_w as usize => {
            let ratio = max_w as f64 / px_w as f64;
            (
                max_w.max(2),
                ((px_h as f64 * ratio).round() as u32).max(2),
            )
        }
        _ => (px_w as u32, px_h as u32),
    };

    let config = SCStreamConfiguration::new()
        .with_width(target_w)
        .with_height(target_h)
        .with_shows_cursor(false);

    let cg_image = SCScreenshotManager::capture_image(filter, &config).map_err(|e| {
        PlatformError::Internal(format!("SCScreenshotManager::capture_image failed: {e}"))
    })?;

    let full_w = cg_image.width() as u32;
    let full_h = cg_image.height() as u32;
    let rgba = cg_image
        .rgba_data()
        .map_err(|e| PlatformError::Internal(format!("CGImage rgba_data failed: {e}")))?;

    Ok((rgba, full_w, full_h, scale))
}

fn capture_window_rgba_scaled(
    window_id: u64,
    max_width: Option<u32>,
) -> Result<(Vec<u8>, u32, u32, f64), PlatformError> {
    let _ = core_graphics::display::CGDisplay::main();
    if is_screen_locked() {
        return Err(PlatformError::ScreenLocked);
    }
    if !has_screen_recording_permission() {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::ScreenRecording,
        ));
    }

    match with_shareable_content(false, |c| build_window_filter_and_frame(c, window_id))? {
        Ok((filter, frame)) => {
            if let Ok(captured) = capture_with_filter(&filter, frame, max_width) {
                return Ok(captured);
            }
        }
        Err(PlatformError::NotFound(_)) => {}
        Err(other) => return Err(other),
    }

    // Retry once with a fresh on-screen SCShareableContent (~32ms) when missing or stale.
    match with_shareable_content(true, |c| build_window_filter_and_frame(c, window_id))? {
        Ok((filter, frame)) => return capture_with_filter(&filter, frame, max_width),
        Err(PlatformError::NotFound(_)) => {}
        Err(other) => return Err(other),
    }

    // Fallback to all Spaces / off-screen windows if the window resides on another macOS Space.
    let all_spaces = fetch_shareable_content(false)?;
    let (filter, frame) = build_window_filter_and_frame(&all_spaces, window_id)?;
    capture_with_filter(&filter, frame, max_width)
}

pub fn capture_window_preview_rgba(
    window_id: u64,
    max_width: u32,
) -> Result<DesktopPreviewFrame, PlatformError> {
    let (rgba_bytes, width, height, _) =
        capture_window_rgba_scaled(window_id, Some(max_width.max(64)))?;
    Ok(DesktopPreviewFrame {
        rgba_bytes,
        width,
        height,
    })
}

pub(crate) fn capture_burst_or_oneshot_rgba(
    window_id: u64,
    max_width: u32,
) -> Result<(std::sync::Arc<Vec<u8>>, u32, u32), PlatformError> {
    match crate::macos::burst_stream::global_burst_pool()
        .try_read_or_lease_frame(window_id, max_width)
    {
        Ok(Some(frame)) => return Ok((frame.rgba, frame.width, frame.height)),
        Ok(None) => {}
        Err(err @ (PlatformError::ScreenLocked | PlatformError::PermissionRequired(_))) => {
            return Err(err);
        }
        Err(err) => {
            tracing::debug!(
                "burst stream unavailable for window_id {window_id}, falling back to oneshot: {err}"
            );
        }
    }

    let (rgba, full_w, full_h, scale) = capture_window_rgba_scaled(window_id, Some(max_width))?;
    let arc = std::sync::Arc::new(rgba);
    crate::macos::burst_stream::global_burst_pool().seed_frame(
        window_id,
        std::sync::Arc::clone(&arc),
        full_w,
        full_h,
        scale,
    );
    Ok((arc, full_w, full_h))
}

pub(crate) fn capture_rgba_with_overlays(
    window_id: u64,
    max_width: u32,
) -> Result<(std::sync::Arc<Vec<u8>>, u32, u32), PlatformError> {
    crate::macos::burst_stream::global_burst_pool().touch_lease(window_id);
    let overlay_info = crate::macos::apps::child_overlay_windows_above(window_id)
        .filter(|(_, overlays)| !overlays.is_empty());

    if let Some((main_bounds, overlays)) = overlay_info {
        let (mut base_rgba, base_w, base_h, _scale) =
            capture_window_rgba_scaled(window_id, Some(max_width))?;
        let scale_x = f64::from(base_w) / main_bounds.width.max(1.0);
        for ov in overlays.iter().rev() {
            let ov_target_w = ((ov.bounds.width * scale_x).round() as u32).clamp(2, 4096);
            if let Ok((ov_rgba, ov_w, ov_h, _)) =
                capture_window_rgba_scaled(ov.window_id, Some(ov_target_w))
            {
                composite_overlay_rgba(
                    &mut base_rgba,
                    base_w,
                    base_h,
                    main_bounds,
                    &ov_rgba,
                    ov_w,
                    ov_h,
                    ov.bounds,
                );
            }
        }
        return Ok((std::sync::Arc::new(base_rgba), base_w, base_h));
    }

    capture_burst_or_oneshot_rgba(window_id, max_width)
}

fn encode_rgba_image(
    rgba: &[u8],
    width: u32,
    height: u32,
    fast_jpeg: bool,
) -> Result<(Vec<u8>, &'static str), PlatformError> {
    if fast_jpeg {
        let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for px in rgba.chunks_exact(4) {
            rgb.extend_from_slice(&px[..3]);
        }
        let mut jpeg_bytes = Vec::new();
        let encoder = JpegEncoder::new_with_quality(Cursor::new(&mut jpeg_bytes), 80);
        encoder
            .write_image(&rgb, width, height, image::ExtendedColorType::Rgb8)
            .map_err(|e| PlatformError::Internal(format!("JPEG encode failed: {e}")))?;
        Ok((jpeg_bytes, "image/jpeg"))
    } else {
        let mut png_bytes = Vec::new();
        let encoder = PngEncoder::new_with_quality(
            Cursor::new(&mut png_bytes),
            CompressionType::Fast,
            FilterType::Sub,
        );
        encoder
            .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
            .map_err(|e| PlatformError::Internal(format!("PNG encode failed: {e}")))?;
        Ok((png_bytes, "image/png"))
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_overlay_rgba(
    base: &mut [u8],
    base_w: u32,
    base_h: u32,
    main_bounds: Rect,
    ov: &[u8],
    ov_w: u32,
    ov_h: u32,
    ov_bounds: Rect,
) {
    if base_w == 0
        || base_h == 0
        || ov_w == 0
        || ov_h == 0
        || main_bounds.width <= 0.0
        || main_bounds.height <= 0.0
        || ov_bounds.width <= 0.0
        || ov_bounds.height <= 0.0
    {
        return;
    }
    let expected_base = base_w as usize * base_h as usize * 4;
    let expected_ov = ov_w as usize * ov_h as usize * 4;
    if base.len() < expected_base || ov.len() < expected_ov {
        return;
    }

    let scale_x = f64::from(base_w) / main_bounds.width;
    let scale_y = f64::from(base_h) / main_bounds.height;
    let dst_x0_f = (ov_bounds.x - main_bounds.x) * scale_x;
    let dst_y0_f = (ov_bounds.y - main_bounds.y) * scale_y;
    let dst_w_f = (ov_bounds.width * scale_x).max(1.0);
    let dst_h_f = (ov_bounds.height * scale_y).max(1.0);

    let x_start = (dst_x0_f.floor() as i64).clamp(0, i64::from(base_w)) as u32;
    let y_start = (dst_y0_f.floor() as i64).clamp(0, i64::from(base_h)) as u32;
    let x_end = ((dst_x0_f + dst_w_f).ceil() as i64).clamp(0, i64::from(base_w)) as u32;
    let y_end = ((dst_y0_f + dst_h_f).ceil() as i64).clamp(0, i64::from(base_h)) as u32;

    for by in y_start..y_end {
        let sy = (((f64::from(by) + 0.5) - dst_y0_f) / dst_h_f * f64::from(ov_h)).floor() as i64;
        let sy = sy.clamp(0, i64::from(ov_h) - 1) as usize;
        for bx in x_start..x_end {
            let sx =
                (((f64::from(bx) + 0.5) - dst_x0_f) / dst_w_f * f64::from(ov_w)).floor() as i64;
            let sx = sx.clamp(0, i64::from(ov_w) - 1) as usize;
            let src_idx = (sy * ov_w as usize + sx) * 4;
            let sa = ov[src_idx + 3];
            if sa == 0 {
                continue;
            }
            let dst_idx = (by as usize * base_w as usize + bx as usize) * 4;
            if sa == 255 {
                base[dst_idx..dst_idx + 4].copy_from_slice(&ov[src_idx..src_idx + 4]);
            } else {
                let a = u32::from(sa);
                let inv = 255 - a;
                for c in 0..3 {
                    base[dst_idx + c] =
                        ((u32::from(ov[src_idx + c]) * a + u32::from(base[dst_idx + c]) * inv + 127)
                            / 255) as u8;
                }
                base[dst_idx + 3] = 255u32
                    .min(u32::from(sa) + (u32::from(base[dst_idx + 3]) * inv + 127) / 255)
                    as u8;
            }
        }
    }
}

fn crop_and_encode_rgba(
    rgba: Vec<u8>,
    full_size: (u32, u32),
    scale: (f64, f64),
    c: Rect,
    include_raw_rgba: bool,
    fast_jpeg: bool,
) -> Result<CapturedWindowImage, PlatformError> {
    let (full_w, full_h) = full_size;
    let (scale_x, scale_y) = scale;
    let sx = ((c.x * scale_x).round() as i64).clamp(0, full_w as i64) as u32;
    let sy = ((c.y * scale_y).round() as i64).clamp(0, full_h as i64) as u32;
    let sw = ((c.width * scale_x).round() as u32).clamp(1, full_w.saturating_sub(sx).max(1));
    let sh = ((c.height * scale_y).round() as u32).clamp(1, full_h.saturating_sub(sy).max(1));
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_raw(full_w, full_h, rgba).ok_or_else(|| {
            PlatformError::Internal("invalid RGBA buffer dimensions".into())
        })?;
    let final_rgba = image::imageops::crop_imm(&img, sx, sy, sw, sh)
        .to_image()
        .into_raw();
    let (image_bytes, image_mime) = encode_rgba_image(&final_rgba, sw, sh, fast_jpeg)?;

    Ok(CapturedWindowImage {
        image_bytes,
        image_mime,
        rgba_bytes: if include_raw_rgba {
            Some(final_rgba)
        } else {
            None
        },
        width: sw,
        height: sh,
    })
}

pub fn capture_window_with_options(
    window_id: u64,
    crop: Option<Rect>,
    include_raw_rgba: bool,
    fast_jpeg: bool,
) -> Result<CapturedWindowImage, PlatformError> {
    crate::macos::burst_stream::global_burst_pool().touch_lease(window_id);
    let overlay_info = crate::macos::apps::child_overlay_windows_above(window_id)
        .filter(|(_, overlays)| !overlays.is_empty());

    if let Some((main_bounds, overlays)) = overlay_info {
        let max_width_opt = if crop.is_none() {
            Some(if fast_jpeg { 1280 } else { 1600 })
        } else {
            None
        };
        let (mut base_rgba, base_w, base_h, _scale) =
            capture_window_rgba_scaled(window_id, max_width_opt)?;
        let scale_x = f64::from(base_w) / main_bounds.width.max(1.0);
        let scale_y = f64::from(base_h) / main_bounds.height.max(1.0);

        for ov in overlays.iter().rev() {
            let ov_target_w = ((ov.bounds.width * scale_x).round() as u32).clamp(2, 4096);
            if let Ok((ov_rgba, ov_w, ov_h, _)) =
                capture_window_rgba_scaled(ov.window_id, Some(ov_target_w))
            {
                composite_overlay_rgba(
                    &mut base_rgba,
                    base_w,
                    base_h,
                    main_bounds,
                    &ov_rgba,
                    ov_w,
                    ov_h,
                    ov.bounds,
                );
            }
        }

        if let Some(c) = crop {
            return crop_and_encode_rgba(
                base_rgba,
                (base_w, base_h),
                (scale_x, scale_y),
                c,
                include_raw_rgba,
                fast_jpeg,
            );
        }

        let (image_bytes, image_mime) =
            encode_rgba_image(&base_rgba, base_w, base_h, fast_jpeg)?;
        return Ok(CapturedWindowImage {
            image_bytes,
            image_mime,
            rgba_bytes: if include_raw_rgba {
                Some(base_rgba)
            } else {
                None
            },
            width: base_w,
            height: base_h,
        });
    }

    if crop.is_none() {
        let max_width = if fast_jpeg { 1280 } else { 1600 };
        let (rgba_arc, full_w, full_h) = capture_burst_or_oneshot_rgba(window_id, max_width)?;
        let (image_bytes, image_mime) =
            encode_rgba_image(rgba_arc.as_slice(), full_w, full_h, fast_jpeg)?;
        let rgba_bytes = if include_raw_rgba {
            Some(
                std::sync::Arc::try_unwrap(rgba_arc).unwrap_or_else(|shared| (*shared).clone()),
            )
        } else {
            None
        };
        return Ok(CapturedWindowImage {
            image_bytes,
            image_mime,
            rgba_bytes,
            width: full_w,
            height: full_h,
        });
    }

    let c = crop.expect("checked above");
    let (rgba, full_w, full_h, scale) = capture_window_rgba_scaled(window_id, None)?;
    crop_and_encode_rgba(
        rgba,
        (full_w, full_h),
        (scale, scale),
        c,
        include_raw_rgba,
        fast_jpeg,
    )
}

pub fn capture_window_occlusion_safe(
    window_id: u64,
    crop: Option<Rect>,
    include_raw_rgba: bool,
) -> Result<CapturedWindowImage, PlatformError> {
    capture_window_with_options(window_id, crop, include_raw_rgba, false)
}

#[cfg(test)]
mod tests {
    use super::composite_overlay_rgba;
    use anycu_core::Rect;

    #[test]
    fn composite_overlay_rgba_blends_and_clips_overlay_onto_base() {
        let mut base = vec![0u8; 4 * 4 * 4];
        for px in base.chunks_exact_mut(4) {
            px.copy_from_slice(&[10, 20, 30, 255]);
        }
        // 2x2 overlay: top-left opaque red, top-right transparent, bottom-left 50% green, bottom-right opaque blue
        let ov = vec![
            255, 0, 0, 255, 0, 0, 0, 0, 0, 255, 0, 128, 0, 0, 255, 255,
        ];
        // Main bounds 4x4, overlay positioned at (2, 2) width 4 height 4 (partially outside right/bottom).
        composite_overlay_rgba(
            &mut base,
            4,
            4,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            &ov,
            2,
            2,
            Rect {
                x: 2.0,
                y: 2.0,
                width: 4.0,
                height: 4.0,
            },
        );

        // Pixel (0, 0) untouched
        assert_eq!(&base[0..4], &[10, 20, 30, 255]);
        // Pixel (2, 2) replaced with opaque red from overlay (0, 0)
        let idx_2_2 = (2 * 4 + 2) * 4;
        assert_eq!(&base[idx_2_2..idx_2_2 + 4], &[255, 0, 0, 255]);
        // Pixel (3, 3) still inside overlay (0, 0) -> opaque red (overlay is 4x4 logical, 2x2 px)
        let idx_3_3 = (3 * 4 + 3) * 4;
        assert_eq!(&base[idx_3_3..idx_3_3 + 4], &[255, 0, 0, 255]);

        // Test 50% alpha blend on pixel (1, 1) with an exact 1:1 1x1 overlay.
        let half_ov = vec![200, 100, 50, 128];
        composite_overlay_rgba(
            &mut base,
            4,
            4,
            Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            &half_ov,
            1,
            1,
            Rect {
                x: 1.0,
                y: 1.0,
                width: 1.0,
                height: 1.0,
            },
        );
        let idx_1_1 = (4 + 1) * 4;
        assert!(base[idx_1_1] > 90 && base[idx_1_1] < 120);
        assert_eq!(base[idx_1_1 + 3], 255);
    }
}
