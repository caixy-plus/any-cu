use std::collections::HashMap;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::tree::{UiNode, UiTree};
use crate::types::{Rect, ScreenshotId, SnapshotId, TargetId};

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
}

#[derive(Debug, Clone)]
pub struct SnapshotRecord {
    pub id: SnapshotId,
    pub target: TargetId,
    pub tree: UiTree,
    pub created_at: Instant,
}

#[derive(Debug, Clone)]
pub struct ScreenshotRecord {
    pub id: ScreenshotId,
    pub target: TargetId,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
    pub crop: Option<Rect>,
    pub created_at: Instant,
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
}
