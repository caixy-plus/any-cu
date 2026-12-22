use std::collections::{HashMap, HashSet};

use anycu_core::{Rect, UiNode, UiTree};
use serde::Deserialize;
use serde_json::Value;

use crate::transport::{BrowserError, CdpClient};

const MAX_AX_DEPTH: usize = 40;
const MAX_AX_OUTPUT_NODES: usize = 2500;
const MAX_AX_VISITED_NODES: usize = 10_000;

#[derive(Debug, Deserialize)]
struct AxTreeResponse {
    #[serde(default)]
    nodes: Vec<RawAxNode>,
}

#[derive(Debug, Deserialize)]
struct RawAxNode {
    #[serde(rename = "nodeId")]
    node_id: String,
    #[serde(default)]
    ignored: bool,
    role: Option<AxValue>,
    name: Option<AxValue>,
    value: Option<AxValue>,
    description: Option<AxValue>,
    #[serde(default)]
    properties: Vec<AxProperty>,
    #[serde(default, rename = "childIds")]
    child_ids: Vec<String>,
    #[serde(rename = "backendDOMNodeId")]
    backend_dom_node_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct AxProperty {
    name: String,
    value: AxValue,
}

#[derive(Debug, Deserialize)]
struct AxValue {
    #[serde(default)]
    value: Value,
}

impl AxValue {
    fn as_str_opt(&self) -> Option<String> {
        match &self.value {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }

    fn as_bool_opt(&self) -> Option<bool> {
        self.value.as_bool()
    }
}

pub fn build_tree_from_ax_json(
    title: String,
    url: Option<String>,
    raw: Value,
) -> Result<UiTree, BrowserError> {
    let parsed: AxTreeResponse =
        serde_json::from_value(raw).map_err(|e| BrowserError::InvalidResponse(e.to_string()))?;

    let mut by_id: HashMap<String, RawAxNode> = HashMap::with_capacity(parsed.nodes.len());
    let mut root_ids = Vec::new();
    let mut has_parent = std::collections::HashSet::new();

    for node in &parsed.nodes {
        for cid in &node.child_ids {
            has_parent.insert(cid.clone());
        }
    }
    for node in parsed.nodes {
        if !has_parent.contains(&node.node_id) {
            root_ids.push(node.node_id.clone());
        }
        by_id.insert(node.node_id.clone(), node);
    }

    let mut counter = 1usize;
    let mut visited = HashSet::new();
    let mut roots = Vec::new();
    for rid in &root_ids {
        convert_node(rid, &by_id, &mut visited, &mut counter, &mut roots, 0);
    }

    Ok(UiTree { title, url, roots })
}

fn convert_node<'a>(
    node_id: &str,
    by_id: &'a HashMap<String, RawAxNode>,
    visited: &mut HashSet<&'a str>,
    counter: &mut usize,
    out: &mut Vec<UiNode>,
    depth: usize,
) {
    if depth > MAX_AX_DEPTH
        || *counter > MAX_AX_OUTPUT_NODES
        || visited.len() >= MAX_AX_VISITED_NODES
    {
        return;
    }
    let Some((key, raw)) = by_id.get_key_value(node_id) else {
        return;
    };
    if !visited.insert(key.as_str()) {
        return;
    }

    let mut children = Vec::new();
    for cid in &raw.child_ids {
        convert_node(cid, by_id, visited, counter, &mut children, depth + 1);
    }

    let role = raw
        .role
        .as_ref()
        .and_then(AxValue::as_str_opt)
        .unwrap_or_else(|| "generic".to_string());

    if raw.ignored || role.eq_ignore_ascii_case("none") || role.eq_ignore_ascii_case("InlineTextBox")
    {
        out.extend(children);
        return;
    }

    let mut enabled = true;
    let mut focused = false;
    let mut checked = None;
    let mut url = None;
    let mut placeholder = None;

    for prop in &raw.properties {
        match prop.name.as_str() {
            "disabled" if prop.value.as_bool_opt() == Some(true) => {
                enabled = false;
            }
            "focused" => {
                focused = prop.value.as_bool_opt() == Some(true);
            }
            "checked" => {
                checked = match prop.value.as_str_opt().as_deref() {
                    Some("true") => Some(true),
                    Some("false") => Some(false),
                    _ => prop.value.as_bool_opt(),
                };
            }
            "url" => url = prop.value.as_str_opt(),
            "placeholder" => placeholder = prop.value.as_str_opt(),
            _ => {}
        }
    }

    let ref_id = format!("e{}", *counter);
    *counter += 1;

    out.push(UiNode {
        ref_id,
        role,
        name: raw.name.as_ref().and_then(AxValue::as_str_opt),
        value: raw.value.as_ref().and_then(AxValue::as_str_opt),
        description: raw.description.as_ref().and_then(AxValue::as_str_opt),
        url,
        identifier: None,
        placeholder,
        bounds: None,
        enabled,
        focused,
        checked,
        actions: vec![],
        children,
        backend_key: raw.backend_dom_node_id.map(|id| id.to_string()),
    });
}

fn parse_box_model_rect(res: &serde_json::Value) -> Result<Rect, BrowserError> {
    let content = res
        .pointer("/model/content")
        .and_then(|v| v.as_array())
        .ok_or_else(|| BrowserError::InvalidResponse("missing model.content quad".into()))?;
    if content.len() < 8 {
        return Err(BrowserError::InvalidResponse("invalid quad length".into()));
    }
    let coord = |idx: usize| -> Result<f64, BrowserError> {
        content[idx]
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(|| {
                BrowserError::InvalidResponse(format!(
                    "invalid non-finite or non-numeric quad coordinate at index {idx}"
                ))
            })
    };
    let xs = [coord(0)?, coord(2)?, coord(4)?, coord(6)?];
    let ys = [coord(1)?, coord(3)?, coord(5)?, coord(7)?];
    let min_x = xs.into_iter().fold(f64::INFINITY, f64::min);
    let max_x = xs.into_iter().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.into_iter().fold(f64::INFINITY, f64::min);
    let max_y = ys.into_iter().fold(f64::NEG_INFINITY, f64::max);
    Ok(Rect {
        x: min_x,
        y: min_y,
        width: (max_x - min_x).max(1.0),
        height: (max_y - min_y).max(1.0),
    })
}

pub async fn get_dom_box_rect(
    client: &CdpClient,
    session_id: Option<&str>,
    backend_node_id: i64,
) -> Result<Rect, BrowserError> {
    let initial = client
        .send(
            "DOM.getBoxModel",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            session_id,
        )
        .await;
    if let Ok(ref res) = initial
        && let Ok(rect) = parse_box_model_rect(res)
        && rect.x >= 0.0
        && rect.y >= 0.0
        && rect.width > 0.0
        && rect.height > 0.0
    {
        return Ok(rect);
    }

    // Bound scrollIntoViewIfNeeded so background/occluded tabs cannot stall for 5+ seconds.
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(350),
        client.send(
            "DOM.scrollIntoViewIfNeeded",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            session_id,
        ),
    )
    .await;

    let res = client
        .send(
            "DOM.getBoxModel",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            session_id,
        )
        .await?;
    parse_box_model_rect(&res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ax_tree_with_cycle_terminates_without_overflow_or_duplication() {
        let raw = json!({
            "nodes": [
                {
                    "nodeId": "root",
                    "role": { "value": "RootWebArea" },
                    "name": { "value": "CyclePage" },
                    "childIds": ["a"]
                },
                {
                    "nodeId": "a",
                    "role": { "value": "group" },
                    "name": { "value": "A" },
                    "childIds": ["b"]
                },
                {
                    "nodeId": "b",
                    "role": { "value": "button" },
                    "name": { "value": "B" },
                    "childIds": ["a", "b"]
                }
            ]
        });

        let tree = build_tree_from_ax_json("CyclePage".into(), None, raw).unwrap();
        let flat = tree.flatten();
        assert_eq!(flat.len(), 3);
    }

    #[test]
    fn parse_box_model_rect_rejects_non_numeric_quad_coords() {
        let bad = json!({
            "model": {
                "content": [10.0, "bad", 30.0, 20.0, 30.0, 40.0, 10.0, 40.0]
            }
        });
        assert!(matches!(
            parse_box_model_rect(&bad),
            Err(BrowserError::InvalidResponse(_))
        ));
    }
}
