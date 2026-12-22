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

pub fn execute_sync(
    req: &ActionRequest,
    backend_key: Option<&str>,
    resolved_rect: Option<Rect>,
) -> Result<(ChannelKind, Option<String>), PlatformError> {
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
            ..
        } => {
            let popup_key =
                backend_key.is_some_and(|k| k.starts_with(crate::windows_logic::POPUP_KEY_PREFIX));
            let is_ocr_node = backend_key == Some("ocr")
                || (popup_key && !matches!(locator, TargetLocator::Coords { .. }));
            if !is_ocr_node
                && !popup_key
                && *button == anycu_core::MouseButton::Left
                && *count == 1
                && let Some(path) = backend_key
                && uia::perform_uia_action(window_id, path, uia::UiaActionKind::Click).is_ok()
            {
                return Ok((ChannelKind::Uia, Some("delivered via UIA InvokePattern".into())));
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
            if !is_ocr_node
                && *button == anycu_core::MouseButton::Left
                && *count == 1
                && uia::perform_uia_hit_test_invoke(recipient, pt).is_ok()
            {
                return Ok((
                    ChannelKind::Uia,
                    Some("delivered via UIA hit-test InvokePattern".into()),
                ));
            }
            win32::post_click(recipient, pt, *button, *count, *hold_ms)?;
            Ok((
                ChannelKind::BgMsg,
                Some(match (recipient != window_id, locked) {
                    (true, _) => "delivered via PostMessageW to same-app popup window",
                    (false, true) => "delivered via PostMessageW (lock-safe)",
                    (false, false) => "delivered via PostMessageW (cursor-safe)",
                }
                .into()),
            ))
        }
        ActionRequest::SetValue {
            value, autosubmit, ..
        } => {
            let path = backend_key
                .ok_or_else(|| PlatformError::NotFound("set_value requires UIA ref".into()))?;
            uia::perform_uia_action(window_id, path, uia::UiaActionKind::SetValue(value))?;
            if *autosubmit {
                let _ = win32::post_key_sequence(window_id, "return");
            }
            Ok((ChannelKind::Uia, Some("delivered via UIA ValuePattern".into())))
        }
        ActionRequest::Select { value, .. } => {
            let path = backend_key
                .ok_or_else(|| PlatformError::NotFound("select requires UIA ref".into()))?;
            uia::perform_uia_action(window_id, path, uia::UiaActionKind::Select(value))?;
            Ok((ChannelKind::Uia, Some("selected via UIA".into())))
        }
        ActionRequest::TypeText {
            text, clear, submit, ..
        } => {
            if let Some(path) = backend_key
                && (*clear || locked)
                && uia::perform_uia_action(window_id, path, uia::UiaActionKind::SetValue(text)).is_ok()
            {
                if *submit {
                    let _ = win32::post_key_sequence(window_id, "return");
                }
                return Ok((ChannelKind::Uia, Some("delivered via UIA ValuePattern".into())));
            }
            if *clear {
                let _ = win32::post_key_sequence(window_id, "ctrl+a backspace");
            }
            win32::post_text(window_id, text)?;
            if *submit {
                win32::post_key_sequence(window_id, "return")?;
            }
            Ok((ChannelKind::BgMsg, Some("delivered via WM_CHAR PostMessageW".into())))
        }
        ActionRequest::Paste { text, .. } => {
            if locked {
                return Err(PlatformError::ScreenLocked);
            }
            let restored = win32::clipboard_safe_paste(window_id, text)?;
            Ok((
                ChannelKind::BgMsg,
                Some(if restored {
                    "clipboard-guarded WM_PASTE completed & restored".into()
                } else {
                    "WM_PASTE completed".into()
                }),
            ))
        }
        ActionRequest::PressKey { keys, .. } => {
            win32::post_key_sequence(window_id, keys)?;
            Ok((ChannelKind::BgMsg, Some("delivered via PostMessageW".into())))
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
                        Some("scroll delivered via UIA ScrollPattern (lock-safe)".into()),
                    ));
                }
                return Err(PlatformError::ScreenLocked);
            }
            let before = wgc::capture_with_popups_or_fallback_rgba(window_id, None, true)
                .ok()
                .and_then(|cap| compute_grid_signature(&cap.frame.0, cap.frame.1, cap.frame.2));
            let recipient = win32::observed_input_window(window_id, pt, backend_key)?;
            let note = win32::post_scroll(recipient, pt, sx, sy)?;
            if let Some(prev_sig) = before {
                std::thread::sleep(std::time::Duration::from_millis(45));
                let after = wgc::capture_with_popups_or_fallback_rgba(window_id, None, true)
                    .ok()
                    .and_then(|cap| compute_grid_signature(&cap.frame.0, cap.frame.1, cap.frame.2));
                let changed = after
                    .as_ref()
                    .is_some_and(|a| anycu_core::diff_dirty_roi(&prev_sig, a, 4).is_some());
                if !changed
                    && win32::observed_input_window(window_id, pt, backend_key)? == recipient
                    && uia::perform_uia_scroll_at(recipient, pt, sx, sy).unwrap_or(false)
                {
                    return Ok((
                        ChannelKind::Uia,
                        Some("PostMessageW scroll had no visual diff; scrolled via UIA ScrollPattern".into()),
                    ));
                }
            }
            Ok((ChannelKind::BgMsg, Some(note)))
        }
        ActionRequest::Drag {
            from, to, steps, ..
        } => {
            win32::post_drag(
                win32::observed_input_window(window_id, *from, backend_key)?,
                *from,
                *to,
                *steps,
            )?;
            Ok((ChannelKind::BgMsg, Some("drag delivered via PostMessageW".into())))
        }
        _ => Err(PlatformError::BackgroundDeliveryUnsupported(
            "action unsupported on Windows".into(),
        )),
    }
}
