use std::cell::RefCell;

use anycu_core::PermissionKind;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBezelStyle, NSButton, NSCursor, NSDragOperation,
    NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent,
    NSFloatingWindowLevel, NSFont, NSImage, NSImageScaling, NSImageView, NSLineBreakMode, NSPanel,
    NSPasteboardWriting, NSScreen, NSTextAlignment, NSTextField, NSWindowCollectionBehavior,
    NSWindowStyleMask, NSWorkspace,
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
                .map(|i| i as *const NSImage as *const AnyObject);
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

fn resolve_app_icon(mtm: MainThreadMarker, app_url: &NSURL) -> Retained<NSImage> {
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
}

impl DraggableAppIconView {
    fn new(mtm: MainThreadMarker, app_url: Retained<NSURL>, frame: NSRect) -> Retained<Self> {
        let icon = resolve_app_icon(mtm, &app_url);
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
        #[unsafe(method(requestPermission:))]
        fn request_permission(&self, _sender: Option<&AnyObject>) {
            let kind = *self.ivars().kind.borrow();
            match kind {
                PermissionKind::Accessibility => {
                    let _ = anycu_platform::macos::permissions::request_accessibility_permission();
                }
                PermissionKind::ScreenRecording => {
                    let _ = anycu_platform::macos::permissions::request_screen_recording_permission();
                }
                PermissionKind::ChromeRemoteDebugging => {
                    let _ = anycu_platform::macos::permissions::open_permission_settings(kind);
                }
            }
        }

        #[unsafe(method(resetAndRequest:))]
        fn reset_and_request(&self, _sender: Option<&AnyObject>) {
            let kind = *self.ivars().kind.borrow();
            if kind == PermissionKind::Accessibility {
                let _ = anycu_platform::macos::permissions::reset_own_accessibility_tcc();
                let _ = anycu_platform::macos::permissions::request_accessibility_permission();
            }
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            let kind = *self.ivars().kind.borrow();
            let _ = anycu_platform::macos::permissions::open_permission_settings(kind);
        }

        #[unsafe(method(revealApp:))]
        fn reveal_app(&self, _sender: Option<&AnyObject>) {
            let _ = anycu_platform::macos::permissions::reveal_current_app_in_finder();
        }
    }
);

const GUIDE_WIDTH: f64 = 380.0;
const GUIDE_HEIGHT: f64 = 412.0;
const GUIDE_PAD_X: f64 = 24.0;
const GUIDE_TEXT_W: f64 = GUIDE_WIDTH - GUIDE_PAD_X * 2.0;

/// Non-activating floating permission guidance panel for macOS.
/// On macOS 27.3+ (where System Settings removed drag-and-drop into Privacy lists),
/// it guides users through native system prompts (`AXIsProcessTrustedWithOptions` /
/// `CGRequestScreenCaptureAccess`) and manual `+` / Finder reveal flows.
pub struct MacOsPermissionGuide {
    panel: Retained<NSPanel>,
    title_label: Retained<NSTextField>,
    body_label: Retained<NSTextField>,
    tip_label: Retained<NSTextField>,
    request_btn: Retained<NSButton>,
    reset_btn: Retained<NSButton>,
    settings_btn: Retained<NSButton>,
    target: Retained<GuideButtonTarget>,
}

impl MacOsPermissionGuide {
    pub fn new(mtm: MainThreadMarker) -> Self {
        let width = GUIDE_WIDTH;
        let height = GUIDE_HEIGHT;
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
        panel.setTitle(&NSString::from_str("权限授权引导"));

        let target_obj = GuideButtonTarget::alloc(mtm).set_ivars(GuideTargetIvars {
            kind: RefCell::new(PermissionKind::ScreenRecording),
        });
        let target: Retained<GuideButtonTarget> = unsafe { msg_send![super(target_obj), init] };

        let content = panel.contentView().expect("NSPanel contentView");

        let app_url = resolve_draggable_app_url();
        let icon_rect = NSRect::new(
            NSPoint::new((width - 60.0) / 2.0, height - 76.0),
            NSSize::new(60.0, 60.0),
        );
        if anycu_platform::macos::permissions::supports_granular_ax_permissions() {
            let icon = resolve_app_icon(mtm, &app_url);
            let icon_view = NSImageView::initWithFrame(NSImageView::alloc(mtm), icon_rect);
            icon_view.setImage(Some(&icon));
            icon_view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
            content.addSubview(&icon_view);
        } else {
            let icon_view = DraggableAppIconView::new(mtm, app_url, icon_rect);
            content.addSubview(&icon_view);
        }

        let title_label = make_label(
            mtm,
            "授权 anyCu 权限",
            14.0,
            true,
            NSTextAlignment::Center,
            NSRect::new(
                NSPoint::new(GUIDE_PAD_X, height - 108.0),
                NSSize::new(GUIDE_TEXT_W, 22.0),
            ),
        );
        content.addSubview(&title_label);

        let body_label = make_label(
            mtm,
            "",
            12.0,
            false,
            NSTextAlignment::Left,
            NSRect::new(NSPoint::new(GUIDE_PAD_X, 176.0), NSSize::new(GUIDE_TEXT_W, 114.0)),
        );
        content.addSubview(&body_label);

        let tip_label = make_label(
            mtm,
            "",
            11.0,
            false,
            NSTextAlignment::Left,
            NSRect::new(NSPoint::new(GUIDE_PAD_X, 128.0), NSSize::new(GUIDE_TEXT_W, 42.0)),
        );
        content.addSubview(&tip_label);

        let btn_w = 300.0;
        let btn_x = (width - btn_w) / 2.0;

        let request_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("发起系统授权（申请全部 App）"),
                Some(&target),
                Some(sel!(requestPermission:)),
                mtm,
            )
        };
        request_btn.setBezelStyle(NSBezelStyle::Push);
        request_btn.setFrame(NSRect::new(
            NSPoint::new(btn_x, 88.0),
            NSSize::new(btn_w, 28.0),
        ));
        content.addSubview(&request_btn);

        let reset_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("重置旧记录并重弹"),
                Some(&target),
                Some(sel!(resetAndRequest:)),
                mtm,
            )
        };
        reset_btn.setBezelStyle(NSBezelStyle::Push);
        reset_btn.setFrame(NSRect::new(
            NSPoint::new(btn_x, 52.0),
            NSSize::new(145.0, 28.0),
        ));
        content.addSubview(&reset_btn);

        let settings_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("打开系统设置…"),
                Some(&target),
                Some(sel!(openSettings:)),
                mtm,
            )
        };
        settings_btn.setBezelStyle(NSBezelStyle::Push);
        settings_btn.setFrame(NSRect::new(
            NSPoint::new(btn_x + 155.0, 52.0),
            NSSize::new(145.0, 28.0),
        ));
        content.addSubview(&settings_btn);

        let reveal_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("在访达中定位 /Applications/anyCu.app"),
                Some(&target),
                Some(sel!(revealApp:)),
                mtm,
            )
        };
        reveal_btn.setBezelStyle(NSBezelStyle::Push);
        reveal_btn.setFrame(NSRect::new(
            NSPoint::new(btn_x, 16.0),
            NSSize::new(btn_w, 28.0),
        ));
        content.addSubview(&reveal_btn);

        Self {
            panel,
            title_label,
            body_label,
            tip_label,
            request_btn,
            reset_btn,
            settings_btn,
            target,
        }
    }

    pub fn present(&self, kind: PermissionKind) {
        *self.target.ivars().kind.borrow_mut() = kind;
        let granular = anycu_platform::macos::permissions::supports_granular_ax_permissions();
        let (win_title, heading, body, tip) = if granular {
            match kind {
                PermissionKind::Accessibility => (
                    "系统与 App 保护覆盖 / 辅助功能",
                    "授权 anyCu 控制整台 Mac 和所有 App",
                    "1. 点下方「发起系统授权」，在系统弹窗中允许「控制整台 Mac 和所有 App」。\n2. 若列表中已有 anyCu 且详情只显示「无项目」：不要点详情弹窗内的 +；请点下方「重置旧记录并重弹」，或先在外层列表选中 anyCu 点 − 移除，再点外层 + 添加 anyCu.app 并选择「覆盖系统保护 / 控制整台 Mac 和所有 App」。",
                    "提示：macOS 27.3+ 已禁用拖拽授权；详情弹窗内的 + 仅限逐个添加单个 App，无法开启全局控制。",
                ),
                PermissionKind::ScreenRecording => (
                    "录屏与系统录音权限",
                    "授权 anyCu 录屏与系统录音",
                    "macOS 27.3+ 已移除拖拽授权。请点下方「发起系统授权」，或在「系统设置 -> 隐私与安全性 -> 录屏与系统录音」中点击 + 选择 /Applications/anyCu.app。",
                    "开启权限后，若系统要求重新打开 anyCu，请按提示重启。",
                ),
                PermissionKind::ChromeRemoteDebugging => (
                    "完全磁盘访问权限（Chrome 原生调试）",
                    "授权 anyCu 完全磁盘访问",
                    "macOS 27.3+ 已移除拖拽授权。请打开「系统设置 -> 隐私与安全性 -> 完全磁盘访问权限」，点击列表下方 +，选择 /Applications/anyCu.app（勿选终端命令行），授权后重启 anyCu。",
                    "提示：也可改用「免弹窗启动」或写入 ~/.anycu/chrome-devtools-ws。",
                ),
            }
        } else {
            match kind {
                PermissionKind::Accessibility => (
                    "辅助功能权限",
                    "授权 anyCu 辅助功能",
                    "请点下方「发起系统授权」，或将图标拖入「辅助功能」列表 / 点击列表下方 + 添加 anyCu。",
                    "如果 anyCu 已开启但仍提示授权，请用 − 移除旧条目，再添加当前 anyCu。",
                ),
                PermissionKind::ScreenRecording => (
                    "录屏与系统录音权限",
                    "授权 anyCu 录屏与系统录音",
                    "请点下方「发起系统授权」，或将图标拖入「录屏与系统录音」列表 / 点击列表下方 + 添加 anyCu。",
                    "开启权限后，若系统要求重新打开 anyCu，请按提示操作。",
                ),
                PermissionKind::ChromeRemoteDebugging => (
                    "Chrome 原生调试（完全磁盘访问）",
                    "授权 anyCu 完全磁盘访问",
                    "请将蓝色 anyCu.app 图标拖入「完全磁盘访问权限」或点击列表下方 + 选择 /Applications/anyCu.app（勿选黑色终端 anycu），授权后重启生效。",
                    "提示：也可改用「免弹窗启动」或写入 ~/.anycu/chrome-devtools-ws。",
                ),
            }
        };
        self.panel.setTitle(&NSString::from_str(win_title));
        self.title_label.setStringValue(&NSString::from_str(heading));
        self.body_label.setStringValue(&NSString::from_str(body));
        self.tip_label.setStringValue(&NSString::from_str(tip));
        self.title_label.setPreferredMaxLayoutWidth(GUIDE_TEXT_W);
        self.body_label.setPreferredMaxLayoutWidth(GUIDE_TEXT_W);
        self.tip_label.setPreferredMaxLayoutWidth(GUIDE_TEXT_W);

        self.request_btn
            .setHidden(kind == PermissionKind::ChromeRemoteDebugging);
        let show_reset = kind == PermissionKind::Accessibility;
        self.reset_btn.setHidden(!show_reset);
        let btn_w = 300.0;
        let btn_x = (GUIDE_WIDTH - btn_w) / 2.0;
        if show_reset {
            self.settings_btn.setFrame(NSRect::new(
                NSPoint::new(btn_x + 155.0, 52.0),
                NSSize::new(145.0, 28.0),
            ));
        } else {
            self.settings_btn.setFrame(NSRect::new(
                NSPoint::new(btn_x, 52.0),
                NSSize::new(btn_w, 28.0),
            ));
        }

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
    align: NSTextAlignment,
    frame: NSRect,
) -> Retained<NSTextField> {
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    label.setTranslatesAutoresizingMaskIntoConstraints(true);
    label.setAlignment(align);
    label.setEditable(false);
    label.setSelectable(false);
    label.setUsesSingleLineMode(false);
    label.setMaximumNumberOfLines(0);
    label.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
    label.setPreferredMaxLayoutWidth(frame.size.width);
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
    let target = anycu_platform::macos::permissions::resolve_app_bundle_path();
    let ns = NSString::from_str(&target.to_string_lossy());
    NSURL::fileURLWithPath(&ns)
}
