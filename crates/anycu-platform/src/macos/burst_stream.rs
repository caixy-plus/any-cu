//! Sliding 3-second lease `SCStream` single-frame memory pool for hot 1-3ms desktop perception
//! while preserving `ZERO_IDLE_OVERHEAD` (0 active streams, 0 threads, 0% CPU when idle).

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
    max_width: u32,
}

pub struct BurstWindowStreamPool {
    lease_ttl: Duration,
    slots: Mutex<HashMap<u64, StreamSlot>>,
    reaper_running: Arc<AtomicBool>,
}

impl BurstWindowStreamPool {
    pub fn new(lease_ttl: Duration) -> Self {
        Self {
            lease_ttl,
            slots: Mutex::new(HashMap::new()),
            reaper_running: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn active_stream_count(&self) -> usize {
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_reaper_running(&self) -> bool {
        self.reaper_running.load(Ordering::Acquire)
    }

    /// Reads an already-fresh memory frame from an active stream in 1-3ms, OR starts a new
    /// 3s sliding-lease `SCStream` for future frames (returning `Ok(None)` when the very first
    /// frame hasn't landed yet so caller seamlessly uses one-shot `SCScreenshotManager`).
    pub fn try_read_or_lease_frame(
        self: &Arc<Self>,
        window_id: u64,
        max_width: u32,
    ) -> Result<Option<BurstFrame>, PlatformError> {
        if crate::macos::capture::is_screen_locked() {
            return Err(PlatformError::ScreenLocked);
        }
        if !crate::macos::permissions::has_screen_recording_permission() {
            return Err(PlatformError::PermissionRequired(
                anycu_core::PermissionKind::ScreenRecording,
            ));
        }
        let now = Instant::now();
        {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = guard.get_mut(&window_id)
                && slot.max_width >= max_width
            {
                slot.last_access = now;
                let latest = slot.latest.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(frame) = latest
                    && frame.captured_at.elapsed() < Duration::from_secs(2)
                {
                    return Ok(Some(frame));
                }
                return Ok(None);
            }
            if let Some(mut stale) = guard.remove(&window_id)
                && let Some(st) = stale.stream.take()
            {
                let _ = st.stop_capture();
            }
        }

        // Start a new background window SCStream on demand.
        let (filter, scale, target_w, target_h) =
            match crate::macos::capture::with_shareable_content(false, |content| {
                build_stream_params(content, window_id, max_width)
            })? {
                Ok(params) => params,
                Err(PlatformError::NotFound(_)) => {
                    crate::macos::capture::with_shareable_content(true, |content| {
                        build_stream_params(content, window_id, max_width)
                    })??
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
            .with_fps(20);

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
                    if w == 0 || h == 0 || stride < w * 4 {
                        return;
                    }
                    let mut rgba = vec![0u8; w * h * 4];
                    for y in 0..h {
                        let row_src = &src[y * stride..y * stride + w * 4];
                        let row_dst = &mut rgba[y * w * 4..(y + 1) * w * 4];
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

        {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(
                window_id,
                StreamSlot {
                    last_access: Instant::now(),
                    latest,
                    stream: Some(stream),
                    max_width,
                },
            );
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
    GLOBAL_BURST_POOL.get_or_init(|| Arc::new(BurstWindowStreamPool::new(Duration::from_secs(3))))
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
                    max_width: 1280,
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
}
