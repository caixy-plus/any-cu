use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::protocol::ActionRequest;
use crate::types::TargetId;

/// Non-overridable safety redline bundle/process identifiers (Codex-grade boundaries).
/// Neither `policy.json` nor `set_app_rule` may bypass these targets.
pub const HARD_DENIED_APP_IDS: &[&str] = &[
    "com.anycu.app",
    "anycu",
    "com.apple.SecurityAgent",
    "com.apple.universalaccessAuthWarn",
    "com.apple.UserNotificationCenter",
    "com.apple.coreservices.uiagent",
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.apple.keychainaccess",
    "com.bitwarden.desktop",
    "consent.exe",
    "CredentialUIBroker.exe",
];

const DEFAULT_ASK_APP_IDS: &[&str] = &["com.apple.Terminal", "com.googlecode.iterm2"];

pub fn is_hard_denied_app(app_id: &str) -> bool {
    let trimmed = app_id.trim();
    HARD_DENIED_APP_IDS
        .iter()
        .any(|id| id.eq_ignore_ascii_case(trimmed))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRule {
    AlwaysAllow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    PromptUser { reason: String },
    Deny { reason: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppPolicyConfig {
    #[serde(default)]
    pub default_rule: Option<PermissionRule>,
    #[serde(default)]
    pub apps: HashMap<String, PermissionRule>,
}

/// Manages per-application execution permissions and sensitive-action checks.
#[derive(Debug, Clone)]
pub struct AppPolicyStore {
    config_path: Option<PathBuf>,
    config: AppPolicyConfig,
}

impl Default for AppPolicyStore {
    fn default() -> Self {
        Self::in_memory(PermissionRule::AlwaysAllow)
    }
}

impl AppPolicyStore {
    pub fn in_memory(default_rule: PermissionRule) -> Self {
        Self {
            config_path: None,
            config: AppPolicyConfig {
                default_rule: Some(default_rule),
                apps: HashMap::new(),
            },
        }
    }

    pub fn load_default() -> Self {
        let path = dirs::config_dir().map(|d| d.join("anycu").join("policy.json"));
        let config = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<AppPolicyConfig>(&raw).ok())
            .unwrap_or(AppPolicyConfig {
                default_rule: Some(PermissionRule::AlwaysAllow),
                apps: HashMap::new(),
            });
        Self {
            config_path: path,
            config,
        }
    }

    pub fn set_app_rule(&mut self, app_id: impl Into<String>, rule: PermissionRule) {
        self.config.apps.insert(app_id.into(), rule);
        if let Some(path) = &self.config_path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string_pretty(&self.config) {
                let _ = std::fs::write(path, json);
            }
        }
    }

    pub fn rule_for(&self, app_id: &str) -> PermissionRule {
        if is_hard_denied_app(app_id) {
            return PermissionRule::Deny;
        }
        if let Some(explicit) = self.config.apps.get(app_id).copied() {
            return explicit;
        }
        if DEFAULT_ASK_APP_IDS
            .iter()
            .any(|id| id.eq_ignore_ascii_case(app_id))
        {
            return PermissionRule::Ask;
        }
        self.config
            .default_rule
            .unwrap_or(PermissionRule::AlwaysAllow)
    }

    pub fn evaluate(&self, req: &ActionRequest) -> PolicyDecision {
        let target = match req {
            ActionRequest::Click { target, .. }
            | ActionRequest::TypeText { target, .. }
            | ActionRequest::SetValue { target, .. }
            | ActionRequest::Paste { target, .. }
            | ActionRequest::PressKey { target, .. }
            | ActionRequest::Scroll { target, .. }
            | ActionRequest::Select { target, .. }
            | ActionRequest::Drag { target, .. }
            | ActionRequest::BrowserEval { target, .. } => Some(target),
            ActionRequest::BrowserTab { .. } | ActionRequest::Workspace { .. } => None,
        };

        if let Some(TargetId::DesktopWindow { pid, .. }) = target
            && *pid == std::process::id()
        {
            return PolicyDecision::Deny {
                reason: "Self-automation of the active anyCu process is hard-denied".into(),
            };
        }

        let app_id = match req {
            ActionRequest::Click { target, .. }
            | ActionRequest::TypeText { target, .. }
            | ActionRequest::SetValue { target, .. }
            | ActionRequest::Paste { target, .. }
            | ActionRequest::PressKey { target, .. }
            | ActionRequest::Scroll { target, .. }
            | ActionRequest::Select { target, .. }
            | ActionRequest::Drag { target, .. }
            | ActionRequest::BrowserEval { target, .. } => target.app_identifier(),
            ActionRequest::BrowserTab { .. } => "browser",
            ActionRequest::Workspace { .. } => "workspace",
        };

        if is_hard_denied_app(app_id) {
            return PolicyDecision::Deny {
                reason: format!("Application '{app_id}' is hard-denied by safety policy"),
            };
        }

        match self.rule_for(app_id) {
            PermissionRule::AlwaysAllow => PolicyDecision::Allow,
            PermissionRule::Ask => PolicyDecision::PromptUser {
                reason: format!("Application '{app_id}' requires approval before automation"),
            },
            PermissionRule::Deny => PolicyDecision::Deny {
                reason: format!("Application '{app_id}' is blocked by user policy"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{SnapshotId, TargetId};

    #[test]
    fn policy_enforces_per_app_rules() {
        let mut store = AppPolicyStore::in_memory(PermissionRule::AlwaysAllow);
        store.set_app_rule("com.1password.1password", PermissionRule::Deny);
        store.set_app_rule("com.apple.Terminal", PermissionRule::Ask);

        let deny_req = ActionRequest::PressKey {
            target: TargetId::DesktopWindow {
                app_id: "com.1password.1password".into(),
                pid: 10,
                window_id: 1,
            },
            keys: "cmd+v".into(),
        };
        assert!(matches!(store.evaluate(&deny_req), PolicyDecision::Deny { .. }));

        let ask_req = ActionRequest::SetValue {
            target: TargetId::DesktopWindow {
                app_id: "com.apple.Terminal".into(),
                pid: 11,
                window_id: 2,
            },
            locator: crate::protocol::TargetLocator::Ref {
                ref_id: "e1".into(),
                snapshot_id: SnapshotId("snap_1".into()),
            },
            value: "ls".into(),
            autosubmit: false,
        };
        assert!(matches!(
            store.evaluate(&ask_req),
            PolicyDecision::PromptUser { .. }
        ));
    }

    #[test]
    fn hard_denied_system_and_self_targets_cannot_be_overridden() {
        let mut store = AppPolicyStore::in_memory(PermissionRule::AlwaysAllow);
        // Attempt to override non-overridable redlines.
        for redline in [
            "com.apple.SecurityAgent",
            "com.1password.1password",
            "com.anycu.app",
            "anycu",
            "com.apple.keychainaccess",
        ] {
            store.set_app_rule(redline, PermissionRule::AlwaysAllow);
            let req = ActionRequest::PressKey {
                target: TargetId::DesktopWindow {
                    app_id: redline.into(),
                    pid: 99999,
                    window_id: 1,
                },
                keys: "return".into(),
            };
            assert!(
                matches!(store.evaluate(&req), PolicyDecision::Deny { .. }),
                "redline target {redline} must stay hard-denied"
            );
        }

        // Self-PID must always be hard-denied even under an unrelated bundle identifier.
        let self_pid_req = ActionRequest::PressKey {
            target: TargetId::DesktopWindow {
                app_id: "com.example.NormalApp".into(),
                pid: std::process::id(),
                window_id: 1,
            },
            keys: "space".into(),
        };
        assert!(matches!(
            store.evaluate(&self_pid_req),
            PolicyDecision::Deny { .. }
        ));

        // Terminal & iTerm2 default to Ask, but can be explicitly allowed by the user.
        let term_req = ActionRequest::PressKey {
            target: TargetId::DesktopWindow {
                app_id: "com.apple.Terminal".into(),
                pid: 88888,
                window_id: 2,
            },
            keys: "return".into(),
        };
        assert!(matches!(
            store.evaluate(&term_req),
            PolicyDecision::PromptUser { .. }
        ));
        store.set_app_rule("com.apple.Terminal", PermissionRule::AlwaysAllow);
        assert!(matches!(
            store.evaluate(&term_req),
            PolicyDecision::Allow
        ));
    }
}
