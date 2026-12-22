use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::time::{Instant, timeout};

use crate::actions::{create_named_isolated_world, eval_with_timeout};
use crate::transport::{BrowserError, CdpClient, CdpEvent};

struct LifecycleGuard<'a>(&'a CdpClient, &'a str);

impl Drop for LifecycleGuard<'_> {
    fn drop(&mut self) {
        self.0.stop_lifecycle_events(self.1);
    }
}

// Start listening before navigating: a cached document may commit before the
// command returns. A reload response alone says nothing about the new loader.
pub(super) async fn navigate(
    client: &CdpClient,
    session: &str,
    url: Option<&str>,
    timeout_ms: Option<u64>,
) -> Result<Value, BrowserError> {
    let before = client
        .send("Page.getFrameTree", None, Some(session))
        .await?;
    let frame = &before["frameTree"]["frame"];
    let old = frame["loaderId"]
        .as_str()
        .ok_or_else(|| BrowserError::InvalidResponse("missing main loader".into()))?;
    let _guard = LifecycleGuard(client, session);
    client
        .send(
            "Page.setLifecycleEventsEnabled",
            Some(json!({"enabled":true})),
            Some(session),
        )
        .await?;
    let mut events = client.subscribe_events();
    let response = match url {
        Some(url) => {
            client
                .send("Page.navigate", Some(json!({"url":url})), Some(session))
                .await
        }
        None => {
            client
                .send("Page.reload", Some(json!({"loaderId":old})), Some(session))
                .await
        }
    };
    let budget = timeout_ms.unwrap_or(10_000).min(45_000);
    let started = Instant::now();
    match response {
        Ok(v) if v["errorText"].is_string() || v["isDownload"] == true => {
            Err(BrowserError::InvalidResponse(
                v["errorText"]
                    .as_str()
                    .unwrap_or("download, not a document")
                    .into(),
            ))
        }
        Ok(mut v) => {
            let wait = async {
                let loader = if url.is_some() && v["loaderId"].is_null() {
                    // Same-document (e.g. hash) navigation has no new lifecycle.
                    old.to_owned()
                } else {
                    network_idle(&mut events, session, frame, v["loaderId"].as_str()).await?
                };
                let ctx =
                    create_named_isolated_world(client, Some(session), "anycu_settle").await?;
                let remaining = Duration::from_millis(budget).saturating_sub(started.elapsed());
                let code = DOM_QUIET.replace("$budget", &remaining.as_millis().to_string());
                let quiet = eval_with_timeout(client, Some(session), ctx, &code, remaining).await?;
                let after = client
                    .send("Page.getFrameTree", None, Some(session))
                    .await?;
                let current = &after["frameTree"]["frame"];
                if current["loaderId"] != loader || current["unreachableUrl"].is_string() {
                    return Err(BrowserError::InvalidResponse(
                        "navigation changed or failed".into(),
                    ));
                }
                Ok::<_, BrowserError>(quiet == true)
            };
            let settled = timeout(Duration::from_millis(budget), wait).await;
            v["settled"] = json!(matches!(settled, Ok(Ok(true))));
            v["timed_out"] = json!(matches!(
                settled,
                Err(_) | Ok(Ok(false)) | Ok(Err(BrowserError::Timeout))
            ));
            if matches!(settled, Ok(Err(_))) && v["timed_out"] == false {
                v["unavailable"] = json!(true);
            }
            Ok(v)
        }
        Err(err) => Err(err),
    }
}

async fn network_idle(
    events: &mut broadcast::Receiver<CdpEvent>,
    session: &str,
    frame: &Value,
    expected: Option<&str>,
) -> Result<String, BrowserError> {
    let mut loader = expected.map(str::to_owned);
    loop {
        let e = match events.recv().await {
            Ok(ev) => ev,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => {
                return Err(BrowserError::Transport("CDP event stream closed".into()));
            }
        };
        if e.session_id.as_deref() != Some(session) || e.params["frameId"] != frame["id"] {
            continue;
        }
        let Some(id) = e.params["loaderId"].as_str() else {
            continue;
        };
        // Page.reload does not return a loaderId. Pin its own navigation
        // start; another document replacing it must never confirm the reload.
        if loader.is_none()
            && e.method == "Page.frameStartedNavigating"
            && matches!(
                e.params["navigationType"].as_str(),
                Some("reload" | "reloadBypassingCache")
            )
            && frame["loaderId"] != id
        {
            loader = Some(id.to_owned());
        }
        if e.method == "Page.lifecycleEvent"
            && e.params["name"] == "networkIdle"
            && loader.as_deref() == Some(id)
        {
            return Ok(id.into());
        }
    }
}

// Observe only while waiting, in the isolated world. A hard stop also cleans
// up the observer if the requesting script is cancelled.
const DOM_QUIET: &str = r#"new Promise(resolve => {
    let quiet, stop;
    const finish = ok => {
        observer.disconnect();
        document.removeEventListener('readystatechange', reset);
        clearTimeout(quiet);
        clearTimeout(stop);
        resolve(ok);
    };
    const reset = () => {
        clearTimeout(quiet);
        if (document.readyState === 'complete') quiet = setTimeout(() => finish(true), 300);
    };
    const observer = new MutationObserver(reset);
    observer.observe(document, {subtree:true, childList:true, characterData:true, attributes:true});
    document.addEventListener('readystatechange', reset);
    stop = setTimeout(() => finish(false), $budget);
    reset();
})"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reload_ignores_idle_from_replacement_navigation() {
        let (tx, mut events) = broadcast::channel(8);
        for (method, loader, kind) in [
            ("Page.frameStartedNavigating", "reload-id", "reload"),
            (
                "Page.frameStartedNavigating",
                "replacement",
                "differentDocument",
            ),
            ("Page.lifecycleEvent", "replacement", ""),
            ("Page.lifecycleEvent", "reload-id", ""),
        ] {
            tx.send(CdpEvent {
                session_id: Some("s".into()),
                method: method.into(),
                params: json!({"frameId":"main","loaderId":loader,"navigationType":kind,
                    "name":"networkIdle"}),
            })
            .unwrap();
        }
        drop(tx);
        let frame = json!({"id":"main","loaderId":"old"});
        let loader = network_idle(&mut events, "s", &frame, None).await.unwrap();
        assert_eq!(loader, "reload-id");
    }
}
