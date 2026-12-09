use std::sync::Arc;
use std::time::Duration;

use anycu_browser::BrowserManager;
use anycu_core::{
    ActionChannelPreference, ActionErrorCode, ActionReceipt, ActionRequest, AppInfo, ChannelKind,
    DaemonRequest, DaemonResponse, GridSignature, ObservationMode, PermissionKind, PermissionStatus,
    Point, Rect, SystemPermissionsReport, TargetId, TargetLocator, UiNode, UiTree, WindowInfo,
    WorkspaceAction,
};
use anycu_daemon::{
    AnyCuEngine, acquire_single_instance_lock_at, compute_highlight_norm, send_ipc_request,
    serve_ipc,
};
use anycu_platform::{DesktopBackend, DesktopObserveData, IsolatedWorkspaceProvider, PlatformError, WorkspaceInfo};
use async_trait::async_trait;
use tempfile::tempdir;

struct MockDesktopBackend {
    ax_granted: bool,
}

#[async_trait]
impl DesktopBackend for MockDesktopBackend {
    async fn list_apps(&self, _running_only: bool) -> Result<Vec<AppInfo>, PlatformError> {
        Ok(vec![])
    }

    async fn list_windows(&self, _app_id: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
        Ok(vec![])
    }

    async fn launch_app_background(&self, _app_id: &str) -> Result<(), PlatformError> {
        Ok(())
    }

    async fn observe_window(
        &self,
        _pid: u32,
        _window_id: u64,
        _mode: ObservationMode,
        _crop: Option<Rect>,
        _include_raw_rgba: bool,
    ) -> Result<DesktopObserveData, PlatformError> {
        if !self.ax_granted {
            return Err(PlatformError::PermissionRequired(PermissionKind::Accessibility));
        }
        Ok(DesktopObserveData {
            tree: None,
            png_bytes: Some(vec![1, 2, 3]),
            image_mime: Some("image/png".into()),
            rgba_bytes: Some(vec![0; 16]),
            width: 2,
            height: 2,
            screen_locked: false,
            window_minimized: false,
        })
    }

    async fn execute_action(
        &self,
        _req: &ActionRequest,
        _resolved_backend_key: Option<&str>,
        _resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        ActionReceipt::success(ChannelKind::Ax, 4, true)
    }

    fn check_permissions(&self) -> SystemPermissionsReport {
        SystemPermissionsReport {
            items: vec![PermissionStatus {
                kind: PermissionKind::Accessibility,
                granted: self.ax_granted,
                detail: "mock".into(),
                settings_uri: None,
                inherited_from: None,
                evidence: None,
            }],
        }
    }

    fn open_permission_settings(&self, _kind: PermissionKind) -> Result<(), PlatformError> {
        Ok(())
    }

    fn request_system_permission(&self, _kind: PermissionKind) -> bool {
        self.ax_granted
    }

    fn is_system_settings_active(&self) -> bool {
        false
    }
}

struct MockWorkspaceProvider;

#[async_trait]
impl IsolatedWorkspaceProvider for MockWorkspaceProvider {
    async fn list_workspaces(&self) -> Vec<WorkspaceInfo> {
        vec![]
    }
    async fn create_workspace(&self, _name: Option<&str>) -> Result<WorkspaceInfo, PlatformError> {
        Ok(WorkspaceInfo {
            id: "ws-1".into(),
            backend: "mock".into(),
            display: ":99".into(),
            pid: None,
            isolated_display: false,
            virtual_foreground: false,
            note: None,
        })
    }
    async fn launch_in_workspace(&self, _: &str, _: &str, _: &[String]) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn stop_workspace(&self, _: &str) -> Result<(), PlatformError> {
        Ok(())
    }
}

#[tokio::test]
async fn preview_hub_zero_idle_overhead_and_ipc_roundtrip() {
    let engine = AnyCuEngine::new(
        Arc::new(MockDesktopBackend { ax_granted: true }),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );

    assert_eq!(engine.preview_hub().subscriber_count(), 0);
    assert!(!engine.preview_hub().is_streaming().await);

    let target = TargetId::DesktopWindow {
        app_id: "com.example.App".into(),
        pid: 42,
        window_id: 7,
    };
    engine
        .dispatch(DaemonRequest::SetPreviewSubscription {
            target: Some(target),
            enabled: true,
        })
        .await;
    assert_eq!(engine.preview_hub().subscriber_count(), 1);
    assert!(engine.preview_hub().is_streaming().await);

    engine
        .dispatch(DaemonRequest::SetPreviewSubscription {
            target: None,
            enabled: false,
        })
        .await;
    assert_eq!(engine.preview_hub().subscriber_count(), 0);
    assert!(!engine.preview_hub().is_streaming().await);

    let dir = tempdir().unwrap();
    let sock = dir.path().join("test-anycu.sock");
    let srv_engine = Arc::clone(&engine);
    let srv_sock = sock.clone();
    let handle = tokio::spawn(async move {
        let _ = serve_ipc(srv_engine, Some(srv_sock)).await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let resp = send_ipc_request(Some(&sock), &DaemonRequest::Ping)
        .await
        .unwrap();
    assert!(matches!(resp, DaemonResponse::Pong { .. }));
    handle.abort();
}

#[tokio::test]
async fn missing_permission_triggers_hud_reminder_once() {
    let engine = AnyCuEngine::new(
        Arc::new(MockDesktopBackend { ax_granted: false }),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );
    let mut rx = engine.subscribe_hud();

    let target = TargetId::DesktopWindow {
        app_id: "com.example.App".into(),
        pid: 42,
        window_id: 7,
    };
    let resp = engine
        .dispatch(DaemonRequest::Observe {
            target,
            mode: ObservationMode::Tree,
            view: Default::default(),
            filter: None,
            rect: None,
            disable_diff: false,
            offset: 0,
            limit: 100,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
        })
        .await;

    assert!(matches!(
        resp,
        DaemonResponse::Error {
            code: ActionErrorCode::PermissionRequired,
            missing_permission: Some(PermissionKind::Accessibility),
            ..
        }
    ));

    let ev = tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ev,
        anycu_core::HudEvent::PermissionRequired {
            kind: PermissionKind::Accessibility,
            ..
        }
    ));
}

#[test]
fn spawn_dispatch_preview_subscription_from_non_tokio_thread_does_not_panic() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let engine = AnyCuEngine::new(
        Arc::new(MockDesktopBackend { ax_granted: true }),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );
    engine.set_runtime_handle(rt.handle().clone());

    let target = TargetId::DesktopWindow {
        app_id: "com.example.App".into(),
        pid: 42,
        window_id: 7,
    };

    let eng_on = Arc::clone(&engine);
    std::thread::spawn(move || {
        eng_on.spawn_dispatch(DaemonRequest::SetPreviewSubscription {
            target: Some(target),
            enabled: true,
        });
    })
    .join()
    .expect("non-tokio thread must not panic");

    rt.block_on(async {
        for _ in 0..40 {
            if engine.preview_hub().is_streaming().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(engine.preview_hub().subscriber_count(), 1);
        assert!(engine.preview_hub().is_streaming().await);
    });

    let eng_off = Arc::clone(&engine);
    std::thread::spawn(move || {
        eng_off.spawn_dispatch(DaemonRequest::SetPreviewSubscription {
            target: None,
            enabled: false,
        });
    })
    .join()
    .expect("non-tokio thread disable must not panic");

    rt.block_on(async {
        for _ in 0..40 {
            if !engine.preview_hub().is_streaming().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(engine.preview_hub().subscriber_count(), 0);
        assert!(!engine.preview_hub().is_streaming().await);
    });
}

#[test]
fn single_instance_lock_prevents_concurrent_daemons() {
    let dir = tempdir().unwrap();
    let lock_path = dir.path().join("anycu.lock");
    let sock_path = dir.path().join("anycu.sock");
    std::fs::write(&sock_path, b"stale").unwrap();

    let first = acquire_single_instance_lock_at(&lock_path, Some(sock_path.clone()))
        .unwrap()
        .expect("first lock acquisition should succeed");

    let second = acquire_single_instance_lock_at(&lock_path, Some(sock_path.clone())).unwrap();
    assert!(second.is_none(), "second lock must fail with WouldBlock");

    drop(first);
    assert!(
        !sock_path.exists(),
        "dropping SingleInstanceGuard should clean up owned socket file"
    );

    let third = acquire_single_instance_lock_at(&lock_path, Some(sock_path)).unwrap();
    assert!(third.is_some(), "lock should be acquirable again after drop");
}

#[tokio::test]
async fn show_dashboard_request_emits_open_dashboard_event() {
    let engine = AnyCuEngine::new(
        Arc::new(MockDesktopBackend { ax_granted: true }),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );
    let mut rx = engine.subscribe_hud();
    let resp = engine.dispatch(DaemonRequest::ShowDashboard).await;
    assert!(matches!(resp, DaemonResponse::Ack { ok: true, .. }));
    let ev = tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ev, anycu_core::HudEvent::OpenDashboard));
}

struct LockedAxMockBackend {
    window_bounds_val: Rect,
}

#[async_trait]
impl DesktopBackend for LockedAxMockBackend {
    async fn list_apps(&self, _running_only: bool) -> Result<Vec<AppInfo>, PlatformError> {
        Ok(vec![])
    }

    async fn list_windows(&self, _app_id: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
        Ok(vec![])
    }

    async fn launch_app_background(&self, _app_id: &str) -> Result<(), PlatformError> {
        Ok(())
    }

    async fn observe_window(
        &self,
        _pid: u32,
        _window_id: u64,
        _mode: ObservationMode,
        _crop: Option<Rect>,
        _include_raw_rgba: bool,
    ) -> Result<DesktopObserveData, PlatformError> {
        let tree = UiTree {
            title: "Finder".into(),
            url: None,
            roots: vec![UiNode {
                ref_id: "e1".into(),
                role: "AXWindow".into(),
                name: Some("Finder".into()),
                value: None,
                description: None,
                url: None,
                identifier: None,
                placeholder: None,
                bounds: Some(self.window_bounds_val),
                enabled: true,
                focused: true,
                checked: None,
                actions: vec![],
                backend_key: Some("w0".into()),
                children: vec![UiNode {
                    ref_id: "e2".into(),
                    role: "AXButton".into(),
                    name: Some("Send".into()),
                    value: None,
                    description: None,
                    url: None,
                    identifier: Some("send_btn".into()),
                    placeholder: None,
                    bounds: Some(Rect {
                        x: 150.0,
                        y: 140.0,
                        width: 80.0,
                        height: 30.0,
                    }),
                    enabled: true,
                    focused: false,
                    checked: None,
                    actions: vec!["AXPress".into()],
                    backend_key: Some("w0.0".into()),
                    children: vec![],
                }],
            }],
        };
        Ok(DesktopObserveData {
            tree: Some(tree),
            png_bytes: None,
            image_mime: None,
            rgba_bytes: None,
            width: 0,
            height: 0,
            screen_locked: true,
            window_minimized: false,
        })
    }

    async fn execute_action(
        &self,
        _req: &ActionRequest,
        resolved_backend_key: Option<&str>,
        _resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        let mut r = ActionReceipt::success(ChannelKind::Ax, 2, true);
        r.delivery_note = resolved_backend_key.map(|k| format!("key={k}"));
        r
    }

    fn check_permissions(&self) -> SystemPermissionsReport {
        SystemPermissionsReport { items: vec![] }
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
        true
    }

    fn window_bounds(&self, _window_id: u64) -> Option<Rect> {
        Some(self.window_bounds_val)
    }
}

#[tokio::test]
async fn observe_full_gracefully_degrades_to_ax_tree_when_screen_locked() {
    let engine = AnyCuEngine::new(
        Arc::new(LockedAxMockBackend {
            window_bounds_val: Rect {
                x: 100.0,
                y: 100.0,
                width: 400.0,
                height: 300.0,
            },
        }),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );
    let target = TargetId::DesktopWindow {
        app_id: "com.apple.finder".into(),
        pid: 4242,
        window_id: 99,
    };
    let resp = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Full,
            view: Default::default(),
            filter: None,
            rect: None,
            disable_diff: false,
            offset: 0,
            limit: 100,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
        })
        .await;
    let DaemonResponse::Observed(obs) = resp else {
        panic!("expected Observed response on locked full degrade");
    };
    assert!(obs.screen_locked);
    assert!(obs.image_png_base64.is_none());
    let snap = obs.snapshot_id.expect("AX snapshot_id must remain valid");
    let text = obs.observation.as_ref().unwrap().tree_text.clone();
    assert!(text.contains("[screen_locked=true:"));

    let click_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target,
                locator: TargetLocator::Ref {
                    ref_id: "e2".into(),
                    snapshot_id: snap,
                },
                button: Default::default(),
                count: 1,
                hold_ms: 35,
                channel_pref: Default::default(),
            },
        })
        .await;
    let DaemonResponse::Action(receipt) = click_resp else {
        panic!("expected Action receipt");
    };
    assert!(receipt.ok);
    assert_eq!(receipt.channel, ChannelKind::Ax);
}

#[tokio::test]
async fn browser_and_isolated_workspace_continue_uninterrupted_when_screen_locked() {
    let engine = AnyCuEngine::new(
        Arc::new(LockedAxMockBackend {
            window_bounds_val: Rect {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
        }),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );
    let info = engine.dispatch(DaemonRequest::ServiceInfo).await;
    assert!(matches!(info, DaemonResponse::ServiceInfo { .. }));

    let ws_create = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Workspace {
                workspace_action: WorkspaceAction::Create {
                    name: Some("locked-ws".into()),
                },
            },
        })
        .await;
    assert!(matches!(ws_create, DaemonResponse::Action(r) if r.ok));

    let script_resp = engine
        .dispatch(DaemonRequest::RunScript {
            code: "return await anycu.isScreenLocked();".into(),
            scope: Some("cell".into()),
            timeout_ms: Some(2000),
        })
        .await;
    match script_resp {
        DaemonResponse::ScriptResult { ok, value, .. } => {
            assert!(ok);
            assert_eq!(value["screen_locked"], serde_json::json!(true));
        }
        other => panic!("expected ScriptResult, got {other:?}"),
    }
}

#[tokio::test]
async fn semantic_locator_resolves_against_fresh_desktop_snapshot() {
    let engine = AnyCuEngine::new(
        Arc::new(LockedAxMockBackend {
            window_bounds_val: Rect {
                x: 100.0,
                y: 100.0,
                width: 400.0,
                height: 300.0,
            },
        }),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );
    let target = TargetId::DesktopWindow {
        app_id: "com.apple.finder".into(),
        pid: 4242,
        window_id: 99,
    };
    let _ = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Tree,
            view: Default::default(),
            filter: None,
            rect: None,
            disable_diff: false,
            offset: 0,
            limit: 100,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
        })
        .await;

    let mut hud_rx = engine.subscribe_hud();
    let act = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target,
                locator: TargetLocator::Semantic {
                    role: Some("AXButton".into()),
                    name: Some("Send".into()),
                    label: None,
                    placeholder: None,
                    css: None,
                },
                button: Default::default(),
                count: 1,
                hold_ms: 35,
                channel_pref: Default::default(),
            },
        })
        .await;
    let DaemonResponse::Action(receipt) = act else {
        panic!("expected Action receipt from semantic locator");
    };
    assert!(receipt.ok);
    assert_eq!(receipt.delivery_note.as_deref(), Some("key=w0.0"));

    let ev = tokio::time::timeout(Duration::from_millis(200), hud_rx.recv())
        .await
        .unwrap()
        .unwrap();
    match ev {
        anycu_core::HudEvent::StatusChanged { highlight_norm, .. } => {
            let hl = highlight_norm.expect("highlight_norm should attach for resolved rect");
            assert!((hl.x - 0.125).abs() < 1e-4);
            assert!((hl.width - 0.2).abs() < 1e-4);
        }
        other => panic!("expected StatusChanged, got {other:?}"),
    }
}

#[test]
fn highlight_norm_clamps_to_unit_window_bounds() {
    let win = Rect {
        x: 100.0,
        y: 200.0,
        width: 400.0,
        height: 200.0,
    };
    let inside = compute_highlight_norm(
        win,
        Rect {
            x: 200.0,
            y: 250.0,
            width: 100.0,
            height: 50.0,
        },
    )
    .unwrap();
    assert!((inside.x - 0.25).abs() < 1e-6);
    assert!((inside.y - 0.25).abs() < 1e-6);
    assert!((inside.width - 0.25).abs() < 1e-6);
    assert!((inside.height - 0.25).abs() < 1e-6);

    let clamped = compute_highlight_norm(
        win,
        Rect {
            x: 50.0,
            y: 150.0,
            width: 600.0,
            height: 400.0,
        },
    )
    .unwrap();
    assert_eq!(clamped.x, 0.0);
    assert_eq!(clamped.y, 0.0);
    assert_eq!(clamped.width, 1.0);
    assert_eq!(clamped.height, 1.0);

    assert!(compute_highlight_norm(
        Rect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 100.0
        },
        inside
    )
    .is_none());
}

struct FullMockWorkspaceProvider;

#[async_trait]
impl IsolatedWorkspaceProvider for FullMockWorkspaceProvider {
    async fn list_workspaces(&self) -> Vec<WorkspaceInfo> {
        vec![WorkspaceInfo {
            id: "ws-iso".into(),
            backend: "win32-desktop".into(),
            display: "anycu_ws-iso".into(),
            pid: Some(777),
            isolated_display: true,
            virtual_foreground: true,
            note: None,
        }]
    }
    async fn create_workspace(&self, name: Option<&str>) -> Result<WorkspaceInfo, PlatformError> {
        Ok(WorkspaceInfo {
            id: name.unwrap_or("ws-iso").into(),
            backend: "win32-desktop".into(),
            display: "anycu_ws-iso".into(),
            pid: Some(777),
            isolated_display: true,
            virtual_foreground: true,
            note: None,
        })
    }
    async fn launch_in_workspace(&self, _: &str, _: &str, _: &[String]) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn stop_workspace(&self, _: &str) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn list_workspace_windows(&self, workspace_id: &str) -> Result<Vec<WindowInfo>, PlatformError> {
        Ok(vec![WindowInfo {
            target: TargetId::WorkspaceWindow {
                workspace_id: workspace_id.into(),
                window_id: 555,
            },
            app_name: "IsolatedApp".into(),
            title: "Worker Window".into(),
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            is_minimized: false,
            is_focused: false,
        }])
    }
    async fn observe_workspace_window(
        &self,
        _workspace_id: &str,
        _window_id: u64,
        _mode: ObservationMode,
        _crop: Option<Rect>,
    ) -> Result<DesktopObserveData, PlatformError> {
        let tree = UiTree {
            title: "Worker Window".into(),
            url: None,
            roots: vec![UiNode {
                ref_id: "e1".into(),
                role: "Button".into(),
                name: Some("RunJob".into()),
                value: None,
                description: None,
                url: None,
                identifier: Some("run_job".into()),
                placeholder: None,
                bounds: Some(Rect {
                    x: 20.0,
                    y: 30.0,
                    width: 100.0,
                    height: 32.0,
                }),
                enabled: true,
                focused: false,
                checked: None,
                actions: vec!["Invoke".into()],
                backend_key: Some("r.0".into()),
                children: vec![],
            }],
        };
        Ok(DesktopObserveData {
            tree: Some(tree),
            png_bytes: Some(vec![137, 80, 78, 71]),
            image_mime: Some("image/png".into()),
            rgba_bytes: None,
            width: 800,
            height: 600,
            screen_locked: false,
            window_minimized: false,
        })
    }
    async fn execute_workspace_action(
        &self,
        _workspace_id: &str,
        _req: &ActionRequest,
        resolved_backend_key: Option<&str>,
        _resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        let mut r = ActionReceipt::success(ChannelKind::Isolated, 3, true);
        r.delivery_note = resolved_backend_key.map(|k| format!("iso:{k}"));
        r
    }
}

#[tokio::test]
async fn workspace_window_observe_and_action_routes_end_to_end() {
    let engine = AnyCuEngine::new(
        Arc::new(LockedAxMockBackend {
            window_bounds_val: Rect {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
        }),
        Arc::new(BrowserManager::new()),
        Arc::new(FullMockWorkspaceProvider),
    );

    let list_resp = engine
        .dispatch(DaemonRequest::ListTargets { running_only: true })
        .await;
    let DaemonResponse::Targets { targets, .. } = list_resp else {
        panic!("expected Targets");
    };
    let ws_target = targets
        .iter()
        .find(|t| t.channel == ChannelKind::Isolated)
        .expect("workspace window summary present")
        .target
        .clone();

    let obs_resp = engine
        .dispatch(DaemonRequest::Observe {
            target: ws_target.clone(),
            mode: ObservationMode::Full,
            view: Default::default(),
            filter: None,
            rect: None,
            disable_diff: false,
            offset: 0,
            limit: 50,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
        })
        .await;
    let DaemonResponse::Observed(obs) = obs_resp else {
        panic!("expected Observed for WorkspaceWindow");
    };
    assert_eq!(obs.channel, ChannelKind::Isolated);
    assert!(!obs.screen_locked);
    let snap = obs.snapshot_id.expect("snapshot_id present");

    // Click by Ref
    let click_ref = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: ws_target.clone(),
                locator: TargetLocator::Ref {
                    ref_id: "e1".into(),
                    snapshot_id: snap,
                },
                button: Default::default(),
                count: 1,
                hold_ms: 35,
                channel_pref: Default::default(),
            },
        })
        .await;
    let DaemonResponse::Action(r1) = click_ref else {
        panic!("expected Action receipt");
    };
    assert!(r1.ok);
    assert_eq!(r1.channel, ChannelKind::Isolated);
    assert_eq!(r1.delivery_note.as_deref(), Some("iso:r.0"));

    // Click by Semantic locator
    let click_sem = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: ws_target,
                locator: TargetLocator::Semantic {
                    role: Some("Button".into()),
                    name: Some("RunJob".into()),
                    label: None,
                    placeholder: None,
                    css: None,
                },
                button: Default::default(),
                count: 1,
                hold_ms: 35,
                channel_pref: Default::default(),
            },
        })
        .await;
    let DaemonResponse::Action(r2) = click_sem else {
        panic!("expected Action receipt for semantic locator");
    };
    assert!(r2.ok);
    assert_eq!(r2.delivery_note.as_deref(), Some("iso:r.0"));
}

#[tokio::test]
async fn click_falls_back_to_bg_msg_when_ax_press_produces_no_visual_diff() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SilentAxBackend {
        calls: std::sync::Mutex<Vec<ActionChannelPreference>>,
        sig_reads: AtomicUsize,
        changed_after_bg: bool,
    }

    #[async_trait]
    impl DesktopBackend for SilentAxBackend {
        async fn list_apps(&self, _: bool) -> Result<Vec<AppInfo>, PlatformError> {
            Ok(vec![])
        }
        async fn list_windows(&self, _: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
            Ok(vec![])
        }
        async fn launch_app_background(&self, _: &str) -> Result<(), PlatformError> {
            Ok(())
        }
        async fn observe_window(
            &self,
            _: u32,
            _: u64,
            _: ObservationMode,
            _: Option<Rect>,
            _: bool,
        ) -> Result<DesktopObserveData, PlatformError> {
            Ok(DesktopObserveData {
                tree: Some(UiTree {
                    title: "WPS".into(),
                    url: None,
                    roots: vec![UiNode {
                        ref_id: "e1".into(),
                        role: "AXButton".into(),
                        name: Some("新建".into()),
                        value: None,
                        description: None,
                        url: None,
                        identifier: None,
                        placeholder: None,
                        bounds: Some(Rect {
                            x: 10.0,
                            y: 40.0,
                            width: 80.0,
                            height: 30.0,
                        }),
                        enabled: true,
                        focused: false,
                        checked: None,
                        actions: vec!["AXPress".into()],
                        children: vec![],
                        backend_key: Some("w0.0".into()),
                    }],
                }),
                png_bytes: None,
                image_mime: None,
                rgba_bytes: None,
                width: 0,
                height: 0,
                screen_locked: false,
                window_minimized: false,
            })
        }
        async fn sample_window_luma_signature(&self, _: u64) -> Option<GridSignature> {
            let n = self.sig_reads.fetch_add(1, Ordering::SeqCst);
            let mut luma_16x16 = [100u8; 256];
            if self.changed_after_bg && n >= 2 {
                luma_16x16[10] = 240;
            }
            Some(GridSignature {
                luma_16x16,
                width: 800,
                height: 600,
            })
        }
        async fn execute_action(
            &self,
            req: &ActionRequest,
            _: Option<&str>,
            _: Option<Rect>,
        ) -> ActionReceipt {
            if let ActionRequest::Click { channel_pref, .. } = req {
                self.calls.lock().unwrap().push(*channel_pref);
                let ch = if *channel_pref == ActionChannelPreference::BgMsg {
                    ChannelKind::BgMsg
                } else {
                    ChannelKind::Ax
                };
                return ActionReceipt::success(ch, 4, true);
            }
            ActionReceipt::success(ChannelKind::Ax, 4, true)
        }
        fn check_permissions(&self) -> SystemPermissionsReport {
            SystemPermissionsReport { items: vec![] }
        }
        fn open_permission_settings(&self, _: PermissionKind) -> Result<(), PlatformError> {
            Ok(())
        }
        fn request_system_permission(&self, _: PermissionKind) -> bool {
            true
        }
        fn is_system_settings_active(&self) -> bool {
            false
        }
    }

    let backend = Arc::new(SilentAxBackend {
        calls: std::sync::Mutex::new(Vec::new()),
        sig_reads: AtomicUsize::new(0),
        changed_after_bg: true,
    });
    let engine = AnyCuEngine::new(
        backend.clone(),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );
    let target = TargetId::DesktopWindow {
        app_id: "com.kingsoft.wpsoffice.mac".into(),
        pid: 30011,
        window_id: 48881,
    };

    let DaemonResponse::Observed(obs) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Tree,
            view: Default::default(),
            filter: None,
            rect: None,
            disable_diff: false,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
        })
        .await
    else {
        panic!("expected Observed");
    };

    let DaemonResponse::Action(receipt) = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target,
                locator: TargetLocator::Ref {
                    ref_id: "e1".into(),
                    snapshot_id: obs.snapshot_id.unwrap(),
                },
                button: Default::default(),
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::Auto,
            },
        })
        .await
    else {
        panic!("expected Action receipt");
    };

    assert!(receipt.ok);
    assert!(receipt.verified);
    assert_eq!(receipt.channel, ChannelKind::BgMsg);
    assert!(
        receipt
            .delivery_note
            .as_deref()
            .unwrap_or("")
            .contains("CGEventPostToPid fallback")
    );
    assert_eq!(
        *backend.calls.lock().unwrap(),
        vec![ActionChannelPreference::Auto, ActionChannelPreference::BgMsg]
    );
}

#[tokio::test]
async fn screenshot_coords_map_scaling_and_crop_across_click_scroll_drag_and_reject_ungrounded_scroll() {
    #[derive(Clone)]
    struct RecordedCall {
        rect: Option<Rect>,
        drag: Option<(Point, Point)>,
    }

    struct CoordsCaptureBackend {
        recorded: std::sync::Mutex<Vec<RecordedCall>>,
    }

    #[async_trait]
    impl DesktopBackend for CoordsCaptureBackend {
        async fn list_apps(&self, _: bool) -> Result<Vec<AppInfo>, PlatformError> {
            Ok(vec![])
        }
        async fn list_windows(&self, _: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
            Ok(vec![])
        }
        fn window_bounds(&self, _: u64) -> Option<Rect> {
            Some(Rect {
                x: 0.0,
                y: 34.0,
                width: 1512.0,
                height: 891.0,
            })
        }
        async fn launch_app_background(&self, _: &str) -> Result<(), PlatformError> {
            Ok(())
        }
        async fn observe_window(
            &self,
            _pid: u32,
            _window_id: u64,
            _mode: ObservationMode,
            crop: Option<Rect>,
            _include_raw_rgba: bool,
        ) -> Result<DesktopObserveData, PlatformError> {
            let (w, h) = if crop.is_some() {
                (1200, 1000)
            } else {
                (1280, 754)
            };
            Ok(DesktopObserveData {
                tree: None,
                png_bytes: Some(vec![0x89, b'P', b'N', b'G']),
                image_mime: Some("image/png".into()),
                rgba_bytes: None,
                width: w,
                height: h,
                screen_locked: false,
                window_minimized: false,
            })
        }
        async fn execute_action(
            &self,
            req: &ActionRequest,
            _: Option<&str>,
            resolved_rect: Option<Rect>,
        ) -> ActionReceipt {
            let mut guard = self.recorded.lock().unwrap();
            match req {
                ActionRequest::Click { .. } | ActionRequest::Scroll { .. } => {
                    guard.push(RecordedCall {
                        rect: resolved_rect,
                        drag: None,
                    });
                }
                ActionRequest::Drag { from, to, .. } => {
                    guard.push(RecordedCall {
                        rect: resolved_rect,
                        drag: Some((*from, *to)),
                    });
                }
                _ => {}
            }
            ActionReceipt::success(ChannelKind::BgMsg, 1, true)
        }
        fn check_permissions(&self) -> SystemPermissionsReport {
            SystemPermissionsReport { items: vec![] }
        }
        fn open_permission_settings(&self, _: PermissionKind) -> Result<(), PlatformError> {
            Ok(())
        }
        fn request_system_permission(&self, _: PermissionKind) -> bool {
            true
        }
        fn is_system_settings_active(&self) -> bool {
            false
        }
    }

    let backend = Arc::new(CoordsCaptureBackend {
        recorded: std::sync::Mutex::new(Vec::new()),
    });
    let engine = AnyCuEngine::new(
        backend.clone(),
        Arc::new(BrowserManager::new()),
        Arc::new(MockWorkspaceProvider),
    );
    let target = TargetId::DesktopWindow {
        app_id: "com.tencent.xinWeChat".into(),
        pid: 77723,
        window_id: 48024,
    };

    // 1) Scaled full-window frame (1280x754 covering (0, 34, 1512x891)).
    let DaemonResponse::Observed(obs_full) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Image,
            view: Default::default(),
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: true,
            include_ocr: None,
            som: false,
        })
        .await
    else {
        panic!("expected Observed");
    };
    let full_shot = obs_full.screenshot_id.expect("screenshot_id");

    let click_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: target.clone(),
                locator: TargetLocator::Coords {
                    x: 640.0,
                    y: 377.0,
                    screenshot_id: full_shot.clone(),
                },
                button: Default::default(),
                count: 1,
                hold_ms: 35,
                channel_pref: Default::default(),
            },
        })
        .await;
    assert!(matches!(click_resp, DaemonResponse::Action(r) if r.ok));

    let scroll_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Scroll {
                target: target.clone(),
                locator: Some(TargetLocator::Coords {
                    x: 160.0,
                    y: 377.0,
                    screenshot_id: full_shot,
                }),
                page: Some(1.0),
                dx: None,
                dy: Some(300.0),
            },
        })
        .await;
    assert!(matches!(scroll_resp, DaemonResponse::Action(r) if r.ok));

    // 2) Cropped Retina 2x frame (1200x1000 covering crop (100, 100, 600x500) -> screen (100, 134, 600x500)).
    let DaemonResponse::Observed(obs_crop) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Image,
            view: Default::default(),
            filter: None,
            rect: Some(Rect {
                x: 100.0,
                y: 100.0,
                width: 600.0,
                height: 500.0,
            }),
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
        })
        .await
    else {
        panic!("expected Observed");
    };
    let crop_shot = obs_crop.screenshot_id.expect("crop screenshot_id");

    let drag_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Drag {
                target: target.clone(),
                from: Point { x: 200.0, y: 100.0 },
                to: Point { x: 400.0, y: 300.0 },
                screenshot_id: crop_shot,
                steps: 10,
            },
        })
        .await;
    assert!(matches!(drag_resp, DaemonResponse::Action(r) if r.ok));

    let calls = backend.recorded.lock().unwrap().clone();
    assert_eq!(calls.len(), 3);
    let click_rect = calls[0].rect.expect("click resolved_rect");
    assert!((click_rect.x - 756.0).abs() < 0.01);
    assert!((click_rect.y - (34.0 + 445.5)).abs() < 0.01);

    let scroll_rect = calls[1].rect.expect("scroll resolved_rect");
    assert!((scroll_rect.x - 189.0).abs() < 0.01);
    assert!((scroll_rect.y - (34.0 + 445.5)).abs() < 0.01);

    let (from_pt, to_pt) = calls[2].drag.expect("drag points");
    assert!((from_pt.x - 200.0).abs() < 0.01);
    assert!((from_pt.y - 184.0).abs() < 0.01);
    assert!((to_pt.x - 300.0).abs() < 0.01);
    assert!((to_pt.y - 284.0).abs() < 0.01);

    // 3) Ungrounded scroll with x/y missing screenshot_id inside run_script must fail receipt with error.
    let script_resp = engine
        .dispatch(DaemonRequest::RunScript {
            code: r#"
                return await anycu.scroll({
                    target: { kind: 'desktop_window', app_id: 'com.tencent.xinWeChat', pid: 77723, window_id: 48024 },
                    x: 200,
                    y: 400,
                    dy: 300
                });
            "#
            .into(),
            scope: Some("cell".into()),
            timeout_ms: Some(3000),
        })
        .await;
    match script_resp {
        DaemonResponse::ScriptResult { ok, value, meta, .. } => {
            assert!(ok);
            assert_eq!(value["ok"], serde_json::json!(false));
            assert_eq!(meta.receipts.len(), 1);
            assert!(!meta.receipts[0].ok);
            assert!(
                meta.receipts[0]
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .contains("screenshot_id")
            );
        }
        other => panic!("expected ScriptResult, got {other:?}"),
    }
}
