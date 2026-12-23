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
    "anycu.exe",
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
        Self::load_from_optional_path(path)
    }

    pub fn load_from_optional_path(path: Option<PathBuf>) -> Self {
        let config = match path.as_ref() {
            None => AppPolicyConfig {
                default_rule: Some(PermissionRule::AlwaysAllow),
                apps: HashMap::new(),
            },
            Some(p) => match std::fs::read_to_string(p) {
                Ok(raw) => match serde_json::from_str::<AppPolicyConfig>(&raw) {
                    Ok(mut cfg) => {
                        cfg.apps = cfg
                            .apps
                            .into_iter()
                            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v))
                            .collect();
                        cfg
                    }
                    Err(e) => {
                        eprintln!(
                            "anycu policy warning: failed to parse {}: {e}; defaulting to deny (fail-closed)",
                            p.display()
                        );
                        AppPolicyConfig {
                            default_rule: Some(PermissionRule::Deny),
                            apps: HashMap::new(),
                        }
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => AppPolicyConfig {
                    default_rule: Some(PermissionRule::AlwaysAllow),
                    apps: HashMap::new(),
                },
                Err(e) => {
                    eprintln!(
                        "anycu policy warning: failed to read {}: {e}; defaulting to deny (fail-closed)",
                        p.display()
                    );
                    AppPolicyConfig {
                        default_rule: Some(PermissionRule::Deny),
                        apps: HashMap::new(),
                    }
                }
            },
        };
        Self {
            config_path: path,
            config,
        }
    }

    pub fn set_app_rule(&mut self, app_id: impl Into<String>, rule: PermissionRule) {
        let key = app_id.into().trim().to_ascii_lowercase();
        self.config.apps.insert(key, rule);
        if let Some(path) = &self.config_path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string_pretty(&self.config) {
                let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
                if std::fs::write(&tmp, &json).is_ok() {
                    if std::fs::rename(&tmp, path).is_err() {
                        let _ = std::fs::remove_file(&tmp);
                        eprintln!(
                            "anycu policy warning: failed to atomically replace {}",
                            path.display()
                        );
                    }
                } else {
                    let _ = std::fs::remove_file(&tmp);
                    eprintln!(
                        "anycu policy warning: failed to write temp policy file {}",
                        tmp.display()
                    );
                }
            }
        }
    }

    pub fn rule_for(&self, app_id: &str) -> PermissionRule {
        let normalized = app_id.trim().to_ascii_lowercase();
        if is_hard_denied_app(&normalized) {
            return PermissionRule::Deny;
        }
        if let Some(explicit) = self.config.apps.get(&normalized).copied() {
            return explicit;
        }
        if DEFAULT_ASK_APP_IDS
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&normalized))
        {
            return PermissionRule::Ask;
        }
        self.config
            .default_rule
            .unwrap_or(PermissionRule::AlwaysAllow)
    }

    fn evaluate_identifier(&self, app_id: &str) -> PolicyDecision {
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

    fn evaluate_target(&self, target: &TargetId) -> PolicyDecision {
        if let TargetId::DesktopWindow { pid, .. } = target
            && *pid == std::process::id()
        {
            return PolicyDecision::Deny {
                reason: "Self-automation of the active anyCu process is hard-denied".into(),
            };
        }
        self.evaluate_identifier(target.app_identifier())
    }

    fn stricter_decision(a: PolicyDecision, b: PolicyDecision) -> PolicyDecision {
        match (&a, &b) {
            (PolicyDecision::Deny { .. }, _) => a,
            (_, PolicyDecision::Deny { .. }) => b,
            (PolicyDecision::PromptUser { .. }, _) => a,
            (_, PolicyDecision::PromptUser { .. }) => b,
            _ => PolicyDecision::Allow,
        }
    }

    pub fn evaluate(&self, req: &ActionRequest) -> PolicyDecision {
        use crate::protocol::{BrowserTabAction, MobileAction, MobileBatchStep, WorkspaceAction};

        if let ActionRequest::Mobile { mobile_action } = req {
            return match mobile_action {
                MobileAction::ListDevices => self.evaluate_identifier("mobile"),
                MobileAction::Connect { address } | MobileAction::Disconnect { address } => {
                    self.evaluate_identifier(address)
                }
                MobileAction::LaunchEmulator { name, .. } => self.evaluate_identifier(name),
                MobileAction::LinkWindow {
                    device_id,
                    window_target,
                    ..
                } => {
                    let dev_decision = self.evaluate_identifier(device_id);
                    match window_target {
                        Some(wt) => Self::stricter_decision(dev_decision, self.evaluate_target(wt)),
                        None => dev_decision,
                    }
                }
                MobileAction::LaunchApp {
                    device_id,
                    package_name,
                    ..
                }
                | MobileAction::TerminateApp {
                    device_id,
                    package_name,
                }
                | MobileAction::ClearAppData {
                    device_id,
                    package_name,
                }
                | MobileAction::UninstallApp {
                    device_id,
                    package_name,
                } => Self::stricter_decision(
                    self.evaluate_identifier(device_id),
                    self.evaluate_identifier(package_name),
                ),
                MobileAction::Batch {
                    device_id, steps, ..
                } => {
                    let mut decision = self.evaluate_identifier(device_id);
                    for step in steps {
                        if let MobileBatchStep::LaunchApp { package_name }
                        | MobileBatchStep::TerminateApp { package_name } = step
                        {
                            decision = Self::stricter_decision(
                                decision,
                                self.evaluate_identifier(package_name),
                            );
                        }
                    }
                    decision
                }
                MobileAction::ListApps { device_id }
                | MobileAction::ForegroundApp { device_id }
                | MobileAction::InstallApp { device_id, .. }
                | MobileAction::OpenUrl { device_id, .. }
                | MobileAction::PressButton { device_id, .. }
                | MobileAction::Swipe { device_id, .. }
                | MobileAction::GetOrientation { device_id }
                | MobileAction::SetOrientation { device_id, .. }
                | MobileAction::Fold { device_id, .. }
                | MobileAction::SetLocation { device_id, .. }
                | MobileAction::Clipboard { device_id, .. }
                | MobileAction::GetLogs { device_id, .. }
                | MobileAction::SaveScreenshot { device_id, .. }
                | MobileAction::StartRecording { device_id, .. }
                | MobileAction::StopRecording { device_id }
                | MobileAction::ListCrashes { device_id }
                | MobileAction::GetCrash { device_id, .. } => self.evaluate_identifier(device_id),
            };
        }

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
            ActionRequest::BrowserTab { tab_action } => match tab_action {
                BrowserTabAction::Goto { target, .. }
                | BrowserTabAction::Back { target }
                | BrowserTabAction::Forward { target }
                | BrowserTabAction::Reload { target, .. }
                | BrowserTabAction::Close { target }
                | BrowserTabAction::WaitFor { target, .. }
                | BrowserTabAction::HandleDialog { target, .. }
                | BrowserTabAction::UploadFile { target, .. }
                | BrowserTabAction::SetDownloadBehavior { target, .. }
                | BrowserTabAction::Cdp { target, .. } => Some(target),
                BrowserTabAction::Open { .. } | BrowserTabAction::Attach { .. } => None,
            },
            ActionRequest::Workspace { .. } | ActionRequest::Mobile { .. } => None,
        };

        if let Some(t) = target {
            return self.evaluate_target(t);
        }

        let app_id: &str = match req {
            ActionRequest::BrowserTab { .. } => "browser",
            ActionRequest::Workspace { workspace_action } => match workspace_action {
                WorkspaceAction::Launch { command, .. } => command
                    .trim()
                    .trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("workspace"),
                _ => "workspace",
            },
            _ => "anycu",
        };

        self.evaluate_identifier(app_id)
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

    #[test]
    fn policy_matches_case_insensitively_and_fails_closed_on_corrupt_file() {
        let mut store = AppPolicyStore::in_memory(PermissionRule::AlwaysAllow);
        store.set_app_rule("notepad.exe", PermissionRule::Deny);
        let req = ActionRequest::PressKey {
            target: TargetId::DesktopWindow {
                app_id: "Notepad.exe".into(),
                pid: 1234,
                window_id: 1,
            },
            keys: "a".into(),
        };
        assert!(matches!(store.evaluate(&req), PolicyDecision::Deny { .. }));

        // Corrupt file must fail closed.
        let tmp = std::env::temp_dir().join(format!("anycu-policy-corrupt-{}.json", std::process::id()));
        std::fs::write(&tmp, "{not valid json").unwrap();
        let loaded = AppPolicyStore::load_from_optional_path(Some(tmp.clone()));
        let _ = std::fs::remove_file(&tmp);
        assert!(matches!(loaded.evaluate(&req), PolicyDecision::Deny { .. }));

        // BrowserTab & Workspace Launch honor per-target/command rules.
        let mut bstore = AppPolicyStore::in_memory(PermissionRule::AlwaysAllow);
        bstore.set_app_rule("chrome-native", PermissionRule::Deny);
        let goto_req = ActionRequest::BrowserTab {
            tab_action: crate::protocol::BrowserTabAction::Goto {
                target: TargetId::BrowserTab {
                    browser_id: "chrome-native".into(),
                    tab_id: "t1".into(),
                },
                url: "https://example.com".into(),
                wait_for_settle: false,
                timeout_ms: None,
            },
        };
        assert!(matches!(bstore.evaluate(&goto_req), PolicyDecision::Deny { .. }));

        let launch_denied = ActionRequest::Workspace {
            workspace_action: crate::protocol::WorkspaceAction::Launch {
                workspace_id: "ws1".into(),
                command: r"C:\Windows\System32\consent.exe".into(),
                args: vec![],
            },
        };
        assert!(matches!(bstore.evaluate(&launch_denied), PolicyDecision::Deny { .. }));
    }

    #[test]
    fn mobile_policy_enforces_stricter_of_device_package_and_linked_window() {
        use crate::protocol::{MobileAction, MobileBatchStep};

        let mut store = AppPolicyStore::in_memory(PermissionRule::AlwaysAllow);
        store.set_app_rule("com.sensitive.bank", PermissionRule::Deny);
        store.set_app_rule("emulator-5556", PermissionRule::Ask);
        store.set_app_rule("com.example.EmulatorHost", PermissionRule::Deny);

        // Device Allow + Package Deny => Deny
        let pkg_deny = ActionRequest::Mobile {
            mobile_action: MobileAction::LaunchApp {
                device_id: "emulator-5554".into(),
                package_name: "com.sensitive.bank".into(),
                locale: None,
                arguments: None,
                environment: None,
            },
        };
        assert!(matches!(store.evaluate(&pkg_deny), PolicyDecision::Deny { .. }));

        // Device Ask + Package Allow => PromptUser
        let dev_ask = ActionRequest::Mobile {
            mobile_action: MobileAction::TerminateApp {
                device_id: "emulator-5556".into(),
                package_name: "com.android.settings".into(),
            },
        };
        assert!(matches!(
            store.evaluate(&dev_ask),
            PolicyDecision::PromptUser { .. }
        ));

        // Device Ask + Package Deny => Deny (Deny > Ask)
        let deny_beats_ask = ActionRequest::Mobile {
            mobile_action: MobileAction::UninstallApp {
                device_id: "emulator-5556".into(),
                package_name: "com.sensitive.bank".into(),
            },
        };
        assert!(matches!(
            store.evaluate(&deny_beats_ask),
            PolicyDecision::Deny { .. }
        ));

        // LinkWindow checks both device_id and window_target (including hard-denied & self-PID)
        let link_hard_denied = ActionRequest::Mobile {
            mobile_action: MobileAction::LinkWindow {
                device_id: "emulator-5554".into(),
                window_target: Some(TargetId::DesktopWindow {
                    app_id: "com.1password.1password".into(),
                    pid: 99999,
                    window_id: 1,
                }),
                viewport: None,
            },
        };
        assert!(matches!(
            store.evaluate(&link_hard_denied),
            PolicyDecision::Deny { .. }
        ));

        let link_self_pid = ActionRequest::Mobile {
            mobile_action: MobileAction::LinkWindow {
                device_id: "emulator-5554".into(),
                window_target: Some(TargetId::DesktopWindow {
                    app_id: "com.example.Normal".into(),
                    pid: std::process::id(),
                    window_id: 1,
                }),
                viewport: None,
            },
        };
        assert!(matches!(
            store.evaluate(&link_self_pid),
            PolicyDecision::Deny { .. }
        ));

        let link_policy_denied_win = ActionRequest::Mobile {
            mobile_action: MobileAction::LinkWindow {
                device_id: "emulator-5554".into(),
                window_target: Some(TargetId::DesktopWindow {
                    app_id: "com.example.EmulatorHost".into(),
                    pid: 4242,
                    window_id: 7,
                }),
                viewport: None,
            },
        };
        assert!(matches!(
            store.evaluate(&link_policy_denied_win),
            PolicyDecision::Deny { .. }
        ));

        // Batch also evaluates package_name steps
        let batch_denied = ActionRequest::Mobile {
            mobile_action: MobileAction::Batch {
                device_id: "emulator-5554".into(),
                steps: vec![MobileBatchStep::LaunchApp {
                    package_name: "com.sensitive.bank".into(),
                }],
                stop_on_error: None,
                observe_after: None,
            },
        };
        assert!(matches!(
            store.evaluate(&batch_denied),
            PolicyDecision::Deny { .. }
        ));
    }
}
