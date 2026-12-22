//! Sliding task-phase lease `SCStream` single-frame memory pool for hot 1-3ms desktop
//! perception and continuous macOS native menu bar capture preview, while preserving
//! `ZERO_IDLE_OVERHEAD` (0 active streams, 0 threads, 0% CPU when idle, paused, or stopped).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use screencapturekit::cv::CVPixelBufferLockFlags;
use screencapturekit::prelude::*;

use crate::PlatformError;

#[derive(Debug, Clone)]
pub struct BurstFrame {
    pub rgba: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub seq: u64,
    pub captured_at: Instant,
}

struct StreamSlot {
    last_access: Instant,
    latest: Arc<Mutex<Option<BurstFrame>>>,
    stream: Option<SCStream>,
}

pub struct BurstWindowStreamPool {
    lease_ttl: Duration,
    max_streams: usize,
    slots: Mutex<HashMap<u64, StreamSlot>>,
    reaper_running: Arc<AtomicBool>,
}

impl BurstWindowStreamPool {
    pub fn new(lease_ttl: Duration) -> Self {
        Self::with_cap(lease_ttl, 4)
    }

    pub fn with_cap(lease_ttl: Duration, max_streams: usize) -> Self {
        Self {
            lease_ttl,
            max_streams: max_streams.clamp(1, 8),
            slots: Mutex::new(HashMap::new()),
            reaper_running: Arc::new(AtomicBool::new(false)),
        }
    }

    fn evict_lru_to_capacity(
        guard: &mut HashMap<u64, StreamSlot>,
        max_remaining: usize,
    ) -> Vec<SCStream> {
        let mut evicted = Vec::new();
        while guard.len() > max_remaining {
            let Some(oldest_wid) = guard
                .iter()
                .min_by_key(|(_, s)| s.last_access)
                .map(|(&wid, _)| wid)
            else {
                break;
            };
            if let Some(mut stale) = guard.remove(&oldest_wid)
                && let Some(st) = stale.stream.take()
            {
                evicted.push(st);
            }
        }
        evicted
    }

    pub fn active_stream_count(&self) -> usize {
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_reaper_running(&self) -> bool {
        self.reaper_running.load(Ordering::Acquire)
    }

    /// Reads the latest already-cached hot frame for `window_id` without starting or extending
    /// a capture stream (`ZERO_IDLE_OVERHEAD`).
    pub fn peek_hot_frame(&self, window_id: u64) -> Option<BurstFrame> {
        if window_id == 0 {
            return None;
        }
        let guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = guard.get(&window_id)?;
        slot.latest.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Refreshes the idle lease deadline for an already-active `window_id` stream without
    /// spawning or touching any capture state when idle.
    pub fn touch_lease(&self, window_id: u64) {
        if window_id == 0 {
            return;
        }
        let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.get_mut(&window_id) {
            slot.last_access = Instant::now();
        }
    }

    /// Immediately stops and removes all active capture streams (e.g. on Pause, EmergencyStop,
    /// or OS screen lock).
    pub fn stop_all(&self) {
        let mut evicted = Vec::new();
        {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            for (_, mut slot) in guard.drain() {
                if let Some(st) = slot.stream.take() {
                    evicted.push(st);
                }
            }
        }
        for st in evicted {
            let _ = st.stop_capture();
        }
    }

    /// Reads an already-fresh memory frame from an active stream in 1-3ms, OR starts a new
    /// sliding-lease `SCStream` for future frames (returning `Ok(None)` when the very first
    /// frame hasn't landed yet so caller seamlessly uses one-shot `SCScreenshotManager`).
    pub fn try_read_or_lease_frame(
        self: &Arc<Self>,
        window_id: u64,
        max_width: u32,
    ) -> Result<Option<BurstFrame>, PlatformError> {
        if crate::macos::capture::is_screen_locked() {
            self.stop_all();
            return Err(PlatformError::ScreenLocked);
        }
        if !crate::macos::permissions::has_screen_recording_permission() {
            return Err(PlatformError::PermissionRequired(
                anycu_core::PermissionKind::ScreenRecording,
            ));
        }
        let now = Instant::now();
        let evicted_lru = {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = guard.get_mut(&window_id) {
                slot.last_access = now;
                let latest = slot.latest.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(frame) = latest
                    && frame.captured_at.elapsed() < Duration::from_secs(5)
                {
                    return Ok(Some(frame));
                }
                return Ok(None);
            }
            Self::evict_lru_to_capacity(&mut guard, self.max_streams.saturating_sub(1))
        };
        for st in evicted_lru {
            let _ = st.stop_capture();
        }

        // Start a new background window SCStream on demand with consistent 1600px max width so
        // alternating between `fast_jpeg` (1280) and PNG (1600) never tears down and blinks.
        let stream_max_width = max_width.max(1600);
        let (filter, scale, target_w, target_h) =
            match crate::macos::capture::with_shareable_content(false, |content| {
                build_stream_params(content, window_id, stream_max_width)
            })? {
                Ok(params) => params,
                Err(PlatformError::NotFound(_)) => {
                    match crate::macos::capture::with_shareable_content(true, |content| {
                        build_stream_params(content, window_id, stream_max_width)
                    })? {
                        Ok(params) => params,
                        Err(PlatformError::NotFound(_)) => {
                            let all_spaces = crate::macos::capture::fetch_shareable_content(false)?;
                            build_stream_params(&all_spaces, window_id, stream_max_width)?
                        }
                        Err(other) => return Err(other),
                    }
                }
                Err(other) => return Err(other),
            };

        let latest = Arc::new(Mutex::new(None::<BurstFrame>));
        let latest_cb = Arc::clone(&latest);
        let seq_counter = Arc::new(AtomicU64::new(1));

        let config = SCStreamConfiguration::new()
            .with_width(target_w)
            .with_height(target_h)
            .with_pixel_format(PixelFormat::BGRA)
            .with_shows_cursor(false)
            .with_queue_depth(2)
            .with_fps(10);

        let mut stream = SCStream::new(&filter, &config)
            .map_err(|e| PlatformError::Internal(format!("SCStream::new failed: {e}")))?;
        stream
            .add_output_handler(
                move |sample: CMSampleBuffer, of_type: SCStreamOutputType| {
                    if of_type != SCStreamOutputType::Screen {
                        return;
                    }
                    let Some(pb) = sample.pixel_buffer() else {
                        return;
                    };
                    let Ok(guard) = pb.lock(CVPixelBufferLockFlags::READ_ONLY) else {
                        return;
                    };
                    let Some(src) = (unsafe { guard.as_slice() }) else {
                        return;
                    };
                    let w = guard.width();
                    let h = guard.height();
                    let stride = guard.bytes_per_row();
                    let Some(row_bytes) = w.checked_mul(4) else {
                        return;
                    };
                    let Some(total_bytes) = row_bytes.checked_mul(h) else {
                        return;
                    };
                    let Some(min_src_len) = h
                        .checked_sub(1)
                        .and_then(|last_row| last_row.checked_mul(stride))
                        .and_then(|offset| offset.checked_add(row_bytes))
                    else {
                        return;
                    };
                    if w == 0 || h == 0 || stride < row_bytes || min_src_len > src.len() {
                        return;
                    }
                    let mut rgba = vec![0u8; total_bytes];
                    for y in 0..h {
                        let row_src = &src[y * stride..y * stride + row_bytes];
                        let row_dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                        for (dst_px, src_px) in
                            row_dst.chunks_exact_mut(4).zip(row_src.chunks_exact(4))
                        {
                            dst_px[0] = src_px[2];
                            dst_px[1] = src_px[1];
                            dst_px[2] = src_px[0];
                            dst_px[3] = 255;
                        }
                    }
                    let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
                    *latest_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(BurstFrame {
                        rgba: Arc::new(rgba),
                        width: w as u32,
                        height: h as u32,
                        scale,
                        seq,
                        captured_at: Instant::now(),
                    });
                },
                SCStreamOutputType::Screen,
            )
            .map_err(|e| PlatformError::Internal(format!("add_output_handler failed: {e}")))?;

        stream
            .start_capture()
            .map_err(|e| PlatformError::Internal(format!("start_capture failed: {e}")))?;

        let mut evicted = {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let mut stale = Self::evict_lru_to_capacity(&mut guard, self.max_streams.saturating_sub(1));
            if let Some(mut replaced) = guard.insert(
                window_id,
                StreamSlot {
                    last_access: Instant::now(),
                    latest,
                    stream: Some(stream),
                },
            ) && let Some(st) = replaced.stream.take()
            {
                stale.push(st);
            }
            stale
        };
        for st in evicted.drain(..) {
            let _ = st.stop_capture();
        }
        self.spawn_reaper_if_needed();
        Ok(None)
    }

    /// Seeds the memory slot with a fresh one-shot frame when the stream hasn't delivered its
    /// initial callback yet, so subsequent sub-50ms reads (e.g. `WaitSettled`) already have a baseline.
    pub fn seed_frame(&self, window_id: u64, rgba: Arc<Vec<u8>>, width: u32, height: u32, scale: f64) {
        let guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.get(&window_id) {
            let mut l = slot.latest.lock().unwrap_or_else(|e| e.into_inner());
            if l.is_none() {
                *l = Some(BurstFrame {
                    rgba,
                    width,
                    height,
                    scale,
                    seq: 0,
                    captured_at: Instant::now(),
                });
            }
        }
    }

    pub fn expire_stale_entries(&self) -> usize {
        let mut evicted_streams = Vec::new();
        let remaining = {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let ttl = self.lease_ttl;
            let stale_keys: Vec<u64> = guard
                .iter()
                .filter_map(|(&wid, slot)| {
                    if slot.last_access.elapsed() >= ttl {
                        Some(wid)
                    } else {
                        None
                    }
                })
                .collect();
            for wid in stale_keys {
                if let Some(mut slot) = guard.remove(&wid)
                    && let Some(st) = slot.stream.take()
                {
                    evicted_streams.push(st);
                }
            }
            guard.len()
        };
        for st in evicted_streams {
            let _ = st.stop_capture();
        }
        remaining
    }

    fn spawn_reaper_if_needed(self: &Arc<Self>) {
        if self
            .reaper_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let pool = Arc::clone(self);
        let tick = (self.lease_ttl / 4).clamp(Duration::from_millis(25), Duration::from_millis(500));
        let _ = std::thread::Builder::new()
            .name("anycu-burst-reaper".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(tick);
                    let remaining = pool.expire_stale_entries();
                    if remaining == 0 {
                        pool.reaper_running.store(false, Ordering::Release);
                        // Double-check against concurrent insert right before clearing flag.
                        if pool.active_stream_count() == 0 {
                            break;
                        }
                        if pool
                            .reaper_running
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            });
    }
}

fn build_stream_params(
    content: &SCShareableContent,
    window_id: u64,
    max_width: u32,
) -> Result<(SCContentFilter, f64, u32, u32), PlatformError> {
    let windows = content.windows();
    let window = windows
        .iter()
        .find(|w| u64::from(w.window_id()) == window_id)
        .ok_or_else(|| PlatformError::NotFound(format!("window_id {window_id} not found")))?;
    let frame = window.frame();
    if frame.size.width <= 1.0 || frame.size.height <= 1.0 {
        return Err(PlatformError::WindowMinimized);
    }
    let filter = SCContentFilter::create()
        .with_window(window)
        .build()
        .map_err(|e| PlatformError::Internal(format!("SCContentFilter build failed: {e}")))?;

    let scale = screencapturekit::shareable_content::SCShareableContentInfo::for_filter(&filter)
        .map(|info| info.point_pixel_scale() as f64)
        .unwrap_or(2.0)
        .max(1.0);
    let px_w = ((frame.size.width * scale).round() as u32).max(2);
    let px_h = ((frame.size.height * scale).round() as u32).max(2);
    let (target_w, target_h) = if px_w > max_width {
        let ratio = (max_width as f64) / (px_w as f64);
        (
            max_width.max(2),
            ((px_h as f64 * ratio).round() as u32).max(2),
        )
    } else {
        (px_w, px_h)
    };
    Ok((filter, scale, target_w, target_h))
}

static GLOBAL_BURST_POOL: OnceLock<Arc<BurstWindowStreamPool>> = OnceLock::new();

pub fn global_burst_pool() -> &'static Arc<BurstWindowStreamPool> {
    GLOBAL_BURST_POOL.get_or_init(|| {
        let secs = std::env::var("ANYCU_MACOS_STREAM_LEASE_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| v.clamp(5, 120))
            .unwrap_or(35);
        let max_streams = std::env::var("ANYCU_MACOS_MAX_STREAMS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|v| v.clamp(1, 8))
            .unwrap_or(4);
        Arc::new(BurstWindowStreamPool::with_cap(
            Duration::from_secs(secs),
            max_streams,
        ))
    })
}

pub fn peek_hot_burst_frame(window_id: u64) -> Option<BurstFrame> {
    global_burst_pool().peek_hot_frame(window_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_pool_expires_and_returns_to_zero_streams_after_idle_lease() {
        let pool = Arc::new(BurstWindowStreamPool::new(Duration::from_millis(120)));
        assert_eq!(pool.active_stream_count(), 0);
        assert!(!pool.is_reaper_running());

        {
            let mut guard = pool.slots.lock().unwrap();
            guard.insert(
                4242,
                StreamSlot {
                    last_access: Instant::now(),
                    latest: Arc::new(Mutex::new(Some(BurstFrame {
                        rgba: Arc::new(vec![0u8; 16]),
                        width: 2,
                        height: 2,
                        scale: 1.0,
                        seq: 1,
                        captured_at: Instant::now(),
                    }))),
                    stream: None,
                },
            );
        }
        pool.spawn_reaper_if_needed();
        assert_eq!(pool.active_stream_count(), 1);
        assert!(pool.is_reaper_running());

        // Wait past the 120ms lease so reaper stops stream & exits back to 0 idle overhead.
        for _ in 0..30 {
            if pool.active_stream_count() == 0 && !pool.is_reaper_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(pool.active_stream_count(), 0);
        assert!(!pool.is_reaper_running());
    }

    #[test]
    fn touch_lease_extends_session_and_stop_all_releases_immediately() {
        let pool = Arc::new(BurstWindowStreamPool::new(Duration::from_secs(10)));
        {
            let mut guard = pool.slots.lock().unwrap();
            guard.insert(
                9001,
                StreamSlot {
                    last_access: Instant::now() - Duration::from_secs(9),
                    latest: Arc::new(Mutex::new(None)),
                    stream: None,
                },
            );
        }

        // Refreshing the lease resets `last_access` so expiration keeps the slot active.
        pool.touch_lease(9001);
        assert_eq!(pool.expire_stale_entries(), 1);
        {
            let guard = pool.slots.lock().unwrap();
            let slot = guard.get(&9001).expect("slot 9001 should stay active");
            assert!(slot.last_access.elapsed() < Duration::from_secs(2));
        }

        // Once `last_access` exceeds the lease TTL, `expire_stale_entries()` evicts it.
        {
            let mut guard = pool.slots.lock().unwrap();
            guard.get_mut(&9001).unwrap().last_access = Instant::now() - Duration::from_secs(11);
        }
        assert_eq!(pool.expire_stale_entries(), 0);

        // Calling `stop_all()` immediately drops active streams without waiting for lease expiry.
        {
            let mut guard = pool.slots.lock().unwrap();
            guard.insert(
                9002,
                StreamSlot {
                    last_access: Instant::now(),
                    latest: Arc::new(Mutex::new(None)),
                    stream: None,
                },
            );
        }
        pool.stop_all();
        assert_eq!(pool.active_stream_count(), 0);
    }

    #[test]
    fn burst_pool_retains_multiple_concurrent_windows_and_evicts_lru_above_cap() {
        let pool = Arc::new(BurstWindowStreamPool::with_cap(Duration::from_secs(10), 2));
        let now = Instant::now();
        {
            let mut guard = pool.slots.lock().unwrap();
            guard.insert(
                101,
                StreamSlot {
                    last_access: now - Duration::from_secs(5),
                    latest: Arc::new(Mutex::new(None)),
                    stream: None,
                },
            );
            guard.insert(
                102,
                StreamSlot {
                    last_access: now - Duration::from_secs(2),
                    latest: Arc::new(Mutex::new(None)),
                    stream: None,
                },
            );
            // Both concurrent windows fit under max_streams=2 without evicting each other.
            let _ = BurstWindowStreamPool::evict_lru_to_capacity(&mut guard, 2);
            assert_eq!(guard.len(), 2);
            assert!(guard.contains_key(&101));
            assert!(guard.contains_key(&102));

            // Making room for a 3rd concurrent window evicts only the oldest LRU slot (101), keeping 102.
            let _ = BurstWindowStreamPool::evict_lru_to_capacity(&mut guard, pool.max_streams - 1);
            assert_eq!(guard.len(), 1);
            assert!(!guard.contains_key(&101));
            assert!(guard.contains_key(&102));
        }
    }
}
