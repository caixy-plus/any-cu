use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anycu_core::{AppInfo, Point, Rect, TargetId, WindowInfo};
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowListOptionAll, kCGWindowListOptionIncludingWindow,
    kCGWindowListOptionOnScreenAboveWindow, kCGWindowListOptionOnScreenOnly,
};
use objc2_app_kit::{NSApplicationActivationPolicy, NSWorkspace};

use crate::PlatformError;

#[derive(Debug, Clone)]
pub(crate) struct CgWindowRecord {
    window_id: u64,
    owner_pid: i32,
    layer: i32,
    alpha: f64,
    title: String,
    owner_name: String,
    is_on_screen: bool,
    bounds: Rect,
}

#[derive(Debug, Clone)]
pub struct OverlayWindowInfo {
    pub window_id: u64,
    pub bounds: Rect,
    pub layer: i32,
}

fn dict_i32(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<i32> {
    let k = CFString::new(key);
    dict.find(&k)?.downcast::<CFNumber>()?.to_i32()
}

fn dict_f64(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<f64> {
    let k = CFString::new(key);
    dict.find(&k)?.downcast::<CFNumber>()?.to_f64()
}

fn dict_bool(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<bool> {
    let k = CFString::new(key);
    dict.find(&k)?.downcast::<CFBoolean>().map(bool::from)
}

fn dict_string(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<String> {
    let k = CFString::new(key);
    dict.find(&k)?.downcast::<CFString>().map(|s| s.to_string())
}

fn parse_cg_bounds(dict: &CFDictionary<CFString, CFType>) -> Option<Rect> {
    let k = CFString::new("kCGWindowBounds");
    let raw = dict.find(&k)?;
    let bounds_ref = raw.as_CFTypeRef() as CFDictionaryRef;
    if bounds_ref.is_null() {
        return None;
    }
    // SAFETY: `raw` is a valid CFDictionary nested inside kCGWindowBounds.
    let bounds_dict = unsafe { CFDictionary::<CFString, CFType>::wrap_under_get_rule(bounds_ref) };
    let x = dict_f64(&bounds_dict, "X")?;
    let y = dict_f64(&bounds_dict, "Y")?;
    let width = dict_f64(&bounds_dict, "Width")?;
    let height = dict_f64(&bounds_dict, "Height")?;
    Some(Rect {
        x,
        y,
        width,
        height,
    })
}

fn parse_cg_window_record(dict_ref: CFDictionaryRef) -> Option<CgWindowRecord> {
    if dict_ref.is_null() {
        return None;
    }
    // SAFETY: `dict_ref` is borrowed from the CFArray returned by `CGWindowListCopyWindowInfo`.
    let dict = unsafe { CFDictionary::<CFString, CFType>::wrap_under_get_rule(dict_ref) };
    let window_id = dict_i32(&dict, "kCGWindowNumber").and_then(|n| u64::try_from(n).ok())?;
    let owner_pid = dict_i32(&dict, "kCGWindowOwnerPID")?;
    let layer = dict_i32(&dict, "kCGWindowLayer").unwrap_or(-1);
    let title = dict_string(&dict, "kCGWindowName").unwrap_or_default();
    let owner_name = dict_string(&dict, "kCGWindowOwnerName").unwrap_or_default();
    let is_on_screen = dict_bool(&dict, "kCGWindowIsOnscreen").unwrap_or(false);
    let alpha = dict_f64(&dict, "kCGWindowAlpha").unwrap_or(1.0);
    let bounds = parse_cg_bounds(&dict)?;
    Some(CgWindowRecord {
        window_id,
        owner_pid,
        layer,
        alpha,
        title,
        owner_name,
        is_on_screen,
        bounds,
    })
}

fn cg_windows_all() -> Vec<CgWindowRecord> {
    let Some(arr) = copy_window_info(kCGWindowListOptionAll, kCGNullWindowID) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len() as usize);
    for item in arr.iter() {
        let dict_ref = (*item) as CFDictionaryRef;
        if let Some(rec) = parse_cg_window_record(dict_ref) {
            out.push(rec);
        }
    }
    out
}

pub fn window_bounds_by_id(window_id: u64) -> Option<Rect> {
    window_record_by_id(window_id).map(|rec| rec.bounds)
}

// A document may be minimized or on another Space when its lease expires.
// Verify ownership independently of whether it accepts input right now.
pub(super) fn owned_window_bounds(app_id: &str, pid: u32, window_id: u64) -> Option<Rect> {
    let rec = window_record_by_id(window_id)?;
    let pid = i32::try_from(pid).ok()?;
    (rec.owner_pid == pid && matches_app_id(app_id, pid, Some(&rec))).then_some(rec.bounds)
}

pub(super) fn matches_window_identity(app_id: &str, pid: u32, window_id: u64) -> bool {
    if pid == std::process::id() {
        return false;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    let record = window_record_by_id(window_id);
    let actual = actual_app_id(pid, record.as_ref());
    matches_record_identity(app_id, pid, window_id, record.as_ref(), &actual)
}

pub(super) fn matches_window_owner(app_id: &str, pid: u32, window_id: u64) -> bool {
    if pid == std::process::id() {
        return false;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    let record = window_record_by_id(window_id);
    let actual = actual_app_id(pid, record.as_ref());
    matches_record_owner(
        app_id,
        pid,
        window_id,
        record.as_ref(),
        &actual,
        |rec| rec.is_available_popup(),
    )
}

fn matches_record_identity(
    app_id: &str,
    pid: i32,
    window_id: u64,
    record: Option<&CgWindowRecord>,
    actual_app_id: &str,
) -> bool {
    if pid <= 0 {
        return false;
    }
    if window_id != 0 && record.is_none_or(|r| r.owner_pid != pid) {
        return false;
    }
    actual_app_id == app_id
}

fn matches_record_owner(
    app_id: &str,
    pid: i32,
    window_id: u64,
    record: Option<&CgWindowRecord>,
    actual_app_id: &str,
    available_popup: impl FnOnce(&CgWindowRecord) -> bool,
) -> bool {
    if !matches_record_identity(app_id, pid, window_id, record, actual_app_id) {
        return false;
    }
    if let Some(rec) = record
        && !rec.is_on_screen
        && !available_popup(rec)
    {
        return false;
    }
    true
}

fn actual_app_id(pid: i32, record: Option<&CgWindowRecord>) -> String {
    objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .and_then(|app| app.bundleIdentifier().or_else(|| app.localizedName()))
        .map(|s| s.to_string())
        .or_else(|| record.map(|r| r.owner_name.clone()))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("pid:{pid}"))
}

fn matches_app_id(app_id: &str, pid: i32, record: Option<&CgWindowRecord>) -> bool {
    actual_app_id(pid, record) == app_id
}

pub fn is_window_on_screen_by_id(window_id: u64) -> Option<bool> {
    window_record_by_id(window_id).map(|rec| rec.is_on_screen)
}

pub(super) fn is_minimized(window_id: u64) -> bool {
    window_record_by_id(window_id).is_some_and(|rec| !rec.is_on_screen && !rec.is_available_popup())
}

fn window_record_by_id(window_id: u64) -> Option<CgWindowRecord> {
    let wid = u32::try_from(window_id).ok().filter(|wid| *wid != 0)?;
    if let Some(arr) = copy_window_info(kCGWindowListOptionIncludingWindow, wid) {
        for item in arr.iter() {
            let dict_ref = (*item) as CFDictionaryRef;
            if let Some(rec) = parse_cg_window_record(dict_ref)
                && rec.window_id == window_id
            {
                return Some(rec);
            }
        }
    }
    // IncludingWindow omits inactive Qt panels even when ScreenCaptureKit
    // can capture them. Resolve geometry only; recheck shareability at dispatch.
    let windows = cg_windows_all();
    windows
        .iter()
        .find(|w| w.window_id == window_id && w.is_menu_panel() && w.has_parent(&windows))
        .cloned()
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y
}

fn point_in_rect(pt: Point, r: Rect) -> bool {
    pt.x >= r.x && pt.x <= r.x + r.width && pt.y >= r.y && pt.y <= r.y + r.height
}

fn is_same_app_overlay_candidate(main: &CgWindowRecord, candidate: &CgWindowRecord) -> bool {
    if candidate.window_id == main.window_id
        || candidate.owner_pid != main.owner_pid
        || !candidate.is_on_screen
        || candidate.alpha <= 0.01
        || candidate.bounds.width < 20.0
        || candidate.bounds.height < 20.0
        || candidate.layer < main.layer
        || !rects_intersect(main.bounds, candidate.bounds)
    {
        return false;
    }

    if candidate.layer == main.layer {
        let main_area = (main.bounds.width * main.bounds.height).max(1.0);
        let cand_area = candidate.bounds.width * candidate.bounds.height;
        cand_area < main_area * 0.65
            && (candidate.title.is_empty() || candidate.title == main.title)
    } else {
        true
    }
}

/// Returns `(main_bounds, overlays_front_to_back)` for visible same-PID popovers/dropdowns above `window_id`.
pub fn child_overlay_windows_above(window_id: u64) -> Option<(Rect, Vec<OverlayWindowInfo>)> {
    let wid = u32::try_from(window_id).ok().filter(|w| *w > 0)?;
    let main = window_record_by_id(window_id)?;
    let arr = copy_window_info(
        kCGWindowListOptionOnScreenOnly | kCGWindowListOptionOnScreenAboveWindow,
        wid,
    )?;
    let mut overlays = Vec::new();
    for item in arr.iter() {
        let dict_ref = (*item) as CFDictionaryRef;
        if let Some(rec) = parse_cg_window_record(dict_ref)
            && is_same_app_overlay_candidate(&main, &rec)
        {
            overlays.push(OverlayWindowInfo {
                window_id: rec.window_id,
                bounds: rec.bounds,
                layer: rec.layer,
            });
            if overlays.len() >= 6 {
                break;
            }
        }
    }
    Some((main.bounds, overlays))
}

/// Returns the topmost visible same-PID overlay above `main_window_id` containing `pt`, if any.
pub fn topmost_overlay_at_point(
    pid: u32,
    main_window_id: u64,
    pt: Point,
) -> Option<OverlayWindowInfo> {
    if pid == 0 {
        return None;
    }
    let (_, overlays) = child_overlay_windows_above(main_window_id)?;
    overlays.into_iter().find(|ov| point_in_rect(pt, ov.bounds))
}

pub fn list_apps(running_only: bool) -> Result<Vec<AppInfo>, PlatformError> {
    let ws = NSWorkspace::sharedWorkspace();
    let running = ws.runningApplications();
    let own_pid = std::process::id();

    let mut apps = Vec::new();
    for app in running.iter() {
        let pid = app.processIdentifier();
        if pid <= 0 || pid as u32 == own_pid {
            continue;
        }
        let bundle_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("pid:{pid}"));
        let name = app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_else(|| bundle_id.clone());
        apps.push(AppInfo {
            app_id: bundle_id,
            name,
            pid: pid as u32,
            is_running: true,
        });
    }

    if !running_only {
        // Discover top-level installed .app bundles from /Applications without duplicates.
        if let Ok(entries) = std::fs::read_dir("/Applications") {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("app") {
                    let name = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("App")
                        .to_string();
                    let path_str = p.to_string_lossy().to_string();
                    if !apps.iter().any(|a| a.name == name || a.app_id == path_str) {
                        apps.push(AppInfo {
                            app_id: path_str,
                            name,
                            pid: 0,
                            is_running: false,
                        });
                    }
                }
            }
        }
    }

    Ok(apps)
}

fn is_supported_window_layer(layer: i32, width: f64, height: f64) -> bool {
    (layer == 0 && width >= 20.0 && height >= 20.0)
        || (layer == 3 && width >= 120.0 && height >= 120.0)
}

impl CgWindowRecord {
    fn is_menu_panel(&self) -> bool {
        self.layer == 3
            && self.title.is_empty()
            && self.alpha > 0.01
            && (120.0..=400.0).contains(&self.bounds.width)
            && (120.0..=400.0).contains(&self.bounds.height)
    }

    fn has_parent(&self, windows: &[Self]) -> bool {
        windows.iter().any(|parent| {
            parent.owner_pid == self.owner_pid
                && parent.layer == 0
                && parent.is_on_screen
                && parent.alpha > 0.01
                && parent.bounds.width > self.bounds.width
                && parent.bounds.height > self.bounds.height
                && rects_intersect(parent.bounds, self.bounds)
        })
    }

    fn is_live_popup(&self, windows: &[Self], panels: &HashMap<u64, (i32, Rect)>) -> bool {
        self.is_menu_panel()
            && self.has_parent(windows)
            && panels.get(&self.window_id) == Some(&(self.owner_pid, self.bounds))
    }

    fn is_available_popup(&self) -> bool {
        self.is_menu_panel() && self.is_live_popup(&cg_windows_all(), &shareable_panels())
    }

    fn is_listable(&self) -> bool {
        // Qt keeps dismissed menu surfaces in the all-windows list for a while.
        // Don't discard real minimized documents or panels along with them.
        let small_popup =
            self.title.is_empty() && self.bounds.width <= 400.0 && self.bounds.height <= 400.0;
        is_supported_window_layer(self.layer, self.bounds.width, self.bounds.height)
            && (!small_popup || (self.is_on_screen && self.alpha > 0.01))
    }

    fn smart_tuck_candidate(&self, app_id: &str, front_pid: Option<i32>) -> bool {
        front_pid.is_some_and(|pid| pid != self.owner_pid)
            && self.is_on_screen
            && self.layer == 0
            && self.alpha > 0.01
            && self.bounds.width >= 480.0
            && self.bounds.height >= 320.0
            && !self.title.is_empty()
            // WeChat anchors search results and its + menu in separate Qt windows.
            && !app_id.eq_ignore_ascii_case("com.tencent.xinWeChat")
    }
}

// Deliberately bypass the content cache: a dismissed menu can retain its
// CGWindow record, and its previous frame must not authorize another click.
fn shareable_panels() -> HashMap<u64, (i32, Rect)> {
    if super::capture::is_screen_locked() || !super::permissions::has_screen_recording_permission()
    {
        return HashMap::new();
    }
    let Ok(content) = super::capture::fetch_shareable_content(false) else {
        return HashMap::new();
    };
    content
        .windows()
        .iter()
        .filter(|w| w.window_layer() == 3)
        .filter_map(|w| {
            let pid = w.owning_application()?.process_id();
            let frame = w.frame();
            let bounds = Rect {
                x: frame.origin.x,
                y: frame.origin.y,
                width: frame.size.width,
                height: frame.size.height,
            };
            Some((u64::from(w.window_id()), (pid, bounds)))
        })
        .collect()
}

pub(super) fn can_tuck_in_background(app_id: &str, pid: u32, window_id: u64) -> bool {
    let front_pid = NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .map(|app| app.processIdentifier());
    window_record_by_id(window_id)
        .is_some_and(|w| w.owner_pid == pid as i32 && w.smart_tuck_candidate(app_id, front_pid))
        && child_overlay_windows_above(window_id).is_some_and(|(_, overlays)| overlays.is_empty())
        && super::ax::is_standard_window(pid, window_id)
}

pub fn list_windows(app_filter: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
    let own_pid = std::process::id() as i32;
    let ws = NSWorkspace::sharedWorkspace();
    let front_pid = ws
        .frontmostApplication()
        .map(|a| a.processIdentifier())
        .unwrap_or(-1);

    let mut pid_to_bundle: HashMap<i32, (String, String)> = HashMap::new();
    for app in ws.runningApplications().iter() {
        let pid = app.processIdentifier();
        if pid <= 0 {
            continue;
        }
        let bundle_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let name = app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_else(|| bundle_id.clone());
        pid_to_bundle.insert(pid, (bundle_id, name));
    }

    let filter_lc = app_filter.map(|f| f.to_ascii_lowercase());
    let matches_filter = |bundle_id: &str, app_name: &str| -> bool {
        let Some(ref f_lc) = filter_lc else {
            return true;
        };
        bundle_id.to_ascii_lowercase().contains(f_lc)
            || app_name.to_ascii_lowercase().contains(f_lc)
    };

    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    let windows = cg_windows_all();
    let mut panels = None;
    for rec in &windows {
        if rec.owner_pid <= 0 || rec.owner_pid == own_pid || seen_ids.contains(&rec.window_id) {
            continue;
        }
        let popup = rec.is_menu_panel()
            && rec.has_parent(&windows)
            && (rec.is_on_screen
                || rec.is_live_popup(&windows, panels.get_or_insert_with(shareable_panels)));
        if !popup && !rec.is_listable() {
            continue;
        }
        let (bundle_id, app_name) = pid_to_bundle
            .get(&rec.owner_pid)
            .cloned()
            .unwrap_or_else(|| {
                let fallback = if rec.owner_name.is_empty() {
                    format!("pid:{}", rec.owner_pid)
                } else {
                    rec.owner_name.clone()
                };
                (fallback.clone(), fallback)
            });
        if !matches_filter(&bundle_id, &app_name) {
            continue;
        }
        let app_id = if bundle_id.is_empty() {
            app_name.clone()
        } else {
            bundle_id
        };
        seen_ids.insert(rec.window_id);
        out.push(WindowInfo {
            target: TargetId::DesktopWindow {
                app_id,
                pid: rec.owner_pid as u32,
                window_id: rec.window_id,
            },
            title: if popup {
                format!("{app_name} · popup")
            } else {
                rec.title.clone()
            },
            app_name,
            bounds: rec.bounds,
            is_minimized: !rec.is_on_screen && !popup,
            is_focused: rec.owner_pid == front_pid,
        });
    }

    // Expose `AXExtrasMenuBar` (`window_id: 0`, title `"[MenuBar]"`) for running menu-bar apps
    // (e.g. `LSUIElement` / status-item utilities like Klip) so they can be controlled via `anyCu`.
    if crate::macos::permissions::has_accessibility_permission() {
        let mut candidates: Vec<(u32, String, String)> = Vec::new();
        for app in ws.runningApplications().iter() {
            let pid = app.processIdentifier();
            if pid <= 0 || pid == own_pid {
                continue;
            }
            if app.activationPolicy() == NSApplicationActivationPolicy::Prohibited {
                continue;
            }
            let bundle_id = app
                .bundleIdentifier()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let app_name = app
                .localizedName()
                .map(|s| s.to_string())
                .unwrap_or_else(|| bundle_id.clone());
            if !matches_filter(&bundle_id, &app_name) {
                continue;
            }
            let app_id = if bundle_id.is_empty() {
                app_name.clone()
            } else {
                bundle_id
            };
            candidates.push((pid as u32, app_id, app_name));
        }
        out.extend(probe_menu_bar_windows_cached(&candidates));
    }

    // Prioritize focused / on-screen / normal-sized windows above tiny helper strips.
    out.sort_by_key(|w| {
        let on_screen_rank = if w.is_minimized { 1 } else { 0 };
        let normal_size_rank = if w.bounds.height >= 60.0 && w.bounds.width >= 80.0 {
            0
        } else {
            1
        };
        let focused_rank = if w.is_focused { 0 } else { 1 };
        (on_screen_rank, normal_size_rank, focused_rank)
    });

    Ok(out)
}

struct MenuBarCache {
    pids_hash: u64,
    captured_at: Instant,
    windows: Vec<WindowInfo>,
}

const MENU_BAR_CACHE_TTL: Duration = Duration::from_secs(5);

fn hash_menu_bar_candidates(candidates: &[(u32, String, String)]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (pid, app_id, _) in candidates {
        pid.hash(&mut hasher);
        app_id.hash(&mut hasher);
    }
    hasher.finish()
}

fn probe_menu_bar_windows_cached(candidates: &[(u32, String, String)]) -> Vec<WindowInfo> {
    if candidates.is_empty() {
        return Vec::new();
    }
    static CACHE: OnceLock<Mutex<Option<MenuBarCache>>> = OnceLock::new();
    let cache_lock = CACHE.get_or_init(|| Mutex::new(None));
    let pids_hash = hash_menu_bar_candidates(candidates);

    {
        let guard = cache_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref entry) = *guard
            && entry.pids_hash == pids_hash
            && entry.captured_at.elapsed() < MENU_BAR_CACHE_TTL
        {
            return entry.windows.clone();
        }
    }

    let worker_count = candidates.len().min(8);
    let chunk_size = candidates.len().div_ceil(worker_count);
    let mut probed = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for chunk in candidates.chunks(chunk_size) {
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                for (pid, app_id, app_name) in chunk {
                    if let Some(bounds) = crate::macos::ax::extras_menu_bar_bounds(*pid) {
                        local.push(WindowInfo {
                            target: TargetId::DesktopWindow {
                                app_id: app_id.clone(),
                                pid: *pid,
                                window_id: 0,
                            },
                            app_name: app_name.clone(),
                            title: "[MenuBar]".into(),
                            bounds,
                            is_minimized: false,
                            is_focused: false,
                        });
                    }
                }
                local
            }));
        }
        for handle in handles {
            if let Ok(part) = handle.join() {
                probed.extend(part);
            }
        }
    });

    let mut guard = cache_lock.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(MenuBarCache {
        pids_hash,
        captured_at: Instant::now(),
        windows: probed.clone(),
    });
    probed
}

pub(crate) fn matches_running_app_target(
    query: &str,
    bundle_id: Option<&str>,
    localized_name: Option<&str>,
    bundle_path: Option<&str>,
) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return false;
    }
    if let Some(bid) = bundle_id
        && bid.eq_ignore_ascii_case(q)
    {
        return true;
    }
    if let Some(name) = localized_name
        && name.eq_ignore_ascii_case(q)
    {
        return true;
    }
    if let Some(bpath) = bundle_path {
        if bpath.eq_ignore_ascii_case(q) {
            return true;
        }
        let stem = std::path::Path::new(bpath)
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.strip_suffix(".app").unwrap_or(s));
        let q_stem = q.strip_suffix(".app").unwrap_or(q);
        if let Some(s) = stem
            && (s.eq_ignore_ascii_case(q) || s.eq_ignore_ascii_case(q_stem))
        {
            return true;
        }
    }
    false
}

pub(crate) fn pid_has_onscreen_normal_window(pid: i32, windows: &[CgWindowRecord]) -> bool {
    windows.iter().any(|w| {
        w.owner_pid == pid
            && w.layer == 0
            && w.is_on_screen
            && w.bounds.width >= 50.0
            && w.bounds.height >= 50.0
    })
}

/// Launches an application completely in the background (`open -g` does not activate or steal focus).
/// If the target app is already running with an on-screen normal window, returns immediately
/// without calling `/usr/bin/open` so macOS never sends `kAEReopenApplication` to raise it.
pub fn launch_app_background(app_id: &str) -> Result<(), PlatformError> {
    let ws = NSWorkspace::sharedWorkspace();
    let mut matched_pids = Vec::new();
    for app in ws.runningApplications().iter() {
        let bid = app.bundleIdentifier().map(|s| s.to_string());
        let name = app.localizedName().map(|s| s.to_string());
        let bpath = app
            .bundleURL()
            .and_then(|u| u.path())
            .map(|s| s.to_string());
        if matches_running_app_target(
            app_id,
            bid.as_deref(),
            name.as_deref(),
            bpath.as_deref(),
        ) {
            let pid = app.processIdentifier();
            if pid > 0 {
                matched_pids.push(pid);
            }
        }
    }
    if !matched_pids.is_empty() {
        let windows = cg_windows_all();
        if matched_pids
            .iter()
            .any(|pid| pid_has_onscreen_normal_window(*pid, &windows))
        {
            return Ok(());
        }
    }

    let mut cmd = Command::new("/usr/bin/open");
    // `-g`: Do not bring the application to the foreground.
    cmd.arg("-g");
    if app_id.starts_with('/') || app_id.ends_with(".app") {
        cmd.arg(app_id);
    } else if app_id.contains('.') {
        cmd.arg("-b").arg(app_id);
    } else {
        cmd.arg("-a").arg(app_id);
    }

    let status = cmd
        .status()
        .map_err(|e| PlatformError::Internal(format!("failed to invoke /usr/bin/open: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(PlatformError::NotFound(format!(
            "could not launch app `{app_id}`"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        CgWindowRecord, is_same_app_overlay_candidate, is_supported_window_layer,
        matches_running_app_target, pid_has_onscreen_normal_window,
    };
    use anycu_core::Rect;

    #[test]
    fn running_app_matcher_and_window_check_prevent_duplicate_open() {
        assert!(matches_running_app_target(
            "com.tencent.xinWeChat",
            Some("com.tencent.xinWeChat"),
            Some("微信"),
            Some("/Applications/WeChat.app")
        ));
        assert!(matches_running_app_target(
            "微信",
            Some("com.tencent.xinWeChat"),
            Some("微信"),
            Some("/Applications/WeChat.app")
        ));
        assert!(matches_running_app_target(
            "WeChat",
            Some("com.tencent.xinWeChat"),
            Some("微信"),
            Some("/Applications/WeChat.app")
        ));
        assert!(!matches_running_app_target(
            "com.apple.Notes",
            Some("com.tencent.xinWeChat"),
            Some("微信"),
            Some("/Applications/WeChat.app")
        ));

        let wins = vec![
            CgWindowRecord {
                window_id: 1,
                owner_pid: 42,
                layer: 0,
                alpha: 1.0,
                title: "微信".into(),
                owner_name: "微信".into(),
                is_on_screen: true,
                bounds: Rect { x: 0.0, y: 0.0, width: 900.0, height: 680.0 },
            },
            CgWindowRecord {
                window_id: 2,
                owner_pid: 99,
                layer: 25,
                alpha: 1.0,
                title: "".into(),
                owner_name: "Status".into(),
                is_on_screen: true,
                bounds: Rect { x: 0.0, y: 0.0, width: 32.0, height: 24.0 },
            },
        ];
        assert!(pid_has_onscreen_normal_window(42, &wins));
        assert!(!pid_has_onscreen_normal_window(99, &wins));
    }

    #[test]
    fn supported_window_layer_includes_utility_panels_and_excludes_tiny_overlays() {
        assert!(is_supported_window_layer(0, 50.0, 50.0));
        assert!(is_supported_window_layer(3, 648.0, 600.0));
        assert!(!is_supported_window_layer(3, 84.0, 77.0));
        assert!(!is_supported_window_layer(25, 400.0, 400.0));
    }

    #[test]
    fn inactive_popup_needs_a_live_parent_and_matching_shareable_window() {
        let main = CgWindowRecord {
            window_id: 2372,
            owner_pid: 42,
            layer: 0,
            alpha: 1.0,
            title: "微信".into(),
            owner_name: "WeChat".into(),
            is_on_screen: true,
            bounds: Rect {
                x: 0.,
                y: 34.,
                width: 1512.,
                height: 891.,
            },
        };
        let menu = CgWindowRecord {
            window_id: 2402,
            layer: 3,
            title: String::new(),
            is_on_screen: false,
            bounds: Rect {
                x: 218.,
                y: 56.,
                width: 164.,
                height: 164.,
            },
            ..main.clone()
        };
        let mut windows = [main, menu.clone()];
        let mut shareable = HashMap::from([(2402, (42, menu.bounds))]);
        assert!(menu.is_live_popup(&windows, &shareable));
        windows[0].is_on_screen = false;
        assert!(!menu.is_live_popup(&windows, &shareable));
        windows[0].is_on_screen = true;
        windows[0].owner_pid = 24;
        assert!(!menu.is_live_popup(&windows, &shareable));
        windows[0].owner_pid = 42;
        shareable.insert(2402, (24, menu.bounds));
        assert!(!menu.is_live_popup(&windows, &shareable));
        shareable.insert(2402, (42, windows[0].bounds));
        assert!(!menu.is_live_popup(&windows, &shareable));
        shareable.clear();
        assert!(!menu.is_live_popup(&windows, &shareable));
    }

    #[test]
    fn same_app_overlay_filter_accepts_popovers_and_excludes_sibling_or_foreign_windows() {
        let main = CgWindowRecord {
            window_id: 100,
            owner_pid: 42,
            layer: 0,
            alpha: 1.0,
            title: "微信".into(),
            owner_name: "WeChat".into(),
            is_on_screen: true,
            bounds: Rect {
                x: 0.0,
                y: 34.0,
                width: 1512.0,
                height: 891.0,
            },
        };

        // Untitled same-layer search popover inside WeChat bounds -> accepted.
        let same_layer_popover = CgWindowRecord {
            window_id: 101,
            owner_pid: 42,
            layer: 0,
            alpha: 1.0,
            title: String::new(),
            owner_name: "WeChat".into(),
            is_on_screen: true,
            bounds: Rect {
                x: 16.0,
                y: 78.0,
                width: 310.0,
                height: 480.0,
            },
        };
        assert!(is_same_app_overlay_candidate(&main, &same_layer_popover));
        assert!(main.smart_tuck_candidate("com.apple.TextEdit", Some(7)));
        assert!(!main.smart_tuck_candidate("com.tencent.xinWeChat", Some(7)));
        assert!(!main.smart_tuck_candidate("com.apple.TextEdit", Some(42)));
        assert!(!main.smart_tuck_candidate("com.apple.TextEdit", None));
        assert!(!same_layer_popover.smart_tuck_candidate("com.apple.TextEdit", Some(7)));
        let menu = CgWindowRecord {
            bounds: Rect {
                width: 164.,
                height: 164.,
                ..same_layer_popover.bounds
            },
            ..same_layer_popover.clone()
        };
        assert!(menu.is_listable());
        assert!(
            !CgWindowRecord {
                is_on_screen: false,
                ..menu
            }
            .is_listable()
        );
        let minimized = CgWindowRecord {
            is_on_screen: false,
            ..main.clone()
        };
        assert!(minimized.is_listable());
        assert!(!minimized.smart_tuck_candidate("com.apple.TextEdit", Some(7)));

        // Floating panel (higher layer <= 105) -> accepted even with title.
        let higher_layer_panel = CgWindowRecord {
            window_id: 102,
            owner_pid: 42,
            layer: 3,
            alpha: 1.0,
            title: "SearchPanel".into(),
            owner_name: "WeChat".into(),
            is_on_screen: true,
            bounds: Rect {
                x: 20.0,
                y: 80.0,
                width: 280.0,
                height: 400.0,
            },
        };
        assert!(is_same_app_overlay_candidate(&main, &higher_layer_panel));

        // Titled same-layer sibling document window -> rejected.
        let sibling_doc = CgWindowRecord {
            window_id: 103,
            owner_pid: 42,
            layer: 0,
            alpha: 1.0,
            title: "朋友圈".into(),
            owner_name: "WeChat".into(),
            is_on_screen: true,
            bounds: Rect {
                x: 400.0,
                y: 80.0,
                width: 600.0,
                height: 700.0,
            },
        };
        assert!(!is_same_app_overlay_candidate(&main, &sibling_doc));

        // Foreign PID window -> rejected.
        let foreign = CgWindowRecord {
            owner_pid: 99,
            window_id: 104,
            ..same_layer_popover.clone()
        };
        assert!(!is_same_app_overlay_candidate(&main, &foreign));

        // High-layer Qt::Popup window (e.g. layer 2147483629) -> accepted.
        let high_layer_qt_popup = CgWindowRecord {
            window_id: 106,
            layer: 2_147_483_629,
            ..same_layer_popover.clone()
        };
        assert!(is_same_app_overlay_candidate(&main, &high_layer_qt_popup));

        // Same-layer smaller WeChat child subwindow carrying the same app title -> accepted.
        let same_title_child_dialog = CgWindowRecord {
            window_id: 107,
            title: "微信".into(),
            bounds: Rect {
                x: 616.0,
                y: 255.0,
                width: 280.0,
                height: 380.0,
            },
            ..same_layer_popover.clone()
        };
        assert!(is_same_app_overlay_candidate(&main, &same_title_child_dialog));

        // Non-intersecting or invisible overlay -> rejected.
        let offscreen = CgWindowRecord {
            window_id: 105,
            bounds: Rect {
                x: 1700.0,
                y: 80.0,
                width: 200.0,
                height: 200.0,
            },
            ..same_layer_popover
        };
        assert!(!is_same_app_overlay_candidate(&main, &offscreen));
    }

    #[test]
    fn matches_record_identity_and_owner_distinguish_minimized_popups_and_menubar() {
        use super::{matches_record_identity, matches_record_owner};

        let minimized = CgWindowRecord {
            window_id: 201,
            owner_pid: 42,
            layer: 0,
            alpha: 1.0,
            title: "Doc".into(),
            owner_name: "TextEdit".into(),
            is_on_screen: false,
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
        };
        assert!(matches_record_identity(
            "com.apple.TextEdit",
            42,
            201,
            Some(&minimized),
            "com.apple.TextEdit"
        ));
        assert!(!matches_record_owner(
            "com.apple.TextEdit",
            42,
            201,
            Some(&minimized),
            "com.apple.TextEdit",
            |_| false
        ));

        // Live inactive Qt popup: identity and owner both match.
        assert!(matches_record_owner(
            "com.tencent.xinWeChat",
            42,
            201,
            Some(&minimized),
            "com.tencent.xinWeChat",
            |_| true
        ));
        // Dismissed popup: owner rejects.
        assert!(!matches_record_owner(
            "com.tencent.xinWeChat",
            42,
            201,
            Some(&minimized),
            "com.tencent.xinWeChat",
            |_| false
        ));

        // Menu bar (`window_id == 0`) validates pid <-> app_id.
        assert!(matches_record_identity(
            "com.apple.Finder",
            42,
            0,
            None,
            "com.apple.Finder"
        ));
        assert!(matches_record_owner(
            "com.apple.Finder",
            42,
            0,
            None,
            "com.apple.Finder",
            |_| false
        ));
        assert!(!matches_record_identity(
            "com.apple.Finder",
            42,
            0,
            None,
            "com.apple.keychainaccess"
        ));
        assert!(!matches_record_identity(
            "com.apple.Finder",
            0,
            0,
            None,
            "com.apple.Finder"
        ));

        // Wrong owner PID or app_id fails both checks.
        assert!(!matches_record_identity(
            "com.apple.TextEdit",
            99,
            201,
            Some(&minimized),
            "com.apple.TextEdit"
        ));
        assert!(!matches_record_owner(
            "com.apple.TextEdit",
            99,
            201,
            Some(&minimized),
            "com.apple.TextEdit",
            |_| true
        ));
        assert!(!matches_record_identity(
            "com.apple.TextEdit",
            42,
            201,
            Some(&minimized),
            "com.example.Other"
        ));
        assert!(!matches_record_owner(
            "com.apple.TextEdit",
            42,
            201,
            Some(&minimized),
            "com.example.Other",
            |_| true
        ));

        // Self-PID is rejected consistently across platforms.
        assert!(!super::matches_window_identity(
            "com.anycu.app",
            std::process::id(),
            0
        ));
        assert!(!super::matches_window_owner(
            "com.anycu.app",
            std::process::id(),
            0
        ));
    }
}
