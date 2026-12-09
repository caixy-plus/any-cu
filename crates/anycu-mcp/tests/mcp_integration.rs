use std::sync::Arc;

use anycu_daemon::AnyCuEngine;
use anycu_mcp::{AnyCuMcpServer, InProcessDaemonClient, MCP_INSTRUCTIONS};
use rmcp::ServerHandler;
use rmcp::handler::server::wrapper::Parameters;

#[tokio::test]
async fn mcp_server_exposes_self_teaching_instructions_and_all_17_tools() {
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

    let tools = server.tool_router.list_all();
    assert_eq!(tools.len(), 17, "expected 15 atomic + 2 script tools");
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
        "service_info",
        "run_script",
        "reset_script",
    ] {
        assert!(
            tools.iter().any(|t| t.name == expected),
            "missing MCP tool `{expected}`"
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
