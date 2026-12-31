use std::sync::{Arc, Mutex};

use anycu_core::{
    ActionChannelPreference, ActionReceipt, ActionRequest, ChannelKind, DaemonRequest,
    DaemonResponse, MobileAction, MobilePlatform, ObservationMode, ObservationOutput,
    ObservationView, ObserveResult, Point, ScreenshotId, SnapshotId, TargetId, TargetLocator,
};
use anycu_daemon::AnyCuEngine;
use anycu_mcp::{AnyCuMcpServer, DaemonClient, InProcessDaemonClient, MCP_INSTRUCTIONS};
use async_trait::async_trait;
use rmcp::ServerHandler;
use rmcp::handler::server::wrapper::Parameters;

struct RecordingDaemonClient {
    requests: Mutex<Vec<DaemonRequest>>,
}

impl RecordingDaemonClient {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
        }
    }

    fn take_requests(&self) -> Vec<DaemonRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

#[async_trait]
impl DaemonClient for RecordingDaemonClient {
    async fn send(&self, req: DaemonRequest) -> Result<DaemonResponse, String> {
        let resp = match &req {
            DaemonRequest::ListTargets { .. } => DaemonResponse::Targets {
                apps: Vec::new(),
                targets: Vec::new(),
                mobile: None,
            },
            DaemonRequest::Observe { target, .. } => DaemonResponse::Observed(Box::new(ObserveResult {
                target: target.clone(),
                channel: ChannelKind::Adb,
                snapshot_id: Some(SnapshotId("snap_m1".into())),
                screenshot_id: Some(ScreenshotId("shot_m1".into())),
                observation: Some(ObservationOutput {
                    tree_text: "[e1] button \"OK\"".into(),
                    total_lines: 1,
                    offset: 0,
                    limit: 300,
                    has_more: false,
                    next_offset: None,
                    truncated: false,
                    diff: None,
                }),
                tree: None,
                image_png_base64: None,
                image_mime: None,
                image_width: Some(1080),
                image_height: Some(2400),
                screen_bounds: None,
                window_bounds: None,
                image_bounds: None,
                scale_factor: Some(1.0),
                tree_space: Some("device_px".into()),
                dirty_roi_norm: None,
                screen_locked: false,
                window_minimized: false,
                wait_matched: None,
            })),
            _ => DaemonResponse::Action(ActionReceipt::success(ChannelKind::Adb, 4, true)),
        };
        self.requests.lock().unwrap().push(req);
        Ok(resp)
    }
}

#[tokio::test]
async fn mcp_server_exposes_self_teaching_instructions_and_all_18_tools() {
    let engine = AnyCuEngine::new_default();
    let server = AnyCuMcpServer::new(Arc::new(InProcessDaemonClient::new(engine)));

    let info = server.get_info();
    assert!(info.capabilities.tools.is_some());
    assert!(info.capabilities.resources.is_some());
    assert_eq!(info.instructions.as_deref(), Some(MCP_INSTRUCTIONS));
    assert!(
        MCP_INSTRUCTIONS.chars().count() <= 1000,
        "MCP_INSTRUCTIONS must stay concise (<= 1000 chars) to avoid host truncation, got {}",
        MCP_INSTRUCTIONS.chars().count()
    );
    assert!(
        !MCP_INSTRUCTIONS.contains("WeChat"),
        "MCP_INSTRUCTIONS should not hardcode single-app workarounds"
    );
    assert!(
        MCP_INSTRUCTIONS.contains("MobileDevice") && MCP_INSTRUCTIONS.contains("mobile"),
        "MCP_INSTRUCTIONS should mention MobileDevice and mobile tool"
    );

    let tools = server.tool_router.list_all();
    assert_eq!(tools.len(), 18, "expected 16 atomic + 2 script tools");
    for expected in [
        "list_targets",
        "launch_app",
        "observe",
        "click",
        "type_text",
        "set_value",
        "paste",
        "press_key",
        "scroll",
        "select",
        "drag",
        "browser_tab",
        "browser_eval",
        "workspace",
        "mobile",
        "service_info",
        "run_script",
        "reset_script",
    ] {
        assert!(
            tools.iter().any(|t| t.name == expected),
            "missing MCP tool `{expected}`"
        );
    }

    let mobile_tool = tools.iter().find(|t| t.name == "mobile").unwrap();
    let mobile_schema = serde_json::to_value(&mobile_tool.input_schema).unwrap();
    assert_eq!(mobile_schema["type"], "object");

    for name in ["scroll", "drag"] {
        let tool = tools.iter().find(|t| t.name == name).unwrap();
        let schema_str = serde_json::to_string(&tool.input_schema).unwrap();
        assert!(
            schema_str.contains("channel_pref"),
            "`{name}` tool schema must expose `channel_pref`"
        );
    }

    let info_res = server.service_info().await.unwrap();
    assert!(!info_res.content.is_empty());

    let script_res = server
        .run_script(Parameters(anycu_mcp::server::RunScriptParams {
            code: "const s = await anycu.serviceInfo(); return { zeroHijack: s.zero_hijack_enforced };".into(),
            scope: Some("cell".into()),
            timeout_ms: Some(5000),
            session_id: None,
        }))
        .await
        .unwrap();
    assert_eq!(script_res.is_error, Some(false));

    let empty_reset: anycu_mcp::server::ResetScriptParams =
        serde_json::from_str("{}").expect("empty {} should deserialize into ResetScriptParams");
    let reset_res = server.reset_script(Parameters(empty_reset)).await.unwrap();
    assert_ne!(reset_res.is_error, Some(true));
}

#[tokio::test]
async fn mcp_mobile_tool_validation_channel_pref_and_unified_mobile_target_routing() {
    let recorder = Arc::new(RecordingDaemonClient::new());
    let server = AnyCuMcpServer::new(recorder.clone());

    let mobile_target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };

    // 1. Mobile Swipe with x/y requires screenshot_id.
    let swipe_missing_shot: anycu_mcp::server::MobileParams = serde_json::from_value(serde_json::json!({
        "sub_action": "swipe",
        "device_id": "emulator-5554",
        "direction": "up",
        "x": 300.0,
        "y": 900.0
    }))
    .unwrap();
    let err = server.mobile(Parameters(swipe_missing_shot)).await.unwrap_err();
    assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);

    // 2. Mobile Swipe with only x (missing y & screenshot_id) fails INVALID_PARAMS.
    let swipe_partial_xy: anycu_mcp::server::MobileParams = serde_json::from_value(serde_json::json!({
        "sub_action": "swipe",
        "device_id": "emulator-5554",
        "direction": "down",
        "x": 300.0,
        "screenshot_id": "shot_1"
    }))
    .unwrap();
    let err = server.mobile(Parameters(swipe_partial_xy)).await.unwrap_err();
    assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);

    // 3. Mobile Batch with Swipe step missing screenshot_id fails INVALID_PARAMS.
    let batch_missing_shot: anycu_mcp::server::MobileParams = serde_json::from_value(serde_json::json!({
        "sub_action": "batch",
        "device_id": "emulator-5554",
        "steps": [
            { "op": "swipe", "direction": "up", "x": 100.0, "y": 400.0 }
        ]
    }))
    .unwrap();
    let err = server.mobile(Parameters(batch_missing_shot)).await.unwrap_err();
    assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);

    // 4. Valid mobile commands route cleanly as ActionRequest::Mobile.
    let list_params: anycu_mcp::server::MobileParams = serde_json::from_value(serde_json::json!({
        "sub_action": "list_devices"
    }))
    .unwrap();
    let res = server.mobile(Parameters(list_params)).await.unwrap();
    assert_eq!(res.is_error, Some(false));

    let grounded_swipe: anycu_mcp::server::MobileParams = serde_json::from_value(serde_json::json!({
        "sub_action": "swipe",
        "device_id": "emulator-5554",
        "direction": "up",
        "x": 500.0,
        "y": 1000.0,
        "screenshot_id": "shot_m1",
        "channel_pref": "bg_msg"
    }))
    .unwrap();
    let res = server.mobile(Parameters(grounded_swipe)).await.unwrap();
    assert_eq!(res.is_error, Some(false));

    // 5. Unified tools (`list_targets`, `observe`, `click`, `type_text`, `press_key`, `scroll`, `drag`)
    // accept `TargetId::MobileDevice` and wire `channel_pref` cleanly.
    server
        .list_targets(Parameters(Default::default()))
        .await
        .unwrap();

    server
        .observe(Parameters(serde_json::from_value(serde_json::json!({
            "target": mobile_target,
            "mode": "full"
        }))
        .unwrap()))
        .await
        .unwrap();

    server
        .click(Parameters(serde_json::from_value(serde_json::json!({
            "target": mobile_target,
            "x": 120.0,
            "y": 340.0,
            "screenshot_id": "shot_m1",
            "channel_pref": "bg_msg"
        }))
        .unwrap()))
        .await
        .unwrap();

    server
        .type_text(Parameters(serde_json::from_value(serde_json::json!({
            "target": mobile_target,
            "text": "hello android",
            "ref_id": "e1",
            "snapshot_id": "snap_m1"
        }))
        .unwrap()))
        .await
        .unwrap();

    server
        .press_key(Parameters(serde_json::from_value(serde_json::json!({
            "target": mobile_target,
            "keys": "home"
        }))
        .unwrap()))
        .await
        .unwrap();

    server
        .scroll(Parameters(serde_json::from_value(serde_json::json!({
            "target": mobile_target,
            "x": 540.0,
            "y": 1200.0,
            "screenshot_id": "shot_m1",
            "direction": "down",
            "channel_pref": "bg_msg"
        }))
        .unwrap()))
        .await
        .unwrap();

    server
        .drag(Parameters(serde_json::from_value(serde_json::json!({
            "target": mobile_target,
            "from": { "x": 200.0, "y": 1200.0 },
            "to": { "x": 200.0, "y": 400.0 },
            "screenshot_id": "shot_m1",
            "steps": 10,
            "channel_pref": "bg_msg"
        }))
        .unwrap()))
        .await
        .unwrap();

    // Also verify default channel_pref on ScrollParams/DragParams when omitted.
    let scroll_default: anycu_mcp::server::ScrollParams = serde_json::from_value(serde_json::json!({
        "target": mobile_target,
        "direction": "up"
    }))
    .unwrap();
    assert!(scroll_default.channel_pref.is_none());

    let drag_default: anycu_mcp::server::DragParams = serde_json::from_value(serde_json::json!({
        "target": mobile_target,
        "from": { "x": 1.0, "y": 2.0 },
        "to": { "x": 3.0, "y": 4.0 },
        "screenshot_id": "shot_m1"
    }))
    .unwrap();
    assert!(drag_default.channel_pref.is_none());

    let reqs = recorder.take_requests();
    assert!(matches!(
        &reqs[0],
        DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::ListDevices
            }
        }
    ));
    assert!(matches!(
        &reqs[1],
        DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::Swipe {
                    device_id,
                    channel_pref: ActionChannelPreference::BgMsg,
                    ..
                }
            }
        } if device_id == "emulator-5554"
    ));
    assert!(matches!(&reqs[2], DaemonRequest::ListTargets { .. }));
    assert!(matches!(
        &reqs[3],
        DaemonRequest::Observe {
            target: TargetId::MobileDevice { device_id, platform: MobilePlatform::Android },
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            ..
        } if device_id == "emulator-5554"
    ));
    assert!(matches!(
        &reqs[4],
        DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: TargetId::MobileDevice { device_id, .. },
                locator: TargetLocator::Coords { .. },
                channel_pref: ActionChannelPreference::BgMsg,
                ..
            }
        } if device_id == "emulator-5554"
    ));
    assert!(matches!(
        &reqs[5],
        DaemonRequest::ExecuteAction {
            request: ActionRequest::TypeText {
                target: TargetId::MobileDevice { device_id, .. },
                locator: Some(TargetLocator::Ref { .. }),
                ..
            }
        } if device_id == "emulator-5554"
    ));
    assert!(matches!(
        &reqs[6],
        DaemonRequest::ExecuteAction {
            request: ActionRequest::PressKey {
                target: TargetId::MobileDevice { device_id, .. },
                ..
            }
        } if device_id == "emulator-5554"
    ));
    assert!(matches!(
        &reqs[7],
        DaemonRequest::ExecuteAction {
            request: ActionRequest::Scroll {
                target: TargetId::MobileDevice { device_id, .. },
                channel_pref: ActionChannelPreference::BgMsg,
                ..
            }
        } if device_id == "emulator-5554"
    ));
    assert!(matches!(
        &reqs[8],
        DaemonRequest::ExecuteAction {
            request: ActionRequest::Drag {
                target: TargetId::MobileDevice { device_id, .. },
                from: Point { x: 200.0, y: 1200.0 },
                to: Point { x: 200.0, y: 400.0 },
                screenshot_id: ScreenshotId(sid),
                steps: 10,
                channel_pref: ActionChannelPreference::BgMsg,
            }
        } if device_id == "emulator-5554" && sid == "shot_m1"
    ));
}
