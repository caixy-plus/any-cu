use std::collections::HashMap;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::tree::{UiNode, UiTree};
use crate::types::{Point, Rect, ScreenshotId, SnapshotId, TargetId};

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SnapshotError {
    #[error("stale or unknown snapshot_id: {0}")]
    StaleSnapshot(String),
    #[error("stale or unknown screenshot_id: {0}")]
    StaleScreenshot(String),
    #[error("snapshot/screenshot belongs to a different target: expected {expected}, got {actual}")]
    TargetMismatch { expected: String, actual: String },
    #[error("element ref '{0}' not found in snapshot")]
    RefNotFound(String),
    #[error("point outside the {0}x{1} screenshot")]
    OutsideFrame(u32, u32),
    #[error("transparent popup edge; choose an opaque point")]
    TransparentEdge,
}

#[derive(Debug, Clone)]
pub struct SnapshotRecord {
    pub id: SnapshotId,
    pub target: TargetId,
    pub tree: UiTree,
    pub window_bounds: Option<Rect>,
    /// Compact text can only diff against a snapshot presented in the same units and crop.
    pub display: Option<DisplayGeometry>,
    pub created_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayGeometry {
    pub screen_bounds: Option<Rect>,
    pub image_bounds: Option<Rect>,
    pub include_offscreen: bool,
}

#[derive(Debug, Clone)]
pub struct CapturedRegion {
    pub bounds: Rect,
    pub backend_key: String,
    // Only nonrectangular layers need a mask. One bit per captured pixel.
    coverage: Option<(u32, u32, Vec<u8>)>,
}

impl CapturedRegion {
    pub fn from_rgba(
        bounds: Rect,
        backend_key: String,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Option<Self> {
        let pixels = (width as usize).checked_mul(height as usize)?;
        if pixels == 0 || rgba.len() != pixels.checked_mul(4)? {
            return None;
        }
        let coverage = rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 0).then(|| {
            let mut bits = vec![0; pixels.div_ceil(8)];
            for (i, p) in rgba.as_chunks::<4>().0.iter().enumerate() {
                if p[3] != 0 {
                    bits[i / 8] |= 1 << (i % 8);
                }
            }
            (width, height, bits)
        });
        Some(Self {
            bounds,
            backend_key,
            coverage,
        })
    }

    fn contains_point(&self, pt: Point) -> bool {
        let b = self.bounds;
        pt.x >= b.x && pt.x < b.x + b.width && pt.y >= b.y && pt.y < b.y + b.height
    }

    /// Regions are stored front-to-back in the screen coordinates of this observation.
    pub fn key_at(regions: &[Self], pt: Point) -> Option<&str> {
        regions
            .iter()
            .find(|r| {
                let b = r.bounds;
                if !r.contains_point(pt) {
                    return false;
                }
                r.coverage.as_ref().is_none_or(|(width, height, bits)| {
                    let x = ((pt.x - b.x) / b.width * f64::from(*width)) as usize;
                    let y = ((pt.y - b.y) / b.height * f64::from(*height)) as usize;
                    let i =
                        y.min(*height as usize - 1) * *width as usize + x.min(*width as usize - 1);
                    bits[i / 8] & (1 << (i % 8)) != 0
                })
            })
            .map(|r| r.backend_key.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct ScreenshotRecord {
    pub id: ScreenshotId,
    pub target: TargetId,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
    pub crop: Option<Rect>,
    pub view_bounds: Option<Rect>,
    /// Only the whole window can be compared with live bounds to infer movement.
    pub window_bounds: Option<Rect>,
    pub regions: Vec<CapturedRegion>,
    pub created_at: Instant,
}

impl ScreenshotRecord {
    pub fn checked_point(&self, x: f64, y: f64) -> Result<Point, SnapshotError> {
        if !(0.0..f64::from(self.width)).contains(&x) || !(0.0..f64::from(self.height)).contains(&y)
        {
            return Err(SnapshotError::OutsideFrame(self.width, self.height));
        }
        Ok(self.map_point(x, y))
    }

    /// Input must agree with both the visible pixel and the frontmost window rectangle.
    pub fn ground_pixel(&self, x: f64, y: f64) -> Result<(Point, Option<String>), SnapshotError> {
        let pt = self.checked_point(x, y)?;
        let Some(front) = self.regions.iter().find(|r| r.contains_point(pt)) else {
            return Ok((pt, None));
        };
        let key = CapturedRegion::key_at(std::slice::from_ref(front), pt)
            .ok_or(SnapshotError::TransparentEdge)?;
        Ok((pt, Some(key.to_owned())))
    }

    /// Maps `(x, y)` in this screenshot's pixel space (`0..width`, `0..height`) back to desktop
    /// screen coordinates using `view_bounds`, or passes `(x, y)` through when unbounded.
    pub fn map_point(&self, x: f64, y: f64) -> Point {
        if let Some(vb) = self.view_bounds
            && self.width > 0
            && self.height > 0
            && vb.width > 0.0
            && vb.height > 0.0
            && vb.x.is_finite()
            && vb.y.is_finite()
            && vb.width.is_finite()
            && vb.height.is_finite()
        {
            Point {
                x: vb.x + x * (vb.width / f64::from(self.width)),
                y: vb.y + y * (vb.height / f64::from(self.height)),
            }
        } else {
            Point { x, y }
        }
    }
}

fn is_valid_bounds(r: Rect) -> bool {
    r.x.is_finite()
        && r.y.is_finite()
        && r.width.is_finite()
        && r.height.is_finite()
        && r.width > 0.0
        && r.height > 0.0
}

/// Adjusts a captured `Rect` when a window translated cleanly between snapshot/capture time and
/// action execution time without resizing (e.g. edge-tucked or restored via `AXPosition`).
pub fn rebase_rect_for_window_move(
    rect: Rect,
    snap_bounds: Option<Rect>,
    live_bounds: Option<Rect>,
) -> Rect {
    if let (Some(sb), Some(lb)) = (snap_bounds, live_bounds)
        && is_valid_bounds(sb)
        && is_valid_bounds(lb)
        && (lb.width - sb.width).abs() < 4.0
        && (lb.height - sb.height).abs() < 4.0
    {
        let dx = lb.x - sb.x;
        let dy = lb.y - sb.y;
        return Rect {
            x: rect.x + dx,
            y: rect.y + dy,
            width: rect.width,
            height: rect.height,
        };
    }
    rect
}

/// Adjusts a captured `Point` when a window translated cleanly between snapshot/capture time and
/// action execution time without resizing.
pub fn rebase_point_for_window_move(
    pt: Point,
    snap_bounds: Option<Rect>,
    live_bounds: Option<Rect>,
) -> Point {
    if let (Some(sb), Some(lb)) = (snap_bounds, live_bounds)
        && is_valid_bounds(sb)
        && is_valid_bounds(lb)
        && (lb.width - sb.width).abs() < 4.0
        && (lb.height - sb.height).abs() < 4.0
    {
        Point {
            x: pt.x + (lb.x - sb.x),
            y: pt.y + (lb.y - sb.y),
        }
    } else {
        pt
    }
}

/// Manages grounded snapshot & screenshot IDs with TTL expiration and per-target latest tracking.
pub struct SnapshotStore {
    ttl: Duration,
    next_seq: u64,
    snapshots: HashMap<String, SnapshotRecord>,
    screenshots: HashMap<String, ScreenshotRecord>,
    latest_snapshot_by_target: HashMap<String, String>,
    latest_screenshot_by_target: HashMap<String, String>,
}

impl Default for SnapshotStore {
    fn default() -> Self {
        Self::new(Duration::from_secs(60))
    }
}

impl SnapshotStore {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            next_seq: 1,
            snapshots: HashMap::new(),
            screenshots: HashMap::new(),
            latest_snapshot_by_target: HashMap::new(),
            latest_screenshot_by_target: HashMap::new(),
        }
    }

    pub fn insert_snapshot(&mut self, target: TargetId, tree: UiTree) -> SnapshotId {
        self.insert_snapshot_with_bounds(target, tree, None)
    }

    pub fn insert_snapshot_with_bounds(
        &mut self,
        target: TargetId,
        tree: UiTree,
        window_bounds: Option<Rect>,
    ) -> SnapshotId {
        self.insert_observation(target, tree, window_bounds, None)
    }

    pub fn insert_observation(
        &mut self,
        target: TargetId,
        tree: UiTree,
        window_bounds: Option<Rect>,
        display: Option<DisplayGeometry>,
    ) -> SnapshotId {
        let now = Instant::now();
        self.prune_expired(now);
        let id = SnapshotId(format!("snap_{}", self.next_seq));
        self.next_seq += 1;
        let tkey = target.key();
        self.snapshots.insert(
            id.0.clone(),
            SnapshotRecord {
                id: id.clone(),
                target,
                tree,
                window_bounds,
                display,
                created_at: now,
            },
        );
        self.latest_snapshot_by_target.insert(tkey, id.0.clone());
        id
    }

    pub fn insert_screenshot(
        &mut self,
        target: TargetId,
        width: u32,
        height: u32,
        scale_factor: f64,
        crop: Option<Rect>,
    ) -> ScreenshotId {
        self.insert_screenshot_with_bounds(target, width, height, scale_factor, crop, None)
    }

    pub fn insert_screenshot_with_bounds(
        &mut self,
        target: TargetId,
        width: u32,
        height: u32,
        scale_factor: f64,
        crop: Option<Rect>,
        view_bounds: Option<Rect>,
    ) -> ScreenshotId {
        self.insert_screenshot_with_regions(
            target,
            width,
            height,
            scale_factor,
            crop,
            view_bounds,
            if crop.is_none() { view_bounds } else { None },
            Vec::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_screenshot_with_regions(
        &mut self,
        target: TargetId,
        width: u32,
        height: u32,
        scale_factor: f64,
        crop: Option<Rect>,
        view_bounds: Option<Rect>,
        window_bounds: Option<Rect>,
        regions: Vec<CapturedRegion>,
    ) -> ScreenshotId {
        let now = Instant::now();
        self.prune_expired(now);
        let id = ScreenshotId(format!("img_{}", self.next_seq));
        self.next_seq += 1;
        let tkey = target.key();
        self.screenshots.insert(
            id.0.clone(),
            ScreenshotRecord {
                id: id.clone(),
                target,
                width,
                height,
                scale_factor,
                crop,
                view_bounds,
                window_bounds,
                regions,
                created_at: now,
            },
        );
        self.latest_screenshot_by_target.insert(tkey, id.0.clone());
        id
    }

    pub fn latest_snapshot(&self, target: &TargetId) -> Option<&SnapshotRecord> {
        let key = self.latest_snapshot_by_target.get(&target.key())?;
        let rec = self.snapshots.get(key)?;
        if rec.created_at.elapsed() <= self.ttl {
            Some(rec)
        } else {
            None
        }
    }

    pub fn latest_screenshot(&self, target: &TargetId) -> Option<&ScreenshotRecord> {
        let key = self.latest_screenshot_by_target.get(&target.key())?;
        let rec = self.screenshots.get(key)?;
        if rec.created_at.elapsed() <= self.ttl {
            Some(rec)
        } else {
            None
        }
    }

    pub fn verify_snapshot(
        &self,
        id: &SnapshotId,
        expected_target: &TargetId,
    ) -> Result<&SnapshotRecord, SnapshotError> {
        let rec = self
            .snapshots
            .get(id.as_str())
            .ok_or_else(|| SnapshotError::StaleSnapshot(id.0.clone()))?;
        if rec.created_at.elapsed() > self.ttl {
            return Err(SnapshotError::StaleSnapshot(id.0.clone()));
        }
        if rec.target != *expected_target {
            return Err(SnapshotError::TargetMismatch {
                expected: expected_target.key(),
                actual: rec.target.key(),
            });
        }
        Ok(rec)
    }

    pub fn resolve_ref<'a>(
        &'a self,
        id: &SnapshotId,
        expected_target: &TargetId,
        ref_id: &str,
    ) -> Result<(&'a SnapshotRecord, &'a UiNode), SnapshotError> {
        let rec = self.verify_snapshot(id, expected_target)?;
        let node = rec
            .tree
            .find_by_ref(ref_id)
            .ok_or_else(|| SnapshotError::RefNotFound(ref_id.to_string()))?;
        Ok((rec, node))
    }

    pub fn verify_screenshot(
        &self,
        id: &ScreenshotId,
        expected_target: &TargetId,
    ) -> Result<&ScreenshotRecord, SnapshotError> {
        let rec = self
            .screenshots
            .get(id.as_str())
            .ok_or_else(|| SnapshotError::StaleScreenshot(id.0.clone()))?;
        if rec.created_at.elapsed() > self.ttl {
            return Err(SnapshotError::StaleScreenshot(id.0.clone()));
        }
        if rec.target != *expected_target {
            return Err(SnapshotError::TargetMismatch {
                expected: expected_target.key(),
                actual: rec.target.key(),
            });
        }
        Ok(rec)
    }

    fn prune_expired(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.snapshots
            .retain(|_, v| now.saturating_duration_since(v.created_at) <= ttl);
        self.screenshots
            .retain(|_, v| now.saturating_duration_since(v.created_at) <= ttl);
        self.latest_snapshot_by_target
            .retain(|_, id| self.snapshots.contains_key(id));
        self.latest_screenshot_by_target
            .retain(|_, id| self.screenshots.contains_key(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target_a() -> TargetId {
        TargetId::DesktopWindow {
            app_id: "com.apple.TextEdit".into(),
            pid: 100,
            window_id: 1,
        }
    }

    fn target_b() -> TargetId {
        TargetId::DesktopWindow {
            app_id: "com.apple.Finder".into(),
            pid: 200,
            window_id: 2,
        }
    }

    #[test]
    fn cropped_screenshot_keeps_its_own_visible_popup_pixels() {
        let mut store = SnapshotStore::default();
        let rect = Rect {
            x: 100.0,
            y: 50.0,
            width: 80.0,
            height: 40.0,
        };
        let region =
            CapturedRegion::from_rgba(rect, "popup".into(), 2, 1, &[0, 0, 0, 0, 5, 5, 5, 255])
                .unwrap();
        let id = store.insert_screenshot_with_regions(
            target_a(),
            40,
            20,
            0.5,
            Some(rect),
            Some(rect),
            None,
            vec![region],
        );
        let next = store.insert_screenshot(target_a(), 40, 20, 0.5, None);
        let rec = store.verify_screenshot(&id, &target_a()).unwrap();
        assert_eq!(
            CapturedRegion::key_at(&rec.regions, rec.map_point(0.0, 1.0)),
            None
        );
        assert_eq!(
            CapturedRegion::key_at(&rec.regions, rec.map_point(21.0, 1.0)),
            Some("popup")
        );
        assert_eq!(
            CapturedRegion::key_at(&rec.regions, rec.map_point(40.0, 1.0)),
            None
        );
        assert!(
            store
                .verify_screenshot(&next, &target_a())
                .unwrap()
                .regions
                .is_empty()
        );
    }

    #[test]
    fn rejects_expired_and_mismatched_snapshots() {
        let mut store = SnapshotStore::new(Duration::from_millis(20));
        let tree = UiTree {
            title: "Doc".into(),
            url: None,
            roots: vec![],
        };
        let snap = store.insert_snapshot(target_a(), tree);
        assert!(store.verify_snapshot(&snap, &target_a()).is_ok());
        assert!(matches!(
            store.verify_snapshot(&snap, &target_b()),
            Err(SnapshotError::TargetMismatch { .. })
        ));
        std::thread::sleep(Duration::from_millis(30));
        assert!(matches!(
            store.verify_snapshot(&snap, &target_a()),
            Err(SnapshotError::StaleSnapshot(_))
        ));
    }

    #[test]
    fn screenshot_map_point_handles_scaled_cropped_and_unbounded_frames() {
        let mut store = SnapshotStore::new(Duration::from_secs(30));

        // 1) Scaled fast_jpeg full-window frame (1280x754 covering (0, 34, 1512x891)).
        let scaled_id = store.insert_screenshot_with_bounds(
            target_a(),
            1280,
            754,
            1280.0 / 1512.0,
            None,
            Some(Rect {
                x: 0.0,
                y: 34.0,
                width: 1512.0,
                height: 891.0,
            }),
        );
        let scaled_rec = store.verify_screenshot(&scaled_id, &target_a()).unwrap();
        let mapped_scaled = scaled_rec.map_point(640.0, 377.0);
        assert!((mapped_scaled.x - 756.0).abs() < 0.01);
        assert!((mapped_scaled.y - (34.0 + 445.5)).abs() < 0.01);

        // 2) Cropped Retina 2x frame (1200x1582 covering (100, 134, 600x791)).
        let cropped_id = store.insert_screenshot_with_bounds(
            target_a(),
            1200,
            1582,
            2.0,
            Some(Rect {
                x: 100.0,
                y: 100.0,
                width: 600.0,
                height: 791.0,
            }),
            Some(Rect {
                x: 100.0,
                y: 134.0,
                width: 600.0,
                height: 791.0,
            }),
        );
        let cropped_rec = store.verify_screenshot(&cropped_id, &target_a()).unwrap();
        let mapped_cropped = cropped_rec.map_point(300.0, 400.0);
        assert!((mapped_cropped.x - 250.0).abs() < 0.01);
        assert!((mapped_cropped.y - 334.0).abs() < 0.01);

        // 3) Unbounded screenshot (e.g. BrowserTab): coordinates pass through unchanged.
        let unbounded_id = store.insert_screenshot(target_b(), 1280, 800, 1.0, None);
        let unbounded_rec = store.verify_screenshot(&unbounded_id, &target_b()).unwrap();
        let mapped_unbounded = unbounded_rec.map_point(412.5, 290.0);
        assert_eq!(
            mapped_unbounded,
            Point {
                x: 412.5,
                y: 290.0
            }
        );
    }

    #[test]
    fn rebase_helpers_shift_translated_windows_and_skip_resized_or_unbounded() {
        let snap_b = Some(Rect { x: 100.0, y: 120.0, width: 800.0, height: 600.0 });
        let moved_b = Some(Rect { x: 1510.0, y: 980.0, width: 800.0, height: 600.0 });
        let r = Rect { x: 200.0, y: 300.0, width: 80.0, height: 32.0 };
        let shifted = rebase_rect_for_window_move(r, snap_b, moved_b);
        assert_eq!(shifted, Rect { x: 1610.0, y: 1160.0, width: 80.0, height: 32.0 });

        let pt = rebase_point_for_window_move(Point { x: 240.0, y: 316.0 }, snap_b, moved_b);
        assert_eq!(pt, Point { x: 1650.0, y: 1176.0 });

        let resized_b = Some(Rect { x: 1510.0, y: 980.0, width: 920.0, height: 600.0 });
        assert_eq!(rebase_rect_for_window_move(r, snap_b, resized_b), r);
        assert_eq!(rebase_rect_for_window_move(r, None, moved_b), r);
        let zero_b = Some(Rect { x: 0.0, y: 0.0, width: 0.0, height: 0.0 });
        assert_eq!(rebase_rect_for_window_move(r, zero_b, moved_b), r);
    }

    #[test]
    fn prune_expired_cleans_latest_target_maps_and_map_point_rejects_zero_view_bounds() {
        let mut store = SnapshotStore::new(Duration::from_millis(20));
        let target = target_a();
        let _ = store.insert_snapshot(
            target.clone(),
            crate::tree::UiTree {
                title: "t".into(),
                url: None,
                roots: vec![],
            },
        );
        let _ = store.insert_screenshot(target.clone(), 100, 100, 1.0, None);
        std::thread::sleep(Duration::from_millis(35));
        store.prune_expired(Instant::now());
        assert!(store.latest_snapshot_by_target.is_empty());
        assert!(store.latest_screenshot_by_target.is_empty());

        let rec = ScreenshotRecord {
            id: ScreenshotId("shot_zero".into()),
            target,
            width: 100,
            height: 100,
            scale_factor: 1.0,
            crop: None,
            view_bounds: Some(Rect { x: 10.0, y: 20.0, width: 0.0, height: 100.0 }),
            window_bounds: None,
            regions: vec![],
            created_at: Instant::now(),
        };
        assert_eq!(rec.map_point(40.0, 50.0), Point { x: 40.0, y: 50.0 });
    }
}
