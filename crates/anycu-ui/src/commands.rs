use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anycu_core::{
    ActionRequest, DaemonRequest, DaemonResponse, HudEvent, MobileAction, MobileEnvironmentStatus,
    MobilePlatform, PermissionHandoffAction, PermissionKind, PreviewFrame, Rect,
    SystemPermissionsReport, TargetId, TargetSummary,
};
use anycu_daemon::{AnyCuEngine, DetectedBrowserSummary, default_ipc_socket_path};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::{
    ImageBuffer, ImageEncoder, Rgba,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State, Wry};

use crate::hud_state::{
    HUD_COLLAPSED_HEIGHT, HUD_EXPANDED_HEIGHT, HUD_WIDTH, HudRuntimeState, HudSnapshot,
};
use crate::mcp_snippets::{render_mcp_config_for_client_str, render_universal_mcp_config_json};
use crate::panel_ext::{resize_hud_anchored_top, set_hud_visible_animated};
use crate::tray::TrayHandles;

pub struct AppUiState {
    pub engine: Arc<AnyCuEngine>,
    pub hud: Mutex<HudRuntimeState>,
    pub tray: Mutex<Option<TrayHandles>>,
    pub pip_enabled: AtomicBool,
    pub pip_subscribed: Arc<AtomicBool>,
    pub pending_restart_path: Mutex<Option<std::path::PathBuf>>,
}

impl AppUiState {
    pub fn new(engine: Arc<AnyCuEngine>) -> Self {
        let paused = engine.is_paused();
        Self {
            engine,
            hud: Mutex::new(HudRuntimeState::new(paused)),
            tray: Mutex::new(None),
            pip_enabled: AtomicBool::new(cfg!(target_os = "macos")),
            pip_subscribed: Arc::new(AtomicBool::new(false)),
            pending_restart_path: Mutex::new(None),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BrowserSummaryDto {
    pub name: String,
    pub executable: String,
    pub native_ws_endpoint: Option<String>,
}

impl From<DetectedBrowserSummary> for BrowserSummaryDto {
    fn from(b: DetectedBrowserSummary) -> Self {
        Self {
            name: b.name,
            executable: b.executable,
            native_ws_endpoint: b.native_ws_endpoint,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BootstrapState {
    pub is_macos: bool,
    pub current_version: String,
    pub exe_path: String,
    pub ipc_socket: String,
    pub paused: bool,
    pub privacy_curtain: bool,
    pub hud_state: anycu_core::HudStateKind,
    pub summary: String,
    pub permissions: SystemPermissionsReport,
    pub browsers: Vec<BrowserSummaryDto>,
    pub mobile: MobileEnvironmentStatus,
    pub mcp_config_json: String,
    pub hud: HudSnapshot,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetsPayload {
    pub targets: Vec<TargetSummary>,
    pub browsers: Vec<BrowserSummaryDto>,
    pub mobile: MobileEnvironmentStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct MobileUiActionResult {
    pub ok: bool,
    pub detail: String,
    pub targets: Vec<TargetSummary>,
    pub mobile: MobileEnvironmentStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecheckPermissionsPayload {
    pub permissions: SystemPermissionsReport,
    pub browsers: Vec<BrowserSummaryDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeResultPayload {
    pub kind: PermissionKind,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BrowserActionResult {
    pub ok: bool,
    pub detail: String,
    pub targets: Vec<TargetSummary>,
    pub browsers: Vec<BrowserSummaryDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewFramePayload {
    pub target: TargetId,
    pub width: u32,
    pub height: u32,
    pub png_base64: String,
    pub highlight_norm: Option<Rect>,
}

#[cfg(target_os = "macos")]
mod mac_guide {
    use std::cell::RefCell;

    use anycu_core::PermissionKind;
    use tauri::{AppHandle, Wry};

    use crate::macos_permission_guide::MacOsPermissionGuide;

    thread_local! {
        static GUIDE: RefCell<Option<MacOsPermissionGuide>> = const { RefCell::new(None) };
    }

    pub fn present(app: &AppHandle<Wry>, kind: PermissionKind) {
        let _ = app.run_on_main_thread(move || {
            let Some(mtm) = objc2::MainThreadMarker::new() else {
                return;
            };
            GUIDE.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let guide = borrow.get_or_insert_with(|| MacOsPermissionGuide::new(mtm));
                guide.present(kind);
            });
        });
    }

    pub fn hide_if_visible_on_main(callback: impl FnOnce(bool) + Send + 'static) {
        GUIDE.with(|slot| {
            if let Some(guide) = &*slot.borrow()
                && guide.is_visible()
            {
                guide.hide();
                callback(true);
                return;
            }
            callback(false);
        });
    }
}

pub fn show_permission_guide_window(app: &AppHandle<Wry>, kind: PermissionKind) {
    #[cfg(target_os = "macos")]
    mac_guide::present(app, kind);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, kind);
    }
}

pub fn hide_permission_guide_window(app: &AppHandle<Wry>) {
    #[cfg(target_os = "macos")]
    {
        let _ = app.run_on_main_thread(move || {
            mac_guide::hide_if_visible_on_main(|_| {});
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
    }
}

#[cfg(target_os = "macos")]
mod mac_pip {
    use std::cell::RefCell;
    use std::sync::Arc;

    use anycu_core::PreviewFrame;
    use anycu_daemon::AnyCuEngine;
    use tauri::{AppHandle, Wry};

    use crate::macos_pip_panel::MacOsPipPanel;

    thread_local! {
        static PIP_PANEL: RefCell<Option<MacOsPipPanel>> = const { RefCell::new(None) };
    }

    pub fn show_on_main(app: &AppHandle<Wry>, engine: Arc<AnyCuEngine>) {
        let _ = app.run_on_main_thread(move || {
            let Some(mtm) = objc2::MainThreadMarker::new() else {
                return;
            };
            PIP_PANEL.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let panel = borrow.get_or_insert_with(|| MacOsPipPanel::new(mtm, engine));
                panel.show();
            });
        });
    }

    pub fn update_frame_on_main(app: &AppHandle<Wry>, frame: PreviewFrame) {
        let _ = app.run_on_main_thread(move || {
            PIP_PANEL.with(|slot| {
                if let Some(panel) = &*slot.borrow() {
                    panel.update_frame(&frame);
                }
            });
        });
    }

    pub fn hide_on_main(app: &AppHandle<Wry>) {
        let _ = app.run_on_main_thread(move || {
            PIP_PANEL.with(|slot| {
                if let Some(panel) = &*slot.borrow() {
                    panel.hide();
                }
            });
        });
    }
}

pub fn show_pip_preview(app: &AppHandle<Wry>, state: &AppUiState, title: String, paused: bool) {
    #[cfg(target_os = "macos")]
    {
        let _ = (title, paused);
        if !state.pip_enabled.load(Ordering::Acquire) {
            return;
        }
        if !state.pip_subscribed.swap(true, Ordering::AcqRel) {
            state.engine.spawn_dispatch(DaemonRequest::SetPreviewSubscription {
                target: None,
                enabled: true,
            });
        }
        mac_pip::show_on_main(app, Arc::clone(&state.engine));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, state, title, paused);
    }
}

pub fn push_pip_preview_frame(app: &AppHandle<Wry>, state: &AppUiState, frame: PreviewFrame) {
    #[cfg(target_os = "macos")]
    {
        if state.pip_enabled.load(Ordering::Acquire)
            && state.pip_subscribed.load(Ordering::Acquire)
        {
            mac_pip::update_frame_on_main(app, frame);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, state, frame);
    }
}

pub fn set_pip_paused(app: &AppHandle<Wry>, paused: bool) {
    let _ = (app, paused);
}

pub fn hide_pip_preview(app: &AppHandle<Wry>, state: &AppUiState) {
    #[cfg(target_os = "macos")]
    {
        state.engine.preview_hub().set_zoomed_target(None);
        if state.pip_subscribed.swap(false, Ordering::AcqRel) {
            state.engine.spawn_dispatch(DaemonRequest::SetPreviewSubscription {
                target: None,
                enabled: false,
            });
        }
        mac_pip::hide_on_main(app);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, state);
    }
}

pub fn toggle_pip_enabled_impl(app: &AppHandle<Wry>, state: &AppUiState) -> bool {
    let next = !state.pip_enabled.load(Ordering::Acquire);
    state.pip_enabled.store(next, Ordering::Release);
    if !next {
        hide_pip_preview(app, state);
    }
    if let Some(tray) = state
        .tray
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        tray.set_pip_enabled(next);
    }
    next
}

pub fn tick_handoff_impl(app: &AppHandle<Wry>, state: &AppUiState) {
    let (expired, target_kind) = {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        let expired = guard
            .handoff_flow
            .cancel_if_expired(anycu_core::permissions::DEFAULT_HANDOFF_TIMEOUT);
        (expired, guard.handoff_flow.target_kind)
    };
    if expired {
        hide_permission_guide_window(app);
        return;
    }
    let Some(target_kind) = target_kind else {
        return;
    };
    let active = state.engine.desktop_backend().is_system_settings_active();
    let granted = state.engine.check_permissions().is_granted(target_kind);

    let show_kind = {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        guard.handoff_flow.should_show_guide(active, granted)
    };
    if let Some(kind) = show_kind {
        show_permission_guide_window(app, kind);
    }

    #[cfg(target_os = "macos")]
    if granted || !active {
        let app_for_update = app.clone();
        let _ = app.run_on_main_thread(move || {
            mac_guide::hide_if_visible_on_main(move |was_visible| {
                if was_visible && granted {
                    let st = app_for_update.state::<AppUiState>();
                    let snap = {
                        let mut guard = st.hud.lock().unwrap_or_else(|e| e.into_inner());
                        guard.missing_permission = None;
                        guard.state = anycu_core::HudStateKind::Idle;
                        guard.summary = "权限已授权，就绪".into();
                        guard
                            .visibility
                            .set_permission_alert(false, Instant::now());
                        guard.snapshot()
                    };
                    let _ = app_for_update.emit("anycu://hud-status", snap);
                }
            });
        });
    }
}

pub fn open_or_focus_dashboard(app: &AppHandle<Wry>, tab: Option<&str>) {
    if let Some(win) = app.get_webview_window("dashboard") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        if let Some(t) = tab {
            let _ = win.emit("anycu://select-tab", t);
        }
    }
}

pub fn emit_hud_status(app: &AppHandle<Wry>, state: &AppUiState) {
    let snap = {
        let guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot()
    };
    let _ = app.emit("anycu://hud-status", snap);
}

pub fn set_hud_expanded_impl(app: &AppHandle<Wry>, state: &AppUiState, expanded: bool) -> bool {
    let Some(hud_win) = app.get_webview_window("hud") else {
        return false;
    };
    let (changed, became_visible, active_target) = {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        if guard.visibility.expanded == expanded {
            return expanded;
        }
        let became_visible = guard.visibility.set_expanded(expanded, Instant::now());
        (true, became_visible, guard.active_target.clone())
    };
    if !changed {
        return expanded;
    }

    if became_visible {
        set_hud_visible_animated(&hud_win, true);
    }
    let target_height = if expanded {
        HUD_EXPANDED_HEIGHT
    } else {
        HUD_COLLAPSED_HEIGHT
    };
    resize_hud_anchored_top(&hud_win, HUD_WIDTH, target_height);

    state.engine.spawn_dispatch(DaemonRequest::SetPreviewSubscription {
        target: active_target,
        enabled: expanded,
    });
    emit_hud_status(app, state);
    expanded
}

pub fn toggle_hud_pinned_impl(app: &AppHandle<Wry>, state: &AppUiState) -> bool {
    let Some(hud_win) = app.get_webview_window("hud") else {
        return false;
    };
    let (pinned, vis, need_collapse) = {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        let was_expanded = guard.visibility.expanded;
        let (pinned, vis) = guard.visibility.toggle_pinned(Instant::now());
        (pinned, vis, !vis && was_expanded)
    };
    if need_collapse {
        set_hud_expanded_impl(app, state, false);
    }
    set_hud_visible_animated(&hud_win, vis);
    if let Some(tray) = state
        .tray
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        tray.set_hud_pinned(pinned);
    }
    emit_hud_status(app, state);
    pinned
}

pub fn preview_target_impl(app: &AppHandle<Wry>, state: &AppUiState, target: TargetId) {
    let Some(hud_win) = app.get_webview_window("hud") else {
        return;
    };
    let (became_visible, already_expanded) = {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_target = Some(target.clone());
        let became_visible = if !guard.visibility.visible {
            guard.visibility.on_work_activity(Instant::now())
        } else {
            false
        };
        (became_visible, guard.visibility.expanded)
    };
    if became_visible {
        set_hud_visible_animated(&hud_win, true);
    }
    if !already_expanded {
        set_hud_expanded_impl(app, state, true);
    } else {
        state.engine.spawn_dispatch(DaemonRequest::SetPreviewSubscription {
            target: Some(target),
            enabled: true,
        });
        emit_hud_status(app, state);
    }
}

pub fn encode_rgba_to_png_base64(width: u32, height: u32, rgba: Vec<u8>) -> Option<String> {
    if rgba.len() != (width as usize) * (height as usize) * 4 {
        return None;
    }
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(width, height, rgba)?;
    let mut png_bytes = Vec::new();
    let encoder = PngEncoder::new_with_quality(
        Cursor::new(&mut png_bytes),
        CompressionType::Fast,
        FilterType::Sub,
    );
    encoder
        .write_image(
            img.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
    Some(BASE64.encode(png_bytes))
}

#[tauri::command]
pub fn get_bootstrap_state(state: State<'_, AppUiState>) -> BootstrapState {
    let current_exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("anycu"));
    let exe_path = current_exe.display().to_string();
    let mcp_config_json = render_universal_mcp_config_json(&current_exe);
    let ipc_socket = if cfg!(windows) {
        "anycu-daemon.sock".to_string()
    } else {
        default_ipc_socket_path().display().to_string()
    };
    let permissions = state.engine.check_permissions();
    let browsers = state
        .engine
        .detect_browsers()
        .into_iter()
        .map(BrowserSummaryDto::from)
        .collect();
    let hud_snap = state
        .hud
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot();
    BootstrapState {
        is_macos: cfg!(target_os = "macos"),
        current_version: env!("CARGO_PKG_VERSION").to_string(),
        exe_path,
        ipc_socket,
        paused: hud_snap.paused,
        privacy_curtain: state.engine.is_privacy_curtain_active(),
        hud_state: hud_snap.state,
        summary: hud_snap.summary.clone(),
        permissions,
        browsers,
        mobile: MobileEnvironmentStatus::default(),
        mcp_config_json,
        hud: hud_snap,
    }
}

#[tauri::command]
pub async fn refresh_targets(state: State<'_, AppUiState>) -> Result<TargetsPayload, String> {
    let resp = state
        .engine
        .dispatch(DaemonRequest::ListTargets { running_only: true })
        .await;
    let (targets, mobile) = match resp {
        DaemonResponse::Targets {
            targets, mobile, ..
        } => (targets, mobile.unwrap_or_default()),
        _ => (Vec::new(), MobileEnvironmentStatus::default()),
    };
    let browsers = state
        .engine
        .detect_browsers()
        .into_iter()
        .map(BrowserSummaryDto::from)
        .collect();
    Ok(TargetsPayload {
        targets,
        browsers,
        mobile,
    })
}

#[tauri::command]
pub fn recheck_permissions(
    app: AppHandle<Wry>,
    state: State<'_, AppUiState>,
) -> RecheckPermissionsPayload {
    let permissions = state.engine.check_permissions();
    let browsers = state
        .engine
        .detect_browsers()
        .into_iter()
        .map(BrowserSummaryDto::from)
        .collect();
    state
        .engine
        .emit_hud(HudEvent::PermissionsUpdated(permissions.clone()));
    let _ = app.emit("anycu://permissions-updated", permissions.clone());
    RecheckPermissionsPayload {
        permissions,
        browsers,
    }
}

#[tauri::command]
pub async fn probe_permission(
    state: State<'_, AppUiState>,
    kind: PermissionKind,
) -> Result<ProbeResultPayload, String> {
    let (ok, detail) = state.engine.probe_permission_live(kind).await;
    Ok(ProbeResultPayload { kind, ok, detail })
}

#[tauri::command]
pub async fn probe_all_permissions(
    state: State<'_, AppUiState>,
) -> Result<Vec<ProbeResultPayload>, String> {
    let mut out = Vec::with_capacity(3);
    for kind in [
        PermissionKind::Accessibility,
        PermissionKind::ScreenRecording,
        PermissionKind::ChromeRemoteDebugging,
    ] {
        let (ok, detail) = state.engine.probe_permission_live(kind).await;
        out.push(ProbeResultPayload { kind, ok, detail });
    }
    Ok(out)
}

#[tauri::command]
pub async fn connect_native_browser(
    state: State<'_, AppUiState>,
) -> Result<BrowserActionResult, String> {
    browser_connect_or_stealth(&state.engine, false).await
}

#[tauri::command]
pub async fn launch_stealth_browser(
    state: State<'_, AppUiState>,
) -> Result<BrowserActionResult, String> {
    browser_connect_or_stealth(&state.engine, true).await
}

async fn browser_connect_or_stealth(
    engine: &Arc<AnyCuEngine>,
    stealth: bool,
) -> Result<BrowserActionResult, String> {
    let res = if stealth {
        engine.launch_stealth_browser().await
    } else {
        engine.connect_native_browser().await
    };
    let resp = engine
        .dispatch(DaemonRequest::ListTargets { running_only: true })
        .await;
    let targets = match resp {
        DaemonResponse::Targets { targets, .. } => targets,
        _ => Vec::new(),
    };
    let browsers = engine
        .detect_browsers()
        .into_iter()
        .map(BrowserSummaryDto::from)
        .collect();
    let (ok, detail) = match res {
        Ok((bid, tab_count)) if bid == "chrome-stealth" => (
            true,
            format!("已启动免弹窗隐身浏览器（{bid} · {tab_count} 个标签页，永久免确认 ✓）"),
        ),
        Ok((bid, tab_count)) => (
            true,
            format!("已建立 Chrome 长连接（{bid} · {tab_count} 个标签页；守护进程运行期间不再弹窗 ✓）"),
        ),
        Err(e) => (false, format!("浏览器接入失败：{e}")),
    };
    let permissions = engine.check_permissions();
    engine.emit_hud(HudEvent::PermissionsUpdated(permissions));
    Ok(BrowserActionResult {
        ok,
        detail,
        targets,
        browsers,
    })
}

#[tauri::command]
pub async fn connect_mobile_adb(
    state: State<'_, AppUiState>,
    address: String,
) -> Result<MobileUiActionResult, String> {
    let addr = address.trim().to_string();
    if addr.is_empty() {
        return Err("请输入 ADB 地址（例如 127.0.0.1:5555）".into());
    }
    dispatch_mobile_ui_action(
        &state.engine,
        MobileAction::Connect {
            address: addr.clone(),
        },
        &format!("已连接 ADB 设备 {addr}"),
        "ADB 连接失败",
    )
    .await
}

#[tauri::command]
pub async fn disconnect_mobile_device(
    state: State<'_, AppUiState>,
    address: String,
) -> Result<MobileUiActionResult, String> {
    let addr = address.trim().to_string();
    if addr.is_empty() {
        return Err("设备标识不能为空".into());
    }
    dispatch_mobile_ui_action(
        &state.engine,
        MobileAction::Disconnect {
            address: addr.clone(),
        },
        &format!("已断开移动设备 {addr}"),
        "断开设备失败",
    )
    .await
}

#[tauri::command]
pub async fn launch_mobile_emulator(
    state: State<'_, AppUiState>,
    name: String,
    platform: Option<MobilePlatform>,
) -> Result<MobileUiActionResult, String> {
    let emu_name = name.trim().to_string();
    if emu_name.is_empty() {
        return Err("模拟器名称不能为空".into());
    }
    dispatch_mobile_ui_action(
        &state.engine,
        MobileAction::LaunchEmulator {
            name: emu_name.clone(),
            platform,
            headless: None,
        },
        &format!("已发起启动模拟器 {emu_name}"),
        "启动模拟器失败",
    )
    .await
}

async fn dispatch_mobile_ui_action(
    engine: &Arc<AnyCuEngine>,
    mobile_action: MobileAction,
    ok_fallback: &str,
    err_prefix: &str,
) -> Result<MobileUiActionResult, String> {
    let action_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile { mobile_action },
        })
        .await;
    let (ok, detail) = match action_resp {
        DaemonResponse::Action(receipt) => {
            if receipt.ok {
                let msg = receipt
                    .delivery_note
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| ok_fallback.to_string());
                (true, msg)
            } else {
                let msg = receipt
                    .delivery_note
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| err_prefix.to_string());
                (false, format!("{err_prefix}：{msg}"))
            }
        }
        DaemonResponse::Error { message, .. } => (false, format!("{err_prefix}：{message}")),
        _ => (false, format!("{err_prefix}：守护进程返回意外响应")),
    };

    let targets_resp = engine
        .dispatch(DaemonRequest::ListTargets { running_only: true })
        .await;
    let (targets, mobile) = match targets_resp {
        DaemonResponse::Targets {
            targets, mobile, ..
        } => (targets, mobile.unwrap_or_default()),
        _ => (Vec::new(), MobileEnvironmentStatus::default()),
    };

    Ok(MobileUiActionResult {
        ok,
        detail,
        targets,
        mobile,
    })
}

#[tauri::command]
pub fn get_mcp_config_for_client(client: String) -> Result<String, String> {
    let current_exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("anycu"));
    render_mcp_config_for_client_str(&client, &current_exe)
}

#[tauri::command]
pub fn open_permission_settings(state: State<'_, AppUiState>, kind: PermissionKind) {
    let _ = state.engine.desktop_backend().open_permission_settings(kind);
}

#[tauri::command]
pub fn open_permission_guide(app: AppHandle<Wry>, kind: PermissionKind) {
    show_permission_guide_window(&app, kind);
}

#[tauri::command]
pub fn request_permission(
    app: AppHandle<Wry>,
    state: State<'_, AppUiState>,
    kind: PermissionKind,
    reset_stale: Option<bool>,
) -> RecheckPermissionsPayload {
    match kind {
        PermissionKind::ChromeRemoteDebugging => {
            let _ = state.engine.desktop_backend().open_permission_settings(kind);
            show_permission_guide_window(&app, kind);
        }
        PermissionKind::Accessibility | PermissionKind::ScreenRecording => {
            #[cfg(target_os = "macos")]
            if reset_stale.unwrap_or(false) && kind == PermissionKind::Accessibility {
                let _ = anycu_platform::macos::permissions::reset_own_accessibility_tcc();
            }
            let _ = reset_stale;
            let granted = state.engine.desktop_backend().request_system_permission(kind);
            if !granted {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                match kind {
                    PermissionKind::Accessibility => guard.has_requested_ax = true,
                    PermissionKind::ScreenRecording => guard.has_requested_screen = true,
                    PermissionKind::ChromeRemoteDebugging => {}
                }
                guard.handoff_flow.wait_for_settings(kind);
            }
        }
    }
    recheck_permissions(app, state)
}

#[tauri::command]
pub fn reveal_app_in_finder() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        anycu_platform::macos::permissions::reveal_current_app_in_finder()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn trigger_hud_permission_guide(
    app: AppHandle<Wry>,
    state: State<'_, AppUiState>,
    kind: PermissionKind,
) {
    let granted = state.engine.check_permissions().is_granted(kind);
    let action = {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        let has_req = match kind {
            PermissionKind::Accessibility => {
                let prev = guard.has_requested_ax;
                guard.has_requested_ax = true;
                prev
            }
            PermissionKind::ScreenRecording => {
                let prev = guard.has_requested_screen;
                guard.has_requested_screen = true;
                prev
            }
            PermissionKind::ChromeRemoteDebugging => false,
        };
        guard.handoff_flow.begin_check(kind, granted, has_req)
    };

    match action {
        PermissionHandoffAction::Proceed => {
            {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                guard.missing_permission = None;
                guard
                    .visibility
                    .set_permission_alert(false, Instant::now());
            }
            emit_hud_status(&app, &state);
        }
        PermissionHandoffAction::RequestSystemPermission => {
            let _ = state.engine.desktop_backend().request_system_permission(kind);
        }
        PermissionHandoffAction::OfferSettings => {
            {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                guard.handoff_flow.wait_for_settings(kind);
            }
            if state
                .engine
                .desktop_backend()
                .open_permission_settings(kind)
                .is_err()
            {
                let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
                guard.handoff_flow.cancel_handoff();
                return;
            }
            show_permission_guide_window(&app, kind);
        }
    }
}

#[tauri::command]
pub fn toggle_pause(state: State<'_, AppUiState>) -> bool {
    let next = {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused = !guard.paused;
        guard.paused
    };
    state
        .engine
        .spawn_dispatch(DaemonRequest::SetPaused { paused: next });
    next
}

#[tauri::command]
pub fn emergency_stop(state: State<'_, AppUiState>) {
    {
        let mut guard = state.hud.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused = true;
    }
    state.engine.spawn_dispatch(DaemonRequest::EmergencyStop);
}

#[tauri::command]
pub fn copy_text(text: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
        use objc2_foundation::NSString;

        let pb = NSPasteboard::generalPasteboard();
        // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
        let string_type = unsafe { NSPasteboardTypeString };
        pb.clearContents();
        let ns_text = NSString::from_str(&text);
        if pb.setString_forType(&ns_text, string_type) {
            return Ok(());
        }
        Err("failed to write clipboard".into())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
        Err("native clipboard copy is not supported on this platform; use browser clipboard fallback".into())
    }
}

#[tauri::command]
pub fn preview_target(app: AppHandle<Wry>, state: State<'_, AppUiState>, target: TargetId) {
    preview_target_impl(&app, &state, target);
}

#[tauri::command]
pub fn set_hud_expanded(
    app: AppHandle<Wry>,
    state: State<'_, AppUiState>,
    expanded: bool,
) -> bool {
    set_hud_expanded_impl(&app, &state, expanded)
}

#[tauri::command]
pub fn open_dashboard(app: AppHandle<Wry>, tab: Option<String>) {
    open_or_focus_dashboard(&app, tab.as_deref());
}

#[tauri::command]
pub fn hide_dashboard(app: AppHandle<Wry>) {
    if let Some(win) = app.get_webview_window("dashboard") {
        let _ = win.hide();
    }
}

#[tauri::command]
pub fn set_privacy_curtain(state: State<'_, AppUiState>, enabled: bool) -> bool {
    state
        .engine
        .spawn_dispatch(DaemonRequest::SetPrivacyCurtain { enabled });
    enabled
}

#[tauri::command]
pub fn trigger_curtain_relock(app: AppHandle<Wry>, state: State<'_, AppUiState>) {
    if let Some(win) = app.get_webview_window("curtain") {
        let _ = win.hide();
    }
    state
        .engine
        .spawn_dispatch(DaemonRequest::SetPrivacyCurtain { enabled: false });
    let _ = anycu_platform::wake::lock_screen_immediate();
}

#[tauri::command]
pub async fn check_for_updates() -> Result<anycu_daemon::updater::UpdateCheckResult, String> {
    anycu_daemon::updater::check_for_updates().await
}

#[tauri::command]
pub async fn install_update(
    state: State<'_, AppUiState>,
) -> Result<anycu_daemon::updater::UpdateApplyResult, String> {
    let check = anycu_daemon::updater::check_for_updates().await?;
    let res = anycu_daemon::updater::download_and_install_update(&check, false).await?;
    if res.updated
        && let Some(ref path) = res.installed_path
    {
        *state
            .pending_restart_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(std::path::PathBuf::from(path));
    }
    Ok(res)
}

#[tauri::command]
pub fn restart_app(app: AppHandle<Wry>, state: State<'_, AppUiState>) -> Result<(), String> {
    let pending_path = state
        .pending_restart_path
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let target_path = match pending_path {
        Some(p) => p,
        None => std::env::current_exe().map_err(|e| format!("failed to locate current_exe: {e}"))?,
    };
    #[cfg(target_os = "macos")]
    {
        let bundle = if target_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            && target_path.is_dir()
        {
            Some(target_path.clone())
        } else {
            anycu_daemon::updater::canonical_macos_app_bundle(&target_path)
        };
        if let Some(bundle) = bundle {
            std::process::Command::new("sh")
                .args([
                    "-c",
                    r#"i=0; while kill -0 "$2" 2>/dev/null && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i+1)); done; exec open -n -a "$1""#,
                    "_",
                ])
                .arg(&bundle)
                .arg(std::process::id().to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("failed to relaunch {}: {e}", bundle.display()))?;
            app.exit(0);
            return Ok(());
        }
    }
    let relaunch_exe = anycu_daemon::updater::resolve_relaunch_binary_path(&target_path);
    let deadline_ms = anycu_daemon::relaunch_deadline_unix_ms(std::time::Duration::from_millis(
        anycu_daemon::DEFAULT_RELAUNCH_WAIT_LOCK_MS,
    ));
    let mut cmd = std::process::Command::new(&relaunch_exe);
    cmd.env(
        anycu_daemon::RELAUNCH_DEADLINE_UNIX_MS_ENV,
        deadline_ms.to_string(),
    )
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn()
        .map_err(|e| format!("failed to relaunch {}: {e}", relaunch_exe.display()))?;
    app.exit(0);
    Ok(())
}
