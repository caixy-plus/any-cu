use anycu_core::{Rect, UiNode, UiTree};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde_json::Value;

use crate::driver::MobileError;

/// Parses `[left,top][right,bottom]` UIAutomator bounds into a `Rect` in device pixels.
pub fn parse_uiautomator_bounds(raw: &str) -> Option<Rect> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix('[')?;
    let (lt, rb) = rest.split_once("][")?;
    let rb = rb.strip_suffix(']')?;
    let (l_str, t_str) = lt.split_once(',')?;
    let (r_str, b_str) = rb.split_once(',')?;
    let left: f64 = l_str.trim().parse().ok()?;
    let top: f64 = t_str.trim().parse().ok()?;
    let right: f64 = r_str.trim().parse().ok()?;
    let bottom: f64 = b_str.trim().parse().ok()?;
    let width = right - left;
    let height = bottom - top;
    if width > 0.0
        && height > 0.0
        && left.is_finite()
        && top.is_finite()
        && right.is_finite()
        && bottom.is_finite()
    {
        Some(Rect {
            x: left,
            y: top,
            width,
            height,
        })
    } else {
        None
    }
}

fn map_android_class_to_role(class_name: &str, clickable: bool) -> String {
    let short = class_name
        .rsplit('.')
        .next()
        .unwrap_or(class_name)
        .trim();
    let lower = short.to_ascii_lowercase();
    if lower.contains("edittext") || lower.contains("autocompletetextview") {
        "textbox".into()
    } else if lower.contains("checkbox") || lower.contains("checkedtextview") {
        "checkbox".into()
    } else if lower.contains("switch") || lower.contains("togglebutton") {
        "switch".into()
    } else if lower.contains("radiobutton") {
        "radio".into()
    } else if lower.contains("seekbar") || lower.contains("slider") {
        "slider".into()
    } else if lower.contains("spinner") {
        "combobox".into()
    } else if lower.contains("button") {
        "button".into()
    } else if lower.contains("webview") {
        "webview".into()
    } else if lower.contains("recyclerview")
        || lower.contains("listview")
        || lower.contains("scrollview")
    {
        "list".into()
    } else if lower.contains("tab") {
        "tab".into()
    } else if lower.contains("imageview") {
        if clickable {
            "button".into()
        } else {
            "image".into()
        }
    } else if lower.contains("textview") {
        if clickable {
            "button".into()
        } else {
            "text".into()
        }
    } else if clickable {
        "button".into()
    } else if short.is_empty() {
        "generic".into()
    } else {
        short.to_ascii_lowercase()
    }
}

fn xml_attr(elem: &BytesStart<'_>, key: &str) -> Option<String> {
    for attr in elem.attributes().flatten() {
        if attr.key.as_ref() == key {
            let decoded = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .ok()?
                .into_owned();
            return Some(decoded);
        }
    }
    None
}

fn build_android_node(elem: &BytesStart<'_>, next_ref: &mut usize) -> UiNode {
    *next_ref += 1;
    let ref_id = format!("e{}", *next_ref);

    let class_name = xml_attr(elem, "class").unwrap_or_default();
    let text = xml_attr(elem, "text").filter(|s| !s.is_empty());
    let content_desc = xml_attr(elem, "content-desc").filter(|s| !s.is_empty());
    let hint = xml_attr(elem, "hint").filter(|s| !s.is_empty());
    let resource_id = xml_attr(elem, "resource-id").filter(|s| !s.is_empty());
    let bounds = xml_attr(elem, "bounds").and_then(|b| parse_uiautomator_bounds(&b));

    let enabled = xml_attr(elem, "enabled")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);
    let focused = xml_attr(elem, "focused")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let checkable = xml_attr(elem, "checkable")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let checked_attr = xml_attr(elem, "checked").map(|v| v.eq_ignore_ascii_case("true"));
    let clickable = xml_attr(elem, "clickable")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let long_clickable = xml_attr(elem, "long-clickable")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let scrollable = xml_attr(elem, "scrollable")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let role = map_android_class_to_role(&class_name, clickable);
    let is_editable = role == "textbox";

    let (name, value, description) = if is_editable {
        let name = content_desc.clone().or_else(|| hint.clone());
        let desc = if content_desc.is_some() && hint.is_some() && content_desc != hint {
            hint.clone()
        } else {
            None
        };
        (name, text, desc)
    } else {
        let primary = text.clone().or_else(|| content_desc.clone()).or_else(|| hint.clone());
        let desc = if text.is_some() && content_desc.is_some() && text != content_desc {
            content_desc
        } else {
            None
        };
        (primary, None, desc)
    };

    let mut actions = Vec::new();
    if clickable {
        actions.push("click".into());
    }
    if long_clickable {
        actions.push("long_click".into());
    }
    if scrollable {
        actions.push("scroll".into());
    }
    if is_editable {
        actions.push("set_value".into());
    }

    let checked = if checkable || role == "checkbox" || role == "switch" || role == "radio" {
        checked_attr.or(Some(false))
    } else {
        None
    };

    UiNode {
        ref_id,
        role,
        name,
        value,
        description,
        url: None,
        identifier: resource_id,
        placeholder: hint,
        bounds,
        enabled,
        focused,
        checked,
        actions,
        children: Vec::new(),
        backend_key: (!class_name.is_empty()).then_some(class_name),
    }
}

/// Extracts `<hierarchy ...>...</hierarchy>` (or self-closing `<hierarchy ... />`) if surrounded
/// by `uiautomator dump` banner text.
pub fn extract_uiautomator_xml(raw: &str) -> Option<&str> {
    let start = raw.find("<hierarchy")?;
    let tail = &raw[start..];
    if let Some(rel_end) = tail.rfind("</hierarchy>") {
        let end_idx = rel_end + "</hierarchy>".len();
        return Some(&tail[..end_idx]);
    }
    let mut in_quote: Option<u8> = None;
    let bytes = tail.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            in_quote = Some(b);
        } else if b == b'>' {
            if i > 0 && bytes[i - 1] == b'/' {
                return Some(&tail[..=i]);
            }
            return None;
        }
    }
    None
}

/// Converts Android UIAutomator XML into `anycu_core::UiTree` with sequential `e1..` refs
/// and bounds in device pixels.
pub fn parse_uiautomator_xml(raw: &str, title: &str) -> Result<UiTree, MobileError> {
    let xml = extract_uiautomator_xml(raw).unwrap_or(raw).trim();
    if xml.is_empty() {
        return Err(MobileError::ParseError(
            "empty UIAutomator XML output".into(),
        ));
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut stack: Vec<UiNode> = Vec::new();
    let mut roots: Vec<UiNode> = Vec::new();
    let mut next_ref = 0usize;
    let mut saw_hierarchy = false;
    let mut hierarchy_open = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                "hierarchy" => {
                    saw_hierarchy = true;
                    hierarchy_open = true;
                }
                "node" => {
                    let node = build_android_node(&e, &mut next_ref);
                    stack.push(node);
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.name().as_ref() {
                "hierarchy" => {
                    saw_hierarchy = true;
                }
                "node" => {
                    let node = build_android_node(&e, &mut next_ref);
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        roots.push(node);
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.name().as_ref() {
                "hierarchy" => {
                    hierarchy_open = false;
                }
                "node" => {
                    if let Some(finished) = stack.pop() {
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(finished);
                        } else {
                            roots.push(finished);
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => {
                if !stack.is_empty() {
                    return Err(MobileError::ParseError(
                        "truncated UIAutomator XML: unclosed <node> element".into(),
                    ));
                }
                if hierarchy_open {
                    return Err(MobileError::ParseError(
                        "truncated UIAutomator XML: unclosed <hierarchy> element".into(),
                    ));
                }
                break;
            }
            Err(e) => {
                return Err(MobileError::ParseError(format!(
                    "failed to parse UIAutomator XML: {e}"
                )));
            }
            _ => {}
        }
    }

    if !saw_hierarchy && roots.is_empty() {
        return Err(MobileError::ParseError(
            "UIAutomator response did not contain a <hierarchy> root".into(),
        ));
    }

    Ok(UiTree {
        title: title.to_string(),
        url: None,
        roots,
    })
}

fn map_wda_type_to_role(wda_type: &str) -> String {
    let bare = wda_type
        .strip_prefix("XCUIElementType")
        .unwrap_or(wda_type);
    match bare {
        "Button" => "button".into(),
        "TextField" | "SecureTextField" | "TextView" | "SearchField" => "textbox".into(),
        "StaticText" => "text".into(),
        "Switch" => "switch".into(),
        "CheckBox" => "checkbox".into(),
        "Link" => "link".into(),
        "Slider" => "slider".into(),
        "Picker" | "PickerWheel" => "combobox".into(),
        "Cell" => "cell".into(),
        "Tab" | "TabBar" => "tab".into(),
        "Image" => "image".into(),
        "WebView" => "webview".into(),
        "Table" | "CollectionView" | "ScrollView" => "list".into(),
        "Alert" | "Sheet" => "dialog".into(),
        other => other.to_ascii_lowercase(),
    }
}

fn parse_wda_node(val: &Value, next_ref: &mut usize) -> Option<UiNode> {
    let obj = val.as_object()?;
    *next_ref += 1;
    let ref_id = format!("e{}", *next_ref);

    let raw_type = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("XCUIElementTypeOther");
    let role = map_wda_type_to_role(raw_type);

    let label = obj
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let name_attr = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let value = obj.get("value").and_then(|v| match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    });

    let bounds = obj.get("rect").and_then(|r| {
        let x = r.get("x")?.as_f64()?;
        let y = r.get("y")?.as_f64()?;
        let width = r.get("width")?.as_f64()?;
        let height = r.get("height")?.as_f64()?;
        (width > 0.0 && height > 0.0).then_some(Rect {
            x,
            y,
            width,
            height,
        })
    });

    let enabled = obj
        .get("isEnabled")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("enabled").and_then(Value::as_bool))
        .unwrap_or(true);
    let focused = obj
        .get("hasKeyboardFocus")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("isFocused").and_then(Value::as_bool))
        .unwrap_or(false);

    let checked = if role == "switch" || role == "checkbox" {
        Some(matches!(
            value.as_deref(),
            Some("1") | Some("true") | Some("on")
        ))
    } else {
        None
    };

    let mut actions = Vec::new();
    if matches!(
        role.as_str(),
        "button" | "link" | "cell" | "switch" | "checkbox" | "tab"
    ) {
        actions.push("click".into());
    }
    if role == "textbox" {
        actions.push("set_value".into());
    }

    let children = obj
        .get("children")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|child| parse_wda_node(child, next_ref))
                .collect()
        })
        .unwrap_or_default();

    Some(UiNode {
        ref_id,
        role,
        name: label.or_else(|| name_attr.clone()),
        value,
        description: None,
        url: None,
        identifier: name_attr,
        placeholder: None,
        bounds,
        enabled,
        focused,
        checked,
        actions,
        children,
        backend_key: Some(raw_type.to_string()),
    })
}

/// Converts WebDriverAgent `/source?format=json` payload into `anycu_core::UiTree`.
pub fn parse_wda_source_json(json: &Value, title: &str) -> Result<UiTree, MobileError> {
    let root_val = json.get("value").unwrap_or(json);
    let mut next_ref = 0usize;
    let roots = if let Some(arr) = root_val.as_array() {
        arr.iter()
            .filter_map(|v| parse_wda_node(v, &mut next_ref))
            .collect()
    } else if let Some(node) = parse_wda_node(root_val, &mut next_ref) {
        vec![node]
    } else {
        return Err(MobileError::ParseError(
            "unexpected WDA source JSON structure".into(),
        ));
    };

    Ok(UiTree {
        title: title.to_string(),
        url: None,
        roots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uiautomator_xml_into_ui_tree_with_refs_and_bounds() {
        let raw = r#"
UI hierchary dumped to: /dev/tty
<?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
<hierarchy rotation="0">
  <node index="0" text="" resource-id="" class="android.widget.FrameLayout" bounds="[0,0][1080,2400]" enabled="true" clickable="false">
    <node index="0" text="Search" resource-id="com.app:id/search_box" class="android.widget.EditText" content-desc="Search input" hint="Type here" bounds="[40,120][1040,220]" enabled="true" focused="true" clickable="true" />
    <node index="1" text="Wi-Fi" resource-id="com.app:id/wifi_switch" class="android.widget.Switch" bounds="[40,260][1040,360]" enabled="true" checkable="true" checked="true" clickable="true" />
    <node index="2" text="Continue" resource-id="com.app:id/btn_next" class="android.widget.Button" bounds="[200,2000][880,2140]" enabled="false" clickable="true" long-clickable="true" />
  </node>
</hierarchy>
"#;
        let tree = parse_uiautomator_xml(raw, "emulator-5554").unwrap();
        assert_eq!(tree.title, "emulator-5554");
        assert_eq!(tree.roots.len(), 1);
        let root = &tree.roots[0];
        assert_eq!(root.ref_id, "e1");
        assert_eq!(root.children.len(), 3);

        let edit = &root.children[0];
        assert_eq!(edit.ref_id, "e2");
        assert_eq!(edit.role, "textbox");
        assert_eq!(edit.name.as_deref(), Some("Search input"));
        assert_eq!(edit.value.as_deref(), Some("Search"));
        assert_eq!(edit.placeholder.as_deref(), Some("Type here"));
        assert!(edit.focused);
        assert_eq!(
            edit.bounds,
            Some(Rect {
                x: 40.0,
                y: 120.0,
                width: 1000.0,
                height: 100.0
            })
        );

        let sw = &root.children[1];
        assert_eq!(sw.ref_id, "e3");
        assert_eq!(sw.role, "switch");
        assert_eq!(sw.checked, Some(true));

        let btn = &root.children[2];
        assert_eq!(btn.ref_id, "e4");
        assert_eq!(btn.role, "button");
        assert_eq!(btn.name.as_deref(), Some("Continue"));
        assert!(!btn.enabled);
        assert!(btn.actions.contains(&"click".to_string()));
        assert!(btn.actions.contains(&"long_click".to_string()));
    }

    #[test]
    fn parses_wda_json_into_ui_tree() {
        let json = serde_json::json!({
            "value": {
                "type": "XCUIElementTypeApplication",
                "name": "Settings",
                "rect": {"x": 0, "y": 0, "width": 390, "height": 844},
                "isEnabled": true,
                "children": [
                    {
                        "type": "XCUIElementTypeButton",
                        "label": "Wi-Fi",
                        "name": "wifi_cell",
                        "rect": {"x": 16, "y": 140, "width": 358, "height": 44},
                        "isEnabled": true
                    },
                    {
                        "type": "XCUIElementTypeSwitch",
                        "label": "Airplane Mode",
                        "value": "0",
                        "rect": {"x": 300, "y": 90, "width": 51, "height": 31},
                        "isEnabled": true
                    }
                ]
            }
        });
        let tree = parse_wda_source_json(&json, "iPhone 15").unwrap();
        assert_eq!(tree.roots.len(), 1);
        assert_eq!(tree.roots[0].children[0].role, "button");
        assert_eq!(tree.roots[0].children[0].ref_id, "e2");
        assert_eq!(tree.roots[0].children[1].role, "switch");
        assert_eq!(tree.roots[0].children[1].checked, Some(false));
    }
}
