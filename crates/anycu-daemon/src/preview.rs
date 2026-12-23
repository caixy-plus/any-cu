use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anycu_browser::BrowserManager;
use anycu_core::{HudEvent, PreviewFrame, Rect, TargetId};
use anycu_mobile::MobileManager;
use anycu_platform::{DesktopBackend, PlatformError};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;

const MAX_PREVIEW_TARGETS: usize = 4;
const TARGET_IDLE_PRUNE_AFTER: Duration = Duration::from_secs(25);
const COMPACT_PREVIEW_MAX_WIDTH: u32 = 576;
const BACKGROUND_PREVIEW_MAX_WIDTH: u32 = 480;
const ZOOMED_PREVIEW_MAX_WIDTH: u32 = 1280;
const UNLINKED_MOBILE_SCREENCAP_MIN_INTERVAL: Duration = Duration::from_millis(750);
const MOBILE_LINK_CACHE_TTL: Duration = Duration::from_millis(2500);
type MobileLinkCache = HashMap<String, (Instant, Option<(u32, u64)>)>;

/// Manages on-demand GPU preview frame streaming for the floating HUD & PiP stack.
/// Enforces `ZERO_IDLE_OVERHEAD`: when `subscribers == 0`, zero capture tasks or polling timers run (0 FPS).
pub struct PreviewHub {
    subscribers: AtomicUsize,
    active_targets: Mutex<Vec<(TargetId, Instant)>>,
    highlights: Mutex<HashMap<String, (Rect, Instant)>>,
    zoomed_target: std::sync::Mutex<Option<String>>,
    task: Mutex<Option<JoinHandle<()>>>,
    rt_handle: Mutex<Option<tokio::runtime::Handle>>,
}

impl Default for PreviewHub {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PreviewHub {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.task.try_lock()
            && let Some(handle) = guard.take()
        {
            handle.abort();
        }
    }
}

impl PreviewHub {
    pub fn new() -> Self {
        Self {
            subscribers: AtomicUsize::new(0),
            active_targets: Mutex::new(Vec::new()),
            highlights: Mutex::new(HashMap::new()),
            zoomed_target: std::sync::Mutex::new(None),
            task: Mutex::new(None),
            rt_handle: Mutex::new(tokio::runtime::Handle::try_current().ok()),
        }
    }

    pub async fn set_runtime_handle(&self, handle: tokio::runtime::Handle) {
        *self.rt_handle.lock().await = Some(handle);
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::SeqCst)
    }

    pub async fn is_streaming(&self) -> bool {
        self.task
            .lock()
            .await
            .as_ref()
            .is_some_and(|h| !h.is_finished())
    }

    pub fn set_zoomed_target(&self, target_key: Option<String>) {
        *self.zoomed_target.lock().unwrap_or_else(|e| e.into_inner()) = target_key;
    }

    pub fn zoomed_target(&self) -> Option<String> {
        self.zoomed_target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn active_targets_snapshot(&self) -> Vec<TargetId> {
        let now = Instant::now();
        let zoomed = self.zoomed_target();
        let mut guard = self.active_targets.lock().await;
        let mut idx = 0usize;
        guard.retain(|(target, ts)| {
            let keep = idx == 0
                || now.saturating_duration_since(*ts) <= TARGET_IDLE_PRUNE_AFTER
                || zoomed.as_deref() == Some(target.key().as_str());
            idx += 1;
            keep
        });
        guard.iter().map(|(t, _)| t.clone()).collect()
    }

    pub async fn set_highlight(&self, target_key: Option<String>, rect: Option<Rect>) {
        match (target_key, rect) {
            (Some(key), Some(r)) => {
                self.highlights.lock().await.insert(key, (r, Instant::now()));
            }
            // Preserve the last pointer position between non-coordinate actions (e.g. observe, press_key)
            // so the virtual mouse pointer remains visible inside the zoomed preview.
            (Some(_), None) | (None, Some(_)) => {}
            (None, None) => {
                self.highlights.lock().await.clear();
            }
        }
    }

    pub async fn highlight_for_target(&self, target_key: &str) -> Option<Rect> {
        self.highlights
            .lock()
            .await
            .get(target_key)
            .map(|(r, _)| *r)
    }

    async fn upsert_target(&self, target: TargetId) {
        let now = Instant::now();
        let key = target.key();
        let zoomed = self.zoomed_target();
        let mut guard = self.active_targets.lock().await;
        guard.retain(|(existing, ts)| {
            existing.key() != key
                && (now.saturating_duration_since(*ts) <= TARGET_IDLE_PRUNE_AFTER
                    || zoomed.as_deref() == Some(existing.key().as_str()))
        });
        guard.insert(0, (target, now));
        while guard.len() > MAX_PREVIEW_TARGETS {
            if let Some(evict_pos) = guard
                .iter()
                .rposition(|(t, _)| zoomed.as_deref() != Some(t.key().as_str()))
            {
                guard.remove(evict_pos);
            } else {
                guard.pop();
            }
        }
    }

    pub async fn set_subscription(
        self: &Arc<Self>,
        target: Option<TargetId>,
        enabled: bool,
        desktop: Arc<dyn DesktopBackend>,
        browser: Arc<BrowserManager>,
        mobile: Arc<MobileManager>,
        hud_tx: broadcast::Sender<HudEvent>,
    ) {
        if enabled {
            self.subscribers.fetch_add(1, Ordering::SeqCst);
            if let Some(t) = target {
                self.upsert_target(t).await;
            }
            self.ensure_task_started(desktop, browser, mobile, hud_tx)
                .await;
        } else {
            let mut cur = self.subscribers.load(Ordering::SeqCst);
            let prev = loop {
                if cur == 0 {
                    break 0;
                }
                match self.subscribers.compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(p) => break p,
                    Err(actual) => cur = actual,
                }
            };
            if prev == 1 {
                self.stop_if_no_subscribers().await;
            }
        }
    }

    pub async fn set_active_target(
        self: &Arc<Self>,
        target: TargetId,
        desktop: Arc<dyn DesktopBackend>,
        browser: Arc<BrowserManager>,
        mobile: Arc<MobileManager>,
        hud_tx: broadcast::Sender<HudEvent>,
    ) {
        self.upsert_target(target).await;
        if self.subscriber_count() > 0 {
            self.ensure_task_started(desktop, browser, mobile, hud_tx)
                .await;
        }
    }

    async fn stop_if_no_subscribers(&self) {
        let mut guard = self.task.lock().await;
        if self.subscribers.load(Ordering::SeqCst) == 0 {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
            self.highlights.lock().await.clear();
            self.active_targets.lock().await.clear();
            self.set_zoomed_target(None);
        }
    }

    async fn ensure_task_started(
        self: &Arc<Self>,
        desktop: Arc<dyn DesktopBackend>,
        browser: Arc<BrowserManager>,
        mobile: Arc<MobileManager>,
        hud_tx: broadcast::Sender<HudEvent>,
    ) {
        let mut guard = self.task.lock().await;
        if self.subscribers.load(Ordering::SeqCst) == 0 {
            return;
        }
        if guard.as_ref().is_some_and(|h| !h.is_finished()) {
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
        let hub_weak = Arc::downgrade(self);
        let handle = rt.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(220));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut last_browser_capture: HashMap<String, Instant> = HashMap::new();
            let mut last_mobile_capture: HashMap<String, Instant> = HashMap::new();
            let mut mobile_link_cache: MobileLinkCache = HashMap::new();
            let mut permission_notified = false;
            let mut bg_rr_idx: usize = 0;

            loop {
                interval.tick().await;
                let Some(hub) = hub_weak.upgrade() else {
                    break;
                };
                if hub.subscriber_count() == 0 {
                    break;
                }
                let targets = hub.active_targets_snapshot().await;
                if targets.is_empty() {
                    continue;
                }

                let zoomed_key = hub.zoomed_target();
                let primary_idx = zoomed_key
                    .as_deref()
                    .and_then(|zk| targets.iter().position(|t| t.key() == zk))
                    .unwrap_or(0);
                let primary = targets[primary_idx].clone();
                let primary_is_zoomed = zoomed_key.as_deref() == Some(primary.key().as_str());
                let primary_max_w = if primary_is_zoomed {
                    ZOOMED_PREVIEW_MAX_WIDTH
                } else {
                    COMPACT_PREVIEW_MAX_WIDTH
                };

                capture_and_emit_target(
                    &hub,
                    &primary,
                    primary_max_w,
                    primary_is_zoomed,
                    &desktop,
                    &browser,
                    &mobile,
                    &hud_tx,
                    &mut last_browser_capture,
                    &mut last_mobile_capture,
                    &mut mobile_link_cache,
                    &mut permission_notified,
                )
                .await;

                if targets.len() > 1 {
                    let secondary_indices: Vec<usize> =
                        (0..targets.len()).filter(|&i| i != primary_idx).collect();
                    let sec = targets[secondary_indices[bg_rr_idx % secondary_indices.len()]].clone();
                    bg_rr_idx = bg_rr_idx.wrapping_add(1);
                    capture_and_emit_target(
                        &hub,
                        &sec,
                        BACKGROUND_PREVIEW_MAX_WIDTH,
                        false,
                        &desktop,
                        &browser,
                        &mobile,
                        &hud_tx,
                        &mut last_browser_capture,
                        &mut last_mobile_capture,
                        &mut mobile_link_cache,
                        &mut permission_notified,
                    )
                    .await;
                }
            }
        });
        *guard = Some(handle);
    }
}

#[allow(clippy::too_many_arguments)]
async fn capture_and_emit_target(
    hub: &PreviewHub,
    target: &TargetId,
    max_width: u32,
    zoomed: bool,
    desktop: &Arc<dyn DesktopBackend>,
    browser: &Arc<BrowserManager>,
    mobile: &Arc<MobileManager>,
    hud_tx: &broadcast::Sender<HudEvent>,
    last_browser_capture: &mut HashMap<String, Instant>,
    last_mobile_capture: &mut HashMap<String, Instant>,
    mobile_link_cache: &mut MobileLinkCache,
    permission_notified: &mut bool,
) {
    let key = target.key();
    match target {
        TargetId::DesktopWindow { pid, window_id, .. } => {
            match desktop.capture_window_preview(*pid, *window_id, max_width).await {
                Ok(frame) => {
                    *permission_notified = false;
                    let highlight_norm = hub.highlight_for_target(&key).await;
                    let _ = hud_tx.send(HudEvent::PreviewFrame(PreviewFrame {
                        target: target.clone(),
                        width: frame.width,
                        height: frame.height,
                        rgba: frame.rgba_bytes,
                        highlight_norm,
                    }));
                }
                Err(PlatformError::PermissionRequired(kind)) => {
                    if !*permission_notified {
                        *permission_notified = true;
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
            let throttle = Duration::from_millis(if zoomed { 380 } else { 550 });
            if let Some(last) = last_browser_capture.get(&key)
                && last.elapsed() < throttle
            {
                return;
            }
            last_browser_capture.insert(key.clone(), Instant::now());

            if let Ok(jpeg_bytes) = browser.capture_tab_preview_jpeg(browser_id, tab_id).await {
                let (tw, th) = if zoomed { (1280, 800) } else { (576, 360) };
                let decoded = tokio::task::spawn_blocking(move || {
                    let img =
                        image::load_from_memory_with_format(&jpeg_bytes, image::ImageFormat::Jpeg)
                            .ok()?;
                    let thumb = img.thumbnail(tw, th);
                    let rgba = thumb.to_rgba8();
                    let w = rgba.width();
                    let h = rgba.height();
                    Some((rgba.into_raw(), w, h))
                })
                .await
                .ok()
                .flatten();

                if let Some((rgba, width, height)) = decoded {
                    let highlight_norm = hub.highlight_for_target(&key).await;
                    let _ = hud_tx.send(HudEvent::PreviewFrame(PreviewFrame {
                        target: target.clone(),
                        width,
                        height,
                        rgba,
                        highlight_norm,
                    }));
                }
            }
        }
        TargetId::MobileDevice { device_id, .. } => {
            let cached_link = mobile_link_cache
                .get(&key)
                .filter(|(ts, _)| ts.elapsed() < MOBILE_LINK_CACHE_TTL)
                .map(|(_, link)| *link);

            let linked_win = match cached_link {
                Some(link) => link,
                None => {
                    let windows = desktop.list_windows(None).await.unwrap_or_default();
                    let devices = mobile.driver().list_devices().await.unwrap_or_default();
                    let resolved = mobile
                        .resolve_linked_window(device_id, &devices, &windows)
                        .await
                        .and_then(|lw| match lw.window_target {
                            TargetId::DesktopWindow { pid, window_id, .. } => {
                                Some((pid, window_id))
                            }
                            _ => None,
                        });
                    mobile_link_cache.insert(key.clone(), (Instant::now(), resolved));
                    resolved
                }
            };

            if let Some((pid, window_id)) = linked_win {
                match desktop.capture_window_preview(pid, window_id, max_width).await {
                    Ok(frame) => {
                        *permission_notified = false;
                        let highlight_norm = hub.highlight_for_target(&key).await;
                        let _ = hud_tx.send(HudEvent::PreviewFrame(PreviewFrame {
                            target: target.clone(),
                            width: frame.width,
                            height: frame.height,
                            rgba: frame.rgba_bytes,
                            highlight_norm,
                        }));
                        return;
                    }
                    Err(PlatformError::PermissionRequired(kind)) => {
                        if !*permission_notified {
                            *permission_notified = true;
                            let _ = hud_tx.send(HudEvent::PermissionRequired {
                                kind,
                                action_label: "实时预览模拟器窗口".into(),
                            });
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        return;
                    }
                    Err(_) => {
                        mobile_link_cache.remove(&key);
                    }
                }
            }

            if let Some(last) = last_mobile_capture.get(&key)
                && last.elapsed() < UNLINKED_MOBILE_SCREENCAP_MIN_INTERVAL
            {
                return;
            }
            last_mobile_capture.insert(key.clone(), Instant::now());

            if let Ok(png_bytes) = mobile.driver().screenshot_png(device_id).await {
                let (tw, th) = if zoomed {
                    (1280, 1280)
                } else {
                    (max_width.max(360), 720)
                };
                let decoded = tokio::task::spawn_blocking(move || {
                    let img = image::load_from_memory(&png_bytes).ok()?;
                    let thumb = img.thumbnail(tw, th);
                    let rgba = thumb.to_rgba8();
                    let w = rgba.width();
                    let h = rgba.height();
                    Some((rgba.into_raw(), w, h))
                })
                .await
                .ok()
                .flatten();

                if let Some((rgba, width, height)) = decoded {
                    let highlight_norm = hub.highlight_for_target(&key).await;
                    let _ = hud_tx.send(HudEvent::PreviewFrame(PreviewFrame {
                        target: target.clone(),
                        width,
                        height,
                        rgba,
                        highlight_norm,
                    }));
                }
            }
        }
        TargetId::WorkspaceWindow { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win_target(id: u64, app: &str) -> TargetId {
        TargetId::DesktopWindow {
            app_id: app.into(),
            pid: id as u32,
            window_id: id,
        }
    }

    #[tokio::test]
    async fn preview_hub_tracks_multi_targets_most_recent_first_and_preserves_zoomed() {
        let hub = PreviewHub::new();
        for i in 1..=5 {
            hub.upsert_target(win_target(i, &format!("app-{i}"))).await;
        }
        let snap = hub.active_targets_snapshot().await;
        assert_eq!(snap.len(), MAX_PREVIEW_TARGETS);
        assert_eq!(snap[0].key(), win_target(5, "app-5").key());
        assert_eq!(snap[3].key(), win_target(2, "app-2").key());

        // Zooming a target prevents it from being evicted when another target arrives.
        let zoomed_key = win_target(2, "app-2").key();
        hub.set_zoomed_target(Some(zoomed_key.clone()));
        hub.upsert_target(win_target(6, "app-6")).await;
        let snap2 = hub.active_targets_snapshot().await;
        assert_eq!(snap2.len(), MAX_PREVIEW_TARGETS);
        assert!(snap2.iter().any(|t| t.key() == zoomed_key));
    }

    #[tokio::test]
    async fn preview_hub_isolates_and_preserves_per_target_highlights() {
        let hub = PreviewHub::new();
        let k1 = "win:1";
        let k2 = "win:2";
        let rect = Rect {
            x: 0.2,
            y: 0.3,
            width: 0.05,
            height: 0.05,
        };
        hub.set_highlight(Some(k1.into()), Some(rect)).await;
        hub.set_highlight(Some(k1.into()), None).await;
        assert_eq!(hub.highlight_for_target(k1).await, Some(rect));
        assert_eq!(hub.highlight_for_target(k2).await, None);

        hub.set_highlight(None, None).await;
        assert_eq!(hub.highlight_for_target(k1).await, None);
    }

    #[tokio::test]
    async fn preview_hub_concurrent_unsubscribe_saturates_stops_and_restarts() {
        let hub = Arc::new(PreviewHub::new());
        let desktop: Arc<dyn DesktopBackend> = Arc::from(anycu_platform::create_desktop_backend());
        let browser = Arc::new(BrowserManager::new());
        let mobile = Arc::new(MobileManager::system());
        let (hud_tx, _rx) = broadcast::channel(8);

        hub.set_subscription(
            None,
            true,
            Arc::clone(&desktop),
            Arc::clone(&browser),
            Arc::clone(&mobile),
            hud_tx.clone(),
        )
        .await;
        hub.set_highlight(
            Some("win:1".into()),
            Some(Rect {
                x: 0.1,
                y: 0.1,
                width: 0.1,
                height: 0.1,
            }),
        )
        .await;
        assert_eq!(hub.subscriber_count(), 1);
        assert!(hub.is_streaming().await);

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let h = Arc::clone(&hub);
            let d = Arc::clone(&desktop);
            let b = Arc::clone(&browser);
            let m = Arc::clone(&mobile);
            let tx = hud_tx.clone();
            tasks.push(tokio::spawn(async move {
                h.set_subscription(None, false, d, b, m, tx).await;
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(hub.subscriber_count(), 0);
        assert!(!hub.is_streaming().await);
        assert_eq!(hub.highlight_for_target("win:1").await, None);

        // Re-subscribing after reaching zero restarts streaming cleanly.
        hub.set_subscription(None, true, desktop, browser, mobile, hud_tx)
            .await;
        assert_eq!(hub.subscriber_count(), 1);
        assert!(hub.is_streaming().await);
    }
}
