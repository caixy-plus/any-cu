use std::collections::{HashMap, VecDeque};

use crate::types::Rect;
use crate::vision_hash::hamming_distance_64;

const DEFAULT_MAX_ENTRIES: usize = 256;
pub const MAX_PATCH_HAMMING_DISTANCE: u32 = 6;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AnchorKey {
    pub app_id: String,
    pub width_bucket: u32,
    pub height_bucket: u32,
    pub normalized_query: String,
}

impl AnchorKey {
    pub fn from_query(app_id: &str, window_bounds: Rect, raw_query: &str) -> Self {
        let wb = ((window_bounds.width.max(0.0) as u32) / 32) * 32;
        let hb = ((window_bounds.height.max(0.0) as u32) / 32) * 32;
        Self {
            app_id: app_id.trim().to_ascii_lowercase(),
            width_bucket: wb,
            height_bucket: hb,
            normalized_query: raw_query.trim().to_ascii_lowercase(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CachedAnchor {
    pub rel_x: f64,
    pub rel_y: f64,
    pub rel_w: f64,
    pub rel_h: f64,
    pub patch_hash_8x8: Option<u64>,
    pub backend_key: Option<String>,
    pub hits: u32,
}

impl CachedAnchor {
    pub fn to_screen_rect(&self, window_bounds: Rect) -> Rect {
        Rect {
            x: window_bounds.x + self.rel_x * window_bounds.width,
            y: window_bounds.y + self.rel_y * window_bounds.height,
            width: (self.rel_w * window_bounds.width).max(4.0),
            height: (self.rel_h * window_bounds.height).max(4.0),
        }
    }

    pub fn center_norm(&self) -> (f64, f64) {
        (
            (self.rel_x + self.rel_w * 0.5).clamp(0.0, 1.0),
            (self.rel_y + self.rel_h * 0.5).clamp(0.0, 1.0),
        )
    }
}

/// L0 layout anchor hot LRU cache (up to 256 entries) with 8x8 local patch fingerprint verification.
pub struct AnchorCache {
    max_entries: usize,
    entries: HashMap<AnchorKey, CachedAnchor>,
    lru: VecDeque<AnchorKey>,
}

impl Default for AnchorCache {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ENTRIES)
    }
}

impl AnchorCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(8),
            entries: HashMap::new(),
            lru: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn record(
        &mut self,
        app_id: &str,
        window_bounds: Rect,
        normalized_query: &str,
        target_screen_rect: Rect,
        patch_hash_8x8: Option<u64>,
        backend_key: Option<String>,
    ) {
        if !(window_bounds.width > 1.0
            && window_bounds.height > 1.0
            && window_bounds.x.is_finite()
            && window_bounds.y.is_finite()
            && window_bounds.width.is_finite()
            && window_bounds.height.is_finite()
            && target_screen_rect.x.is_finite()
            && target_screen_rect.y.is_finite()
            && target_screen_rect.width.is_finite()
            && target_screen_rect.height.is_finite())
        {
            return;
        }
        let key = AnchorKey::from_query(app_id, window_bounds, normalized_query);
        let rel_x = ((target_screen_rect.x - window_bounds.x) / window_bounds.width).clamp(0.0, 1.0);
        let rel_y = ((target_screen_rect.y - window_bounds.y) / window_bounds.height).clamp(0.0, 1.0);
        let rel_w = (target_screen_rect.width / window_bounds.width).clamp(0.002, 1.0);
        let rel_h = (target_screen_rect.height / window_bounds.height).clamp(0.002, 1.0);

        self.lru.retain(|k| k != &key);
        self.lru.push_back(key.clone());
        self.entries.insert(
            key,
            CachedAnchor {
                rel_x,
                rel_y,
                rel_w,
                rel_h,
                patch_hash_8x8,
                backend_key,
                hits: 1,
            },
        );

        while self.entries.len() > self.max_entries {
            if let Some(oldest) = self.lru.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    /// Looks up a cached anchor without verifying visual patch (still useful to peek `center_norm`).
    pub fn peek(
        &self,
        app_id: &str,
        window_bounds: Rect,
        normalized_query: &str,
    ) -> Option<&CachedAnchor> {
        let key = AnchorKey::from_query(app_id, window_bounds, normalized_query);
        self.entries.get(&key)
    }

    /// Resolves a cached anchor in 1-2ms; requires a verified visual patch match
    /// (`<= MAX_PATCH_HAMMING_DISTANCE`) and fails closed when visual verification is unavailable.
    pub fn resolve_verified(
        &mut self,
        app_id: &str,
        window_bounds: Rect,
        normalized_query: &str,
        live_patch_hash: Option<u64>,
    ) -> Option<(Rect, Option<String>)> {
        let key = AnchorKey::from_query(app_id, window_bounds, normalized_query);
        let valid = {
            let entry = self.entries.get(&key)?;
            match (entry.patch_hash_8x8, live_patch_hash) {
                (Some(expected), Some(actual)) => {
                    hamming_distance_64(expected, actual) <= MAX_PATCH_HAMMING_DISTANCE
                }
                (Some(_), None) | (None, _) => false,
            }
        };

        if !valid {
            self.entries.remove(&key);
            self.lru.retain(|k| k != &key);
            return None;
        }

        self.lru.retain(|k| k != &key);
        self.lru.push_back(key.clone());
        let entry = self.entries.get_mut(&key)?;
        entry.hits = entry.hits.saturating_add(1);
        Some((entry.to_screen_rect(window_bounds), entry.backend_key.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_cache_hits_when_patch_matches_and_invalidates_on_visual_shift() {
        let mut cache = AnchorCache::new(64);
        let win = Rect {
            x: 100.0,
            y: 50.0,
            width: 1000.0,
            height: 700.0,
        };
        let target = Rect {
            x: 220.0,
            y: 190.0,
            width: 120.0,
            height: 40.0,
        };
        let fp = 0xAA55_1234_5678_9ABCu64;

        cache.record(
            "com.tencent.xinWeChat",
            win,
            "name=文件传输助手",
            target,
            Some(fp),
            Some("ocr".into()),
        );

        // Hit when patch fingerprint matches within Hamming distance <= 6 (e.g. 2 bits noise).
        let noisy_fp = fp ^ 0b101;
        let hit = cache
            .resolve_verified(
                "com.tencent.xinWeChat",
                win,
                "name=文件传输助手",
                Some(noisy_fp),
            )
            .expect("anchor cache should hit on matching patch");
        assert!((hit.0.x - target.x).abs() < 1e-4);
        assert!((hit.0.y - target.y).abs() < 1e-4);
        assert_eq!(hit.1.as_deref(), Some("ocr"));

        // Auto-invalidates when patch visuals diverge significantly (e.g. 16 bits flipped).
        let shifted_fp = fp ^ 0xFFFF;
        assert!(
            cache
                .resolve_verified(
                    "com.tencent.xinWeChat",
                    win,
                    "name=文件传输助手",
                    Some(shifted_fp),
                )
                .is_none()
        );
        assert!(cache.is_empty());

        // Missing live patch hash must fail closed (never blind-hit).
        cache.record(
            "com.tencent.xinWeChat",
            win,
            "name=文件传输助手",
            target,
            Some(fp),
            Some("ocr".into()),
        );
        assert!(
            cache
                .resolve_verified("com.tencent.xinWeChat", win, "name=文件传输助手", None)
                .is_none()
        );
        // NaN window bounds must be rejected by record().
        let nan_win = Rect {
            x: 0.0,
            y: 0.0,
            width: f64::NAN,
            height: 700.0,
        };
        cache.record("com.tencent.xinWeChat", nan_win, "name=bad", target, Some(fp), None);
        assert!(cache.peek("com.tencent.xinWeChat", nan_win, "name=bad").is_none());
    }
}
