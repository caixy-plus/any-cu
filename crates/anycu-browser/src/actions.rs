use std::time::Duration;

use anycu_core::MouseButton;
use serde_json::{Value, json};

use crate::transport::{BrowserError, CdpClient};

fn button_str(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

/// Dispatches a background humanized click in the target tab without focusing/activating the browser window.
pub async fn dispatch_humanized_click(
    client: &CdpClient,
    session_id: Option<&str>,
    x: f64,
    y: f64,
    button: MouseButton,
    count: u8,
    hold_ms: u64,
) -> Result<(), BrowserError> {
    let jitter_x = (fastrand::f64() - 0.5) * 1.8;
    let jitter_y = (fastrand::f64() - 0.5) * 1.8;
    let cx = (x + jitter_x).max(0.0);
    let cy = (y + jitter_y).max(0.0);
    let btn = button_str(button);

    client
        .send(
            "Input.dispatchMouseEvent",
            Some(json!({
                "type": "mouseMoved",
                "x": cx,
                "y": cy,
            })),
            session_id,
        )
        .await?;

    let move_pause = 18 + fastrand::u64(0..24);
    tokio::time::sleep(Duration::from_millis(move_pause)).await;

    let click_count = count.clamp(1, 3);
    for idx in 1..=click_count {
        client
            .send(
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mousePressed",
                    "x": cx,
                    "y": cy,
                    "button": btn,
                    "clickCount": idx,
                })),
                session_id,
            )
            .await?;

        let hold = hold_ms.clamp(15, 500);
        tokio::time::sleep(Duration::from_millis(hold)).await;

        client
            .send(
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mouseReleased",
                    "x": cx,
                    "y": cy,
                    "button": btn,
                    "clickCount": idx,
                })),
                session_id,
            )
            .await?;
    }

    Ok(())
}

pub async fn dispatch_insert_text(
    client: &CdpClient,
    session_id: Option<&str>,
    text: &str,
) -> Result<(), BrowserError> {
    client
        .send(
            "Input.insertText",
            Some(json!({ "text": text })),
            session_id,
        )
        .await?;
    Ok(())
}

pub async fn dispatch_key_sequence(
    client: &CdpClient,
    session_id: Option<&str>,
    keys: &str,
) -> Result<(), BrowserError> {
    for token in keys.split_whitespace() {
        let parts: Vec<&str> = token.split('+').collect();
        let main_key = parts.last().copied().unwrap_or("");
        let mut modifiers = 0u8;
        for mod_key in &parts[..parts.len().saturating_sub(1)] {
            modifiers |= match mod_key.to_ascii_lowercase().as_str() {
                "alt" | "option" => 1,
                "ctrl" | "control" => 2,
                "cmd" | "meta" | "super" => 4,
                "shift" => 8,
                _ => 0,
            };
        }
        let key_name = normalize_cdp_key(main_key);
        client
            .send(
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyDown",
                    "key": key_name,
                    "modifiers": modifiers,
                })),
                session_id,
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(12 + fastrand::u64(0..15))).await;
        client
            .send(
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyUp",
                    "key": key_name,
                    "modifiers": modifiers,
                })),
                session_id,
            )
            .await?;
    }
    Ok(())
}

pub async fn dispatch_scroll(
    client: &CdpClient,
    session_id: Option<&str>,
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
) -> Result<(), BrowserError> {
    client
        .send(
            "Input.dispatchMouseEvent",
            Some(json!({
                "type": "mouseWheel",
                "x": x,
                "y": y,
                "deltaX": dx,
                "deltaY": dy,
            })),
            session_id,
        )
        .await?;
    Ok(())
}

pub async fn focus_backend_node(
    client: &CdpClient,
    session_id: Option<&str>,
    backend_node_id: i64,
) -> Result<(), BrowserError> {
    client
        .send(
            "DOM.focus",
            Some(json!({ "backendNodeId": backend_node_id })),
            session_id,
        )
        .await?;
    Ok(())
}

pub async fn set_file_input_files(
    client: &CdpClient,
    session_id: Option<&str>,
    backend_node_id: i64,
    files: &[String],
) -> Result<(), BrowserError> {
    client
        .send(
            "DOM.setFileInputFiles",
            Some(json!({
                "backendNodeId": backend_node_id,
                "files": files,
            })),
            session_id,
        )
        .await?;
    Ok(())
}

pub async fn handle_js_dialog(
    client: &CdpClient,
    session_id: Option<&str>,
    accept: bool,
    prompt_text: Option<&str>,
) -> Result<(), BrowserError> {
    let mut params = json!({ "accept": accept });
    if let Some(txt) = prompt_text {
        params["promptText"] = Value::String(txt.to_string());
    }
    client
        .send("Page.handleJavaScriptDialog", Some(params), session_id)
        .await?;
    Ok(())
}

const ANYCU_ISOLATED_WORLD_NAME: &str = "anycu_isolated";

/// Creates a named isolated world (`Page.createIsolatedWorld`) on the main frame without calling
/// `Runtime.enable`, returning its `executionContextId`.
pub async fn create_named_isolated_world(
    client: &CdpClient,
    session_id: Option<&str>,
    world_name: &str,
) -> Result<i64, BrowserError> {
    let frame_tree = client.send("Page.getFrameTree", None, session_id).await?;
    let frame_id = frame_tree
        .pointer("/frameTree/frame/id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| BrowserError::InvalidResponse("missing main frame id".into()))?;

    let world = client
        .send(
            "Page.createIsolatedWorld",
            Some(json!({
                "frameId": frame_id,
                "worldName": world_name,
                "grantUniveralAccess": true,
            })),
            session_id,
        )
        .await?;
    world
        .get("executionContextId")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| BrowserError::InvalidResponse("missing executionContextId".into()))
}

/// Evaluates JavaScript inside an existing isolated `executionContextId`.
pub async fn eval_in_existing_context(
    client: &CdpClient,
    session_id: Option<&str>,
    context_id: i64,
    expression: &str,
) -> Result<Value, BrowserError> {
    eval_with_timeout(
        client,
        session_id,
        context_id,
        expression,
        Duration::from_secs(20),
    )
    .await
}

pub(crate) async fn eval_with_timeout(
    client: &CdpClient,
    session_id: Option<&str>,
    context_id: i64,
    expression: &str,
    timeout: Duration,
) -> Result<Value, BrowserError> {
    let res = client
        .send_with_timeout(
            "Runtime.evaluate",
            Some(json!({
                "expression": expression,
                "contextId": context_id,
                "awaitPromise": true,
                "returnByValue": true,
            })),
            session_id,
            timeout,
        )
        .await?;

    if let Some(exc) = res.get("exceptionDetails") {
        return Err(BrowserError::Protocol {
            code: -32000,
            message: format!("JS exception: {exc}"),
        });
    }
    Ok(res
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

/// Evaluates JavaScript inside a freshly created isolated world (`Page.createIsolatedWorld`),
/// avoiding `Runtime.enable` and main-world debugger detection side effects.
pub async fn eval_in_isolated_world(
    client: &CdpClient,
    session_id: Option<&str>,
    expression: &str,
) -> Result<Value, BrowserError> {
    let context_id =
        create_named_isolated_world(client, session_id, ANYCU_ISOLATED_WORLD_NAME).await?;
    eval_in_existing_context(client, session_id, context_id, expression).await
}

fn normalize_cdp_key(raw: &str) -> &str {
    match raw.to_ascii_lowercase().as_str() {
        "return" | "enter" => "Enter",
        "esc" | "escape" => "Escape",
        "tab" => "Tab",
        "backspace" => "Backspace",
        "delete" => "Delete",
        "space" => " ",
        "up" | "arrowup" => "ArrowUp",
        "down" | "arrowdown" => "ArrowDown",
        "left" | "arrowleft" => "ArrowLeft",
        "right" | "arrowright" => "ArrowRight",
        _ => raw,
    }
}
