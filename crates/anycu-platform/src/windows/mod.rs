pub mod child_session;
pub mod desktop_worker;
pub mod ocr;
pub mod ocr_models;
pub mod ppocr;
pub mod uia;
pub mod wgc;
pub mod win32;

use std::time::Instant;

use anycu_core::{
    ActionErrorCode, ActionReceipt, ActionRequest, AppInfo, ChannelKind, GridSignature,
    ObservationMode, PermissionKind, PermissionStatus, Point, Rect, SystemPermissionsReport,
    TargetId, TargetLocator, WindowInfo, compute_grid_signature, patch_signature_8x8,
};
use async_trait::async_trait;

use crate::{DesktopBackend, DesktopObserveData, DesktopObserveOptions, PlatformError};

/// Windows zero-hijack desktop backend:
/// `EnumWindows` + `PrintWindow(PW_RENDERFULLCONTENT)` + cached/COM `IUIAutomation` (no `SetFocus`)
/// + background `PostMessageW` (never uses global HID injection).
pub struct WindowsBackend;

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsBackend {
    pub fn new() -> Self {
        win32::ensure_per_monitor_v2_dpi_awareness();
        Self
    }
}

#[async_trait]
impl DesktopBackend for WindowsBackend {
    async fn list_apps(&self, _running_only: bool) -> Result<Vec<AppInfo>, PlatformError> {
        tokio::task::spawn_blocking(win32::list_apps)
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn list_windows(&self, app_filter: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
        let filter = app_filter.map(ToString::to_string);
        tokio::task::spawn_blocking(move || win32::list_windows(filter.as_deref()))
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn launch_app_background(&self, app_id: &str) -> Result<(), PlatformError> {
        let id = app_id.to_string();
        tokio::task::spawn_blocking(move || win32::launch_app_no_activate(&id, None).map(|_| ()))
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn observe_window(
        &self,
        _pid: u32,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
    ) -> Result<DesktopObserveData, PlatformError> {
        self.observe_window_with_options(
            _pid,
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
        _pid: u32,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
        options: DesktopObserveOptions,
    ) -> Result<DesktopObserveData, PlatformError> {
        tokio::task::spawn_blocking(move || {
            win32::observe_window_with_options_sync(
                window_id,
                mode,
                crop,
                include_raw_rgba,
                options,
                true,
            )
        })
        .await
        .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn execute_action(
        &self,
        req: &ActionRequest,
        resolved_backend_key: Option<&str>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        self.execute_action_with_node(req, None, resolved_backend_key, resolved_rect)
            .await
    }

    async fn execute_action_with_node(
        &self,
        req: &ActionRequest,
        node_hint: Option<&anycu_core::UiNode>,
        resolved_backend_key: Option<&str>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        let start = Instant::now();
        let req_clone = req.clone();
        let hint_owned = node_hint.cloned();
        let key_owned = resolved_backend_key.map(ToString::to_string);
        let res = tokio::task::spawn_blocking(move || {
            execute_sync_with_hint(
                &req_clone,
                hint_owned.as_ref(),
                key_owned.as_deref(),
                resolved_rect,
            )
        })
        .await;

        let elapsed = start.elapsed().as_millis() as u64;
        match res {
            Ok(Ok((channel, verified, note))) => {
                let mut r = ActionReceipt::success(channel, elapsed, verified);
                r.delivery_note = note;
                r
            }
            Ok(Err(PlatformError::ScreenLocked)) => ActionReceipt::failure(
                ChannelKind::Uia,
                elapsed,
                ActionErrorCode::ScreenLocked,
                "Windows workstation locked; use UIA patterns, Stealth CDP, or CreateDesktopW isolated workspace",
            ),
            Ok(Err(PlatformError::ObservationChanged(msg))) => ActionReceipt::failure(
                ChannelKind::BgMsg,
                elapsed,
                ActionErrorCode::StaleScreenshot,
                msg,
            ),
            Ok(Err(PlatformError::NotFound(msg))) => {
                ActionReceipt::failure(ChannelKind::Uia, elapsed, ActionErrorCode::TargetNotFound, msg)
            }
            Ok(Err(PlatformError::BackgroundDeliveryUnsupported(msg))) => ActionReceipt::failure(
                ChannelKind::BgMsg,
                elapsed,
                ActionErrorCode::BackgroundDeliveryUnsupported,
                msg,
            ),
            Ok(Err(e)) => ActionReceipt::failure(
                ChannelKind::Uia,
                elapsed,
                ActionErrorCode::InternalError,
                e.to_string(),
            ),
            Err(e) => ActionReceipt::failure(
                ChannelKind::Uia,
                elapsed,
                ActionErrorCode::InternalError,
                e.to_string(),
            ),
        }
    }

    fn check_permissions(&self) -> SystemPermissionsReport {
        let tok = win32::current_process_token_info();
        SystemPermissionsReport {
            items: vec![
                PermissionStatus {
                    kind: PermissionKind::Accessibility,
                    granted: true,
                    detail: format!(
                        "Windows UIA CacheRequest (Integrity={}, uiAccess={})",
                        tok.integrity_label, tok.ui_access
                    ),
                    settings_uri: None,
                    inherited_from: None,
                    evidence: Some("IUIAutomationCacheRequest + PP-OCRv5 (DirectML/CPU) + WinRT OCR".into()),
                },
                PermissionStatus {
                    kind: PermissionKind::ScreenRecording,
                    granted: true,
                    detail: "WGC (3s Burst Pool, borderless) + PrintWindow fallback ready".into(),
                    settings_uri: None,
                    inherited_from: None,
                    evidence: Some("Windows.Graphics.Capture / D3D11".into()),
                },
            ],
        }
    }

    fn open_permission_settings(&self, _kind: PermissionKind) -> Result<(), PlatformError> {
        Ok(())
    }

    fn request_system_permission(&self, _kind: PermissionKind) -> bool {
        true
    }

    fn is_system_settings_active(&self) -> bool {
        false
    }

    fn is_screen_locked(&self) -> bool {
        win32::is_workstation_locked()
    }

    fn window_bounds(&self, window_id: u64) -> Option<Rect> {
        win32::window_bounds_by_hwnd(window_id)
    }

    fn matches_window_owner(&self, app_id: &str, pid: u32, window_id: u64) -> bool {
        win32::matches_window_owner(app_id, pid, window_id)
    }

    fn active_ocr_engine(&self) -> Option<String> {
        Some(ocr::current_ocr_engine_label().to_string())
    }

    async fn sample_window_luma_signature(&self, window_id: u64) -> Option<GridSignature> {
        tokio::task::spawn_blocking(move || {
            let (rgba, w, h) =
                wgc::capture_with_popups_or_fallback_rgba(window_id, Some(1280), true)
                    .ok()?
                    .frame;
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
            let (rgba, w, h) =
                wgc::capture_with_popups_or_fallback_rgba(window_id, Some(1280), true)
                    .ok()?
                    .frame;
            Some(patch_signature_8x8(rgba.as_slice(), w, h, center_norm))
        })
        .await
        .ok()
        .flatten()
    }
}

fn sample_sig(window_id: u64) -> Option<GridSignature> {
    wgc::capture_with_popups_or_fallback_rgba(window_id, Some(1280), true)
        .ok()
        .and_then(|cap| compute_grid_signature(&cap.frame.0, cap.frame.1, cap.frame.2))
}

fn run_bg_msg_with_visual_check<F>(
    window_id: u64,
    locked: bool,
    settle_ms: u64,
    retry_settle_ms: u64,
    send: F,
) -> Result<(bool, bool, String), PlatformError>
where
    F: FnOnce() -> Result<String, PlatformError>,
{
    if locked {
        let cls = send()?;
        return Ok((false, false, cls));
    }
    let before = sample_sig(window_id);
    let cls = send()?;
    let Some(prev_sig) = before else {
        return Ok((false, false, cls));
    };
    if settle_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(settle_ms));
    }
    let Some(mut after_sig) = sample_sig(window_id) else {
        return Ok((false, false, cls));
    };
    let mut changed = anycu_core::diff_dirty_roi(&prev_sig, &after_sig, 4).is_some();
    if !changed && retry_settle_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(retry_settle_ms));
        if let Some(second_sig) = sample_sig(window_id) {
            after_sig = second_sig;
            changed = anycu_core::diff_dirty_roi(&prev_sig, &after_sig, 4).is_some();
        }
    }
    Ok((changed, true, cls))
}

pub fn execute_sync(
    req: &ActionRequest,
    backend_key: Option<&str>,
    resolved_rect: Option<Rect>,
) -> Result<(ChannelKind, bool, Option<String>), PlatformError> {
    execute_sync_with_hint(req, None, backend_key, resolved_rect)
}

pub fn execute_sync_with_hint(
    req: &ActionRequest,
    node_hint: Option<&anycu_core::UiNode>,
    backend_key: Option<&str>,
    resolved_rect: Option<Rect>,
) -> Result<(ChannelKind, bool, Option<String>), PlatformError> {
    let locked = win32::is_workstation_locked();
    let window_id = match req {
        ActionRequest::Click {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::TypeText {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::SetValue {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::Paste {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::PressKey {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::Scroll {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::Select {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::Drag {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        } => *window_id,
        _ => {
            return Err(PlatformError::BackgroundDeliveryUnsupported(
                "unsupported Windows target".into(),
            ));
        }
    };

    match req {
        ActionRequest::Click {
            locator,
            button,
            count,
            hold_ms,
            channel_pref,
            ..
        } => {
            let route = crate::windows_logic::resolve_windows_click_route(*channel_pref);
            if route == crate::windows_logic::WindowsClickRoute::UnsupportedSkylight {
                return Err(PlatformError::BackgroundDeliveryUnsupported(
                    "channel_pref=skylight is macOS-only; use \"auto\", \"public\" (UIA), or \"bg_msg\" (PostMessageW) on Windows".into(),
                ));
            }
            let popup_key =
                backend_key.is_some_and(|k| k.starts_with(crate::windows_logic::POPUP_KEY_PREFIX));
            let is_ocr_node = backend_key == Some("ocr")
                || (popup_key && !matches!(locator, TargetLocator::Coords { .. }));
            let uia_eligible = !is_ocr_node
                && *button == anycu_core::MouseButton::Left
                && *count == 1;
            let mut uia_reasons = Vec::new();

            if route != crate::windows_logic::WindowsClickRoute::BgMsgOnly && uia_eligible && !popup_key
                && (backend_key.is_some() || node_hint.is_some())
            {
                let hint = node_hint.map(|n| uia::UiaRebindHint {
                    role: &n.role,
                    name: n.name.as_deref(),
                    identifier: n.identifier.as_deref(),
                    bounds: resolved_rect.or(n.bounds),
                });
                match uia::perform_uia_action_with_hint(
                    window_id,
                    backend_key,
                    hint.as_ref(),
                    uia::UiaActionKind::Click,
                ) {
                    Ok((pattern, was_rebound)) => {
                        let note = if was_rebound {
                            crate::windows_logic::format_uia_rebind_delivery_note(pattern)
                        } else {
                            crate::windows_logic::format_uia_click_delivery_note(pattern, false)
                        };
                        return Ok((ChannelKind::Uia, true, Some(note)));
                    }
                    Err(e) => uia_reasons.push(format!("ref: {e}")),
                }
            }
            let pt = match (resolved_rect, locator) {
                (Some(r), _) => r.center(),
                (None, TargetLocator::Coords { x, y, .. }) => Point { x: *x, y: *y },
                _ => {
                    return Err(PlatformError::NotFound(
                        "no bounds or coordinates for Windows click".into(),
                    ));
                }
            };
            let recipient = win32::observed_input_window(window_id, pt, backend_key)?;
            if route != crate::windows_logic::WindowsClickRoute::BgMsgOnly && uia_eligible {
                match uia::perform_uia_hit_test_invoke(recipient, pt) {
                    Ok(pattern) => {
                        return Ok((
                            ChannelKind::Uia,
                            true,
                            Some(crate::windows_logic::format_uia_click_delivery_note(
                                pattern, true,
                            )),
                        ));
                    }
                    Err(e) => uia_reasons.push(format!("hit-test: {e}")),
                }
            } else if route == crate::windows_logic::WindowsClickRoute::UiaOnly {
                uia_reasons.push("UIA click requires a single left-click on a non-OCR element".into());
            }
            if route == crate::windows_logic::WindowsClickRoute::UiaOnly {
                return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
                    "channel_pref=public requires UIA delivery, which failed ({})",
                    uia_reasons.join("; ")
                )));
            }
            let uia_reason = (!uia_reasons.is_empty()).then(|| uia_reasons.join("; "));
            let (verified, visual_checked, target_class) =
                run_bg_msg_with_visual_check(window_id, locked, 45, 65, || {
                    win32::post_click(recipient, pt, *button, *count, *hold_ms)
                })?;
            Ok((
                ChannelKind::BgMsg,
                verified,
                Some(crate::windows_logic::format_win32_bg_click_note(
                    &target_class,
                    recipient != window_id,
                    locked,
                    verified,
                    visual_checked,
                    uia_reason.as_deref(),
                )),
            ))
        }
        ActionRequest::SetValue {
            value, autosubmit, ..
        } => {
            let path = backend_key
                .ok_or_else(|| PlatformError::NotFound("set_value requires UIA ref".into()))?;
            let pattern =
                uia::perform_uia_action(window_id, path, uia::UiaActionKind::SetValue(value))?;
            if *autosubmit {
                let _ = win32::post_key_sequence(window_id, "return");
            }
            Ok((
                ChannelKind::Uia,
                true,
                Some(format!("delivered via UIA {pattern}")),
            ))
        }
        ActionRequest::Select { value, .. } => {
            let path = backend_key
                .ok_or_else(|| PlatformError::NotFound("select requires UIA ref".into()))?;
            let pattern =
                uia::perform_uia_action(window_id, path, uia::UiaActionKind::Select(value))?;
            Ok((
                ChannelKind::Uia,
                true,
                Some(format!("selected via UIA {pattern}")),
            ))
        }
        ActionRequest::TypeText {
            text, clear, submit, ..
        } => {
            if let Some(path) = backend_key
                && (*clear || locked)
                && let Ok(pattern) =
                    uia::perform_uia_action(window_id, path, uia::UiaActionKind::SetValue(text))
            {
                if *submit {
                    let _ = win32::post_key_sequence(window_id, "return");
                }
                return Ok((
                    ChannelKind::Uia,
                    true,
                    Some(format!("delivered via UIA {pattern}")),
                ));
            }
            let (verified, visual_checked, target_class) =
                run_bg_msg_with_visual_check(window_id, locked, 45, 0, || {
                    if *clear {
                        let _ = win32::post_key_sequence(window_id, "ctrl+a backspace");
                    }
                    let cls = win32::post_text(window_id, text)?;
                    if *submit {
                        win32::post_key_sequence(window_id, "return")?;
                    }
                    Ok(cls)
                })?;
            Ok((
                ChannelKind::BgMsg,
                verified,
                Some(crate::windows_logic::format_win32_bg_note(
                    "delivered via WM_CHAR PostMessageW",
                    Some(&target_class),
                    verified,
                    visual_checked,
                )),
            ))
        }
        ActionRequest::Paste { text, .. } => {
            if locked {
                return Err(PlatformError::ScreenLocked);
            }
            let mut restored = false;
            let (verified, visual_checked, _) =
                run_bg_msg_with_visual_check(window_id, locked, 0, 0, || {
                    restored = win32::clipboard_safe_paste(window_id, text)?;
                    Ok(String::new())
                })?;
            let base = if restored {
                "clipboard-guarded WM_PASTE completed & restored"
            } else {
                "WM_PASTE completed"
            };
            Ok((
                ChannelKind::BgMsg,
                verified,
                Some(crate::windows_logic::format_win32_bg_note(
                    base,
                    None,
                    verified,
                    visual_checked,
                )),
            ))
        }
        ActionRequest::PressKey { keys, .. } => {
            let (verified, visual_checked, target_class) =
                run_bg_msg_with_visual_check(window_id, locked, 45, 0, || {
                    win32::post_key_sequence(window_id, keys)
                })?;
            Ok((
                ChannelKind::BgMsg,
                verified,
                Some(crate::windows_logic::format_win32_bg_note(
                    "delivered via PostMessageW",
                    Some(&target_class),
                    verified,
                    visual_checked,
                )),
            ))
        }
        ActionRequest::Scroll {
            locator,
            page,
            dx,
            dy,
            ..
        } => {
            let sy = crate::windows_logic::compute_win32_wheel_delta(*page, *dy, true);
            let sx = crate::windows_logic::compute_win32_wheel_delta(None, *dx, true);
            let pt = match (resolved_rect, locator.as_ref()) {
                (Some(r), _) => r.center(),
                (None, Some(TargetLocator::Coords { x, y, .. })) => Point { x: *x, y: *y },
                _ => win32::window_bounds_by_hwnd(window_id)
                    .map(|r| r.center())
                    .unwrap_or(Point { x: 0.0, y: 0.0 }),
            };
            if locked {
                let recipient = win32::observed_input_window(window_id, pt, backend_key)?;
                if uia::perform_uia_scroll_at(recipient, pt, sx, sy).unwrap_or(false) {
                    return Ok((
                        ChannelKind::Uia,
                        true,
                        Some("scroll delivered via UIA ScrollPattern (lock-safe)".into()),
                    ));
                }
                return Err(PlatformError::ScreenLocked);
            }
            let before = sample_sig(window_id);
            let recipient = win32::observed_input_window(window_id, pt, backend_key)?;
            let note = win32::post_scroll(recipient, pt, sx, sy)?;
            let mut verified = false;
            let mut visual_checked = false;
            if let Some(prev_sig) = before {
                std::thread::sleep(std::time::Duration::from_millis(45));
                if let Some(after_sig) = sample_sig(window_id) {
                    visual_checked = true;
                    let changed = anycu_core::diff_dirty_roi(&prev_sig, &after_sig, 4).is_some();
                    if !changed
                        && win32::observed_input_window(window_id, pt, backend_key)? == recipient
                        && uia::perform_uia_scroll_at(recipient, pt, sx, sy).unwrap_or(false)
                    {
                        return Ok((
                            ChannelKind::Uia,
                            true,
                            Some("PostMessageW scroll had no visual diff; scrolled via UIA ScrollPattern".into()),
                        ));
                    }
                    verified = changed;
                }
            }
            Ok((
                ChannelKind::BgMsg,
                verified,
                Some(crate::windows_logic::format_win32_bg_note(
                    &note,
                    None,
                    verified,
                    visual_checked,
                )),
            ))
        }
        ActionRequest::Drag {
            from, to, steps, ..
        } => {
            let recipient = win32::observed_input_window(window_id, *from, backend_key)?;
            let (verified, visual_checked, target_class) =
                run_bg_msg_with_visual_check(window_id, locked, 45, 0, || {
                    win32::post_drag(recipient, *from, *to, *steps)
                })?;
            Ok((
                ChannelKind::BgMsg,
                verified,
                Some(crate::windows_logic::format_win32_bg_note(
                    "drag delivered via PostMessageW",
                    Some(&target_class),
                    verified,
                    visual_checked,
                )),
            ))
        }
        _ => Err(PlatformError::BackgroundDeliveryUnsupported(
            "action unsupported on Windows".into(),
        )),
    }
}
