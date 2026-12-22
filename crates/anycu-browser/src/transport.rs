use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// CDP methods forbidden by `STEALTH_FIRST_NO_EXTENSION_DEFAULT`.
/// - `Runtime.enable` & `Console.enable` trigger V8 object serialization leaks detected by anti-bot scripts.
/// - `Page.bringToFront` & `Target.activateTarget` steal window/tab focus from the user.
pub const FORBIDDEN_CDP_METHODS: &[&str] = &[
    "Runtime.enable",
    "Console.enable",
    "Page.bringToFront",
    "Target.activateTarget",
];

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("stealth policy blocked CDP method: {0}")]
    StealthPolicyBlocked(String),
    #[error("CDP transport error: {0}")]
    Transport(String),
    #[error("CDP protocol error ({code}): {message}")]
    Protocol { code: i64, message: String },
    #[error("no browser binary or native debug endpoint found: {0}")]
    NotFound(String),
    #[error("permission denied reading browser DevToolsActivePort ({path}): {detail}")]
    PermissionDenied { path: String, detail: String },
    #[error("Chrome remote debugging approval dialog is waiting for user confirmation: {0}")]
    AwaitingUserApproval(String),
    #[error("the user closed the debugging session on their main Chrome")]
    DisconnectedByUser,
    #[error("invalid response or missing field: {0}")]
    InvalidResponse(String),
    #[error("timeout waiting for browser condition")]
    Timeout,
}

#[derive(Debug, Clone, Serialize)]
struct CdpOutgoing<'a> {
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "sessionId")]
    session_id: Option<&'a str>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CdpEvent {
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default, rename = "sessionId")]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CdpIncoming {
    id: Option<u64>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    result: Option<Value>,
    error: Option<CdpIncomingError>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CdpIncomingError {
    code: i64,
    message: String,
}

type PendingCdpMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, BrowserError>>>>>;

// No await inside the map lock: a cancelled future must remove its waiter
// synchronously, even if the remote renderer never responds.
struct PendingCommand<'a>(&'a PendingCdpMap, u64);

impl Drop for PendingCommand<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}

pub struct CdpClient {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<String>,
    pending: PendingCdpMap,
    events: broadcast::Sender<CdpEvent>,
    alive: Arc<AtomicBool>,
}

impl CdpClient {
    pub fn check_stealth_policy(method: &str) -> Result<(), BrowserError> {
        let trimmed = method.trim();
        if FORBIDDEN_CDP_METHODS
            .iter()
            .any(|forbidden| forbidden.eq_ignore_ascii_case(trimmed))
            || trimmed.eq_ignore_ascii_case("Target.sendMessageToTarget")
        {
            return Err(BrowserError::StealthPolicyBlocked(trimmed.to_string()));
        }
        Ok(())
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn close_and_drain(alive: &AtomicBool, pending: &PendingCdpMap, reason: &str) {
        alive.store(false, Ordering::Release);
        let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
        for (_, sender) in map.drain() {
            let _ = sender.send(Err(BrowserError::Transport(reason.to_string())));
        }
    }

    pub async fn connect_ws(ws_url: &str) -> Result<Arc<Self>, BrowserError> {
        Self::connect_ws_with_timeout(ws_url, Duration::from_secs(30)).await
    }

    pub async fn connect_ws_with_timeout(
        ws_url: &str,
        timeout: Duration,
    ) -> Result<Arc<Self>, BrowserError> {
        let (ws_stream, _) = tokio::time::timeout(timeout, connect_async(ws_url))
            .await
            .map_err(|_| BrowserError::Timeout)?
            .map_err(|e| BrowserError::Transport(format!("WebSocket connect failed: {e}")))?;
        let (mut write, mut read) = ws_stream.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: PendingCdpMap = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel(256);
        let alive = Arc::new(AtomicBool::new(true));

        let client = Arc::new(Self {
            next_id: AtomicU64::new(1),
            tx: out_tx,
            pending: pending.clone(),
            events: events_tx.clone(),
            alive: Arc::clone(&alive),
        });

        let alive_w = Arc::clone(&alive);
        let pending_w = pending.clone();
        tokio::spawn(async move {
            let mut keepalive = tokio::time::interval(Duration::from_secs(25));
            keepalive.tick().await;
            loop {
                tokio::select! {
                    maybe_msg = out_rx.recv() => {
                        let Some(msg) = maybe_msg else {
                            break;
                        };
                        if write.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    _ = keepalive.tick() => {
                        if write.send(Message::Ping(Vec::new().into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            Self::close_and_drain(&alive_w, &pending_w, "WebSocket writer closed");
        });

        let alive_r = Arc::clone(&alive);
        tokio::spawn(async move {
            while let Some(frame) = read.next().await {
                let Ok(msg) = frame else {
                    break;
                };
                match msg {
                    Message::Text(text) => {
                        Self::handle_incoming_json(&text, &pending, &events_tx);
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            Self::close_and_drain(&alive_r, &pending, "WebSocket closed");
        });

        Ok(client)
    }

    #[cfg(unix)]
    pub fn from_pipe_files(
        read_pipe: tokio::fs::File,
        write_pipe: tokio::fs::File,
    ) -> Arc<Self> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: PendingCdpMap = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel(256);
        let alive = Arc::new(AtomicBool::new(true));

        let client = Arc::new(Self {
            next_id: AtomicU64::new(1),
            tx: out_tx,
            pending: pending.clone(),
            events: events_tx.clone(),
            alive: Arc::clone(&alive),
        });

        let alive_w = Arc::clone(&alive);
        let pending_w = pending.clone();
        tokio::spawn(async move {
            let mut writer = write_pipe;
            while let Some(msg) = out_rx.recv().await {
                if writer.write_all(msg.as_bytes()).await.is_err() {
                    break;
                }
                if writer.write_all(&[0u8]).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
            Self::close_and_drain(&alive_w, &pending_w, "CDP pipe writer closed");
        });

        let alive_r = Arc::clone(&alive);
        tokio::spawn(async move {
            let mut reader = BufReader::new(read_pipe);
            let mut buf = Vec::with_capacity(8192);
            loop {
                buf.clear();
                match reader.read_until(0u8, &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if buf.last() == Some(&0u8) {
                            buf.pop();
                        }
                        if let Ok(text) = std::str::from_utf8(&buf)
                            && !text.is_empty()
                        {
                            Self::handle_incoming_json(text, &pending, &events_tx);
                        }
                    }
                }
            }
            Self::close_and_drain(&alive_r, &pending, "CDP pipe closed");
        });

        client
    }

    fn handle_incoming_json(
        text: &str,
        pending: &PendingCdpMap,
        events_tx: &broadcast::Sender<CdpEvent>,
    ) {
        let Ok(parsed) = serde_json::from_str::<CdpIncoming>(text) else {
            return;
        };
        if let Some(id) = parsed.id {
            let tx = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some(tx) = tx {
                let res = if let Some(err) = parsed.error {
                    Err(BrowserError::Protocol {
                        code: err.code,
                        message: err.message,
                    })
                } else {
                    Ok(parsed.result.unwrap_or(Value::Null))
                };
                let _ = tx.send(res);
            }
        } else if let Some(method) = parsed.method {
            let _ = events_tx.send(CdpEvent {
                method,
                params: parsed.params,
                session_id: parsed.session_id,
            });
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    fn encode_command(
        &self,
        method: &str,
        params: Option<&Value>,
        session_id: Option<&str>,
    ) -> Result<(u64, String), BrowserError> {
        let method = method.trim();
        Self::check_stealth_policy(method)?;
        if !self.is_alive() {
            return Err(BrowserError::Transport("CDP connection closed".into()));
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::to_string(&CdpOutgoing {
            id,
            method,
            params,
            session_id,
        })
        .map_err(|e| BrowserError::Transport(e.to_string()))?;
        Ok((id, payload))
    }

    // Queue teardown in command order, even on cancellation. No reply waiter
    // or additional 20s command timeout after the caller's settle deadline.
    pub(crate) fn stop_lifecycle_events(&self, session: &str) {
        if let Ok((_, payload)) = self.encode_command(
            "Page.setLifecycleEventsEnabled",
            Some(&serde_json::json!({"enabled": false})),
            Some(session),
        ) {
            let _ = self.tx.send(payload);
        }
    }

    pub async fn send(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<Value, BrowserError> {
        self.send_with_timeout(method, params, session_id, Duration::from_secs(20))
            .await
    }

    pub(crate) async fn send_with_timeout(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, BrowserError> {
        let (id, payload) = self.encode_command(method, params.as_ref(), session_id)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if !self.is_alive() {
                return Err(BrowserError::Transport("CDP connection closed".into()));
            }
            map.insert(id, tx);
        }
        let _pending = PendingCommand(&self.pending, id);
        if self.tx.send(payload).is_err() {
            return Err(BrowserError::Transport("CDP writer task closed".into()));
        }

        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| BrowserError::Timeout)?
            .map_err(|_| BrowserError::Transport("CDP response channel dropped".into()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_command_releases_its_waiter_without_a_reply() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = CdpClient {
            next_id: AtomicU64::new(1),
            tx,
            pending: Default::default(),
            events: broadcast::channel(1).0,
            alive: Arc::new(AtomicBool::new(true)),
        };
        tokio::select! {
            _ = client.send("Page.getFrameTree", None, Some("s")) => panic!("unexpected reply"),
            message = rx.recv() => assert!(message.is_some()),
        }
        assert!(client.pending.try_lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stealth_policy_blocks_case_whitespace_and_send_message_to_target() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = CdpClient {
            next_id: AtomicU64::new(1),
            tx,
            pending: Default::default(),
            events: broadcast::channel(1).0,
            alive: Arc::new(AtomicBool::new(true)),
        };

        let cases = [
            (" runtime.enable ", None),
            ("CONSOLE.ENABLE", None),
            ("  page.bringToFront\t", None),
            ("target.activateTarget", None),
            (
                "Target.sendMessageToTarget",
                Some(serde_json::json!({
                    "targetId": "t1",
                    "message": r#"{"id":1,"method":"Runtime.enable"}"#,
                })),
            ),
            ("  target.sendmessagetotarget ", None),
        ];

        for (method, params) in cases {
            assert!(matches!(
                CdpClient::check_stealth_policy(method),
                Err(BrowserError::StealthPolicyBlocked(_))
            ));
            let err = client.send(method, params, None).await.unwrap_err();
            assert!(
                matches!(err, BrowserError::StealthPolicyBlocked(_)),
                "expected StealthPolicyBlocked for {method:?}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn ws_close_frame_immediately_fails_pending_request() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            // Wait for incoming command, then send a Close frame without replying.
            let _ = ws.next().await;
            let _ = ws.send(Message::Close(None)).await;
        });

        let client = CdpClient::connect_ws(&format!("ws://{addr}")).await.unwrap();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            client.send("Page.getFrameTree", None, Some("s")),
        )
        .await
        .expect("pending command must fail promptly on Close frame");
        assert!(matches!(res, Err(BrowserError::Transport(_))));
        assert!(!client.is_alive());
    }
}
