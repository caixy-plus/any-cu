use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anycu_core::Rect;
use core_graphics::display::CGDisplay;
use objc2_app_kit::NSWorkspace;
use serde::{Deserialize, Serialize};

use crate::PlatformError;
use crate::macos::{apps, ax};

pub type RestorePositionFn = dyn Fn(u32, u64, f64, f64) -> Result<(), PlatformError> + Send + Sync;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TuckedWindowRecord {
    pub pid: u32,
    pub window_id: u64,
    pub app_id: String,
    pub orig_x: f64,
    pub orig_y: f64,
    pub tucked_x: f64,
    pub tucked_y: f64,
    pub updated_unix_ms: u64,
}

#[derive(Debug, Clone)]
struct TuckedEntry {
    record: TuckedWindowRecord,
    last_access: Instant,
}

pub fn default_tuck_store_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".anycu").join("tucked_windows.json"))
        .unwrap_or_else(|| std::env::temp_dir().join("anycu_tucked_windows.json"))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Computes the off-screen bottom-right edge origin `(x, y)` inside `display_bounds`.
/// Keeps `AXSize` untouched while pushing almost the entire window off-screen.
pub(crate) fn compute_tuck_origin(_orig_bounds: Rect, display_bounds: Rect) -> (f64, f64) {
    (
        display_bounds.x + display_bounds.width - 2.0,
        display_bounds.y + display_bounds.height - 2.0,
    )
}

fn display_bounds_for_window(rect: Rect) -> Rect {
    let cx = rect.x + rect.width * 0.5;
    let cy = rect.y + rect.height * 0.5;
    if let Ok(displays) = CGDisplay::active_displays() {
        for did in displays {
            let b = CGDisplay::new(did).bounds();
            let dr = Rect {
                x: b.origin.x,
                y: b.origin.y,
                width: b.size.width,
                height: b.size.height,
            };
            if cx >= dr.x && cx <= dr.x + dr.width && cy >= dr.y && cy <= dr.y + dr.height {
                return dr;
            }
        }
    }
    let main_b = CGDisplay::main().bounds();
    Rect {
        x: main_b.origin.x,
        y: main_b.origin.y,
        width: main_b.size.width,
        height: main_b.size.height,
    }
}

static TUCK_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn write_records_atomic(path: &Path, records: &[TuckedWindowRecord]) -> std::io::Result<()> {
    if records.is_empty() {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = TUCK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{seq}.tmp"));
    let json = serde_json::to_string_pretty(records).unwrap_or_else(|_| "[]".into());
    std::fs::write(&tmp, json)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

pub(crate) fn read_records_from_disk(path: &Path) -> Vec<TuckedWindowRecord> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<TuckedWindowRecord>>(&raw).unwrap_or_default()
}

pub struct WindowTucker {
    enabled: AtomicBool,
    lease_ttl: Duration,
    store_path: PathBuf,
    entries: Mutex<HashMap<u64, TuckedEntry>>,
    persist_lock: Mutex<()>,
    reaper_running: Arc<AtomicBool>,
    in_flight_actions: AtomicUsize,
    restore_fn: Arc<RestorePositionFn>,
}

impl WindowTucker {
    pub fn new(lease_ttl: Duration, store_path: PathBuf) -> Self {
        Self::with_restore_fn(lease_ttl, store_path, Arc::new(ax::set_window_position))
    }

    pub fn with_restore_fn(
        lease_ttl: Duration,
        store_path: PathBuf,
        restore_fn: Arc<RestorePositionFn>,
    ) -> Self {
        Self {
            enabled: AtomicBool::new(true),
            lease_ttl,
            store_path,
            entries: Mutex::new(HashMap::new()),
            persist_lock: Mutex::new(()),
            reaper_running: Arc::new(AtomicBool::new(false)),
            in_flight_actions: AtomicUsize::new(0),
            restore_fn,
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.restore_all();
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn is_reaper_running(&self) -> bool {
        self.reaper_running.load(Ordering::Acquire)
    }

    pub fn tucked_count(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn set_action_in_flight(&self, in_flight: bool) {
        if in_flight {
            self.in_flight_actions.fetch_add(1, Ordering::AcqRel);
        } else {
            let _ = self
                .in_flight_actions
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| Some(n.saturating_sub(1)));
        }
    }

    fn persist_current_entries(&self) {
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let records: Vec<TuckedWindowRecord> = {
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().map(|e| e.record.clone()).collect()
        };
        let _ = write_records_atomic(&self.store_path, &records);
    }

    pub(super) fn owns_offscreen_point(
        &self,
        pid: u32,
        window_id: u64,
        window: Rect,
        point: anycu_core::Point,
    ) -> bool {
        if !self.is_enabled() || !window.contains(point) {
            return false;
        }
        let owned = self.entries.lock().ok().is_some_and(|entries| {
            entries.get(&window_id).is_some_and(|entry| {
                entry.record.pid == pid
                    && entry.record.tucked_x == window.x
                    && entry.record.tucked_y == window.y
                    && entry.last_access.elapsed() < self.lease_ttl
            })
        });
        owned
            && CGDisplay::active_displays().is_ok_and(|displays| {
                !displays.is_empty()
                    && displays.iter().all(|id| {
                        let b = CGDisplay::new(*id).bounds();
                        point.x < b.origin.x
                            || point.x >= b.origin.x + b.size.width
                            || point.y < b.origin.y
                            || point.y >= b.origin.y + b.size.height
                    })
            })
    }

    pub fn ensure_tucked_or_touch(self: &Arc<Self>, pid: u32, window_id: u64, app_id: &str) {
        if !self.is_enabled() || window_id == 0 || pid == std::process::id() {
            return;
        }
        {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&window_id) {
                if let Some(live) = apps::window_bounds_by_id(window_id)
                    && ((live.x - entry.record.tucked_x).abs() > 24.0
                        || (live.y - entry.record.tucked_y).abs() > 24.0)
                {
                    guard.remove(&window_id);
                    drop(guard);
                    self.persist_current_entries();
                    return;
                }
                entry.last_access = Instant::now();
                entry.record.updated_unix_ms = now_unix_ms();
                return;
            }
        }

        let Some(orig) = apps::window_bounds_by_id(window_id) else {
            return;
        };
        if orig.width <= 1.0 || orig.height <= 1.0 {
            return;
        }
        let disp = display_bounds_for_window(orig);
        let looks_fullscreen = orig.width >= disp.width * 0.98 && orig.height >= disp.height * 0.98;
        if looks_fullscreen || ax::is_window_fullscreen(pid, window_id) {
            return;
        }

        let (tx, ty) = compute_tuck_origin(orig, disp);
        let mut rec = TuckedWindowRecord {
            pid,
            window_id,
            app_id: app_id.to_string(),
            orig_x: orig.x,
            orig_y: orig.y,
            tucked_x: tx,
            tucked_y: ty,
            updated_unix_ms: now_unix_ms(),
        };

        {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(
                window_id,
                TuckedEntry {
                    record: rec.clone(),
                    last_access: Instant::now(),
                },
            );
        }
        // Persist BEFORE moving so crash recovery always knows (orig_x, orig_y).
        self.persist_current_entries();

        if ax::set_window_position(pid, window_id, tx, ty).is_err() {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&window_id);
            drop(guard);
            self.persist_current_entries();
            return;
        }

        let mut actual_bounds = None;
        let mut prev_pos: Option<(f64, f64)> = None;
        let mut stable_ticks: u8 = 0;
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(15));
            if let Some(curr) = apps::window_bounds_by_id(window_id) {
                actual_bounds = Some(curr);
                if (curr.x - tx).abs() <= 2.0 && (curr.y - ty).abs() <= 2.0 {
                    break;
                }
                let moved_from_orig =
                    (curr.x - orig.x).abs() > 1.0 || (curr.y - orig.y).abs() > 1.0;
                if moved_from_orig
                    && let Some((px, py)) = prev_pos
                    && (curr.x - px).abs() <= 0.5
                    && (curr.y - py).abs() <= 0.5
                {
                    stable_ticks += 1;
                    if stable_ticks >= 2 {
                        break;
                    }
                } else {
                    stable_ticks = 0;
                }
                prev_pos = Some((curr.x, curr.y));
            }
        }

        if let Some(actual) = actual_bounds {
            rec.tucked_x = actual.x;
            rec.tucked_y = actual.y;
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&window_id) {
                entry.record = rec;
                entry.last_access = Instant::now();
            }
            drop(guard);
            self.persist_current_entries();
        }

        self.spawn_reaper_if_needed();
    }

    pub fn expire_or_yield_tick(&self) -> usize {
        let frontmost_pid = NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|a| a.processIdentifier());
        let no_action_in_flight = self.in_flight_actions.load(Ordering::Acquire) == 0;

        let mut to_restore = Vec::new();
        let mut dropped = false;
        let remaining = {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let mut remove_ids = Vec::new();
            for (&wid, entry) in guard.iter() {
                if let Some(live) = apps::window_bounds_by_id(wid)
                    && ((live.x - entry.record.tucked_x).abs() > 24.0
                        || (live.y - entry.record.tucked_y).abs() > 24.0)
                {
                    remove_ids.push((wid, false));
                    continue;
                }
                if entry.last_access.elapsed() >= self.lease_ttl {
                    remove_ids.push((wid, true));
                    continue;
                }
                if no_action_in_flight
                    && entry.last_access.elapsed() >= Duration::from_millis(600)
                    && frontmost_pid == Some(entry.record.pid as i32)
                {
                    remove_ids.push((wid, true));
                }
            }
            for (wid, should_restore) in remove_ids {
                if let Some(entry) = guard.remove(&wid) {
                    dropped = true;
                    if should_restore {
                        to_restore.push(entry.record);
                    }
                }
            }
            guard.len()
        };

        for rec in to_restore {
            let _ = (self.restore_fn)(rec.pid, rec.window_id, rec.orig_x, rec.orig_y);
        }
        if dropped {
            self.persist_current_entries();
        }
        remaining
    }

    pub fn restore_all(&self) -> usize {
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let records: Vec<TuckedWindowRecord> = {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, e)| e.record).collect()
        };
        let count = records.len();
        for rec in records {
            let _ = (self.restore_fn)(rec.pid, rec.window_id, rec.orig_x, rec.orig_y);
        }
        let _ = write_records_atomic(&self.store_path, &[]);
        count
    }

    pub fn recover_from_disk(&self) -> usize {
        let records = read_records_from_disk(&self.store_path);
        if records.is_empty() {
            return 0;
        }
        let mut restored = 0usize;
        for rec in records {
            if let Some(live) = apps::window_bounds_by_id(rec.window_id)
                && (live.x - rec.tucked_x).abs() <= 32.0
                && (live.y - rec.tucked_y).abs() <= 32.0
                && (self.restore_fn)(rec.pid, rec.window_id, rec.orig_x, rec.orig_y).is_ok()
            {
                restored += 1;
            }
        }
        let _ = write_records_atomic(&self.store_path, &[]);
        restored
    }

    fn spawn_reaper_if_needed(self: &Arc<Self>) {
        if self
            .reaper_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let tucker = Arc::clone(self);
        let tick = (self.lease_ttl / 6).clamp(Duration::from_millis(25), Duration::from_millis(250));
        let _ = std::thread::Builder::new()
            .name("anycu-tuck-reaper".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(tick);
                    let remaining = tucker.expire_or_yield_tick();
                    if remaining == 0 {
                        tucker.reaper_running.store(false, Ordering::Release);
                        if tucker.tucked_count() == 0 {
                            break;
                        }
                        if tucker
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

static GLOBAL_WINDOW_TUCKER: OnceLock<Arc<WindowTucker>> = OnceLock::new();

pub fn global_window_tucker() -> &'static Arc<WindowTucker> {
    GLOBAL_WINDOW_TUCKER.get_or_init(|| {
        let secs = std::env::var("ANYCU_WINDOW_TUCK_LEASE_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| v.clamp(2, 60))
            .unwrap_or(6);
        Arc::new(WindowTucker::new(
            Duration::from_secs(secs),
            default_tuck_store_path(),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_tuck_origin_places_top_left_at_bottom_right_edge() {
        let orig = Rect { x: 100.0, y: 80.0, width: 800.0, height: 600.0 };
        let disp = Rect { x: 0.0, y: 0.0, width: 1512.0, height: 982.0 };
        assert_eq!(compute_tuck_origin(orig, disp), (1510.0, 980.0));
    }

    #[test]
    fn tucked_windows_json_persists_atomically_and_reaper_auto_restores() {
        let base = std::env::temp_dir().join(format!("anycu-tuck-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let store_path = base.join("tucked_windows.json");

        let rec = TuckedWindowRecord {
            pid: 999_999,
            window_id: 888_888,
            app_id: "com.tencent.xinWeChat".into(),
            orig_x: 120.0,
            orig_y: 80.0,
            tucked_x: 1510.0,
            tucked_y: 980.0,
            updated_unix_ms: 1_700_000_000_000,
        };
        write_records_atomic(&store_path, std::slice::from_ref(&rec)).unwrap();
        let loaded = read_records_from_disk(&store_path);
        assert_eq!(loaded, vec![rec.clone()]);

        let restored = Arc::new(Mutex::new(Vec::<(u32, u64, f64, f64)>::new()));
        let restored_cb = Arc::clone(&restored);
        let tucker = Arc::new(WindowTucker::with_restore_fn(
            Duration::from_millis(80),
            store_path.clone(),
            Arc::new(move |pid, wid, x, y| {
                restored_cb.lock().unwrap().push((pid, wid, x, y));
                Ok(())
            }),
        ));

        {
            let mut guard = tucker.entries.lock().unwrap();
            guard.insert(
                rec.window_id,
                TuckedEntry {
                    record: rec.clone(),
                    last_access: Instant::now(),
                },
            );
        }
        tucker.persist_current_entries();
        tucker.spawn_reaper_if_needed();
        assert_eq!(tucker.tucked_count(), 1);

        for _ in 0..30 {
            if tucker.tucked_count() == 0 && !tucker.is_reaper_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        assert_eq!(tucker.tucked_count(), 0);
        assert!(!tucker.is_reaper_running());
        assert_eq!(
            *restored.lock().unwrap(),
            vec![(999_999, 888_888, 120.0, 80.0)]
        );
        assert!(!store_path.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn concurrent_tuck_persist_preserves_all_windows() {
        let base = std::env::temp_dir().join(format!(
            "anycu-concurrent-tuck-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let store_path = base.join("tucked_windows.json");
        let tucker = Arc::new(WindowTucker::with_restore_fn(
            Duration::from_secs(10),
            store_path.clone(),
            Arc::new(|_, _, _, _| Ok(())),
        ));

        let mut handles = Vec::new();
        for (idx, (wid, app)) in [
            (7001u64, "com.tencent.xinWeChat"),
            (7002u64, "com.apple.Safari"),
            (7003u64, "com.kingsoft.wpsoffice.mac"),
        ]
        .into_iter()
        .enumerate()
        {
            let tk = Arc::clone(&tucker);
            handles.push(std::thread::spawn(move || {
                let rec = TuckedWindowRecord {
                    pid: 1000 + idx as u32,
                    window_id: wid,
                    app_id: app.into(),
                    orig_x: 10.0 * idx as f64,
                    orig_y: 34.0,
                    tucked_x: 1510.0,
                    tucked_y: 873.0,
                    updated_unix_ms: 1_700_000_000_000 + idx as u64,
                };
                {
                    let mut guard = tk.entries.lock().unwrap();
                    guard.insert(
                        wid,
                        TuckedEntry {
                            record: rec,
                            last_access: Instant::now(),
                        },
                    );
                }
                tk.persist_current_entries();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let loaded = read_records_from_disk(&store_path);
        assert_eq!(loaded.len(), 3);
        for wid in [7001u64, 7002, 7003] {
            assert!(
                loaded.iter().any(|r| r.window_id == wid),
                "missing tucked window {wid} in {loaded:?}"
            );
        }
        assert_eq!(tucker.restore_all(), 3);
        assert!(!store_path.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
