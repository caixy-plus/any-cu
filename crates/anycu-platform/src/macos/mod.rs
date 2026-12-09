pub mod apps;
pub mod ax;
pub mod burst_stream;
pub mod capture;
pub mod clipboard;
pub mod input;
pub mod ocr;
pub mod permissions;

use std::path::PathBuf;
use std::time::Instant;

use anycu_core::{
    ActionErrorCode, ActionReceipt, ActionRequest, AppInfo, ChannelKind, GridSignature,
    ObservationMode, PasteFormat, PermissionKind, Rect, SystemPermissionsReport, TargetId,
    TargetLocator, UiNode, UiTree, WindowInfo, compute_grid_signature, patch_signature_8x8,
};
use async_trait::async_trait;
use objc2_app_kit::NSRunningApplication;
use screencapturekit::prelude::*;

use crate::{
    DesktopBackend, DesktopObserveData, DesktopObserveOptions, DesktopPreviewFrame, PlatformError,
};

pub struct MacOsBackend;

impl Default for MacOsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsBackend {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl DesktopBackend for MacOsBackend {
    async fn list_apps(&self, running_only: bool) -> Result<Vec<AppInfo>, PlatformError> {
        tokio::task::spawn_blocking(move || apps::list_apps(running_only))
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn list_windows(&self, app_id: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
        let filter = app_id.map(ToString::to_string);
        tokio::task::spawn_blocking(move || apps::list_windows(filter.as_deref()))
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn launch_app_background(&self, app_id: &str) -> Result<(), PlatformError> {
        let id = app_id.to_string();
        tokio::task::spawn_blocking(move || apps::launch_app_background(&id))
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn observe_window(
        &self,
        pid: u32,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
    ) -> Result<DesktopObserveData, PlatformError> {
        self.observe_window_with_options(
            pid,
            window_id,
            mode,
            crop,
            include_raw_rgba,
            DesktopObserveOptions::default(),
        )
        .await
    }

    async fn observe_window_with_options(
        &self,
        pid: u32,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
        options: DesktopObserveOptions,
    ) -> Result<DesktopObserveData, PlatformError> {
        tokio::task::spawn_blocking(move || {
            let locked = capture::is_screen_locked();
            let mut tree = if matches!(mode, ObservationMode::Tree | ObservationMode::Full) {
                Some(ax::observe_ax_tree(pid, window_id)?)
            } else {
                None
            };

            let want_auto_ocr = !locked
                && tree.is_some()
                && match (mode, options.include_ocr) {
                    (ObservationMode::Tree, Some(true)) => true,
                    (ObservationMode::Full, Some(false)) => false,
                    (ObservationMode::Full, _) => true,
                    _ => false,
                };
            let need_rgba = include_raw_rgba || want_auto_ocr;

            let (image_bytes, image_mime, mut rgba_bytes, mut width, mut height, final_locked) =
                match mode {
                    ObservationMode::Tree => {
                        let ocr_frame = if want_auto_ocr {
                            capture::capture_rgba_with_overlays(window_id, 1280).ok()
                        } else {
                            None
                        };
                        if let Some((arc_rgba, w, h)) = ocr_frame {
                            (
                                None,
                                None,
                                Some(
                                    std::sync::Arc::try_unwrap(arc_rgba)
                                        .unwrap_or_else(|shared| (*shared).clone()),
                                ),
                                w,
                                h,
                                locked,
                            )
                        } else {
                            (None, None, None, 0, 0, locked)
                        }
                    }
                    ObservationMode::Full => {
                        if locked {
                            (None, None, None, 0, 0, true)
                        } else {
                            match capture::capture_window_with_options(
                                window_id,
                                crop,
                                need_rgba,
                                options.fast_jpeg,
                            ) {
                                Ok(cap) => (
                                    Some(cap.image_bytes),
                                    Some(cap.image_mime.to_string()),
                                    cap.rgba_bytes,
                                    cap.width,
                                    cap.height,
                                    false,
                                ),
                                Err(PlatformError::ScreenLocked) => (None, None, None, 0, 0, true),
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    ObservationMode::Image => {
                        let cap = capture::capture_window_with_options(
                            window_id,
                            crop,
                            include_raw_rgba,
                            options.fast_jpeg,
                        )?;
                        (
                            Some(cap.image_bytes),
                            Some(cap.image_mime.to_string()),
                            cap.rgba_bytes,
                            cap.width,
                            cap.height,
                            locked,
                        )
                    }
                };

            if want_auto_ocr
                && !final_locked
                && let (Some(t), Some(rgba)) = (tree.as_mut(), rgba_bytes.as_deref())
                && width > 0
                && height > 0
            {
                let force_ocr = options.include_ocr == Some(true);
                let ax_rich_count = count_named_content_nodes(&t.roots, 0);
                if force_ocr || ax_rich_count < 6 {
                    let ocr_bounds = ocr_screen_bounds(window_id, crop, width, height);
                    if let Ok(ocr_nodes) = ocr::recognize_window_text_nodes(rgba, width, height, ocr_bounds)
                        && !ocr_nodes.is_empty()
                    {
                        append_ocr_group(t, ocr_nodes);
                    }
                }
            }

            if !include_raw_rgba {
                rgba_bytes = None;
                if matches!(mode, ObservationMode::Tree) {
                    width = 0;
                    height = 0;
                }
            }

            Ok(DesktopObserveData {
                tree,
                png_bytes: image_bytes,
                image_mime,
                rgba_bytes,
                width,
                height,
                screen_locked: final_locked,
                window_minimized: false,
            })
        })
        .await
        .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn capture_window_preview(
        &self,
        _pid: u32,
        window_id: u64,
        max_width: u32,
    ) -> Result<DesktopPreviewFrame, PlatformError> {
        tokio::task::spawn_blocking(move || capture::capture_window_preview_rgba(window_id, max_width))
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn execute_action(
        &self,
        req: &ActionRequest,
        resolved_backend_key: Option<&str>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        let start = Instant::now();
        let req_clone = req.clone();
        let key_owned = resolved_backend_key.map(ToString::to_string);

        let res = tokio::task::spawn_blocking(move || {
            execute_sync(&req_clone, key_owned.as_deref(), resolved_rect)
        })
        .await;

        let elapsed = start.elapsed().as_millis() as u64;
        match res {
            Ok(Ok((channel, note))) => {
                let mut r = ActionReceipt::success(channel, elapsed, true);
                r.delivery_note = note;
                r
            }
            Ok(Err(PlatformError::PermissionRequired(kind))) => {
                let mut r = ActionReceipt::failure(
                    ChannelKind::Ax,
                    elapsed,
                    ActionErrorCode::PermissionRequired,
                    format!("缺少系统权限：{}", kind.display_name()),
                );
                r.missing_permission = Some(kind);
                r
            }
            Ok(Err(PlatformError::BackgroundDeliveryUnsupported(msg))) => {
                let mut r = ActionReceipt::failure(
                    ChannelKind::BgMsg,
                    elapsed,
                    ActionErrorCode::BackgroundDeliveryUnsupported,
                    msg,
                );
                r.suggested_action = Some("launch_in_isolated_workspace".into());
                r
            }
            Ok(Err(PlatformError::ScreenLocked)) => ActionReceipt::failure(
                ChannelKind::BgMsg,
                elapsed,
                ActionErrorCode::ScreenLocked,
                "屏幕处于锁屏态：纯坐标/键盘投递不可用，请改用 AX ref_id、Stealth CDP 浏览器、隔离工作台或 await anycu.waitUntilUnlocked()",
            ),
            Ok(Err(PlatformError::SecureInputActive(sec_pid))) => ActionReceipt::failure(
                ChannelKind::BgMsg,
                elapsed,
                ActionErrorCode::SecureInputActive,
                format!("检测到安全输入模式/密码框占用 (pid {sec_pid})，后台键盘事件已被系统阻断"),
            ),
            Ok(Err(PlatformError::NotFound(msg))) => ActionReceipt::failure(
                ChannelKind::Ax,
                elapsed,
                ActionErrorCode::TargetNotFound,
                msg,
            ),
            Ok(Err(e)) => ActionReceipt::failure(
                ChannelKind::Ax,
                elapsed,
                ActionErrorCode::InternalError,
                e.to_string(),
            ),
            Err(e) => ActionReceipt::failure(
                ChannelKind::Ax,
                elapsed,
                ActionErrorCode::InternalError,
                e.to_string(),
            ),
        }
    }

    fn check_permissions(&self) -> SystemPermissionsReport {
        permissions::check_permissions()
    }

    async fn probe_permission_live(&self, kind: PermissionKind) -> (bool, String) {
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            match kind {
                PermissionKind::Accessibility => {
                    if !permissions::has_accessibility_permission() {
                        return (
                            false,
                            "实测未通过：AXIsProcessTrusted() 返回 false".into(),
                        );
                    }
                    match ax::probe_ax_live() {
                        Ok((app_name, win_count)) => {
                            let ms = started.elapsed().as_millis();
                            let host = permissions::detect_responsible_host_app()
                                .map(|h| format!("，TCC 继承自 {h}"))
                                .unwrap_or_default();
                            (
                                true,
                                format!(
                                    "实测通过（{ms}ms）：成功读取「{app_name}」AX 窗口列表（{win_count} 个）{host}"
                                ),
                            )
                        }
                        Err(e) => (false, format!("预检通过但 AX 实测失败：{e}")),
                    }
                }
                PermissionKind::ScreenRecording => {
                    if !permissions::has_screen_recording_permission() {
                        return (
                            false,
                            "实测未通过：CGPreflightScreenCaptureAccess() 返回 false（未弹出系统授权框）".into(),
                        );
                    }
                    match SCShareableContent::get() {
                        Ok(content) => {
                            let count = content.windows().len();
                            let ms = started.elapsed().as_millis();
                            let host = permissions::detect_responsible_host_app()
                                .map(|h| format!("，TCC 继承自 {h}"))
                                .unwrap_or_default();
                            (
                                true,
                                format!(
                                    "实测通过（{ms}ms）：SCShareableContent 成功枚举 {count} 个窗口{host}"
                                ),
                            )
                        }
                        Err(e) => (
                            false,
                            format!("CGPreflight 返回 true 但 SCShareableContent 实测失败：{e}"),
                        ),
                    }
                }
                PermissionKind::ChromeRemoteDebugging => {
                    (false, "请在 Engine 层探测 Chrome 调试端口".into())
                }
            }
        })
        .await
        .unwrap_or_else(|e| (false, format!("实测任务异常：{e}")))
    }

    fn open_permission_settings(&self, kind: PermissionKind) -> Result<(), PlatformError> {
        permissions::open_permission_settings(kind)
    }

    fn request_system_permission(&self, kind: PermissionKind) -> bool {
        match kind {
            PermissionKind::Accessibility => permissions::request_accessibility_permission(),
            PermissionKind::ScreenRecording => permissions::request_screen_recording_permission(),
            PermissionKind::ChromeRemoteDebugging => false,
        }
    }

    fn is_system_settings_active(&self) -> bool {
        permissions::is_system_settings_active()
    }

    fn is_screen_locked(&self) -> bool {
        capture::is_screen_locked()
    }

    fn window_bounds(&self, window_id: u64) -> Option<Rect> {
        apps::window_bounds_by_id(window_id)
    }

    async fn sample_window_luma_signature(&self, window_id: u64) -> Option<GridSignature> {
        tokio::task::spawn_blocking(move || {
            let (rgba, w, h) = capture::capture_burst_or_oneshot_rgba(window_id, 1280).ok()?;
            compute_grid_signature(rgba.as_slice(), w, h)
        })
        .await
        .ok()
        .flatten()
    }

    async fn sample_window_patch_8x8(
        &self,
        window_id: u64,
        center_norm: (f64, f64),
    ) -> Option<u64> {
        tokio::task::spawn_blocking(move || {
            let (rgba, w, h) = capture::capture_burst_or_oneshot_rgba(window_id, 1280).ok()?;
            Some(patch_signature_8x8(rgba.as_slice(), w, h, center_norm))
        })
        .await
        .ok()
        .flatten()
    }

    fn release_active_capture_sessions(&self) {
        burst_stream::global_burst_pool().stop_all();
    }
}

fn is_window_chrome_role(role: &str) -> bool {
    matches!(
        role,
        "AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton" | "AXToolbarButton"
    )
}

fn count_named_content_nodes(nodes: &[UiNode], depth: usize) -> usize {
    let mut total = 0usize;
    for node in nodes {
        if depth >= 1 && !is_window_chrome_role(&node.role) {
            let has_label = node
                .name
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || node
                    .value
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
            if has_label {
                total += 1;
            }
        }
        total += count_named_content_nodes(&node.children, depth + 1);
    }
    total
}

fn ocr_screen_bounds(window_id: u64, crop: Option<Rect>, width: u32, height: u32) -> Rect {
    let base = apps::window_bounds_by_id(window_id).unwrap_or(Rect {
        x: 0.0,
        y: 0.0,
        width: f64::from(width),
        height: f64::from(height),
    });
    match crop {
        Some(c) => {
            let cx = c.x.clamp(0.0, base.width.max(0.0));
            let cy = c.y.clamp(0.0, base.height.max(0.0));
            let max_w = (base.width - cx).max(1.0);
            let max_h = (base.height - cy).max(1.0);
            Rect {
                x: base.x + cx,
                y: base.y + cy,
                width: c.width.clamp(1.0, max_w),
                height: c.height.clamp(1.0, max_h),
            }
        }
        None => base,
    }
}

fn max_ref_num(nodes: &[UiNode]) -> u32 {
    let mut max_n = 0u32;
    for n in nodes {
        if let Some(rest) = n.ref_id.strip_prefix('e')
            && let Ok(num) = rest.parse::<u32>()
        {
            max_n = max_n.max(num);
        }
        max_n = max_n.max(max_ref_num(&n.children));
    }
    max_n
}

fn append_ocr_group(tree: &mut UiTree, mut ocr_nodes: Vec<UiNode>) {
    let mut next_id = max_ref_num(&tree.roots) + 1;
    let group_ref = format!("e{next_id}");
    next_id += 1;
    for node in &mut ocr_nodes {
        node.ref_id = format!("e{next_id}");
        next_id += 1;
    }
    let group = UiNode {
        ref_id: group_ref,
        role: "AXGroup".into(),
        name: Some("OCR_TEXT".into()),
        value: None,
        description: Some("Vision ANE local OCR overlay nodes".into()),
        url: None,
        identifier: Some("anycu.ocr".into()),
        placeholder: None,
        bounds: None,
        enabled: true,
        focused: false,
        checked: None,
        actions: Vec::new(),
        children: ocr_nodes,
        backend_key: Some("ocr".into()),
    };
    if let Some(root) = tree.roots.first_mut() {
        root.children.push(group);
    } else {
        tree.roots.push(group);
    }
}

fn non_loginwindow_secure_input_pid() -> Option<i32> {
    let pid = capture::secure_event_input_pid()?;
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        && let Some(bid) = app.bundleIdentifier()
        && bid.to_string().eq_ignore_ascii_case("com.apple.loginwindow")
    {
        return None;
    }
    Some(pid)
}

fn parse_paste_file_paths(raw: &str) -> Vec<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[')
        && let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed)
    {
        return list
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    raw.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn resolve_event_window(
    pid: u32,
    main_window_id: u64,
    main_bounds: Option<Rect>,
    pt: anycu_core::Point,
) -> (u64, Option<Rect>) {
    if let Some(ov) = apps::topmost_overlay_at_point(pid, main_window_id, pt) {
        (ov.window_id, Some(ov.bounds))
    } else {
        (main_window_id, main_bounds)
    }
}

fn resolve_locator_point(
    resolved_rect: Option<Rect>,
    locator: Option<&TargetLocator>,
) -> Option<anycu_core::Point> {
    match (resolved_rect, locator) {
        (Some(r), _) => Some(r.center()),
        (None, Some(TargetLocator::Coords { x, y, .. })) => Some(anycu_core::Point { x: *x, y: *y }),
        _ => None,
    }
}

fn execute_sync(
    req: &ActionRequest,
    backend_key: Option<&str>,
    resolved_rect: Option<Rect>,
) -> Result<(ChannelKind, Option<String>), PlatformError> {
    let locked = capture::is_screen_locked();
    if let Some(TargetId::DesktopWindow { window_id, .. }) = match req {
        ActionRequest::Click { target, .. }
        | ActionRequest::TypeText { target, .. }
        | ActionRequest::SetValue { target, .. }
        | ActionRequest::Paste { target, .. }
        | ActionRequest::PressKey { target, .. }
        | ActionRequest::Scroll { target, .. }
        | ActionRequest::Drag { target, .. }
        | ActionRequest::Select { target, .. } => Some(target),
        _ => None,
    } {
        burst_stream::global_burst_pool().touch_lease(*window_id);
    }

    match req {
        ActionRequest::Click {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            locator,
            button,
            count,
            hold_ms,
            channel_pref,
        } => {
            let is_ocr_node = backend_key == Some("ocr");
            let is_explicit_coords = matches!(locator, TargetLocator::Coords { .. });
            let force_bg_msg = matches!(
                channel_pref,
                anycu_core::ActionChannelPreference::BgMsg
                    | anycu_core::ActionChannelPreference::Skylight
            );

            if !force_bg_msg
                && !is_ocr_node
                && *button == anycu_core::MouseButton::Left
                && *count == 1
                && let Some(path) = backend_key
                && ax::perform_ax_press_by_path(*pid, path).is_ok()
            {
                return Ok((ChannelKind::Ax, Some("delivered via AXPress".into())));
            }

            let Some(pt) = resolve_locator_point(resolved_rect, Some(locator)) else {
                return Err(PlatformError::NotFound(
                    "no bounds or coordinates for desktop click".into(),
                ));
            };

            // Explicit coordinate clicks bypass AX hit-test when unlocked so Qt/CEF apps (e.g. WPS)
            // receive real mouse down/up events rather than silent no-op AXPress responses.
            if !force_bg_msg
                && ((!is_explicit_coords && !is_ocr_node) || locked)
                && *button == anycu_core::MouseButton::Left
                && *count == 1
                && ax::perform_ax_hit_test_press(*pid, pt.x, pt.y).is_ok()
            {
                return Ok((ChannelKind::Ax, Some("delivered via AX hit-test AXPress".into())));
            }

            if locked {
                return Err(PlatformError::ScreenLocked);
            }

            let main_bounds = apps::window_bounds_by_id(*window_id);
            let (ev_wid, ev_bounds) = resolve_event_window(*pid, *window_id, main_bounds, pt);
            input::post_mouse_click_to_pid(
                *pid,
                ev_wid,
                ev_bounds,
                pt,
                *button,
                *count,
                *hold_ms,
            )?;
            Ok((
                ChannelKind::BgMsg,
                Some("delivered via CGEventPostToPid (cursor-safe)".into()),
            ))
        }
        ActionRequest::SetValue {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            locator,
            value,
            autosubmit,
        } => {
            let ax_path = backend_key.filter(|k| *k != "ocr");
            let pt = resolve_locator_point(resolved_rect, Some(locator));
            let mut note = match (ax_path, pt) {
                (Some(path), fallback_pt) => match ax::perform_ax_set_value_by_path(*pid, path, value) {
                    Ok(()) => "delivered via AXSetValue".to_string(),
                    Err(err) => {
                        if let Some(p) = fallback_pt
                            && ax::perform_ax_hit_test_write_text(*pid, p.x, p.y, value, false).is_ok()
                        {
                            "delivered via AX hit-test AXSetValue".to_string()
                        } else {
                            return Err(err);
                        }
                    }
                },
                (None, Some(p)) => {
                    ax::perform_ax_hit_test_write_text(*pid, p.x, p.y, value, false)?;
                    "delivered via AX hit-test AXSetValue".to_string()
                }
                (None, None) => {
                    return Err(PlatformError::NotFound(
                        "set_value requires an observed AX ref or grounded coordinates".into(),
                    ));
                }
            };
            if *autosubmit {
                if locked {
                    note = format!("{note} (autosubmit key skipped while screen locked)");
                } else {
                    input::post_key_sequence_to_pid(*pid, *window_id, "return")?;
                }
            }
            Ok((ChannelKind::Ax, Some(note)))
        }
        ActionRequest::Select {
            target: TargetId::DesktopWindow { pid, .. },
            value,
            ..
        } => {
            let path = backend_key.ok_or_else(|| {
                PlatformError::NotFound("select requires an observed AX ref".into())
            })?;
            ax::perform_ax_select_by_path(*pid, path, value)?;
            Ok((ChannelKind::Ax, Some("selected via AX".into())))
        }
        ActionRequest::Drag {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            from,
            to,
            steps,
            ..
        } => {
            if locked {
                return Err(PlatformError::ScreenLocked);
            }
            let main_bounds = apps::window_bounds_by_id(*window_id);
            let (ev_wid, ev_bounds) = resolve_event_window(*pid, *window_id, main_bounds, *from);
            input::post_mouse_drag_to_pid(*pid, ev_wid, ev_bounds, *from, *to, *steps)?;
            Ok((
                ChannelKind::BgMsg,
                Some("drag delivered via CGEventPostToPid (cursor-safe)".into()),
            ))
        }
        ActionRequest::TypeText {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            locator,
            text,
            clear,
            submit,
        } => {
            let secure_pid = if !locked {
                non_loginwindow_secure_input_pid()
            } else {
                None
            };
            let append = !*clear;
            let prefer_ax = *clear || locked || secure_pid.is_some() || !text.is_ascii();
            if prefer_ax {
                let ax_note = if let Some(path) = backend_key.filter(|k| *k != "ocr")
                    && ax::perform_ax_write_text_by_path(*pid, path, text, append).is_ok()
                {
                    Some("delivered via AXSetValue")
                } else if let Some(pt) = resolve_locator_point(resolved_rect, locator.as_ref())
                    && ax::perform_ax_hit_test_write_text(*pid, pt.x, pt.y, text, append).is_ok()
                {
                    Some("delivered via AX hit-test AXSetValue")
                } else {
                    None
                };
                if let Some(note) = ax_note {
                    if *submit && !locked && secure_pid.is_none() {
                        input::post_key_sequence_to_pid(*pid, *window_id, "return")?;
                    }
                    return Ok((ChannelKind::Ax, Some(note.into())));
                }
            }
            if locked {
                return Err(PlatformError::ScreenLocked);
            }
            if let Some(spid) = secure_pid {
                return Err(PlatformError::SecureInputActive(spid));
            }
            let main_bounds = apps::window_bounds_by_id(*window_id);
            let pt = resolve_locator_point(resolved_rect, locator.as_ref());
            let (ev_wid, ev_bounds) = pt
                .map(|p| resolve_event_window(*pid, *window_id, main_bounds, p))
                .unwrap_or((*window_id, main_bounds));
            if let Some(p) = pt {
                input::post_mouse_click_to_pid(
                    *pid,
                    ev_wid,
                    ev_bounds,
                    p,
                    anycu_core::MouseButton::Left,
                    1,
                    35,
                )?;
                std::thread::sleep(std::time::Duration::from_millis(45));
            }
            if *clear {
                input::post_key_sequence_to_pid(*pid, ev_wid, "cmd+a backspace")?;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            input::post_unicode_text_to_pid(*pid, ev_wid, text)?;
            if *submit {
                input::post_key_sequence_to_pid(*pid, ev_wid, "return")?;
            }
            Ok((ChannelKind::BgMsg, Some("delivered via CGEventPostToPid".into())))
        }
        ActionRequest::Paste {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            locator,
            text,
            format,
        } => {
            if locked {
                return Err(PlatformError::ScreenLocked);
            }
            if let Some(spid) = non_loginwindow_secure_input_pid() {
                return Err(PlatformError::SecureInputActive(spid));
            }
            let main_bounds = apps::window_bounds_by_id(*window_id);
            let pt = resolve_locator_point(resolved_rect, locator.as_ref());
            let (ev_wid, ev_bounds) = pt
                .map(|p| resolve_event_window(*pid, *window_id, main_bounds, p))
                .unwrap_or((*window_id, main_bounds));
            if let Some(p) = pt {
                input::post_mouse_click_to_pid(
                    *pid,
                    ev_wid,
                    ev_bounds,
                    p,
                    anycu_core::MouseButton::Left,
                    1,
                    35,
                )?;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let restored = if *format == PasteFormat::Files {
                let paths = parse_paste_file_paths(text);
                clipboard::clipboard_safe_paste_files_to_pid(*pid, ev_wid, &paths)?
            } else {
                clipboard::clipboard_safe_paste_to_pid(*pid, ev_wid, text)?
            };
            Ok((
                ChannelKind::BgMsg,
                Some(if restored {
                    "clipboard-guarded paste completed & restored".into()
                } else {
                    "paste completed (user updated clipboard during paste; kept user copy)".into()
                }),
            ))
        }
        ActionRequest::PressKey {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            keys,
        } => {
            if locked {
                return Err(PlatformError::ScreenLocked);
            }
            if let Some(spid) = non_loginwindow_secure_input_pid() {
                return Err(PlatformError::SecureInputActive(spid));
            }
            input::post_key_sequence_to_pid(*pid, *window_id, keys)?;
            Ok((ChannelKind::BgMsg, Some("delivered via CGEventPostToPid".into())))
        }
        ActionRequest::Scroll {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            page,
            dx,
            dy,
            ..
        } => {
            if locked {
                return Err(PlatformError::ScreenLocked);
            }
            let scroll_y = dy
                .map(|d| -d)
                .unwrap_or_else(|| page.unwrap_or(-1.0) * 400.0) as i32;
            let scroll_x = dx.map(|d| -d).unwrap_or(0.0) as i32;
            let main_bounds = apps::window_bounds_by_id(*window_id);
            let loc_pt = resolved_rect.or(main_bounds).map(|r| r.center());
            let (ev_wid, ev_bounds) = loc_pt
                .map(|pt| resolve_event_window(*pid, *window_id, main_bounds, pt))
                .unwrap_or((*window_id, main_bounds));
            let loc = loc_pt.map(|pt| (pt.x, pt.y));
            input::post_scroll_to_pid(*pid, ev_wid, ev_bounds, loc, scroll_x, scroll_y)?;
            Ok((ChannelKind::BgMsg, Some("scroll delivered via CGEventPostToPid".into())))
        }
        _ => Err(PlatformError::BackgroundDeliveryUnsupported(
            "action not supported for desktop target".into(),
        )),
    }
}
