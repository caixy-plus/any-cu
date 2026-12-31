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
    pub fn matches_role(&self, role: &str) -> bool {
        fn bare(s: &str) -> &str {
            if s.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("AX")) {
                &s[2..]
            } else {
                s
            }
        }
        bare(&self.role).eq_ignore_ascii_case(bare(role))
    }

    pub fn is_toggle(&self) -> bool {
        self.matches_role("checkbox") || self.matches_role("switch")
    }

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
                | "axswitch"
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
        let mut stack: Vec<&UiNode> = self.roots.iter().rev().collect();
        while let Some(node) = stack.pop() {
            if node.ref_id == normalized {
                return Some(node);
            }
            stack.extend(node.children.iter().rev());
        }
        None
    }

    pub fn flatten(&self) -> Vec<&UiNode> {
        let mut out = Vec::new();
        let mut stack: Vec<&UiNode> = self.roots.iter().rev().collect();
        while let Some(node) = stack.pop() {
            out.push(node);
            stack.extend(node.children.iter().rev());
        }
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub patch_text: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RenderTreeOptions {
    /// Projected viewport rectangle (e.g. `(0, 0, width, height)`). When `Some` and `!include_offscreen`,
    /// nodes outside the viewport + 0.5x half-screen buffer are folded into concise summary lines.
    pub viewport: Option<Rect>,
    pub include_offscreen: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationOutput {
    pub tree_text: String,
    pub total_lines: usize,
    pub offset: usize,
    pub limit: usize,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<TreeDiff>,
}

fn clip_display_text(raw: &str, max_chars: usize) -> String {
    let single_line: String = raw
        .chars()
        .map(|ch| match ch {
            '\r' | '\n' | '\t' => ' ',
            other => other,
        })
        .collect();
    if single_line.chars().count() > max_chars {
        let mut out: String = single_line.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    } else {
        single_line
    }
}

pub fn format_node_line(node: &UiNode, depth: usize) -> String {
    let indent = "  ".repeat(depth);
    let mut line = format!("{indent}- {}", node.role);
    if let Some(name) = node.name.as_deref().filter(|s| !s.trim().is_empty()) {
        let max_chars = if node.is_interactive() { 160 } else { 100 };
        let clipped = clip_display_text(name, max_chars);
        let escaped = clipped.replace('\\', "\\\\").replace('"', "\\\"");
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
    if node.is_toggle() {
        meta.push(format!("enabled={}", node.enabled));
        if node.bounds.is_some_and(|r| r.width <= 1. || r.height <= 1.) {
            meta.push("tiny".into());
        }
    } else if !node.enabled {
        meta.push("disabled".to_string());
    }
    if node.focused {
        meta.push("focused".to_string());
    }
    if let Some(checked) = node.checked {
        meta.push(format!("checked={checked}"));
    } else if node.is_toggle() {
        meta.push("checked=unknown".into());
    }
    if let Some(id) = node.identifier.as_deref().filter(|s| !s.is_empty()) {
        meta.push(format!("id={id}"));
    }
    line.push_str(&format!(" [{}]", meta.join(", ")));

    if let Some(val) = node.value.as_deref().filter(|s| !s.is_empty()) {
        let clipped = clip_display_text(val, 120);
        line.push_str(&format!(": {clipped}"));
    }
    line
}

#[derive(Default)]
struct TreeFilter<'a> {
    role: Option<&'a str>,
    interactive: bool,
    dialog: bool,
    context: usize,
    literal: String,
    regex: Option<regex::Regex>,
}

impl<'a> TreeFilter<'a> {
    fn parse(mut text: &'a str) -> Self {
        text = text.trim_start();
        let mut f = Self::default();
        loop {
            let (word, rest) = text.split_once(' ').unwrap_or((text, ""));
            match word {
                "interactive:true" => f.interactive = true,
                "dialog:true" => f.dialog = true,
                _ if word.starts_with("role:") => f.role = Some(&word[5..]),
                _ if word.starts_with("context:") => {
                    f.context = word[8..].parse::<usize>().unwrap_or(0).min(4);
                }
                _ => break,
            }
            text = rest.trim_start();
        }
        if let Some(literal) = text.strip_prefix("literal:") {
            f.literal = literal.to_lowercase();
        } else {
            let stripped_re = text.strip_prefix("re:");
            let pattern = stripped_re.or_else(|| text.contains('|').then_some(text));
            f.regex = pattern.and_then(|p| {
                regex::RegexBuilder::new(p)
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .ok()
            });
            f.literal = stripped_re.unwrap_or(text).to_lowercase();
        }
        f
    }

    fn matches(&self, node: &UiNode, line: &str) -> bool {
        let text_match = |s: &str| match &self.regex {
            Some(re) => re.is_match(s),
            None => self.literal.is_empty() || s.to_lowercase().contains(&self.literal),
        };
        (!self.interactive || node.is_interactive())
            && self.role.is_none_or(|r| node.matches_role(r))
            && (text_match(line)
                || node.name.as_deref().is_some_and(text_match)
                || node.value.as_deref().is_some_and(text_match)
                || node.identifier.as_deref().is_some_and(text_match))
    }
}

pub fn render_tree_lines(
    tree: &UiTree,
    view: ObservationView,
    filter: Option<&str>,
) -> Vec<String> {
    render_tree_lines_with_options(tree, view, filter, RenderTreeOptions::default())
}

pub fn render_tree_lines_with_options(
    tree: &UiTree,
    view: ObservationView,
    filter: Option<&str>,
    options: RenderTreeOptions,
) -> Vec<String> {
    let raw_filter = filter.unwrap_or_default();
    let has_filter = !raw_filter.trim().is_empty();
    let filter = TreeFilter::parse(raw_filter);
    let flat_filter = has_filter && filter.context == 0;
    let buffered_vp = if options.include_offscreen {
        None
    } else {
        options.viewport.filter(|vp| vp.width > 0.0 && vp.height > 0.0).map(|vp| {
            let margin_x = vp.width * 0.5;
            let margin_y = vp.height * 0.5;
            (
                vp.x - margin_x,
                vp.x + vp.width + margin_x,
                vp.y - margin_y,
                vp.y + vp.height + margin_y,
            )
        })
    };

    #[derive(Default)]
    struct OffscreenCounts {
        above: usize,
        below: usize,
        side: usize,
    }

    impl OffscreenCounts {
        fn record(&mut self, b: Rect, min_y: f64, max_y: f64) {
            if b.y + b.height < min_y {
                self.above += 1;
            } else if b.y > max_y {
                self.below += 1;
            } else {
                self.side += 1;
            }
        }
    }

    fn node_is_onscreen(node: &UiNode, vp: Option<(f64, f64, f64, f64)>) -> bool {
        let Some((min_x, max_x, min_y, max_y)) = vp else {
            return true;
        };
        if node.focused {
            return true;
        }
        let Some(b) = node.bounds else {
            return true;
        };
        if b.width <= 0.0 || b.height <= 0.0 {
            return true;
        }
        b.x <= max_x && b.x + b.width >= min_x && b.y <= max_y && b.y + b.height >= min_y
    }

    let mut lines: Vec<(String, bool)> = Vec::new();
    let mut offscreen = OffscreenCounts::default();

    #[allow(clippy::too_many_arguments)]
    fn walk(
        nodes: &[UiNode],
        depth: usize,
        view: ObservationView,
        filter: &TreeFilter<'_>,
        flat_filter: bool,
        vp: Option<(f64, f64, f64, f64)>,
        inherited: usize,
        out: &mut Vec<(String, bool)>,
        offscreen: &mut OffscreenCounts,
    ) -> (bool, usize, bool) {
        let mut interactive = false;
        let mut up = 0;
        let mut any_onscreen = false;
        for node in nodes {
            let line_depth = if flat_filter { 0 } else { depth };
            let line = format_node_line(node, line_depth);
            let hit = filter.matches(node, &line);
            let own_onscreen = node_is_onscreen(node, vp);
            let index = out.len();
            out.push((line, false));
            let down = if hit {
                filter.context
            } else {
                inherited.saturating_sub(1)
            };
            let (child_interactive, child_context, child_onscreen) = walk(
                &node.children,
                depth + 1,
                view,
                filter,
                flat_filter,
                vp,
                down,
                out,
                offscreen,
            );
            let active = node.is_interactive() || child_interactive;
            interactive |= active;
            let visible = match view {
                ObservationView::Compact => {
                    node.has_meaningful_content() || !node.children.is_empty()
                }
                ObservationView::Interactive => active,
            };
            let keep_for_vp = own_onscreen || child_onscreen;
            any_onscreen |= keep_for_vp;
            if let Some(vp_bounds) = vp
                && !keep_for_vp
            {
                // This node and its entire subtree are off-screen; children already counted themselves.
                out.truncate(index);
                if visible && let Some(b) = node.bounds {
                    offscreen.record(b, vp_bounds.2, vp_bounds.3);
                }
                continue;
            }
            out[index].1 = (visible && hit) || inherited > 0 || child_context > 0;
            if visible && hit {
                up = up.max(filter.context);
            }
            up = up.max(child_context.saturating_sub(1));
        }
        (interactive, up, any_onscreen)
    }

    let roots = if filter.dialog {
        let dialog = tree.flatten().into_iter().rev().find(|n| {
            ["dialog", "systemdialog", "sheet", "alertdialog", "popover"]
                .iter()
                .any(|role| n.matches_role(role))
        });
        dialog.map_or(&[][..], std::slice::from_ref)
    } else {
        &tree.roots
    };
    walk(
        roots,
        0,
        view,
        &filter,
        flat_filter,
        buffered_vp,
        0,
        &mut lines,
        &mut offscreen,
    );
    let mut rendered: Vec<String> = lines
        .into_iter()
        .filter_map(|(line, show)| show.then_some(line))
        .collect();
    if !has_filter {
        if offscreen.above > 0 {
            rendered.insert(
                0,
                format!(
                    "... {} off-screen nodes above (pass include_offscreen:true)",
                    offscreen.above
                ),
            );
        }
        if offscreen.below > 0 {
            rendered.push(format!(
                "... {} off-screen nodes below (pass include_offscreen:true)",
                offscreen.below
            ));
        }
        if offscreen.side > 0 {
            rendered.push(format!(
                "... {} off-screen nodes outside viewport (pass include_offscreen:true)",
                offscreen.side
            ));
        }
    }
    rendered
}

pub fn render_tree(
    tree: &UiTree,
    view: ObservationView,
    filter: Option<&str>,
    offset: usize,
    limit: usize,
    base: Option<(&SnapshotId, &UiTree)>,
) -> ObservationOutput {
    render_tree_with_options(
        tree,
        view,
        filter,
        offset,
        limit,
        base,
        RenderTreeOptions::default(),
    )
}

pub fn render_tree_with_options(
    tree: &UiTree,
    view: ObservationView,
    filter: Option<&str>,
    offset: usize,
    limit: usize,
    base: Option<(&SnapshotId, &UiTree)>,
    options: RenderTreeOptions,
) -> ObservationOutput {
    let lines = render_tree_lines_with_options(tree, view, filter, options);
    let total_lines = lines.len();
    let effective_limit = limit.clamp(1, 1000);
    let start = offset.min(total_lines);
    let end = (start + effective_limit).min(total_lines);
    let has_more = end < total_lines;
    let next_offset = if has_more { Some(end) } else { None };
    let truncated = has_more || start > 0;
    let page_text = lines[start..end].join("\n");

    let raw_diff = if offset == 0 && filter.is_none() {
        base.map(|(base_id, base_tree)| {
            let base_lines = render_tree_lines_with_options(base_tree, view, None, options);
            diff_line_slices(base_id, &base_lines, &lines)
        })
    } else {
        None
    };

    let (tree_text, diff) = match raw_diff {
        Some(d) if d.unchanged => (
            format!("[unchanged since {}]", d.base_snapshot_id.as_str()),
            Some(TreeDiff {
                base_snapshot_id: d.base_snapshot_id,
                unchanged: true,
                removed_count: 0,
                patch_text: String::new(),
            }),
        ),
        Some(d) if d.patch_text.len() * 100 <= page_text.len() * 60 => (
            d.patch_text,
            Some(TreeDiff {
                base_snapshot_id: d.base_snapshot_id,
                unchanged: false,
                removed_count: d.removed_count,
                patch_text: String::new(),
            }),
        ),
        _ => (page_text, None),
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

fn find_meta_bracket_span(line: &str) -> Option<(usize, usize)> {
    // Skip any quoted node name/value segment before looking for trailing `[ref=..., ...]` metadata.
    let mut in_quotes = false;
    let mut escaped = false;
    let mut open = None;
    for (idx, ch) in line.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '[' {
            open = Some(idx);
            break;
        }
    }
    let open = open?;
    let rel_close = line[open..].find(']')?;
    Some((open, open + rel_close))
}

fn is_ref_meta_token(part: &str) -> bool {
    part.strip_prefix("ref=e")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_bounds_meta_token(part: &str) -> Option<(i64, i64, i64, i64)> {
    let inner = part.strip_prefix("@(")?.strip_suffix(')')?;
    let mut parts = inner.split(',');
    let x = parts.next()?.parse::<i64>().ok()?;
    let y = parts.next()?.parse::<i64>().ok()?;
    let wh = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (w_s, h_s) = wh.split_once('x')?;
    let w = w_s.parse::<i64>().ok()?;
    let h = h_s.parse::<i64>().ok()?;
    Some((x, y, w, h))
}

fn extract_line_bounds(line: &str) -> Option<(i64, i64, i64, i64)> {
    let (open, close) = find_meta_bracket_span(line)?;
    line[open + 1..close]
        .split(", ")
        .find_map(parse_bounds_meta_token)
}

fn bounds_shift_exceeds(a: Option<(i64, i64, i64, i64)>, b: Option<(i64, i64, i64, i64)>, max_px: i64) -> bool {
    match (a, b) {
        (Some(ra), Some(rb)) => {
            (ra.0 - rb.0).abs() > max_px
                || (ra.1 - rb.1).abs() > max_px
                || (ra.2 - rb.2).abs() > max_px
                || (ra.3 - rb.3).abs() > max_px
        }
        (None, None) => false,
        _ => true,
    }
}

fn normalize_line_for_diff(line: &str) -> String {
    let Some((open, close)) = find_meta_bracket_span(line) else {
        return line.to_string();
    };
    let meta = &line[open + 1..close];
    let kept: Vec<&str> = meta
        .split(", ")
        .filter(|part| !is_ref_meta_token(part) && parse_bounds_meta_token(part).is_none())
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
        // Guard against pure layout/scroll shifts (>8px) where text/roles are identical.
        let mut base_by_key: HashMap<&str, std::collections::VecDeque<&str>> = HashMap::new();
        for (idx, line) in base_lines.iter().enumerate() {
            base_by_key
                .entry(base_norm[idx].as_str())
                .or_default()
                .push_back(line.as_str());
        }
        for (idx, curr_line) in curr_lines.iter().enumerate() {
            if let Some(base_line) = base_by_key
                .get_mut(curr_norm[idx].as_str())
                .and_then(|q| q.pop_front())
                && bounds_shift_exceeds(
                    extract_line_bounds(base_line),
                    extract_line_bounds(curr_line.as_str()),
                    8,
                )
            {
                removed.push(base_line);
                added.push(curr_line.as_str());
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
            && !node.matches_role(role)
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
    fn filtered_dialog_keeps_refs_and_only_requested_context() {
        let mut tree = sample_tree("Submit");
        let mut dialog = tree.roots[0].children.pop().unwrap();
        dialog.role = "AXDialog".into();
        let mut child = tree.roots[0].children[0].clone();
        child.ref_id = "e4".into();
        dialog.children.push(child);
        tree.roots[0].children.push(dialog);
        let filter = |f| render_tree_lines(&tree, ObservationView::Compact, Some(f)).join("\n");
        let hits = filter("dialog:true role:textbox interactive:true re:em[a-z]+");
        assert!(hits.contains("ref=e4"));
        assert!(!hits.contains("ref=e2"));
        let ctx = filter("context:1 role:dialog");
        assert!(ctx.contains("ref=e1") && ctx.contains("ref=e4"));
        assert!(!ctx.contains("ref=e2"));
        assert!(filter("literal:Submit|Email").is_empty());
    }

    #[test]
    fn electron_toggle_is_searchable_with_explicit_state() {
        let mut tree = sample_tree("Gemini 4 Carbon");
        let toggle = &mut tree.roots[0].children[1];
        toggle.role = "AXCheckBox".into();
        toggle.checked = Some(false);
        let lines = render_tree_lines(
            &tree,
            ObservationView::Compact,
            Some("Model|模型|Gemini|Ultra"),
        );
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("checked=false"));
        assert!(lines[0].contains("enabled=true"));
        assert_eq!(
            find_nodes(
                &tree,
                &NodeQuery {
                    role: Some("checkbox".into()),
                    ..Default::default()
                }
            )
            .len(),
            1
        );
    }

    #[test]
    fn tree_diff_and_pagination_work() {
        let t1 = sample_tree("Submit");
        let t2 = sample_tree("Continue");
        let base_id = SnapshotId("snap_1".into());

        let unchanged = render_tree(&t1, ObservationView::Compact, None, 0, 100, Some((&base_id, &t1)));
        assert!(unchanged.diff.as_ref().unwrap().unchanged);
        assert!(unchanged.diff.as_ref().unwrap().patch_text.is_empty());
        assert!(unchanged.tree_text.contains("unchanged since snap_1"));

        // Standalone diff_trees returns full patch_text.
        let standalone = diff_trees(&base_id, &t1, &t2, ObservationView::Compact);
        assert!(!standalone.unchanged);
        assert_eq!(standalone.removed_count, 1);
        assert!(standalone.patch_text.contains("Continue"));

        // render_tree drops bloated diff (>60% of page_text) and returns page_text directly.
        let changed = render_tree(&t2, ObservationView::Compact, None, 0, 100, Some((&base_id, &t1)));
        assert!(changed.diff.is_none());
        assert!(changed.tree_text.contains("Continue"));
        assert!(!changed.tree_text.contains("@@ diff"));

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
    fn tree_diff_ignores_ref_and_bounds_shift_when_top_node_inserted() {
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
                children: (0..10)
                    .map(|i| mk_btn(&format!("e{}", i + 2), &format!("Msg{i}"), 50.0 + i as f64 * 40.0))
                    .collect(),
            }],
        };
        // Inserting "Banner" at top shifts every sibling's ref AND y coordinate by +40px.
        let mut curr_children = vec![mk_btn("e2", "Banner", 10.0)];
        for i in 0..10 {
            curr_children.push(mk_btn(
                &format!("e{}", i + 3),
                &format!("Msg{i}"),
                90.0 + i as f64 * 40.0,
            ));
        }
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
                children: curr_children,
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
        let diff = out.diff.as_ref().expect("compact diff should be kept");
        assert!(!diff.unchanged);
        assert_eq!(diff.removed_count, 0);
        // Mutual exclusion: patch lives strictly in tree_text, never duplicated in diff.patch_text.
        assert!(diff.patch_text.is_empty());
        assert!(out.tree_text.contains("+   - AXButton \"Banner\" [ref=e2, @(10,10,100x30)]"));
        assert!(!out.tree_text.contains("Msg0"));
        assert!(!out.tree_text.contains("Msg9"));
        let json = serde_json::to_string(&out).unwrap();
        assert!(!json.contains("patch_text"));
    }

    #[test]
    fn tree_diff_reports_pure_layout_shift_over_8px_without_false_unchanged() {
        let mk_btn = |y: f64| UiNode {
            ref_id: "e1".into(),
            role: "Button".into(),
            name: Some("Run".into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect {
                x: 10.0,
                y,
                width: 80.0,
                height: 30.0,
            }),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec!["Invoke".into()],
            backend_key: None,
            children: vec![],
        };
        let t_base = UiTree {
            title: "Shift".into(),
            url: None,
            roots: vec![mk_btn(100.0)],
        };
        let t_small = UiTree {
            title: "Shift".into(),
            url: None,
            roots: vec![mk_btn(106.0)],
        };
        let t_large = UiTree {
            title: "Shift".into(),
            url: None,
            roots: vec![mk_btn(140.0)],
        };
        let base_id = SnapshotId("s1".into());
        assert!(diff_trees(&base_id, &t_base, &t_small, ObservationView::Compact).unchanged);
        let shifted = diff_trees(&base_id, &t_base, &t_large, ObservationView::Compact);
        assert!(!shifted.unchanged);
        assert_eq!(shifted.removed_count, 1);
        assert!(shifted.patch_text.contains("@(10,140,80x30)"));
    }

    #[test]
    fn viewport_culling_folds_offscreen_nodes_and_keeps_focused_and_unbounded() {
        let mk_text = |r: &str, name: &str, bounds: Option<Rect>, focused: bool| UiNode {
            ref_id: r.into(),
            role: "Text".into(),
            name: Some(name.into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds,
            enabled: true,
            focused,
            checked: None,
            actions: vec![],
            backend_key: None,
            children: vec![],
        };
        let rect = |y: f64| Some(Rect { x: 10.0, y, width: 200.0, height: 40.0 });
        let tree = UiTree {
            title: "Long".into(),
            url: None,
            roots: vec![
                mk_text("e1", "FarAbove", rect(-1000.0), false),
                mk_text("e2", "InView", rect(200.0), false),
                mk_text("e3", "InBufferBelow", rect(700.0), false),
                mk_text("e4", "FarBelow", rect(1500.0), false),
                mk_text("e5", "FocusedFar", rect(2500.0), true),
                mk_text("e6", "Unbounded", None, false),
            ],
        };
        let vp = Some(Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 });
        let culled = render_tree_lines_with_options(
            &tree,
            ObservationView::Compact,
            None,
            RenderTreeOptions { viewport: vp, include_offscreen: false },
        );
        let joined = culled.join("\n");
        assert!(joined.contains("1 off-screen nodes above"));
        assert!(joined.contains("1 off-screen nodes below"));
        assert!(joined.contains("InView"));
        assert!(joined.contains("InBufferBelow"));
        assert!(joined.contains("FocusedFar"));
        assert!(joined.contains("Unbounded"));
        assert!(!joined.contains("FarAbove"));
        assert!(!joined.contains("FarBelow"));

        let full = render_tree_lines_with_options(
            &tree,
            ObservationView::Compact,
            None,
            RenderTreeOptions { viewport: vp, include_offscreen: true },
        );
        let full_joined = full.join("\n");
        assert!(full_joined.contains("FarAbove") && full_joined.contains("FarBelow"));
        assert!(!full_joined.contains("off-screen nodes"));

        // Nested 3-level off-screen subtree must count each node exactly once (3, not 6/7).
        let mut grandchild = mk_text("e12", "Grandchild", rect(2080.0), false);
        grandchild.children = vec![];
        let mut child = mk_text("e11", "Child", rect(2040.0), false);
        child.children = vec![grandchild];
        let mut parent = mk_text("e10", "Parent", rect(2000.0), false);
        parent.children = vec![child];
        let nested_tree = UiTree {
            title: "NestedOffscreen".into(),
            url: None,
            roots: vec![mk_text("e1", "OnScreen", rect(100.0), false), parent],
        };
        let nested_culled = render_tree_lines_with_options(
            &nested_tree,
            ObservationView::Compact,
            None,
            RenderTreeOptions { viewport: vp, include_offscreen: false },
        );
        let nested_joined = nested_culled.join("\n");
        assert!(
            nested_joined.contains("... 3 off-screen nodes below (pass include_offscreen:true)"),
            "expected exact count 3 for 3-level off-screen subtree, got:\n{nested_joined}"
        );
    }

    #[test]
    fn name_clipping_and_flat_filter_preserve_searchability() {
        let long_name = format!("{} NEEDLE_END", "A".repeat(140));
        let mut tree = sample_tree("Submit");
        tree.roots[0].children.push(UiNode {
            ref_id: "e9".into(),
            role: "Text".into(),
            name: Some(long_name),
            value: Some("line1\nline2\tvalue".into()),
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect { x: 10.0, y: 120.0, width: 300.0, height: 40.0 }),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec![],
            backend_key: None,
            children: vec![],
        });
        let line = format_node_line(&tree.roots[0].children[2], 0);
        assert!(line.contains('…'));
        assert!(!line.contains('\n'));
        assert!(line.contains("line1 line2 value"));

        // Filter matches unclipped raw name beyond 100 chars and returns flat depth=0 output.
        let flat = render_tree_lines(&tree, ObservationView::Compact, Some("NEEDLE_END"));
        assert_eq!(flat.len(), 1);
        assert!(flat[0].starts_with("- Text"), "expected flat unindented line, got {:?}", flat[0]);

        // With context:1 indentation is preserved.
        let ctx = render_tree_lines(&tree, ObservationView::Compact, Some("context:1 NEEDLE_END"));
        assert!(ctx.iter().any(|l| l.starts_with("  - Text")));
    }

    #[test]
    fn paginated_render_tree_diffs_against_full_lines_without_false_deletions() {
        let mk_btn = |r: &str, name: &str, y: f64| UiNode {
            ref_id: r.into(),
            role: "AXButton".into(),
            name: Some(name.into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect { x: 10.0, y, width: 80.0, height: 24.0 }),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec!["press".into()],
            backend_key: None,
            children: vec![],
        };
        let tree = UiTree {
            title: "Paged".into(),
            url: None,
            roots: (1..=10)
                .map(|i| mk_btn(&format!("e{i}"), &format!("Item {i}"), i as f64 * 30.0))
                .collect(),
        };
        let out = render_tree(
            &tree,
            ObservationView::Compact,
            None,
            0,
            5,
            Some((&SnapshotId("snap_prev".into()), &tree)),
        );
        let diff = out.diff.unwrap();
        assert!(diff.unchanged, "unchanged paginated tree must report unchanged=true");
        assert_eq!(diff.removed_count, 0);
        assert!(out.has_more);
        assert_eq!(out.tree_text, "[unchanged since snap_prev]");
    }

    #[test]
    fn normalize_line_for_diff_ignores_brackets_inside_quoted_name() {
        let a = r#"button "[Draft] Save" [ref=e4, @(10,20,80x30)]"#;
        let b = r#"button "[Draft] Save" [ref=e9, @(10,20,80x30)]"#;
        assert_eq!(normalize_line_for_diff(a), normalize_line_for_diff(b));

        let mk = |r: &str, name: &str| UiNode {
            ref_id: r.into(),
            role: "AXStaticText".into(),
            name: Some(name.into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect {
                x: 10.0,
                y: 20.0,
                width: 80.0,
                height: 20.0,
            }),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec![],
            backend_key: None,
            children: vec![],
        };
        let n1 = format_node_line(&mk("e1", r#"C:\Users\"#), 0);
        let n2 = format_node_line(&mk("e2", r#"C:\Users\"#), 0);
        assert_eq!(normalize_line_for_diff(&n1), normalize_line_for_diff(&n2));

        let q1 = format_node_line(&mk("e3", r#"Say "[hi]"\"#), 0);
        let q2 = format_node_line(&mk("e4", r#"Say "[hi]"\"#), 0);
        assert_eq!(normalize_line_for_diff(&q1), normalize_line_for_diff(&q2));
    }

    #[test]
    fn tree_filter_trims_leading_space_and_strips_failed_re_prefix() {
        let f = TreeFilter::parse("  re:[unclosed");
        assert!(f.regex.is_none());
        assert_eq!(f.literal, "[unclosed");
        let g = TreeFilter::parse("  dialog:true role:button Save");
        assert!(g.dialog);
        assert_eq!(g.role, Some("button"));
        assert_eq!(g.literal, "save");
    }
}
