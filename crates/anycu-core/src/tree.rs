use serde::{Deserialize, Serialize};

use crate::types::{ObservationView, Rect, SnapshotId};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiNode {
    /// Stable per-observation reference (e.g., "e1").
    pub ref_id: String,
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub identifier: Option<String>,
    pub placeholder: Option<String>,
    pub bounds: Option<Rect>,
    pub enabled: bool,
    pub focused: bool,
    pub checked: Option<bool>,
    pub actions: Vec<String>,
    pub children: Vec<UiNode>,
    /// Backend-specific locator metadata (e.g. backendDOMNodeId or AX path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_key: Option<String>,
}

impl UiNode {
    pub fn is_interactive(&self) -> bool {
        if !self.actions.is_empty() {
            return true;
        }
        let r = self.role.to_ascii_lowercase();
        matches!(
            r.as_str(),
            "button"
                | "axbutton"
                | "link"
                | "axlink"
                | "textbox"
                | "textfield"
                | "axtextfield"
                | "axtextarea"
                | "searchbox"
                | "axsearchfield"
                | "checkbox"
                | "axcheckbox"
                | "radio"
                | "axradiobutton"
                | "combobox"
                | "axpopupbutton"
                | "axcombobox"
                | "menuitem"
                | "axmenuitem"
                | "axmenubutton"
                | "tab"
                | "axtab"
                | "axtabgroup"
                | "slider"
                | "axslider"
                | "switch"
                | "option"
                | "listbox"
                | "axrow"
                | "axcell"
                | "axdisclosuretriangle"
                | "axsegmentedcontrol"
                | "axincrementor"
                | "axoutline"
                | "axtoolbar"
        )
    }

    pub fn has_meaningful_content(&self) -> bool {
        self.is_interactive()
            || self.focused
            || self
                .name
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self
                .value
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiTree {
    pub title: String,
    pub url: Option<String>,
    pub roots: Vec<UiNode>,
}

impl UiTree {
    pub fn find_by_ref(&self, ref_id: &str) -> Option<&UiNode> {
        let normalized = ref_id.strip_prefix('@').unwrap_or(ref_id);
        fn walk<'a>(nodes: &'a [UiNode], target: &str) -> Option<&'a UiNode> {
            for node in nodes {
                if node.ref_id == target {
                    return Some(node);
                }
                if let Some(found) = walk(&node.children, target) {
                    return Some(found);
                }
            }
            None
        }
        walk(&self.roots, normalized)
    }

    pub fn flatten(&self) -> Vec<&UiNode> {
        let mut out = Vec::new();
        fn walk<'a>(nodes: &'a [UiNode], out: &mut Vec<&'a UiNode>) {
            for node in nodes {
                out.push(node);
                walk(&node.children, out);
            }
        }
        walk(&self.roots, &mut out);
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NodeQuery {
    pub role: Option<String>,
    pub name: Option<String>,
    pub value: Option<String>,
    pub url: Option<String>,
    pub identifier: Option<String>,
    pub contains: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeMatch {
    pub ref_id: String,
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub enabled: bool,
    pub bounds: Option<Rect>,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeDiff {
    pub base_snapshot_id: SnapshotId,
    pub unchanged: bool,
    pub removed_count: usize,
    pub patch_text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationOutput {
    pub tree_text: String,
    pub total_lines: usize,
    pub offset: usize,
    pub limit: usize,
    pub has_more: bool,
    pub next_offset: Option<usize>,
    pub truncated: bool,
    pub diff: Option<TreeDiff>,
}

pub fn format_node_line(node: &UiNode, depth: usize) -> String {
    let indent = "  ".repeat(depth);
    let mut line = format!("{indent}- {}", node.role);
    if let Some(name) = node.name.as_deref().filter(|s| !s.trim().is_empty()) {
        let escaped = name.replace('"', "\\\"");
        line.push_str(&format!(" \"{escaped}\""));
    }

    let mut meta = vec![format!("ref={}", node.ref_id)];
    if let Some(b) = node.bounds
        && b.width > 0.0
        && b.height > 0.0
    {
        meta.push(format!(
            "@({},{},{}x{})",
            b.x.round() as i64,
            b.y.round() as i64,
            b.width.round() as i64,
            b.height.round() as i64
        ));
    }
    if !node.enabled {
        meta.push("disabled".to_string());
    }
    if node.focused {
        meta.push("focused".to_string());
    }
    if let Some(checked) = node.checked {
        meta.push(if checked { "checked" } else { "unchecked" }.to_string());
    }
    if let Some(id) = node.identifier.as_deref().filter(|s| !s.is_empty()) {
        meta.push(format!("id={id}"));
    }
    line.push_str(&format!(" [{}]", meta.join(", ")));

    if let Some(val) = node.value.as_deref().filter(|s| !s.is_empty()) {
        let clipped: String = val.chars().take(120).collect();
        line.push_str(&format!(": {clipped}"));
    }
    line
}

pub fn render_tree_lines(
    tree: &UiTree,
    view: ObservationView,
    filter: Option<&str>,
) -> Vec<String> {
    let filter_lc = filter.map(|f| f.to_ascii_lowercase());
    let mut lines = Vec::new();

    fn subtree_has_interactive(node: &UiNode) -> bool {
        node.is_interactive() || node.children.iter().any(subtree_has_interactive)
    }

    fn walk(
        nodes: &[UiNode],
        depth: usize,
        view: ObservationView,
        filter_lc: Option<&str>,
        out: &mut Vec<String>,
    ) {
        for node in nodes {
            let include = match view {
                ObservationView::Compact => {
                    node.has_meaningful_content() || !node.children.is_empty()
                }
                ObservationView::Interactive => subtree_has_interactive(node),
            };
            if !include {
                continue;
            }
            let line = format_node_line(node, depth);
            let matches_filter = match filter_lc {
                Some(f) => line.to_ascii_lowercase().contains(f),
                None => true,
            };
            if matches_filter && (view != ObservationView::Interactive || node.is_interactive() || !node.children.is_empty()) {
                out.push(line);
            }
            walk(&node.children, depth + 1, view, filter_lc, out);
        }
    }

    walk(&tree.roots, 0, view, filter_lc.as_deref(), &mut lines);
    lines
}

pub fn render_tree(
    tree: &UiTree,
    view: ObservationView,
    filter: Option<&str>,
    offset: usize,
    limit: usize,
    base: Option<(&SnapshotId, &UiTree)>,
) -> ObservationOutput {
    let lines = render_tree_lines(tree, view, filter);
    let total_lines = lines.len();
    let effective_limit = limit.clamp(1, 1000);
    let start = offset.min(total_lines);
    let end = (start + effective_limit).min(total_lines);
    let has_more = end < total_lines;
    let next_offset = if has_more { Some(end) } else { None };
    let truncated = has_more || start > 0;
    let page_text = lines[start..end].join("\n");

    let diff = if offset == 0 && filter.is_none() {
        base.map(|(base_id, base_tree)| {
            let base_lines = render_tree_lines(base_tree, view, None);
            diff_line_slices(base_id, &base_lines, &lines[start..end])
        })
    } else {
        None
    };

    let tree_text = match &diff {
        Some(d) if d.unchanged => format!("[unchanged since {}]", d.base_snapshot_id.as_str()),
        Some(d) if d.patch_text.len() < page_text.len() => d.patch_text.clone(),
        _ => page_text,
    };

    ObservationOutput {
        tree_text,
        total_lines,
        offset: start,
        limit: effective_limit,
        has_more,
        next_offset,
        truncated,
        diff,
    }
}

pub fn diff_trees(base_id: &SnapshotId, base: &UiTree, current: &UiTree, view: ObservationView) -> TreeDiff {
    let base_lines = render_tree_lines(base, view, None);
    let curr_lines = render_tree_lines(current, view, None);
    diff_line_slices(base_id, &base_lines, &curr_lines)
}

fn normalize_line_for_diff(line: &str) -> String {
    let Some(open) = line.find('[') else {
        return line.to_string();
    };
    let Some(rel_close) = line[open..].find(']') else {
        return line.to_string();
    };
    let close = open + rel_close;
    let meta = &line[open + 1..close];
    let kept: Vec<&str> = meta
        .split(", ")
        .filter(|part| {
            !part
                .strip_prefix("ref=e")
                .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect();
    let mut out = String::with_capacity(line.len());
    out.push_str(&line[..open]);
    out.push('[');
    out.push_str(&kept.join(", "));
    out.push_str(&line[close..]);
    out
}

fn diff_line_slices(base_id: &SnapshotId, base_lines: &[String], curr_lines: &[String]) -> TreeDiff {
    if base_lines == curr_lines {
        return TreeDiff {
            base_snapshot_id: base_id.clone(),
            unchanged: true,
            removed_count: 0,
            patch_text: String::new(),
        };
    }

    use std::collections::HashMap;
    let base_norm: Vec<String> = base_lines.iter().map(|l| normalize_line_for_diff(l)).collect();
    let curr_norm: Vec<String> = curr_lines.iter().map(|l| normalize_line_for_diff(l)).collect();

    let mut curr_counts: HashMap<&str, usize> = HashMap::new();
    for k in &curr_norm {
        *curr_counts.entry(k.as_str()).or_insert(0) += 1;
    }
    let mut removed: Vec<&str> = Vec::new();
    for (idx, line) in base_lines.iter().enumerate() {
        let key = base_norm[idx].as_str();
        if let Some(c) = curr_counts.get_mut(key)
            && *c > 0
        {
            *c -= 1;
        } else {
            removed.push(line.as_str());
        }
    }

    let mut base_counts: HashMap<&str, usize> = HashMap::new();
    for k in &base_norm {
        *base_counts.entry(k.as_str()).or_insert(0) += 1;
    }
    let mut added: Vec<&str> = Vec::new();
    for (idx, line) in curr_lines.iter().enumerate() {
        let key = curr_norm[idx].as_str();
        if let Some(c) = base_counts.get_mut(key)
            && *c > 0
        {
            *c -= 1;
        } else {
            added.push(line.as_str());
        }
    }

    if removed.is_empty() && added.is_empty() {
        return TreeDiff {
            base_snapshot_id: base_id.clone(),
            unchanged: true,
            removed_count: 0,
            patch_text: String::new(),
        };
    }

    let mut out = Vec::with_capacity(removed.len() + added.len() + 2);
    out.push(format!(
        "@@ diff base={} removed={} added={} @@",
        base_id.as_str(),
        removed.len(),
        added.len()
    ));
    for line in &removed {
        out.push(format!("- {line}"));
    }
    for line in &added {
        out.push(format!("+ {line}"));
    }

    TreeDiff {
        base_snapshot_id: base_id.clone(),
        unchanged: false,
        removed_count: removed.len(),
        patch_text: out.join("\n"),
    }
}

pub fn find_nodes(tree: &UiTree, query: &NodeQuery) -> Vec<NodeMatch> {
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let contains_lc = query.contains.as_deref().map(|s| s.to_ascii_lowercase());
    let mut matches = Vec::new();

    for node in tree.flatten() {
        if let Some(role) = &query.role
            && !node.role.eq_ignore_ascii_case(role)
        {
            continue;
        }
        if let Some(name) = &query.name
            && node.name.as_deref() != Some(name.as_str())
        {
            continue;
        }
        if let Some(val) = &query.value
            && node.value.as_deref() != Some(val.as_str())
        {
            continue;
        }
        if let Some(url) = &query.url
            && node.url.as_deref() != Some(url.as_str())
        {
            continue;
        }
        if let Some(id) = &query.identifier
            && node.identifier.as_deref() != Some(id.as_str())
        {
            continue;
        }
        if let Some(sub) = &contains_lc {
            let hay = [
                Some(node.role.as_str()),
                node.name.as_deref(),
                node.value.as_deref(),
                node.description.as_deref(),
                node.url.as_deref(),
                node.identifier.as_deref(),
                node.placeholder.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|f| f.to_ascii_lowercase().contains(sub.as_str()));
            if !hay {
                continue;
            }
        }

        matches.push(NodeMatch {
            ref_id: node.ref_id.clone(),
            role: node.role.clone(),
            name: node.name.clone(),
            value: node.value.clone(),
            enabled: node.enabled,
            bounds: node.bounds,
            line: format_node_line(node, 0),
        });
        if matches.len() >= limit {
            break;
        }
    }

    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tree(submit_name: &str) -> UiTree {
        UiTree {
            title: "Login".into(),
            url: Some("https://example.com".into()),
            roots: vec![UiNode {
                ref_id: "e1".into(),
                role: "window".into(),
                name: Some("Login".into()),
                value: None,
                description: None,
                url: None,
                identifier: None,
                placeholder: None,
                bounds: Some(Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 600.0,
                }),
                enabled: true,
                focused: false,
                checked: None,
                actions: vec![],
                backend_key: None,
                children: vec![
                    UiNode {
                        ref_id: "e2".into(),
                        role: "textbox".into(),
                        name: Some("Email".into()),
                        value: Some("ada@example.com".into()),
                        description: None,
                        url: None,
                        identifier: Some("email-input".into()),
                        placeholder: None,
                        bounds: Some(Rect {
                            x: 10.0,
                            y: 20.0,
                            width: 200.0,
                            height: 30.0,
                        }),
                        enabled: true,
                        focused: true,
                        checked: None,
                        actions: vec!["setValue".into()],
                        backend_key: Some("102".into()),
                        children: vec![],
                    },
                    UiNode {
                        ref_id: "e3".into(),
                        role: "button".into(),
                        name: Some(submit_name.into()),
                        value: None,
                        description: None,
                        url: None,
                        identifier: None,
                        placeholder: None,
                        bounds: Some(Rect {
                            x: 10.0,
                            y: 60.0,
                            width: 100.0,
                            height: 32.0,
                        }),
                        enabled: true,
                        focused: false,
                        checked: None,
                        actions: vec!["press".into()],
                        backend_key: Some("103".into()),
                        children: vec![],
                    },
                ],
            }],
        }
    }

    #[test]
    fn tree_diff_and_pagination_work() {
        let t1 = sample_tree("Submit");
        let t2 = sample_tree("Continue");
        let base_id = SnapshotId("snap_1".into());

        let unchanged = render_tree(&t1, ObservationView::Compact, None, 0, 100, Some((&base_id, &t1)));
        assert!(unchanged.diff.as_ref().unwrap().unchanged);
        assert!(unchanged.tree_text.contains("unchanged since snap_1"));

        let changed = render_tree(&t2, ObservationView::Compact, None, 0, 100, Some((&base_id, &t1)));
        let diff = changed.diff.unwrap();
        assert!(!diff.unchanged);
        assert_eq!(diff.removed_count, 1);
        assert!(diff.patch_text.contains("Continue"));

        let page1 = render_tree(&t1, ObservationView::Compact, None, 0, 2, None);
        assert_eq!(page1.total_lines, 3);
        assert!(page1.has_more);
        assert_eq!(page1.next_offset, Some(2));

        let page2 = render_tree(&t1, ObservationView::Compact, None, 2, 2, None);
        assert!(!page2.has_more);
        assert_eq!(page2.next_offset, None);
    }

    #[test]
    fn find_nodes_matches_structured_fields() {
        let tree = sample_tree("Submit");
        let matches = find_nodes(
            &tree,
            &NodeQuery {
                role: Some("button".into()),
                name: Some("Submit".into()),
                ..Default::default()
            },
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].ref_id, "e3");
        assert!(tree.find_by_ref("@e2").is_some());
        assert!(matches[0].line.contains("@(10,60,100x32)"));
    }

    #[test]
    fn native_macos_roles_are_interactive_and_include_bounds() {
        let row = UiNode {
            ref_id: "e9".into(),
            role: "AXRow".into(),
            name: Some("Documents".into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect {
                x: 24.4,
                y: 118.6,
                width: 210.0,
                height: 24.0,
            }),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec![],
            children: vec![],
            backend_key: Some("w0.v0".into()),
        };
        assert!(row.is_interactive());
        let line = format_node_line(&row, 1);
        assert!(line.contains("[ref=e9, @(24,119,210x24)]"));
    }

    #[test]
    fn tree_diff_ignores_ref_renumbering_when_top_node_inserted() {
        let mk_btn = |ref_id: &str, name: &str, y: f64| UiNode {
            ref_id: ref_id.into(),
            role: "AXButton".into(),
            name: Some(name.into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect {
                x: 10.0,
                y,
                width: 100.0,
                height: 30.0,
            }),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec!["AXPress".into()],
            backend_key: None,
            children: vec![],
        };
        let t_base = UiTree {
            title: "List".into(),
            url: None,
            roots: vec![UiNode {
                ref_id: "e1".into(),
                role: "AXWindow".into(),
                name: Some("List".into()),
                value: None,
                description: None,
                url: None,
                identifier: None,
                placeholder: None,
                bounds: None,
                enabled: true,
                focused: false,
                checked: None,
                actions: vec![],
                backend_key: None,
                children: vec![
                    mk_btn("e2", "MsgA", 50.0),
                    mk_btn("e3", "MsgB", 90.0),
                ],
            }],
        };
        // Inserting "Banner" at top shifts MsgA -> e3, MsgB -> e4.
        let t_curr = UiTree {
            title: "List".into(),
            url: None,
            roots: vec![UiNode {
                ref_id: "e1".into(),
                role: "AXWindow".into(),
                name: Some("List".into()),
                value: None,
                description: None,
                url: None,
                identifier: None,
                placeholder: None,
                bounds: None,
                enabled: true,
                focused: false,
                checked: None,
                actions: vec![],
                backend_key: None,
                children: vec![
                    mk_btn("e2", "Banner", 10.0),
                    mk_btn("e3", "MsgA", 50.0),
                    mk_btn("e4", "MsgB", 90.0),
                ],
            }],
        };

        let out = render_tree(
            &t_curr,
            ObservationView::Compact,
            None,
            0,
            100,
            Some((&SnapshotId("snap_1".into()), &t_base)),
        );
        let diff = out.diff.unwrap();
        assert!(!diff.unchanged);
        assert_eq!(diff.removed_count, 0);
        assert!(diff.patch_text.contains("+   - AXButton \"Banner\" [ref=e2, @(10,10,100x30)]"));
        assert!(!diff.patch_text.contains("MsgA"));
        assert!(!diff.patch_text.contains("MsgB"));
    }
}
