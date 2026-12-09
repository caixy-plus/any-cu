use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anycu_browser::BrowserManager;
use anycu_core::{HudEvent, PreviewFrame, Rect, TargetId};
use anycu_platform::{DesktopBackend, PlatformError};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;

/// Manages on-demand GPU preview frame streaming for the expanded HUD window.
/// Enforces `ZERO_IDLE_OVERHEAD`: when `subscribers == 0` (capsule collapsed or hidden),
/// zero capture tasks or polling timers run (0 FPS).
pub struct PreviewHub {
    subscribers: AtomicUsize,
    active_target: Mutex<Option<TargetId>>,
    last_highlight: Mutex<Option<(String, Rect)>>,
    task: Mutex<Option<JoinHandle<()>>>,
    rt_handle: Mutex<Option<tokio::runtime::Handle>>,
}

impl Default for PreviewHub {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewHub {
    pub fn new() -> Self {
        Self {
            subscribers: AtomicUsize::new(0),
            active_target: Mutex::new(None),
            last_highlight: Mutex::new(None),
            task: Mutex::new(None),
            rt_handle: Mutex::new(tokio::runtime::Handle::try_current().ok()),
        }
    }

    pub async fn set_runtime_handle(&self, handle: tokio::runtime::Handle) {
        *self.rt_handle.lock().await = Some(handle);
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::Relaxed)
    }

    pub async fn is_streaming(&self) -> bool {
        self.task.lock().await.is_some()
    }

    pub async fn set_highlight(&self, target_key: Option<String>, rect: Option<Rect>) {
        *self.last_highlight.lock().await = target_key.zip(rect);
    }

    pub async fn highlight_for_target(&self, target_key: &str) -> Option<Rect> {
        self.last_highlight
            .lock()
            .await
            .as_ref()
            .and_then(|(k, r)| (k == target_key).then_some(*r))
    }

    pub async fn set_subscription(
        self: &Arc<Self>,
        target: Option<TargetId>,
        enabled: bool,
        desktop: Arc<dyn DesktopBackend>,
        browser: Arc<BrowserManager>,
        hud_tx: broadcast::Sender<HudEvent>,
    ) {
        if enabled {
            self.subscribers.fetch_add(1, Ordering::Relaxed);
            if target.is_some() {
                *self.active_target.lock().await = target;
            }
            self.ensure_task_started(desktop, browser, hud_tx).await;
        } else {
            let prev = self.subscribers.load(Ordering::Relaxed);
            if prev > 0 {
                let next = self.subscribers.fetch_sub(1, Ordering::Relaxed) - 1;
                if next == 0 {
                    self.stop_task().await;
                }
            }
        }
    }

    pub async fn set_active_target(
        self: &Arc<Self>,
        target: TargetId,
        desktop: Arc<dyn DesktopBackend>,
        browser: Arc<BrowserManager>,
        hud_tx: broadcast::Sender<HudEvent>,
    ) {
        *self.active_target.lock().await = Some(target);
        if self.subscriber_count() > 0 {
            self.ensure_task_started(desktop, browser, hud_tx).await;
        }
    }

    async fn stop_task(&self) {
        if let Some(handle) = self.task.lock().await.take() {
            handle.abort();
        }
    }

    async fn ensure_task_started(
        self: &Arc<Self>,
        desktop: Arc<dyn DesktopBackend>,
        browser: Arc<BrowserManager>,
        hud_tx: broadcast::Sender<HudEvent>,
    ) {
        let mut guard = self.task.lock().await;
        if guard.is_some() {
            return;
        }
        let handle_opt = self
            .rt_handle
            .lock()
            .await
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        let Some(rt) = handle_opt else {
            tracing::warn!("PreviewHub::ensure_task_started called without Tokio runtime handle");
            return;
        };
        let hub = Arc::clone(self);
        let handle = rt.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(220));
            let mut last_browser_capture: Option<(String, Instant)> = None;
            let mut permission_notified = false;

            loop {
                interval.tick().await;
                if hub.subscriber_count() == 0 {
                    break;
                }
                let Some(target) = hub.active_target.lock().await.clone() else {
                    continue;
                };

                match target.clone() {
                    TargetId::DesktopWindow { pid, window_id, .. } => {
                        match desktop.capture_window_preview(pid, window_id, 640).await {
                            Ok(frame) => {
                                permission_notified = false;
                                let highlight = hub
                                    .last_highlight
                                    .lock()
                                    .await
                                    .as_ref()
                                    .and_then(|(k, r)| (*k == target.key()).then_some(*r));
                                let _ = hud_tx.send(HudEvent::PreviewFrame(PreviewFrame {
                                    target,
                                    width: frame.width,
                                    height: frame.height,
                                    rgba: frame.rgba_bytes,
                                    highlight_norm: highlight,
                                }));
                            }
                            Err(PlatformError::PermissionRequired(kind)) => {
                                if !permission_notified {
                                    permission_notified = true;
                                    let _ = hud_tx.send(HudEvent::PermissionRequired {
                                        kind,
                                        action_label: "实时预览窗口".into(),
                                    });
                                }
                                tokio::time::sleep(Duration::from_secs(2)).await;
                            }
                            Err(_) => {}
                        }
                    }
                    TargetId::BrowserTab { browser_id, tab_id } => {
                        let key = target.key();
                        if let Some((prev_key, last)) = &last_browser_capture
                            && *prev_key == key
                            && last.elapsed() < Duration::from_millis(500)
                        {
                            continue;
                        }
                        last_browser_capture = Some((key, Instant::now()));

                        if let Ok(jpeg_bytes) =
                            browser.capture_tab_preview_jpeg(&browser_id, &tab_id).await
                        {
                            let decoded = tokio::task::spawn_blocking(move || {
                                let img = image::load_from_memory_with_format(
                                    &jpeg_bytes,
                                    image::ImageFormat::Jpeg,
                                )
                                .ok()?;
                                let thumb = img.thumbnail(640, 400);
                                let rgba = thumb.to_rgba8();
                                let w = rgba.width();
                                let h = rgba.height();
                                Some((rgba.into_raw(), w, h))
                            })
                            .await
                            .ok()
                            .flatten();

                            if let Some((rgba, width, height)) = decoded {
                                let highlight = hub
                                    .last_highlight
                                    .lock()
                                    .await
                                    .as_ref()
                                    .and_then(|(k, r)| (*k == target.key()).then_some(*r));
                                let _ = hud_tx.send(HudEvent::PreviewFrame(PreviewFrame {
                                    target,
                                    width,
                                    height,
                                    rgba,
                                    highlight_norm: highlight,
                                }));
                            }
                        }
                    }
                    TargetId::WorkspaceWindow { .. } => {}
                }
            }
        });
        *guard = Some(handle);
    }
}
