use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    Accessibility,
    ScreenRecording,
    ChromeRemoteDebugging,
}

impl PermissionKind {
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Accessibility => "辅助功能 (Accessibility)",
            Self::ScreenRecording => "录屏与系统录音 (Screen Recording)",
            Self::ChromeRemoteDebugging => "Chrome 原生调试连接",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionStatus {
    pub kind: PermissionKind,
    pub granted: bool,
    pub detail: String,
    pub settings_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SystemPermissionsReport {
    pub items: Vec<PermissionStatus>,
}

impl SystemPermissionsReport {
    pub fn is_granted(&self, kind: PermissionKind) -> bool {
        self.items
            .iter()
            .find(|i| i.kind == kind)
            .is_some_and(|i| i.granted)
    }

    pub fn missing_desktop_permissions(&self) -> Vec<PermissionKind> {
        self.items
            .iter()
            .filter(|i| {
                !i.granted
                    && matches!(
                        i.kind,
                        PermissionKind::Accessibility | PermissionKind::ScreenRecording
                    )
            })
            .map(|i| i.kind)
            .collect()
    }

    pub fn has_inherited_desktop_permissions(&self) -> bool {
        self.items.iter().any(|i| {
            i.granted
                && i.inherited_from.is_some()
                && matches!(
                    i.kind,
                    PermissionKind::Accessibility | PermissionKind::ScreenRecording
                )
        })
    }
}

/// Actions emitted by `PermissionHandoffFlow` (modeled on `klip`'s `ScreenshotPermissionFlow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionHandoffAction {
    Proceed,
    RequestSystemPermission,
    OfferSettings,
}

/// Default maximum duration to keep polling System Settings during a permission handoff.
pub const DEFAULT_HANDOFF_TIMEOUT: Duration = Duration::from_secs(120);

/// Routes a permission-gated operation through either the native system prompt
/// or the floating drag-to-grant settings guide when System Settings is active.
#[derive(Debug, Default)]
pub struct PermissionHandoffFlow {
    pub is_waiting_for_settings: bool,
    pub target_kind: Option<PermissionKind>,
    waiting_since: Option<Instant>,
}

impl PermissionHandoffFlow {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_check(
        &mut self,
        kind: PermissionKind,
        is_authorized: bool,
        has_requested_before: bool,
    ) -> PermissionHandoffAction {
        self.cancel_handoff();
        if is_authorized {
            return PermissionHandoffAction::Proceed;
        }
        if has_requested_before {
            return PermissionHandoffAction::OfferSettings;
        }
        self.wait_for_settings(kind);
        PermissionHandoffAction::RequestSystemPermission
    }

    pub fn wait_for_settings(&mut self, kind: PermissionKind) {
        self.is_waiting_for_settings = true;
        self.target_kind = Some(kind);
        self.waiting_since = Some(Instant::now());
    }

    /// Cancels a stalled handoff wait once `max_wait` has elapsed so background polling stops.
    pub fn cancel_if_expired(&mut self, max_wait: Duration) -> bool {
        if self.is_waiting_for_settings
            && self
                .waiting_since
                .is_some_and(|t| t.elapsed() >= max_wait)
        {
            self.cancel_handoff();
            return true;
        }
        false
    }

    pub fn should_show_guide(
        &mut self,
        is_system_settings_active: bool,
        is_authorized: bool,
    ) -> Option<PermissionKind> {
        if self.cancel_if_expired(DEFAULT_HANDOFF_TIMEOUT) {
            return None;
        }
        if !self.is_waiting_for_settings || !is_system_settings_active {
            return None;
        }
        let kind = self.target_kind;
        self.cancel_handoff();
        if is_authorized { None } else { kind }
    }

    pub fn cancel_handoff(&mut self) {
        self.is_waiting_for_settings = false;
        self.target_kind = None;
        self.waiting_since = None;
    }
}

/// Cooldown-deduplicated tracker for on-demand permission alerts triggered by MCP calls.
pub struct PermissionReminderTracker {
    cooldown: Duration,
    last_notified: HashMap<PermissionKind, Instant>,
}

impl Default for PermissionReminderTracker {
    fn default() -> Self {
        Self::new(Duration::from_secs(30))
    }
}

impl PermissionReminderTracker {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_notified: HashMap::new(),
        }
    }

    pub fn should_notify(&mut self, kind: PermissionKind) -> bool {
        self.should_notify_at(kind, Instant::now())
    }

    fn should_notify_at(&mut self, kind: PermissionKind, now: Instant) -> bool {
        if let Some(prev) = self.last_notified.get(&kind)
            && now.saturating_duration_since(*prev) < self.cooldown
        {
            return false;
        }
        self.last_notified.insert(kind, now);
        true
    }

    pub fn clear(&mut self, kind: PermissionKind) {
        self.last_notified.remove(&kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_flow_matches_klip_semantics() {
        let mut flow = PermissionHandoffFlow::new();
        assert_eq!(
            flow.begin_check(PermissionKind::ScreenRecording, true, false),
            PermissionHandoffAction::Proceed
        );
        assert!(!flow.is_waiting_for_settings);

        assert_eq!(
            flow.begin_check(PermissionKind::ScreenRecording, false, false),
            PermissionHandoffAction::RequestSystemPermission
        );
        assert!(flow.is_waiting_for_settings);
        assert_eq!(flow.should_show_guide(false, false), None);
        assert!(flow.is_waiting_for_settings);
        assert_eq!(
            flow.should_show_guide(true, false),
            Some(PermissionKind::ScreenRecording)
        );
        assert!(!flow.is_waiting_for_settings);

        assert_eq!(
            flow.begin_check(PermissionKind::Accessibility, false, true),
            PermissionHandoffAction::OfferSettings
        );
    }

    #[test]
    fn reminder_tracker_deduplicates_within_cooldown() {
        let cooldown = Duration::from_millis(50);
        let mut tracker = PermissionReminderTracker::new(cooldown);
        let start = Instant::now();
        let deadline = start + cooldown;
        let kind = PermissionKind::Accessibility;
        assert!(tracker.should_notify_at(kind, start));
        assert!(!tracker.should_notify_at(kind, start));
        assert!(tracker.should_notify_at(PermissionKind::ScreenRecording, start));
        assert!(!tracker.should_notify_at(kind, deadline - Duration::from_nanos(1)));
        assert!(tracker.should_notify_at(kind, deadline));
        assert!(!tracker.should_notify_at(kind, deadline));
    }

    #[test]
    fn handoff_flow_cancels_when_expired() {
        let mut flow = PermissionHandoffFlow::new();
        flow.wait_for_settings(PermissionKind::Accessibility);
        assert!(!flow.cancel_if_expired(Duration::from_secs(60)));
        assert!(flow.is_waiting_for_settings);
        assert!(flow.cancel_if_expired(Duration::ZERO));
        assert!(!flow.is_waiting_for_settings);
        assert_eq!(flow.target_kind, None);
    }
}
