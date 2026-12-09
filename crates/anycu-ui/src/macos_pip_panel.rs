use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anycu_core::{PreviewFrame, Rect};
use anycu_daemon::AnyCuEngine;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSColor, NSEvent, NSFloatingWindowLevel, NSImage,
    NSImageScaling, NSImageView, NSPanel, NSScreen, NSView, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSData, NSObjectProtocol, NSPoint, NSRect, NSSize};

use crate::pip_layout::{
    CARD_HEIGHT, CARD_WIDTH, MAX_STACK_CARDS, PANEL_PAD, PipDeckState, PipRect, PipSceneLayout,
    encode_rgba_to_bmp_with_pointer, hit_test_card,
};

const PULSE_TTL: Duration = Duration::from_millis(2200);

struct CachedPreviewFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    highlight_norm: Option<Rect>,
    highlight_changed_at: Instant,
}

struct CardSlotViews {
    wrapper: Retained<NSView>,
    image_view: Retained<NSImageView>,
}

struct PipDeckController {
    engine: Arc<AnyCuEngine>,
    panel: Retained<NSPanel>,
    deck: PipDeckState,
    layout: PipSceneLayout,
    card_slots: Vec<CardSlotViews>,
    cached_frames: HashMap<String, CachedPreviewFrame>,
    drag_down_screen: Option<NSPoint>,
    drag_start_origin: Option<NSPoint>,
    drag_hit_target: Option<String>,
    did_drag: bool,
}

impl PipDeckController {
    fn apply_layout(&mut self, mtm: MainThreadMarker) {
        let screen_rect = visible_screen_for_anchor(mtm, self.deck.anchor);
        let layout = self.deck.compute_layout(screen_rect);

        self.panel.setFrame_display(
            NSRect::new(
                NSPoint::new(layout.panel_frame.x, layout.panel_frame.y),
                NSSize::new(layout.panel_frame.width, layout.panel_frame.height),
            ),
            true,
        );

        let zoomed_key = self.deck.zoomed_target_key().map(str::to_string);
        for (idx, slot) in self.card_slots.iter().enumerate() {
            if let Some(card) = layout.cards.get(idx) {
                let r = card.frame_in_panel;
                slot.wrapper
                    .setFrame(NSRect::new(NSPoint::new(r.x, r.y), NSSize::new(r.width, r.height)));
                slot.wrapper.setAlphaValue(card.alpha);
                slot.wrapper.setHidden(false);
                slot.image_view.setFrame(NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(r.width, r.height),
                ));
                let is_zoomed = zoomed_key.as_deref() == Some(card.target_key.as_str());
                set_card_border_highlight(&slot.image_view, is_zoomed);
            } else {
                slot.wrapper.setHidden(true);
            }
        }

        self.layout = layout;
    }

    fn render_slot_for_target(&self, target_key: &str) {
        let Some((slot_idx, _)) = self
            .layout
            .cards
            .iter()
            .enumerate()
            .find(|(_, c)| c.target_key == target_key)
        else {
            return;
        };
        let Some(slot) = self.card_slots.get(slot_idx) else {
            return;
        };
        let Some(cached) = self.cached_frames.get(target_key) else {
            return;
        };
        let zoomed = self.deck.zoomed_target_key() == Some(target_key);
        let show_pulse = cached.highlight_changed_at.elapsed() <= PULSE_TTL;
        let bmp = encode_rgba_to_bmp_with_pointer(
            &cached.rgba,
            cached.width,
            cached.height,
            cached.highlight_norm,
            zoomed,
            show_pulse,
        );
        if bmp.is_empty() {
            return;
        }
        let data = NSData::with_bytes(&bmp);
        if let Some(ns_img) = NSImage::initWithData(NSImage::alloc(), &data) {
            slot.image_view.setImage(Some(&ns_img));
        }
    }

    fn rerender_all_visible(&self) {
        let keys: Vec<String> = self
            .layout
            .cards
            .iter()
            .map(|c| c.target_key.clone())
            .collect();
        for key in keys {
            self.render_slot_for_target(&key);
        }
    }

    fn sync_zoomed_to_engine(&self) {
        self.engine
            .preview_hub()
            .set_zoomed_target(self.deck.zoomed_target_key().map(str::to_string));
    }
}

pub struct PipDeckViewIvars {
    ctrl: Rc<RefCell<PipDeckController>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PipDeckViewIvars]
    pub struct PipDeckView;

    unsafe impl NSObjectProtocol for PipDeckView {}

    impl PipDeckView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(shouldDelayWindowOrderingForEvent:))]
        fn should_delay_window_ordering(&self, _event: &NSEvent) -> bool {
            true
        }

        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> *mut NSView {
            let local: NSPoint = unsafe {
                let superview: *mut NSView = msg_send![self, superview];
                msg_send![self, convertPoint: point, fromView: superview]
            };
            let ctrl = self.ivars().ctrl.borrow();
            if hit_test_card(&ctrl.layout, local.x, local.y).is_some() {
                (self as *const Self) as *mut NSView
            } else {
                std::ptr::null_mut()
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let mtm = MainThreadMarker::from(self);
            NSApplication::sharedApplication(mtm).preventWindowOrdering();

            let loc_in_win = event.locationInWindow();
            let local: NSPoint = unsafe { msg_send![self, convertPoint: loc_in_win, fromView: std::ptr::null::<NSView>()] };
            let screen_pt = NSEvent::mouseLocation();

            let mut ctrl = self.ivars().ctrl.borrow_mut();
            let panel_origin = ctrl.panel.frame().origin;
            let hit = hit_test_card(&ctrl.layout, local.x, local.y).map(str::to_string);
            ctrl.drag_down_screen = Some(screen_pt);
            ctrl.drag_start_origin = Some(panel_origin);
            ctrl.drag_hit_target = hit;
            ctrl.did_drag = false;
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, _event: &NSEvent) {
            let mtm = MainThreadMarker::from(self);
            let cur_screen = NSEvent::mouseLocation();
            let mut ctrl = self.ivars().ctrl.borrow_mut();
            let (Some(down), Some(start_origin)) = (ctrl.drag_down_screen, ctrl.drag_start_origin)
            else {
                return;
            };
            let dx = cur_screen.x - down.x;
            let dy = cur_screen.y - down.y;
            if !ctrl.did_drag && dx.hypot(dy) < 4.0 {
                return;
            }
            ctrl.did_drag = true;

            let new_origin = NSPoint::new(start_origin.x + dx, start_origin.y + dy);
            ctrl.panel.setFrameOrigin(new_origin);

            let panel_w = ctrl.panel.frame().size.width;
            let screen_rect = visible_screen_for_point(mtm, cur_screen);
            ctrl.deck
                .set_anchor_from_panel_origin(new_origin.x, new_origin.y, panel_w, screen_rect);
            let mut updated_layout = ctrl.layout.clone();
            updated_layout.panel_frame.x = new_origin.x;
            updated_layout.panel_frame.y = new_origin.y;
            ctrl.layout = updated_layout;
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            let mtm = MainThreadMarker::from(self);
            let mut ctrl = self.ivars().ctrl.borrow_mut();
            let was_drag = ctrl.did_drag;
            let hit = ctrl.drag_hit_target.take();
            ctrl.drag_down_screen = None;
            ctrl.drag_start_origin = None;
            ctrl.did_drag = false;

            if was_drag {
                return;
            }
            let Some(clicked_key) = hit else {
                return;
            };
            ctrl.deck.on_left_click(&clicked_key);
            ctrl.sync_zoomed_to_engine();
            ctrl.apply_layout(mtm);
            ctrl.rerender_all_visible();
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, _event: &NSEvent) {
            let mtm = MainThreadMarker::from(self);
            NSApplication::sharedApplication(mtm).preventWindowOrdering();
            let mut ctrl = self.ivars().ctrl.borrow_mut();
            ctrl.deck.on_right_click();
            ctrl.sync_zoomed_to_engine();
            ctrl.apply_layout(mtm);
            ctrl.rerender_all_visible();
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let mtm = MainThreadMarker::from(self);
            let delta_y = event.scrollingDeltaY();
            let mut ctrl = self.ivars().ctrl.borrow_mut();
            if ctrl.deck.on_scroll_delta(delta_y) {
                ctrl.sync_zoomed_to_engine();
                ctrl.apply_layout(mtm);
                ctrl.rerender_all_visible();
            }
        }
    }
);

pub struct MacOsPipPanel {
    panel: Retained<NSPanel>,
    ctrl: Rc<RefCell<PipDeckController>>,
}

impl MacOsPipPanel {
    pub fn new(mtm: MainThreadMarker, engine: Arc<AnyCuEngine>) -> Self {
        let init_w = CARD_WIDTH + 2.0 * PANEL_PAD;
        let init_h = CARD_HEIGHT + 2.0 * PANEL_PAD;
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(init_w, init_h));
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
        panel.setHasShadow(false);
        panel.setHidesOnDeactivate(false);
        panel.setMovableByWindowBackground(false);
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );

        let deck = PipDeckState::new();
        let init_screen = visible_screen_for_anchor(mtm, None);
        let init_layout = deck.compute_layout(init_screen);

        let mut card_slots = Vec::with_capacity(MAX_STACK_CARDS);
        for _ in 0..MAX_STACK_CARDS {
            card_slots.push(make_card_slot(mtm));
        }

        let ctrl = Rc::new(RefCell::new(PipDeckController {
            engine,
            panel: panel.clone(),
            deck,
            layout: init_layout,
            card_slots,
            cached_frames: HashMap::new(),
            drag_down_screen: None,
            drag_start_origin: None,
            drag_hit_target: None,
            did_drag: false,
        }));

        let view_obj = PipDeckView::alloc(mtm).set_ivars(PipDeckViewIvars {
            ctrl: Rc::clone(&ctrl),
        });
        let deck_view: Retained<PipDeckView> = unsafe { msg_send![super(view_obj), initWithFrame: rect] };
        {
            let borrow = ctrl.borrow();
            for slot in &borrow.card_slots {
                deck_view.addSubview(&slot.wrapper);
            }
        }
        panel.setContentView(Some(&deck_view));

        Self { panel, ctrl }
    }

    pub fn show(&self) {
        let mtm = MainThreadMarker::from(&*self.panel);
        let mut ctrl = self.ctrl.borrow_mut();
        if !ctrl.deck.cards.is_empty() {
            ctrl.apply_layout(mtm);
            ctrl.rerender_all_visible();
            self.panel.orderFrontRegardless();
        }
    }

    pub fn update_frame(&self, frame: &PreviewFrame) {
        let mtm = MainThreadMarker::from(&*self.panel);
        let key = frame.target.key();
        let aspect = if frame.height > 0 {
            Some(f64::from(frame.width) / f64::from(frame.height))
        } else {
            None
        };

        let mut ctrl = self.ctrl.borrow_mut();
        let now = Instant::now();
        let prev_highlight = ctrl.cached_frames.get(&key).and_then(|c| c.highlight_norm);
        let highlight_changed_at = if frame.highlight_norm.is_some()
            && frame.highlight_norm != prev_highlight
        {
            now
        } else {
            ctrl.cached_frames
                .get(&key)
                .map_or(now, |c| c.highlight_changed_at)
        };

        ctrl.cached_frames.insert(
            key.clone(),
            CachedPreviewFrame {
                width: frame.width,
                height: frame.height,
                rgba: frame.rgba.clone(),
                highlight_norm: frame.highlight_norm,
                highlight_changed_at,
            },
        );

        let layout_changed = ctrl.deck.upsert_active_target(key.clone(), aspect);
        if layout_changed || ctrl.layout.cards.is_empty() {
            ctrl.apply_layout(mtm);
            ctrl.rerender_all_visible();
        } else {
            ctrl.render_slot_for_target(&key);
        }
        self.panel.orderFrontRegardless();
    }

    pub fn hide(&self) {
        self.panel.orderOut(None);
        let mut ctrl = self.ctrl.borrow_mut();
        ctrl.deck.clear_active_cards();
        ctrl.cached_frames.clear();
        ctrl.sync_zoomed_to_engine();
        for slot in &ctrl.card_slots {
            slot.wrapper.setHidden(true);
            slot.image_view.setImage(None);
        }
        ctrl.layout.cards.clear();
    }
}

fn make_card_slot(mtm: MainThreadMarker) -> CardSlotViews {
    let frame = NSRect::new(
        NSPoint::new(PANEL_PAD, PANEL_PAD),
        NSSize::new(CARD_WIDTH, CARD_HEIGHT),
    );
    let wrapper = NSView::initWithFrame(NSView::alloc(mtm), frame);
    wrapper.setWantsLayer(true);
    wrapper.setHidden(true);
    unsafe {
        let layer: *mut AnyObject = msg_send![&*wrapper, layer];
        if !layer.is_null() {
            let _: () = msg_send![layer, setMasksToBounds: false];
            let sh = NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 1.0);
            let cg_sh: *const AnyObject = msg_send![&*sh, CGColor];
            let _: () = msg_send![layer, setShadowColor: cg_sh];
            let _: () = msg_send![layer, setShadowOpacity: 0.42f32];
            let _: () = msg_send![layer, setShadowRadius: 10.0f64];
            let _: () = msg_send![layer, setShadowOffset: NSSize::new(0.0, -3.0)];
        }
    }

    let image_view = NSImageView::initWithFrame(
        NSImageView::alloc(mtm),
        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(CARD_WIDTH, CARD_HEIGHT)),
    );
    image_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    image_view.setWantsLayer(true);
    unsafe {
        let layer: *mut AnyObject = msg_send![&*image_view, layer];
        if !layer.is_null() {
            let _: () = msg_send![layer, setCornerRadius: 14.0f64];
            let _: () = msg_send![layer, setMasksToBounds: true];
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.06, 0.08, 0.14, 0.94);
            let cg_bg: *const AnyObject = msg_send![&*bg, CGColor];
            let _: () = msg_send![layer, setBackgroundColor: cg_bg];
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.22);
            let cg_border: *const AnyObject = msg_send![&*border, CGColor];
            let _: () = msg_send![layer, setBorderWidth: 1.0f64];
            let _: () = msg_send![layer, setBorderColor: cg_border];
        }
    }
    wrapper.addSubview(&image_view);

    CardSlotViews {
        wrapper,
        image_view,
    }
}

fn set_card_border_highlight(image_view: &NSImageView, zoomed: bool) {
    unsafe {
        let layer: *mut AnyObject = msg_send![image_view, layer];
        if !layer.is_null() {
            let alpha = if zoomed { 0.34 } else { 0.22 };
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, alpha);
            let cg_border: *const AnyObject = msg_send![&*border, CGColor];
            let _: () = msg_send![layer, setBorderColor: cg_border];
        }
    }
}

fn nsrect_to_pip(r: NSRect) -> PipRect {
    PipRect {
        x: r.origin.x,
        y: r.origin.y,
        width: r.size.width,
        height: r.size.height,
    }
}

fn visible_screen_for_point(mtm: MainThreadMarker, pt: NSPoint) -> PipRect {
    let screens = NSScreen::screens(mtm);
    for screen in screens.iter() {
        let f = nsrect_to_pip(screen.frame());
        if f.contains(pt.x, pt.y) {
            return nsrect_to_pip(screen.visibleFrame());
        }
    }
    NSScreen::mainScreen(mtm)
        .map(|s| nsrect_to_pip(s.visibleFrame()))
        .unwrap_or(PipRect {
            x: 0.0,
            y: 25.0,
            width: 1440.0,
            height: 875.0,
        })
}

fn visible_screen_for_anchor(mtm: MainThreadMarker, anchor: Option<(f64, f64)>) -> PipRect {
    if let Some((ax, ay)) = anchor {
        return visible_screen_for_point(mtm, NSPoint::new(ax, ay));
    }
    NSScreen::mainScreen(mtm)
        .map(|s| nsrect_to_pip(s.visibleFrame()))
        .unwrap_or(PipRect {
            x: 0.0,
            y: 25.0,
            width: 1440.0,
            height: 875.0,
        })
}
