pub mod atspi_backend;
pub mod x11;

use std::time::Instant;

use anycu_core::{
    ActionErrorCode, ActionReceipt, ActionRequest, AppInfo, ChannelKind, ObservationMode,
    PermissionKind, PermissionStatus, Point, Rect, SystemPermissionsReport, TargetId,
    TargetLocator, WindowInfo,
};
use async_trait::async_trait;

use crate::{DesktopBackend, DesktopObserveData, PlatformError};

/// Linux zero-hijack desktop backend:
/// `AT-SPI2` over D-Bus + X11 `XComposite`/`GetImage` + `XSendEvent` (zero cursor hijack,
/// never invokes host `xdotool`/`ydotool`).
pub struct LinuxBackend;

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxBackend {
    pub fn new() -> Self {
        Self
    }
}

pub fn check_session_locked() -> bool {
    let Ok(out) = std::process::Command::new("loginctl")
        .args(["show-session", "auto", "--property=LockedHint", "--value"])
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout).trim().eq_ignore_ascii_case("yes")
}

#[async_trait]
impl DesktopBackend for LinuxBackend {
    async fn list_apps(&self, _running_only: bool) -> Result<Vec<AppInfo>, PlatformError> {
        tokio::task::spawn_blocking(|| x11::list_x11_apps(None))
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn list_windows(&self, app_filter: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
        let filter = app_filter.map(ToString::to_string);
        tokio::task::spawn_blocking(move || x11::list_x11_windows(None, filter.as_deref(), None))
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?
    }

    async fn launch_app_background(&self, app_id: &str) -> Result<(), PlatformError> {
        std::process::Command::new(app_id)
            .spawn()
            .map_err(|e| PlatformError::Internal(format!("failed to launch {app_id}: {e}")))?;
        Ok(())
    }

    async fn observe_window(
        &self,
        pid: u32,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
    ) -> Result<DesktopObserveData, PlatformError> {
        let locked = tokio::task::spawn_blocking(check_session_locked)
            .await
            .unwrap_or(false);
        let tree = if matches!(mode, ObservationMode::Tree | ObservationMode::Full) {
            match atspi_backend::observe_atspi_tree(pid).await {
                Ok(t) => Some(t),
                Err(e) if mode == ObservationMode::Full => {
                    tracing::debug!("AT-SPI2 observe fallback: {e}");
                    None
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };

        let (png_bytes, rgba_bytes, width, height) = match mode {
            ObservationMode::Tree => (None, None, 0, 0),
            ObservationMode::Full => {
                if locked && tree.is_some() {
                    (None, None, 0, 0)
                } else {
                    match tokio::task::spawn_blocking(move || {
                        x11::capture_x11_window(None, window_id, crop, include_raw_rgba)
                    })
                    .await
                    {
                        Ok(Ok((png, rgba, w, h))) => (Some(png), rgba, w, h),
                        Ok(Err(e)) if tree.is_some() => {
                            tracing::debug!("X11 capture fallback on locked/wayland: {e}");
                            (None, None, 0, 0)
                        }
                        Ok(Err(e)) => return Err(e),
                        Err(e) => return Err(PlatformError::Internal(e.to_string())),
                    }
                }
            }
            ObservationMode::Image => {
                let (png, rgba, w, h) = tokio::task::spawn_blocking(move || {
                    x11::capture_x11_window(None, window_id, crop, include_raw_rgba)
                })
                .await
                .map_err(|e| PlatformError::Internal(e.to_string()))??;
                (Some(png), rgba, w, h)
            }
        };

        Ok(DesktopObserveData {
            capture: None,
            tree,
            png_bytes,
            image_mime: None,
            rgba_bytes,
            width,
            height,
            screen_locked: locked,
            window_minimized: false,
            timings: None,
        })
    }

    async fn execute_action(
        &self,
        req: &ActionRequest,
        resolved_backend_key: Option<&str>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        let start = Instant::now();
        let res = execute_on_display(None, req, resolved_backend_key, resolved_rect).await;
        let elapsed = start.elapsed().as_millis() as u64;
        match res {
            Ok((channel, note)) => {
                let mut r = ActionReceipt::success(channel, elapsed, true);
                r.delivery_note = note;
                r
            }
            Err(PlatformError::ScreenLocked) => ActionReceipt::failure(
                ChannelKind::AtSpi,
                elapsed,
                ActionErrorCode::ScreenLocked,
                "Linux session locked; use AT-SPI2 refs, Stealth CDP, or headless Weston/Xvfb workspace",
            ),
            Err(PlatformError::NotFound(msg)) => {
                ActionReceipt::failure(ChannelKind::AtSpi, elapsed, ActionErrorCode::TargetNotFound, msg)
            }
            Err(e) => ActionReceipt::failure(
                ChannelKind::BgMsg,
                elapsed,
                ActionErrorCode::BackgroundDeliveryUnsupported,
                e.to_string(),
            ),
        }
    }

    fn check_permissions(&self) -> SystemPermissionsReport {
        SystemPermissionsReport {
            items: vec![
                PermissionStatus {
                    kind: PermissionKind::Accessibility,
                    granted: true,
                    detail: "AT-SPI2 over D-Bus session".into(),
                    settings_uri: None,
                    inherited_from: None,
                    evidence: Some("org.a11y.atspi".into()),
                },
                PermissionStatus {
                    kind: PermissionKind::ScreenRecording,
                    granted: true,
                    detail: "X11 XComposite / Headless Weston & Xvfb workspace".into(),
                    settings_uri: None,
                    inherited_from: None,
                    evidence: Some("X11/Weston/Xvfb".into()),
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
        check_session_locked()
    }

    fn window_bounds(&self, window_id: u64) -> Option<Rect> {
        x11::window_bounds(None, window_id)
    }

    fn matches_window_owner(&self, app_id: &str, pid: u32, window_id: u64) -> bool {
        if window_id == 0 || pid == std::process::id() {
            return false;
        }
        let Ok(windows) = x11::list_x11_windows(None, None, None) else {
            return false;
        };
        windows.iter().any(|w| {
            matches!(
                &w.target,
                TargetId::DesktopWindow {
                    app_id: live_app_id,
                    pid: live_pid,
                    window_id: live_wid,
                } if *live_wid == window_id
                    && *live_pid == pid
                    && live_app_id.eq_ignore_ascii_case(app_id.trim())
            )
        })
    }
}

pub async fn execute_on_display(
    display_name: Option<&str>,
    req: &ActionRequest,
    resolved_backend_key: Option<&str>,
    resolved_rect: Option<Rect>,
) -> Result<(ChannelKind, Option<String>), PlatformError> {
    let window_id = match req {
        ActionRequest::Click {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::SetValue {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        }
        | ActionRequest::TypeText {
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
        | ActionRequest::Drag {
            target: TargetId::DesktopWindow { window_id, .. }
                | TargetId::WorkspaceWindow { window_id, .. },
            ..
        } => *window_id,
        _ => {
            return Err(PlatformError::BackgroundDeliveryUnsupported(
                "unsupported Linux target/action".into(),
            ));
        }
    };

    let disp_owned = display_name.map(ToString::to_string);
    match req {
        ActionRequest::Click {
            locator,
            button,
            count,
            hold_ms,
            ..
        } => {
            if *button == anycu_core::MouseButton::Left
                && *count == 1
                && let Some(key) = resolved_backend_key
                && atspi_backend::perform_atspi_click(key).await.is_ok()
            {
                return Ok((ChannelKind::AtSpi, Some("delivered via AT-SPI2 DoAction".into())));
            }
            let pt = match (resolved_rect, locator) {
                (Some(r), _) => r.center(),
                (None, TargetLocator::Coords { x, y, .. }) => Point { x: *x, y: *y },
                _ => {
                    return Err(PlatformError::NotFound(
                        "no bounds or coordinates for Linux click".into(),
                    ));
                }
            };
            let btn = *button;
            let cnt = *count;
            let hold = *hold_ms;
            tokio::task::spawn_blocking(move || {
                x11::send_x11_click(disp_owned.as_deref(), window_id, pt, btn, cnt, hold)
            })
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))??;
            Ok((ChannelKind::BgMsg, Some("delivered via X11 XSendEvent".into())))
        }
        ActionRequest::SetValue { value, .. } => {
            let key = resolved_backend_key
                .ok_or_else(|| PlatformError::NotFound("set_value requires AT-SPI2 ref".into()))?;
            atspi_backend::perform_atspi_set_value(key, value).await?;
            Ok((ChannelKind::AtSpi, Some("delivered via AT-SPI2 EditableText".into())))
        }
        ActionRequest::PressKey { keys, .. } => {
            let k = keys.clone();
            tokio::task::spawn_blocking(move || {
                x11::send_x11_key_sequence(disp_owned.as_deref(), window_id, &k)
            })
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))??;
            Ok((ChannelKind::BgMsg, Some("delivered via X11 KeyEvent".into())))
        }
        ActionRequest::Scroll { page, dy, .. } => {
            let scroll_y = dy.map(|d| -d).unwrap_or_else(|| page.unwrap_or(-1.0) * 140.0) as i32;
            let pt = resolved_rect.map(|r| r.center()).unwrap_or(Point { x: 10.0, y: 10.0 });
            tokio::task::spawn_blocking(move || {
                x11::send_x11_scroll(disp_owned.as_deref(), window_id, pt, scroll_y)
            })
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))??;
            Ok((ChannelKind::BgMsg, Some("scroll delivered via X11 XSendEvent".into())))
        }
        ActionRequest::Drag { from, to, steps, .. } => {
            let f = *from;
            let t = *to;
            let s = *steps;
            tokio::task::spawn_blocking(move || {
                x11::send_x11_drag(disp_owned.as_deref(), window_id, f, t, s)
            })
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))??;
            Ok((ChannelKind::BgMsg, Some("drag delivered via X11 XSendEvent".into())))
        }
        _ => Err(PlatformError::BackgroundDeliveryUnsupported(
            "action unsupported on Linux backend".into(),
        )),
    }
}
