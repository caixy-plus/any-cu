use std::cell::RefCell;
use std::path::PathBuf;

use anycu_core::PermissionKind;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBezelStyle, NSButton, NSCursor, NSDragOperation,
    NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent,
    NSFloatingWindowLevel, NSFont, NSImageScaling, NSImageView, NSPanel, NSPasteboardWriting,
    NSScreen, NSTextAlignment, NSTextField, NSWindowCollectionBehavior, NSWindowStyleMask,
    NSWorkspace,
};
use objc2_foundation::{NSArray, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSURL};

pub struct DraggableIconIvars {
    app_url: Retained<NSURL>,
    mouse_down_event: RefCell<Option<Retained<NSEvent>>>,
}

define_class!(
    #[unsafe(super(NSImageView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DraggableIconIvars]
    pub struct DraggableAppIconView;

    unsafe impl NSObjectProtocol for DraggableAppIconView {}

    unsafe impl NSDraggingSource for DraggableAppIconView {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn dragging_session_mask(
            &self,
            _session: &NSDraggingSession,
            context: NSDraggingContext,
        ) -> NSDragOperation {
            if context == NSDraggingContext::OutsideApplication {
                NSDragOperation::Copy
            } else {
                NSDragOperation::None
            }
        }
    }

    impl DraggableAppIconView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(shouldDelayWindowOrderingForEvent:))]
        fn should_delay_window_ordering(&self, _event: &NSEvent) -> bool {
            true
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            let bounds = self.bounds();
            let cursor = NSCursor::openHandCursor();
            self.addCursorRect_cursor(bounds, &cursor);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let mtm = MainThreadMarker::from(self);
            NSApplication::sharedApplication(mtm).preventWindowOrdering();
            *self.ivars().mouse_down_event.borrow_mut() = Some(event.retain());
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, _event: &NSEvent) {
            let Some(down_event) = self.ivars().mouse_down_event.borrow_mut().take() else {
                return;
            };
            let mtm = MainThreadMarker::from(self);
            let url = &self.ivars().app_url;
            let writer: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&**url);
            let item = NSDraggingItem::initWithPasteboardWriter(
                NSDraggingItem::alloc(),
                writer,
            );
            let bounds = self.bounds();
            let img = self.image();
            let img_obj = img
                .as_deref()
                .map(|i| i as *const objc2_app_kit::NSImage as *const AnyObject);
            unsafe {
                item.setDraggingFrame_contents(bounds, img_obj.map(|p| &*p));
            }
            let items = NSArray::from_slice(&[&*item]);
            let source: &ProtocolObject<dyn NSDraggingSource> = ProtocolObject::from_ref(self);
            let session = self.beginDraggingSessionWithItems_event_source(
                &items,
                &down_event,
                source,
            );
            session.setAnimatesToStartingPositionsOnCancelOrFail(true);
            let _ = mtm;
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            *self.ivars().mouse_down_event.borrow_mut() = None;
        }
    }
);

impl DraggableAppIconView {
    fn new(mtm: MainThreadMarker, app_url: Retained<NSURL>, frame: NSRect) -> Retained<Self> {
        let icon = {
            let path = app_url
                .path()
                .unwrap_or_else(|| NSString::from_str("/Applications"));
            if path.to_string().ends_with(".app") {
                NSWorkspace::sharedWorkspace().iconForFile(&path)
            } else {
                NSApplication::sharedApplication(mtm)
                    .applicationIconImage()
                    .unwrap_or_else(|| NSWorkspace::sharedWorkspace().iconForFile(&path))
            }
        };
        let this = Self::alloc(mtm).set_ivars(DraggableIconIvars {
            app_url,
            mouse_down_event: RefCell::new(None),
        });
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setImage(Some(&icon));
        view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        view
    }
}

pub struct GuideTargetIvars {
    kind: RefCell<PermissionKind>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = GuideTargetIvars]
    pub struct GuideButtonTarget;

    unsafe impl NSObjectProtocol for GuideButtonTarget {}

    impl GuideButtonTarget {
        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            let kind = *self.ivars().kind.borrow();
            let _ = anycu_platform::macos::permissions::open_permission_settings(kind);
        }
    }
);

/// Rust port of `klip`'s non-activating floating drag-to-grant permission guide (`ScreenCapturePermissionGuide`).
pub struct MacOsPermissionGuide {
    panel: Retained<NSPanel>,
    title_label: Retained<NSTextField>,
    body_label: Retained<NSTextField>,
    target: Retained<GuideButtonTarget>,
}

impl MacOsPermissionGuide {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let width = 324.0;
        let height = 316.0;
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setLevel(NSFloatingWindowLevel);
        panel.setHidesOnDeactivate(false);
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::MoveToActiveSpace
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        panel.setTitle(&NSString::from_str("权限拖拽授权引导"));

        let target_obj = GuideButtonTarget::alloc(mtm).set_ivars(GuideTargetIvars {
            kind: RefCell::new(PermissionKind::ScreenRecording),
        });
        let target: Retained<GuideButtonTarget> = unsafe { msg_send![super(target_obj), init] };

        let content = panel.contentView().expect("NSPanel contentView");

        let app_url = resolve_draggable_app_url();
        let icon_view = DraggableAppIconView::new(
            mtm,
            app_url,
            NSRect::new(
                NSPoint::new((width - 68.0) / 2.0, height - 92.0),
                NSSize::new(68.0, 68.0),
            ),
        );
        content.addSubview(&icon_view);

        let title_label = make_label(
            mtm,
            "拖动 anyCu 图标",
            14.0,
            true,
            NSRect::new(NSPoint::new(20.0, height - 122.0), NSSize::new(width - 40.0, 22.0)),
        );
        content.addSubview(&title_label);

        let body_label = make_label(
            mtm,
            "将图标拖到「录屏与系统录音」的 App 列表，也可以点列表下方的 + 添加 anyCu。",
            12.5,
            false,
            NSRect::new(NSPoint::new(22.0, height - 178.0), NSSize::new(width - 44.0, 48.0)),
        );
        content.addSubview(&body_label);

        let stale_tip = make_label(
            mtm,
            "如果 anyCu 已开启但仍提示授权，请用 − 移除旧条目，再添加当前 anyCu。",
            11.0,
            false,
            NSRect::new(NSPoint::new(22.0, height - 226.0), NSSize::new(width - 44.0, 38.0)),
        );
        content.addSubview(&stale_tip);

        let restart_tip = make_label(
            mtm,
            "开启权限后，若系统要求重新打开 anyCu，请按提示操作。",
            11.0,
            false,
            NSRect::new(NSPoint::new(22.0, height - 268.0), NSSize::new(width - 44.0, 34.0)),
        );
        content.addSubview(&restart_tip);

        let btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("打开系统设置…"),
                Some(&target),
                Some(sel!(openSettings:)),
                mtm,
            )
        };
        btn.setBezelStyle(NSBezelStyle::Push);
        btn.setFrame(NSRect::new(
            NSPoint::new((width - 140.0) / 2.0, 14.0),
            NSSize::new(140.0, 28.0),
        ));
        content.addSubview(&btn);

        Self {
            panel,
            title_label,
            body_label,
            target,
        }
    }

    pub fn present(&self, kind: PermissionKind) {
        *self.target.ivars().kind.borrow_mut() = kind;
        let (win_title, body) = match kind {
            PermissionKind::Accessibility => (
                "辅助功能权限",
                "将图标拖到「辅助功能」的 App 列表，也可以点列表下方的 + 添加 anyCu。",
            ),
            PermissionKind::ScreenRecording => (
                "录屏与系统录音权限",
                "将图标拖到「录屏与系统录音」的 App 列表，也可以点列表下方的 + 添加 anyCu。",
            ),
            PermissionKind::ChromeRemoteDebugging => (
                "Chrome 原生调试（完全磁盘访问）",
                "请将蓝色 anyCu.app 图标拖入「完全磁盘访问权限」（勿选黑色终端 anycu），授权后重启 anyCu.app 生效。",
            ),
        };
        self.panel.setTitle(&NSString::from_str(win_title));
        self.title_label
            .setStringValue(&NSString::from_str("拖动 anyCu 图标"));
        self.body_label.setStringValue(&NSString::from_str(body));

        let mtm = MainThreadMarker::from(&*self.panel);
        if let Some(screen) = NSScreen::mainScreen(mtm) {
            let visible = screen.visibleFrame();
            let frame = self.panel.frame();
            let origin = NSPoint::new(
                visible.origin.x + 20.0,
                visible.origin.y + (visible.size.height - frame.size.height) / 2.0,
            );
            self.panel.setFrameOrigin(origin);
        }
        self.panel.orderFrontRegardless();
    }

    pub fn hide(&self) {
        self.panel.orderOut(None);
    }

    pub fn is_visible(&self) -> bool {
        self.panel.isVisible()
    }
}

fn make_label(
    mtm: MainThreadMarker,
    text: &str,
    size: f64,
    bold: bool,
    frame: NSRect,
) -> Retained<NSTextField> {
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    label.setAlignment(NSTextAlignment::Center);
    label.setEditable(false);
    label.setSelectable(false);
    let font = if bold {
        NSFont::boldSystemFontOfSize(size)
    } else {
        NSFont::systemFontOfSize(size)
    };
    label.setFont(Some(&font));
    label.setFrame(frame);
    label
}

fn resolve_draggable_app_url() -> Retained<NSURL> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/Applications"));
    let mut bundle_candidate = exe.as_path();
    while let Some(parent) = bundle_candidate.parent() {
        if parent.extension().and_then(|e| e.to_str()) == Some("app") {
            let ns = NSString::from_str(&parent.to_string_lossy());
            return NSURL::fileURLWithPath(&ns);
        }
        bundle_candidate = parent;
    }
    let ns = NSString::from_str(&exe.to_string_lossy());
    NSURL::fileURLWithPath(&ns)
}
