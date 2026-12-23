use std::collections::HashSet;
use std::ffi::c_void;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use anycu_core::{
    AppInfo, MouseButton, Point, Rect, TargetId, UiNode, UiTree, WindowInfo,
};
use windows::Win32::Foundation::{
    CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICEW, DeleteDC, DeleteObject, EnumDisplayDevicesW, HGDIOBJ,
    ScreenToClient, SelectObject,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel, TokenUIAccess,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, DESKTOP_ACCESS_FLAGS, EnumDesktopWindows,
    GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenDesktopW, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, GetCurrentProcess, OpenProcess, OpenProcessToken,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_MENU, VK_RETURN, VK_RIGHT,
    VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EDD_GET_DEVICE_INTERFACE_NAME, EnumChildWindows, EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE,
    GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, PostMessageW,
    SW_SHOWNOACTIVATE, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_PASTE, WM_RBUTTONDOWN, WM_RBUTTONUP,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::windows_logic::{
    CF_UNICODETEXT_U32, MAX_WIN32_CLIPBOARD_BACKUP_BYTES, SECURITY_MANDATORY_MEDIUM_RID,
    Win32ClipboardFormatDisposition, Win32WindowRecord, classify_win32_clipboard_format,
    evaluate_uipi_access, integrity_label, is_iddcx_virtual_adapter, is_listable_owned_popup,
    main_canvas_lacks_uia_coverage, select_popup_overlays, split_wheel_pulses,
    topmost_popup_containing,
};
use crate::{DesktopObserveData, DesktopObserveOptions, DesktopObserveTimings, PlatformError};

const DESKTOP_READOBJECTS_U32: u32 = 0x0001;
const DESKTOP_CREATEWINDOW_U32: u32 = 0x0002;
const DESKTOP_ENUMERATE_U32: u32 = 0x0040;
const DESKTOP_WRITEOBJECTS_U32: u32 = 0x0080;
const DESKTOP_SWITCHDESKTOP_U32: u32 = 0x0100;

const MK_LBUTTON_U16: usize = 0x0001;
const PW_RENDERFULLCONTENT_VAL: u32 = 2;
static CLIPBOARD_OP_LOCK: Mutex<()> = Mutex::new(());

pub struct OwnedDesktop {
    pub name: String,
    raw: isize,
}

impl OwnedDesktop {
    #[allow(dead_code)]
    pub fn hdesk(&self) -> HDESK {
        HDESK(self.raw as *mut c_void)
    }
}

impl Drop for OwnedDesktop {
    fn drop(&mut self) {
        if self.raw != 0 {
            // SAFETY: Closes owned HDESK created/opened via CreateDesktopW / OpenDesktopW.
            unsafe {
                let _ = CloseDesktop(HDESK(self.raw as *mut c_void));
            }
            self.raw = 0;
        }
    }
}

static DPI_AWARENESS_ONCE: Once = Once::new();

/// Ensures the current process runs in `PerMonitorV2` DPI awareness mode so Win32 window bounds
/// and background `WM_MOUSEWHEEL` coordinates match high-DPI Chromium/Electron windows 1:1.
pub fn ensure_per_monitor_v2_dpi_awareness() {
    DPI_AWARENESS_ONCE.call_once(|| {
        // SAFETY: Idempotent process-wide Win32 DPI awareness configuration.
        let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    });
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: Standard Win32 read-only class name query.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

struct ChildMatchState {
    pt_x: i32,
    pt_y: i32,
    chrome_render_at_pt: Option<HWND>,
    chrome_render_largest: Option<(i64, HWND)>,
    best_child_at_pt: Option<(i64, HWND)>,
}

unsafe extern "system" fn enum_child_match_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut ChildMatchState) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
        return BOOL(1);
    }
    let w = i64::from(rc.right - rc.left);
    let h = i64::from(rc.bottom - rc.top);
    if w < 16 || h < 16 {
        return BOOL(1);
    }
    let contains = state.pt_x >= rc.left
        && state.pt_x <= rc.right
        && state.pt_y >= rc.top
        && state.pt_y <= rc.bottom;
    let area = w.saturating_mul(h);
    let cls = window_class_name(hwnd);
    if cls == "Chrome_RenderWidgetHostHWND" {
        if contains {
            state.chrome_render_at_pt = Some(hwnd);
        }
        if state
            .chrome_render_largest
            .is_none_or(|(best_area, _)| area > best_area)
        {
            state.chrome_render_largest = Some((area, hwnd));
        }
    }
    if contains
        && cls != "Intermediate D3D Window"
        && state
            .best_child_at_pt
            .is_none_or(|(best_area, _)| area < best_area)
    {
        state.best_child_at_pt = Some((area, hwnd));
    }
    BOOL(1)
}

/// Finds an inner `Chrome_RenderWidgetHostHWND` child inside Electron/Chromium or Tauri WebView2
/// hosts (whose top-level class is typically `Tao` / custom rather than `Chrome_WidgetWin_*`).
pub fn find_chrome_render_hwnd(top_hwnd: HWND, screen_pt: Option<Point>) -> Option<HWND> {
    let (pt_x, pt_y) = screen_pt
        .map(|pt| (pt.x.round() as i32, pt.y.round() as i32))
        .unwrap_or((i32::MIN, i32::MIN));
    let mut state = ChildMatchState {
        pt_x,
        pt_y,
        chrome_render_at_pt: None,
        chrome_render_largest: None,
        best_child_at_pt: None,
    };
    let ptr = &mut state as *mut ChildMatchState as isize;
    // SAFETY: Enumerates child windows of `top_hwnd` synchronously on the calling stack.
    let _ = unsafe { EnumChildWindows(Some(top_hwnd), Some(enum_child_match_proc), LPARAM(ptr)) };
    if screen_pt.is_some() {
        state.chrome_render_at_pt
    } else {
        state.chrome_render_largest.map(|(_, h)| h)
    }
}

/// Resolves the inner child window (`Chrome_RenderWidgetHostHWND` for Electron/Chromium/WebView2,
/// or smallest visible child containing `screen_pt`) so background scroll/mouse messages reach
/// the renderer instead of being dropped by the top-level frame.
pub fn resolve_child_input_hwnd(top_hwnd: HWND, screen_pt: Point) -> HWND {
    let top_class = window_class_name(top_hwnd);
    let mut state = ChildMatchState {
        pt_x: screen_pt.x.round() as i32,
        pt_y: screen_pt.y.round() as i32,
        chrome_render_at_pt: None,
        chrome_render_largest: None,
        best_child_at_pt: None,
    };
    let ptr = &mut state as *mut ChildMatchState as isize;
    // SAFETY: Enumerates child windows of `top_hwnd` synchronously on the calling stack.
    let _ = unsafe { EnumChildWindows(Some(top_hwnd), Some(enum_child_match_proc), LPARAM(ptr)) };

    if let Some(chwnd) = state.chrome_render_at_pt {
        return chwnd;
    }
    if top_class.starts_with("Chrome_WidgetWin_")
        && let Some((_, chwnd)) = state.chrome_render_largest
    {
        return chwnd;
    }
    state
        .best_child_at_pt
        .map(|(_, h)| h)
        .unwrap_or(top_hwnd)
}

fn to_wide(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

pub fn matches_window_owner(app_id: &str, pid: u32, window_id: u64) -> bool {
    if pid == 0 || pid == std::process::id() || window_id == 0 {
        return false;
    }
    let Ok(hwnd) = hwnd_from_u64(window_id) else {
        return false;
    };
    let mut owner_pid = 0u32;
    // SAFETY: Standard Win32 read-only window owner query.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
    if owner_pid == 0 || owner_pid != pid {
        return false;
    }
    let (live_app_id, _) = process_image_name(owner_pid);
    live_app_id.eq_ignore_ascii_case(app_id.trim())
}

pub fn hwnd_from_u64(raw: u64) -> Result<HWND, PlatformError> {
    if raw == 0 {
        return Err(PlatformError::NotFound("invalid null HWND".into()));
    }
    let hwnd = HWND(raw as usize as *mut c_void);
    // SAFETY: Standard Win32 handle validity check.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(PlatformError::NotFound(format!("HWND {raw} no longer exists")));
    }
    Ok(hwnd)
}

fn process_image_name(pid: u32) -> (String, String) {
    if pid == 0 {
        return ("win32".into(), "Windows App".into());
    }
    // SAFETY: Queries executable image name read-only for `pid`.
    unsafe {
        let Ok(proc_h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (format!("pid:{pid}"), format!("PID {pid}"));
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            proc_h,
            Default::default(),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(proc_h);
        if !ok || len == 0 {
            return (format!("pid:{pid}"), format!("PID {pid}"));
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let stem = Path::new(&full)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("app")
            .to_string();
        (stem.clone(), stem)
    }
}

fn window_title(hwnd: HWND) -> String {
    // SAFETY: Standard Win32 read-only caption query.
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 2];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

pub fn window_bounds_by_hwnd(hwnd_u64: u64) -> Option<Rect> {
    let hwnd = hwnd_from_u64(hwnd_u64).ok()?;
    let mut rc = RECT::default();
    // SAFETY: Standard Win32 `GetWindowRect`.
    if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
        return None;
    }
    Some(Rect {
        x: rc.left as f64,
        y: rc.top as f64,
        width: (rc.right - rc.left).max(0) as f64,
        height: (rc.bottom - rc.top).max(0) as f64,
    })
}

pub fn is_workstation_locked() -> bool {
    // SAFETY: Opens active input desktop read-only and reads its desktop name (`Default` vs `Winlogon`).
    unsafe {
        let Ok(hdesk) = OpenInputDesktop(
            Default::default(),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS_U32),
        )
        else {
            return true;
        };
        let mut buf = [0u16; 128];
        let mut needed: u32 = 0;
        let res = GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        );
        let _ = CloseDesktop(hdesk);
        if res.is_err() {
            return true;
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let name = String::from_utf16_lossy(&buf[..nul]);
        !name.eq_ignore_ascii_case("Default")
    }
}

pub fn create_isolated_desktop(name: &str) -> Result<OwnedDesktop, PlatformError> {
    let wide = to_wide(name);
    let access: u32 = DESKTOP_CREATEWINDOW_U32
        | DESKTOP_ENUMERATE_U32
        | DESKTOP_READOBJECTS_U32
        | DESKTOP_WRITEOBJECTS_U32
        | DESKTOP_SWITCHDESKTOP_U32;
    // SAFETY: Creates an off-screen Win32 desktop object without switching the active user desktop.
    let hdesk = unsafe { CreateDesktopW(PCWSTR(wide.as_ptr()), None, None, Default::default(), access, None) }
        .map_err(|e| PlatformError::Internal(format!("CreateDesktopW failed: {e}")))?;
    Ok(OwnedDesktop {
        name: name.to_string(),
        raw: hdesk.0 as isize,
    })
}

pub fn launch_app_no_activate(
    app_id: &str,
    desktop_name: Option<&str>,
) -> Result<Option<u32>, PlatformError> {
    let mut cmd_wide = to_wide(app_id);
    let desk_wide = desktop_name.map(to_wide);
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_SHOWNOACTIVATE.0 as u16,
        lpDesktop: desk_wide
            .as_ref()
            .map(|dw| PWSTR(dw.as_ptr() as *mut u16))
            .unwrap_or_default(),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: Spawns target process with `SW_SHOWNOACTIVATE` (optional isolated `lpDesktop`).
    let ok = unsafe {
        CreateProcessW(
            None,
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            if desktop_name.is_some() {
                CREATE_NO_WINDOW
            } else {
                Default::default()
            },
            None,
            None,
            &si,
            &mut pi,
        )
    };
    match ok {
        Ok(()) => {
            let pid = pi.dwProcessId;
            unsafe {
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
            }
            Ok(Some(pid))
        }
        Err(_) if desktop_name.is_none() => {
            let child = std::process::Command::new(app_id)
                .spawn()
                .map_err(|e| PlatformError::Internal(format!("failed to launch {app_id}: {e}")))?;
            Ok(Some(child.id()))
        }
        Err(e) => Err(PlatformError::Internal(format!("CreateProcessW failed: {e}"))),
    }
}

struct EnumState {
    own_pid: u32,
    fg_hwnd: usize,
    filter_lc: Option<String>,
    workspace_id: Option<String>,
    out: Vec<WindowInfo>,
}

unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut EnumState) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    let mut pid: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == state.own_pid {
        return BOOL(1);
    }
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
        return BOOL(1);
    }
    let w = (rc.right - rc.left) as f64;
    let h = (rc.bottom - rc.top) as f64;
    if w < 20.0 || h < 20.0 {
        return BOOL(1);
    }
    let mut title = window_title(hwnd);
    if title.is_empty() {
        // Untitled owned popups (menus / dropdowns such as the WeChat 4.x `+` menu) are listed
        // as `<owner title> · popup` so agents can observe/click them directly.
        match popup_listing_title(hwnd) {
            Some(t) => title = t,
            None => return BOOL(1),
        }
    }
    let (app_id, app_name) = process_image_name(pid);
    if let Some(ref f) = state.filter_lc
        && !app_id.to_ascii_lowercase().contains(f)
        && !app_name.to_ascii_lowercase().contains(f)
        && !title.to_ascii_lowercase().contains(f)
    {
        return BOOL(1);
    }

    let wid = hwnd.0 as usize as u64;
    let target = match &state.workspace_id {
        Some(ws_id) => TargetId::WorkspaceWindow {
            workspace_id: ws_id.clone(),
            window_id: wid,
        },
        None => TargetId::DesktopWindow {
            app_id,
            pid,
            window_id: wid,
        },
    };
    let minimized = unsafe { IsIconic(hwnd) }.as_bool();
    state.out.push(WindowInfo {
        target,
        app_name,
        title,
        bounds: Rect {
            x: rc.left as f64,
            y: rc.top as f64,
            width: w,
            height: h,
        },
        is_minimized: minimized,
        is_focused: (hwnd.0 as usize) == state.fg_hwnd,
    });
    BOOL(1)
}

pub fn list_windows(app_filter: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
    let fg = unsafe { GetForegroundWindow() };
    let mut state = EnumState {
        own_pid: std::process::id(),
        fg_hwnd: fg.0 as usize,
        filter_lc: app_filter.map(|s| s.to_ascii_lowercase()),
        workspace_id: None,
        out: Vec::new(),
    };
    let ptr = &mut state as *mut EnumState as isize;
    unsafe { EnumWindows(Some(enum_window_proc), LPARAM(ptr)) }
        .map_err(|e| PlatformError::Internal(format!("EnumWindows failed: {e}")))?;
    Ok(state.out)
}

fn is_dwm_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    // SAFETY: Read-only DWM attribute query into a stack `u32`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked != 0
}

fn window_record(hwnd: HWND) -> Option<Win32WindowRecord> {
    let mut pid: u32 = 0;
    let mut rc = RECT::default();
    // SAFETY: Read-only Win32 window metadata queries on a caller-supplied HWND.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        GetWindowRect(hwnd, &mut rc).ok()?;
    }
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) }
        .map(|h| h.0 as usize as u64)
        .unwrap_or(0);
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    Some(Win32WindowRecord {
        hwnd: hwnd.0 as usize as u64,
        pid,
        owner,
        title: window_title(hwnd),
        bounds: Rect {
            x: f64::from(rc.left),
            y: f64::from(rc.top),
            width: f64::from((rc.right - rc.left).max(0)),
            height: f64::from((rc.bottom - rc.top).max(0)),
        },
        style,
        ex_style,
        visible: unsafe { IsWindowVisible(hwnd) }.as_bool(),
        iconic: unsafe { IsIconic(hwnd) }.as_bool(),
        cloaked: is_dwm_cloaked(hwnd),
    })
}

fn popup_listing_title(hwnd: HWND) -> Option<String> {
    let cand = window_record(hwnd)?;
    if cand.owner == 0 {
        return None;
    }
    let owner = window_record(hwnd_from_u64(cand.owner).ok()?)?;
    is_listable_owned_popup(&owner, &cand).then(|| format!("{} · popup", owner.title))
}

struct PopupsAboveState {
    found_main: bool,
    main: usize,
    pid: u32,
    above: Vec<Win32WindowRecord>,
}

unsafe extern "system" fn enum_popups_above_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut PopupsAboveState) };
    if hwnd.0 as usize == state.main {
        state.found_main = true;
        // `EnumWindows` walks top-level windows front-to-back: everything after `main` is below it.
        return BOOL(0);
    }
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    let mut pid: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == state.pid
        && let Some(rec) = window_record(hwnd)
    {
        state.above.push(rec);
    }
    BOOL(1)
}

/// Returns `(main_bounds, popups_front_to_back)` for visible same-process popups / menus /
/// dropdowns stacked above `main_hwnd_u64` (e.g. the WeChat 4.x `+` menu), which per-window
/// WGC/`PrintWindow` capture and `PostMessageW` routing would otherwise miss.
pub fn same_app_popups_above(main_hwnd_u64: u64) -> Option<(Rect, Vec<Win32WindowRecord>)> {
    let main_hwnd = hwnd_from_u64(main_hwnd_u64).ok()?;
    let main = window_record(main_hwnd)?;
    if main.pid == 0 {
        return None;
    }
    let mut state = PopupsAboveState {
        found_main: false,
        main: main_hwnd.0 as usize,
        pid: main.pid,
        above: Vec::new(),
    };
    let ptr = &mut state as *mut PopupsAboveState as isize;
    // SAFETY: Synchronous enumeration on the calling stack; early stop returns FALSE (ignored).
    let tid = unsafe { GetWindowThreadProcessId(main_hwnd, None) };
    let desktop = unsafe { GetThreadDesktop(tid) }.ok()?;
    let _ = unsafe { EnumDesktopWindows(Some(desktop), Some(enum_popups_above_proc), LPARAM(ptr)) };
    if !state.found_main {
        return None;
    }
    let (app_stem, _) = process_image_name(main.pid);
    let overlays = select_popup_overlays(&main, &state.above, &app_stem);
    Some((main.bounds, overlays))
}

/// Only deliver to the window visible at this point in the grounded observation.
pub fn observed_input_window(
    main: u64,
    pt: Point,
    key: Option<&str>,
) -> Result<u64, PlatformError> {
    let (_, overlays) = same_app_popups_above(main)
        .ok_or_else(|| PlatformError::NotFound("target window unavailable; re-observe".into()))?;
    let live = topmost_popup_containing(&overlays, pt).map(|r| r.hwnd);
    crate::windows_logic::validate_popup_recipient(main, key, live).ok_or_else(|| {
        PlatformError::ObservationChanged("popup at the observed point changed; re-observe".into())
    })
}

pub fn list_windows_on_desktop(
    desktop_name: &str,
    workspace_id: &str,
) -> Result<Vec<WindowInfo>, PlatformError> {
    let wide = to_wide(desktop_name);
    let hdesk = unsafe {
        OpenDesktopW(
            PCWSTR(wide.as_ptr()),
            Default::default(),
            false,
            DESKTOP_ENUMERATE_U32 | DESKTOP_READOBJECTS_U32,
        )
    }
    .map_err(|e| PlatformError::Internal(format!("OpenDesktopW failed: {e}")))?;

    let mut state = EnumState {
        own_pid: std::process::id(),
        fg_hwnd: 0,
        filter_lc: None,
        workspace_id: Some(workspace_id.to_string()),
        out: Vec::new(),
    };
    let ptr = &mut state as *mut EnumState as isize;
    let res = unsafe { EnumDesktopWindows(Some(hdesk), Some(enum_window_proc), LPARAM(ptr)) };
    unsafe {
        let _ = CloseDesktop(hdesk);
    }
    res.map_err(|e| PlatformError::Internal(format!("EnumDesktopWindows failed: {e}")))?;
    Ok(state.out)
}

pub fn list_apps() -> Result<Vec<AppInfo>, PlatformError> {
    let wins = list_windows(None)?;
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for w in wins {
        if let TargetId::DesktopWindow { app_id, pid, .. } = w.target
            && seen.insert(pid)
        {
            apps.push(AppInfo {
                app_id,
                name: w.app_name,
                pid,
                is_running: true,
            });
        }
    }
    Ok(apps)
}

#[derive(Debug, Clone)]
pub struct ProcessTokenInfo {
    pub integrity_rid: u32,
    pub integrity_label: &'static str,
    pub ui_access: bool,
}

fn read_process_token_info(process: HANDLE) -> Result<ProcessTokenInfo, PlatformError> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }
        .map_err(|e| PlatformError::Internal(format!("OpenProcessToken failed: {e}")))?;

    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed) };
    let mut integrity_rid = SECURITY_MANDATORY_MEDIUM_RID;
    if needed > 0 {
        let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
        let mut buf = vec![0u64; words];
        if unsafe {
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .is_ok()
            && (needed as usize) >= std::mem::size_of::<TOKEN_MANDATORY_LABEL>()
        {
            let tml = unsafe { &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
            let sid = tml.Label.Sid;
            if !sid.0.is_null() {
                let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
                if !count_ptr.is_null() {
                    let count = unsafe { *count_ptr };
                    if count > 0 {
                        let rid_ptr = unsafe { GetSidSubAuthority(sid, u32::from(count - 1)) };
                        if !rid_ptr.is_null() {
                            integrity_rid = unsafe { *rid_ptr };
                        }
                    }
                }
            }
        }
    }

    let mut ui_access_val = 0u32;
    let mut ui_len = std::mem::size_of::<u32>() as u32;
    let ui_access = unsafe {
        GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut ui_access_val as *mut u32).cast()),
            ui_len,
            &mut ui_len,
        )
    }
    .is_ok()
        && ui_access_val != 0;

    let _ = unsafe { CloseHandle(token) };
    Ok(ProcessTokenInfo {
        integrity_rid,
        integrity_label: integrity_label(integrity_rid),
        ui_access,
    })
}

pub fn current_process_token_info() -> ProcessTokenInfo {
    let cur = unsafe { GetCurrentProcess() };
    read_process_token_info(cur).unwrap_or(ProcessTokenInfo {
        integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
        integrity_label: integrity_label(SECURITY_MANDATORY_MEDIUM_RID),
        ui_access: false,
    })
}

/// Pre-flight UIPI check so high-integrity targets fail explicitly instead of silently dropping `PostMessageW`.
pub fn check_uipi_access(hwnd_u64: u64) -> Result<(), PlatformError> {
    let hwnd = hwnd_from_u64(hwnd_u64)?;
    let mut pid: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return Ok(());
    }
    let Ok(proc_h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return Ok(());
    };
    let target_info = read_process_token_info(proc_h);
    let _ = unsafe { CloseHandle(proc_h) };
    let Ok(target) = target_info else {
        return Ok(());
    };
    let caller = current_process_token_info();
    evaluate_uipi_access(caller.integrity_rid, caller.ui_access, target.integrity_rid)
        .map_err(PlatformError::BackgroundDeliveryUnsupported)
}

#[derive(Debug, Clone)]
pub struct WindowsDisplayReport {
    pub active_displays: usize,
    pub iddcx_virtual_detected: bool,
    pub adapters: Vec<String>,
}

pub fn probe_display_topology() -> WindowsDisplayReport {
    let mut active_displays = 0usize;
    let mut iddcx_virtual_detected = false;
    let mut adapters = Vec::new();
    let mut dev_num = 0u32;

    loop {
        let mut dd = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplayDevicesW(
                PCWSTR::null(),
                dev_num,
                &mut dd,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        };
        if !ok.as_bool() {
            break;
        }
        let dev_str_len = dd
            .DeviceString
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(dd.DeviceString.len());
        let dev_id_len = dd
            .DeviceID
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(dd.DeviceID.len());
        let dev_str = String::from_utf16_lossy(&dd.DeviceString[..dev_str_len]);
        let dev_id = String::from_utf16_lossy(&dd.DeviceID[..dev_id_len]);
        if (dd.StateFlags.0 & DISPLAY_DEVICE_ACTIVE.0) != 0 {
            active_displays += 1;
        }
        if is_iddcx_virtual_adapter(&dev_str, &dev_id) {
            iddcx_virtual_detected = true;
        }
        if !dev_str.is_empty() && !adapters.contains(&dev_str) {
            adapters.push(dev_str);
        }
        dev_num = dev_num.saturating_add(1);
        if dev_num > 64 {
            break;
        }
    }

    WindowsDisplayReport {
        active_displays,
        iddcx_virtual_detected,
        adapters,
    }
}

pub fn capture_window_print_window_rgba(hwnd_u64: u64) -> Result<(Vec<u8>, u32, u32), PlatformError> {
    let hwnd = hwnd_from_u64(hwnd_u64)?;
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return Err(PlatformError::WindowMinimized);
    }
    let mut rc = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rc) }
        .map_err(|e| PlatformError::Internal(format!("GetWindowRect failed: {e}")))?;
    let w = (rc.right - rc.left).max(0) as u32;
    let h = (rc.bottom - rc.top).max(0) as u32;
    if w < 2 || h < 2 {
        return Err(PlatformError::WindowMinimized);
    }

    // SAFETY: Creates off-screen 32bpp DIB section and renders full window contents via `PrintWindow`.
    let raw_rgba = unsafe {
        let mem_dc = CreateCompatibleDC(None);
        if mem_dc.0.is_null() {
            return Err(PlatformError::Internal("CreateCompatibleDC failed".into()));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let Ok(bmp) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            let _ = DeleteDC(mem_dc);
            return Err(PlatformError::Internal("CreateDIBSection failed".into()));
        };
        let prev = SelectObject(mem_dc, HGDIOBJ(bmp.0));
        let printed = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT_VAL));
        let len = (w as usize) * (h as usize) * 4;
        let mut rgba = Vec::new();
        if printed.as_bool() && !bits.is_null() {
            let src = std::slice::from_raw_parts(bits as *const u8, len);
            let layered = (GetWindowLongW(hwnd, GWL_EXSTYLE) as u32)
                & windows::Win32::UI::WindowsAndMessaging::WS_EX_LAYERED.0
                != 0;
            rgba.resize(len, 0);
            crate::windows_logic::copy_bgra_as_rgba(src, &mut rgba, layered);
        }
        SelectObject(mem_dc, prev);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem_dc);
        if rgba.is_empty() {
            return Err(PlatformError::Internal("PrintWindow returned empty frame".into()));
        }
        rgba
    };

    Ok((raw_rgba, w, h))
}

pub fn capture_window_print_window(
    hwnd_u64: u64,
    crop: Option<Rect>,
    include_raw_rgba: bool,
) -> Result<super::wgc::EncodedCapture, PlatformError> {
    let (raw_rgba, w, h) = capture_window_print_window_rgba(hwnd_u64)?;
    super::wgc::encode_rgba_with_options(
        Arc::new(raw_rgba),
        w,
        h,
        crop,
        include_raw_rgba,
        false,
    )
}

fn screen_to_client_lparam(hwnd: HWND, pt: Point) -> Result<LPARAM, PlatformError> {
    let mut p = POINT {
        x: pt.x.round() as i32,
        y: pt.y.round() as i32,
    };
    let ok = unsafe { ScreenToClient(hwnd, &mut p) };
    if !ok.as_bool() {
        return Err(PlatformError::Internal(
            "ScreenToClient failed for target window".into(),
        ));
    }
    let packed = ((p.x as i16 as u16) as isize) | (((p.y as i16 as u16) as isize) << 16);
    Ok(LPARAM(packed))
}

pub fn post_click(
    hwnd_u64: u64,
    pt: Point,
    button: MouseButton,
    count: u8,
    hold_ms: u64,
) -> Result<String, PlatformError> {
    check_uipi_access(hwnd_u64)?;
    let top_hwnd = hwnd_from_u64(hwnd_u64)?;
    let hwnd = if window_class_name(top_hwnd).starts_with("Chrome_WidgetWin_") {
        resolve_child_input_hwnd(top_hwnd, pt)
    } else if let Some(render_hwnd) = find_chrome_render_hwnd(top_hwnd, Some(pt)) {
        render_hwnd
    } else {
        top_hwnd
    };
    let target_class = window_class_name(hwnd);
    let lp = screen_to_client_lparam(hwnd, pt)?;
    let _ = unsafe { PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), lp) };

    let (down_msg, up_msg, dbl_msg, btn_flag) = match button {
        MouseButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, Some(WM_LBUTTONDBLCLK), 0x0001usize),
        MouseButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, None, 0x0002usize),
        MouseButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, None, 0x0010usize),
    };

    for idx in 1..=count.clamp(1, 3) {
        let msg = if idx == 2
            && let Some(dbl) = dbl_msg
        {
            dbl
        } else {
            down_msg
        };
        unsafe { PostMessageW(Some(hwnd), msg, WPARAM(btn_flag), lp) }
            .map_err(|e| PlatformError::Internal(format!("PostMessageW down failed: {e}")))?;
        thread::sleep(Duration::from_millis(hold_ms.clamp(15, 300)));
        unsafe { PostMessageW(Some(hwnd), up_msg, WPARAM(0), lp) }
            .map_err(|e| PlatformError::Internal(format!("PostMessageW up failed: {e}")))?;
    }
    Ok(target_class)
}

pub fn post_drag(
    hwnd_u64: u64,
    from: Point,
    to: Point,
    steps: u16,
) -> Result<String, PlatformError> {
    check_uipi_access(hwnd_u64)?;
    let top_hwnd = hwnd_from_u64(hwnd_u64)?;
    let hwnd = if window_class_name(top_hwnd).starts_with("Chrome_WidgetWin_") {
        resolve_child_input_hwnd(top_hwnd, from)
    } else if let Some(render_hwnd) = find_chrome_render_hwnd(top_hwnd, Some(from)) {
        render_hwnd
    } else {
        top_hwnd
    };
    let target_class = window_class_name(hwnd);
    let lp_start = screen_to_client_lparam(hwnd, from)?;
    unsafe { PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), lp_start) }
        .map_err(|e| PlatformError::Internal(e.to_string()))?;
    unsafe { PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(MK_LBUTTON_U16), lp_start) }
        .map_err(|e| PlatformError::Internal(e.to_string()))?;
    thread::sleep(Duration::from_millis(16));

    let n = steps.clamp(4, 60) as usize;
    for i in 1..=n {
        let t = (i as f64) / (n as f64);
        let e = if t < 0.5 {
            4.0 * t * t * t
        } else {
            1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
        };
        let pt = Point {
            x: from.x + (to.x - from.x) * e,
            y: from.y + (to.y - from.y) * e,
        };
        if let Ok(lp) = screen_to_client_lparam(hwnd, pt) {
            let _ = unsafe { PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(MK_LBUTTON_U16), lp) };
        }
        thread::sleep(Duration::from_millis(8));
    }

    let lp_end = screen_to_client_lparam(hwnd, to)?;
    unsafe { PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), lp_end) }
        .map_err(|e| PlatformError::Internal(e.to_string()))?;
    Ok(target_class)
}

pub fn post_text(hwnd_u64: u64, text: &str) -> Result<String, PlatformError> {
    check_uipi_access(hwnd_u64)?;
    let top_hwnd = hwnd_from_u64(hwnd_u64)?;
    let hwnd = find_chrome_render_hwnd(top_hwnd, None).unwrap_or(top_hwnd);
    let target_class = window_class_name(hwnd);
    for unit in text.encode_utf16() {
        unsafe { PostMessageW(Some(hwnd), WM_CHAR, WPARAM(usize::from(unit)), LPARAM(1)) }
            .map_err(|e| PlatformError::Internal(format!("WM_CHAR PostMessageW failed: {e}")))?;
        thread::sleep(Duration::from_millis(2));
    }
    Ok(target_class)
}

pub fn post_key_sequence(hwnd_u64: u64, keys: &str) -> Result<String, PlatformError> {
    check_uipi_access(hwnd_u64)?;
    let top_hwnd = hwnd_from_u64(hwnd_u64)?;
    let hwnd = find_chrome_render_hwnd(top_hwnd, None).unwrap_or(top_hwnd);
    let target_class = window_class_name(hwnd);
    for token in keys.split_whitespace() {
        let parts: Vec<&str> = token.split('+').collect();
        let main_key = parts.last().copied().unwrap_or("");
        let mut mods = Vec::new();
        for m in &parts[..parts.len().saturating_sub(1)] {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods.push(VK_CONTROL.0 as usize),
                "alt" | "option" => mods.push(VK_MENU.0 as usize),
                "shift" => mods.push(VK_SHIFT.0 as usize),
                _ => {}
            }
        }
        let vk = map_vk(main_key)
            .ok_or_else(|| PlatformError::Internal(format!("unsupported Win32 key `{main_key}`")))?;
        struct ModReleaseGuard {
            hwnd: HWND,
            pressed: Vec<usize>,
        }
        impl Drop for ModReleaseGuard {
            fn drop(&mut self) {
                for &m in self.pressed.iter().rev() {
                    let _ = unsafe { PostMessageW(Some(self.hwnd), WM_KEYUP, WPARAM(m), LPARAM(0)) };
                }
            }
        }
        let mut mod_guard = ModReleaseGuard {
            hwnd,
            pressed: Vec::with_capacity(mods.len()),
        };
        for &m in &mods {
            unsafe { PostMessageW(Some(hwnd), WM_KEYDOWN, WPARAM(m), LPARAM(0)) }
                .map_err(|e| PlatformError::Internal(e.to_string()))?;
            mod_guard.pressed.push(m);
        }
        unsafe { PostMessageW(Some(hwnd), WM_KEYDOWN, WPARAM(vk), LPARAM(1)) }
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        thread::sleep(Duration::from_millis(10));
        if let Err(e) = unsafe { PostMessageW(Some(hwnd), WM_KEYUP, WPARAM(vk), LPARAM(0)) } {
            // A transient menu can destroy its HWND while processing a standalone Escape.
            // The key-down succeeded; Windows has no receiver left for the matching key-up.
            if vk == usize::from(VK_ESCAPE.0)
                && keys.trim().eq_ignore_ascii_case(main_key)
                && e.code()
                    == windows::core::HRESULT::from_win32(
                        windows::Win32::Foundation::ERROR_INVALID_WINDOW_HANDLE.0,
                    )
                && !unsafe { IsWindow(Some(hwnd)) }.as_bool()
            {
                return Ok(target_class);
            }
            return Err(PlatformError::Internal(e.to_string()));
        }
        drop(mod_guard);
    }
    Ok(target_class)
}

pub fn post_scroll(hwnd_u64: u64, pt: Point, dx: i32, dy: i32) -> Result<String, PlatformError> {
    check_uipi_access(hwnd_u64)?;
    let top_hwnd = hwnd_from_u64(hwnd_u64)?;
    let target_hwnd = resolve_child_input_hwnd(top_hwnd, pt);
    let target_class = window_class_name(target_hwnd);

    // Refresh Chromium/child hover hit-test at `pt` without moving the physical cursor.
    if let Ok(lp_client) = screen_to_client_lparam(target_hwnd, pt) {
        let _ = unsafe { PostMessageW(Some(target_hwnd), WM_MOUSEMOVE, WPARAM(0), lp_client) };
    }

    // WM_MOUSEWHEEL / WM_MOUSEHWHEEL carry physical screen coordinates in lParam.
    let lp_screen = LPARAM(
        ((pt.x.round() as i16 as u16) as isize) | (((pt.y.round() as i16 as u16) as isize) << 16),
    );
    let v_pulses = split_wheel_pulses(dy);
    for (idx, pulse) in v_pulses.iter().enumerate() {
        let delta = (*pulse as u16) as usize;
        unsafe { PostMessageW(Some(target_hwnd), WM_MOUSEWHEEL, WPARAM(delta << 16), lp_screen) }
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        if idx + 1 < v_pulses.len() {
            thread::sleep(Duration::from_millis(5));
        }
    }
    let h_pulses = split_wheel_pulses(dx);
    for (idx, pulse) in h_pulses.iter().enumerate() {
        let delta = (*pulse as u16) as usize;
        unsafe { PostMessageW(Some(target_hwnd), WM_MOUSEHWHEEL, WPARAM(delta << 16), lp_screen) }
            .map_err(|e| PlatformError::Internal(e.to_string()))?;
        if idx + 1 < h_pulses.len() {
            thread::sleep(Duration::from_millis(5));
        }
    }

    let cls_note = if target_class.is_empty() {
        "HWND".to_string()
    } else {
        target_class
    };
    Ok(format!("scroll delivered via PostMessageW -> {cls_note}"))
}

unsafe fn write_clipboard_bytes(fmt: u32, data: &[u8]) -> Result<(), PlatformError> {
    if data.is_empty() {
        return Ok(());
    }
    let hg = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) }
        .map_err(|e| PlatformError::Internal(format!("GlobalAlloc failed: {e}")))?;
    let dst = unsafe { GlobalLock(hg) } as *mut u8;
    if dst.is_null() {
        let _ = unsafe { GlobalFree(Some(hg)) };
        return Err(PlatformError::Internal("GlobalLock failed".into()));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        let _ = GlobalUnlock(hg);
    }
    if let Err(e) = unsafe { SetClipboardData(fmt, Some(HANDLE(hg.0))) } {
        let _ = unsafe { GlobalFree(Some(hg)) };
        return Err(PlatformError::Internal(format!(
            "SetClipboardData({fmt}) failed: {e}"
        )));
    }
    Ok(())
}

unsafe fn write_clipboard_utf16(wide: &[u16]) -> Result<(), PlatformError> {
    let bytes = wide
        .len()
        .checked_mul(2)
        .ok_or_else(|| PlatformError::Internal("clipboard text size overflow".into()))?;
    let mut raw = Vec::with_capacity(bytes);
    for &unit in wide {
        raw.extend_from_slice(&unit.to_le_bytes());
    }
    unsafe { write_clipboard_bytes(CF_UNICODETEXT_U32, &raw) }
}

unsafe fn restore_clipboard_formats(formats: &[(u32, Vec<u8>)]) {
    let _ = unsafe { EmptyClipboard() };
    for (fmt, data) in formats {
        let _ = unsafe { write_clipboard_bytes(*fmt, data) };
    }
}

struct ClipboardRestoreGuard {
    hwnd: HWND,
    seq_after_write: u32,
    prev_formats: Vec<(u32, Vec<u8>)>,
    armed: bool,
}

impl ClipboardRestoreGuard {
    fn restore_now(&mut self) -> bool {
        if !self.armed {
            return false;
        }
        self.armed = false;
        unsafe {
            if GetClipboardSequenceNumber() != self.seq_after_write
                || OpenClipboard(Some(self.hwnd)).is_err()
            {
                return false;
            }
            restore_clipboard_formats(&self.prev_formats);
            let _ = CloseClipboard();
            true
        }
    }
}

impl Drop for ClipboardRestoreGuard {
    fn drop(&mut self) {
        let _ = self.restore_now();
    }
}

pub fn clipboard_safe_paste(hwnd_u64: u64, text: &str) -> Result<bool, PlatformError> {
    check_uipi_access(hwnd_u64)?;
    let hwnd = hwnd_from_u64(hwnd_u64)?;
    let wide = to_wide(text);
    let _cb_guard = CLIPBOARD_OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: Snapshots HGLOBAL clipboard formats (including text companion/registered formats,
    // DIB screenshots, and HDROP file lists) up to `MAX_WIN32_CLIPBOARD_BACKUP_BYTES`, refuses
    // unsupported non-HGLOBAL formats, posts `WM_PASTE`, and guarantees restoration via RAII guard
    // if the clipboard sequence number is unchanged.
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return Err(PlatformError::Internal("OpenClipboard failed".into()));
        }

        let mut formats = Vec::new();
        let mut fmt = EnumClipboardFormats(0);
        while fmt != 0 {
            formats.push(fmt);
            fmt = EnumClipboardFormats(fmt);
        }

        for &f in &formats {
            if classify_win32_clipboard_format(f, &formats)
                == Win32ClipboardFormatDisposition::Unsupported
            {
                let _ = CloseClipboard();
                return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
                    "clipboard contains unsupported format {f}; refusing to overwrite user clipboard for paste"
                )));
            }
        }

        let mut prev_formats: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut total_bytes = 0usize;
        for &f in &formats {
            if classify_win32_clipboard_format(f, &formats)
                != Win32ClipboardFormatDisposition::SnapshotHglobal
            {
                continue;
            }
            let is_registered = f >= 0xC000;
            let Ok(h) = GetClipboardData(f) else {
                if is_registered {
                    continue;
                }
                let _ = CloseClipboard();
                return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
                    "failed to snapshot clipboard format {f}; refusing to overwrite user clipboard for paste"
                )));
            };
            let hg = HGLOBAL(h.0);
            let size = GlobalSize(hg);
            if size == 0 {
                if is_registered {
                    continue;
                }
                let _ = CloseClipboard();
                return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
                    "empty or non-HGLOBAL clipboard format {f}; refusing to overwrite user clipboard for paste"
                )));
            }
            let Some(next_total) = total_bytes.checked_add(size) else {
                let _ = CloseClipboard();
                return Err(PlatformError::BackgroundDeliveryUnsupported(
                    "clipboard backup size overflow; refusing to overwrite user clipboard for paste"
                        .into(),
                ));
            };
            if next_total > MAX_WIN32_CLIPBOARD_BACKUP_BYTES {
                let _ = CloseClipboard();
                return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
                    "clipboard exceeds {} byte backup cap; refusing to overwrite user clipboard for paste",
                    MAX_WIN32_CLIPBOARD_BACKUP_BYTES
                )));
            }
            let ptr = GlobalLock(hg) as *const u8;
            if ptr.is_null() {
                if is_registered {
                    continue;
                }
                let _ = CloseClipboard();
                return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
                    "failed to lock clipboard format {f}; refusing to overwrite user clipboard for paste"
                )));
            }
            let data = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(hg);
            total_bytes = next_total;
            prev_formats.push((f, data));
        }

        if !formats.is_empty() && prev_formats.is_empty() {
            let _ = CloseClipboard();
            return Err(PlatformError::BackgroundDeliveryUnsupported(
                "clipboard contains only unreadable formats; refusing to overwrite user clipboard for paste"
                    .into(),
            ));
        }

        let _ = EmptyClipboard();
        if let Err(err) = write_clipboard_utf16(&wide) {
            restore_clipboard_formats(&prev_formats);
            let _ = CloseClipboard();
            return Err(err);
        }
        let seq_after_write = GetClipboardSequenceNumber();
        let _ = CloseClipboard();

        let mut restore_guard = ClipboardRestoreGuard {
            hwnd,
            seq_after_write,
            prev_formats,
            armed: true,
        };

        PostMessageW(Some(hwnd), WM_PASTE, WPARAM(0), LPARAM(0))
            .map_err(|e| PlatformError::Internal(format!("WM_PASTE failed: {e}")))?;
        thread::sleep(Duration::from_millis(80));

        Ok(restore_guard.restore_now())
    }
}

fn count_interactive_uia_nodes(nodes: &[UiNode], depth: usize) -> usize {
    let mut count = 0usize;
    for node in nodes {
        if depth >= 1
            && (node.is_interactive()
                || node.name.as_deref().is_some_and(|s| !s.trim().is_empty()))
        {
            count += 1;
        }
        count += count_interactive_uia_nodes(&node.children, depth + 1);
    }
    count
}

fn max_ref_num(nodes: &[UiNode]) -> u32 {
    let mut max_n = 0u32;
    for n in nodes {
        if let Some(rest) = n.ref_id.strip_prefix('e')
            && let Ok(num) = rest.parse::<u32>()
        {
            max_n = max_n.max(num);
        }
        max_n = max_n.max(max_ref_num(&n.children));
    }
    max_n
}

fn append_ocr_group(
    tree: &mut UiTree,
    mut ocr_nodes: Vec<UiNode>,
    engine_label: &str,
    regions: &[anycu_core::CapturedRegion],
) {
    let mut next_id = max_ref_num(&tree.roots) + 1;
    let group_ref = format!("e{next_id}");
    next_id += 1;
    for node in &mut ocr_nodes {
        if let Some(key) = node
            .bounds
            .and_then(|r| anycu_core::CapturedRegion::key_at(regions, r.center()))
        {
            node.backend_key = Some(key.to_owned());
        }
        node.ref_id = format!("e{next_id}");
        next_id += 1;
    }
    let group = UiNode {
        ref_id: group_ref,
        role: "Group".into(),
        name: Some("OCR_TEXT".into()),
        value: None,
        description: Some(format!("{engine_label} offline text nodes")),
        url: None,
        identifier: Some("anycu.ocr".into()),
        placeholder: None,
        bounds: None,
        enabled: true,
        focused: false,
        checked: None,
        actions: Vec::new(),
        children: ocr_nodes,
        backend_key: Some("ocr".into()),
    };
    if let Some(root) = tree.roots.first_mut() {
        root.children.push(group);
    } else {
        tree.roots.push(group);
    }
}

pub fn observe_window_with_options_sync(
    hwnd_u64: u64,
    mode: anycu_core::ObservationMode,
    crop: Option<Rect>,
    include_raw_rgba: bool,
    options: DesktopObserveOptions,
    allow_wgc: bool,
) -> Result<DesktopObserveData, PlatformError> {
    observe_window_with_mode_sync(
        hwnd_u64,
        mode,
        crop,
        include_raw_rgba,
        options,
        allow_wgc,
        false,
    )
}

/// Runs observation serially on the calling thread so isolated `DesktopWorker` threads
/// keep their `SetThreadDesktop` assignment for both UIA and `PrintWindow`.
pub(crate) fn observe_window_on_current_thread_sync(
    hwnd_u64: u64,
    mode: anycu_core::ObservationMode,
    crop: Option<Rect>,
    include_raw_rgba: bool,
    options: DesktopObserveOptions,
    allow_wgc: bool,
) -> Result<DesktopObserveData, PlatformError> {
    observe_window_with_mode_sync(
        hwnd_u64,
        mode,
        crop,
        include_raw_rgba,
        options,
        allow_wgc,
        true,
    )
}

fn observe_window_with_mode_sync(
    hwnd_u64: u64,
    mode: anycu_core::ObservationMode,
    crop: Option<Rect>,
    include_raw_rgba: bool,
    options: DesktopObserveOptions,
    allow_wgc: bool,
    same_thread: bool,
) -> Result<DesktopObserveData, PlatformError> {
    ensure_per_monitor_v2_dpi_awareness();
    let locked = is_workstation_locked();
    let max_width = if crop.is_none() && options.fast_jpeg {
        Some(1280)
    } else if crop.is_none() {
        Some(1600)
    } else {
        None
    };
    let want_auto_ocr = !locked
        && match (mode, options.include_ocr) {
            (anycu_core::ObservationMode::Tree, Some(true)) => true,
            (anycu_core::ObservationMode::Full, Some(false)) => false,
            (anycu_core::ObservationMode::Full, _) => true,
            _ => false,
        };
    let need_rgba = include_raw_rgba || want_auto_ocr;

    let mut ax_ms: Option<u64> = None;
    let mut capture_ms: Option<u64> = None;
    let mut tree: Option<UiTree> = None;
    let mut geometry = None;
    let mut window_minimized = false;
    let (png_bytes, image_mime, mut rgba_bytes, mut width, mut height) = match mode {
        anycu_core::ObservationMode::Full if !locked => {
            let (tree_res, cap_res, t_ax_done, t_cap_done) = if same_thread {
                let t0 = Instant::now();
                let tr = super::uia::observe_uia_tree(hwnd_u64);
                let ax_d = t0.elapsed().as_millis() as u64;
                let t1 = Instant::now();
                let cr = super::wgc::capture_with_popups_or_fallback_rgba(
                    hwnd_u64, max_width, allow_wgc,
                )
                .and_then(|capture| capture.encode(crop, need_rgba, options.fast_jpeg));
                let cap_d = t1.elapsed().as_millis() as u64;
                (tr, cr, ax_d, cap_d)
            } else {
                std::thread::scope(|s| {
                    let ax_h = s.spawn(|| {
                        let t0 = Instant::now();
                        let r = super::uia::observe_uia_tree(hwnd_u64);
                        (r, t0.elapsed().as_millis() as u64)
                    });
                    let cap_h = s.spawn(|| {
                        let t0 = Instant::now();
                        let r = super::wgc::capture_with_popups_or_fallback_rgba(
                            hwnd_u64, max_width, allow_wgc,
                        )
                        .and_then(|capture| capture.encode(crop, need_rgba, options.fast_jpeg));
                        (r, t0.elapsed().as_millis() as u64)
                    });
                    let (tr, ax_d) = ax_h.join().map_err(|_| {
                        PlatformError::Internal("UIA observe thread panicked".into())
                    })?;
                    let (cr, cap_d) = cap_h.join().map_err(|_| {
                        PlatformError::Internal("capture thread panicked".into())
                    })?;
                    Ok::<_, PlatformError>((tr, cr, ax_d, cap_d))
                })?
            };
            ax_ms = Some(t_ax_done);
            tree = Some(tree_res?);
            match cap_res {
                Ok((cap, frame)) => {
                    geometry = Some(frame);
                    if cap.width > 0 && cap.height > 0 {
                        capture_ms = Some(t_cap_done);
                    }
                    (
                        Some(cap.bytes),
                        Some(cap.mime.to_string()),
                        cap.raw_rgba,
                        cap.width,
                        cap.height,
                    )
                }
                Err(e) => {
                    window_minimized = matches!(e, PlatformError::WindowMinimized);
                    tracing::debug!("WGC/PrintWindow fallback during full observe: {e}");
                    (None, None, None, 0, 0)
                }
            }
        }
        anycu_core::ObservationMode::Full => {
            let t_ax = Instant::now();
            tree = Some(super::uia::observe_uia_tree(hwnd_u64)?);
            ax_ms = Some(t_ax.elapsed().as_millis() as u64);
            (None, None, None, 0, 0)
        }
        anycu_core::ObservationMode::Tree => {
            let t_ax = Instant::now();
            tree = Some(super::uia::observe_uia_tree(hwnd_u64)?);
            ax_ms = Some(t_ax.elapsed().as_millis() as u64);
            let t_cap = Instant::now();
            if want_auto_ocr {
                match super::wgc::capture_with_popups_or_fallback_rgba(
                    hwnd_u64,
                    Some(1600),
                    allow_wgc,
                ) {
                    Ok(capture) => {
                        capture_ms = Some(t_cap.elapsed().as_millis() as u64);
                        let (rgba_arc, w, h) = capture.frame;
                        geometry = Some(crate::CapturedFrame {
                            window: capture.window,
                            view: capture.window,
                            regions: capture.regions,
                        });
                        let buf =
                            Arc::try_unwrap(rgba_arc).unwrap_or_else(|shared| (*shared).clone());
                        (None, None, Some(buf), w, h)
                    }
                    Err(e) => {
                        window_minimized = matches!(e, PlatformError::WindowMinimized);
                        (None, None, None, 0, 0)
                    }
                }
            } else {
                (None, None, None, 0, 0)
            }
        }
        anycu_core::ObservationMode::Image => {
            let t_cap = Instant::now();
            let capture =
                super::wgc::capture_with_popups_or_fallback_rgba(hwnd_u64, max_width, allow_wgc)?;
            let (cap, frame) = capture.encode(crop, include_raw_rgba, options.fast_jpeg)?;
            geometry = Some(frame);
            capture_ms = Some(t_cap.elapsed().as_millis() as u64);
            (
                Some(cap.bytes),
                Some(cap.mime.to_string()),
                cap.raw_rgba,
                cap.width,
                cap.height,
            )
        }
    };

    let mut ocr_ms: Option<u64> = None;
    let mut ocr_nodes_count = 0usize;
    let mut ocr_cached = false;

    if want_auto_ocr
        && let (Some(t), Some(rgba)) = (tree.as_mut(), rgba_bytes.as_deref())
        && let Some(frame) = &geometry
        && width > 0
        && height > 0
    {
        let force_ocr = options.include_ocr == Some(true);
        let interactive_count = count_interactive_uia_nodes(&t.roots, 0);
        let sparse_canvas = main_canvas_lacks_uia_coverage(&t.roots, frame.window);
        if force_ocr || interactive_count < 6 || sparse_canvas {
            let t_ocr = Instant::now();
            if let Ok((ocr_nodes, engine_kind, was_cached)) =
                super::ocr::recognize_window_text_nodes_cached(
                    hwnd_u64, rgba, width, height, frame.view,
                )
            {
                ocr_ms = Some(t_ocr.elapsed().as_millis() as u64);
                ocr_nodes_count = ocr_nodes.len();
                ocr_cached = was_cached;
                if !ocr_nodes.is_empty() {
                    append_ocr_group(t, ocr_nodes, engine_kind.as_str(), &frame.regions);
                }
            }
        }
    }

    if !include_raw_rgba {
        rgba_bytes = None;
        if matches!(mode, anycu_core::ObservationMode::Tree) {
            width = 0;
            height = 0;
        }
    }

    Ok(DesktopObserveData {
        capture: geometry,
        tree,
        png_bytes,
        image_mime,
        rgba_bytes,
        width,
        height,
        screen_locked: locked,
        window_minimized,
        timings: Some(DesktopObserveTimings {
            ax_ms,
            capture_ms,
            ocr_ms,
            ocr_nodes: ocr_nodes_count,
            ocr_cached,
        }),
    })
}

pub fn observe_window_sync(
    hwnd_u64: u64,
    mode: anycu_core::ObservationMode,
    crop: Option<Rect>,
    include_raw_rgba: bool,
) -> Result<DesktopObserveData, PlatformError> {
    observe_window_with_options_sync(
        hwnd_u64,
        mode,
        crop,
        include_raw_rgba,
        DesktopObserveOptions::default(),
        true,
    )
}

fn map_vk(key: &str) -> Option<usize> {
    let lc = key.to_ascii_lowercase();
    let code = match lc.as_str() {
        "return" | "enter" => VK_RETURN.0 as usize,
        "tab" => VK_TAB.0 as usize,
        "space" => VK_SPACE.0 as usize,
        "backspace" => VK_BACK.0 as usize,
        "delete" => VK_DELETE.0 as usize,
        "esc" | "escape" => VK_ESCAPE.0 as usize,
        "left" | "arrowleft" => VK_LEFT.0 as usize,
        "right" | "arrowright" => VK_RIGHT.0 as usize,
        "up" | "arrowup" => VK_UP.0 as usize,
        "down" | "arrowdown" => VK_DOWN.0 as usize,
        _ if lc.len() == 1 => {
            let ch = lc.bytes().next().unwrap();
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase() as usize
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_logic::{CF_BITMAP_U32, CF_DIB_U32, CF_HDROP_U32};

    #[test]
    fn clipboard_format_classifier_matches_win32_backup_policy() {
        let formats = [CF_UNICODETEXT_U32, 0xC050, CF_DIB_U32, CF_BITMAP_U32, CF_HDROP_U32];
        assert_eq!(
            classify_win32_clipboard_format(CF_UNICODETEXT_U32, &formats),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );
        assert_eq!(
            classify_win32_clipboard_format(0xC050, &formats),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );
        assert_eq!(
            classify_win32_clipboard_format(CF_BITMAP_U32, &formats),
            Win32ClipboardFormatDisposition::SkipSynthesized
        );
        assert_eq!(
            classify_win32_clipboard_format(CF_HDROP_U32, &formats),
            Win32ClipboardFormatDisposition::SnapshotHglobal
        );
        assert_eq!(
            classify_win32_clipboard_format(CF_BITMAP_U32, &[CF_BITMAP_U32]),
            Win32ClipboardFormatDisposition::Unsupported
        );
    }
}
