use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use accessibility_sys::{
    AXError, AXUIElementCopyActionNames, AXUIElementCopyAttributeValue,
    AXUIElementCopyElementAtPosition, AXUIElementCreateApplication, AXUIElementPerformAction,
    AXUIElementRef, AXUIElementSetAttributeValue, AXUIElementSetMessagingTimeout, AXValueCreate,
    AXValueGetValue, AXValueRef, kAXErrorAPIDisabled, kAXErrorSuccess, kAXValueTypeCGPoint,
    kAXValueTypeCGSize,
};
use anycu_core::{PermissionKind, Point, Rect, UiNode, UiTree};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::geometry::{CGPoint, CGSize};

use crate::PlatformError;
use crate::macos::permissions::{
    AccessibilityTrustState, accessibility_trust_state, has_accessibility_permission_for_bundle,
    has_accessibility_permission_for_pid,
};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementGetTypeID() -> core_foundation::base::CFTypeID;
    fn AXValueGetTypeID() -> core_foundation::base::CFTypeID;
    fn _AXUIElementGetWindow(element: AXUIElementRef, out_wid: *mut u32) -> AXError;
    fn AXUIElementCopyMultipleAttributeValues(
        element: AXUIElementRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> AXError;
}

fn is_ax_element(raw: core_foundation::base::CFTypeRef) -> bool {
    !raw.is_null() && unsafe { core_foundation::base::CFGetTypeID(raw) == AXUIElementGetTypeID() }
}

fn is_ax_value(raw: core_foundation::base::CFTypeRef) -> bool {
    !raw.is_null() && unsafe { core_foundation::base::CFGetTypeID(raw) == AXValueGetTypeID() }
}

struct OwnedAxElement(AXUIElementRef);

impl Drop for OwnedAxElement {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Every OwnedAxElement owns one CF retain count.
            unsafe { core_foundation::base::CFRelease(self.0 as *const c_void) };
        }
    }
}

impl OwnedAxElement {
    unsafe fn from_create(raw: AXUIElementRef) -> Option<Self> {
        if raw.is_null() {
            None
        } else {
            Some(Self(raw))
        }
    }

    unsafe fn from_borrowed(raw: AXUIElementRef) -> Option<Self> {
        if raw.is_null() {
            None
        } else {
            // SAFETY: Retains a borrowed CF object before wrapping.
            unsafe { core_foundation::base::CFRetain(raw as *const c_void) };
            Some(Self(raw))
        }
    }
}

fn copy_attr_raw_checked(elem: AXUIElementRef, attr: &str) -> Result<Option<CFType>, PlatformError> {
    let cf_attr = CFString::new(attr);
    let mut out: core_foundation::base::CFTypeRef = std::ptr::null();
    // SAFETY: `elem` is valid and `out` receives a retained CFTypeRef on kAXErrorSuccess.
    let err: AXError = unsafe {
        AXUIElementCopyAttributeValue(elem, cf_attr.as_concrete_TypeRef(), &mut out as *mut _)
    };
    if err == kAXErrorSuccess && !out.is_null() {
        Ok(Some(unsafe { CFType::wrap_under_create_rule(out) }))
    } else if err == kAXErrorAPIDisabled {
        Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ))
    } else {
        Ok(None)
    }
}

fn copy_attr_raw(elem: AXUIElementRef, attr: &str) -> Option<CFType> {
    copy_attr_raw_checked(elem, attr).ok().flatten()
}

fn copy_string_attr(elem: AXUIElementRef, attr: &str) -> Option<String> {
    let val = copy_attr_raw(elem, attr)?;
    val.downcast::<CFString>().map(|s| s.to_string())
}

fn copy_bool_attr(elem: AXUIElementRef, attr: &str) -> Option<bool> {
    let val = copy_attr_raw(elem, attr)?;
    val.downcast::<CFBoolean>().map(bool::from)
}

fn copy_i64_attr(elem: AXUIElementRef, attr: &str) -> Option<i64> {
    let val = copy_attr_raw(elem, attr)?;
    val.downcast::<CFNumber>().and_then(|n| n.to_i64())
}

fn copy_rect_attr(elem: AXUIElementRef) -> Option<Rect> {
    let pos_raw = copy_attr_raw(elem, "AXPosition")?;
    let size_raw = copy_attr_raw(elem, "AXSize")?;
    if !is_ax_value(pos_raw.as_CFTypeRef()) || !is_ax_value(size_raw.as_CFTypeRef()) {
        return None;
    }
    let mut pt = CGPoint::new(0.0, 0.0);
    let mut sz = CGSize::new(0.0, 0.0);
    // SAFETY: Verified CFTypeID == AXValueGetTypeID() before casting to AXValueRef.
    let ok_pt = unsafe {
        AXValueGetValue(
            pos_raw.as_CFTypeRef() as AXValueRef,
            kAXValueTypeCGPoint,
            &mut pt as *mut _ as *mut c_void,
        )
    };
    let ok_sz = unsafe {
        AXValueGetValue(
            size_raw.as_CFTypeRef() as AXValueRef,
            kAXValueTypeCGSize,
            &mut sz as *mut _ as *mut c_void,
        )
    };
    if ok_pt && ok_sz {
        Some(Rect {
            x: pt.x,
            y: pt.y,
            width: sz.width,
            height: sz.height,
        })
    } else {
        None
    }
}

fn copy_actions(elem: AXUIElementRef) -> Vec<String> {
    let mut arr_ref = std::ptr::null();
    // SAFETY: `elem` is valid; receives CFArray<CFString> on success.
    let err = unsafe { AXUIElementCopyActionNames(elem, &mut arr_ref) };
    if err != kAXErrorSuccess || arr_ref.is_null() {
        return Vec::new();
    }
    let arr: CFArray<CFString> = unsafe { CFArray::wrap_under_create_rule(arr_ref) };
    arr.iter().map(|s| s.to_string()).collect()
}

fn copy_children(elem: AXUIElementRef) -> Vec<OwnedAxElement> {
    copy_children_by_attr(elem, "AXChildren")
}

fn copy_single_element_attr(elem: AXUIElementRef, attr: &str) -> Option<OwnedAxElement> {
    let raw = copy_attr_raw(elem, attr)?;
    let cf = raw.as_CFTypeRef();
    if !is_ax_element(cf) {
        return None;
    }
    unsafe { OwnedAxElement::from_borrowed(cf as AXUIElementRef) }
}

fn copy_single_element_attr_checked(
    elem: AXUIElementRef,
    attr: &str,
) -> Result<Option<OwnedAxElement>, PlatformError> {
    let Some(raw) = copy_attr_raw_checked(elem, attr)? else {
        return Ok(None);
    };
    let cf = raw.as_CFTypeRef();
    if !is_ax_element(cf) {
        return Ok(None);
    }
    Ok(unsafe { OwnedAxElement::from_borrowed(cf as AXUIElementRef) })
}

/// Checks if a running PID exposes at least one menu bar status item via `AXExtrasMenuBar`.
pub fn extras_menu_bar_bounds(pid: u32) -> Option<Rect> {
    if !has_accessibility_permission_for_pid(pid) {
        return None;
    }
    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }?;
    unsafe { AXUIElementSetMessagingTimeout(app.0, 0.03) };
    let extras = copy_single_element_attr(app.0, "AXExtrasMenuBar")?;
    let children = copy_children(extras.0);
    let first = children.first()?;
    Some(copy_rect_attr(first.0).unwrap_or(Rect {
        x: 0.0,
        y: 0.0,
        width: 24.0,
        height: 24.0,
    }))
}

const AX_MAX_DEPTH: usize = 32;
const AX_MAX_NODES: usize = 4000;
const AX_TREE_DEADLINE: Duration = Duration::from_millis(1500);

static CONFIGURED_AX_PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();

fn configure_ax_app(pid: u32, app: AXUIElementRef) {
    // Bound individual AX IPC calls to avoid stalling on hung apps.
    unsafe { AXUIElementSetMessagingTimeout(app, 0.35) };

    let first_time = {
        let seen = CONFIGURED_AX_PIDS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = seen.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() > 2048 {
            guard.clear();
        }
        guard.insert(pid)
    };
    if !first_time {
        return;
    }

    // Best-effort one-time opt-in per PID for Qt / Electron apps to expose internal accessibility controls.
    for attr_name in ["AXManualAccessibility", "AXEnhancedUserInterface"] {
        let attr = CFString::new(attr_name);
        let val = CFBoolean::true_value();
        unsafe {
            let _ = AXUIElementSetAttributeValue(
                app,
                attr.as_concrete_TypeRef(),
                val.as_CFTypeRef(),
            );
        }
    }
}

pub fn observe_ax_tree(pid: u32, window_id: u64) -> Result<UiTree, PlatformError> {
    if !has_accessibility_permission_for_pid(pid) {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }

    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }
        .ok_or_else(|| PlatformError::NotFound(format!("AX application pid {pid}")))?;

    configure_ax_app(pid, app.0);

    if window_id == 0 {
        let Some(extras) = copy_single_element_attr_checked(app.0, "AXExtrasMenuBar")? else {
            return Ok(UiTree {
                title: "[MenuBar]".into(),
                url: None,
                roots: Vec::new(),
            });
        };
        let start = Instant::now();
        let deadline = Duration::from_millis(650);
        let mut counter = 1usize;
        let mut ancestors = vec![app.0];
        let root = build_ax_node(
            extras.0,
            "x0",
            0,
            &mut counter,
            AX_MAX_NODES,
            start,
            deadline,
            &mut ancestors,
        );
        return Ok(UiTree {
            title: "[MenuBar]".into(),
            url: None,
            roots: vec![root],
        });
    }

    let raw_windows = copy_children_by_attr_checked(app.0, "AXWindows")?;
    let valid_windows: Vec<(usize, OwnedAxElement)> = raw_windows
        .into_iter()
        .enumerate()
        .filter(|(_, w)| {
            let eq_app =
                unsafe { core_foundation::base::CFEqual(w.0 as *const c_void, app.0 as *const c_void) != 0 };
            if eq_app {
                return false;
            }
            let role = copy_string_attr(w.0, "AXRole").unwrap_or_default();
            role != "AXApplication"
        })
        .collect();

    // An independent popup may have no AXWindow. Let OCR describe it rather
    // than handing out actionable refs belonging to a different window.
    let Some(chosen_pos) = choose_valid_window_pos(&valid_windows, window_id) else {
        return Ok(UiTree {
            title: String::new(),
            url: None,
            roots: Vec::new(),
        });
    };
    let (orig_idx, win) = &valid_windows[chosen_pos];
    let title = copy_string_attr(win.0, "AXTitle").unwrap_or_default();

    let start = Instant::now();
    let deadline = AX_TREE_DEADLINE;
    let mut counter = 1usize;
    let mut ancestors = vec![app.0];
    let root_path = format!("w{orig_idx}");
    let root = build_ax_node(
        win.0,
        &root_path,
        0,
        &mut counter,
        AX_MAX_NODES,
        start,
        deadline,
        &mut ancestors,
    );

    Ok(UiTree {
        title,
        url: None,
        roots: vec![root],
    })
}

fn copy_children_by_attr_checked(
    elem: AXUIElementRef,
    attr: &str,
) -> Result<Vec<OwnedAxElement>, PlatformError> {
    let Some(raw) = copy_attr_raw_checked(elem, attr)? else {
        return Ok(Vec::new());
    };
    let Some(arr) = raw.downcast::<CFArray>() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len() as usize);
    for item in arr.iter() {
        let cf = *item;
        if is_ax_element(cf)
            && let Some(owned) = unsafe { OwnedAxElement::from_borrowed(cf as AXUIElementRef) }
        {
            out.push(owned);
        }
    }
    Ok(out)
}

fn copy_children_by_attr(elem: AXUIElementRef, attr: &str) -> Vec<OwnedAxElement> {
    copy_children_by_attr_checked(elem, attr).unwrap_or_default()
}

fn choose_valid_window_pos(windows: &[(usize, OwnedAxElement)], window_id: u64) -> Option<usize> {
    if let Ok(target_wid) = u32::try_from(window_id) {
        for (pos, (_, w)) in windows.iter().enumerate() {
            let mut wid: u32 = 0;
            // SAFETY: `_AXUIElementGetWindow` is an ApplicationServices SPI taking a valid AXUIElementRef.
            let err = unsafe { _AXUIElementGetWindow(w.0, &mut wid) };
            if err == kAXErrorSuccess && wid == target_wid {
                return Some(pos);
            }
        }
    }
    None
}

fn child_node_cap(
    counter: usize,
    node_cap: usize,
    depth: usize,
    idx: usize,
    total_siblings: usize,
) -> usize {
    if depth > 15 || idx + 1 >= total_siblings {
        return node_cap;
    }
    let remaining = node_cap.saturating_sub(counter);
    let siblings_after = total_siblings - 1 - idx;
    let reserve = (siblings_after * 120).min(remaining / 2);
    counter + remaining.saturating_sub(reserve)
}

struct BatchedAxAttrs {
    role: String,
    checked: Option<bool>,
    name: Option<String>,
    value: Option<String>,
    description: Option<String>,
    identifier: Option<String>,
    placeholder: Option<String>,
    enabled: bool,
    focused: bool,
    bounds: Option<Rect>,
}

fn cftype_as_string(item: &CFType) -> Option<String> {
    item.downcast::<CFString>().map(|s| s.to_string())
}

fn cftype_as_bool(item: &CFType) -> Option<bool> {
    if let Some(v) = item.downcast::<CFBoolean>() {
        return Some(bool::from(v));
    }
    if let Some(n) = item.downcast::<CFNumber>() {
        return match n.to_i64()? {
            0 => Some(false),
            1 => Some(true),
            _ => None, // NSControlStateValueMixed / ARIA mixed
        };
    }
    match cftype_as_string(item)?.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "unchecked" => Some(false),
        "1" | "true" | "on" | "checked" => Some(true),
        _ => None,
    }
}

fn ax_checked(role: &str, value: &CFType) -> Option<bool> {
    match role {
        "AXCheckBox" | "AXSwitch" | "AXRadioButton" => cftype_as_bool(value),
        _ => None,
    }
}

fn compact_wrapper(frame: Rect, group: Rect) -> bool {
    (8.0..=80.0).contains(&group.width)
        && (8.0..=48.0).contains(&group.height)
        && group.contains(frame.center())
}

// Electron sometimes exposes a visually hidden input inside the switch's wrapper.
// Only inherit a compact frame from a group containing this input and nothing else.
fn toggle_frame(elem: AXUIElementRef, role: &str, frame: Option<Rect>) -> Option<Rect> {
    let b = frame?;
    if !matches!(role, "AXCheckBox" | "AXSwitch") || (b.width > 1. && b.height > 1.) {
        return frame;
    }
    if let Some(parent) = copy_single_element_attr(elem, "AXParent")
        && copy_string_attr(parent.0, "AXRole").as_deref() == Some("AXGroup")
        && let Some(p) = copy_rect_attr(parent.0)
        && compact_wrapper(b, p)
        && let [child] = copy_children(parent.0).as_slice()
        // SAFETY: both AX elements are live for the duration of the comparison.
        && unsafe { core_foundation::base::CFEqual(child.0.cast(), elem.cast()) != 0 }
    {
        return Some(p);
    }
    frame
}

fn cftype_pair_as_rect(pos_raw: &CFType, size_raw: &CFType) -> Option<Rect> {
    if !is_ax_value(pos_raw.as_CFTypeRef()) || !is_ax_value(size_raw.as_CFTypeRef()) {
        return None;
    }
    let mut pt = CGPoint::new(0.0, 0.0);
    let mut sz = CGSize::new(0.0, 0.0);
    // SAFETY: Verified CFTypeID == AXValueGetTypeID() before calling AXValueGetValue.
    let ok_pt = unsafe {
        AXValueGetValue(
            pos_raw.as_CFTypeRef() as AXValueRef,
            kAXValueTypeCGPoint,
            &mut pt as *mut _ as *mut c_void,
        )
    };
    let ok_sz = unsafe {
        AXValueGetValue(
            size_raw.as_CFTypeRef() as AXValueRef,
            kAXValueTypeCGSize,
            &mut sz as *mut _ as *mut c_void,
        )
    };
    if ok_pt && ok_sz {
        Some(Rect {
            x: pt.x,
            y: pt.y,
            width: sz.width,
            height: sz.height,
        })
    } else {
        None
    }
}

fn copy_node_attrs_batched(elem: AXUIElementRef) -> BatchedAxAttrs {
    let attr_names = CFArray::from_CFTypes(&[
        CFString::new("AXRole"),
        CFString::new("AXTitle"),
        CFString::new("AXDescription"),
        CFString::new("AXValue"),
        CFString::new("AXHelp"),
        CFString::new("AXIdentifier"),
        CFString::new("AXPlaceholderValue"),
        CFString::new("AXEnabled"),
        CFString::new("AXFocused"),
        CFString::new("AXPosition"),
        CFString::new("AXSize"),
        CFString::new("AXSubrole"),
    ]);

    let mut out_ref: CFArrayRef = std::ptr::null();
    // options = 0: do not abort batch if individual attributes return AXError sentinel values.
    let err = unsafe {
        AXUIElementCopyMultipleAttributeValues(
            elem,
            attr_names.as_concrete_TypeRef(),
            0,
            &mut out_ref,
        )
    };

    if err == kAXErrorSuccess && !out_ref.is_null() {
        let vals: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(out_ref) };
        if vals.len() >= 11 {
            let mut role = vals
                .get(0)
                .and_then(|v| cftype_as_string(&v))
                .unwrap_or_else(|| "AXUnknown".to_string());
            if matches!(role.as_str(), "AXGroup" | "AXWindow" | "AXCheckBox")
                && let Some(sub) = vals.get(11).and_then(|v| cftype_as_string(&v))
                && matches!(sub.as_str(), "AXDialog" | "AXSystemDialog" | "AXSwitch")
            {
                role = sub;
            }
            let title = vals
                .get(1)
                .and_then(|v| cftype_as_string(&v))
                .filter(|s| !s.trim().is_empty());
            let ax_desc = vals.get(2).and_then(|v| cftype_as_string(&v));
            let checked = vals.get(3).and_then(|v| ax_checked(&role, &v));
            let value = vals
                .get(3)
                .and_then(|v| cftype_as_string(&v))
                .filter(|_| checked.is_none());
            let description = vals.get(4).and_then(|v| cftype_as_string(&v));
            let identifier = vals.get(5).and_then(|v| cftype_as_string(&v));
            let placeholder = vals.get(6).and_then(|v| cftype_as_string(&v));
            let enabled = vals.get(7).and_then(|v| cftype_as_bool(&v)).unwrap_or(true);
            let focused = vals.get(8).and_then(|v| cftype_as_bool(&v)).unwrap_or(false);
            let bounds = match (vals.get(9), vals.get(10)) {
                (Some(pos), Some(sz)) => cftype_pair_as_rect(&pos, &sz),
                _ => None,
            };
            let name = title.or(ax_desc).or_else(|| placeholder.clone());
            return BatchedAxAttrs {
                bounds: toggle_frame(elem, &role, bounds),
                checked,
                role,
                name,
                value,
                description,
                identifier,
                placeholder,
                enabled,
                focused,
            };
        }
    }

    // Fallback to individual attribute IPC calls if batching is unsupported for this element.
    let role = copy_string_attr(elem, "AXSubrole")
        .filter(|s| matches!(s.as_str(), "AXDialog" | "AXSystemDialog" | "AXSwitch"))
        .or_else(|| copy_string_attr(elem, "AXRole"))
        .unwrap_or_else(|| "AXUnknown".to_string());
    let placeholder = copy_string_attr(elem, "AXPlaceholderValue");
    let name = copy_string_attr(elem, "AXTitle")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| copy_string_attr(elem, "AXDescription"))
        .or_else(|| placeholder.clone());
    let value = copy_attr_raw(elem, "AXValue");
    let checked = value.as_ref().and_then(|v| ax_checked(&role, v));
    BatchedAxAttrs {
        bounds: toggle_frame(elem, &role, copy_rect_attr(elem)),
        checked,
        role,
        name,
        value: value
            .as_ref()
            .and_then(cftype_as_string)
            .filter(|_| checked.is_none()),
        description: copy_string_attr(elem, "AXHelp"),
        identifier: copy_string_attr(elem, "AXIdentifier"),
        placeholder,
        enabled: copy_bool_attr(elem, "AXEnabled").unwrap_or(true),
        focused: copy_bool_attr(elem, "AXFocused").unwrap_or(false),
    }
}

fn copy_children_for_node(elem: AXUIElementRef, role: &str) -> (Vec<OwnedAxElement>, bool) {
    if matches!(role, "AXOutline" | "AXTable" | "AXList" | "AXBrowser") {
        let visible = copy_children_by_attr(elem, "AXVisibleChildren");
        if !visible.is_empty() {
            return (visible, true);
        }
    }
    (copy_children(elem), false)
}

#[allow(clippy::too_many_arguments)]
fn build_ax_node(
    elem: AXUIElementRef,
    path: &str,
    depth: usize,
    counter: &mut usize,
    node_cap: usize,
    start: Instant,
    deadline: Duration,
    ancestors: &mut Vec<AXUIElementRef>,
) -> UiNode {
    let attrs = copy_node_attrs_batched(elem);
    let actions = if matches!(
        attrs.role.as_str(),
        "AXStaticText"
            | "AXImage"
            | "AXUnknown"
            | "AXGroup"
            | "AXScrollArea"
            | "AXSplitGroup"
            | "AXWindow"
            | "AXWebArea"
            | "AXList"
            | "AXOutline"
            | "AXTable"
    ) {
        Vec::new()
    } else {
        copy_actions(elem)
    };

    let ref_id = format!("e{}", *counter);
    *counter += 1;

    let mut children = Vec::new();
    let effective_cap = node_cap.min(AX_MAX_NODES);
    if depth < AX_MAX_DEPTH && *counter < effective_cap && start.elapsed() < deadline {
        ancestors.push(elem);
        let (raw_children, used_visible) = copy_children_for_node(elem, &attrs.role);
        let total_siblings = raw_children.len();
        for (idx, child) in raw_children.into_iter().enumerate() {
            if *counter >= effective_cap || start.elapsed() >= deadline {
                break;
            }
            let is_cycle = ancestors.iter().any(|&a| unsafe {
                core_foundation::base::CFEqual(a as *const c_void, child.0 as *const c_void) != 0
            });
            if is_cycle {
                continue;
            }
            let sub_cap = child_node_cap(*counter, effective_cap, depth, idx, total_siblings);
            if *counter >= sub_cap {
                continue;
            }
            let child_path = if used_visible {
                format!("{path}.v{idx}")
            } else {
                format!("{path}.{idx}")
            };
            children.push(build_ax_node(
                child.0,
                &child_path,
                depth + 1,
                counter,
                sub_cap,
                start,
                deadline,
                ancestors,
            ));
        }
        ancestors.pop();
    }

    let mut node = node_from_attrs(attrs, path, ref_id, actions, children);
    if node.is_toggle() || is_editable_ax_role(&node.role) {
        // A recycled AXChildren index alone is not an element identity.
        // SAFETY: build_ax_node owns the AX element for the whole traversal.
        let hash = unsafe { core_foundation::base::CFHash(elem.cast()) };
        node.backend_key = Some(format!("{path}#{hash}"));
    }
    node
}

fn node_from_attrs(
    attrs: BatchedAxAttrs,
    path: &str,
    ref_id: String,
    actions: Vec<String>,
    children: Vec<UiNode>,
) -> UiNode {
    UiNode {
        ref_id,
        role: attrs.role,
        name: attrs.name,
        value: attrs.value,
        description: attrs.description,
        url: None,
        identifier: attrs.identifier,
        placeholder: attrs.placeholder,
        bounds: attrs.bounds,
        enabled: attrs.enabled,
        focused: attrs.focused,
        checked: attrs.checked,
        actions,
        children,
        backend_key: Some(path.to_string()),
    }
}

fn live_toggle(
    pid: u32,
    window_id: u64,
    path: &str,
) -> Result<(OwnedAxElement, UiNode), PlatformError> {
    if !has_accessibility_permission_for_pid(pid) {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let elem = resolve_element_by_path(pid, path)?;
    let mut wid = 0;
    // SAFETY: the path resolution above retains elem, wid is a valid out parameter.
    if unsafe { _AXUIElementGetWindow(elem.0, &mut wid) } != kAXErrorSuccess
        || window_id == 0
        || u64::from(wid) != window_id
    {
        return Err(PlatformError::NotFound("AX window changed".into()));
    }
    let attrs = copy_node_attrs_batched(elem.0);
    Ok((
        elem,
        node_from_attrs(attrs, path, String::new(), vec![], vec![]),
    ))
}

pub(super) fn read_toggle(pid: u32, window_id: u64, path: &str) -> Option<UiNode> {
    live_toggle(pid, window_id, path).ok().map(|(_, node)| node)
}

// Electron pairs its web view host with an empty, identically sized native
// layout group. This exception must never apply to content inside the WebArea.
fn empty_host_peer(peer: AXUIElementRef, host: AXUIElementRef, frame: Rect) -> bool {
    let attrs = copy_node_attrs_batched(peer);
    attrs.role == "AXGroup"
        && !attrs.focused
        && attrs.name.as_deref().is_none_or(str::is_empty)
        && attrs.identifier.as_deref().is_none_or(str::is_empty)
        && attrs.bounds == Some(frame)
        && copy_rect_attr(host) == Some(frame)
        && copy_string_attr(host, "AXRole").as_deref() == Some("AXGroup")
        && copy_attr_raw(peer, "AXChildren")
            .and_then(|v| v.downcast::<CFArray>())
            .is_some_and(|children| children.is_empty())
        && !copy_actions(peer).iter().any(|action| action == "AXPress")
}

// AppKit can return AXMenuBar for every point beyond the display. Only for our
// own tucked WebArea, require a unique path through the live window at that point.
fn unique_window_hit(elem: AXUIElementRef, window_id: u64, bounds: Rect) -> bool {
    let start = Instant::now();
    let pt = bounds.center();
    let mut web = false;
    // SAFETY: caller retains elem for the whole hit test.
    let Some(mut child) = (unsafe { OwnedAxElement::from_borrowed(elem) }) else {
        return false;
    };
    for _ in 0..AX_MAX_DEPTH {
        let Some(parent) = copy_single_element_attr(child.0, "AXParent") else {
            return false;
        };
        let Some(frame) = copy_rect_attr(parent.0).filter(|r| r.contains(pt)) else {
            return false;
        };
        let role = copy_string_attr(parent.0, "AXRole");
        let mut found = false;
        let children = copy_children(parent.0);
        for other in &children {
            if start.elapsed() > Duration::from_millis(250) {
                return false;
            }
            // SAFETY: both elements are retained for this comparison.
            if unsafe { core_foundation::base::CFEqual(other.0.cast(), child.0.cast()) != 0 } {
                found = true;
            } else if copy_rect_attr(other.0).is_none_or(|r| r.contains(pt))
                && !(web
                    && children.len() == 2
                    && role.as_deref() == Some("AXGroup")
                    && empty_host_peer(other.0, child.0, frame))
            {
                return false;
            }
        }
        if !found {
            return false;
        }
        match role.as_deref() {
            Some("AXWebArea") => web = true,
            Some("AXWindow") => {
                let mut wid = 0;
                // SAFETY: parent is retained and wid is a writable out parameter.
                return web
                    && unsafe { _AXUIElementGetWindow(parent.0, &mut wid) } == kAXErrorSuccess
                    && u64::from(wid) == window_id;
            }
            None => return false,
            _ => {}
        }
        child = parent;
    }
    false
}

fn hit_is_toggle(
    pid: u32,
    window_id: u64,
    window: Rect,
    elem: AXUIElementRef,
    bounds: Rect,
    explicit_bg_msg: bool,
) -> bool {
    let Some(app) =
        (unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) })
    else {
        return false;
    };
    let pt = bounds.center();
    let mut hit = std::ptr::null_mut();
    // SAFETY: app is retained and successful Copy returns an owned AX element.
    if unsafe { AXUIElementCopyElementAtPosition(app.0, pt.x as f32, pt.y as f32, &mut hit) }
        != kAXErrorSuccess
    {
        return false;
    }
    let Some(hit) = (unsafe { OwnedAxElement::from_create(hit) }) else {
        return false;
    };
    if unsafe { core_foundation::base::CFEqual(hit.0.cast(), elem.cast()) != 0 } {
        return true;
    }
    if copy_string_attr(hit.0, "AXRole").as_deref() == Some("AXMenuBar") {
        // AX geometry cannot account for DOM-only pointer interceptors.
        // Auto and its retries require a real hit, never geometry alone.
        return explicit_bg_msg
            && super::window_tuck::global_window_tucker()
                .owns_offscreen_point(pid, window_id, window, pt)
            && unique_window_hit(elem, window_id, bounds);
    }
    // Only a previously validated sole-child wrapper may stand in for a hidden input.
    copy_rect_attr(elem)
        .is_some_and(|b| (b.width <= 1. || b.height <= 1.) && compact_wrapper(b, bounds))
        && copy_rect_attr(hit.0) == Some(bounds)
        && copy_single_element_attr(elem, "AXParent").is_some_and(|p| unsafe {
            core_foundation::base::CFEqual(hit.0.cast(), p.0.cast()) != 0
        })
}

fn inside_web_area(elem: AXUIElementRef) -> bool {
    let mut current = copy_single_element_attr(elem, "AXParent");
    for _ in 0..AX_MAX_DEPTH {
        let Some(parent) = current else { break };
        match copy_string_attr(parent.0, "AXRole").as_deref() {
            Some("AXWebArea") => return true,
            Some("AXWindow") | None => break,
            _ => current = copy_single_element_attr(parent.0, "AXParent"),
        }
    }
    false
}

/// Revalidate and press the same retained AX element, without the generic hit-test retry.
pub(super) fn deliver_toggle(
    pid: u32,
    window_id: u64,
    expected: &UiNode,
    preference: anycu_core::ActionChannelPreference,
    hold_ms: u64,
    is_fallback: bool,
) -> Result<anycu_core::ChannelKind, PlatformError> {
    use anycu_core::{ActionChannelPreference as Pref, ChannelKind};
    let path = expected
        .backend_key
        .as_deref()
        .ok_or_else(|| PlatformError::NotFound("missing AX path".into()))?;
    let (elem, live) = live_toggle(pid, window_id, path)?;
    if !live.enabled
        || !live.is_toggle()
        || live.role != expected.role
        || live.name != expected.name
        || live.identifier != expected.identifier
        || live.checked != expected.checked
        || live.bounds != expected.bounds
    {
        return Err(PlatformError::NotFound(
            "AX toggle changed before delivery".into(),
        ));
    }
    // For web-backed controls AXPress is asynchronous and can focus without toggling.
    // Prefer one validated window event up front, never race an accepted AXPress.
    let pixel = matches!(preference, Pref::BgMsg | Pref::Skylight);
    let explicit_bg_msg = preference == Pref::BgMsg && !is_fallback;
    let web = preference == Pref::Auto
        && live.checked.is_some()
        && live.bounds.is_some_and(|r| r.width >= 4. && r.height >= 4.)
        && !super::capture::is_screen_locked()
        && inside_web_area(elem.0);
    if pixel || web {
        if super::capture::is_screen_locked() {
            return Err(PlatformError::ScreenLocked);
        }
        let window = super::apps::window_bounds_by_id(window_id);
        let bounds = live
            .bounds
            .filter(|r| r.width >= 4. && r.height >= 4.)
            .ok_or_else(|| PlatformError::NotFound("tiny AX toggle".into()))?;
        let pt = bounds.center();
        if let Some(window) = window.filter(|r| r.contains(pt))
            && super::apps::topmost_overlay_at_point(pid, window_id, pt).is_none()
            && super::apps::is_window_on_screen_by_id(window_id) == Some(true)
            && hit_is_toggle(pid, window_id, window, elem.0, bounds, explicit_bg_msg)
            && super::apps::window_bounds_by_id(window_id) == Some(window)
        {
            let current = copy_node_attrs_batched(elem.0);
            if !current.enabled
                || current.checked != live.checked
                || current.bounds != live.bounds
                || current.role != live.role
                || current.name != live.name
                || current.identifier != live.identifier
            {
                return Err(PlatformError::NotFound(
                    "AX toggle changed during hit test".into(),
                ));
            }
            super::input::post_mouse_click_to_pid(
                pid,
                window_id,
                Some(window),
                pt,
                anycu_core::MouseButton::Left,
                1,
                hold_ms,
            )?;
            return Ok(ChannelKind::BgMsg);
        }
        if pixel {
            return Err(PlatformError::NotFound(
                "AX toggle obscured or outside window".into(),
            ));
        }
        // Auto preflight posted nothing. The retained AX element is still grounded.
    }
    let action = CFString::new("AXPress");
    // SAFETY: both the element and the CF action name are retained during IPC.
    let err = unsafe { AXUIElementPerformAction(elem.0, action.as_concrete_TypeRef()) };
    if err == kAXErrorSuccess {
        Ok(ChannelKind::Ax)
    } else if err == kAXErrorAPIDisabled {
        Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ))
    } else if err == accessibility_sys::kAXErrorActionUnsupported {
        Err(PlatformError::BackgroundDeliveryUnsupported(
            "AXPress unsupported".into(),
        ))
    } else {
        Err(PlatformError::Internal(format!(
            "AXPress returned AXError {err}"
        )))
    }
}

fn resolve_element_by_path(pid: u32, path: &str) -> Result<OwnedAxElement, PlatformError> {
    let (path, fingerprint) = path
        .split_once('#')
        .map_or((path, None), |(p, hash)| (p, Some(hash)));
    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }
        .ok_or_else(|| PlatformError::NotFound(format!("AX app pid {pid}")))?;

    let mut parts = path.split('.');
    let root_token = parts
        .next()
        .ok_or_else(|| PlatformError::NotFound(format!("invalid AX path `{path}`")))?;

    let mut current = if let Some(extras_idx) = root_token.strip_prefix('x').and_then(|s| s.parse::<usize>().ok()) {
        if extras_idx != 0 {
            return Err(PlatformError::NotFound(format!("invalid AX extras path `{path}`")));
        }
        copy_single_element_attr_checked(app.0, "AXExtrasMenuBar")?
            .ok_or_else(|| PlatformError::NotFound("AXExtrasMenuBar unavailable".into()))?
    } else if let Some(win_token) = root_token.strip_prefix('w').and_then(|s| s.parse::<usize>().ok()) {
        let windows = copy_children_by_attr_checked(app.0, "AXWindows")?;
        windows
            .into_iter()
            .nth(win_token)
            .ok_or_else(|| PlatformError::NotFound(format!("AX window index {win_token} vanished")))?
    } else {
        return Err(PlatformError::NotFound(format!("invalid AX path `{path}`")));
    };

    for idx_str in parts {
        let (attr, num_str) = if let Some(rest) = idx_str.strip_prefix('v') {
            ("AXVisibleChildren", rest)
        } else {
            ("AXChildren", idx_str)
        };
        let idx = num_str
            .parse::<usize>()
            .map_err(|_| PlatformError::NotFound(format!("invalid AX path `{path}`")))?;
        let children = copy_children_by_attr(current.0, attr);
        current = children
            .into_iter()
            .nth(idx)
            .ok_or_else(|| PlatformError::NotFound(format!("AX child `{path}` vanished")))?;
    }

    if let Some(hash) = fingerprint
        // SAFETY: current retains the resolved node.
        && hash.parse::<usize>().ok() != Some(unsafe { core_foundation::base::CFHash(current.0.cast()) })
    {
        return Err(PlatformError::NotFound(
            "AX element at path was replaced".into(),
        ));
    }
    Ok(current)
}

fn is_actionable_press_role(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXLink"
            | "AXMenuItem"
            | "AXCheckBox"
            | "AXSwitch"
            | "AXRadioButton"
            | "AXPopUpButton"
            | "AXMenuButton"
            | "AXTab"
            | "AXDisclosureTriangle"
            | "AXComboBox"
    )
}

fn is_non_actionable_layout_role(role: &str) -> bool {
    matches!(
        role,
        "AXGroup" | "AXWebArea" | "AXScrollArea" | "AXWindow" | "AXSplitGroup"
    )
}

fn is_editable_ax_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox"
    )
}

fn compose_ax_text(existing: Option<&str>, incoming: &str, append: bool) -> String {
    if !append {
        return incoming.to_string();
    }
    match existing {
        Some(prev) if !prev.is_empty() => format!("{prev}{incoming}"),
        _ => incoming.to_string(),
    }
}

fn matches_text_target(
    window_id: u64,
    actual: Option<u64>,
    point: Option<Point>,
    bounds: Option<Rect>,
) -> bool {
    window_id != 0
        && actual == Some(window_id)
        && point.is_none_or(|pt| bounds.is_some_and(|rect| rect.contains(pt)))
}

fn write_and_verify(
    incoming: &str,
    append: bool,
    mut read: impl FnMut() -> Option<String>,
    write: impl FnOnce(&str) -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    let before = read();
    if append && before.is_none() {
        return Err(PlatformError::BackgroundDeliveryUnsupported(
            "cannot append to an unreadable AXValue".into(),
        ));
    }
    let expected = compose_ax_text(before.as_deref(), incoming, append);
    if before.as_deref() == Some(&expected) {
        return Ok(());
    }
    write(&expected)?;
    // Some frameworks acknowledge before updating their AX cache. Retry reads
    // only: a late append or a lost reply must never cause a second delivery.
    for delay in [0, 20, 40, 80, 120] {
        std::thread::sleep(Duration::from_millis(delay));
        if read().as_deref() == Some(&expected) {
            return Ok(());
        }
    }
    Err(PlatformError::ObservationChanged(
        "AX write unconfirmed: value did not match; observe before retrying".into(),
    ))
}

fn write_ax_value_on_element(elem: AXUIElementRef, value: &str) -> Result<(), PlatformError> {
    let attr = CFString::new("AXValue");
    let val = CFString::new(value);
    let err = unsafe {
        AXUIElementSetAttributeValue(
            elem,
            attr.as_concrete_TypeRef(),
            val.as_concrete_TypeRef() as *const c_void,
        )
    };
    ax_write_status(err)
}

fn ax_write_status(err: AXError) -> Result<(), PlatformError> {
    if err == kAXErrorSuccess {
        Ok(())
    } else if err == kAXErrorAPIDisabled {
        Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ))
    } else if err == accessibility_sys::kAXErrorCannotComplete {
        Err(PlatformError::TextDeliveryUnknown)
    } else {
        Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "AXSetAttributeValue(AXValue) returned AXError {err}"
        )))
    }
}

pub fn perform_ax_press_by_path(pid: u32, path: &str) -> Result<(), PlatformError> {
    if !has_accessibility_permission_for_pid(pid) {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let elem = resolve_element_by_path(pid, path)?;
    let role = copy_string_attr(elem.0, "AXRole").unwrap_or_default();
    if is_non_actionable_layout_role(&role) {
        let label = copy_string_attr(elem.0, "AXTitle")
            .or_else(|| copy_string_attr(elem.0, "AXDescription"))
            .unwrap_or_default();
        if label.trim().is_empty() {
            return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
                "refusing no-op AXPress on unlabeled layout container `{role}`"
            )));
        }
    }
    let action = CFString::new("AXPress");
    let err = unsafe { AXUIElementPerformAction(elem.0, action.as_concrete_TypeRef()) };
    if err == kAXErrorSuccess {
        Ok(())
    } else if err == kAXErrorAPIDisabled {
        Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ))
    } else {
        Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "AXPress returned AXError {err}"
        )))
    }
}

fn submit_verified_text(
    field: &OwnedAxElement,
    focused: Option<&OwnedAxElement>,
    send: impl FnOnce() -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    // SAFETY: both AX handles stay retained for the duration of CFEqual.
    let same = focused.is_some_and(|active| unsafe {
        core_foundation::base::CFEqual(field.0.cast(), active.0.cast()) != 0
    });
    let result = if same {
        send()
    } else {
        Err(PlatformError::BackgroundDeliveryUnsupported(
            "cannot confirm focus on the written field".into(),
        ))
    };
    result.map_err(|cause| PlatformError::TextNotSubmitted(Box::new(cause)))
}

fn focused_field_in_window(pid: u32, window_id: u64) -> Option<OwnedAxElement> {
    // SAFETY: the created application is retained until the focus query completes.
    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }?;
    configure_ax_app(pid, app.0);
    let focused = copy_single_element_attr(app.0, "AXFocusedUIElement")?;
    let mut wid = 0;
    // SAFETY: focused is retained and wid points to a writable window ID.
    let status = unsafe { _AXUIElementGetWindow(focused.0, &mut wid) };
    (status == kAXErrorSuccess && u64::from(wid) == window_id).then_some(focused)
}

/// `Ok(false)` means no write was attempted. Never fall back after an AX write.
pub(super) fn try_write_text(
    pid: u32,
    window_id: u64,
    path: Option<&str>,
    point: Option<Point>,
    value: &str,
    append: bool,
    submit: bool,
) -> Result<bool, PlatformError> {
    if !has_accessibility_permission_for_pid(pid) {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let mut elem = if let Some(path) = path {
        resolve_element_by_path(pid, path)?
    } else if let Some(pt) = point {
        let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }
            .ok_or_else(|| PlatformError::NotFound(format!("AX app pid {pid}")))?;
        configure_ax_app(pid, app.0);
        let mut hit = std::ptr::null_mut();
        // SAFETY: app is retained and successful Copy returns an owned element.
        let err =
            unsafe { AXUIElementCopyElementAtPosition(app.0, pt.x as f32, pt.y as f32, &mut hit) };
        if err == kAXErrorAPIDisabled {
            return Err(PlatformError::PermissionRequired(
                PermissionKind::Accessibility,
            ));
        }
        if err != kAXErrorSuccess || hit.is_null() {
            return Ok(false);
        }
        OwnedAxElement(hit)
    } else {
        return Ok(false);
    };

    // A glyph or placeholder may be nested in the field. Never search arbitrary
    // siblings/descendants or set AXValue on the window itself (Qt accepts it).
    for _ in 0..5 {
        let role = copy_string_attr(elem.0, "AXRole").unwrap_or_default();
        if matches!(role.as_str(), "AXApplication" | "AXWindow" | "AXMenuBar") {
            break;
        }
        let editable = copy_bool_attr(elem.0, "AXEditable");
        if is_editable_ax_role(&role) || editable == Some(true) {
            let mut wid = 0;
            // SAFETY: elem is retained, wid is writable for this call.
            let actual = (unsafe { _AXUIElementGetWindow(elem.0, &mut wid) } == kAXErrorSuccess)
                .then_some(u64::from(wid));
            if !matches_text_target(window_id, actual, point, copy_rect_attr(elem.0)) {
                return Err(PlatformError::NotFound("AX text target changed".into()));
            }
            if editable == Some(false)
                || copy_bool_attr(elem.0, "AXEnabled") == Some(false)
                || copy_string_attr(elem.0, "AXSubrole").as_deref() == Some("AXSecureTextField")
            {
                return Err(PlatformError::BackgroundDeliveryUnsupported(
                    "AX field is read-only, disabled or protected".into(),
                ));
            }
            let attr = CFString::new("AXValue");
            let mut writable = 0;
            // SAFETY: elem and attr are retained and writable is a Boolean out parameter.
            let err = unsafe {
                accessibility_sys::AXUIElementIsAttributeSettable(
                    elem.0,
                    attr.as_concrete_TypeRef(),
                    &mut writable,
                )
            };
            if err != kAXErrorSuccess || writable == 0 {
                return Ok(false);
            }
            write_and_verify(
                value,
                append,
                || copy_string_attr(elem.0, "AXValue"),
                |text| write_ax_value_on_element(elem.0, text),
            )?;
            if submit {
                let focused = focused_field_in_window(pid, window_id);
                submit_verified_text(&elem, focused.as_ref(), || {
                    super::input::post_key_sequence_to_pid(pid, window_id, "return")
                })?;
            }
            return Ok(true);
        }
        let Some(parent) = copy_single_element_attr(elem.0, "AXParent") else {
            break;
        };
        elem = parent;
    }
    if path.is_some() {
        return Err(PlatformError::BackgroundDeliveryUnsupported(
            "AX ref is not an editable field".into(),
        ));
    }
    Ok(false)
}

pub fn perform_ax_hit_test_press(pid: u32, x: f64, y: f64) -> Result<(), PlatformError> {
    if !has_accessibility_permission_for_pid(pid) {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }
        .ok_or_else(|| PlatformError::NotFound(format!("AX app pid {pid}")))?;
    configure_ax_app(pid, app.0);

    let mut hit: AXUIElementRef = std::ptr::null_mut();
    let err = unsafe { AXUIElementCopyElementAtPosition(app.0, x as f32, y as f32, &mut hit) };
    if err == kAXErrorAPIDisabled {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    if err != kAXErrorSuccess || hit.is_null() {
        return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "AXCopyElementAtPosition returned AXError {err}"
        )));
    }
    let mut cur = unsafe { OwnedAxElement::from_create(hit) };
    let action = CFString::new("AXPress");
    for _ in 0..5 {
        let Some(elem) = cur else {
            break;
        };
        let role = copy_string_attr(elem.0, "AXRole").unwrap_or_default();
        if is_actionable_press_role(&role) {
            let press_err =
                unsafe { AXUIElementPerformAction(elem.0, action.as_concrete_TypeRef()) };
            if press_err == kAXErrorSuccess {
                return Ok(());
            }
            if press_err == kAXErrorAPIDisabled {
                return Err(PlatformError::PermissionRequired(
                    PermissionKind::Accessibility,
                ));
            }
        } else if is_editable_ax_role(&role) {
            let focus_attr = CFString::new("AXFocused");
            let focus_val = CFBoolean::true_value();
            let focus_err = unsafe {
                AXUIElementSetAttributeValue(
                    elem.0,
                    focus_attr.as_concrete_TypeRef(),
                    focus_val.as_CFTypeRef(),
                )
            };
            if focus_err == kAXErrorAPIDisabled {
                return Err(PlatformError::PermissionRequired(
                    PermissionKind::Accessibility,
                ));
            }
            let _ = unsafe { AXUIElementPerformAction(elem.0, action.as_concrete_TypeRef()) };
            if focus_err == kAXErrorSuccess {
                return Ok(());
            }
        }
        cur = copy_single_element_attr(elem.0, "AXParent");
    }
    Err(PlatformError::BackgroundDeliveryUnsupported(format!(
        "no actionable AX element found at ({x},{y})"
    )))
}

fn find_menu_item_matching(root: AXUIElementRef, target_lc: &str, depth: usize) -> Option<OwnedAxElement> {
    if depth > 4 {
        return None;
    }
    for child in copy_children(root) {
        let role = copy_string_attr(child.0, "AXRole").unwrap_or_default();
        if role == "AXMenuItem" || role == "AXStaticText" {
            let title = copy_string_attr(child.0, "AXTitle")
                .or_else(|| copy_string_attr(child.0, "AXDescription"))
                .unwrap_or_default();
            if !title.is_empty() && title.trim().eq_ignore_ascii_case(target_lc) {
                return Some(child);
            }
        }
        if let Some(found) = find_menu_item_matching(child.0, target_lc, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// Selects a menu/combo item or assigns `AXValue` on an `AXPopUpButton` / `AXComboBox` / `AXMenuButton`.
pub fn perform_ax_select_by_path(pid: u32, path: &str, value: &str) -> Result<(), PlatformError> {
    if !has_accessibility_permission_for_pid(pid) {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let elem = resolve_element_by_path(pid, path)?;
    let role = copy_string_attr(elem.0, "AXRole").unwrap_or_default();
    let target_lc = value.trim().to_ascii_lowercase();

    if matches!(role.as_str(), "AXPopUpButton" | "AXComboBox" | "AXMenuButton") {
        if let Some(item) = find_menu_item_matching(elem.0, &target_lc, 0) {
            let action = CFString::new("AXPress");
            let err = unsafe { AXUIElementPerformAction(item.0, action.as_concrete_TypeRef()) };
            if err == kAXErrorSuccess {
                return Ok(());
            }
            if err == kAXErrorAPIDisabled {
                return Err(PlatformError::PermissionRequired(
                    PermissionKind::Accessibility,
                ));
            }
        }
        let action = CFString::new("AXPress");
        let open_err = unsafe { AXUIElementPerformAction(elem.0, action.as_concrete_TypeRef()) };
        if open_err == kAXErrorAPIDisabled {
            return Err(PlatformError::PermissionRequired(
                PermissionKind::Accessibility,
            ));
        }
        if open_err == kAXErrorSuccess {
            std::thread::sleep(Duration::from_millis(75));
            if let Some(item) = find_menu_item_matching(elem.0, &target_lc, 0) {
                let err = unsafe { AXUIElementPerformAction(item.0, action.as_concrete_TypeRef()) };
                if err == kAXErrorSuccess {
                    return Ok(());
                }
                if err == kAXErrorAPIDisabled {
                    return Err(PlatformError::PermissionRequired(
                        PermissionKind::Accessibility,
                    ));
                }
            }
        }
    }

    if matches!(role.as_str(), "AXPopUpButton" | "AXMenuButton") || is_editable_ax_role(&role) {
        return write_and_verify(
            value,
            false,
            || copy_string_attr(elem.0, "AXValue"),
            |text| write_ax_value_on_element(elem.0, text),
        );
    }
    Err(PlatformError::BackgroundDeliveryUnsupported(
        "not a selectable AX control".into(),
    ))
}

pub fn probe_ax_live() -> Result<(String, usize), PlatformError> {
    let trust = accessibility_trust_state();
    if trust == AccessibilityTrustState::NotTrusted {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let apps = crate::macos::apps::list_apps(true)?;
    let target = if trust == AccessibilityTrustState::ScopedAppsOnly {
        apps.iter()
            .find(|a| a.app_id == "com.apple.finder" && has_accessibility_permission_for_bundle(&a.app_id))
            .or_else(|| {
                apps.iter()
                    .find(|a| has_accessibility_permission_for_bundle(&a.app_id))
            })
            .ok_or(PlatformError::PermissionRequired(
                PermissionKind::Accessibility,
            ))?
    } else {
        apps.iter()
            .find(|a| a.app_id == "com.apple.finder")
            .or_else(|| apps.first())
            .ok_or_else(|| PlatformError::NotFound("no running app to probe AX".into()))?
    };

    let app_elem =
        unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(target.pid as i32)) }
            .ok_or_else(|| PlatformError::Internal("AXUIElementCreateApplication failed".into()))?;

    let cf_attr = CFString::new("AXWindows");
    let mut out: core_foundation::base::CFTypeRef = std::ptr::null();
    // SAFETY: `app_elem.0` is valid and `out` receives a retained CFTypeRef on kAXErrorSuccess.
    let err: AXError = unsafe {
        AXUIElementCopyAttributeValue(
            app_elem.0,
            cf_attr.as_concrete_TypeRef(),
            &mut out as *mut _,
        )
    };
    if err == kAXErrorAPIDisabled {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    if err != kAXErrorSuccess || out.is_null() {
        return Err(PlatformError::Internal(format!(
            "AXWindows for {} returned AXError {err}",
            target.name
        )));
    }
    let raw = unsafe { CFType::wrap_under_create_rule(out) };
    let win_count = raw
        .downcast::<CFArray>()
        .map(|arr| arr.len() as usize)
        .unwrap_or(0);

    Ok((target.name.clone(), win_count))
}

fn find_ax_window_element(pid: u32, window_id: u64) -> Result<OwnedAxElement, PlatformError> {
    if !has_accessibility_permission_for_pid(pid) {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }
        .ok_or_else(|| PlatformError::NotFound(format!("AX application pid {pid}")))?;
    configure_ax_app(pid, app.0);

    let raw_windows = copy_children_by_attr_checked(app.0, "AXWindows")?;
    let valid_windows: Vec<(usize, OwnedAxElement)> = raw_windows
        .into_iter()
        .enumerate()
        .filter(|(_, w)| {
            let eq_app = unsafe {
                core_foundation::base::CFEqual(w.0 as *const c_void, app.0 as *const c_void) != 0
            };
            if eq_app {
                return false;
            }
            let role = copy_string_attr(w.0, "AXRole").unwrap_or_default();
            role != "AXApplication"
        })
        .collect();

    choose_valid_window_pos(&valid_windows, window_id)
        .and_then(|pos| valid_windows.into_iter().nth(pos))
        .map(|(_, win)| win)
        .ok_or_else(|| PlatformError::NotFound(format!("AX window {window_id} for pid {pid}")))
}

pub(super) fn is_standard_window(pid: u32, window_id: u64) -> bool {
    find_ax_window_element(pid, window_id).is_ok_and(|win| {
        copy_string_attr(win.0, "AXSubrole").as_deref() == Some("AXStandardWindow")
            && copy_bool_attr(win.0, "AXModal") != Some(true)
            && copy_bool_attr(win.0, "AXMinimized") != Some(true)
    })
}

pub fn is_window_fullscreen(pid: u32, window_id: u64) -> bool {
    let Ok(win) = find_ax_window_element(pid, window_id) else {
        return false;
    };
    copy_bool_attr(win.0, "AXFullScreen").unwrap_or(false)
}

/// Moves a window via `AXPosition` WITHOUT modifying `AXSize`.
pub fn set_window_position(pid: u32, window_id: u64, x: f64, y: f64) -> Result<(), PlatformError> {
    let win = find_ax_window_element(pid, window_id)?;
    let mut pt = CGPoint::new(x, y);
    // SAFETY: `AXValueCreate` allocates a retained AXValueRef from `CGPoint`.
    let ax_val = unsafe { AXValueCreate(kAXValueTypeCGPoint, &mut pt as *mut _ as *mut c_void) };
    if ax_val.is_null() {
        return Err(PlatformError::Internal("AXValueCreate(CGPoint) returned null".into()));
    }
    let retained_val = unsafe { CFType::wrap_under_create_rule(ax_val as *const c_void) };
    let attr = CFString::new("AXPosition");
    // SAFETY: `win.0` is valid and `retained_val` is a retained AXValue(CGPoint).
    let err = unsafe {
        AXUIElementSetAttributeValue(
            win.0,
            attr.as_concrete_TypeRef(),
            retained_val.as_CFTypeRef(),
        )
    };
    if err == kAXErrorSuccess {
        Ok(())
    } else if err == kAXErrorAPIDisabled {
        Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ))
    } else {
        Err(PlatformError::Internal(format!(
            "AXSetAttributeValue(AXPosition) returned AXError {err}"
        )))
    }
}

/// Parses a single menu shortcut chord (`cmd+<letter>` or `cmd+shift+<letter>`) while excluding
/// focus-dependent editing shortcuts (`c/v/x/a/z/f` and `cmd+shift+z`).
pub(crate) fn parse_background_menu_shortcut(keys: &str) -> Option<(char, bool)> {
    let trimmed = keys.trim();
    if trimmed.is_empty() || trimmed.split_whitespace().count() != 1 {
        return None;
    }
    let mut has_cmd = false;
    let mut has_shift = false;
    let mut key_char: Option<char> = None;

    for raw_part in trimmed.split('+') {
        let part = raw_part.trim().to_ascii_lowercase();
        match part.as_str() {
            "cmd" | "command" | "meta" | "super" => has_cmd = true,
            "shift" => has_shift = true,
            "ctrl" | "control" | "alt" | "option" | "opt" => return None,
            token => {
                let mut chars = token.chars();
                let ch = chars.next()?;
                if chars.next().is_some() || !ch.is_ascii_alphabetic() {
                    return None;
                }
                if key_char.is_some() {
                    return None;
                }
                key_char = Some(ch.to_ascii_uppercase());
            }
        }
    }

    if !has_cmd {
        return None;
    }
    let ch = key_char?;
    if !has_shift && matches!(ch, 'C' | 'V' | 'X' | 'A' | 'Z' | 'F') {
        return None;
    }
    if has_shift && ch == 'Z' {
        return None;
    }
    Some((ch, has_shift))
}

pub fn try_press_menubar_shortcut(pid: u32, keys: &str) -> Result<bool, PlatformError> {
    let Some((target_char, need_shift)) = parse_background_menu_shortcut(keys) else {
        return Ok(false);
    };
    if !has_accessibility_permission_for_pid(pid) {
        return Ok(false);
    }
    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }
        .ok_or_else(|| PlatformError::NotFound(format!("AX application pid {pid}")))?;
    configure_ax_app(pid, app.0);

    let Some(menubar) = copy_single_element_attr(app.0, "AXMenuBar") else {
        return Ok(false);
    };

    let want_mods: i64 = if need_shift { 1 } else { 0 };
    let started = Instant::now();
    let deadline = Duration::from_millis(150);
    let mut visited = 0usize;
    let mut matches: Vec<OwnedAxElement> = Vec::new();
    let mut stack: Vec<(OwnedAxElement, usize)> = vec![(menubar, 0)];

    while let Some((node, depth)) = stack.pop() {
        if visited >= 500 || started.elapsed() >= deadline || matches.len() > 1 {
            break;
        }
        visited += 1;
        let role = copy_string_attr(node.0, "AXRole").unwrap_or_default();
        if role == "AXMenuItem" {
            let enabled = copy_bool_attr(node.0, "AXEnabled").unwrap_or(true);
            if enabled
                && let Some(cmd_char) = copy_string_attr(node.0, "AXMenuItemCmdChar")
                && let Some(ch) = cmd_char.trim().chars().next()
                && cmd_char.trim().chars().count() == 1
                && ch.to_ascii_uppercase() == target_char
            {
                let mods = copy_i64_attr(node.0, "AXMenuItemCmdModifiers").unwrap_or(0);
                if mods == want_mods {
                    matches.push(node);
                    continue;
                }
            }
        }
        if depth < 5 {
            for child in copy_children(node.0).into_iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }

    if matches.len() != 1 {
        return Ok(false);
    }
    let action = CFString::new("AXPress");
    let err = unsafe { AXUIElementPerformAction(matches[0].0, action.as_concrete_TypeRef()) };
    Ok(err == kAXErrorSuccess)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_compact_wrapper_can_supply_hidden_input_geometry() {
        let tiny = Rect {
            x: 1546.,
            y: 1056.,
            width: 1.,
            height: 1.,
        };
        let row = Rect {
            x: 1546.,
            y: 1048.,
            width: 308.,
            height: 16.,
        };
        assert!(!compact_wrapper(tiny, row));
        assert!(compact_wrapper(tiny, Rect { width: 24., ..row }));
        assert!(!compact_wrapper(
            tiny,
            Rect {
                width: 24.,
                x: 1590.,
                ..row
            }
        ));
    }

    #[test]
    fn switch_is_pressable_and_number_values_preserve_unknown() {
        assert!(is_actionable_press_role("AXSwitch"));
        assert_eq!(cftype_as_bool(&CFNumber::from(0).as_CFType()), Some(false));
        assert_eq!(cftype_as_bool(&CFNumber::from(1).as_CFType()), Some(true));
        assert_eq!(cftype_as_bool(&CFNumber::from(2).as_CFType()), None);
        assert_eq!(
            cftype_as_bool(&CFString::new("false").as_CFType()),
            Some(false)
        );
        assert_eq!(
            cftype_as_bool(&CFBoolean::true_value().as_CFType()),
            Some(true)
        );
    }

    #[test]
    fn actionable_and_editable_roles_classified_accurately() {
        assert!(is_actionable_press_role("AXButton"));
        assert!(is_actionable_press_role("AXMenuItem"));
        assert!(!is_actionable_press_role("AXGroup"));
        assert!(!is_actionable_press_role("AXWebArea"));

        assert!(is_non_actionable_layout_role("AXGroup"));
        assert!(is_non_actionable_layout_role("AXWebArea"));
        assert!(!is_non_actionable_layout_role("AXButton"));

        assert!(is_editable_ax_role("AXTextArea"));
        assert!(is_editable_ax_role("AXTextField"));
        assert!(!is_editable_ax_role("AXStaticText"));
    }

    #[test]
    fn compose_ax_text_handles_replace_and_append() {
        assert_eq!(compose_ax_text(Some("hi"), "hello", false), "hello");
        assert_eq!(compose_ax_text(Some("hi "), "world", true), "hi world");
        assert_eq!(compose_ax_text(Some(""), "world", true), "world");
        assert_eq!(compose_ax_text(None, "world", true), "world");
    }

    #[test]
    fn text_target_must_match_the_window_and_hit_point() {
        let rect = Rect {
            x: 10.,
            y: 10.,
            width: 150.,
            height: 26.,
        };
        let hit = Some(rect.center());
        assert!(matches_text_target(21, Some(21), hit, Some(rect)));
        assert!(!matches_text_target(21, Some(22), hit, Some(rect)));
        assert!(!matches_text_target(21, None, None, Some(rect)));
        assert!(!matches_text_target(21, Some(21), hit, None));
        let sibling = Rect { y: 80., ..rect };
        assert!(!matches_text_target(21, Some(21), hit, Some(sibling)));
    }

    #[test]
    fn missing_ax_write_reply_does_not_imply_non_delivery() {
        let result = write_and_verify(
            "x",
            true,
            || Some("before".into()),
            |_| ax_write_status(accessibility_sys::kAXErrorCannotComplete),
        );
        assert!(matches!(result, Err(PlatformError::TextDeliveryUnknown)));
        assert!(matches!(
            ax_write_status(accessibility_sys::kAXErrorAttributeUnsupported),
            Err(PlatformError::BackgroundDeliveryUnsupported(_))
        ));
        assert!(matches!(
            ax_write_status(kAXErrorAPIDisabled),
            Err(PlatformError::PermissionRequired(PermissionKind::Accessibility))
        ));
    }

    #[test]
    fn return_requires_the_exact_verified_ax_element_to_still_have_focus() {
        // Distinct, retained AX identities; no system focus or events are changed.
        let pid = std::process::id() as i32;
        let field =
            unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid)) }.unwrap();
        let other = unsafe {
            OwnedAxElement::from_create(accessibility_sys::AXUIElementCreateSystemWide())
        }
        .unwrap();
        let mut sent = 0;
        for focused in [None, Some(&other)] {
            let outcome = submit_verified_text(&field, focused, || {
                sent += 1;
                Ok(())
            });
            assert!(outcome.is_err());
        }
        assert_eq!(sent, 0);
        submit_verified_text(&field, Some(&field), || {
            sent += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(sent, 1);
    }

    #[test]
    fn ax_ack_requires_exact_readback_and_never_replays_a_delayed_append() {
        let mut values = ["old", "old", "old123"].into_iter();
        let mut writes = Vec::new();
        let result = write_and_verify(
            "123",
            true,
            || values.next().map(str::to_owned),
            |s| {
                writes.push(s.to_owned());
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(writes, ["old123"]);
        for value in [Some(""), Some("before"), Some("1234"), None] {
            let result = write_and_verify("123", false, || value.map(str::to_owned), |_| Ok(()));
            assert!(
                result.is_err(),
                "mismatched or unreadable AXValue: {value:?}"
            );
        }
        assert!(
            write_and_verify(
                "123",
                true,
                || None,
                |_| panic!("append cannot replace an unknown value"),
            )
            .is_err()
        );
    }

    #[test]
    fn sibling_budget_reserves_headroom_for_trailing_composer_and_modals() {
        // Middle sibling (e.g. long chat list at idx=1 of 3) leaves budget reserved for idx=2 (composer).
        let cap_for_chat = child_node_cap(100, 4000, 12, 1, 3);
        assert!(cap_for_chat < 4000);
        assert_eq!(4000 - cap_for_chat, 120);
        // Trailing sibling gets full remaining budget.
        assert_eq!(child_node_cap(3880, 4000, 12, 2, 3), 4000);
    }

    #[test]
    fn background_menu_shortcut_parser_excludes_editing_chords_and_multi_chords() {
        assert_eq!(parse_background_menu_shortcut("cmd+n"), Some(('N', false)));
        assert_eq!(
            parse_background_menu_shortcut("cmd+shift+s"),
            Some(('S', true))
        );
        assert_eq!(parse_background_menu_shortcut("cmd+o"), Some(('O', false)));

        // Editing chords stay on CGEventPostToPid.
        for edit in ["cmd+c", "cmd+v", "cmd+x", "cmd+a", "cmd+z", "cmd+f", "cmd+shift+z"] {
            assert_eq!(parse_background_menu_shortcut(edit), None, "for {edit}");
        }
        // Multi-chord / non-cmd sequences rejected.
        assert_eq!(parse_background_menu_shortcut("cmd+a backspace"), None);
        assert_eq!(parse_background_menu_shortcut("ctrl+n"), None);
        assert_eq!(parse_background_menu_shortcut("cmd+alt+n"), None);
        assert_eq!(parse_background_menu_shortcut("return"), None);
    }
}
