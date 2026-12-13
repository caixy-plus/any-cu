use super::*;
use serde_json::json;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Electron {
    calls: Mutex<Vec<ActionChannelPreference>>,
    reads: AtomicUsize,
    placement: Mutex<Option<bool>>,
    tiny: bool,
    delayed: bool,
    duplicate: bool,
    unknown: bool,
    replaced: bool,
    disabled: bool,
    late: bool,
    accepted_only: bool,
}

#[async_trait]
impl DesktopBackend for Electron {
    async fn list_apps(&self, _: bool) -> Result<Vec<AppInfo>, PlatformError> {
        Ok(vec![])
    }
    async fn list_windows(&self, _: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
        Ok(vec![])
    }
    async fn launch_app_background(&self, _: &str) -> Result<(), PlatformError> {
        Ok(())
    }
    fn window_bounds(&self, _: u64) -> Option<Rect> {
        let original = *self.placement.lock().unwrap() == Some(false);
        Some(Rect {
            x: if original { 0. } else { 1510. },
            y: if original { 34. } else { 893. },
            width: 1512.,
            height: 891.,
        })
    }
    fn is_window_tuck_enabled(&self) -> bool {
        self.placement.lock().unwrap().is_some()
    }
    fn tuck_desktop_window(&self, _: u32, _: u64, _: &str) {
        if let Some(tucked) = self.placement.lock().unwrap().as_mut() {
            *tucked = true;
        }
    }
    async fn observe_window(
        &self,
        _: u32,
        _: u64,
        mode: ObservationMode,
        _: Option<Rect>,
        _: bool,
    ) -> Result<DesktopObserveData, PlatformError> {
        let calls = self.calls.lock().unwrap();
        let read = self.reads.fetch_add(1, Ordering::SeqCst);
        let checked = calls.contains(&ActionChannelPreference::BgMsg)
            || (self.delayed && read >= 3)
            || (self.late && read >= 7);
        let node = UiNode {
            ref_id: "e44".into(),
            role: "AXCheckBox".into(),
            name: Some("Gemini 4 Carbon".into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect {
                x: 2558.,
                y: 1252.,
                width: if self.tiny { 1. } else { 24. },
                height: if self.tiny { 1. } else { 16. },
            }),
            enabled: !self.disabled,
            focused: !calls.is_empty(),
            checked: (!self.unknown).then_some(checked),
            actions: vec!["AXPress".into()],
            children: vec![],
            backend_key: Some("w0.0".into()),
        };
        let mut roots = vec![node.clone()];
        if self.replaced && read > 0 {
            roots[0].name = Some("Other toggle".into());
        }
        if self.duplicate {
            roots.push(UiNode {
                ref_id: "e45".into(),
                backend_key: Some("w0.1".into()),
                checked: Some(true),
                ..node
            });
        }
        Ok(DesktopObserveData {
            capture: None,
            tree: Some(UiTree {
                title: "Models".into(),
                url: None,
                roots,
            }),
            png_bytes: (mode == ObservationMode::Full).then_some(vec![1]),
            image_mime: None,
            rgba_bytes: None,
            width: if mode == ObservationMode::Full {
                110
            } else {
                0
            },
            height: if mode == ObservationMode::Full { 80 } else { 0 },
            screen_locked: false,
            window_minimized: false,
            timings: None,
        })
    }
    async fn execute_action(
        &self,
        req: &ActionRequest,
        _: Option<&str>,
        bounds: Option<Rect>,
    ) -> ActionReceipt {
        let ActionRequest::Click { channel_pref, .. } = req else {
            panic!()
        };
        self.calls.lock().unwrap().push(*channel_pref);
        let channel = if *channel_pref == ActionChannelPreference::BgMsg {
            assert_eq!(bounds.unwrap().center(), Point { x: 2570., y: 1260. });
            ChannelKind::BgMsg
        } else {
            ChannelKind::Ax
        };
        ActionReceipt::success(channel, 1, !self.accepted_only)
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

fn setup(backend: &Arc<Electron>) -> (Arc<AnyCuEngine>, TargetId) {
    (
        AnyCuEngine::new(
            backend.clone(),
            Arc::new(BrowserManager::new()),
            Arc::new(MockWorkspaceProvider),
        ),
        TargetId::DesktopWindow {
            app_id: "test.electron".into(),
            pid: 23457,
            window_id: 900,
        },
    )
}

#[tokio::test]
async fn stale_locators_cannot_move_a_window_but_valid_pixels_follow_the_move() {
    let backend = Arc::new(Electron::default());
    let (engine, target) = setup(&backend);
    let click = |locator| DaemonRequest::ExecuteAction {
        request: ActionRequest::Click {
            target: target.clone(),
            locator,
            button: Default::default(),
            count: 1,
            hold_ms: 35,
            channel_pref: ActionChannelPreference::BgMsg,
        },
    };
    *backend.placement.lock().unwrap() = Some(false);
    let original = backend.window_bounds(900);
    for locator in [
        TargetLocator::Coords {
            x: 12.,
            y: 10.,
            screenshot_id: anycu_core::ScreenshotId("expired".into()),
        },
        TargetLocator::Ref {
            snapshot_id: anycu_core::SnapshotId("expired".into()),
            ref_id: "e44".into(),
        },
    ] {
        assert!(matches!(
            engine.dispatch(click(locator)).await,
            DaemonResponse::Error {
                code: ActionErrorCode::StaleScreenshot | ActionErrorCode::StaleSnapshot,
                ..
            }
        ));
        assert_eq!(backend.window_bounds(900), original);
    }
    assert!(backend.calls.lock().unwrap().is_empty());

    let DaemonResponse::Observed(obs) = engine
        .dispatch(
            serde_json::from_value(json!({
                "req":"observe","target":target,"mode":"full",
                "rect":{"x":1040,"y":350,"width":55,"height":40}
            }))
            .unwrap(),
        )
        .await
    else {
        panic!("expected cropped screenshot");
    };
    // Restore before delivery. The backend asserts the absolute click center after tucking.
    *backend.placement.lock().unwrap() = Some(false);
    let result = engine
        .dispatch(click(TargetLocator::Coords {
            screenshot_id: obs.screenshot_id.unwrap(),
            x: 40.,
            y: 34.,
        }))
        .await;
    assert!(matches!(result, DaemonResponse::Action(r) if r.ok));
    assert_eq!(backend.window_bounds(900).unwrap().x, 1510.);
}

#[tokio::test]
async fn changing_coordinate_space_returns_new_text_not_an_unchanged_diff() {
    let (engine, target) = setup(&Arc::new(Electron::default()));
    for (mode, crop, expected) in [
        ("tree", None, "@(1048,359,24x16)"),
        ("full", Some(1040.), "@(16,18,48x32)"),
        ("full", Some(1030.), "@(36,18,48x32)"),
        ("tree", None, "@(1048,359,24x16)"),
    ] {
        let rect = crop.map(|x| json!({"x":x,"y":350,"width":55,"height":40}));
        let DaemonResponse::Observed(obs) = engine
            .dispatch(
                serde_json::from_value(json!({
                    "req":"observe","target":target,"mode":mode,"rect":rect
                }))
                .unwrap(),
            )
            .await
        else {
            panic!()
        };
        assert!(obs.observation.unwrap().tree_text.contains(expected));
    }
}

#[tokio::test]
async fn accepted_ax_event_is_not_replayed_while_completion_is_unknown() {
    let backend = Arc::new(Electron {
        accepted_only: true,
        ..Default::default()
    });
    let (engine, target) = setup(&backend);
    let DaemonResponse::Action(r) = engine
        .dispatch(
            serde_json::from_value(json!({
                "req":"check","target":target,"checked":true,
                "locator":{"op":"semantic","name":"Gemini 4 Carbon"}
            }))
            .unwrap(),
        )
        .await
    else {
        panic!()
    };
    assert!(!r.verified && !r.ok);
    assert_eq!(r.data.unwrap()["delivered"], true);
    let DaemonResponse::Action(retry) = engine
        .dispatch(
            serde_json::from_value(json!({
                "req":"check","target":target,"checked":true,
                "locator":{"op":"semantic","name":"Gemini 4 Carbon"}
            }))
            .unwrap(),
        )
        .await
    else {
        panic!()
    };
    assert!(!retry.ok);
    assert_eq!(retry.data.unwrap()["delivered"], false);
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn same_name_sibling_cannot_acknowledge_another_pending_toggle() {
    let backend = Arc::new(Electron {
        accepted_only: true,
        duplicate: true,
        ..Default::default()
    });
    let (engine, target) = setup(&backend);
    let DaemonResponse::Observed(obs) = engine
        .dispatch(
            serde_json::from_value(json!({
                "req":"observe","target":target,"mode":"tree"
            }))
            .unwrap(),
        )
        .await
    else {
        panic!()
    };
    let snapshot_id = obs.snapshot_id.unwrap();
    for (id, verified, delivered) in [
        ("e44", false, true),
        ("e45", true, false),
        ("e44", false, false),
    ] {
        let DaemonResponse::Action(r) = engine
            .dispatch(DaemonRequest::Check {
                target: target.clone(),
                locator: TargetLocator::Ref {
                    ref_id: id.into(),
                    snapshot_id: snapshot_id.clone(),
                },
                checked: true,
                channel_pref: Default::default(),
            })
            .await
        else {
            panic!()
        };
        assert_eq!(r.verified, verified);
        assert_eq!(r.data.unwrap()["delivered"], delivered);
    }
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn tiny_ref_does_not_bypass_grounding_with_double_or_right_click() {
    let backend = Arc::new(Electron {
        tiny: true,
        ..Default::default()
    });
    let (engine, target) = setup(&backend);
    let DaemonResponse::Observed(obs) = engine
        .dispatch(
            serde_json::from_value(json!({
                "req":"observe","target":target,"mode":"tree"
            }))
            .unwrap(),
        )
        .await
    else {
        panic!()
    };
    for (count, button) in [(2, "left"), (1, "right")] {
        let r = engine.dispatch(serde_json::from_value(json!({
            "req":"execute_action","request":{"action":"click","target":target,"count":count,"button":button,
            "locator":{"op":"ref","snapshot_id":obs.snapshot_id,"ref_id":"e44"}}
        })).unwrap()).await;
        assert!(matches!(r, DaemonResponse::Error { .. }));
    }
    assert!(backend.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_ax_state_is_not_replayed_or_mistaken_for_a_failed_click() {
    let backend = Arc::new(Electron {
        late: true,
        ..Default::default()
    });
    let (engine, target) = setup(&backend);
    let DaemonResponse::Action(r) = engine
        .dispatch(
            serde_json::from_value(json!({
                "req":"check","target":target,"checked":true,
                "locator":{"op":"semantic","name":"Gemini 4 Carbon"}
            }))
            .unwrap(),
        )
        .await
    else {
        panic!()
    };
    assert!(r.verified);
    assert_eq!(backend.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn invalid_check_modifiers_and_unsettled_batch_stop_before_the_next_click() {
    let backend = Arc::new(Electron::default());
    let (engine, target) = setup(&backend);
    let code = format!(
        r#"
        const target = {};
        const toggle = {{target, name:'Gemini 4 Carbon', checked:true}};
        const invalid = await anycu.check({{...toggle,button:'right'}});
        const batch = await anycu.batch(target, [{{observe:{{mode:'tree'}}}},{{check:{{...toggle,checked:false}}}},{{check:toggle}}], {{settle:'stable',timeout_ms:5}});
        return [invalid.ok, batch.ok];
    "#,
        json!(target)
    );
    let DaemonResponse::ScriptResult {
        ok, value, error, ..
    } = engine
        .dispatch(DaemonRequest::RunScript {
            code,
            scope: Some("cell".into()),
            timeout_ms: Some(5000),
            session_id: None,
        })
        .await
    else {
        panic!()
    };
    assert!(ok, "{error:?}");
    assert_eq!(value, json!([false, false]));
    assert!(backend.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn click_checks_the_value_not_focus_and_never_guesses_tiny_bounds() {
    for (tiny, delayed, events) in [(false, false, 2), (false, true, 1), (true, false, 1)] {
        let backend = Arc::new(Electron {
            tiny,
            delayed,
            ..Default::default()
        });
        let (engine, target) = setup(&backend);
        let DaemonResponse::Observed(obs) = engine
            .dispatch(
                serde_json::from_value(json!({
                    "req":"observe","target":target,"mode":"tree"
                }))
                .unwrap(),
            )
            .await
        else {
            panic!()
        };
        assert!(obs.observation.unwrap().tree_text.contains("@(1048,359,"));
        assert_eq!(obs.tree.unwrap().roots[0].bounds.unwrap().x, 2558.);
        let DaemonResponse::Action(r) = engine
            .dispatch(DaemonRequest::ExecuteAction {
                request: ActionRequest::Click {
                    target,
                    locator: TargetLocator::Ref {
                        ref_id: "e44".into(),
                        snapshot_id: obs.snapshot_id.unwrap(),
                    },
                    button: Default::default(),
                    count: 1,
                    hold_ms: 35,
                    channel_pref: Default::default(),
                },
            })
            .await
        else {
            panic!()
        };
        assert_eq!(backend.calls.lock().unwrap().len(), events);
        assert_eq!(r.verified, !tiny);
        assert_eq!(r.data.unwrap()["checked"], !tiny);
    }
}

#[tokio::test]
async fn batch_never_rebinds_stale_toggle_refs_or_treats_checked_as_a_blind_click() {
    let backend = Arc::new(Electron::default());
    let (engine, target) = setup(&backend);
    let code = format!(
        r#"
        const t = {};
        const stale = await anycu.batch(t, [{{check:{{ref:'e44', snapshot_id:'expired', checked:true}}}}]);
        const already = await anycu.batch(t, [{{click:{{role:'checkbox', name:'Gemini 4 Carbon', checked:false}}}}]);
        return [stale.ok, already.ok];
    "#,
        json!(target)
    );
    let DaemonResponse::ScriptResult {
        ok, value, error, ..
    } = engine
        .dispatch(DaemonRequest::RunScript {
            code,
            scope: Some("cell".into()),
            timeout_ms: Some(5000),
            session_id: None,
        })
        .await
    else {
        panic!()
    };
    assert!(ok, "{error:?}");
    assert_eq!(value, json!([false, true]));
    assert!(backend.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn check_rejects_disabled_or_replaced_nodes_before_delivery() {
    for replaced in [false, true] {
        let backend = Arc::new(Electron {
            replaced,
            disabled: !replaced,
            ..Default::default()
        });
        let (engine, target) = setup(&backend);
        let DaemonResponse::Action(r) = engine
            .dispatch(DaemonRequest::Check {
                target,
                locator: TargetLocator::Semantic {
                    role: Some("checkbox".into()),
                    name: Some("Gemini 4 Carbon".into()),
                    label: None,
                    placeholder: None,
                    css: None,
                },
                checked: true,
                channel_pref: Default::default(),
            })
            .await
        else {
            panic!()
        };
        assert!(!r.ok);
        assert!(backend.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn script_check_is_idempotent_and_rejects_unknown_or_ambiguous_state() {
    for (duplicate, unknown) in [(false, false), (true, false), (false, true)] {
        let backend = Arc::new(Electron {
            duplicate,
            unknown,
            ..Default::default()
        });
        let (engine, target) = setup(&backend);
        let code = format!(
            r#"
            const args = {{target:{}, role:'checkbox', name:'Gemini 4 Carbon', checked:true}};
            const results = await Promise.all([anycu.check(args), anycu.check(args)]);
            return results.map(r => [r.ok, r.verified, r.data?.delivered]);
        "#,
            json!(target)
        );
        let DaemonResponse::ScriptResult {
            ok, value, error, ..
        } = engine
            .dispatch(DaemonRequest::RunScript {
                code,
                scope: Some("cell".into()),
                timeout_ms: Some(5000),
                session_id: None,
            })
            .await
        else {
            panic!()
        };
        assert!(ok, "{error:?}");
        if duplicate || unknown {
            assert!(backend.calls.lock().unwrap().is_empty());
            assert_ne!(value[0][0], true);
        } else {
            assert_eq!(value, json!([[true, true, true], [true, true, false]]));
            assert_eq!(backend.calls.lock().unwrap().len(), 2);
        }
    }
}

#[tokio::test]
async fn stable_wait_detects_delayed_ax_changes_without_screen_recording() {
    let backend = Arc::new(Electron {
        delayed: true,
        ..Default::default()
    });
    let (engine, target) = setup(&backend);
    for (timeout, settled) in [(10, false), (1200, true)] {
        backend.reads.store(0, Ordering::SeqCst);
        let DaemonResponse::Action(r) = engine.dispatch(serde_json::from_value(json!({
            "req":"wait_settled","target":target,"stable":true,"min_quiet_ms":120,"timeout_ms":timeout
        })).unwrap()).await else { panic!() };
        assert_eq!(r.verified, settled);
        assert_eq!(r.data.unwrap()["changed"], settled);
    }
}
