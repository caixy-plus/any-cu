pub mod apps;
pub mod ax;
pub mod burst_stream;
pub mod capture;
pub mod clipboard;
pub mod input;
pub mod ocr;
pub mod permissions;
pub mod window_tuck;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anycu_core::{
    ActionErrorCode, ActionReceipt, ActionRequest, AppInfo, ChannelKind, GridSignature,
    ObservationMode, PasteFormat, PermissionKind, Rect, SystemPermissionsReport, TargetId,
    TargetLocator, UiNode, UiTree, WindowInfo, compute_grid_signature, diff_dirty_roi,
    patch_signature_8x8,
};
use async_trait::async_trait;
use objc2_app_kit::NSWorkspace;
use screencapturekit::prelude::*;

use crate::{
    DesktopBackend, DesktopObserveData, DesktopObserveOptions, DesktopObserveTimings,
    DesktopPreviewFrame, PlatformError,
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
            let mut window_minimized = apps::is_minimized(window_id);
            let want_ocr_from_mode = !locked
                && match (mode, options.include_ocr) {
                    (ObservationMode::Tree, Some(true)) => true,
                    (ObservationMode::Full, Some(false)) => false,
                    (ObservationMode::Full, _) => true,
                    _ => false,
                };
            let need_rgba = include_raw_rgba || want_ocr_from_mode;

            let mut ax_ms: Option<u64> = None;
            let mut capture_ms: Option<u64> = None;
            let mut ocr_ms: Option<u64> = None;
            let mut ocr_nodes_count: usize = 0;
            let mut ocr_cached = false;

            let (mut tree, image_bytes, image_mime, mut rgba_bytes, mut width, mut height, final_locked) =
                match mode {
                    ObservationMode::Tree => {
                        let t_ax = Instant::now();
                        let ax_tree = ax::observe_ax_tree(pid, window_id)?;
                        ax_ms = Some(t_ax.elapsed().as_millis() as u64);
                        let t_cap = Instant::now();
                        let ocr_frame = if want_ocr_from_mode {
                            capture::capture_rgba_with_overlays(window_id, 1280).ok()
                        } else {
                            None
                        };
                        if want_ocr_from_mode {
                            capture_ms = Some(t_cap.elapsed().as_millis() as u64);
                        }
                        if let Some((arc_rgba, w, h)) = ocr_frame {
                            (
                                Some(ax_tree),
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
                            (Some(ax_tree), None, None, None, 0, 0, locked)
                        }
                    }
                    ObservationMode::Full => {
                        if locked {
                            let t_ax = Instant::now();
                            let ax_tree = ax::observe_ax_tree(pid, window_id)?;
                            ax_ms = Some(t_ax.elapsed().as_millis() as u64);
                            (Some(ax_tree), None, None, None, 0, 0, true)
                        } else {
                            let (ax_res, cap_res) = std::thread::scope(|s| {
                                let ax_handle = s.spawn(|| {
                                    let t = Instant::now();
                                    let res = ax::observe_ax_tree(pid, window_id);
                                    (res, t.elapsed().as_millis() as u64)
                                });
                                let cap_handle = s.spawn(|| {
                                    let t = Instant::now();
                                    let res = capture::capture_window_with_options(
                                        window_id,
                                        crop,
                                        need_rgba,
                                        options.fast_jpeg,
                                    );
                                    (res, t.elapsed().as_millis() as u64)
                                });
                                (
                                    ax_handle.join().unwrap_or_else(|_| {
                                        (Err(PlatformError::Internal("AX observe thread panicked".into())), 0)
                                    }),
                                    cap_handle.join().unwrap_or_else(|_| {
                                        (Err(PlatformError::Internal("capture thread panicked".into())), 0)
                                    }),
                                )
                            });
                            ax_ms = Some(ax_res.1);
                            capture_ms = Some(cap_res.1);
                            let ax_tree = ax_res.0?;
                            match cap_res.0 {
                                Ok(cap) => (
                                    Some(ax_tree),
                                    Some(cap.image_bytes),
                                    Some(cap.image_mime.to_string()),
                                    cap.rgba_bytes,
                                    cap.width,
                                    cap.height,
                                    false,
                                ),
                                Err(PlatformError::ScreenLocked) => {
                                    (Some(ax_tree), None, None, None, 0, 0, true)
                                }
                                Err(PlatformError::WindowMinimized) => {
                                    window_minimized = true;
                                    (Some(ax_tree), None, None, None, 0, 0, false)
                                }
                                Err(PlatformError::NotFound(_))
                                    if !ax_tree.roots.is_empty()
                                        || apps::window_bounds_by_id(window_id).is_some() =>
                                {
                                    window_minimized = apps::is_minimized(window_id);
                                    (Some(ax_tree), None, None, None, 0, 0, false)
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    ObservationMode::Image => {
                        let t_cap = Instant::now();
                        let cap = capture::capture_window_with_options(
                            window_id,
                            crop,
                            include_raw_rgba,
                            options.fast_jpeg,
                        )?;
                        capture_ms = Some(t_cap.elapsed().as_millis() as u64);
                        (
                            None,
                            Some(cap.image_bytes),
                            Some(cap.image_mime.to_string()),
                            cap.rgba_bytes,
                            cap.width,
                            cap.height,
                            locked,
                        )
                    }
                };

            let want_auto_ocr = want_ocr_from_mode && tree.is_some();
            if want_auto_ocr
                && !final_locked
                && let (Some(t), Some(rgba)) = (tree.as_mut(), rgba_bytes.as_deref())
                && width > 0
                && height > 0
            {
                let force_ocr = options.include_ocr == Some(true);
                let ax_rich_count = count_named_content_nodes(&t.roots, 0);
                let window_bounds = apps::window_bounds_by_id(window_id);
                let main_lacks_ax =
                    window_bounds.is_some_and(|wb| main_canvas_lacks_ax_coverage(t, wb));
                if force_ocr || ax_rich_count < 6 || main_lacks_ax {
                    let t_ocr = Instant::now();
                    let ocr_bounds = ocr_screen_bounds(window_id, crop, width, height);
                    let cache_key = OcrFrameCache::make_key(window_id, ocr_bounds);
                    let curr_sig = compute_grid_signature(rgba, width, height);
                    let cached_nodes = curr_sig.as_ref().and_then(|sig| {
                        global_ocr_cache()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .lookup(cache_key, sig)
                    });
                    if let Some(ocr_nodes) = cached_nodes {
                        ocr_cached = true;
                        ocr_nodes_count = ocr_nodes.len();
                        ocr_ms = Some(t_ocr.elapsed().as_millis() as u64);
                        if !ocr_nodes.is_empty() {
                            append_ocr_group(t, ocr_nodes);
                        }
                    } else if let Ok(ocr_nodes) =
                        ocr::recognize_window_text_nodes(rgba, width, height, ocr_bounds)
                    {
                        ocr_nodes_count = ocr_nodes.len();
                        ocr_ms = Some(t_ocr.elapsed().as_millis() as u64);
                        if let Some(sig) = curr_sig {
                            global_ocr_cache()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(cache_key, sig, ocr_nodes.clone());
                        }
                        if !ocr_nodes.is_empty() {
                            append_ocr_group(t, ocr_nodes);
                        }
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
                capture: None,
                tree,
                png_bytes: image_bytes,
                image_mime,
                rgba_bytes,
                width,
                height,
                screen_locked: final_locked,
                window_minimized,
                timings: Some(DesktopObserveTimings {
                    ax_ms,
                    capture_ms,
                    ocr_ms,
                    ocr_nodes: ocr_nodes_count,
                    ocr_cached,
                }),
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

    async fn read_toggle(&self, pid: u32, window_id: u64, path: &str) -> Option<UiNode> {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || ax::read_toggle(pid, window_id, &path))
            .await
            .ok()?
    }

    async fn deliver_toggle(
        &self,
        request: &ActionRequest,
        node: &UiNode,
        is_fallback: bool,
    ) -> ActionReceipt {
        let ActionRequest::Click {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            channel_pref,
            hold_ms,
            ..
        } = request
        else {
            return ActionReceipt::failure(
                ChannelKind::Ax,
                0,
                ActionErrorCode::TargetNotFound,
                "expected desktop toggle",
            );
        };
        let (pid, window_id, hold_ms, channel_pref) = (*pid, *window_id, *hold_ms, *channel_pref);
        let pixel = matches!(
            channel_pref,
            anycu_core::ActionChannelPreference::BgMsg
                | anycu_core::ActionChannelPreference::Skylight
        );
        let channel = if pixel {
            ChannelKind::BgMsg
        } else {
            ChannelKind::Ax
        };
        let node = node.clone();
        let started = Instant::now();
        let result = tokio::task::spawn_blocking(move || {
            ax::deliver_toggle(pid, window_id, &node, channel_pref, hold_ms, is_fallback)
        })
        .await;
        let elapsed = started.elapsed().as_millis() as u64;
        match result {
            Ok(Ok(actual)) => ActionReceipt::success(actual, elapsed, false),
            Ok(Err(e)) => {
                let code = match e {
                    PlatformError::NotFound(_) => ActionErrorCode::TargetNotFound,
                    PlatformError::ScreenLocked => ActionErrorCode::ScreenLocked,
                    PlatformError::PermissionRequired(_) => ActionErrorCode::PermissionRequired,
                    PlatformError::BackgroundDeliveryUnsupported(_) => {
                        ActionErrorCode::BackgroundDeliveryUnsupported
                    }
                    _ => ActionErrorCode::InternalError,
                };
                let mut receipt = ActionReceipt::failure(channel, elapsed, code, e.to_string());
                if let PlatformError::PermissionRequired(kind) = e {
                    receipt.missing_permission = Some(kind);
                }
                receipt
            }
            Err(e) => ActionReceipt::failure(
                channel,
                elapsed,
                ActionErrorCode::InternalError,
                e.to_string(),
            ),
        }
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
                let mut r = ActionReceipt::success(
                    channel,
                    elapsed,
                    match req {
                        ActionRequest::TypeText { .. } | ActionRequest::SetValue { .. } => {
                            channel == ChannelKind::Ax
                        }
                        ActionRequest::Click { .. } | ActionRequest::Paste { .. } => false,
                        _ => true,
                    },
                );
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
            Ok(Err(err @ PlatformError::TextDeliveryUnknown)) => {
                let mut receipt = ActionReceipt::failure(
                    ChannelKind::Ax,
                    elapsed,
                    ActionErrorCode::BackgroundDeliveryUnsupported,
                    err.to_string(),
                );
                receipt.data = Some(serde_json::json!({
                    "delivery_unknown": true,
                    "value_verified": false,
                    "submitted": false,
                }));
                receipt.suggested_action = Some("re_observe".into());
                receipt
            }
            Ok(Err(PlatformError::ObservationChanged(msg))) => incomplete_ax_write(
                elapsed,
                ActionErrorCode::BackgroundDeliveryUnsupported,
                msg,
                false,
            ),
            Ok(Err(PlatformError::TextNotSubmitted(cause))) => {
                let code = match *cause {
                    PlatformError::SecureInputActive(_) => ActionErrorCode::SecureInputActive,
                    PlatformError::ScreenLocked => ActionErrorCode::ScreenLocked,
                    _ => ActionErrorCode::BackgroundDeliveryUnsupported,
                };
                incomplete_ax_write(
                    elapsed,
                    code,
                    format!(
                        "AX value verified, Return not sent: {cause}; re-observe before retrying"
                    ),
                    true,
                )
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
                format!(
                    "安全输入仍开启 (pid {sec_pid})，已停止后台按键。退出受保护的输入框后请重新观察。"
                ),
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
                    let trust_state = permissions::accessibility_trust_state();
                    if trust_state == permissions::AccessibilityTrustState::NotTrusted {
                        return (
                            false,
                            "实测未通过：未获得「控制整台 Mac 和所有 App」或单个 App 授权（AXIsProcessTrustedWithOptions 返回 false）".into(),
                        );
                    }
                    match ax::probe_ax_live() {
                        Ok((app_name, win_count)) => {
                            let ms = started.elapsed().as_millis();
                            let scope = match trust_state {
                                permissions::AccessibilityTrustState::AllApplications => {
                                    "全局授权（控制整台 Mac 和所有 App）"
                                }
                                permissions::AccessibilityTrustState::ScopedAppsOnly => {
                                    "仅单 App 局部授权，未开启「控制整台 Mac 和所有 App」"
                                }
                                permissions::AccessibilityTrustState::NotTrusted => "",
                            };
                            let host = permissions::detect_responsible_host_app()
                                .map(|h| format!("，TCC 继承自 {h}"))
                                .unwrap_or_default();
                            (
                                true,
                                format!(
                                    "实测通过（{ms}ms）：成功读取「{app_name}」AX 窗口列表（{win_count} 个）· {scope}{host}"
                                ),
                            )
                        }
                        Err(PlatformError::PermissionRequired(_)) => (
                            false,
                            "预检返回已启用但目标 App 拒绝访问（kAXErrorAPIDisabled）：请点「请求授权」申请「控制整台 Mac 和所有 App」，或在系统设置中添加目标 App"
                                .into(),
                        ),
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

    fn matches_window_owner(&self, app_id: &str, pid: u32, window_id: u64) -> bool {
        apps::matches_window_owner(app_id, pid, window_id)
    }

    fn matches_window_identity(&self, app_id: &str, pid: u32, window_id: u64) -> bool {
        apps::matches_window_identity(app_id, pid, window_id)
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
        window_tuck::global_window_tucker().restore_all();
    }

    fn set_window_tuck_enabled(&self, enabled: bool) {
        window_tuck::global_window_tucker().set_enabled(enabled);
    }

    fn is_window_tuck_enabled(&self) -> bool {
        window_tuck::global_window_tucker().is_enabled()
    }

    fn tuck_desktop_window(&self, pid: u32, window_id: u64, app_id: &str) {
        window_tuck::global_window_tucker().ensure_tucked_or_touch(pid, window_id, app_id);
    }

    fn set_desktop_action_in_flight(&self, in_flight: bool) {
        window_tuck::global_window_tucker().set_action_in_flight(in_flight);
    }

    fn restore_tucked_windows(&self) -> usize {
        window_tuck::global_window_tucker().restore_all()
    }

    fn recover_tucked_windows_on_startup(&self) -> usize {
        window_tuck::global_window_tucker().recover_from_disk()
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

fn node_has_name_or_value(node: &UiNode) -> bool {
    node.name
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || node
            .value
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
}

/// Detects hybrid custom-rendered apps (e.g. WeChat 4.x / QQ / WPS) whose top bar / left sidebar
/// have enough AX controls (`ax_rich_count >= 6`) while the central main canvas lacks AX coverage.
pub(crate) fn main_canvas_lacks_ax_coverage(tree: &UiTree, window_bounds: Rect) -> bool {
    if window_bounds.width < 320.0 || window_bounds.height < 220.0 {
        return false;
    }
    let left = window_bounds.x + 72.0;
    let top = window_bounds.y + 56.0;
    let right = window_bounds.x + window_bounds.width;
    let bottom = window_bounds.y + window_bounds.height;

    fn count_interior(
        nodes: &[UiNode],
        depth: usize,
        left: f64,
        top: f64,
        right: f64,
        bottom: f64,
    ) -> usize {
        let mut count = 0usize;
        for node in nodes {
            if depth >= 1 && !is_window_chrome_role(&node.role) && node_has_name_or_value(node)
                && let Some(b) = node.bounds
            {
                let cx = b.x + b.width * 0.5;
                let cy = b.y + b.height * 0.5;
                if cx >= left && cx <= right && cy >= top && cy <= bottom {
                    count += 1;
                }
            }
            count += count_interior(&node.children, depth + 1, left, top, right, bottom);
        }
        count
    }

    count_interior(&tree.roots, 0, left, top, right, bottom) < 3
}

type OcrCacheKey = (u64, i64, i64, i64, i64);

struct OcrCacheEntry {
    sig: GridSignature,
    nodes: Vec<UiNode>,
    seq: u64,
}

#[derive(Default)]
pub(crate) struct OcrFrameCache {
    entries: HashMap<OcrCacheKey, OcrCacheEntry>,
    next_seq: u64,
}

impl OcrFrameCache {
    const MAX_ENTRIES: usize = 16;

    pub(crate) fn make_key(window_id: u64, bounds: Rect) -> OcrCacheKey {
        (
            window_id,
            bounds.x.round() as i64,
            bounds.y.round() as i64,
            bounds.width.round() as i64,
            bounds.height.round() as i64,
        )
    }

    pub(crate) fn lookup(&mut self, key: OcrCacheKey, curr_sig: &GridSignature) -> Option<Vec<UiNode>> {
        let entry = self.entries.get_mut(&key)?;
        if diff_dirty_roi(&entry.sig, curr_sig, 4).is_none() {
            self.next_seq = self.next_seq.wrapping_add(1);
            entry.seq = self.next_seq;
            return Some(entry.nodes.clone());
        }
        None
    }

    pub(crate) fn insert(&mut self, key: OcrCacheKey, sig: GridSignature, nodes: Vec<UiNode>) {
        if !self.entries.contains_key(&key)
            && self.entries.len() >= Self::MAX_ENTRIES
            && let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.seq)
                .map(|(&k, _)| k)
        {
            self.entries.remove(&evict_key);
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(
            key,
            OcrCacheEntry {
                sig,
                nodes,
                seq: self.next_seq,
            },
        );
    }
}

static OCR_FRAME_CACHE: OnceLock<Mutex<OcrFrameCache>> = OnceLock::new();

fn global_ocr_cache() -> &'static Mutex<OcrFrameCache> {
    OCR_FRAME_CACHE.get_or_init(|| Mutex::new(OcrFrameCache::default()))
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

fn incomplete_ax_write(
    elapsed: u64,
    code: ActionErrorCode,
    message: String,
    value_verified: bool,
) -> ActionReceipt {
    let mut r = ActionReceipt::failure(ChannelKind::Ax, elapsed, code, message);
    r.suggested_action = Some("re_observe".into());
    r.data = Some(serde_json::json!({
        "delivered": true,
        "value_verified": value_verified,
        "submitted": false,
    }));
    r
}

fn execute_sync(
    req: &ActionRequest,
    backend_key: Option<&str>,
    resolved_rect: Option<Rect>,
) -> Result<(ChannelKind, Option<String>), PlatformError> {
    let locked = capture::is_screen_locked();
    if let Some(TargetId::DesktopWindow {
        app_id,
        pid,
        window_id,
    }) = match req {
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
        if matches!(
            req,
            ActionRequest::TypeText { .. }
                | ActionRequest::SetValue { .. }
                | ActionRequest::Paste { .. }
                | ActionRequest::PressKey { .. }
        ) && !apps::matches_window_owner(app_id, *pid, *window_id)
        {
            return Err(PlatformError::NotFound("text target window changed".into()));
        }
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
            if *autosubmit {
                input::wait_for_keyboard()?;
            }
            if !ax::try_write_text(*pid, *window_id, ax_path, pt, value, false, *autosubmit)? {
                return Err(PlatformError::BackgroundDeliveryUnsupported(
                    "set_value requires a writable AX text field".into(),
                ));
            }
            Ok((
                ChannelKind::Ax,
                Some("verified via AXValue readback".into()),
            ))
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
            let pt = resolve_locator_point(resolved_rect, locator.as_ref());
            let path = backend_key.filter(|k| *k != "ocr");
            if *submit {
                input::wait_for_keyboard()?;
            }
            if (path.is_some() || pt.is_some())
                && ax::try_write_text(*pid, *window_id, path, pt, text, !*clear, *submit)?
            {
                return Ok((
                    ChannelKind::Ax,
                    Some("verified via AXValue readback".into()),
                ));
            }
            input::wait_for_keyboard()?;
            let main_bounds = apps::window_bounds_by_id(*window_id);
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
            Ok((
                ChannelKind::BgMsg,
                Some("keys posted; observe the field before retrying".into()),
            ))
        }
        ActionRequest::Paste {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            locator,
            text,
            format,
        } => {
            input::wait_for_keyboard()?;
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
            input::check_keyboard()?;
            let restored = if *format == PasteFormat::Files {
                let paths = parse_paste_file_paths(text);
                clipboard::clipboard_safe_paste_files_to_pid(*pid, ev_wid, &paths)?
            } else {
                clipboard::clipboard_safe_paste_to_pid(*pid, ev_wid, text)?
            };
            Ok((
                ChannelKind::BgMsg,
                Some(if restored {
                    "paste posted; clipboard restored; observe to confirm".into()
                } else {
                    "paste posted; kept newer clipboard contents; observe to confirm".into()
                }),
            ))
        }
        ActionRequest::PressKey {
            target: TargetId::DesktopWindow { pid, window_id, .. },
            keys,
        } => {
            input::wait_for_keyboard()?;
            let is_background = NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .is_none_or(|app| app.processIdentifier() != (*pid as i32));
            if is_background && ax::try_press_menubar_shortcut(*pid, keys).unwrap_or(false) {
                return Ok((
                    ChannelKind::Ax,
                    Some("delivered via AXMenuBar shortcut".into()),
                ));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ax_write_failures_allow_observation_and_distinguish_unconfirmed_values() {
        for value_verified in [false, true] {
            let receipt = incomplete_ax_write(
                12,
                ActionErrorCode::BackgroundDeliveryUnsupported,
                "observe before retrying".into(),
                value_verified,
            );
            assert!(!receipt.ok && !receipt.verified);
            assert_eq!(receipt.suggested_action.as_deref(), Some("re_observe"));
            let data = receipt.data.unwrap();
            assert_eq!(data["delivered"], true);
            assert_eq!(data["value_verified"], value_verified);
            assert_eq!(data["submitted"], false);
        }
    }

    fn mk_btn(ref_id: &str, name: &str, x: f64, y: f64) -> UiNode {
        UiNode {
            ref_id: ref_id.into(),
            role: "AXButton".into(),
            name: Some(name.into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect {
                x,
                y,
                width: 36.0,
                height: 24.0,
            }),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec!["AXPress".into()],
            children: vec![],
            backend_key: None,
        }
    }

    #[test]
    fn mixed_canvas_triggers_ocr_when_outer_chrome_exceeds_6_and_interior_lt_3() {
        let win_bounds = Rect {
            x: 100.0,
            y: 100.0,
            width: 800.0,
            height: 600.0,
        };
        // 8 buttons in top bar (y < 156) & left sidebar (x < 172), only 1 in central canvas.
        let mut children = vec![
            mk_btn("e2", "Tab1", 200.0, 110.0),
            mk_btn("e3", "Tab2", 260.0, 110.0),
            mk_btn("e4", "Tab3", 320.0, 110.0),
            mk_btn("e5", "Side1", 110.0, 200.0),
            mk_btn("e6", "Side2", 110.0, 260.0),
            mk_btn("e7", "Side3", 110.0, 320.0),
            mk_btn("e8", "Side4", 110.0, 380.0),
            mk_btn("e9", "Send", 500.0, 500.0),
        ];
        let sparse_canvas_tree = UiTree {
            title: "WeChat".into(),
            url: None,
            roots: vec![UiNode {
                ref_id: "e1".into(),
                role: "AXWindow".into(),
                name: Some("WeChat".into()),
                value: None,
                description: None,
                url: None,
                identifier: None,
                placeholder: None,
                bounds: Some(win_bounds),
                enabled: true,
                focused: false,
                checked: None,
                actions: vec![],
                children: children.clone(),
                backend_key: None,
            }],
        };
        assert!(count_named_content_nodes(&sparse_canvas_tree.roots, 0) >= 6);
        assert!(main_canvas_lacks_ax_coverage(&sparse_canvas_tree, win_bounds));

        // Adding 2 more named interior nodes (>= 3 total) suppresses forced interior OCR.
        children.push(mk_btn("e10", "MsgA", 400.0, 260.0));
        children.push(mk_btn("e11", "MsgB", 400.0, 320.0));
        let rich_canvas_tree = UiTree {
            title: "NativeCocoa".into(),
            url: None,
            roots: vec![UiNode {
                ref_id: "e1".into(),
                role: "AXWindow".into(),
                name: Some("NativeCocoa".into()),
                value: None,
                description: None,
                url: None,
                identifier: None,
                placeholder: None,
                bounds: Some(win_bounds),
                enabled: true,
                focused: false,
                checked: None,
                actions: vec![],
                children,
                backend_key: None,
            }],
        };
        assert!(!main_canvas_lacks_ax_coverage(&rich_canvas_tree, win_bounds));
    }

    #[test]
    fn ocr_frame_cache_hits_identical_signature_and_invalidates_on_dirty_frame() {
        let mut cache = OcrFrameCache::default();
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: 320.0,
            height: 240.0,
        };
        let key = OcrFrameCache::make_key(42, bounds);
        let frame_a = vec![120u8; 320 * 240 * 4];
        let mut frame_b = frame_a.clone();
        for px in frame_b[0..320 * 60 * 4].chunks_exact_mut(4) {
            px[0] = 240;
            px[1] = 240;
            px[2] = 240;
        }
        let sig_a = compute_grid_signature(&frame_a, 320, 240).unwrap();
        let sig_b = compute_grid_signature(&frame_b, 320, 240).unwrap();

        let ocr_node = mk_btn("e50", "CachedOCR", 150.0, 150.0);
        cache.insert(key, sig_a.clone(), vec![ocr_node]);

        assert!(cache.lookup(key, &sig_a).is_some());
        assert!(cache.lookup(key, &sig_b).is_none());
    }
}
