use std::collections::HashMap;

use anycu_core::Rect;

pub const MAX_STACK_CARDS: usize = 4;
pub const CARD_WIDTH: f64 = 288.0;
pub const CARD_HEIGHT: f64 = 180.0;
pub const STACK_STEP_Y: f64 = 14.0;
pub const STACK_INSET_X: f64 = 12.0;
pub const EXPANDED_GAP: f64 = 12.0;
pub const ZOOM_MAX_WIDTH: f64 = 680.0;
pub const ZOOM_MAX_HEIGHT: f64 = 460.0;
pub const ZOOM_MIN_WIDTH: f64 = 480.0;
pub const ZOOM_MIN_HEIGHT: f64 = 300.0;
pub const PANEL_PAD: f64 = 16.0;
pub const SCREEN_MARGIN: f64 = 20.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipViewMode {
    Stacked,
    Expanded,
    Zoomed { target_key: String },
}

/// Axis-aligned rectangle in AppKit screen/panel coordinates (bottom-left origin, `+y` upward).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PipRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl PipRect {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x
            && px <= self.x + self.width
            && py >= self.y
            && py <= self.y + self.height
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardLayout {
    pub target_key: String,
    pub frame_in_panel: PipRect,
    pub alpha: f64,
    pub z_index: usize,
}

/// Complete scene layout inside the transparent borderless `NSPanel`.
/// `cards` are ordered back-to-front (`last()` is topmost in z-order).
#[derive(Debug, Clone, PartialEq)]
pub struct PipSceneLayout {
    pub panel_frame: PipRect,
    pub cards: Vec<CardLayout>,
}

/// Pure state machine governing bottom-right anchoring, cohesive multi-card dragging,
/// layered stacking, stack expansion, and click-to-zoom read-only preview.
#[derive(Debug)]
pub struct PipDeckState {
    pub mode: PipViewMode,
    /// Active target keys ordered front-to-back (`cards[0]` is frontmost / most recently active).
    pub cards: Vec<String>,
    pub card_aspects: HashMap<String, f64>,
    /// Bottom-right point `(ax, ay)` of the card content box in screen coordinates.
    pub anchor: Option<(f64, f64)>,
}

impl Default for PipDeckState {
    fn default() -> Self {
        Self::new()
    }
}

impl PipDeckState {
    pub fn new() -> Self {
        Self {
            mode: PipViewMode::Stacked,
            cards: Vec::new(),
            card_aspects: HashMap::new(),
            anchor: None,
        }
    }

    /// Inserts or refreshes a target in the deck. Returns `true` if card ordering or membership changed.
    pub fn upsert_active_target(&mut self, target_key: String, aspect: Option<f64>) -> bool {
        if let Some(a) = aspect.filter(|v| v.is_finite() && *v > 0.1) {
            self.card_aspects.insert(target_key.clone(), a.clamp(0.5, 2.5));
        }

        let prev_cards = self.cards.clone();
        match &self.mode {
            PipViewMode::Stacked => {
                self.cards.retain(|k| k != &target_key);
                self.cards.insert(0, target_key);
            }
            PipViewMode::Expanded | PipViewMode::Zoomed { .. } => {
                // Keep card positions stable while expanded or zoomed so cards never jump under the user.
                if !self.cards.contains(&target_key) {
                    self.cards.push(target_key);
                }
            }
        }

        let zoomed_key = self.zoomed_target_key().map(str::to_string);
        while self.cards.len() > MAX_STACK_CARDS {
            if let Some(evict_idx) = self
                .cards
                .iter()
                .rposition(|k| zoomed_key.as_deref() != Some(k.as_str()))
            {
                self.cards.remove(evict_idx);
            } else {
                self.cards.pop();
            }
        }
        self.cards != prev_cards
    }

    /// Clears active window cards when hiding after idle while preserving the user's dragged `anchor`.
    pub fn clear_active_cards(&mut self) {
        self.cards.clear();
        self.card_aspects.clear();
        self.mode = PipViewMode::Stacked;
    }

    pub fn zoomed_target_key(&self) -> Option<&str> {
        match &self.mode {
            PipViewMode::Zoomed { target_key } => Some(target_key.as_str()),
            _ => None,
        }
    }

    pub fn on_left_click(&mut self, clicked_target_key: &str) -> &PipViewMode {
        match &self.mode {
            PipViewMode::Stacked => {
                if self.cards.len() >= 2 {
                    self.mode = PipViewMode::Expanded;
                } else if let Some(key) = self
                    .cards
                    .iter()
                    .find(|k| k.as_str() == clicked_target_key)
                    .or_else(|| self.cards.first())
                    .cloned()
                {
                    self.mode = PipViewMode::Zoomed { target_key: key };
                }
            }
            PipViewMode::Expanded => {
                if self.cards.iter().any(|k| k == clicked_target_key) {
                    self.cards.retain(|k| k != clicked_target_key);
                    self.cards.insert(0, clicked_target_key.to_string());
                    self.mode = PipViewMode::Zoomed {
                        target_key: clicked_target_key.to_string(),
                    };
                } else {
                    self.mode = PipViewMode::Stacked;
                }
            }
            PipViewMode::Zoomed { .. } => {
                self.mode = PipViewMode::Stacked;
            }
        }
        &self.mode
    }

    pub fn on_right_click(&mut self) -> &PipViewMode {
        self.mode = PipViewMode::Stacked;
        &self.mode
    }

    /// Handles trackpad/mouse scroll on multi-card stacks (`delta_y > 0` expands, `< 0` collapses).
    pub fn on_scroll_delta(&mut self, delta_y: f64) -> bool {
        if self.cards.len() < 2 {
            return false;
        }
        match self.mode {
            PipViewMode::Stacked if delta_y > 1.5 => {
                self.mode = PipViewMode::Expanded;
                true
            }
            PipViewMode::Expanded if delta_y < -1.5 => {
                self.mode = PipViewMode::Stacked;
                true
            }
            _ => false,
        }
    }

    /// Updates the cohesive bottom-right anchor after the user drags the panel frame.
    pub fn set_anchor_from_panel_origin(
        &mut self,
        panel_origin_x: f64,
        panel_origin_y: f64,
        panel_width: f64,
        visible_screen: PipRect,
    ) {
        let content_w = (panel_width - 2.0 * PANEL_PAD).max(CARD_WIDTH);
        let raw_ax = panel_origin_x + panel_width - PANEL_PAD;
        let raw_ay = panel_origin_y + PANEL_PAD;
        let min_ax = visible_screen.x + content_w.min(visible_screen.width) * 0.4;
        let max_ax = visible_screen.x + visible_screen.width - 4.0;
        let min_ay = visible_screen.y + 4.0;
        let max_ay = visible_screen.y + visible_screen.height - CARD_HEIGHT * 0.4;
        self.anchor = Some((
            raw_ax.clamp(min_ax.min(max_ax), max_ax),
            raw_ay.clamp(min_ay.min(max_ay), max_ay),
        ));
    }

    pub fn compute_layout(&self, visible_screen: PipRect) -> PipSceneLayout {
        let (ax, ay) = self.anchor.unwrap_or((
            visible_screen.x + visible_screen.width - SCREEN_MARGIN,
            visible_screen.y + SCREEN_MARGIN,
        ));

        let (content_w, content_h, cards) = match &self.mode {
            PipViewMode::Stacked => self.layout_stacked(),
            PipViewMode::Expanded => self.layout_expanded(visible_screen),
            PipViewMode::Zoomed { target_key } => self.layout_zoomed(target_key, visible_screen),
        };

        let panel_w = content_w + 2.0 * PANEL_PAD;
        let panel_h = content_h + 2.0 * PANEL_PAD;

        let raw_x = ax + PANEL_PAD - panel_w;
        let raw_y = ay - PANEL_PAD;

        let min_x = visible_screen.x + SCREEN_MARGIN - PANEL_PAD;
        let max_x = visible_screen.x + visible_screen.width - SCREEN_MARGIN - panel_w + PANEL_PAD;
        let min_y = visible_screen.y + SCREEN_MARGIN - PANEL_PAD;
        let max_y = visible_screen.y + visible_screen.height - SCREEN_MARGIN - panel_h + PANEL_PAD;

        let clamped_x = if min_x <= max_x {
            raw_x.clamp(min_x, max_x)
        } else {
            visible_screen.x + (visible_screen.width - panel_w) * 0.5
        };
        let clamped_y = if min_y <= max_y {
            raw_y.clamp(min_y, max_y)
        } else {
            visible_screen.y + (visible_screen.height - panel_h) * 0.5
        };

        PipSceneLayout {
            panel_frame: PipRect {
                x: clamped_x,
                y: clamped_y,
                width: panel_w,
                height: panel_h,
            },
            cards,
        }
    }

    fn layout_stacked(&self) -> (f64, f64, Vec<CardLayout>) {
        let n = self.cards.len().min(MAX_STACK_CARDS);
        if n == 0 {
            return (CARD_WIDTH, CARD_HEIGHT, Vec::new());
        }
        let content_h = CARD_HEIGHT + STACK_STEP_Y * ((n - 1) as f64);
        let mut cards = Vec::with_capacity(n);
        // Emit back-to-front so index 0 (frontmost) sits on top.
        for i in (0..n).rev() {
            let depth = i as f64;
            let w = (CARD_WIDTH - 2.0 * STACK_INSET_X * depth).max(192.0);
            let h = (CARD_HEIGHT - 10.0 * depth).max(130.0);
            let x = PANEL_PAD + (CARD_WIDTH - w) * 0.5;
            let y = PANEL_PAD + (CARD_HEIGHT - h) + STACK_STEP_Y * depth;
            let alpha = (1.0 - 0.12 * depth).max(0.64);
            cards.push(CardLayout {
                target_key: self.cards[i].clone(),
                frame_in_panel: PipRect {
                    x,
                    y,
                    width: w,
                    height: h,
                },
                alpha,
                z_index: n - 1 - i,
            });
        }
        (CARD_WIDTH, content_h, cards)
    }

    fn layout_expanded(&self, visible_screen: PipRect) -> (f64, f64, Vec<CardLayout>) {
        let n = self.cards.len().min(MAX_STACK_CARDS);
        if n <= 1 {
            return self.layout_stacked();
        }
        let avail_h = (visible_screen.height - 2.0 * SCREEN_MARGIN - 2.0 * PANEL_PAD).max(CARD_HEIGHT);
        let single_col_h = (n as f64) * CARD_HEIGHT + ((n - 1) as f64) * EXPANDED_GAP;

        let (cols, content_w, content_h) = if single_col_h <= avail_h {
            (1usize, CARD_WIDTH, single_col_h)
        } else {
            let rows = n.div_ceil(2);
            (
                2usize,
                2.0 * CARD_WIDTH + EXPANDED_GAP,
                (rows as f64) * CARD_HEIGHT + ((rows - 1) as f64) * EXPANDED_GAP,
            )
        };

        let mut cards = Vec::with_capacity(n);
        for i in (0..n).rev() {
            let row = i / cols;
            let col = i % cols;
            // Anchor most recent card (i == 0) in the bottom-right slot.
            let x = if cols == 1 {
                PANEL_PAD
            } else {
                PANEL_PAD + ((cols - 1 - col) as f64) * (CARD_WIDTH + EXPANDED_GAP)
            };
            let y = PANEL_PAD + (row as f64) * (CARD_HEIGHT + EXPANDED_GAP);
            cards.push(CardLayout {
                target_key: self.cards[i].clone(),
                frame_in_panel: PipRect {
                    x,
                    y,
                    width: CARD_WIDTH,
                    height: CARD_HEIGHT,
                },
                alpha: 1.0,
                z_index: n - 1 - i,
            });
        }
        (content_w, content_h, cards)
    }

    fn layout_zoomed(
        &self,
        target_key: &str,
        visible_screen: PipRect,
    ) -> (f64, f64, Vec<CardLayout>) {
        let key = self
            .cards
            .iter()
            .find(|k| k.as_str() == target_key)
            .or_else(|| self.cards.first())
            .cloned();
        let Some(key) = key else {
            return (CARD_WIDTH, CARD_HEIGHT, Vec::new());
        };
        let aspect = self
            .card_aspects
            .get(&key)
            .copied()
            .unwrap_or(16.0 / 10.0)
            .clamp(0.5, 2.5);
        let max_w = ZOOM_MAX_WIDTH.min((visible_screen.width - 2.0 * SCREEN_MARGIN - 2.0 * PANEL_PAD).max(240.0));
        let max_h = ZOOM_MAX_HEIGHT.min((visible_screen.height - 2.0 * SCREEN_MARGIN - 2.0 * PANEL_PAD).max(180.0));

        let mut w = max_w;
        let mut h = w / aspect;
        if h > max_h {
            h = max_h;
            w = h * aspect;
        }
        if w < ZOOM_MIN_WIDTH && max_w >= ZOOM_MIN_WIDTH {
            let scale = (ZOOM_MIN_WIDTH / w).min(max_h / h);
            w *= scale;
            h *= scale;
        }
        if h < ZOOM_MIN_HEIGHT && max_h >= ZOOM_MIN_HEIGHT {
            let scale = (ZOOM_MIN_HEIGHT / h).min(max_w / w);
            w *= scale;
            h *= scale;
        }
        w = w.min(max_w).round();
        h = h.min(max_h).round();

        (
            w,
            h,
            vec![CardLayout {
                target_key: key,
                frame_in_panel: PipRect {
                    x: PANEL_PAD,
                    y: PANEL_PAD,
                    width: w,
                    height: h,
                },
                alpha: 1.0,
                z_index: 0,
            }],
        )
    }
}

/// Returns the topmost card whose frame contains `(local_x, local_y)` in panel coordinates.
pub fn hit_test_card(layout: &PipSceneLayout, local_x: f64, local_y: f64) -> Option<&str> {
    layout
        .cards
        .iter()
        .rev()
        .find(|c| c.frame_in_panel.contains(local_x, local_y))
        .map(|c| c.target_key.as_str())
}

// Classic macOS angled arrow cursor polygon with hotspot tip at `(0.0, 0.0)`.
const CURSOR_POLY: &[(f64, f64)] = &[
    (0.0, 0.0),
    (0.0, 17.0),
    (4.2, 13.4),
    (7.2, 20.5),
    (9.8, 19.3),
    (6.8, 12.2),
    (12.2, 12.0),
];

/// Encodes raw top-down `RGBA8` pixels into a top-down 32-bit `BGRA` Windows BMP buffer
/// (54-byte header + uncompressed BGRA pixels), drawing an automation virtual pointer
/// (plus an optional action pulse halo) strictly inside the preview frame (`NO_VIRTUAL_CURSOR_OVERLAY`).
pub fn encode_rgba_to_bmp_with_pointer(
    rgba: &[u8],
    width: u32,
    height: u32,
    highlight_norm: Option<Rect>,
    zoomed: bool,
    show_pulse: bool,
) -> Vec<u8> {
    if width == 0 || height == 0 || rgba.len() < (width as usize) * (height as usize) * 4 {
        return Vec::new();
    }
    let w = width as usize;
    let h = height as usize;
    let pixel_bytes = w * h * 4;
    let total_size = 54 + pixel_bytes;
    let mut out = Vec::with_capacity(total_size);

    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(total_size as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());

    // BITMAPINFOHEADER (40 bytes) — negative height for top-down pixel order
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(-(height as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    // RGBA -> BGRA
    for chunk in rgba[..pixel_bytes].as_chunks::<4>().0 {
        out.push(chunk[2]);
        out.push(chunk[1]);
        out.push(chunk[0]);
        out.push(chunk[3]);
    }

    if let Some(hl) = highlight_norm {
        let cx = ((hl.x + hl.width * 0.5).clamp(0.0, 1.0)) * (width as f64);
        let cy = ((hl.y + hl.height * 0.5).clamp(0.0, 1.0)) * (height as f64);

        if show_pulse {
            let r_outer = if zoomed {
                (width.min(height) as f64 * 0.045).clamp(14.0, 26.0)
            } else {
                (width.min(height) as f64 * 0.055).clamp(8.0, 16.0)
            };
            let r_inner = (r_outer - 2.8).max(3.0);
            let x0 = (cx - r_outer - 1.0).floor().max(0.0) as usize;
            let x1 = (cx + r_outer + 1.0).ceil().min((width - 1) as f64) as usize;
            let y0 = (cy - r_outer - 1.0).floor().max(0.0) as usize;
            let y1 = (cy + r_outer + 1.0).ceil().min((height - 1) as f64) as usize;
            for py in y0..=y1 {
                for px in x0..=x1 {
                    let dist = ((px as f64 - cx).powi(2) + (py as f64 - cy).powi(2)).sqrt();
                    if dist >= r_inner && dist <= r_outer {
                        let off = 54 + (py * w + px) * 4;
                        out[off] = ((out[off] as u16 + 255 * 3) / 4) as u8;
                        out[off + 1] = ((out[off + 1] as u16 + 190 * 3) / 4) as u8;
                        out[off + 2] = ((out[off + 2] as u16 + 56 * 3) / 4) as u8;
                        out[off + 3] = 255;
                    }
                }
            }
        }

        let s = if zoomed {
            ((width.min(height) as f64) / 340.0).clamp(1.25, 2.5)
        } else {
            ((width.min(height) as f64) / 380.0).clamp(0.85, 1.4)
        };
        stamp_virtual_pointer(&mut out, w, h, cx, cy, s);
    }

    out
}

fn stamp_virtual_pointer(out: &mut [u8], w: usize, h: usize, cx: f64, cy: f64, s: f64) {
    let halo = 1.65 * s;
    let pad = halo + 4.0 * s;
    let x0 = (cx - pad).floor().max(0.0) as usize;
    let x1 = (cx + 13.0 * s + pad).ceil().min((w - 1) as f64) as usize;
    let y0 = (cy - pad).floor().max(0.0) as usize;
    let y1 = (cy + 21.0 * s + pad).ceil().min((h - 1) as f64) as usize;

    // Pass 1: subtle drop shadow under pointer
    let sh_dx = 1.5 * s;
    let sh_dy = 2.0 * s;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let lx = (px as f64 - cx - sh_dx) / s;
            let ly = (py as f64 - cy - sh_dy) / s;
            let inside = point_in_poly(lx, ly, CURSOR_POLY);
            let dist = if inside {
                0.0
            } else {
                dist_to_poly_edges(lx, ly, CURSOR_POLY)
            };
            if dist <= 1.8 {
                let cov = if inside {
                    1.0
                } else {
                    (1.0 - dist / 1.8).clamp(0.0, 1.0)
                };
                let alpha = 0.36 * cov;
                let off = 54 + (py * w + px) * 4;
                blend_bgra(out, off, 0, 0, 0, alpha);
            }
        }
    }

    // Pass 2: crisp white outline + high-contrast obsidian pointer body
    for py in y0..=y1 {
        for px in x0..=x1 {
            let lx = (px as f64 - cx) / s;
            let ly = (py as f64 - cy) / s;
            let inside = point_in_poly(lx, ly, CURSOR_POLY);
            let edge_dist = dist_to_poly_edges(lx, ly, CURSOR_POLY);

            // Outer white border extending 1.45 local units outside polygon + 0.85 inside
            let outer_dist = if inside { 0.0 } else { edge_dist };
            if outer_dist <= 1.75 {
                let off = 54 + (py * w + px) * 4;
                let white_cov = if inside {
                    1.0
                } else {
                    (1.75 - outer_dist).clamp(0.0, 1.0)
                };
                blend_bgra(out, off, 255, 255, 255, white_cov);

                if inside && edge_dist >= 0.72 {
                    let dark_cov = ((edge_dist - 0.72) / 0.45).clamp(0.0, 1.0);
                    blend_bgra(out, off, 42, 23, 15, dark_cov);
                }
            }
        }
    }
}

fn blend_bgra(out: &mut [u8], off: usize, b: u8, g: u8, r: u8, alpha: f64) {
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    out[off] = ((out[off] as f64) * inv + (b as f64) * a).round() as u8;
    out[off + 1] = ((out[off + 1] as f64) * inv + (g as f64) * a).round() as u8;
    out[off + 2] = ((out[off + 2] as f64) * inv + (r as f64) * a).round() as u8;
    out[off + 3] = 255;
}

fn point_in_poly(x: f64, y: f64, poly: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let intersects = ((yi > y) != (yj > y))
            && (x < (xj - xi) * (y - yi) / ((yj - yi) + 1e-12) + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn dist_to_poly_edges(x: f64, y: f64, poly: &[(f64, f64)]) -> f64 {
    let n = poly.len();
    let mut best = f64::MAX;
    for i in 0..n {
        let (ax, ay) = poly[i];
        let (bx, by) = poly[(i + 1) % n];
        let dx = bx - ax;
        let dy = by - ay;
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 1e-12 {
            (((x - ax) * dx + (y - ay) * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let px = ax + t * dx;
        let py = ay + t * dy;
        let d = ((x - px).powi(2) + (y - py).powi(2)).sqrt();
        if d < best {
            best = d;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: PipRect = PipRect {
        x: 0.0,
        y: 25.0,
        width: 1440.0,
        height: 875.0,
    };

    #[test]
    fn single_card_defaults_to_bottom_right_and_toggles_zoom() {
        let mut deck = PipDeckState::new();
        deck.upsert_active_target("win:1".into(), Some(16.0 / 9.0));
        let layout = deck.compute_layout(SCREEN);
        assert_eq!(layout.cards.len(), 1);
        let front = &layout.cards[0];
        let right_edge = layout.panel_frame.x + front.frame_in_panel.x + front.frame_in_panel.width;
        let bottom_edge = layout.panel_frame.y + front.frame_in_panel.y;
        assert!((right_edge - (SCREEN.width - SCREEN_MARGIN)).abs() < 1.0);
        assert!((bottom_edge - (SCREEN.y + SCREEN_MARGIN)).abs() < 1.0);

        deck.on_left_click("win:1");
        assert_eq!(
            deck.mode,
            PipViewMode::Zoomed {
                target_key: "win:1".into()
            }
        );
        let zoomed_layout = deck.compute_layout(SCREEN);
        assert_eq!(zoomed_layout.cards.len(), 1);
        assert!(zoomed_layout.cards[0].frame_in_panel.width >= ZOOM_MIN_WIDTH);

        deck.on_left_click("win:1");
        assert_eq!(deck.mode, PipViewMode::Stacked);
    }

    #[test]
    fn multi_card_stack_expands_zooms_and_drags_together() {
        let mut deck = PipDeckState::new();
        deck.upsert_active_target("win:1".into(), Some(1.6));
        deck.upsert_active_target("win:2".into(), Some(1.6));
        deck.upsert_active_target("win:3".into(), Some(1.6));

        let stacked = deck.compute_layout(SCREEN);
        assert_eq!(stacked.cards.len(), 3);
        // Most recent (win:3) is topmost (last in render order).
        assert_eq!(stacked.cards.last().unwrap().target_key, "win:3");
        // Back cards peek upward above the front card.
        assert!(stacked.cards[0].frame_in_panel.y > stacked.cards[2].frame_in_panel.y);

        // Dragging shifts the shared anchor so all cards move as a single cohesive unit.
        deck.set_anchor_from_panel_origin(400.0, 200.0, stacked.panel_frame.width, SCREEN);
        let moved = deck.compute_layout(SCREEN);
        assert!((moved.panel_frame.x - 400.0).abs() < 1.0);
        assert!((moved.panel_frame.y - 200.0).abs() < 1.0);
        assert_eq!(moved.cards, stacked.cards);

        // Left-click multi-card stack -> Expanded.
        deck.on_left_click("win:3");
        assert_eq!(deck.mode, PipViewMode::Expanded);
        let expanded = deck.compute_layout(SCREEN);
        assert_eq!(expanded.cards.len(), 3);
        // Non-overlapping vertical cards stay inside screen bounds.
        assert!(expanded.panel_frame.y + expanded.panel_frame.height <= SCREEN.y + SCREEN.height);

        // Hit-test middle card and click to zoom it.
        let win1_card = expanded.cards.iter().find(|c| c.target_key == "win:1").unwrap();
        let hit = hit_test_card(
            &expanded,
            win1_card.frame_in_panel.x + 10.0,
            win1_card.frame_in_panel.y + 10.0,
        );
        assert_eq!(hit, Some("win:1"));
        deck.on_left_click("win:1");
        assert_eq!(
            deck.mode,
            PipViewMode::Zoomed {
                target_key: "win:1".into()
            }
        );

        // Right click collapses cleanly back to stacked while preserving dragged anchor.
        deck.on_right_click();
        assert_eq!(deck.mode, PipViewMode::Stacked);
        assert!(deck.anchor.is_some());
    }

    #[test]
    fn clear_active_cards_preserves_dragged_anchor() {
        let mut deck = PipDeckState::new();
        deck.upsert_active_target("win:1".into(), None);
        let initial = deck.compute_layout(SCREEN);
        deck.set_anchor_from_panel_origin(260.0, 140.0, initial.panel_frame.width, SCREEN);
        let saved_anchor = deck.anchor;
        deck.clear_active_cards();
        assert_eq!(deck.anchor, saved_anchor);
        assert_eq!(deck.mode, PipViewMode::Stacked);
    }

    #[test]
    fn bmp_with_pointer_draws_high_contrast_arrow_and_scales_on_zoom() {
        let rgba_small = vec![120u8; 200 * 140 * 4];
        let bmp_small = encode_rgba_to_bmp_with_pointer(
            &rgba_small,
            200,
            140,
            Some(Rect {
                x: 0.4,
                y: 0.4,
                width: 0.1,
                height: 0.1,
            }),
            false,
            false,
        );
        assert_eq!(&bmp_small[..2], b"BM");

        let rgba_zoom = vec![120u8; 640 * 440 * 4];
        let bmp_zoom = encode_rgba_to_bmp_with_pointer(
            &rgba_zoom,
            640,
            440,
            Some(Rect {
                x: 0.4,
                y: 0.4,
                width: 0.1,
                height: 0.1,
            }),
            true,
            true,
        );
        let white_pixels_zoom = bmp_zoom[54..]
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 235 && px[1] > 235 && px[2] > 235)
            .count();
        let dark_pixels_zoom = bmp_zoom[54..]
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] < 60 && px[1] < 40 && px[2] < 30)
            .count();
        let white_pixels_small = bmp_small[54..]
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 235 && px[1] > 235 && px[2] > 235)
            .count();

        assert!(white_pixels_zoom > white_pixels_small);
        assert!(dark_pixels_zoom > 20);
    }
}
