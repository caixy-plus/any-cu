use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anycu_core::{AppInfo, Rect, TargetId, WindowInfo};
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::window::{copy_window_info, kCGNullWindowID, kCGWindowListOptionAll, kCGWindowListOptionIncludingWindow};
use objc2_app_kit::{NSApplicationActivationPolicy, NSWorkspace};

use crate::PlatformError;

#[derive(Debug, Clone)]
struct CgWindowRecord {
    window_id: u64,
    owner_pid: i32,
    layer: i32,
    title: String,
    owner_name: String,
    is_on_screen: bool,
    bounds: Rect,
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
    let bounds = parse_cg_bounds(&dict)?;
    Some(CgWindowRecord {
        window_id,
        owner_pid,
        layer,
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
    let wid = u32::try_from(window_id).ok()?;
    let arr = copy_window_info(kCGWindowListOptionIncludingWindow, wid)?;
    for item in arr.iter() {
        let dict_ref = (*item) as CFDictionaryRef;
        if let Some(rec) = parse_cg_window_record(dict_ref)
            && rec.window_id == window_id
        {
            return Some(rec.bounds);
        }
    }
    None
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
    for rec in cg_windows_all() {
        if rec.owner_pid <= 0
            || rec.owner_pid == own_pid
            || !is_supported_window_layer(rec.layer, rec.bounds.width, rec.bounds.height)
            || seen_ids.contains(&rec.window_id)
        {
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
            app_name,
            title: rec.title,
            bounds: rec.bounds,
            is_minimized: !rec.is_on_screen,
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

/// Launches an application completely in the background (`open -g -j` does not activate or steal focus).
pub fn launch_app_background(app_id: &str) -> Result<(), PlatformError> {
    let mut cmd = Command::new("/usr/bin/open");
    // `-g`: Do not bring the application to the foreground.
    // `-j`: Launches the app hidden.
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
    use super::is_supported_window_layer;

    #[test]
    fn supported_window_layer_includes_utility_panels_and_excludes_tiny_overlays() {
        assert!(is_supported_window_layer(0, 50.0, 50.0));
        assert!(is_supported_window_layer(3, 648.0, 600.0));
        assert!(!is_supported_window_layer(3, 84.0, 77.0));
        assert!(!is_supported_window_layer(25, 400.0, 400.0));
    }
}
