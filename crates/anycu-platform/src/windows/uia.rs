//! Windows UI Automation (`IUIAutomationCacheRequest` single-RPC subtree snapshot + cached path
//! resolution + coordinate hit-test semantic invoke).

use anycu_core::{Point, Rect, UiNode, UiTree};
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationInvokePattern, IUIAutomationScrollPattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTogglePattern, IUIAutomationTreeWalker, IUIAutomationValuePattern,
    ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement, ScrollAmount_NoAmount,
    ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement, TreeScope_Subtree,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    UIA_HasKeyboardFocusPropertyId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_NamePropertyId, UIA_ScrollPatternId, UIA_SelectionItemPatternId, UIA_TogglePatternId,
    UIA_ValuePatternId,
};
use windows::core::{BSTR, Interface};

use crate::PlatformError;
use crate::windows::win32::hwnd_from_u64;
use crate::windows_logic::parse_uia_path;

const MAX_UIA_DEPTH: usize = 12;
const MAX_UIA_NODES: usize = 1200;

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn create_uia() -> Result<IUIAutomation, PlatformError> {
    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| PlatformError::Internal(format!("CoCreateInstance(CUIAutomation) failed: {e}")))
}

fn build_subtree_cache_request(uia: &IUIAutomation) -> Result<IUIAutomationCacheRequest, PlatformError> {
    let req = unsafe { uia.CreateCacheRequest() }
        .map_err(|e| PlatformError::Internal(format!("UIA CreateCacheRequest failed: {e}")))?;
    unsafe {
        let _ = req.AddProperty(UIA_ControlTypePropertyId);
        let _ = req.AddProperty(UIA_NamePropertyId);
        let _ = req.AddProperty(UIA_AutomationIdPropertyId);
        let _ = req.AddProperty(UIA_IsEnabledPropertyId);
        let _ = req.AddProperty(UIA_BoundingRectanglePropertyId);
        let _ = req.AddProperty(UIA_HasKeyboardFocusPropertyId);
        let _ = req.AddPattern(UIA_InvokePatternId);
        let _ = req.AddPattern(UIA_ValuePatternId);
        let _ = req.AddPattern(UIA_TogglePatternId);
        let _ = req.AddPattern(UIA_SelectionItemPatternId);
        let _ = req.SetTreeScope(TreeScope_Subtree);
        if let Ok(cond) = uia.ControlViewCondition() {
            let _ = req.SetTreeFilter(&cond);
        }
    }
    Ok(req)
}

fn control_type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50019 => "Tab",
        50020 => "Text",
        50021 => "ToolBar",
        50025 => "Tree",
        50032 => "Window",
        50033 => "Pane",
        _ => "Control",
    }
}

fn build_cached_uia_node(
    elem: &IUIAutomationElement,
    path: &str,
    depth: usize,
    counter: &mut usize,
) -> UiNode {
    let role_id = unsafe { elem.CachedControlType() }.map(|c| c.0).unwrap_or(0);
    let role = control_type_name(role_id).to_string();
    let name = unsafe { elem.CachedName() }
        .ok()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let identifier = unsafe { elem.CachedAutomationId() }
        .ok()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let enabled = unsafe { elem.CachedIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(true);
    let focused = unsafe { elem.CachedHasKeyboardFocus() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let bounds = unsafe { elem.CachedBoundingRectangle() }.ok().map(|r| Rect {
        x: r.left as f64,
        y: r.top as f64,
        width: (r.right - r.left).max(0) as f64,
        height: (r.bottom - r.top).max(0) as f64,
    });
    let vp_opt =
        unsafe { elem.GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }.ok();
    let value = vp_opt
        .as_ref()
        .and_then(|vp| unsafe { vp.CurrentValue() }.ok())
        .map(|v| v.to_string())
        .filter(|s| !s.is_empty());

    let mut actions = Vec::new();
    if unsafe { elem.GetCachedPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }.is_ok()
    {
        actions.push("Invoke".into());
    }
    if unsafe { elem.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }.is_ok()
    {
        actions.push("Toggle".into());
    }
    if unsafe {
        elem.GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
    }
    .is_ok()
    {
        actions.push("Select".into());
    }
    if vp_opt.is_some() {
        actions.push("SetValue".into());
    }

    let ref_id = format!("e{}", *counter);
    *counter += 1;

    let mut children = Vec::new();
    if depth < MAX_UIA_DEPTH
        && *counter < MAX_UIA_NODES
        && let Ok(arr) = unsafe { elem.GetCachedChildren() }
        && let Ok(len) = unsafe { arr.Length() }
    {
        for idx in 0..len {
            if *counter >= MAX_UIA_NODES {
                break;
            }
            if let Ok(child) = unsafe { arr.GetElement(idx) } {
                let child_path = format!("{path}.{idx}");
                children.push(build_cached_uia_node(&child, &child_path, depth + 1, counter));
            }
        }
    }

    UiNode {
        ref_id,
        role,
        name,
        value,
        description: None,
        url: None,
        identifier,
        placeholder: None,
        bounds,
        enabled,
        focused,
        checked: None,
        actions,
        children,
        backend_key: Some(path.to_string()),
    }
}

fn build_walker_fallback_node(
    elem: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    path: &str,
    depth: usize,
    counter: &mut usize,
) -> UiNode {
    let role_id = unsafe { elem.CurrentControlType() }.map(|c| c.0).unwrap_or(0);
    let role = control_type_name(role_id).to_string();
    let name = unsafe { elem.CurrentName() }
        .ok()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let identifier = unsafe { elem.CurrentAutomationId() }
        .ok()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let enabled = unsafe { elem.CurrentIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(true);
    let focused = unsafe { elem.CurrentHasKeyboardFocus() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let bounds = unsafe { elem.CurrentBoundingRectangle() }.ok().map(|r| Rect {
        x: r.left as f64,
        y: r.top as f64,
        width: (r.right - r.left).max(0) as f64,
        height: (r.bottom - r.top).max(0) as f64,
    });
    let value = unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
        .ok()
        .and_then(|vp| unsafe { vp.CurrentValue() }.ok())
        .map(|v| v.to_string())
        .filter(|s| !s.is_empty());

    let mut actions = Vec::new();
    if unsafe { elem.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }.is_ok()
    {
        actions.push("Invoke".into());
    }
    if unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }.is_ok()
    {
        actions.push("SetValue".into());
    }

    let ref_id = format!("e{}", *counter);
    *counter += 1;

    let mut children = Vec::new();
    if depth < MAX_UIA_DEPTH && *counter < MAX_UIA_NODES {
        let mut child_opt = unsafe { walker.GetFirstChildElement(elem) }.ok();
        let mut idx = 0usize;
        while let Some(child) = child_opt {
            if *counter >= MAX_UIA_NODES {
                break;
            }
            let child_path = format!("{path}.{idx}");
            children.push(build_walker_fallback_node(
                &child,
                walker,
                &child_path,
                depth + 1,
                counter,
            ));
            child_opt = unsafe { walker.GetNextSiblingElement(&child) }.ok();
            idx += 1;
        }
    }

    UiNode {
        ref_id,
        role,
        name,
        value,
        description: None,
        url: None,
        identifier,
        placeholder: None,
        bounds,
        enabled,
        focused,
        checked: None,
        actions,
        children,
        backend_key: Some(path.to_string()),
    }
}

pub fn observe_uia_tree(hwnd_u64: u64) -> Result<UiTree, PlatformError> {
    let _com = ComGuard::init();
    let hwnd = hwnd_from_u64(hwnd_u64)?;
    let uia = create_uia()?;

    // Fast path: single cross-process COM RPC fetching the entire ControlView subtree.
    if let Ok(cache_req) = build_subtree_cache_request(&uia)
        && let Ok(cached_root) = unsafe { uia.ElementFromHandleBuildCache(hwnd, &cache_req) }
    {
        let title = unsafe { cached_root.CachedName() }
            .map(|s| s.to_string())
            .unwrap_or_default();
        let mut counter = 1usize;
        let root = build_cached_uia_node(&cached_root, "r", 0, &mut counter);
        return Ok(UiTree {
            title,
            url: None,
            roots: vec![root],
        });
    }

    // Fallback: ControlViewWalker if target custom provider refuses subtree cache serialization.
    let root_elem = unsafe { uia.ElementFromHandle(hwnd) }
        .map_err(|e| PlatformError::NotFound(format!("UIA ElementFromHandle failed: {e}")))?;
    let walker = unsafe { uia.ControlViewWalker() }
        .map_err(|e| PlatformError::Internal(format!("UIA ControlViewWalker failed: {e}")))?;
    let title = unsafe { root_elem.CurrentName() }
        .map(|s| s.to_string())
        .unwrap_or_default();
    let mut counter = 1usize;
    let root = build_walker_fallback_node(&root_elem, &walker, "r", 0, &mut counter);
    Ok(UiTree {
        title,
        url: None,
        roots: vec![root],
    })
}

fn resolve_uia_by_path(
    hwnd_u64: u64,
    path: &str,
) -> Result<IUIAutomationElement, PlatformError> {
    let indices = parse_uia_path(path).map_err(PlatformError::NotFound)?;
    let hwnd = hwnd_from_u64(hwnd_u64)?;
    let uia = create_uia()?;
    let mut current = unsafe { uia.ElementFromHandle(hwnd) }
        .map_err(|e| PlatformError::NotFound(format!("UIA ElementFromHandle failed: {e}")))?;
    let walker = unsafe { uia.ControlViewWalker() }
        .map_err(|e| PlatformError::Internal(format!("UIA ControlViewWalker failed: {e}")))?;

    for target_idx in indices {
        let mut child_opt = unsafe { walker.GetFirstChildElement(&current) }.ok();
        for _ in 0..target_idx {
            child_opt = match child_opt {
                Some(c) => unsafe { walker.GetNextSiblingElement(&c) }.ok(),
                None => None,
            };
        }
        current = child_opt
            .ok_or_else(|| PlatformError::NotFound(format!("UIA node `{path}` vanished")))?;
    }
    Ok(current)
}

pub enum UiaActionKind<'a> {
    Click,
    SetValue(&'a str),
    Select(&'a str),
}

fn try_invoke_or_toggle(elem: &IUIAutomationElement) -> Result<(), PlatformError> {
    if let Ok(inv) =
        unsafe { elem.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
    {
        return unsafe { inv.Invoke() }
            .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()));
    }
    if let Ok(tog) =
        unsafe { elem.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }
    {
        return unsafe { tog.Toggle() }
            .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()));
    }
    Err(PlatformError::BackgroundDeliveryUnsupported(
        "element supports neither Invoke nor Toggle pattern".into(),
    ))
}

pub fn perform_uia_action(
    hwnd_u64: u64,
    path: &str,
    action: UiaActionKind<'_>,
) -> Result<(), PlatformError> {
    let _com = ComGuard::init();
    let elem = resolve_uia_by_path(hwnd_u64, path)?;
    match action {
        UiaActionKind::Click => try_invoke_or_toggle(&elem),
        UiaActionKind::SetValue(val) => {
            let vp =
                unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
                    .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))?;
            let bstr = BSTR::from(val);
            unsafe { vp.SetValue(&bstr) }
                .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))
        }
        UiaActionKind::Select(target_val) => {
            if let Ok(sel) = unsafe {
                elem.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
            } {
                return unsafe { sel.Select() }
                    .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()));
            }
            if let Ok(vp) =
                unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
            {
                let bstr = BSTR::from(target_val);
                return unsafe { vp.SetValue(&bstr) }
                    .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()));
            }
            let _ = Interface::as_raw(&elem);
            Err(PlatformError::BackgroundDeliveryUnsupported(
                "element does not support SelectionItem or Value pattern".into(),
            ))
        }
    }
}

/// Resolve membership before trying any pattern. A desktop-wide hit may belong to an
/// occluding application or a different top-level window of the same process.
fn ancestors_in_window(
    uia: &IUIAutomation,
    hwnd_u64: u64,
    mut element: IUIAutomationElement,
    limit: usize,
) -> Result<Vec<IUIAutomationElement>, PlatformError> {
    let hwnd = hwnd_from_u64(hwnd_u64)?;
    let root = unsafe { uia.ElementFromHandle(hwnd) }
        .map_err(|e| PlatformError::NotFound(e.to_string()))?;
    let walker =
        unsafe { uia.RawViewWalker() }.map_err(|e| PlatformError::Internal(e.to_string()))?;
    let mut candidates = Vec::new();
    for _ in 0..64 {
        if let Ok(native) = unsafe { element.CurrentNativeWindowHandle() }
            && !native.0.is_null()
            && native != hwnd
            && !unsafe { windows::Win32::UI::WindowsAndMessaging::IsChild(hwnd, native) }.as_bool()
        {
            break;
        }
        if candidates.len() < limit {
            candidates.push(element.clone());
        }
        if unsafe { uia.CompareElements(&element, &root) }.is_ok_and(|same| same.as_bool()) {
            return Ok(candidates);
        }
        let Ok(parent) = (unsafe { walker.GetParentElement(&element) }) else {
            break;
        };
        element = parent;
    }
    Ok(Vec::new())
}

/// Zero-focus coordinate semantic click: resolves element under screen coordinates `(pt.x, pt.y)`
/// via `ElementFromPointBuildCache` and walks up to 4 parent levels looking for `Invoke`/`Toggle`.
pub fn perform_uia_hit_test_invoke(hwnd_u64: u64, pt: Point) -> Result<(), PlatformError> {
    let _com = ComGuard::init();
    let uia = create_uia()?;
    let cache_req = unsafe { uia.CreateCacheRequest() }
        .map_err(|e| PlatformError::Internal(format!("UIA CreateCacheRequest failed: {e}")))?;
    unsafe {
        let _ = cache_req.AddPattern(UIA_InvokePatternId);
        let _ = cache_req.AddPattern(UIA_TogglePatternId);
    }

    let screen_pt = POINT {
        x: pt.x.round() as i32,
        y: pt.y.round() as i32,
    };
    let hit = unsafe { uia.ElementFromPointBuildCache(screen_pt, &cache_req) }
        .map_err(|e| PlatformError::NotFound(format!("UIA ElementFromPointBuildCache failed: {e}")))?;
    for current in ancestors_in_window(&uia, hwnd_u64, hit, 4)? {
        if let Ok(inv) =
            unsafe { current.GetCachedPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
            && unsafe { inv.Invoke() }.is_ok()
        {
            return Ok(());
        }
        if let Ok(tog) =
            unsafe { current.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }
            && unsafe { tog.Toggle() }.is_ok()
        {
            return Ok(());
        }
        if try_invoke_or_toggle(&current).is_ok() {
            return Ok(());
        }
    }

    Err(PlatformError::BackgroundDeliveryUnsupported(
        "no UIA Invoke/Toggle ancestor at coordinates".into(),
    ))
}

/// Zero-hijack UIA scroll fallback (`ElementFromPoint` -> walk up to scrollable container
/// within target PID -> `IUIAutomationScrollPattern::Scroll`). Works even behind Chrome/Electron
/// or when background `PostMessageW` is ignored.
pub fn perform_uia_scroll_at(
    hwnd_u64: u64,
    pt: Point,
    dx: i32,
    dy: i32,
) -> Result<bool, PlatformError> {
    let _com = ComGuard::init();
    let hwnd = hwnd_from_u64(hwnd_u64)?;
    let uia = create_uia()?;
    let screen_pt = POINT {
        x: pt.x.round() as i32,
        y: pt.y.round() as i32,
    };
    let hit = unsafe { uia.ElementFromPoint(screen_pt) }
        .or_else(|_| unsafe { uia.ElementFromHandle(hwnd) })
        .map_err(|e| PlatformError::NotFound(format!("UIA ElementFromPoint failed: {e}")))?;

    let h_amt = if dx > 180 {
        ScrollAmount_LargeDecrement
    } else if dx > 0 {
        ScrollAmount_SmallDecrement
    } else if dx < -180 {
        ScrollAmount_LargeIncrement
    } else if dx < 0 {
        ScrollAmount_SmallIncrement
    } else {
        ScrollAmount_NoAmount
    };
    let v_amt = if dy > 180 {
        ScrollAmount_LargeDecrement
    } else if dy > 0 {
        ScrollAmount_SmallDecrement
    } else if dy < -180 {
        ScrollAmount_LargeIncrement
    } else if dy < 0 {
        ScrollAmount_SmallIncrement
    } else {
        ScrollAmount_NoAmount
    };
    if h_amt == ScrollAmount_NoAmount && v_amt == ScrollAmount_NoAmount {
        return Ok(false);
    }

    for current in ancestors_in_window(&uia, hwnd_u64, hit, 12)? {
        if let Ok(sp) =
            unsafe { current.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId) }
        {
            let v_ok = dy == 0
                || unsafe { sp.CurrentVerticallyScrollable() }
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
            let h_ok = dx == 0
                || unsafe { sp.CurrentHorizontallyScrollable() }
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
            if v_ok && h_ok && unsafe { sp.Scroll(h_amt, v_amt) }.is_ok() {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, WINDOW_STYLE,
        WM_QUIT, WS_CHILD, WS_POPUP,
    };
    use windows::core::w;

    #[test]
    fn uia_hit_from_a_sibling_window_has_no_invokable_ancestors() {
        // UIA providers need a pumping window thread even when the fixture is invisible.
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || unsafe {
            let make_window = |style: WINDOW_STYLE, parent: Option<HWND>| {
                CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    w!("anyCu test"),
                    style,
                    0,
                    0,
                    32,
                    32,
                    parent,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let root = make_window(WS_POPUP, None);
            let sibling = make_window(WS_POPUP, None);
            let child = make_window(WS_CHILD, Some(root));
            tx.send((
                GetCurrentThreadId(),
                root.0 as usize,
                sibling.0 as usize,
                child.0 as usize,
            ))
            .unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
        });
        let (tid, root, sibling, child) = rx.recv().unwrap();
        let check = std::panic::catch_unwind(|| {
            let _com = ComGuard::init();
            let uia = create_uia().unwrap();
            let hit = unsafe { uia.ElementFromHandle(HWND(child as *mut _)) }.unwrap();
            assert!(
                !ancestors_in_window(&uia, root as u64, hit.clone(), 4)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                ancestors_in_window(&uia, sibling as u64, hit, 4)
                    .unwrap()
                    .is_empty()
            );
        });
        unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) }.unwrap();
        worker.join().unwrap();
        if let Err(panic) = check {
            std::panic::resume_unwind(panic)
        }
    }
}
