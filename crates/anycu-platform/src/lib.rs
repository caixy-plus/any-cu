use anycu_core::{
    ActionReceipt, ActionRequest, AppInfo, GridSignature, ObservationMode, PermissionKind, Rect,
    SystemPermissionsReport, UiTree, WindowInfo,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod ppocr_logic;
pub mod wake;
pub mod windows_logic;
pub mod workspace;

pub use wake::WakeAssertionGuard;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("permission required: {0:?}")]
    PermissionRequired(PermissionKind),
    #[error("screen is locked")]
    ScreenLocked,
    #[error("secure event input active (pid {0})")]
    SecureInputActive(i32),
    #[error("target window is minimized")]
    WindowMinimized,
    #[error("target not found: {0}")]
    NotFound(String),
    #[error("background delivery unsupported for this target: {0}")]
    BackgroundDeliveryUnsupported(String),
    #[error("observation changed: {0}")]
    ObservationChanged(String),
    #[cfg(target_os = "macos")]
    #[error("AX value verified but Return was not sent: {0}")]
    TextNotSubmitted(#[source] Box<PlatformError>),
    #[cfg(target_os = "macos")]
    #[error("AX write reply unavailable; observe the field before retrying")]
    TextDeliveryUnknown,
    #[error("platform error: {0}")]
    Internal(String),
}

#[derive(Debug, Clone, Default)]
pub struct DesktopObserveOptions {
    pub fast_jpeg: bool,
    pub include_ocr: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct DesktopObserveTimings {
    pub ax_ms: Option<u64>,
    pub capture_ms: Option<u64>,
    pub ocr_ms: Option<u64>,
    pub ocr_nodes: usize,
    pub ocr_cached: bool,
}

/// Screen geometry and hit masks from the same composited frame, before any window moves.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub window: Rect,
    pub view: Rect,
    pub regions: Vec<anycu_core::CapturedRegion>,
}

impl CapturedFrame {
    pub fn from_pixels(
        window: Rect,
        full_size: (u32, u32),
        origin: (u32, u32),
        size: (u32, u32),
        regions: Vec<anycu_core::CapturedRegion>,
    ) -> Self {
        let sx = window.width / f64::from(full_size.0);
        let sy = window.height / f64::from(full_size.1);
        Self {
            window,
            view: Rect {
                x: window.x + f64::from(origin.0) * sx,
                y: window.y + f64::from(origin.1) * sy,
                width: f64::from(size.0) * sx,
                height: f64::from(size.1) * sy,
            },
            regions,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DesktopObserveData {
    pub capture: Option<CapturedFrame>,
    pub tree: Option<UiTree>,
    pub png_bytes: Option<Vec<u8>>,
    pub image_mime: Option<String>,
    pub rgba_bytes: Option<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub screen_locked: bool,
    pub window_minimized: bool,
    pub timings: Option<DesktopObserveTimings>,
}

#[derive(Debug, Clone)]
pub struct DesktopPreviewFrame {
    pub rgba_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub id: String,
    pub backend: String,
    pub display: String,
    pub pid: Option<u32>,
    pub isolated_display: bool,
    pub virtual_foreground: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[async_trait]
pub trait DesktopBackend: Send + Sync {
    async fn list_apps(&self, running_only: bool) -> Result<Vec<AppInfo>, PlatformError>;
    async fn list_windows(&self, app_id: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError>;
    async fn launch_app_background(&self, app_id: &str) -> Result<(), PlatformError>;
    async fn observe_window(
        &self,
        pid: u32,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
    ) -> Result<DesktopObserveData, PlatformError>;
    async fn observe_window_with_options(
        &self,
        pid: u32,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
        _options: DesktopObserveOptions,
    ) -> Result<DesktopObserveData, PlatformError> {
        self.observe_window(pid, window_id, mode, crop, include_raw_rgba)
            .await
    }
    async fn capture_window_preview(
        &self,
        pid: u32,
        window_id: u64,
        _max_width: u32,
    ) -> Result<DesktopPreviewFrame, PlatformError> {
        let data = self
            .observe_window(pid, window_id, ObservationMode::Image, None, true)
            .await?;
        let rgba_bytes = data.rgba_bytes.ok_or_else(|| {
            PlatformError::Internal("preview backend did not return RGBA bytes".into())
        })?;
        Ok(DesktopPreviewFrame {
            rgba_bytes,
            width: data.width,
            height: data.height,
        })
    }
    async fn execute_action(
        &self,
        req: &ActionRequest,
        resolved_backend_key: Option<&str>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt;
    async fn execute_action_with_node(
        &self,
        req: &ActionRequest,
        _node_hint: Option<&anycu_core::UiNode>,
        resolved_backend_key: Option<&str>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        self.execute_action(req, resolved_backend_key, resolved_rect)
            .await
    }
    /// Re-read a single grounded control. Native AX overrides this to avoid walking the tree.
    async fn read_toggle(
        &self,
        pid: u32,
        window_id: u64,
        path: &str,
    ) -> Option<anycu_core::UiNode> {
        let data = self
            .observe_window(pid, window_id, ObservationMode::Tree, None, false)
            .await
            .ok()?;
        let tree = data.tree?;
        tree.flatten()
            .into_iter()
            .find(|n| n.backend_key.as_deref() == Some(path))
            .cloned()
    }

    /// One channel only: the caller owns verification and the single retry budget.
    /// Automatic retries may select BgMsg, but cannot opt in to off-display hit inference.
    async fn deliver_toggle(
        &self,
        request: &ActionRequest,
        node: &anycu_core::UiNode,
        _is_fallback: bool,
    ) -> ActionReceipt {
        self.execute_action(request, node.backend_key.as_deref(), node.bounds)
            .await
    }
    fn check_permissions(&self) -> SystemPermissionsReport;
    async fn probe_permission_live(&self, kind: PermissionKind) -> (bool, String) {
        let report = self.check_permissions();
        if let Some(item) = report.items.into_iter().find(|i| i.kind == kind) {
            (item.granted, item.detail)
        } else {
            (false, "未检测到该权限项".into())
        }
    }
    fn open_permission_settings(&self, kind: PermissionKind) -> Result<(), PlatformError>;
    fn request_system_permission(&self, kind: PermissionKind) -> bool;
    fn is_system_settings_active(&self) -> bool;
    fn is_screen_locked(&self) -> bool {
        false
    }
    fn window_bounds(&self, _window_id: u64) -> Option<Rect> {
        None
    }
    fn matches_window_owner(&self, _app_id: &str, _pid: u32, _window_id: u64) -> bool {
        true
    }
    /// Verifies `(app_id, pid, window_id)` ownership independently of whether the window
    /// is currently on-screen (so minimized, other-Space, and lock-screen AX observations work).
    fn matches_window_identity(&self, app_id: &str, pid: u32, window_id: u64) -> bool {
        self.matches_window_owner(app_id, pid, window_id)
    }
    async fn sample_window_luma_signature(&self, _window_id: u64) -> Option<GridSignature> {
        None
    }
    async fn sample_window_patch_8x8(
        &self,
        _window_id: u64,
        _center_norm: (f64, f64),
    ) -> Option<u64> {
        None
    }
    /// Immediately stops any active transient capture streams (e.g. on Pause / EmergencyStop).
    fn release_active_capture_sessions(&self) {}
    fn set_window_tuck_enabled(&self, _enabled: bool) {}
    fn is_window_tuck_enabled(&self) -> bool {
        false
    }
    fn tuck_desktop_window(&self, _pid: u32, _window_id: u64, _app_id: &str) {}
    fn set_desktop_action_in_flight(&self, _in_flight: bool) {}
    fn restore_tucked_windows(&self) -> usize {
        0
    }
    fn recover_tucked_windows_on_startup(&self) -> usize {
        0
    }
    fn active_ocr_engine(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            Some("apple-vision".into())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
}

/// Decodes a PNG/JPEG screenshot file on disk into top-down RGBA8 pixels + `(width, height)`.
pub fn decode_image_file_rgba(path: &std::path::Path) -> Result<(Vec<u8>, u32, u32), PlatformError> {
    let img = image::open(path)
        .map_err(|e| PlatformError::Internal(format!("failed to open image {}: {e}", path.display())))?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((rgba.into_raw(), w, h))
}

#[async_trait]
pub trait IsolatedWorkspaceProvider: Send + Sync {
    async fn list_workspaces(&self) -> Vec<WorkspaceInfo>;
    async fn create_workspace(&self, name: Option<&str>) -> Result<WorkspaceInfo, PlatformError>;
    async fn launch_in_workspace(
        &self,
        workspace_id: &str,
        command: &str,
        args: &[String],
    ) -> Result<(), PlatformError>;
    async fn stop_workspace(&self, workspace_id: &str) -> Result<(), PlatformError>;

    async fn list_workspace_windows(
        &self,
        _workspace_id: &str,
    ) -> Result<Vec<WindowInfo>, PlatformError> {
        Ok(Vec::new())
    }

    async fn observe_workspace_window(
        &self,
        _workspace_id: &str,
        _window_id: u64,
        _mode: ObservationMode,
        _crop: Option<Rect>,
    ) -> Result<DesktopObserveData, PlatformError> {
        Err(PlatformError::BackgroundDeliveryUnsupported(
            "workspace window observation unsupported on this backend".into(),
        ))
    }

    async fn execute_workspace_action(
        &self,
        _workspace_id: &str,
        _req: &ActionRequest,
        _resolved_backend_key: Option<&str>,
        _resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        ActionReceipt::failure(
            anycu_core::ChannelKind::Isolated,
            0,
            anycu_core::ActionErrorCode::BackgroundDeliveryUnsupported,
            "workspace window action unsupported on this backend",
        )
    }
}

pub fn create_desktop_backend() -> Box<dyn DesktopBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacOsBackend::new())
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxBackend::new())
    }
}

pub fn create_workspace_provider() -> Box<dyn IsolatedWorkspaceProvider> {
    Box::new(workspace::DefaultWorkspaceProvider::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_backend_reports_os_permissions() {
        let backend = create_desktop_backend();
        let report = backend.check_permissions();
        assert!(
            report
                .items
                .iter()
                .any(|p| p.kind == PermissionKind::Accessibility)
        );
        assert!(
            report
                .items
                .iter()
                .any(|p| p.kind == PermissionKind::ScreenRecording)
        );
    }

    #[tokio::test]
    async fn workspace_provider_lifecycle_works() {
        let provider = create_workspace_provider();
        assert!(provider.list_workspaces().await.is_empty());
        if let Ok(ws) = provider.create_workspace(Some("test-ws")).await {
            assert_eq!(ws.id, "test-ws");
            assert_eq!(provider.list_workspaces().await.len(), 1);
            provider.stop_workspace("test-ws").await.unwrap();
            assert!(provider.list_workspaces().await.is_empty());
        }
    }
}
