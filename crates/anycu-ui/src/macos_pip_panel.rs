use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anycu_core::{DaemonRequest, PreviewFrame, Rect};
use anycu_daemon::AnyCuEngine;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSBezelStyle, NSButton, NSColor, NSControlSize, NSFloatingWindowLevel,
    NSFont, NSImage, NSImageScaling, NSImageView, NSPanel, NSScreen, NSTextAlignment, NSTextField,
    NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    NSData, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};

const PIP_WIDTH: f64 = 288.0;
const PIP_HEIGHT: f64 = 188.0;
const PIP_HEADER_HEIGHT: f64 = 26.0;

/// Encodes raw top-down `RGBA8` pixels into a top-down 32-bit `BGRA` Windows BMP buffer
/// (54-byte header + uncompressed BGRA pixels, zero PNG overhead) suitable for instant
/// `NSImage::initWithData`, stamping a subtle pulse ring centered on `highlight_norm` inside
/// the preview frame when present (`NO_VIRTUAL_CURSOR_OVERLAY`: strictly inside PiP panel).
pub(crate) fn encode_rgba_to_bmp_with_pulse(
    rgba: &[u8],
    width: u32,
    height: u32,
    highlight_norm: Option<Rect>,
) -> Vec<u8> {
    if width == 0 || height == 0 || rgba.len() < (width as usize) * (height as usize) * 4 {
        return Vec::new();
    }
    let w = width as usize;
    let h = height as usize;
    let pixel_bytes = w * h * 4;
    let total_size = 54 + pixel_bytes;
    let mut out = Vec::with_capacity(total_size);

    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(total_size as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());

    // BITMAPINFOHEADER (40 bytes) — negative height for top-down pixel order
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(-(height as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    // RGBA -> BGRA
    for chunk in rgba[..pixel_bytes].chunks_exact(4) {
        out.push(chunk[2]);
        out.push(chunk[1]);
        out.push(chunk[0]);
        out.push(chunk[3]);
    }

    if let Some(hl) = highlight_norm {
        let cx = ((hl.x + hl.width * 0.5).clamp(0.0, 1.0)) * (width as f64);
        let cy = ((hl.y + hl.height * 0.5).clamp(0.0, 1.0)) * (height as f64);
        let r_outer = (width.min(height) as f64 * 0.055).clamp(8.0, 18.0);
        let r_inner = (r_outer - 2.6).max(3.0);
        let x0 = (cx - r_outer - 1.0).floor().max(0.0) as usize;
        let x1 = (cx + r_outer + 1.0).ceil().min((width - 1) as f64) as usize;
        let y0 = (cy - r_outer - 1.0).floor().max(0.0) as usize;
        let y1 = (cy + r_outer + 1.0).ceil().min((height - 1) as f64) as usize;
        for py in y0..=y1 {
            for px in x0..=x1 {
                let dist = ((px as f64 - cx).powi(2) + (py as f64 - cy).powi(2)).sqrt();
                if dist >= r_inner && dist <= r_outer {
                    let off = 54 + (py * w + px) * 4;
                    // Blend crisp sky-cyan/blue pulse ring (B=255, G=190, R=56)
                    out[off] = ((out[off] as u16 + 255 * 3) / 4) as u8;
                    out[off + 1] = ((out[off + 1] as u16 + 190 * 3) / 4) as u8;
                    out[off + 2] = ((out[off + 2] as u16 + 56 * 3) / 4) as u8;
                    out[off + 3] = 255;
                }
            }
        }
    }

    out
}

pub struct PipActionIvars {
    engine: Arc<AnyCuEngine>,
    subscribed: Arc<AtomicBool>,
    panel: RefCell<Option<Retained<NSPanel>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PipActionIvars]
    pub struct PipActionTarget;

    unsafe impl NSObjectProtocol for PipActionTarget {}

    impl PipActionTarget {
        #[unsafe(method(restoreTucked:))]
        fn restore_tucked(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            ivars.subscribed.store(false, Ordering::Release);
            ivars.engine.restore_tucked_windows();
            ivars.engine.spawn_dispatch(DaemonRequest::SetPreviewSubscription {
                target: None,
                enabled: false,
            });
            if let Some(panel) = &*ivars.panel.borrow() {
                panel.orderOut(None);
            }
        }

        #[unsafe(method(togglePause:))]
        fn toggle_pause(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            let next = !ivars.engine.is_paused();
            ivars
                .engine
                .spawn_dispatch(DaemonRequest::SetPaused { paused: next });
        }
    }
);

pub struct MacOsPipPanel {
    panel: Retained<NSPanel>,
    image_view: Retained<NSImageView>,
    title_label: Retained<NSTextField>,
    dot_label: Retained<NSTextField>,
    pause_btn: Retained<NSButton>,
    has_positioned: Cell<bool>,
}

impl MacOsPipPanel {
    pub fn new(
        mtm: MainThreadMarker,
        engine: Arc<AnyCuEngine>,
        subscribed: Arc<AtomicBool>,
    ) -> Self {
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(PIP_WIDTH, PIP_HEIGHT));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setLevel(NSFloatingWindowLevel);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setHidesOnDeactivate(false);
        panel.setMovableByWindowBackground(true);
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );

        let content = panel.contentView().expect("NSPanel contentView");
        content.setWantsLayer(true);
        unsafe {
            let layer: *mut AnyObject = msg_send![&*content, layer];
            if !layer.is_null() {
                let _: () = msg_send![layer, setCornerRadius: 14.0f64];
                let _: () = msg_send![layer, setMasksToBounds: true];
                let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.06, 0.09, 0.16, 0.94);
                let cg: *const AnyObject = msg_send![&*bg, CGColor];
                let _: () = msg_send![layer, setBackgroundColor: cg];
                let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.16);
                let cg_border: *const AnyObject = msg_send![&*border, CGColor];
                let _: () = msg_send![layer, setBorderWidth: 1.0f64];
                let _: () = msg_send![layer, setBorderColor: cg_border];
            }
        }

        let image_view = NSImageView::initWithFrame(
            NSImageView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(PIP_WIDTH, PIP_HEIGHT)),
        );
        image_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        content.addSubview(&image_view);

        // Translucent compact 26pt top bar overlay
        let header = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(
                NSPoint::new(0.0, PIP_HEIGHT - PIP_HEADER_HEIGHT),
                NSSize::new(PIP_WIDTH, PIP_HEADER_HEIGHT),
            ),
        );
        header.setWantsLayer(true);
        unsafe {
            let layer: *mut AnyObject = msg_send![&*header, layer];
            if !layer.is_null() {
                let hbg = NSColor::colorWithSRGBRed_green_blue_alpha(0.05, 0.07, 0.13, 0.78);
                let cg: *const AnyObject = msg_send![&*hbg, CGColor];
                let _: () = msg_send![layer, setBackgroundColor: cg];
            }
        }
        content.addSubview(&header);

        let dot_label = make_text(mtm, "●", 10.0, true);
        dot_label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            0.20, 0.83, 0.60, 1.0,
        )));
        dot_label.setFrame(NSRect::new(
            NSPoint::new(9.0, 6.0),
            NSSize::new(12.0, 14.0),
        ));
        header.addSubview(&dot_label);

        let title_label = make_text(mtm, "anyCu 后台运行中", 11.0, true);
        title_label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            0.95, 0.97, 1.0, 0.95,
        )));
        title_label.setFrame(NSRect::new(
            NSPoint::new(22.0, 5.0),
            NSSize::new(152.0, 16.0),
        ));
        header.addSubview(&title_label);

        let target_obj = PipActionTarget::alloc(mtm).set_ivars(PipActionIvars {
            engine,
            subscribed,
            panel: RefCell::new(Some(panel.clone())),
        });
        let target: Retained<PipActionTarget> = unsafe { msg_send![super(target_obj), init] };

        let restore_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("还原"),
                Some(&target),
                Some(sel!(restoreTucked:)),
                mtm,
            )
        };
        restore_btn.setBezelStyle(NSBezelStyle::Push);
        restore_btn.setControlSize(NSControlSize::Mini);
        restore_btn.setFrame(NSRect::new(
            NSPoint::new(PIP_WIDTH - 104.0, 4.0),
            NSSize::new(46.0, 18.0),
        ));
        header.addSubview(&restore_btn);

        let pause_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("暂停"),
                Some(&target),
                Some(sel!(togglePause:)),
                mtm,
            )
        };
        pause_btn.setBezelStyle(NSBezelStyle::Push);
        pause_btn.setControlSize(NSControlSize::Mini);
        pause_btn.setFrame(NSRect::new(
            NSPoint::new(PIP_WIDTH - 54.0, 4.0),
            NSSize::new(46.0, 18.0),
        ));
        header.addSubview(&pause_btn);

        // Keep target retained via panel/button lifetime (AppKit target is weak/unretained).
        std::mem::forget(target);

        Self {
            panel,
            image_view,
            title_label,
            dot_label,
            pause_btn,
            has_positioned: Cell::new(false),
        }
    }

    pub fn show(&self, title: &str, paused: bool) {
        self.title_label.setStringValue(&NSString::from_str(title));
        self.set_paused(paused);
        if !self.has_positioned.get() {
            let mtm = MainThreadMarker::from(&*self.panel);
            if let Some(screen) = NSScreen::mainScreen(mtm) {
                let visible = screen.visibleFrame();
                let origin = NSPoint::new(
                    visible.origin.x + visible.size.width - PIP_WIDTH - 20.0,
                    visible.origin.y + 20.0,
                );
                self.panel.setFrameOrigin(origin);
            }
            self.has_positioned.set(true);
        }
        self.panel.orderFrontRegardless();
    }

    pub fn set_paused(&self, paused: bool) {
        let title = if paused { "继续" } else { "暂停" };
        self.pause_btn.setTitle(&NSString::from_str(title));
        let dot_color = if paused {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.97, 0.44, 0.44, 1.0)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.83, 0.60, 1.0)
        };
        self.dot_label.setTextColor(Some(&dot_color));
    }

    pub fn update_frame(&self, frame: &PreviewFrame) {
        let bmp = encode_rgba_to_bmp_with_pulse(
            &frame.rgba,
            frame.width,
            frame.height,
            frame.highlight_norm,
        );
        if bmp.is_empty() {
            return;
        }
        let data = NSData::with_bytes(&bmp);
        if let Some(ns_img) = NSImage::initWithData(NSImage::alloc(), &data) {
            self.image_view.setImage(Some(&ns_img));
        }
    }

    pub fn hide(&self) {
        self.panel.orderOut(None);
    }
}

fn make_text(mtm: MainThreadMarker, text: &str, size: f64, bold: bool) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    let font = if bold {
        NSFont::boldSystemFontOfSize(size)
    } else {
        NSFont::systemFontOfSize(size)
    };
    label.setFont(Some(&font));
    label.setAlignment(NSTextAlignment::Left);
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_bmp_with_pulse_produces_valid_bgra_bitmap_and_stamps_ring() {
        let rgba = vec![10u8; 64 * 64 * 4];
        let bmp = encode_rgba_to_bmp_with_pulse(
            &rgba,
            64,
            64,
            Some(Rect {
                x: 0.45,
                y: 0.45,
                width: 0.10,
                height: 0.10,
            }),
        );
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(bmp.len(), 54 + 64 * 64 * 4);
        // Negative height stored in header for top-down orientation.
        let h_i32 = i32::from_le_bytes([bmp[22], bmp[23], bmp[24], bmp[25]]);
        assert_eq!(h_i32, -64);

        // Some pixels around the ring radius should be brighter than the flat [10,10,10] base.
        let has_ring_pixel = bmp[54..]
            .chunks_exact(4)
            .any(|px| px[0] > 100 && px[1] > 80);
        assert!(has_ring_pixel);
    }
}
