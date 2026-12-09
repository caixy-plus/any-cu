use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anycu_core::{
    ChannelKind, HudStateKind, PermissionHandoffFlow, PermissionKind, Rect, TargetId,
};
use serde::Serialize;

pub const HUD_WIDTH: f64 = 360.0;
pub const HUD_COLLAPSED_HEIGHT: f64 = 44.0;
pub const HUD_EXPANDED_HEIGHT: f64 = 324.0;
pub const AUTO_HIDE_DELAY: Duration = Duration::from_secs(if cfg!(target_os = "macos") { 6 } else { 4 });

/// Pure state machine governing work-only auto-show / auto-hide for the HUD capsule.
/// When idle at startup or after work finishes, the capsule remains hidden (0 FPS, zero desktop clutter).
#[derive(Debug)]
pub struct CapsuleVisibilityPolicy {
    pub visible: bool,
    pub pinned_visible: bool,
    pub expanded: bool,
    pub permission_alert: bool,
    pub last_activity_at: Option<Instant>,
    pub auto_hide_after: Duration,
}

impl Default for CapsuleVisibilityPolicy {
    fn default() -> Self {
        Self::new(AUTO_HIDE_DELAY)
    }
}

impl CapsuleVisibilityPolicy {
    pub fn new(auto_hide_after: Duration) -> Self {
        Self {
            visible: false,
            pinned_visible: false,
            expanded: false,
            permission_alert: false,
            last_activity_at: None,
            auto_hide_after,
        }
    }

    /// Marks active agent/user work; returns `true` if the capsule transitioned from hidden to visible.
    pub fn on_work_activity(&mut self, now: Instant) -> bool {
        let was_visible = self.visible;
        self.visible = true;
        self.last_activity_at = Some(now);
        !was_visible
    }

    /// Refreshes the idle timer when a task reports completion / idle state.
    pub fn on_idle_status(&mut self, now: Instant) {
        if self.visible {
            self.last_activity_at = Some(now);
        }
    }

    /// Updates permission alert state; active missing-permission alerts keep the capsule visible.
    /// Returns `true` if the capsule transitioned from hidden to visible.
    pub fn set_permission_alert(&mut self, active: bool, now: Instant) -> bool {
        let was_visible = self.visible;
        self.permission_alert = active;
        if active {
            self.visible = true;
            self.last_activity_at = Some(now);
        } else if self.visible {
            self.last_activity_at = Some(now);
        }
        !was_visible && self.visible
    }

    /// Updates expanded preview state; returns `true` if the capsule became newly visible.
    pub fn set_expanded(&mut self, expanded: bool, now: Instant) -> bool {
        let was_visible = self.visible;
        self.expanded = expanded;
        if expanded {
            self.visible = true;
        }
        self.last_activity_at = Some(now);
        !was_visible && self.visible
    }

    /// Toggles user-pinned tray visibility; returns `(new_pinned_visible, new_visible)`.
    pub fn toggle_pinned(&mut self, now: Instant) -> (bool, bool) {
        if !self.pinned_visible {
            self.pinned_visible = true;
            self.visible = true;
            self.last_activity_at = Some(now);
        } else {
            self.pinned_visible = false;
            if !self.expanded && !self.permission_alert {
                self.visible = false;
            } else {
                self.last_activity_at = Some(now);
            }
        }
        (self.pinned_visible, self.visible)
    }

    pub fn should_auto_hide(&self, now: Instant) -> bool {
        self.visible
            && !self.pinned_visible
            && !self.expanded
            && !self.permission_alert
            && self
                .last_activity_at
                .is_some_and(|t| now.saturating_duration_since(t) >= self.auto_hide_after)
    }

    pub fn mark_hidden(&mut self) {
        self.visible = false;
        self.expanded = false;
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentActionRow {
    pub channel: Option<ChannelKind>,
    pub summary: String,
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HudSnapshot {
    pub state: HudStateKind,
    pub paused: bool,
    pub expanded: bool,
    pub target_label: Option<String>,
    pub active_channel: Option<ChannelKind>,
    pub summary: String,
    pub elapsed_ms: Option<u64>,
    pub missing_permission: Option<PermissionKind>,
    pub highlight_norm: Option<Rect>,
    pub recent_rows: Vec<RecentActionRow>,
}

pub struct HudRuntimeState {
    pub visibility: CapsuleVisibilityPolicy,
    pub paused: bool,
    pub state: HudStateKind,
    pub target_label: Option<String>,
    pub active_target: Option<TargetId>,
    pub active_channel: Option<ChannelKind>,
    pub summary: String,
    pub elapsed_ms: Option<u64>,
    pub missing_permission: Option<PermissionKind>,
    pub highlight_norm: Option<Rect>,
    pub recent_rows: VecDeque<RecentActionRow>,
    pub handoff_flow: PermissionHandoffFlow,
    pub has_requested_ax: bool,
    pub has_requested_screen: bool,
}

impl HudRuntimeState {
    pub fn new(paused: bool) -> Self {
        Self {
            visibility: CapsuleVisibilityPolicy::default(),
            paused,
            state: if paused {
                HudStateKind::Paused
            } else {
                HudStateKind::Idle
            },
            target_label: None,
            active_target: None,
            active_channel: None,
            summary: if paused {
                "已暂停".into()
            } else {
                "空闲待命中 · 零抢占".into()
            },
            elapsed_ms: None,
            missing_permission: None,
            highlight_norm: None,
            recent_rows: VecDeque::with_capacity(12),
            handoff_flow: PermissionHandoffFlow::new(),
            has_requested_ax: false,
            has_requested_screen: false,
        }
    }

    pub fn snapshot(&self) -> HudSnapshot {
        HudSnapshot {
            state: self.state,
            paused: self.paused,
            expanded: self.visibility.expanded,
            target_label: self.target_label.clone(),
            active_channel: self.active_channel,
            summary: self.summary.clone(),
            elapsed_ms: self.elapsed_ms,
            missing_permission: self.missing_permission,
            highlight_norm: self.highlight_norm,
            recent_rows: self.recent_rows.iter().cloned().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capsule_visibility_starts_hidden_and_auto_hides_after_idle() {
        let t0 = Instant::now();
        let mut policy = CapsuleVisibilityPolicy::new(Duration::from_secs(4));
        assert!(!policy.visible);
        assert!(!policy.should_auto_hide(t0));

        // Work activity shows capsule
        assert!(policy.on_work_activity(t0));
        assert!(policy.visible);
        assert!(!policy.on_work_activity(t0 + Duration::from_secs(1)));

        // Still within 4s window
        assert!(!policy.should_auto_hide(t0 + Duration::from_secs(3)));

        // Past 4s idle window -> auto-hide
        assert!(policy.should_auto_hide(t0 + Duration::from_secs(5)));
        policy.mark_hidden();
        assert!(!policy.visible);
    }

    #[test]
    fn capsule_stays_visible_while_expanded_alerted_or_pinned() {
        let t0 = Instant::now();
        let mut policy = CapsuleVisibilityPolicy::new(Duration::from_secs(4));

        // Expanded preview keeps capsule visible past idle threshold
        assert!(policy.set_expanded(true, t0));
        assert!(policy.visible);
        assert!(!policy.should_auto_hide(t0 + Duration::from_secs(10)));

        // Collapsing resumes countdown from collapse time
        let t_collapse = t0 + Duration::from_secs(10);
        policy.set_expanded(false, t_collapse);
        assert!(!policy.should_auto_hide(t_collapse + Duration::from_secs(2)));
        assert!(policy.should_auto_hide(t_collapse + Duration::from_secs(4)));
        policy.mark_hidden();

        // Permission alert keeps capsule visible until cleared
        assert!(policy.set_permission_alert(true, t_collapse + Duration::from_secs(5)));
        assert!(!policy.should_auto_hide(t_collapse + Duration::from_secs(20)));
        policy.set_permission_alert(false, t_collapse + Duration::from_secs(21));
        assert!(policy.should_auto_hide(t_collapse + Duration::from_secs(25)));

        // Pinned mode keeps capsule visible until unpinned
        policy.mark_hidden();
        assert_eq!(
            policy.toggle_pinned(t_collapse + Duration::from_secs(30)),
            (true, true)
        );
        assert!(!policy.should_auto_hide(t_collapse + Duration::from_secs(60)));
        assert_eq!(
            policy.toggle_pinned(t_collapse + Duration::from_secs(61)),
            (false, false)
        );
    }
}
