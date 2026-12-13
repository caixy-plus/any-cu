//! macOS `Vision.framework` (Apple Neural Engine) hardware-accelerated local OCR for
//! custom-drawn / self-rendered UI windows (e.g. WeChat Qt, Electron canvas, games) that expose
//! sparse or empty AX subtrees. Zero model downloads, zero idle memory overhead.

use std::ffi::c_void;
use std::ptr;

use anycu_core::{Rect, UiNode};
use core_foundation::base::TCFType;
use core_foundation::data::CFData;
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{Encoding, RefEncode, msg_send};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSRect, NSString};

use crate::PlatformError;

#[link(name = "Vision", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGDataProviderCreateWithCFData(data: *const c_void) -> *mut c_void;
    fn CGDataProviderRelease(provider: *mut c_void);
    fn CGImageCreate(
        width: usize,
        height: usize,
        bits_per_component: usize,
        bits_per_pixel: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
        provider: *mut c_void,
        decode: *const f64,
        should_interpolate: bool,
        intent: u32,
    ) -> *mut c_void;
    fn CGImageRelease(image: *mut c_void);
}

#[repr(C)]
struct OpaqueCGImage {
    _priv: [u8; 0],
}

unsafe impl RefEncode for OpaqueCGImage {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

struct OwnedCgColorSpace(*mut c_void);
impl Drop for OwnedCgColorSpace {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CGColorSpaceRelease(self.0) };
        }
    }
}

struct OwnedCgDataProvider(*mut c_void);
impl Drop for OwnedCgDataProvider {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CGDataProviderRelease(self.0) };
        }
    }
}

struct OwnedCgImage(*mut c_void);
impl Drop for OwnedCgImage {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CGImageRelease(self.0) };
        }
    }
}

/// Runs macOS Vision `VNRecognizeTextRequest` (Apple Neural Engine accelerated) over an RGBA8 frame
/// and emits clickable `AXOcrText` `UiNode` entries mapped to top-left logical `window_bounds`.
pub fn recognize_window_text_nodes(
    rgba: &[u8],
    width: u32,
    height: u32,
    window_bounds: Rect,
) -> Result<Vec<UiNode>, PlatformError> {
    if width == 0 || height == 0 || window_bounds.width <= 1.0 || window_bounds.height <= 1.0 {
        return Ok(Vec::new());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| PlatformError::Internal("OCR buffer size overflow".into()))?;
    if rgba.len() < expected {
        return Err(PlatformError::Internal(
            "OCR RGBA buffer shorter than width*height*4".into(),
        ));
    }

    autoreleasepool(|_| -> Result<Vec<UiNode>, PlatformError> {
        let cf_data = CFData::from_buffer(&rgba[..expected]);
        let provider = OwnedCgDataProvider(unsafe {
            CGDataProviderCreateWithCFData(cf_data.as_concrete_TypeRef().cast())
        });
        if provider.0.is_null() {
            return Err(PlatformError::Internal(
                "CGDataProviderCreateWithCFData returned null".into(),
            ));
        }
        let color_space = OwnedCgColorSpace(unsafe { CGColorSpaceCreateDeviceRGB() });
        if color_space.0.is_null() {
            return Err(PlatformError::Internal(
                "CGColorSpaceCreateDeviceRGB returned null".into(),
            ));
        }

        // kCGImageAlphaLast (3) | kCGBitmapByteOrder32Big (4 << 12) = RGBA8 non-premultiplied
        let bitmap_info = 3u32 | (4u32 << 12);
        let cg_image = OwnedCgImage(unsafe {
            CGImageCreate(
                width as usize,
                height as usize,
                8,
                32,
                (width as usize) * 4,
                color_space.0,
                bitmap_info,
                provider.0,
                ptr::null(),
                false,
                0,
            )
        });
        if cg_image.0.is_null() {
            return Err(PlatformError::Internal("CGImageCreate returned null".into()));
        }

        let req_cls = AnyClass::get(c"VNRecognizeTextRequest")
            .ok_or_else(|| PlatformError::Internal("VNRecognizeTextRequest class unavailable".into()))?;
        let req_alloc: Allocated<AnyObject> = unsafe { msg_send![req_cls, alloc] };
        let req: Option<Retained<AnyObject>> = unsafe { msg_send![req_alloc, init] };
        let req = req.ok_or_else(|| {
            PlatformError::Internal("failed to init VNRecognizeTextRequest".into())
        })?;

        // Vision's fast recognizer misreads Chinese even on small, sharp menu crops.
        let _: () = unsafe { msg_send![&*req, setRecognitionLevel: 0isize] };
        // Disable language-model post-processing to shave ~35% latency.
        let _: () = unsafe { msg_send![&*req, setUsesLanguageCorrection: false] };
        let zh = NSString::from_str("zh-Hans");
        let en = NSString::from_str("en-US");
        let langs = NSArray::from_retained_slice(&[zh, en]);
        let _: () = unsafe { msg_send![&*req, setRecognitionLanguages: &*langs] };

        let handler_cls = AnyClass::get(c"VNImageRequestHandler")
            .ok_or_else(|| PlatformError::Internal("VNImageRequestHandler class unavailable".into()))?;
        let handler_alloc: Allocated<AnyObject> = unsafe { msg_send![handler_cls, alloc] };
        let options: Retained<NSDictionary<AnyObject, AnyObject>> = NSDictionary::new();
        let cg_ref = cg_image.0 as *const OpaqueCGImage;
        let handler: Option<Retained<AnyObject>> = unsafe {
            msg_send![handler_alloc, initWithCGImage: cg_ref, options: &*options]
        };
        let handler = handler.ok_or_else(|| {
            PlatformError::Internal("failed to init VNImageRequestHandler".into())
        })?;

        let requests = NSArray::from_retained_slice(std::slice::from_ref(&req));
        let mut error_ptr: *mut NSError = ptr::null_mut();
        let ok: bool =
            unsafe { msg_send![&*handler, performRequests: &*requests, error: &mut error_ptr] };
        if !ok {
            let msg = if !error_ptr.is_null() {
                let err = unsafe { &*error_ptr };
                err.localizedDescription().to_string()
            } else {
                "VNImageRequestHandler performRequests failed".into()
            };
            return Err(PlatformError::Internal(format!("Vision OCR failed: {msg}")));
        }

        let results: Option<Retained<NSArray<AnyObject>>> =
            unsafe { msg_send![&*req, results] };
        let Some(observations) = results else {
            return Ok(Vec::new());
        };

        let mut nodes = Vec::new();
        for obs in observations {
            let candidates: Option<Retained<NSArray<AnyObject>>> =
                unsafe { msg_send![&obs, topCandidates: 1usize] };
            let Some(candidates) = candidates else {
                continue;
            };
            let Some(top) = candidates.firstObject() else {
                continue;
            };
            let text_ns: Option<Retained<NSString>> = unsafe { msg_send![&*top, string] };
            let Some(text_ns) = text_ns else {
                continue;
            };
            let text = text_ns.to_string().trim().to_string();
            if text.is_empty() {
                continue;
            }

            let bbox: NSRect = unsafe { msg_send![&obs, boundingBox] };
            let bx = bbox.origin.x.clamp(0.0, 1.0);
            let by = bbox.origin.y.clamp(0.0, 1.0);
            let bw = bbox.size.width.clamp(0.0, 1.0 - bx);
            let bh = bbox.size.height.clamp(0.0, 1.0 - by);

            // Vision normalized coordinates originate at bottom-left; flip Y to top-left screen space.
            let screen_rect = Rect {
                x: window_bounds.x + bx * window_bounds.width,
                y: window_bounds.y + (1.0 - by - bh) * window_bounds.height,
                width: (bw * window_bounds.width).max(4.0),
                height: (bh * window_bounds.height).max(4.0),
            };

            nodes.push(UiNode {
                ref_id: String::new(),
                role: "AXOcrText".into(),
                name: Some(text),
                value: None,
                description: None,
                url: None,
                identifier: None,
                placeholder: None,
                bounds: Some(screen_rect),
                enabled: true,
                focused: false,
                checked: None,
                actions: vec!["Click".into()],
                children: Vec::new(),
                backend_key: Some("ocr".into()),
            });
        }

        // Order top-to-bottom in row bands, left-to-right within each band.
        nodes.sort_by(|a, b| {
            let ra = a.bounds.unwrap_or(Rect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            });
            let rb = b.bounds.unwrap_or(Rect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            });
            let row_a = (ra.y / 12.0).round() as i64;
            let row_b = (rb.y / 12.0).round() as i64;
            row_a
                .cmp(&row_b)
                .then_with(|| ra.x.total_cmp(&rb.x))
        });

        Ok(nodes)
    })
}

#[cfg(test)]
mod tests {
    use core_foundation::attributed_string::CFMutableAttributedString;
    use core_foundation::base::CFType;
    use core_foundation::string::CFString;

    use super::*;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextRelease(c: *mut c_void);
        fn CGContextSetTextPosition(c: *mut c_void, x: f64, y: f64);
    }

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        fn CTFontCreateWithName(
            name: *const c_void,
            size: f64,
            matrix: *const c_void,
        ) -> *mut c_void;
        fn CTLineCreateWithAttributedString(attr_string: *const c_void) -> *mut c_void;
        fn CTLineDraw(line: *const c_void, context: *mut c_void);
        static kCTFontAttributeName: *const c_void;
    }

    #[test]
    fn vision_ane_ocr_recognizes_chinese_and_ascii_with_top_left_coords() {
        let w = 640usize;
        let h = 360usize;
        let mut rgba = vec![255u8; w * h * 4];

        let cs = OwnedCgColorSpace(unsafe { CGColorSpaceCreateDeviceRGB() });
        assert!(!cs.0.is_null());
        // PremultipliedLast | ByteOrder32Big
        let ctx = unsafe {
            CGBitmapContextCreate(
                rgba.as_mut_ptr().cast(),
                w,
                h,
                8,
                w * 4,
                cs.0,
                1u32 | (4u32 << 12),
            )
        };
        assert!(!ctx.is_null());

        let font_name = CFString::new("PingFangSC-Regular");
        let font = unsafe {
            CTFontCreateWithName(font_name.as_concrete_TypeRef().cast(), 34.0, ptr::null())
        };
        assert!(!font.is_null());

        let draw_label = |label: &str, cg_x: f64, cg_y: f64| {
            let mut attr = CFMutableAttributedString::new();
            let cf_text = CFString::new(label);
            attr.replace_str(&cf_text, core_foundation::base::CFRange::init(0, 0));
            let range = core_foundation::base::CFRange::init(0, attr.char_len());
            unsafe {
                let font_cf = CFType::wrap_under_get_rule(font);
                attr.set_attribute(range, kCTFontAttributeName.cast(), &font_cf);
                let line = CTLineCreateWithAttributedString(attr.as_concrete_TypeRef().cast());
                assert!(!line.is_null());
                CGContextSetTextPosition(ctx, cg_x, cg_y);
                CTLineDraw(line, ctx);
                core_foundation::base::CFRelease(line.cast());
            }
        };

        // CoreGraphics origin is bottom-left: y=260 is near top, y=60 is near bottom.
        draw_label("文件传输助手", 40.0, 260.0);
        draw_label("Discover", 40.0, 60.0);

        unsafe {
            core_foundation::base::CFRelease(font.cast());
            CGContextRelease(ctx);
        }

        let win_bounds = Rect {
            x: 100.0,
            y: 50.0,
            width: 640.0,
            height: 360.0,
        };
        let nodes = recognize_window_text_nodes(&rgba, w as u32, h as u32, win_bounds)
            .expect("Vision OCR should succeed on synthetic image");

        let file_helper = nodes
            .iter()
            .find(|n| {
                n.name
                    .as_deref()
                    .is_some_and(|s| s.contains("文件") || s.contains("传输"))
            })
            .unwrap_or_else(|| panic!("expected Chinese OCR node in {nodes:?}"));
        let discover = nodes
            .iter()
            .find(|n| {
                n.name
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains("discover"))
            })
            .unwrap_or_else(|| panic!("expected ASCII 'Discover' OCR node in {nodes:?}"));

        let r_cn = file_helper.bounds.expect("Chinese OCR bounds");
        let r_en = discover.bounds.expect("Discover OCR bounds");
        assert!(
            r_cn.y < r_en.y,
            "Vision bottom-left bbox must flip to top-left coords: top={r_cn:?}, bottom={r_en:?}"
        );
        assert!(r_cn.y >= win_bounds.y && r_en.y + r_en.height <= win_bounds.y + win_bounds.height);
        assert_eq!(file_helper.role, "AXOcrText");
        assert_eq!(file_helper.backend_key.as_deref(), Some("ocr"));

        // A small Qt menu uses the same Chinese glyphs as a full window.
        let menu: Vec<u8> = rgba
            .chunks_exact(w * 4)
            .take(164)
            .flat_map(|row| row[..328 * 4].iter().copied())
            .collect();
        let items = recognize_window_text_nodes(&menu, 328, 164, win_bounds).unwrap();
        assert!(
            items
                .iter()
                .any(|item| item.name.as_deref().is_some_and(|s| s.contains("文件传输"))),
            "small popup OCR lost Chinese labels: {items:?}"
        );
    }
}
