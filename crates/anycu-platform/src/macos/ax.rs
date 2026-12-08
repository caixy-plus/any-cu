use std::ffi::c_void;
use std::time::{Duration, Instant};

use accessibility_sys::{
    AXError, AXUIElementCopyActionNames, AXUIElementCopyAttributeValue,
    AXUIElementCopyElementAtPosition, AXUIElementCreateApplication, AXUIElementPerformAction,
    AXUIElementRef, AXUIElementSetAttributeValue, AXUIElementSetMessagingTimeout, AXValueGetValue,
    AXValueRef, kAXErrorSuccess, kAXValueTypeCGPoint, kAXValueTypeCGSize,
};
use anycu_core::{PermissionKind, Rect, UiNode, UiTree};
use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::string::CFString;
use core_graphics::geometry::{CGPoint, CGSize};

use crate::PlatformError;
use crate::macos::permissions::has_accessibility_permission;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn _AXUIElementGetWindow(element: AXUIElementRef, out_wid: *mut u32) -> AXError;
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

fn copy_attr_raw(elem: AXUIElementRef, attr: &str) -> Option<CFType> {
    let cf_attr = CFString::new(attr);
    let mut out: core_foundation::base::CFTypeRef = std::ptr::null();
    // SAFETY: `elem` is valid and `out` receives a retained CFTypeRef on kAXErrorSuccess.
    let err: AXError = unsafe {
        AXUIElementCopyAttributeValue(elem, cf_attr.as_concrete_TypeRef(), &mut out as *mut _)
    };
    if err == kAXErrorSuccess && !out.is_null() {
        Some(unsafe { CFType::wrap_under_create_rule(out) })
    } else {
        None
    }
}

fn copy_string_attr(elem: AXUIElementRef, attr: &str) -> Option<String> {
    let val = copy_attr_raw(elem, attr)?;
    val.downcast::<CFString>().map(|s| s.to_string())
}

fn copy_bool_attr(elem: AXUIElementRef, attr: &str) -> Option<bool> {
    let val = copy_attr_raw(elem, attr)?;
    val.downcast::<CFBoolean>().map(bool::from)
}

fn copy_rect_attr(elem: AXUIElementRef) -> Option<Rect> {
    let pos_raw = copy_attr_raw(elem, "AXPosition")?;
    let size_raw = copy_attr_raw(elem, "AXSize")?;
    let mut pt = CGPoint::new(0.0, 0.0);
    let mut sz = CGSize::new(0.0, 0.0);
    // SAFETY: Validates AXValue type before writing into `pt` and `sz`.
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
    let ptr = raw.as_CFTypeRef() as AXUIElementRef;
    unsafe { OwnedAxElement::from_borrowed(ptr) }
}

/// Checks if a running PID exposes at least one menu bar status item via `AXExtrasMenuBar`.
pub fn extras_menu_bar_bounds(pid: u32) -> Option<Rect> {
    if !has_accessibility_permission() {
        return None;
    }
    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }?;
    unsafe { AXUIElementSetMessagingTimeout(app.0, 0.08) };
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

pub fn observe_ax_tree(pid: u32, window_id: u64) -> Result<UiTree, PlatformError> {
    if !has_accessibility_permission() {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }

    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }
        .ok_or_else(|| PlatformError::NotFound(format!("AX application pid {pid}")))?;

    // Bound individual AX IPC calls to avoid stalling on hung apps.
    unsafe { AXUIElementSetMessagingTimeout(app.0, 0.35) };

    // Best-effort opt-in for Qt / Electron apps to expose internal accessibility controls.
    for attr_name in ["AXManualAccessibility", "AXEnhancedUserInterface"] {
        let attr = CFString::new(attr_name);
        let val = CFBoolean::true_value();
        unsafe {
            let _ = AXUIElementSetAttributeValue(
                app.0,
                attr.as_concrete_TypeRef(),
                val.as_CFTypeRef(),
            );
        }
    }

    if window_id == 0 {
        let Some(extras) = copy_single_element_attr(app.0, "AXExtrasMenuBar") else {
            return Ok(UiTree {
                title: "[MenuBar]".into(),
                url: None,
                roots: Vec::new(),
            });
        };
        let start = Instant::now();
        let deadline = Duration::from_millis(650);
        let mut counter = 1usize;
        let root = build_ax_node(extras.0, "x0", 0, &mut counter, start, deadline);
        return Ok(UiTree {
            title: "[MenuBar]".into(),
            url: None,
            roots: vec![root],
        });
    }

    let windows = copy_children_by_attr(app.0, "AXWindows");
    if windows.is_empty() {
        return Ok(UiTree {
            title: String::new(),
            url: None,
            roots: Vec::new(),
        });
    }

    // Match window index via title/position if possible; default to primary window 0.
    let chosen_idx = choose_window_index(&windows, window_id);
    let win = &windows[chosen_idx];
    let title = copy_string_attr(win.0, "AXTitle").unwrap_or_default();

    let start = Instant::now();
    let deadline = Duration::from_millis(650);
    let mut counter = 1usize;
    let root_path = format!("w{chosen_idx}");
    let root = build_ax_node(win.0, &root_path, 0, &mut counter, start, deadline);

    Ok(UiTree {
        title,
        url: None,
        roots: vec![root],
    })
}

fn copy_children_by_attr(elem: AXUIElementRef, attr: &str) -> Vec<OwnedAxElement> {
    let Some(raw) = copy_attr_raw(elem, attr) else {
        return Vec::new();
    };
    let Some(arr) = raw.downcast::<CFArray>() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len() as usize);
    for item in arr.iter() {
        let ptr = (*item) as AXUIElementRef;
        if let Some(owned) = unsafe { OwnedAxElement::from_borrowed(ptr) } {
            out.push(owned);
        }
    }
    out
}

fn choose_window_index(windows: &[OwnedAxElement], window_id: u64) -> usize {
    if let Ok(target_wid) = u32::try_from(window_id) {
        for (idx, w) in windows.iter().enumerate() {
            let mut wid: u32 = 0;
            // SAFETY: `_AXUIElementGetWindow` is an ApplicationServices SPI taking a valid AXUIElementRef.
            let err = unsafe { _AXUIElementGetWindow(w.0, &mut wid) };
            if err == kAXErrorSuccess && wid == target_wid {
                return idx;
            }
        }
    }
    0
}

fn build_ax_node(
    elem: AXUIElementRef,
    path: &str,
    depth: usize,
    counter: &mut usize,
    start: Instant,
    deadline: Duration,
) -> UiNode {
    let role = copy_string_attr(elem, "AXRole").unwrap_or_else(|| "AXUnknown".to_string());
    let name = copy_string_attr(elem, "AXTitle")
        .or_else(|| copy_string_attr(elem, "AXDescription"))
        .or_else(|| copy_string_attr(elem, "AXPlaceholderValue"));
    let value = copy_string_attr(elem, "AXValue");
    let description = copy_string_attr(elem, "AXHelp");
    let identifier = copy_string_attr(elem, "AXIdentifier");
    let placeholder = copy_string_attr(elem, "AXPlaceholderValue");
    let enabled = copy_bool_attr(elem, "AXEnabled").unwrap_or(true);
    let focused = copy_bool_attr(elem, "AXFocused").unwrap_or(false);
    let bounds = copy_rect_attr(elem);
    let actions = copy_actions(elem);

    let ref_id = format!("e{}", *counter);
    *counter += 1;

    let mut children = Vec::new();
    if depth < 14 && *counter < 1500 && start.elapsed() < deadline {
        for (idx, child) in copy_children(elem).into_iter().enumerate() {
            if *counter >= 1500 || start.elapsed() >= deadline {
                break;
            }
            let child_path = format!("{path}.{idx}");
            children.push(build_ax_node(
                child.0,
                &child_path,
                depth + 1,
                counter,
                start,
                deadline,
            ));
        }
    }

    UiNode {
        ref_id,
        role,
        name,
        value,
        description,
        url: None,
        identifier,
        placeholder,
        bounds,
        enabled,
        focused,
        checked: None,
        actions,
        children,
        backend_key: Some(path.to_string()),
    }
}

fn resolve_element_by_path(pid: u32, path: &str) -> Result<OwnedAxElement, PlatformError> {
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
        copy_single_element_attr(app.0, "AXExtrasMenuBar")
            .ok_or_else(|| PlatformError::NotFound("AXExtrasMenuBar unavailable".into()))?
    } else if let Some(win_token) = root_token.strip_prefix('w').and_then(|s| s.parse::<usize>().ok()) {
        let windows = copy_children_by_attr(app.0, "AXWindows");
        windows
            .into_iter()
            .nth(win_token)
            .ok_or_else(|| PlatformError::NotFound(format!("AX window index {win_token} vanished")))?
    } else {
        return Err(PlatformError::NotFound(format!("invalid AX path `{path}`")));
    };

    for idx_str in parts {
        let idx = idx_str
            .parse::<usize>()
            .map_err(|_| PlatformError::NotFound(format!("invalid AX path `{path}`")))?;
        let children = copy_children(current.0);
        current = children
            .into_iter()
            .nth(idx)
            .ok_or_else(|| PlatformError::NotFound(format!("AX child `{path}` vanished")))?;
    }

    Ok(current)
}

pub fn perform_ax_press_by_path(pid: u32, path: &str) -> Result<(), PlatformError> {
    if !has_accessibility_permission() {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let elem = resolve_element_by_path(pid, path)?;
    let action = CFString::new("AXPress");
    let err = unsafe { AXUIElementPerformAction(elem.0, action.as_concrete_TypeRef()) };
    if err == kAXErrorSuccess {
        Ok(())
    } else {
        Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "AXPress returned AXError {err}"
        )))
    }
}

pub fn perform_ax_set_value_by_path(
    pid: u32,
    path: &str,
    value: &str,
) -> Result<(), PlatformError> {
    if !has_accessibility_permission() {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let elem = resolve_element_by_path(pid, path)?;
    let attr = CFString::new("AXValue");
    let val = CFString::new(value);
    let err = unsafe {
        AXUIElementSetAttributeValue(
            elem.0,
            attr.as_concrete_TypeRef(),
            val.as_concrete_TypeRef() as *const c_void,
        )
    };
    if err == kAXErrorSuccess {
        Ok(())
    } else {
        Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "AXSetAttributeValue(AXValue) returned AXError {err}"
        )))
    }
}

pub fn perform_ax_hit_test_press(pid: u32, x: f64, y: f64) -> Result<(), PlatformError> {
    if !has_accessibility_permission() {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let app = unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(pid as i32)) }
        .ok_or_else(|| PlatformError::NotFound(format!("AX app pid {pid}")))?;
    let mut hit: AXUIElementRef = std::ptr::null_mut();
    let err = unsafe { AXUIElementCopyElementAtPosition(app.0, x as f32, y as f32, &mut hit) };
    if err != kAXErrorSuccess || hit.is_null() {
        return Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "AXCopyElementAtPosition returned AXError {err}"
        )));
    }
    let elem = unsafe { OwnedAxElement::from_create(hit) }.unwrap();
    let action = CFString::new("AXPress");
    let press_err = unsafe { AXUIElementPerformAction(elem.0, action.as_concrete_TypeRef()) };
    if press_err == kAXErrorSuccess {
        Ok(())
    } else {
        Err(PlatformError::BackgroundDeliveryUnsupported(format!(
            "AXPress at ({x},{y}) returned AXError {press_err}"
        )))
    }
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
    if !has_accessibility_permission() {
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
        }
        let action = CFString::new("AXPress");
        let open_err = unsafe { AXUIElementPerformAction(elem.0, action.as_concrete_TypeRef()) };
        if open_err == kAXErrorSuccess {
            std::thread::sleep(Duration::from_millis(75));
            if let Some(item) = find_menu_item_matching(elem.0, &target_lc, 0) {
                let err = unsafe { AXUIElementPerformAction(item.0, action.as_concrete_TypeRef()) };
                if err == kAXErrorSuccess {
                    return Ok(());
                }
            }
        }
    }

    perform_ax_set_value_by_path(pid, path, value)
}

pub fn probe_ax_live() -> Result<(String, usize), PlatformError> {
    if !has_accessibility_permission() {
        return Err(PlatformError::PermissionRequired(
            PermissionKind::Accessibility,
        ));
    }
    let apps = crate::macos::apps::list_apps(true)?;
    let target = apps
        .iter()
        .find(|a| a.app_id == "com.apple.finder")
        .or_else(|| apps.first())
        .ok_or_else(|| PlatformError::NotFound("no running app to probe AX".into()))?;

    let app_elem =
        unsafe { OwnedAxElement::from_create(AXUIElementCreateApplication(target.pid as i32)) }
            .ok_or_else(|| PlatformError::Internal("AXUIElementCreateApplication failed".into()))?;

    let win_count = copy_attr_raw(app_elem.0, "AXWindows")
        .and_then(|raw| raw.downcast::<CFArray>())
        .map(|arr| arr.len() as usize)
        .unwrap_or(0);

    Ok((target.name.clone(), win_count))
}
