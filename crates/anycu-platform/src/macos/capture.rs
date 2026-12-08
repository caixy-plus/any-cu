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

const SC_CONTENT_TTL: Duration = Duration::from_secs(5);
static SC_CONTENT_CACHE: OnceLock<Mutex<Option<(Instant, SCShareableContent)>>> = OnceLock::new();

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

    let fresh = SCShareableContent::get().map_err(|e| {
        if !has_screen_recording_permission() {
            PlatformError::PermissionRequired(PermissionKind::ScreenRecording)
        } else {
            PlatformError::Internal(format!("SCShareableContent failed: {e}"))
        }
    })?;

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

    let frame = window.frame();
    if frame.size.width <= 1.0 || frame.size.height <= 1.0 {
        return Err(PlatformError::WindowMinimized);
    }

    let filter = SCContentFilter::create()
        .with_window(window)
        .build()
        .map_err(|e| PlatformError::Internal(format!("SCContentFilter build failed: {e}")))?;

    Ok((
        filter,
        Rect {
            x: frame.origin.x,
            y: frame.origin.y,
            width: frame.size.width,
            height: frame.size.height,
        },
    ))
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

    // Retry once with a fresh SCShareableContent snapshot when missing or stale.
    let (filter, frame) =
        with_shareable_content(true, |c| build_window_filter_and_frame(c, window_id))??;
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
    if let Some(frame) =
        crate::macos::burst_stream::global_burst_pool().try_read_or_lease_frame(window_id, max_width)?
    {
        return Ok((frame.rgba, frame.width, frame.height));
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

pub fn capture_window_with_options(
    window_id: u64,
    crop: Option<Rect>,
    include_raw_rgba: bool,
    fast_jpeg: bool,
) -> Result<CapturedWindowImage, PlatformError> {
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
    let sx = ((c.x * scale).round() as i64).clamp(0, full_w as i64) as u32;
    let sy = ((c.y * scale).round() as i64).clamp(0, full_h as i64) as u32;
    let sw = ((c.width * scale).round() as u32).clamp(1, full_w.saturating_sub(sx).max(1));
    let sh = ((c.height * scale).round() as u32).clamp(1, full_h.saturating_sub(sy).max(1));
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_raw(full_w, full_h, rgba).ok_or_else(|| {
            PlatformError::Internal("invalid RGBA buffer dimensions".into())
        })?;
    let final_rgba = image::imageops::crop_imm(&img, sx, sy, sw, sh).to_image().into_raw();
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

pub fn capture_window_occlusion_safe(
    window_id: u64,
    crop: Option<Rect>,
    include_raw_rgba: bool,
) -> Result<CapturedWindowImage, PlatformError> {
    capture_window_with_options(window_id, crop, include_raw_rgba, false)
}
