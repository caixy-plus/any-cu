use std::sync::Arc;

use anycu_browser::actions::{
    dispatch_humanized_click, dispatch_insert_text, eval_in_isolated_world,
};
use anycu_browser::dom::build_tree_from_ax_json;
use anycu_browser::transport::{BrowserError, CdpClient, FORBIDDEN_CDP_METHODS};
use anycu_core::MouseButton;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn stealth_cdp_never_emits_runtime_enable_or_focus_stealing_methods() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded_methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = recorded_methods.clone();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let v: Value = serde_json::from_str(&text).unwrap();
            let id = v["id"].as_u64().unwrap();
            let method = v["method"].as_str().unwrap().to_string();
            recorded_clone.lock().await.push(method.clone());

            let result = match method.as_str() {
                "Target.getTargets" => json!({ "targetInfos": [] }),
                "Accessibility.getFullAXTree" => json!({
                    "nodes": [
                        {
                            "nodeId": "1",
                            "role": { "value": "RootWebArea" },
                            "name": { "value": "Mock" },
                            "childIds": ["2"]
                        },
                        {
                            "nodeId": "2",
                            "role": { "value": "button" },
                            "name": { "value": "Sign In" },
                            "backendDOMNodeId": 42,
                            "childIds": []
                        }
                    ]
                }),
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "main_frame" } } }),
                "Page.createIsolatedWorld" => json!({ "executionContextId": 99 }),
                "Runtime.evaluate" => json!({ "result": { "value": "ok_isolated" } }),
                "Page.captureScreenshot" => json!({ "data": "" }),
                _ => json!({}),
            };

            let resp = json!({ "id": id, "result": result });
            ws.send(Message::Text(resp.to_string().into()))
                .await
                .unwrap();
        }
    });

    let client = CdpClient::connect_ws(&format!("ws://{addr}")).await.unwrap();

    // Direct calls to forbidden methods must be blocked before hitting wire.
    for forbidden in FORBIDDEN_CDP_METHODS {
        let err = client.send(forbidden, None, None).await.unwrap_err();
        assert!(matches!(err, BrowserError::StealthPolicyBlocked(_)));
    }

    let ax = client
        .send("Accessibility.getFullAXTree", None, Some("s1"))
        .await
        .unwrap();
    let tree = build_tree_from_ax_json("Mock".into(), None, ax).unwrap();
    assert_eq!(tree.flatten().len(), 2);

    dispatch_humanized_click(&client, Some("s1"), 120.0, 40.0, MouseButton::Left, 1, 20)
        .await
        .unwrap();
    dispatch_insert_text(&client, Some("s1"), "hello")
        .await
        .unwrap();
    let val = eval_in_isolated_world(&client, Some("s1"), "1 + 1")
        .await
        .unwrap();
    assert_eq!(val, json!("ok_isolated"));
    client
        .send("Page.captureScreenshot", Some(json!({ "format": "png" })), Some("s1"))
        .await
        .unwrap();

    let methods = recorded_methods.lock().await;
    for forbidden in FORBIDDEN_CDP_METHODS {
        assert!(
            !methods.iter().any(|m| m == forbidden),
            "forbidden CDP method `{forbidden}` was emitted on the wire"
        );
    }

    let mouse_events: Vec<&String> = methods
        .iter()
        .filter(|m| m.as_str() == "Input.dispatchMouseEvent")
        .collect();
    assert_eq!(mouse_events.len(), 3);
}
