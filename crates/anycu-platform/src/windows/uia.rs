//! Windows UI Automation (`IUIAutomationCacheRequest` single-RPC subtree snapshot + cached path
//! resolution + coordinate hit-test semantic invoke).

use anycu_core::{Point, Rect, UiNode, UiTree};
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, ExpandCollapseState_LeafNode, IUIAutomation, IUIAutomationCacheRequest,
    IUIAutomationElement, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationScrollPattern, IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, ScrollAmount_LargeDecrement,
    ScrollAmount_LargeIncrement, ScrollAmount_NoAmount, ScrollAmount_SmallDecrement,
    ScrollAmount_SmallIncrement, TreeScope_Subtree, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId, UIA_ExpandCollapsePatternId,
    UIA_HasKeyboardFocusPropertyId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_NamePropertyId, UIA_ScrollPatternId, UIA_SelectionItemPatternId, UIA_TogglePatternId,
    UIA_ValuePatternId,
};
use windows::core::{BSTR, Interface};

use crate::PlatformError;
use crate::windows::win32::hwnd_from_u64;
use crate::windows_logic::{
    MAX_UIA_DEPTH, MAX_UIA_HIT_TEST_ANCESTORS, MAX_UIA_NODES, MAX_UIA_RAW_DEPTH,
    MAX_UIA_WALKER_NODES, UiaExpandAction, UiaRebindCandidate, is_passthrough_uia_wrapper,
    parse_uia_path, select_uia_rebind_candidate, uia_expand_collapse_action,
};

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
        let _ = req.AddProperty(UIA_ExpandCollapseExpandCollapseStatePropertyId);
        let _ = req.AddPattern(UIA_InvokePatternId);
        let _ = req.AddPattern(UIA_ValuePatternId);
        let _ = req.AddPattern(UIA_TogglePatternId);
        let _ = req.AddPattern(UIA_ExpandCollapsePatternId);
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
        50026 => "Group",
        50032 => "Window",
        50033 => "Pane",
        _ => "Control",
    }
}

fn collect_cached_uia_nodes(
    elem: &IUIAutomationElement,
    path: &str,
    semantic_depth: usize,
    raw_depth: usize,
    counter: &mut usize,
) -> Vec<UiNode> {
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
    let focused = unsafe { elem.CachedHasKeyboardFocus() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let vp_opt =
        unsafe { elem.GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }.ok();

    let mut actions = Vec::new();
    if unsafe { elem.GetCachedPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }.is_ok()
    {
        actions.push("Invoke".into());
    }
    if unsafe { elem.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }.is_ok()
    {
        actions.push("Toggle".into());
    }
    if let Ok(ec) = unsafe {
        elem.GetCachedPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
    } && unsafe { ec.CachedExpandCollapseState() }.ok() != Some(ExpandCollapseState_LeafNode)
    {
        actions.push("ExpandCollapse".into());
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

    if is_passthrough_uia_wrapper(
        raw_depth,
        &role,
        name.as_deref(),
        None,
        identifier.as_deref(),
        focused,
        &actions,
    ) {
        let mut promoted = Vec::new();
        if semantic_depth < MAX_UIA_DEPTH
            && raw_depth < MAX_UIA_RAW_DEPTH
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
                    promoted.extend(collect_cached_uia_nodes(
                        &child,
                        &child_path,
                        semantic_depth,
                        raw_depth + 1,
                        counter,
                    ));
                }
            }
        }
        return promoted;
    }

    let enabled = unsafe { elem.CachedIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(true);
    let bounds = unsafe { elem.CachedBoundingRectangle() }.ok().map(|r| Rect {
        x: r.left as f64,
        y: r.top as f64,
        width: (r.right - r.left).max(0) as f64,
        height: (r.bottom - r.top).max(0) as f64,
    });
    let value = vp_opt
        .as_ref()
        .and_then(|vp| unsafe { vp.CurrentValue() }.ok())
        .map(|v| v.to_string())
        .filter(|s| !s.is_empty());

    let ref_id = format!("e{}", *counter);
    *counter += 1;

    let mut children = Vec::new();
    if semantic_depth < MAX_UIA_DEPTH
        && raw_depth < MAX_UIA_RAW_DEPTH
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
                children.extend(collect_cached_uia_nodes(
                    &child,
                    &child_path,
                    semantic_depth + 1,
                    raw_depth + 1,
                    counter,
                ));
            }
        }
    }

    vec![UiNode {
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
    }]
}

fn collect_walker_fallback_nodes(
    elem: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    path: &str,
    semantic_depth: usize,
    raw_depth: usize,
    counter: &mut usize,
) -> Vec<UiNode> {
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
    let focused = unsafe { elem.CurrentHasKeyboardFocus() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let vp_opt =
        unsafe { elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }.ok();

    let mut actions = Vec::new();
    if unsafe { elem.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }.is_ok()
    {
        actions.push("Invoke".into());
    }
    if unsafe { elem.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }.is_ok()
    {
        actions.push("Toggle".into());
    }
    if let Ok(ec) = unsafe {
        elem.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
    } && unsafe { ec.CurrentExpandCollapseState() }.ok() != Some(ExpandCollapseState_LeafNode)
    {
        actions.push("ExpandCollapse".into());
    }
    if unsafe {
        elem.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
    }
    .is_ok()
    {
        actions.push("Select".into());
    }
    if vp_opt.is_some() {
        actions.push("SetValue".into());
    }

    if is_passthrough_uia_wrapper(
        raw_depth,
        &role,
        name.as_deref(),
        None,
        identifier.as_deref(),
        focused,
        &actions,
    ) {
        let mut promoted = Vec::new();
        if semantic_depth < MAX_UIA_DEPTH
            && raw_depth < MAX_UIA_RAW_DEPTH
            && *counter < MAX_UIA_WALKER_NODES
        {
            let mut child_opt = unsafe { walker.GetFirstChildElement(elem) }.ok();
            let mut idx = 0usize;
            while let Some(child) = child_opt {
                if *counter >= MAX_UIA_WALKER_NODES {
                    break;
                }
                let child_path = format!("{path}.{idx}");
                promoted.extend(collect_walker_fallback_nodes(
                    &child,
                    walker,
                    &child_path,
                    semantic_depth,
                    raw_depth + 1,
                    counter,
                ));
                child_opt = unsafe { walker.GetNextSiblingElement(&child) }.ok();
                idx += 1;
            }
        }
        return promoted;
    }

    let enabled = unsafe { elem.CurrentIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(true);
    let bounds = unsafe { elem.CurrentBoundingRectangle() }.ok().map(|r| Rect {
        x: r.left as f64,
        y: r.top as f64,
        width: (r.right - r.left).max(0) as f64,
        height: (r.bottom - r.top).max(0) as f64,
    });
    let value = vp_opt
        .as_ref()
        .and_then(|vp| unsafe { vp.CurrentValue() }.ok())
        .map(|v| v.to_string())
        .filter(|s| !s.is_empty());

    let ref_id = format!("e{}", *counter);
    *counter += 1;

    let mut children = Vec::new();
    if semantic_depth < MAX_UIA_DEPTH
        && raw_depth < MAX_UIA_RAW_DEPTH
        && *counter < MAX_UIA_WALKER_NODES
    {
        let mut child_opt = unsafe { walker.GetFirstChildElement(elem) }.ok();
        let mut idx = 0usize;
        while let Some(child) = child_opt {
            if *counter >= MAX_UIA_WALKER_NODES {
                break;
            }
            let child_path = format!("{path}.{idx}");
            children.extend(collect_walker_fallback_nodes(
                &child,
                walker,
                &child_path,
                semantic_depth + 1,
                raw_depth + 1,
                counter,
            ));
            child_opt = unsafe { walker.GetNextSiblingElement(&child) }.ok();
            idx += 1;
        }
    }

    vec![UiNode {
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
    }]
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
        let roots = collect_cached_uia_nodes(&cached_root, "r", 0, 0, &mut counter);
        return Ok(UiTree {
            title,
            url: None,
            roots,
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
    let roots = collect_walker_fallback_nodes(&root_elem, &walker, "r", 0, 0, &mut counter);
    Ok(UiTree {
        title,
        url: None,
        roots,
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

fn get_pattern<T: Interface>(
    elem: &IUIAutomationElement,
    pattern_id: windows::Win32::UI::Accessibility::UIA_PATTERN_ID,
    use_cache: bool,
) -> Option<T> {
    if use_cache {
        unsafe { elem.GetCachedPatternAs::<T>(pattern_id) }.ok()
    } else {
        unsafe { elem.GetCurrentPatternAs::<T>(pattern_id) }.ok()
    }
}

/// Attempts semantic click via `InvokePattern`, `TogglePattern`, `ExpandCollapsePattern`, or
/// `SelectionItemPattern`, returning the exact pattern name delivered.
fn try_uia_click_with_mode(
    elem: &IUIAutomationElement,
    use_cache: bool,
) -> Result<&'static str, PlatformError> {
    if let Some(inv) =
        get_pattern::<IUIAutomationInvokePattern>(elem, UIA_InvokePatternId, use_cache)
    {
        unsafe { inv.Invoke() }
            .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(format!("InvokePattern failed: {e}")))?;
        return Ok("InvokePattern");
    }
    if let Some(tog) =
        get_pattern::<IUIAutomationTogglePattern>(elem, UIA_TogglePatternId, use_cache)
    {
        unsafe { tog.Toggle() }
            .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(format!("TogglePattern failed: {e}")))?;
        return Ok("TogglePattern");
    }
    if let Some(ec) = get_pattern::<IUIAutomationExpandCollapsePattern>(
        elem,
        UIA_ExpandCollapsePatternId,
        use_cache,
    ) {
        let state = if use_cache {
            unsafe { ec.CachedExpandCollapseState() }
                .or_else(|_| unsafe { ec.CurrentExpandCollapseState() })
        } else {
            unsafe { ec.CurrentExpandCollapseState() }
        }
        .map_err(|e| {
            PlatformError::BackgroundDeliveryUnsupported(format!(
                "ExpandCollapsePattern state read failed: {e}"
            ))
        })?;
        match uia_expand_collapse_action(state.0) {
            UiaExpandAction::Expand => {
                unsafe { ec.Expand() }.map_err(|e| {
                    PlatformError::BackgroundDeliveryUnsupported(format!(
                        "ExpandCollapsePattern Expand failed: {e}"
                    ))
                })?;
                return Ok("ExpandCollapsePattern(Expand)");
            }
            UiaExpandAction::Collapse => {
                unsafe { ec.Collapse() }.map_err(|e| {
                    PlatformError::BackgroundDeliveryUnsupported(format!(
                        "ExpandCollapsePattern Collapse failed: {e}"
                    ))
                })?;
                return Ok("ExpandCollapsePattern(Collapse)");
            }
            UiaExpandAction::Skip => {}
        }
    }
    if let Some(sel) = get_pattern::<IUIAutomationSelectionItemPattern>(
        elem,
        UIA_SelectionItemPatternId,
        use_cache,
    ) {
        unsafe { sel.Select() }.map_err(|e| {
            PlatformError::BackgroundDeliveryUnsupported(format!(
                "SelectionItemPattern failed: {e}"
            ))
        })?;
        return Ok("SelectionItemPattern");
    }
    Err(PlatformError::BackgroundDeliveryUnsupported(
        "element supports none of Invoke/Toggle/ExpandCollapse/SelectionItem patterns".into(),
    ))
}

pub struct UiaRebindHint<'a> {
    pub role: &'a str,
    pub name: Option<&'a str>,
    pub identifier: Option<&'a str>,
    pub bounds: Option<Rect>,
}

fn role_matches_hint(actual: &str, expected: &str) -> bool {
    fn bare(s: &str) -> &str {
        if s.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("AX")) {
            &s[2..]
        } else {
            s
        }
    }
    bare(actual).eq_ignore_ascii_case(bare(expected))
}

fn element_matches_hint(elem: &IUIAutomationElement, hint: &UiaRebindHint<'_>) -> bool {
    let role_id = unsafe { elem.CurrentControlType() }.map(|c| c.0).unwrap_or(0);
    let actual_role = control_type_name(role_id);
    if !role_matches_hint(actual_role, hint.role) {
        return false;
    }
    if let Some(exp_name) = hint.name.map(str::trim).filter(|s| !s.is_empty()) {
        let actual_name = unsafe { elem.CurrentName() }
            .ok()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if actual_name.trim() != exp_name {
            return false;
        }
    }
    true
}

fn collect_rebind_candidates(
    elem: &IUIAutomationElement,
    hint: &UiaRebindHint<'_>,
    raw_depth: usize,
    visited: &mut usize,
    out: &mut Vec<(IUIAutomationElement, UiaRebindCandidate)>,
) {
    if *visited >= MAX_UIA_NODES || raw_depth > MAX_UIA_RAW_DEPTH || out.len() >= 64 {
        return;
    }
    *visited += 1;

    let role_id = unsafe { elem.CachedControlType() }.map(|c| c.0).unwrap_or(0);
    let role = control_type_name(role_id);
    if role_matches_hint(role, hint.role) {
        let name = unsafe { elem.CachedName() }
            .ok()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        let identifier = unsafe { elem.CachedAutomationId() }
            .ok()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        let name_match = hint
            .name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .zip(name.as_deref().map(str::trim))
            .is_some_and(|(e, a)| e == a);
        let id_match = hint
            .identifier
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .zip(identifier.as_deref().map(str::trim))
            .is_some_and(|(e, a)| e == a);
        if name_match || id_match {
            let enabled = unsafe { elem.CachedIsEnabled() }
                .map(|b| b.as_bool())
                .unwrap_or(true);
            let bounds = unsafe { elem.CachedBoundingRectangle() }.ok().map(|r| Rect {
                x: r.left as f64,
                y: r.top as f64,
                width: (r.right - r.left).max(0) as f64,
                height: (r.bottom - r.top).max(0) as f64,
            });
            let idx = out.len();
            out.push((
                elem.clone(),
                UiaRebindCandidate {
                    index: idx,
                    role: role.to_string(),
                    name,
                    identifier,
                    bounds,
                    enabled,
                },
            ));
        }
    }

    if *visited < MAX_UIA_NODES
        && raw_depth < MAX_UIA_RAW_DEPTH
        && out.len() < 64
        && let Ok(arr) = unsafe { elem.GetCachedChildren() }
        && let Ok(len) = unsafe { arr.Length() }
    {
        for idx in 0..len {
            if *visited >= MAX_UIA_NODES || out.len() >= 64 {
                break;
            }
            if let Ok(child) = unsafe { arr.GetElement(idx) } {
                collect_rebind_candidates(&child, hint, raw_depth + 1, visited, out);
            }
        }
    }
}

fn rebind_uia_element(
    hwnd_u64: u64,
    hint: &UiaRebindHint<'_>,
) -> Result<IUIAutomationElement, PlatformError> {
    let hwnd = hwnd_from_u64(hwnd_u64)?;
    let uia = create_uia()?;
    let cache_req = build_subtree_cache_request(&uia)?;
    let cached_root = unsafe { uia.ElementFromHandleBuildCache(hwnd, &cache_req) }
        .map_err(|e| PlatformError::NotFound(format!("UIA rebind cache failed: {e}")))?;

    let mut visited = 0usize;
    let mut pairs = Vec::new();
    collect_rebind_candidates(&cached_root, hint, 0, &mut visited, &mut pairs);
    let candidates: Vec<UiaRebindCandidate> = pairs.iter().map(|(_, c)| c.clone()).collect();
    let Some(picked) = select_uia_rebind_candidate(
        hint.role,
        hint.name,
        hint.identifier,
        hint.bounds,
        &candidates,
    ) else {
        return Err(PlatformError::NotFound(format!(
            "UIA rebind found no unique match for {} {:?}",
            hint.role, hint.name
        )));
    };
    Ok(pairs.swap_remove(picked).0)
}

fn execute_uia_action_on_element(
    elem: &IUIAutomationElement,
    action: UiaActionKind<'_>,
    use_cache: bool,
) -> Result<&'static str, PlatformError> {
    match action {
        UiaActionKind::Click => try_uia_click_with_mode(elem, use_cache),
        UiaActionKind::SetValue(val) => {
            let vp = get_pattern::<IUIAutomationValuePattern>(elem, UIA_ValuePatternId, use_cache)
                .ok_or_else(|| {
                    PlatformError::BackgroundDeliveryUnsupported(
                        "element does not support ValuePattern".into(),
                    )
                })?;
            let bstr = BSTR::from(val);
            unsafe { vp.SetValue(&bstr) }
                .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))?;
            Ok("ValuePattern")
        }
        UiaActionKind::Select(target_val) => {
            if let Some(sel) = get_pattern::<IUIAutomationSelectionItemPattern>(
                elem,
                UIA_SelectionItemPatternId,
                use_cache,
            ) {
                unsafe { sel.Select() }
                    .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))?;
                return Ok("SelectionItemPattern");
            }
            if let Some(vp) =
                get_pattern::<IUIAutomationValuePattern>(elem, UIA_ValuePatternId, use_cache)
            {
                let bstr = BSTR::from(target_val);
                unsafe { vp.SetValue(&bstr) }
                    .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))?;
                return Ok("ValuePattern");
            }
            let _ = Interface::as_raw(elem);
            Err(PlatformError::BackgroundDeliveryUnsupported(
                "element does not support SelectionItem or Value pattern".into(),
            ))
        }
    }
}

pub fn perform_uia_action_with_hint(
    hwnd_u64: u64,
    path: Option<&str>,
    hint: Option<&UiaRebindHint<'_>>,
    action: UiaActionKind<'_>,
) -> Result<(&'static str, bool), PlatformError> {
    let _com = ComGuard::init();
    let mut path_err = None;
    if let Some(p) = path {
        match resolve_uia_by_path(hwnd_u64, p) {
            Ok(elem) => {
                let consistent = hint.is_none_or(|h| element_matches_hint(&elem, h));
                if consistent {
                    return execute_uia_action_on_element(&elem, action, false).map(|pat| (pat, false));
                }
                path_err = Some(PlatformError::NotFound(format!(
                    "UIA node `{p}` drifted from expected identity"
                )));
            }
            Err(e) => path_err = Some(e),
        }
    }
    if let Some(h) = hint {
        let rebound = rebind_uia_element(hwnd_u64, h)?;
        return execute_uia_action_on_element(&rebound, action, true).map(|pat| (pat, true));
    }
    Err(path_err.unwrap_or_else(|| PlatformError::NotFound("UIA path missing".into())))
}

pub fn perform_uia_action(
    hwnd_u64: u64,
    path: &str,
    action: UiaActionKind<'_>,
) -> Result<&'static str, PlatformError> {
    perform_uia_action_with_hint(hwnd_u64, Some(path), None, action).map(|(p, _)| p)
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
/// via `ElementFromPointBuildCache` and walks up to `MAX_UIA_HIT_TEST_ANCESTORS` parent levels
/// looking for `Invoke`/`Toggle`/`ExpandCollapse`/`SelectionItem`.
pub fn perform_uia_hit_test_invoke(hwnd_u64: u64, pt: Point) -> Result<&'static str, PlatformError> {
    let _com = ComGuard::init();
    let uia = create_uia()?;
    let cache_req = unsafe { uia.CreateCacheRequest() }
        .map_err(|e| PlatformError::Internal(format!("UIA CreateCacheRequest failed: {e}")))?;
    unsafe {
        let _ = cache_req.AddProperty(UIA_ControlTypePropertyId);
        let _ = cache_req.AddProperty(UIA_NamePropertyId);
        let _ = cache_req.AddProperty(UIA_ExpandCollapseExpandCollapseStatePropertyId);
        let _ = cache_req.AddPattern(UIA_InvokePatternId);
        let _ = cache_req.AddPattern(UIA_TogglePatternId);
        let _ = cache_req.AddPattern(UIA_ExpandCollapsePatternId);
        let _ = cache_req.AddPattern(UIA_SelectionItemPatternId);
    }

    let screen_pt = POINT {
        x: pt.x.round() as i32,
        y: pt.y.round() as i32,
    };
    let hit = unsafe { uia.ElementFromPointBuildCache(screen_pt, &cache_req) }.map_err(|e| {
        PlatformError::NotFound(format!("UIA ElementFromPointBuildCache failed: {e}"))
    })?;
    let hit_role = control_type_name(
        unsafe { hit.CachedControlType() }
            .map(|c| c.0)
            .unwrap_or(0),
    );
    let hit_name = unsafe { hit.CachedName() }
        .ok()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let hit_desc = match hit_name {
        Some(n) => format!("{hit_role} \"{n}\""),
        None => hit_role.to_string(),
    };

    let ancestors = ancestors_in_window(&uia, hwnd_u64, hit, MAX_UIA_HIT_TEST_ANCESTORS)?;
    if ancestors.is_empty() {
        return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "UIA hit-test at ({}, {}) landed outside target window (occluded or different HWND; hit={hit_desc})",
            screen_pt.x, screen_pt.y
        )));
    }

    let mut pattern_err: Option<String> = None;
    for (idx, current) in ancestors.into_iter().enumerate() {
        match try_uia_click_with_mode(&current, idx == 0) {
            Ok(pattern) => return Ok(pattern),
            Err(PlatformError::BackgroundDeliveryUnsupported(msg))
                if !msg.starts_with("element supports none of ") =>
            {
                pattern_err = Some(msg);
            }
            Err(_) => {}
        }
    }

    if let Some(err) = pattern_err {
        return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "UIA hit-test matched {hit_desc} at ({}, {}) but {err}",
            screen_pt.x, screen_pt.y
        )));
    }
    Err(PlatformError::BackgroundDeliveryUnsupported(format!(
        "no UIA Invoke/Toggle/ExpandCollapse/SelectionItem ancestor within {MAX_UIA_HIT_TEST_ANCESTORS} levels of {hit_desc} at ({}, {})",
        screen_pt.x, screen_pt.y
    )))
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
