use std::collections::{HashMap, HashSet};
use std::process::Child;
#[cfg(target_os = "windows")]
use std::sync::Arc;
use std::sync::Mutex;

#[cfg(target_os = "macos")]
use anycu_core::TargetId;
use anycu_core::{
    ActionErrorCode, ActionReceipt, ActionRequest, ChannelKind, ObservationMode, Rect, WindowInfo,
};
use async_trait::async_trait;

use crate::{DesktopObserveData, IsolatedWorkspaceProvider, PlatformError, WorkspaceInfo};

struct ManagedWorkspace {
    info: WorkspaceInfo,
    compositor_child: Option<Child>,
    children: Vec<Child>,
    #[allow(dead_code)]
    pids: Vec<u32>,
    #[cfg(target_os = "windows")]
    #[allow(dead_code)]
    win32_desktop: Option<crate::windows::win32::OwnedDesktop>,
    #[cfg(target_os = "windows")]
    win32_worker: Option<Arc<crate::windows::desktop_worker::DesktopWorker>>,
    #[cfg(target_os = "windows")]
    child_session_endpoint: Option<String>,
}

/// Cross-platform isolated background workspace manager (Channel 3):
/// - Windows: `CreateDesktopW` off-screen desktop (`EnumDesktopWindows` + `PrintWindow` + UIA + `PostMessageW`),
///   immune to host workstation lock screens.
/// - Linux: `weston --backend=headless` or `Xvfb` isolated display (`DISPLAY=...`).
/// - macOS: tracks isolated background-launched app processes (`open -g`) for `WorkspaceWindow` routing.
pub struct DefaultWorkspaceProvider {
    workspaces: Mutex<HashMap<String, ManagedWorkspace>>,
    creating: Mutex<HashSet<String>>,
    next_id: Mutex<u64>,
}

struct WorkspaceReservation<'a> {
    creating: &'a Mutex<HashSet<String>>,
    id: String,
    active: bool,
}

impl Drop for WorkspaceReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            self.creating
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.id);
        }
    }
}

impl Default for DefaultWorkspaceProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultWorkspaceProvider {
    pub fn new() -> Self {
        Self {
            workspaces: Mutex::new(HashMap::new()),
            creating: Mutex::new(HashSet::new()),
            next_id: Mutex::new(1),
        }
    }

    fn insert_reserved(&self, mut reservation: WorkspaceReservation<'_>, ws: ManagedWorkspace) {
        let mut workspaces = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        let mut creating = self.creating.lock().unwrap_or_else(|e| e.into_inner());
        workspaces.insert(reservation.id.clone(), ws);
        creating.remove(&reservation.id);
        reservation.active = false;
    }
}

#[async_trait]
impl IsolatedWorkspaceProvider for DefaultWorkspaceProvider {
    async fn list_workspaces(&self) -> Vec<WorkspaceInfo> {
        let guard = self.workspaces.lock().unwrap();
        guard.values().map(|w| w.info.clone()).collect()
    }

    async fn create_workspace(&self, name: Option<&str>) -> Result<WorkspaceInfo, PlatformError> {
        let reservation = {
            let mut seq = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
            let existing = self.workspaces.lock().unwrap_or_else(|e| e.into_inner());
            let mut creating = self.creating.lock().unwrap_or_else(|e| e.into_inner());
            let id = match name {
                Some(raw) => {
                    let id = sanitize_workspace_name(raw)?;
                    if existing.contains_key(&id) || creating.contains(&id) {
                        return Err(PlatformError::Internal(format!(
                            "workspace `{id}` already exists"
                        )));
                    }
                    id
                }
                None => loop {
                    let generated = format!("ws-{}", *seq);
                    *seq += 1;
                    if !existing.contains_key(&generated) && !creating.contains(&generated) {
                        break generated;
                    }
                },
            };
            creating.insert(id.clone());
            WorkspaceReservation {
                creating: &self.creating,
                id,
                active: true,
            }
        };
        let id = reservation.id.clone();

        #[cfg(target_os = "linux")]
        {
            if which_exists("weston") {
                let socket = format!("anycu-{id}");
                let child = std::process::Command::new("weston")
                    .args(["--backend=headless", &format!("--socket={socket}")])
                    .spawn()
                    .map_err(|e| PlatformError::Internal(format!("failed to start weston: {e}")))?;
                let info = WorkspaceInfo {
                    id: id.clone(),
                    backend: "weston-headless".into(),
                    display: socket,
                    pid: Some(child.id()),
                    isolated_display: true,
                    virtual_foreground: true,
                    note: None,
                };
                self.insert_reserved(
                    reservation,
                    ManagedWorkspace {
                        info: info.clone(),
                        compositor_child: Some(child),
                        children: Vec::new(),
                        pids: Vec::new(),
                    },
                );
                return Ok(info);
            }
            if which_exists("Xvfb") {
                let num = self.next_id.lock().map(|s| 90 + (*s % 50)).unwrap_or(91);
                let disp = format!(":{num}");
                let child = std::process::Command::new("Xvfb")
                    .args([&disp, "-screen", "0", "1440x900x24"])
                    .spawn()
                    .map_err(|e| PlatformError::Internal(format!("failed to start Xvfb: {e}")))?;
                let info = WorkspaceInfo {
                    id: id.clone(),
                    backend: "xvfb".into(),
                    display: disp,
                    pid: Some(child.id()),
                    isolated_display: true,
                    virtual_foreground: true,
                    note: None,
                };
                self.insert_reserved(
                    reservation,
                    ManagedWorkspace {
                        info: info.clone(),
                        compositor_child: Some(child),
                        children: Vec::new(),
                        pids: Vec::new(),
                    },
                );
                return Ok(info);
            }
            return Err(PlatformError::Internal(
                "install `weston` or `xvfb` to enable Linux isolated background workspaces".into(),
            ));
        }

        #[cfg(target_os = "windows")]
        {
            let cap = crate::windows::child_session::probe_child_session_support();
            let mode = crate::windows_logic::select_windows_workspace_mode(
                cap.policy_enabled,
                cap.active_child_session_id,
                cap.ipc_reachable,
            );
            if mode == crate::windows_logic::WindowsWorkspaceMode::ChildSession {
                let info = WorkspaceInfo {
                    id: id.clone(),
                    backend: mode.backend_id().into(),
                    display: format!(
                        "session:{}@{}",
                        cap.active_child_session_id.unwrap_or(0),
                        cap.ipc_endpoint
                    ),
                    pid: None,
                    isolated_display: true,
                    virtual_foreground: true,
                    note: None,
                };
                self.insert_reserved(
                    reservation,
                    ManagedWorkspace {
                        info: info.clone(),
                        compositor_child: None,
                        children: Vec::new(),
                        pids: Vec::new(),
                        win32_desktop: None,
                        win32_worker: None,
                        child_session_endpoint: Some(cap.ipc_endpoint),
                    },
                );
                return Ok(info);
            }

            let desk_name = format!("anycu_{id}");
            let desk = crate::windows::win32::create_isolated_desktop(&desk_name)?;
            let worker = Arc::new(crate::windows::desktop_worker::DesktopWorker::spawn(&desk_name)?);
            let info = WorkspaceInfo {
                id: id.clone(),
                backend: mode.backend_id().into(),
                display: desk_name,
                pid: None,
                isolated_display: true,
                virtual_foreground: true,
                note: None,
            };
            self.insert_reserved(
                reservation,
                ManagedWorkspace {
                    info: info.clone(),
                    compositor_child: None,
                    children: Vec::new(),
                    pids: Vec::new(),
                    win32_desktop: Some(desk),
                    win32_worker: Some(worker),
                    child_session_endpoint: None,
                },
            );
            return Ok(info);
        }

        #[cfg(target_os = "macos")]
        {
            let info = WorkspaceInfo {
                id: id.clone(),
                backend: "macos-bg-session".into(),
                display: id.clone(),
                pid: None,
                isolated_display: false,
                virtual_foreground: false,
                note: Some(
                    "macOS workspace groups background PIDs without an isolated virtual display or independent foreground focus; prefer coordinate/bg_msg clicks or Stealth CDP for apps ignoring background input."
                        .into(),
                ),
            };
            self.insert_reserved(
                reservation,
                ManagedWorkspace {
                    info: info.clone(),
                    compositor_child: None,
                    children: Vec::new(),
                    pids: Vec::new(),
                },
            );
            Ok(info)
        }
    }

    async fn launch_in_workspace(
        &self,
        workspace_id: &str,
        command: &str,
        args: &[String],
    ) -> Result<(), PlatformError> {
        let (backend, display) = {
            let guard = self.workspaces.lock().unwrap();
            let ws = guard
                .get(workspace_id)
                .ok_or_else(|| PlatformError::NotFound(format!("workspace {workspace_id}")))?;
            (ws.info.backend.clone(), ws.info.display.clone())
        };

        #[cfg(target_os = "linux")]
        {
            let _ = &backend;
            let mut cmd = std::process::Command::new(command);
            cmd.args(args);
            if backend == "weston-headless" {
                cmd.env("WAYLAND_DISPLAY", &display);
            } else {
                cmd.env("DISPLAY", &display);
            }
            let child = cmd
                .spawn()
                .map_err(|e| PlatformError::Internal(format!("spawn in workspace failed: {e}")))?;
            let pid = child.id();
            let mut guard = self.workspaces.lock().unwrap();
            if let Some(ws) = guard.get_mut(workspace_id) {
                ws.pids.push(pid);
                ws.children.push(child);
            }
            return Ok(());
        }

        #[cfg(target_os = "windows")]
        {
            let _ = &backend;
            let mut parts = Vec::with_capacity(args.len() + 1);
            parts.push(quote_windows_arg(command));
            for arg in args {
                parts.push(quote_windows_arg(arg));
            }
            let cmd_line = parts.join(" ");
            let ep_opt = {
                let guard = self.workspaces.lock().unwrap();
                guard
                    .get(workspace_id)
                    .and_then(|w| w.child_session_endpoint.clone())
            };
            if let Some(ep) = ep_opt {
                let req = anycu_core::DaemonRequest::LaunchApp {
                    app_id: cmd_line,
                    isolated: false,
                };
                let _ = tokio::task::spawn_blocking(move || {
                    crate::windows::child_session::send_child_session_rpc(&ep, &req)
                })
                .await
                .map_err(|e| PlatformError::Internal(e.to_string()))??;
                return Ok(());
            }
            let spawned_pid =
                crate::windows::win32::launch_app_no_activate(&cmd_line, Some(&display))?;
            if let Some(pid) = spawned_pid
                && let Some(ws) = self.workspaces.lock().unwrap().get_mut(workspace_id)
            {
                ws.pids.push(pid);
                ws.info.pid = Some(pid);
            }
            return Ok(());
        }

        #[cfg(target_os = "macos")]
        {
            let _ = (&backend, &display);
            let child = std::process::Command::new(command)
                .args(args)
                .spawn()
                .map_err(|e| PlatformError::Internal(format!("spawn in workspace failed: {e}")))?;
            let pid = child.id();
            let mut guard = self.workspaces.lock().unwrap();
            if let Some(ws) = guard.get_mut(workspace_id) {
                ws.pids.push(pid);
                ws.info.pid = Some(pid);
                ws.children.push(child);
            }
            Ok(())
        }
    }

    async fn stop_workspace(&self, workspace_id: &str) -> Result<(), PlatformError> {
        let mut ws = {
            let mut guard = self.workspaces.lock().unwrap();
            let Some(ws) = guard.remove(workspace_id) else {
                return Err(PlatformError::NotFound(format!("workspace {workspace_id}")));
            };
            ws
        };
        for mut ch in ws.children.drain(..) {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        if let Some(mut comp) = ws.compositor_child.take() {
            let _ = comp.kill();
            let _ = comp.wait();
        }
        drop(ws);
        Ok(())
    }

    async fn list_workspace_windows(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<WindowInfo>, PlatformError> {
        let (_backend, _display, _pids) = {
            let guard = self.workspaces.lock().unwrap();
            let ws = guard
                .get(workspace_id)
                .ok_or_else(|| PlatformError::NotFound(format!("workspace {workspace_id}")))?;
            (ws.info.backend.clone(), ws.info.display.clone(), ws.pids.clone())
        };

        #[cfg(target_os = "windows")]
        {
            let ws_id = workspace_id.to_string();
            let (worker_opt, ep_opt) = {
                let guard = self.workspaces.lock().unwrap();
                let ws = guard
                    .get(workspace_id)
                    .ok_or_else(|| PlatformError::NotFound(format!("workspace {workspace_id}")))?;
                (ws.win32_worker.clone(), ws.child_session_endpoint.clone())
            };
            if let Some(ep) = ep_opt {
                let resp = tokio::task::spawn_blocking(move || {
                    crate::windows::child_session::send_child_session_rpc(
                        &ep,
                        &anycu_core::DaemonRequest::ListTargets { running_only: true },
                    )
                })
                .await
                .map_err(|e| PlatformError::Internal(e.to_string()))??;
                if let anycu_core::DaemonResponse::Targets { targets, .. } = resp {
                    return Ok(targets
                        .into_iter()
                        .filter_map(|t| match t.target {
                            anycu_core::TargetId::DesktopWindow { window_id, .. } => {
                                Some(WindowInfo {
                                    target: anycu_core::TargetId::WorkspaceWindow {
                                        workspace_id: ws_id.clone(),
                                        window_id,
                                    },
                                    app_name: t.label,
                                    title: t.title,
                                    bounds: t.bounds.unwrap_or(Rect {
                                        x: 0.0,
                                        y: 0.0,
                                        width: 800.0,
                                        height: 600.0,
                                    }),
                                    is_minimized: t.is_minimized,
                                    is_focused: false,
                                })
                            }
                            _ => None,
                        })
                        .collect());
                }
                return Ok(Vec::new());
            }
            if let Some(worker) = worker_opt {
                return worker
                    .run(move || crate::windows::win32::list_windows_on_desktop(&_display, &ws_id))
                    .await?;
            }
            return tokio::task::spawn_blocking(move || {
                crate::windows::win32::list_windows_on_desktop(&_display, &ws_id)
            })
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        }

        #[cfg(target_os = "linux")]
        {
            if _backend == "xvfb" {
                let ws_id = workspace_id.to_string();
                return tokio::task::spawn_blocking(move || {
                    crate::linux::x11::list_x11_windows(Some(&_display), None, Some(&ws_id))
                })
                .await
                .map_err(|e| PlatformError::Internal(e.to_string()))?;
            }
            return Ok(Vec::new());
        }

        #[cfg(target_os = "macos")]
        {
            let wins = tokio::task::spawn_blocking(move || crate::macos::apps::list_windows(None))
                .await
                .map_err(|e| PlatformError::Internal(e.to_string()))??;
            Ok(wins
                .into_iter()
                .filter(|w| match w.target {
                    TargetId::DesktopWindow { pid, .. } => _pids.contains(&pid),
                    _ => false,
                })
                .map(|mut w| {
                    let wid = match w.target {
                        TargetId::DesktopWindow { window_id, .. } => window_id,
                        _ => 0,
                    };
                    w.target = TargetId::WorkspaceWindow {
                        workspace_id: workspace_id.to_string(),
                        window_id: wid,
                    };
                    w
                })
                .collect())
        }
    }

    async fn observe_workspace_window(
        &self,
        workspace_id: &str,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
    ) -> Result<DesktopObserveData, PlatformError> {
        let _ = &mode;
        let (_backend, _display, _pids) = {
            let guard = self.workspaces.lock().unwrap();
            let ws = guard
                .get(workspace_id)
                .ok_or_else(|| PlatformError::NotFound(format!("workspace {workspace_id}")))?;
            (ws.info.backend.clone(), ws.info.display.clone(), ws.pids.clone())
        };

        #[cfg(target_os = "windows")]
        {
            let (worker_opt, ep_opt) = {
                let guard = self.workspaces.lock().unwrap();
                let ws = guard
                    .get(workspace_id)
                    .ok_or_else(|| PlatformError::NotFound(format!("workspace {workspace_id}")))?;
                (ws.win32_worker.clone(), ws.child_session_endpoint.clone())
            };
            if let Some(ep) = ep_opt {
                let resp = tokio::task::spawn_blocking(move || {
                    crate::windows::child_session::send_child_session_rpc(
                        &ep,
                        &anycu_core::DaemonRequest::Observe {
                            target: anycu_core::TargetId::DesktopWindow {
                                app_id: "child-session".into(),
                                pid: 0,
                                window_id,
                            },
                            mode,
                            view: Default::default(),
                            filter: None,
                            rect: crop,
                            disable_diff: true,
                            offset: 0,
                            limit: 120,
                            fast_jpeg: false,
                            include_ocr: None,
                            som: false,
                            include_offscreen: None,
                            wait_for_ms: None,
                            wait_gone: false,
                        },
                    )
                })
                .await
                .map_err(|e| PlatformError::Internal(e.to_string()))??;
                if let anycu_core::DaemonResponse::Observed(obs) = resp {
                    let png_bytes = obs.image_png_base64.and_then(|b64| {
                        use base64::Engine as _;
                        base64::engine::general_purpose::STANDARD.decode(b64).ok()
                    });
                    return Ok(DesktopObserveData {
                        capture: None,
                        tree: obs.tree,
                        png_bytes,
                        image_mime: obs.image_mime,
                        rgba_bytes: None,
                        width: obs.image_width.unwrap_or(0),
                        height: obs.image_height.unwrap_or(0),
                        screen_locked: obs.screen_locked,
                        window_minimized: obs.window_minimized,
                        timings: None,
                    });
                }
                return Err(PlatformError::Internal(
                    "unexpected child-session observe response".into(),
                ));
            }
            if let Some(worker) = worker_opt {
                return worker
                    .run(move || {
                        crate::windows::win32::observe_window_on_current_thread_sync(
                            window_id,
                            mode,
                            crop,
                            false,
                            crate::DesktopObserveOptions::default(),
                            false,
                        )
                    })
                    .await?;
            }
            return tokio::task::spawn_blocking(move || {
                crate::windows::win32::observe_window_with_options_sync(
                    window_id,
                    mode,
                    crop,
                    false,
                    crate::DesktopObserveOptions::default(),
                    false,
                )
            })
            .await
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        }

        #[cfg(target_os = "linux")]
        {
            if _backend == "xvfb" {
                let (png, rgba, width, height) = tokio::task::spawn_blocking(move || {
                    crate::linux::x11::capture_x11_window(Some(&_display), window_id, crop, false)
                })
                .await
                .map_err(|e| PlatformError::Internal(e.to_string()))??;
                return Ok(DesktopObserveData {
                    capture: None,
                    tree: None,
                    png_bytes: Some(png),
                    image_mime: Some("image/png".into()),
                    rgba_bytes: rgba,
                    width,
                    height,
                    screen_locked: false,
                    window_minimized: false,
                    timings: None,
                });
            }
            return Err(PlatformError::BackgroundDeliveryUnsupported(
                "Wayland headless window capture requires Xvfb display mode".into(),
            ));
        }

        #[cfg(target_os = "macos")]
        {
            let pid = _pids
                .first()
                .copied()
                .ok_or_else(|| PlatformError::NotFound("no running process in workspace".into()))?;
            let backend = crate::macos::MacOsBackend::new();
            use crate::DesktopBackend;
            backend
                .observe_window(pid, window_id, mode, crop, false)
                .await
        }
    }

    async fn execute_workspace_action(
        &self,
        workspace_id: &str,
        req: &ActionRequest,
        resolved_backend_key: Option<&str>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        let info_opt = {
            let guard = self.workspaces.lock().unwrap();
            guard
                .get(workspace_id)
                .map(|w| (w.info.backend.clone(), w.info.display.clone(), w.pids.clone()))
        };
        let Some((_backend, _display, _pids)) = info_opt else {
            return ActionReceipt::failure(
                ChannelKind::Isolated,
                0,
                ActionErrorCode::TargetNotFound,
                format!("workspace {workspace_id} not found"),
            );
        };

        #[cfg(target_os = "windows")]
        {
            let (worker_opt, ep_opt) = {
                let guard = self.workspaces.lock().unwrap();
                guard
                    .get(workspace_id)
                    .map(|w| (w.win32_worker.clone(), w.child_session_endpoint.clone()))
                    .unwrap_or((None, None))
            };
            if let Some(ep) = ep_opt {
                let rewritten = rewrite_workspace_target_to_desktop(req, 0);
                let rpc_res = tokio::task::spawn_blocking(move || {
                    crate::windows::child_session::send_child_session_rpc(
                        &ep,
                        &anycu_core::DaemonRequest::ExecuteAction { request: rewritten },
                    )
                })
                .await;
                return match rpc_res {
                    Ok(Ok(anycu_core::DaemonResponse::Action(mut r))) => {
                        r.channel = ChannelKind::Isolated;
                        r
                    }
                    Ok(Ok(anycu_core::DaemonResponse::Error { message, .. })) => {
                        ActionReceipt::failure(
                            ChannelKind::Isolated,
                            0,
                            ActionErrorCode::BackgroundDeliveryUnsupported,
                            message,
                        )
                    }
                    Ok(Ok(_)) => ActionReceipt::failure(
                        ChannelKind::Isolated,
                        0,
                        ActionErrorCode::InternalError,
                        "unexpected child-session action response",
                    ),
                    Ok(Err(e)) => ActionReceipt::failure(
                        ChannelKind::Isolated,
                        0,
                        ActionErrorCode::BackgroundDeliveryUnsupported,
                        e.to_string(),
                    ),
                    Err(e) => ActionReceipt::failure(
                        ChannelKind::Isolated,
                        0,
                        ActionErrorCode::InternalError,
                        e.to_string(),
                    ),
                };
            }

            let req_clone = req.clone();
            let key_owned = resolved_backend_key.map(ToString::to_string);
            let res = if let Some(worker) = worker_opt {
                worker
                    .run(move || {
                        crate::windows::execute_sync(
                            &req_clone,
                            key_owned.as_deref(),
                            resolved_rect,
                        )
                    })
                    .await
            } else {
                tokio::task::spawn_blocking(move || {
                    crate::windows::execute_sync(&req_clone, key_owned.as_deref(), resolved_rect)
                })
                .await
                .map_err(|e| PlatformError::Internal(e.to_string()))
            };
            return match res {
                Ok(Ok((_, verified, note))) => {
                    let mut r = ActionReceipt::success(ChannelKind::Isolated, 0, verified);
                    r.delivery_note = note;
                    r
                }
                Ok(Err(PlatformError::ObservationChanged(msg))) => ActionReceipt::failure(
                    ChannelKind::Isolated,
                    0,
                    ActionErrorCode::StaleScreenshot,
                    msg,
                ),
                Ok(Err(e)) => ActionReceipt::failure(
                    ChannelKind::Isolated,
                    0,
                    ActionErrorCode::BackgroundDeliveryUnsupported,
                    e.to_string(),
                ),
                Err(e) => ActionReceipt::failure(
                    ChannelKind::Isolated,
                    0,
                    ActionErrorCode::InternalError,
                    e.to_string(),
                ),
            };
        }

        #[cfg(target_os = "linux")]
        {
            return match crate::linux::execute_on_display(
                Some(&_display),
                req,
                resolved_backend_key,
                resolved_rect,
            )
            .await
            {
                Ok((_, note)) => {
                    let mut r = ActionReceipt::success(ChannelKind::Isolated, 0, true);
                    r.delivery_note = note;
                    r
                }
                Err(e) => ActionReceipt::failure(
                    ChannelKind::Isolated,
                    0,
                    ActionErrorCode::BackgroundDeliveryUnsupported,
                    e.to_string(),
                ),
            };
        }

        #[cfg(target_os = "macos")]
        {
            let _ = (&_backend, &_display);
            let pid = _pids.first().copied().unwrap_or(0);
            let mapped_req = rewrite_workspace_target_to_desktop(req, pid);
            let backend = crate::macos::MacOsBackend::new();
            use crate::DesktopBackend;
            let mut receipt = backend
                .execute_action(&mapped_req, resolved_backend_key, resolved_rect)
                .await;
            receipt.channel = ChannelKind::Isolated;
            receipt
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn rewrite_workspace_target_to_desktop(req: &ActionRequest, pid: u32) -> ActionRequest {
    let map_t = |t: &anycu_core::TargetId| -> anycu_core::TargetId {
        match t {
            anycu_core::TargetId::WorkspaceWindow {
                workspace_id,
                window_id,
            } => anycu_core::TargetId::DesktopWindow {
                app_id: workspace_id.clone(),
                pid,
                window_id: *window_id,
            },
            other => other.clone(),
        }
    };
    match req.clone() {
        ActionRequest::Click {
            target,
            locator,
            button,
            count,
            hold_ms,
            channel_pref,
        } => ActionRequest::Click {
            target: map_t(&target),
            locator,
            button,
            count,
            hold_ms,
            channel_pref,
        },
        ActionRequest::TypeText {
            target,
            locator,
            text,
            clear,
            submit,
        } => ActionRequest::TypeText {
            target: map_t(&target),
            locator,
            text,
            clear,
            submit,
        },
        ActionRequest::SetValue {
            target,
            locator,
            value,
            autosubmit,
        } => ActionRequest::SetValue {
            target: map_t(&target),
            locator,
            value,
            autosubmit,
        },
        ActionRequest::Paste {
            target,
            locator,
            text,
            format,
        } => ActionRequest::Paste {
            target: map_t(&target),
            locator,
            text,
            format,
        },
        ActionRequest::PressKey { target, keys } => ActionRequest::PressKey {
            target: map_t(&target),
            keys,
        },
        ActionRequest::Scroll {
            target,
            locator,
            page,
            dx,
            dy,
            channel_pref,
        } => ActionRequest::Scroll {
            target: map_t(&target),
            locator,
            page,
            dx,
            dy,
            channel_pref,
        },
        ActionRequest::Select {
            target,
            locator,
            value,
        } => ActionRequest::Select {
            target: map_t(&target),
            locator,
            value,
        },
        ActionRequest::Drag {
            target,
            from,
            to,
            screenshot_id,
            steps,
            channel_pref,
        } => ActionRequest::Drag {
            target: map_t(&target),
            from,
            to,
            screenshot_id,
            steps,
            channel_pref,
        },
        other => other,
    }
}

pub fn sanitize_workspace_name(raw: &str) -> Result<String, PlatformError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PlatformError::Internal(
            "workspace name must not be empty".into(),
        ));
    }
    if trimmed == "."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return Err(PlatformError::Internal(format!(
            "invalid workspace name `{trimmed}`: must not be '.', or contain '/', '\\', '..', or NUL"
        )));
    }
    Ok(trimmed.to_string())
}

/// Quotes a single command or argument following Win32 `CommandLineToArgvW` rules.
#[cfg(any(target_os = "windows", test))]
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
            }
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(target_os = "linux")]
fn which_exists(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(bin).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_windows_arg_matches_command_line_to_argv_rules() {
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(quote_windows_arg("notepad.exe"), "notepad.exe");
        assert_eq!(
            quote_windows_arg(r"C:\Program Files\App\app.exe"),
            "\"C:\\Program Files\\App\\app.exe\""
        );
        assert_eq!(
            quote_windows_arg(r#"say "hi""#),
            "\"say \\\"hi\\\"\""
        );
        assert_eq!(
            quote_windows_arg(r"C:\dir with space\"),
            "\"C:\\dir with space\\\\\""
        );
        assert_eq!(
            quote_windows_arg(r#"a\"b"#),
            "\"a\\\\\\\"b\""
        );
    }

    #[test]
    fn sanitize_workspace_name_rejects_traversal_and_separators() {
        assert_eq!(sanitize_workspace_name("ws-1").unwrap(), "ws-1");
        assert_eq!(sanitize_workspace_name("  agent_2  ").unwrap(), "agent_2");
        assert!(sanitize_workspace_name("").is_err());
        assert!(sanitize_workspace_name("   ").is_err());
        assert!(sanitize_workspace_name(".").is_err());
        assert!(sanitize_workspace_name("a/b").is_err());
        assert!(sanitize_workspace_name(r"a\b").is_err());
        assert!(sanitize_workspace_name("../escape").is_err());
        assert!(sanitize_workspace_name("a..b").is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn create_workspace_skips_named_collision_and_prevents_concurrent_overwrite() {
        let provider = std::sync::Arc::new(DefaultWorkspaceProvider::new());

        let first = provider.create_workspace(Some("ws-1")).await.unwrap();
        assert_eq!(first.id, "ws-1");
        let auto = provider.create_workspace(None).await.unwrap();
        assert_eq!(auto.id, "ws-2");

        let dup_err = provider.create_workspace(Some("ws-1")).await;
        assert!(dup_err.is_err());

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let p = std::sync::Arc::clone(&provider);
            tasks.push(tokio::spawn(async move { p.create_workspace(Some("race")).await }));
        }
        let mut ok_count = 0usize;
        for t in tasks {
            if t.await.unwrap().is_ok() {
                ok_count += 1;
            }
        }
        assert_eq!(ok_count, 1);
        assert!(provider.creating.lock().unwrap().is_empty());
    }
}
