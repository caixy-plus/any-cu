//! Pure cross-platform Windows W1–W3 decision logic (path parsing, OCR bounding-box
//! fusion & deduplication, UIPI Mandatory Integrity evaluation, Child Session vs CreateDesktopW
//! routing, IddCx virtual display matching, and manifest rendering). Tested on every OS.

use anycu_core::Rect;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
