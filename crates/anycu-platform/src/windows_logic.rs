//! Pure cross-platform Windows W1–W3 decision logic (path parsing, OCR bounding-box
//! fusion & deduplication, UIPI Mandatory Integrity evaluation, Child Session vs CreateDesktopW
//! routing, IddCx virtual display matching, and manifest rendering). Tested on every OS.

use anycu_core::{ActionChannelPreference, Rect};

/// Semantic nesting budget for UIA observation (pure anonymous layout wrappers do not consume it).
pub const MAX_UIA_DEPTH: usize = 32;
/// Hard raw UIA traversal depth ceiling preventing stack overflow on pathological trees/cycles.
pub const MAX_UIA_RAW_DEPTH: usize = 64;
/// Node budget for the single-RPC cached UIA subtree fast path.
pub const MAX_UIA_NODES: usize = 3000;
/// Node budget for the per-node COM RPC `ControlViewWalker` fallback path.
pub const MAX_UIA_WALKER_NODES: usize = 1500;
/// Maximum raw ancestor steps inspected during UIA coordinate hit-testing (`Text -> Span -> Button`).
pub const MAX_UIA_HIT_TEST_ANCESTORS: usize = 8;

/// Returns `true` for anonymous, non-interactive layout wrapper nodes that can be traversed
/// without consuming semantic depth or `MAX_UIA_NODES` budget (child `backend_key` paths remain exact).
pub fn is_passthrough_uia_wrapper(
    raw_depth: usize,
    role: &str,
    name: Option<&str>,
    value: Option<&str>,
    identifier: Option<&str>,
    focused: bool,
    actions: &[String],
) -> bool {
    raw_depth > 0
        && matches!(role, "Pane" | "Control" | "Group")
        && name.is_none()
        && value.is_none()
        && identifier.is_none()
        && !focused
        && actions.is_empty()
}

/// Action to invoke for a Win32 UIA `ExpandCollapseState` integer value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiaExpandAction {
    Expand,
    Collapse,
    Skip,
}

/// Maps Win32 `ExpandCollapseState` (`0=Collapsed, 1=Expanded, 2=PartiallyExpanded, 3=LeafNode`).
pub fn uia_expand_collapse_action(state: i32) -> UiaExpandAction {
    match state {
        0 => UiaExpandAction::Expand,
        1 | 2 => UiaExpandAction::Collapse,
        _ => UiaExpandAction::Skip,
    }
}

/// Resolved click execution strategy for Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsClickRoute {
    Auto,
    UiaOnly,
    BgMsgOnly,
    UnsupportedSkylight,
}

pub fn resolve_windows_click_route(pref: ActionChannelPreference) -> WindowsClickRoute {
    match pref {
        ActionChannelPreference::Auto => WindowsClickRoute::Auto,
        ActionChannelPreference::Public => WindowsClickRoute::UiaOnly,
        ActionChannelPreference::BgMsg => WindowsClickRoute::BgMsgOnly,
        ActionChannelPreference::Skylight => WindowsClickRoute::UnsupportedSkylight,
    }
}

pub fn format_uia_click_delivery_note(pattern: &str, hit_test: bool) -> String {
    if hit_test {
        format!("delivered via UIA hit-test {pattern}")
    } else {
        format!("delivered via UIA {pattern}")
    }
}

pub fn format_uia_rebind_delivery_note(pattern: &str) -> String {
    format!("delivered via UIA rebind {pattern}")
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiaRebindCandidate {
    pub index: usize,
    pub role: String,
    pub name: Option<String>,
    pub identifier: Option<String>,
    pub bounds: Option<Rect>,
    pub enabled: bool,
}

fn bare_role_eq(a: &str, b: &str) -> bool {
    fn bare(s: &str) -> &str {
        if s.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("AX")) {
            &s[2..]
        } else {
            s
        }
    }
    bare(a).eq_ignore_ascii_case(bare(b))
}

fn center_distance(a: Rect, b: Rect) -> f64 {
    let ca = a.center();
    let cb = b.center();
    ((ca.x - cb.x).powi(2) + (ca.y - cb.y).powi(2)).sqrt()
}

/// Selects a unique, occlusion-proof UIA rebind candidate matching role + (identifier or name)
/// and proximity when a previously observed UIA path vanished or drifted after a WebView2 re-render.
pub fn select_uia_rebind_candidate(
    expected_role: &str,
    expected_name: Option<&str>,
    expected_identifier: Option<&str>,
    expected_bounds: Option<Rect>,
    candidates: &[UiaRebindCandidate],
) -> Option<usize> {
    let exp_name = expected_name.map(str::trim).filter(|s| !s.is_empty());
    let exp_id = expected_identifier.map(str::trim).filter(|s| !s.is_empty());
    if exp_name.is_none() && exp_id.is_none() {
        return None;
    }

    let mut matched: Vec<&UiaRebindCandidate> = candidates
        .iter()
        .filter(|c| {
            if !c.enabled || !bare_role_eq(&c.role, expected_role) {
                return false;
            }
            let id_ok = exp_id
                .zip(c.identifier.as_deref().map(str::trim))
                .is_some_and(|(e, actual)| !actual.is_empty() && e == actual);
            let name_ok = exp_name
                .zip(c.name.as_deref().map(str::trim))
                .is_some_and(|(e, actual)| !actual.is_empty() && e == actual);
            match (exp_id, exp_name) {
                (Some(_), Some(_)) => id_ok && name_ok,
                (Some(_), None) => id_ok,
                (None, Some(_)) => name_ok,
                (None, None) => false,
            }
        })
        .collect();

    // If identifier+name was too strict (e.g. dynamic automation ID), fall back to exact name match.
    if matched.is_empty()
        && let Some(name) = exp_name
        && exp_id.is_some()
    {
        matched = candidates
            .iter()
            .filter(|c| {
                c.enabled
                    && bare_role_eq(&c.role, expected_role)
                    && c.name
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|actual| !actual.is_empty() && actual == name)
            })
            .collect();
    }

    if matched.is_empty() {
        return None;
    }
    if matched.len() == 1 {
        let only = matched[0];
        let ok = match (expected_bounds, only.bounds) {
            (Some(eb), Some(cb)) => center_distance(eb, cb) <= 240.0,
            _ => true,
        };
        return ok.then_some(only.index);
    }

    let exp_b = expected_bounds?;
    let mut scored: Vec<(f64, &UiaRebindCandidate)> = matched
        .into_iter()
        .filter_map(|c| c.bounds.map(|cb| (center_distance(exp_b, cb), c)))
        .collect();
    if scored.len() < 2 {
        return scored.first().filter(|(d, _)| *d <= 96.0).map(|(_, c)| c.index);
    }
    scored.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (best_dist, best) = scored[0];
    let (second_dist, second) = scored[1];
    let best_bounds = best.bounds?;
    let second_bounds = second.bounds?;
    let unique_overlap = rects_intersect(best_bounds, exp_b) && !rects_intersect(second_bounds, exp_b);
    if best_dist <= 96.0 && (second_dist - best_dist >= 16.0 || unique_overlap) {
        Some(best.index)
    } else {
        None
    }
}

pub fn format_win32_bg_note(
    base: &str,
    target_class: Option<&str>,
    verified: bool,
    visual_checked: bool,
) -> String {
    let mut note = match target_class.filter(|s| !s.is_empty()) {
        Some(cls) => format!("{base} -> {cls}"),
        None => base.to_string(),
    };
    if !verified {
        if visual_checked {
            note.push_str(" (no visual diff detected; target may have ignored background PostMessageW)");
        } else {
            note.push_str(" (unverified enqueue: capture unavailable or locked)");
        }
    }
    note
}

pub fn format_win32_bg_click_note(
    target_class: &str,
    is_popup: bool,
    locked: bool,
    verified: bool,
    visual_checked: bool,
    uia_reason: Option<&str>,
) -> String {
    let mode = match (is_popup, locked) {
        (true, _) => "to same-app popup window",
        (false, true) => "(lock-safe)",
        (false, false) => "(cursor-safe)",
    };
    let cls = if target_class.is_empty() {
        "HWND"
    } else {
        target_class
    };
    let mut note = format!("delivered via PostMessageW -> {cls} {mode}");
    if let Some(reason) = uia_reason.filter(|s| !s.is_empty()) {
        note.push_str(&format!("; UIA fallback: {reason}"));
    }
    if !verified {
        if visual_checked {
            note.push_str("; no visual diff detected, target may have ignored background PostMessageW");
        } else {
            note.push_str("; unverified enqueue (capture unavailable or locked)");
        }
    }
    note
}

pub const SECURITY_MANDATORY_UNTRUSTED_RID: u32 = 0x0000;
pub const SECURITY_MANDATORY_LOW_RID: u32 = 0x1000;
pub const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
pub const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
pub const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x4000;

/// Parses a relative UIA tree path such as `"r.0.2.5"` into child index steps `[0, 2, 5]`.
pub fn parse_uia_path(path: &str) -> Result<Vec<usize>, String> {
    let mut parts = path.split('.');
    if parts.next() != Some("r") {
        return Err(format!("invalid UIA path `{path}`"));
    }
    let mut indices = Vec::new();
    for seg in parts {
        let idx = seg
            .parse::<usize>()
            .map_err(|_| format!("invalid UIA path `{path}`"))?;
        indices.push(idx);
    }
    Ok(indices)
}

/// Computes the merged union bounding rectangle for OCR words in window-local pixel coordinates
/// and offsets it into top-left global screen coordinates via `window_bounds`.
pub fn merge_ocr_word_rects(words: &[Rect], window_bounds: Rect) -> Option<Rect> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for w in words {
        if w.width <= 0.0 || w.height <= 0.0 {
            continue;
        }
        min_x = min_x.min(w.x);
        min_y = min_y.min(w.y);
        max_x = max_x.max(w.x + w.width);
        max_y = max_y.max(w.y + w.height);
    }
    if !min_x.is_finite() || !min_y.is_finite() {
        return None;
    }
    Some(Rect {
        x: window_bounds.x + min_x,
        y: window_bounds.y + min_y,
        width: (max_x - min_x).max(4.0),
        height: (max_y - min_y).max(4.0),
    })
}

/// Normalizes whitespace, drops empty OCR lines, deduplicates near-identical spatial hits,
/// and orders lines top-to-bottom in row bands.
pub fn deduplicate_ocr_lines(lines: Vec<(String, Rect)>) -> Vec<(String, Rect)> {
    let mut cleaned = Vec::with_capacity(lines.len());
    for (raw_text, rect) in lines {
        let text = raw_text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            continue;
        }
        let dup = cleaned.iter().any(|(existing, er): &(String, Rect)| {
            existing == &text
                && (er.x - rect.x).abs() < 6.0
                && (er.y - rect.y).abs() < 6.0
        });
        if !dup {
            cleaned.push((text, rect));
        }
    }
    cleaned.sort_by(|a, b| {
        let row_a = (a.1.y / 12.0).round() as i64;
        let row_b = (b.1.y / 12.0).round() as i64;
        row_a.cmp(&row_b).then_with(|| a.1.x.total_cmp(&b.1.x))
    });
    cleaned
}

pub fn integrity_label(rid: u32) -> &'static str {
    if rid >= SECURITY_MANDATORY_SYSTEM_RID {
        "System"
    } else if rid >= SECURITY_MANDATORY_HIGH_RID {
        "High"
    } else if rid >= SECURITY_MANDATORY_MEDIUM_RID {
        "Medium"
    } else if rid >= SECURITY_MANDATORY_LOW_RID {
        "Low"
    } else {
        "Untrusted"
    }
}

/// Evaluates whether the caller process token can post Win32 window messages to `target_rid` under UIPI.
pub fn evaluate_uipi_access(
    caller_rid: u32,
    caller_ui_access: bool,
    target_rid: u32,
) -> Result<(), String> {
    if target_rid > caller_rid && !caller_ui_access {
        return Err(format!(
            "目标窗口运行在 {} 高完整性级别 (0x{target_rid:X} > 当前 {} 0x{caller_rid:X}, UIPI 隔离)：请使用启用 uiAccess=true 签名的 anyCu 企业版或以匹配权限启动",
            integrity_label(target_rid),
            integrity_label(caller_rid),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsWorkspaceMode {
    ChildSession,
    CreateDesktop,
}

impl WindowsWorkspaceMode {
    pub fn backend_id(self) -> &'static str {
        match self {
            Self::ChildSession => "win32-child-session",
            Self::CreateDesktop => "win32-desktop",
        }
    }
}

/// Routes isolated workspaces to Windows Child Session PiP when policy + session + daemon IPC are ready,
/// falling back seamlessly to a dedicated `CreateDesktopW` + `SetThreadDesktop` worker otherwise.
pub fn select_windows_workspace_mode(
    policy_enabled: bool,
    active_child_session_id: Option<u32>,
    ipc_reachable: bool,
) -> WindowsWorkspaceMode {
    if policy_enabled && active_child_session_id.is_some_and(|id| id > 0) && ipc_reachable {
        WindowsWorkspaceMode::ChildSession
    } else {
        WindowsWorkspaceMode::CreateDesktop
    }
}

/// Detects user-mode Indirect Display Driver (`IddCx` / Parsec VDD / IddSampleDriver) adapters.
pub fn is_iddcx_virtual_adapter(device_string: &str, device_id: &str) -> bool {
    let hay = format!(
        "{} {}",
        device_string.to_ascii_lowercase(),
        device_id.to_ascii_lowercase()
    );
    hay.contains("iddcx")
        || hay.contains("iddsampledriver")
        || hay.contains("indirect display")
        || hay.contains("parsec virtual")
        || hay.contains("root\\idd")
}

/// Generates a Windows application manifest with `uiAccess="false"` by default or `uiAccess="true"`
/// when `ANYCU_WINDOWS_UIACCESS=1` is opted in for signed enterprise builds, plus `PerMonitorV2` DPI awareness.
pub fn render_windows_manifest(ui_access: bool) -> String {
    let ui_access_str = if ui_access { "true" } else { "false" };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="*" name="anycu" type="win32"/>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="{ui_access_str}"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#
    )
}

/// Converts unified scroll `(page, delta)` (`dy`/`dx` DOM convention: positive=down/right)
/// into Win32 `WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL` signed `WHEEL_DELTA` units.
pub fn compute_win32_wheel_delta(page: Option<f64>, delta: Option<f64>, flip_sign: bool) -> i32 {
    let raw = if let Some(d) = delta {
        let mag = d.abs();
        if mag > 0.0 && mag <= 15.0 {
            d * 120.0
        } else if mag > 0.0 && mag < 120.0 {
            d.signum() * 120.0
        } else {
            d
        }
    } else {
        page.unwrap_or(-1.0) * 360.0
    };
    let signed = if flip_sign { -raw } else { raw };
    (signed.round() as i32).clamp(-2400, 2400)
}

/// Splits a Win32 wheel delta into natural `WHEEL_DELTA` (120) pulses so Chromium compositors
/// process multi-notch background scroll smoothly without collapsing events.
pub fn split_wheel_pulses(total_delta: i32) -> Vec<i16> {
    if total_delta == 0 {
        return Vec::new();
    }
    let sign = if total_delta > 0 { 1i32 } else { -1i32 };
    let mut rem = total_delta.abs().min(2400);
    let mut pulses = Vec::new();
    while rem > 0 && pulses.len() < 12 {
        let step = rem.min(120);
        pulses.push((step * sign) as i16);
        rem -= step;
    }
    pulses
}

/// Checks whether a desktop window's central content canvas lacks UIA semantic coverage
/// (common in Electron/Chromium windows where outer toolbar controls >= 6 but web canvas has sparse UIA).
pub fn main_canvas_lacks_uia_coverage(roots: &[anycu_core::UiNode], window_bounds: Rect) -> bool {
    if window_bounds.width < 320.0 || window_bounds.height < 220.0 {
        return false;
    }
    let left = window_bounds.x + 64.0;
    let top = window_bounds.y + 52.0;
    let right = window_bounds.x + window_bounds.width - 12.0;
    let bottom = window_bounds.y + window_bounds.height - 12.0;

    fn count_in_canvas(nodes: &[anycu_core::UiNode], l: f64, t: f64, r: f64, b: f64) -> usize {
        let mut hits = 0usize;
        for n in nodes {
            let is_semantic = n.is_interactive()
                || n.name.as_deref().is_some_and(|s| !s.trim().is_empty());
            if is_semantic
                && let Some(rect) = n.bounds
                && rect.width < (r - l) * 0.92
                && rect.height < (b - t) * 0.92
            {
                let cx = rect.x + rect.width * 0.5;
                let cy = rect.y + rect.height * 0.5;
                if cx >= l && cx <= r && cy >= t && cy <= b {
                    hits += 1;
                }
            }
            hits += count_in_canvas(&n.children, l, t, r, b);
            if hits >= 4 {
                return hits;
            }
        }
        hits
    }

    count_in_canvas(roots, left, top, right, bottom) < 4
}

pub const WS_POPUP_STYLE: u32 = 0x8000_0000;
const WS_CAPTION_STYLE: u32 = 0x00c0_0000;
const WS_THICKFRAME_STYLE: u32 = 0x0004_0000;
pub const WS_EX_TRANSPARENT_STYLE: u32 = 0x0000_0020;
pub const WS_EX_TOOLWINDOW_STYLE: u32 = 0x0000_0080;
/// Maximum number of same-process popups captured per frame. Input checks all candidates.
pub const MAX_POPUP_OVERLAYS: usize = 6;
pub const POPUP_KEY_PREFIX: &str = "win32:popup:";

pub fn validate_popup_recipient(main: u64, key: Option<&str>, live: Option<u64>) -> Option<u64> {
    let expected = match key.and_then(|k| k.strip_prefix(POPUP_KEY_PREFIX)) {
        Some(handle) => Some(handle.parse::<u64>().ok()?),
        None => None,
    };
    (expected == live).then_some(expected.unwrap_or(main))
}

/// Plain snapshot of a Win32 top-level window used for popup overlay decisions.
#[derive(Debug, Clone, PartialEq)]
pub struct Win32WindowRecord {
    pub hwnd: u64,
    pub pid: u32,
    /// `GW_OWNER` handle (0 when unowned).
    pub owner: u64,
    pub title: String,
    pub bounds: Rect,
    pub style: u32,
    pub ex_style: u32,
    pub visible: bool,
    pub iconic: bool,
    pub cloaked: bool,
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

/// Returns true when `title` is a generic framework default rather than a real dialog caption:
/// empty, identical to the main window title, or the process image stem (WeChat 4.x titles its
/// `+` menu popup `Weixin` for `Weixin.exe`).
fn is_generic_popup_title(title: &str, main_title: &str, app_stem: &str) -> bool {
    let stem = app_stem
        .strip_suffix(".exe")
        .or_else(|| app_stem.strip_suffix(".EXE"))
        .unwrap_or(app_stem);
    title.is_empty()
        || title == main_title
        || (!stem.is_empty() && title.eq_ignore_ascii_case(stem))
}

/// Returns true when `cand` is a visible same-process popup / menu / dropdown drawn over `main`
/// (e.g. WeChat 4.x `+` menu, Qt `Qt::Popup`, Chromium autofill), as opposed to an independent
/// titled sibling window, an oversized drop-shadow helper, or a click-through overlay.
/// `app_stem` is the owning process image name (e.g. `Weixin.exe`).
pub fn is_same_app_popup_candidate(
    main: &Win32WindowRecord,
    cand: &Win32WindowRecord,
    app_stem: &str,
) -> bool {
    (cand.owner == 0 || cand.owner == main.hwnd)
        && rects_intersect(main.bounds, cand.bounds)
        && popup_metadata_matches(main, cand, app_stem)
}

fn popup_metadata_matches(
    main: &Win32WindowRecord,
    cand: &Win32WindowRecord,
    app_stem: &str,
) -> bool {
    if cand.hwnd == main.hwnd
        || cand.pid != main.pid
        || !cand.visible
        || cand.iconic
        || cand.cloaked
        || cand.bounds.width < 20.0
        || cand.bounds.height < 20.0
        || cand.ex_style & WS_EX_TRANSPARENT_STYLE != 0
    {
        return false;
    }
    if !is_generic_popup_title(&cand.title, &main.title, app_stem) {
        return false;
    }
    // Qt also sets WS_POPUP on independent, resizable WeChat windows titled "微信".
    if cand.owner == 0
        && (cand.style & WS_CAPTION_STYLE == WS_CAPTION_STYLE || cand.style & WS_THICKFRAME_STYLE != 0)
    {
        return false;
    }
    let popup_like = cand.owner != 0
        || cand.style & WS_POPUP_STYLE != 0
        || cand.ex_style & WS_EX_TOOLWINDOW_STYLE != 0;
    if !popup_like {
        return false;
    }
    let main_area = (main.bounds.width * main.bounds.height).max(1.0);
    cand.bounds.width * cand.bounds.height < main_area * 0.65
}

/// A separately targetable owned menu may lie entirely outside its owner's screenshot.
pub fn is_listable_owned_popup(owner: &Win32WindowRecord, cand: &Win32WindowRecord) -> bool {
    cand.owner == owner.hwnd
        && !owner.title.is_empty()
        && owner.visible
        && !owner.iconic
        && !owner.cloaked
        && cand.title.is_empty()
        && popup_metadata_matches(owner, cand, "")
}

/// Filters `above_front_to_back` (top-level windows strictly above `main` in Z-order, topmost
/// first) down to same-process popups, preserving Z-order.
pub fn select_popup_overlays(
    main: &Win32WindowRecord,
    above_front_to_back: &[Win32WindowRecord],
    app_stem: &str,
) -> Vec<Win32WindowRecord> {
    above_front_to_back
        .iter()
        .filter(|c| {
            if c.owner == 0 || c.owner == main.hwnd {
                return is_same_app_popup_candidate(main, c, app_stem);
            }
            if !rects_intersect(main.bounds, c.bounds) || !popup_metadata_matches(main, c, app_stem)
            {
                return false;
            }
            let mut owner = c.owner;
            for _ in 0..above_front_to_back.len() {
                let Some(parent) = above_front_to_back
                    .iter()
                    .find(|r| r.hwnd == owner && r.pid == main.pid)
                else {
                    return false;
                };
                if !popup_metadata_matches(main, parent, app_stem) {
                    return false;
                }
                if parent.owner == main.hwnd {
                    return true;
                }
                owner = parent.owner;
            }
            false
        })
        .cloned()
        .collect()
}

/// Returns the topmost popup (front-to-back order) whose bounds contain `pt`.
pub fn topmost_popup_containing(
    overlays_front_to_back: &[Win32WindowRecord],
    pt: anycu_core::Point,
) -> Option<&Win32WindowRecord> {
    overlays_front_to_back.iter().find(|o| {
        let b = o.bounds;
        pt.x >= b.x && pt.x < b.x + b.width && pt.y >= b.y && pt.y < b.y + b.height
    })
}

/// Maximum total bytes snapshotted from the Win32 clipboard before `WM_PASTE`.
pub const MAX_WIN32_CLIPBOARD_BACKUP_BYTES: usize = 32 * 1024 * 1024;
pub const CF_TEXT_U32: u32 = 1;
pub const CF_BITMAP_U32: u32 = 2;
pub const CF_METAFILEPICT_U32: u32 = 3;
pub const CF_OEMTEXT_U32: u32 = 7;
pub const CF_DIB_U32: u32 = 8;
pub const CF_PALETTE_U32: u32 = 9;
pub const CF_UNICODETEXT_U32: u32 = 13;
pub const CF_ENHMETAFILE_U32: u32 = 14;
pub const CF_HDROP_U32: u32 = 15;
pub const CF_LOCALE_U32: u32 = 16;
pub const CF_DIBV5_U32: u32 = 17;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Win32ClipboardFormatDisposition {
    SnapshotHglobal,
    SkipSynthesized,
    Unsupported,
}

/// Classifies a Win32 clipboard format for safe HGLOBAL backup/restore around `WM_PASTE`.
pub fn classify_win32_clipboard_format(
    fmt: u32,
    all_formats: &[u32],
) -> Win32ClipboardFormatDisposition {
    match fmt {
        CF_UNICODETEXT_U32 | CF_LOCALE_U32 | CF_DIB_U32 | CF_DIBV5_U32 | CF_HDROP_U32 => {
            Win32ClipboardFormatDisposition::SnapshotHglobal
        }
        0xC000..=0xFFFF => Win32ClipboardFormatDisposition::SnapshotHglobal,
        CF_TEXT_U32 | CF_OEMTEXT_U32 => {
            if all_formats.contains(&CF_UNICODETEXT_U32) {
                Win32ClipboardFormatDisposition::SkipSynthesized
            } else {
                Win32ClipboardFormatDisposition::SnapshotHglobal
            }
        }
        CF_BITMAP_U32 => {
            if all_formats.contains(&CF_DIB_U32) || all_formats.contains(&CF_DIBV5_U32) {
                Win32ClipboardFormatDisposition::SkipSynthesized
            } else {
                Win32ClipboardFormatDisposition::Unsupported
            }
        }
        _ => Win32ClipboardFormatDisposition::Unsupported,
    }
}

/// Convert a BGRA row into RGBA. A plain BI_RGB DIB reserves the fourth byte; WGC supplies alpha.
pub fn copy_bgra_as_rgba(src: &[u8], dst: &mut [u8], preserve_alpha: bool) {
    for (src, dst) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
        dst.copy_from_slice(&[
            src[2],
            src[1],
            src[0],
            if preserve_alpha { src[3] } else { 255 },
        ]);
    }
}

/// Alpha-composites an overlay RGBA frame (captured at `ov_bounds` in screen space) onto a base
/// RGBA frame that maps 1:1 to `main_bounds`, clipping to the base and nearest-sampling the overlay.
#[allow(clippy::too_many_arguments)]
pub fn composite_overlay_rgba(
    base: &mut [u8],
    base_w: u32,
    base_h: u32,
    main_bounds: Rect,
    ov: &[u8],
    ov_w: u32,
    ov_h: u32,
    ov_bounds: Rect,
) {
    if base_w == 0
        || base_h == 0
        || ov_w == 0
        || ov_h == 0
        || main_bounds.width <= 0.0
        || main_bounds.height <= 0.0
        || ov_bounds.width <= 0.0
        || ov_bounds.height <= 0.0
    {
        return;
    }
    if base.len() < base_w as usize * base_h as usize * 4
        || ov.len() < ov_w as usize * ov_h as usize * 4
    {
        return;
    }

    let scale_x = f64::from(base_w) / main_bounds.width;
    let scale_y = f64::from(base_h) / main_bounds.height;
    let dst_x0 = (ov_bounds.x - main_bounds.x) * scale_x;
    let dst_y0 = (ov_bounds.y - main_bounds.y) * scale_y;
    let dst_w = (ov_bounds.width * scale_x).max(1.0);
    let dst_h = (ov_bounds.height * scale_y).max(1.0);

    let x_start = (dst_x0.floor() as i64).clamp(0, i64::from(base_w)) as u32;
    let y_start = (dst_y0.floor() as i64).clamp(0, i64::from(base_h)) as u32;
    let x_end = ((dst_x0 + dst_w).ceil() as i64).clamp(0, i64::from(base_w)) as u32;
    let y_end = ((dst_y0 + dst_h).ceil() as i64).clamp(0, i64::from(base_h)) as u32;

    for by in y_start..y_end {
        let sy = (((f64::from(by) + 0.5) - dst_y0) / dst_h * f64::from(ov_h)).floor() as i64;
        let sy = sy.clamp(0, i64::from(ov_h) - 1) as usize;
        for bx in x_start..x_end {
            let sx = (((f64::from(bx) + 0.5) - dst_x0) / dst_w * f64::from(ov_w)).floor() as i64;
            let sx = sx.clamp(0, i64::from(ov_w) - 1) as usize;
            let src = (sy * ov_w as usize + sx) * 4;
            let sa = ov[src + 3];
            if sa == 0 {
                continue;
            }
            let dst = (by as usize * base_w as usize + bx as usize) * 4;
            if sa == 255 {
                base[dst..dst + 4].copy_from_slice(&ov[src..src + 4]);
            } else {
                let a = u32::from(sa);
                let inv = 255 - a;
                for c in 0..3 {
                    base[dst + c] =
                        ((u32::from(ov[src + c]) * a + u32::from(base[dst + c]) * inv + 127) / 255)
                            as u8;
                }
                base[dst + 3] = 255u32.min(a + (u32::from(base[dst + 3]) * inv + 127) / 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(hwnd: u64, title: &str, bounds: (f64, f64, f64, f64)) -> Win32WindowRecord {
        Win32WindowRecord {
            hwnd,
            pid: 8152,
            owner: 0,
            title: title.into(),
            bounds: Rect {
                x: bounds.0,
                y: bounds.1,
                width: bounds.2,
                height: bounds.3,
            },
            style: WS_POPUP_STYLE,
            ex_style: 0,
            visible: true,
            iconic: false,
            cloaked: false,
        }
    }

    #[test]
    fn popup_owner_chain_and_independent_listing() {
        let main = rec(1, "微信", (0.0, 0.0, 800.0, 600.0));
        let menu = Win32WindowRecord {
            owner: 1,
            ..rec(2, "", (10.0, 10.0, 120.0, 100.0))
        };
        let submenu = Win32WindowRecord {
            hwnd: 3,
            owner: 2,
            ..menu.clone()
        };
        let sibling_menu = Win32WindowRecord {
            hwnd: 4,
            owner: 99,
            ..menu.clone()
        };
        let outside = Win32WindowRecord {
            bounds: Rect {
                x: 800.0,
                ..menu.bounds
            },
            ..menu.clone()
        };
        assert!(is_listable_owned_popup(&main, &outside));
        assert!(!is_same_app_popup_candidate(&main, &outside, "Weixin"));
        let above = [sibling_menu, submenu, menu];
        let ids: Vec<_> = select_popup_overlays(&main, &above, "Weixin")
            .iter()
            .map(|w| w.hwnd)
            .collect();
        assert_eq!(ids, [3, 2]);
    }

    #[test]
    fn input_requires_the_same_recipient_as_the_observation() {
        assert_eq!(validate_popup_recipient(1, None, None), Some(1));
        assert_eq!(validate_popup_recipient(1, None, Some(2)), None);
        assert_eq!(
            validate_popup_recipient(1, Some("win32:popup:2"), None),
            None
        );
        assert_eq!(
            validate_popup_recipient(1, Some("win32:popup:2"), Some(3)),
            None
        );
        assert_eq!(
            validate_popup_recipient(1, Some("win32:popup:2"), Some(2)),
            Some(2)
        );
    }

    #[test]
    fn capture_alpha_survives_readback_and_composition() {
        let bgra = [13, 17, 29, 0, 13, 17, 29, 255];
        let mut overlay = [0; 8];
        copy_bgra_as_rgba(&bgra, &mut overlay, true);
        let mut base = [100; 8];
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: 2.0,
            height: 1.0,
        };
        composite_overlay_rgba(&mut base, 2, 1, bounds, &overlay, 2, 1, bounds);
        assert_eq!(base, [100, 100, 100, 100, 29, 17, 13, 255]);
        copy_bgra_as_rgba(&bgra, &mut overlay, false);
        assert_eq!(overlay[3], 255);
    }

    #[test]
    fn popup_filter_accepts_untitled_menus_and_rejects_siblings_shadows_and_foreign() {
        let main = rec(1, "微信", (0.0, 0.0, 600.0, 1200.0));
        let is_popup = |c: &Win32WindowRecord| is_same_app_popup_candidate(&main, c, "Weixin.exe");
        let plus_menu = rec(2, "", (240.0, 60.0, 160.0, 140.0));
        assert!(is_popup(&plus_menu));
        let sibling = Win32WindowRecord {
            style: WS_POPUP_STYLE | WS_CAPTION_STYLE | WS_THICKFRAME_STYLE,
            ..rec(10, "微信", (100.0, 150.0, 400.0, 400.0))
        };
        assert!(!is_popup(&sibling));

        // Real WeChat 4.x `+` menu: titled with the process stem `Weixin`.
        let stem_titled_menu = rec(9, "Weixin", (128.0, 50.0, 164.0, 164.0));
        assert!(is_popup(&stem_titled_menu));
        assert!(!is_same_app_popup_candidate(
            &main,
            &stem_titled_menu,
            "QQ.exe"
        ));

        let owned_no_popup_style = Win32WindowRecord {
            style: 0,
            owner: 1,
            ..plus_menu.clone()
        };
        assert!(is_popup(&owned_no_popup_style));

        let plain_unowned = Win32WindowRecord {
            style: 0,
            ..plus_menu.clone()
        };
        assert!(!is_popup(&plain_unowned));

        let titled_dialog = rec(3, "通讯录管理", (0.0, 300.0, 400.0, 500.0));
        assert!(!is_popup(&titled_dialog));

        let shadow = rec(4, "", (-10.0, -10.0, 620.0, 1220.0));
        assert!(!is_popup(&shadow));

        let click_through = Win32WindowRecord {
            ex_style: WS_EX_TRANSPARENT_STYLE,
            ..plus_menu.clone()
        };
        assert!(!is_popup(&click_through));

        let foreign = Win32WindowRecord {
            pid: 999,
            ..plus_menu.clone()
        };
        assert!(!is_popup(&foreign));

        let offscreen = rec(5, "", (900.0, 60.0, 160.0, 140.0));
        assert!(!is_popup(&offscreen));

        let cloaked = Win32WindowRecord {
            cloaked: true,
            ..plus_menu.clone()
        };
        assert!(!is_popup(&cloaked));
    }

    #[test]
    fn popup_selection_keeps_z_order_and_hit_tests_topmost() {
        let main = rec(1, "微信", (0.0, 0.0, 600.0, 1200.0));
        let submenu = rec(7, "", (380.0, 100.0, 160.0, 120.0));
        let menu = rec(6, "", (240.0, 60.0, 200.0, 200.0));
        let shadow = rec(8, "", (-10.0, -10.0, 620.0, 1220.0));
        let picked = select_popup_overlays(
            &main,
            &[submenu.clone(), shadow, menu.clone()],
            "Weixin.exe",
        );
        assert_eq!(
            picked.iter().map(|r| r.hwnd).collect::<Vec<_>>(),
            vec![7, 6]
        );

        let hit =
            |x, y| topmost_popup_containing(&picked, anycu_core::Point { x, y }).map(|r| r.hwnd);
        assert_eq!(hit(400.0, 150.0), Some(7));
        assert_eq!(hit(260.0, 80.0), Some(6));
        assert_eq!(hit(50.0, 600.0), None);
    }

    #[test]
    fn composite_overlay_scales_clips_and_blends() {
        // Base 4x4 frame maps to a 400x400 window at (100,100): scale 0.01.
        let mut base = vec![0u8; 4 * 4 * 4];
        let main = Rect {
            x: 100.0,
            y: 100.0,
            width: 400.0,
            height: 400.0,
        };
        // Opaque red 2x2 overlay at screen (300,300) sized 200x200 -> bottom-right quadrant,
        // extending past the base edge is clipped.
        let red = [255u8, 0, 0, 255].repeat(4);
        let ov_bounds = Rect {
            x: 300.0,
            y: 300.0,
            width: 300.0,
            height: 300.0,
        };
        composite_overlay_rgba(&mut base, 4, 4, main, &red, 2, 2, ov_bounds);
        let px = |b: &[u8], x: usize, y: usize| b[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4].to_vec();
        assert_eq!(px(&base, 0, 0), vec![0, 0, 0, 0]);
        assert_eq!(px(&base, 1, 1), vec![0, 0, 0, 0]);
        assert_eq!(px(&base, 2, 2), vec![255, 0, 0, 255]);
        assert_eq!(px(&base, 3, 3), vec![255, 0, 0, 255]);

        // Half-transparent white over black blends to mid gray.
        let mut base2 = [0u8, 0, 0, 255].repeat(4);
        let white_half = [255u8, 255, 255, 128];
        let full = Rect {
            x: 0.0,
            y: 0.0,
            width: 2.0,
            height: 2.0,
        };
        composite_overlay_rgba(&mut base2, 2, 2, full, &white_half, 1, 1, full);
        assert_eq!(&base2[0..4], &[128, 128, 128, 255]);

        // Mismatched buffer lengths are ignored safely.
        let mut tiny = vec![0u8; 4];
        composite_overlay_rgba(&mut tiny, 4, 4, main, &red, 2, 2, ov_bounds);
        assert_eq!(tiny, vec![0u8; 4]);
    }

    #[test]
    fn uia_path_parser_validates_and_extracts_indices() {
        assert_eq!(parse_uia_path("r").unwrap(), Vec::<usize>::new());
        assert_eq!(parse_uia_path("r.0.3.12").unwrap(), vec![0, 3, 12]);
        assert!(parse_uia_path("w.0").is_err());
        assert!(parse_uia_path("r.abc").is_err());
    }

    #[test]
    fn ocr_word_rects_merge_offset_and_deduplicate() {
        let win = Rect {
            x: 120.0,
            y: 80.0,
            width: 800.0,
            height: 600.0,
        };
        let merged = merge_ocr_word_rects(
            &[
                Rect { x: 10.0, y: 20.0, width: 30.0, height: 18.0 },
                Rect { x: 42.0, y: 21.0, width: 28.0, height: 18.0 },
            ],
            win,
        )
        .expect("merged rect");
        assert!((merged.x - 130.0).abs() < 1e-4);
        assert!((merged.y - 100.0).abs() < 1e-4);
        assert!((merged.width - 60.0).abs() < 1e-4);
        assert!((merged.height - 19.0).abs() < 1e-4);

        let deduped = deduplicate_ocr_lines(vec![
            (
                "Discover".into(),
                Rect { x: 40.0, y: 200.0, width: 80.0, height: 20.0 },
            ),
            (
                "  发送  ".into(),
                Rect { x: 300.0, y: 120.0, width: 40.0, height: 20.0 },
            ),
            (
                "发送".into(),
                Rect { x: 301.0, y: 121.0, width: 40.0, height: 20.0 },
            ),
        ]);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].0, "发送");
        assert_eq!(deduped[1].0, "Discover");
    }

    #[test]
    fn uipi_integrity_and_ui_access_gates_privileged_windows() {
        assert!(evaluate_uipi_access(
            SECURITY_MANDATORY_MEDIUM_RID,
            false,
            SECURITY_MANDATORY_MEDIUM_RID
        )
        .is_ok());

        let err = evaluate_uipi_access(
            SECURITY_MANDATORY_MEDIUM_RID,
            false,
            SECURITY_MANDATORY_HIGH_RID,
        )
        .unwrap_err();
        assert!(err.contains("UIPI") && err.contains("High"));

        assert!(evaluate_uipi_access(
            SECURITY_MANDATORY_MEDIUM_RID,
            true,
            SECURITY_MANDATORY_HIGH_RID
        )
        .is_ok());
    }

    #[test]
    fn workspace_mode_routes_child_session_vs_createdesktop_and_detects_iddcx() {
        assert_eq!(
            select_windows_workspace_mode(true, Some(3), true),
            WindowsWorkspaceMode::ChildSession
        );
        assert_eq!(
            select_windows_workspace_mode(true, Some(3), false),
            WindowsWorkspaceMode::CreateDesktop
        );
        assert_eq!(
            select_windows_workspace_mode(false, None, false),
            WindowsWorkspaceMode::CreateDesktop
        );

        assert!(is_iddcx_virtual_adapter("Parsec Virtual Display Adapter", "ROOT\\PARSEC"));
        assert!(is_iddcx_virtual_adapter("Indirect Display Adapter", "IddSampleDriver"));
        assert!(!is_iddcx_virtual_adapter("NVIDIA GeForce RTX 4090", "PCI\\VEN_10DE"));

        assert!(render_windows_manifest(false).contains("uiAccess=\"false\""));
        assert!(render_windows_manifest(true).contains("uiAccess=\"true\""));
        assert!(render_windows_manifest(false).contains("PerMonitorV2"));

        assert_eq!(compute_win32_wheel_delta(None, Some(300.0), true), -300);
        assert_eq!(compute_win32_wheel_delta(None, Some(-3.0), true), 360);
        assert_eq!(compute_win32_wheel_delta(Some(-1.0), None, false), -360);
        assert_eq!(split_wheel_pulses(-360), vec![-120, -120, -120]);
        assert_eq!(split_wheel_pulses(250), vec![120, 120, 10]);
    }

    #[test]
    fn classify_win32_clipboard_format_handles_modern_text_images_files_and_gdi() {
        let modern_text = [
            CF_UNICODETEXT_U32,
            CF_TEXT_U32,
            CF_OEMTEXT_U32,
            CF_LOCALE_U32,
            0xC050, // HTML Format
            0xC123, // vscode-editor-data
        ];
        assert_eq!(
            classify_win32_clipboard_format(CF_UNICODETEXT_U32, &modern_text),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );
        assert_eq!(
            classify_win32_clipboard_format(CF_LOCALE_U32, &modern_text),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );
        assert_eq!(
            classify_win32_clipboard_format(0xC050, &modern_text),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );
        assert_eq!(
            classify_win32_clipboard_format(0xC123, &modern_text),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );
        assert_eq!(
            classify_win32_clipboard_format(CF_TEXT_U32, &modern_text),
            Win32ClipboardFormatDisposition::SkipSynthesized
        );
        assert_eq!(
            classify_win32_clipboard_format(CF_OEMTEXT_U32, &modern_text),
            Win32ClipboardFormatDisposition::SkipSynthesized
        );

        let ansi_only = [CF_TEXT_U32];
        assert_eq!(
            classify_win32_clipboard_format(CF_TEXT_U32, &ansi_only),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );

        let screenshot = [CF_DIB_U32, CF_BITMAP_U32];
        assert_eq!(
            classify_win32_clipboard_format(CF_DIB_U32, &screenshot),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );
        assert_eq!(
            classify_win32_clipboard_format(CF_BITMAP_U32, &screenshot),
            Win32ClipboardFormatDisposition::SkipSynthesized
        );

        let files = [CF_HDROP_U32];
        assert_eq!(
            classify_win32_clipboard_format(CF_HDROP_U32, &files),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );

        let standalone_bitmap = [CF_BITMAP_U32];
        assert_eq!(
            classify_win32_clipboard_format(CF_BITMAP_U32, &standalone_bitmap),
            Win32ClipboardFormatDisposition::Unsupported
        );
        for unsupported in [CF_ENHMETAFILE_U32, CF_METAFILEPICT_U32, CF_PALETTE_U32, 0x0080, 0x0300] {
            assert_eq!(
                classify_win32_clipboard_format(unsupported, &[unsupported]),
                Win32ClipboardFormatDisposition::Unsupported,
                "expected format {unsupported:#x} to be Unsupported"
            );
        }
    }

    #[test]
    fn uia_wrapper_passthrough_and_budgets_support_deep_webview2_trees() {
        const {
            assert!(MAX_UIA_DEPTH >= 24);
            assert!(MAX_UIA_RAW_DEPTH > MAX_UIA_DEPTH);
            assert!(MAX_UIA_NODES >= 2400);
            assert!(MAX_UIA_HIT_TEST_ANCESTORS >= 8);
        }
        assert!(!is_passthrough_uia_wrapper(0, "Pane", None, None, None, false, &[]));
        assert!(is_passthrough_uia_wrapper(1, "Pane", None, None, None, false, &[]));
        assert!(is_passthrough_uia_wrapper(5, "Control", None, None, None, false, &[]));
        assert!(is_passthrough_uia_wrapper(9, "Group", None, None, None, false, &[]));
        assert!(!is_passthrough_uia_wrapper(3, "Pane", Some("Web 内容"), None, None, false, &[]));
        assert!(!is_passthrough_uia_wrapper(3, "Control", None, None, Some("app"), false, &[]));
        assert!(!is_passthrough_uia_wrapper(3, "Pane", None, Some("v"), None, false, &[]));
        assert!(!is_passthrough_uia_wrapper(3, "Pane", None, None, None, true, &[]));
        assert!(!is_passthrough_uia_wrapper(
            3,
            "Pane",
            None,
            None,
            None,
            false,
            &["Invoke".into()]
        ));
        assert!(!is_passthrough_uia_wrapper(3, "Button", None, None, None, false, &[]));
        assert!(!is_passthrough_uia_wrapper(3, "Edit", None, None, None, false, &[]));
    }

    #[test]
    fn uia_expand_collapse_and_click_route_and_notes_match_contract() {
        assert_eq!(uia_expand_collapse_action(0), UiaExpandAction::Expand);
        assert_eq!(uia_expand_collapse_action(1), UiaExpandAction::Collapse);
        assert_eq!(uia_expand_collapse_action(2), UiaExpandAction::Collapse);
        assert_eq!(uia_expand_collapse_action(3), UiaExpandAction::Skip);
        assert_eq!(uia_expand_collapse_action(-1), UiaExpandAction::Skip);

        assert_eq!(
            resolve_windows_click_route(ActionChannelPreference::Auto),
            WindowsClickRoute::Auto
        );
        assert_eq!(
            resolve_windows_click_route(ActionChannelPreference::Public),
            WindowsClickRoute::UiaOnly
        );
        assert_eq!(
            resolve_windows_click_route(ActionChannelPreference::BgMsg),
            WindowsClickRoute::BgMsgOnly
        );
        assert_eq!(
            resolve_windows_click_route(ActionChannelPreference::Skylight),
            WindowsClickRoute::UnsupportedSkylight
        );

        assert_eq!(
            format_uia_click_delivery_note("ExpandCollapsePattern(Expand)", false),
            "delivered via UIA ExpandCollapsePattern(Expand)"
        );
        assert_eq!(
            format_uia_click_delivery_note("SelectionItemPattern", true),
            "delivered via UIA hit-test SelectionItemPattern"
        );
        let note = format_win32_bg_click_note(
            "Chrome_RenderWidgetHostHWND",
            false,
            false,
            false,
            true,
            Some("UIA node vanished"),
        );
        assert!(note.contains("Chrome_RenderWidgetHostHWND"));
        assert!(note.contains("UIA fallback: UIA node vanished"));
        assert!(note.contains("no visual diff detected"));
        let ok_note = format_win32_bg_note("delivered via PostMessageW", Some("Tao"), true, true);
        assert_eq!(ok_note, "delivered via PostMessageW -> Tao");
        let unverified_note = format_win32_bg_note("delivered via PostMessageW", Some("Tao"), false, false);
        assert!(unverified_note.contains("unverified enqueue"));
    }

    #[test]
    fn uia_rebind_selects_unique_or_unambiguous_candidate_and_rejects_ambiguity() {
        let mk = |index: usize, role: &str, name: Option<&str>, id: Option<&str>, y: f64, enabled: bool| {
            UiaRebindCandidate {
                index,
                role: role.into(),
                name: name.map(Into::into),
                identifier: id.map(Into::into),
                bounds: Some(Rect { x: 100.0, y, width: 80.0, height: 32.0 }),
                enabled,
            }
        };
        let exp_b = Some(Rect { x: 100.0, y: 200.0, width: 80.0, height: 32.0 });

        // Unique match shifted vertically within 240px succeeds.
        let single = vec![mk(0, "Button", Some("Run"), None, 320.0, true)];
        assert_eq!(select_uia_rebind_candidate("Button", Some("Run"), None, exp_b, &single), Some(0));

        // Unique match shifted beyond 240px is rejected.
        let too_far = vec![mk(0, "Button", Some("Run"), None, 600.0, true)];
        assert_eq!(select_uia_rebind_candidate("Button", Some("Run"), None, exp_b, &too_far), None);

        // Disabled candidate is skipped.
        let disabled = vec![mk(0, "Button", Some("Run"), None, 200.0, false)];
        assert_eq!(select_uia_rebind_candidate("Button", Some("Run"), None, exp_b, &disabled), None);

        // Anonymous candidate is rejected.
        let anon = vec![mk(0, "Button", None, None, 200.0, true)];
        assert_eq!(select_uia_rebind_candidate("Button", None, None, exp_b, &anon), None);

        // Ambiguous duplicate buttons equidistant from expected bounds are rejected.
        let ambig = vec![
            mk(0, "Button", Some("Run"), None, 180.0, true),
            mk(1, "Button", Some("Run"), None, 220.0, true),
        ];
        assert_eq!(select_uia_rebind_candidate("Button", Some("Run"), None, exp_b, &ambig), None);

        // Duplicate buttons where one is clearly closer succeeds.
        let clear = vec![
            mk(0, "Button", Some("Run"), None, 205.0, true),
            mk(1, "Button", Some("Run"), None, 310.0, true),
        ];
        assert_eq!(select_uia_rebind_candidate("Button", Some("Run"), None, exp_b, &clear), Some(0));
    }
}
