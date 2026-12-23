use std::path::PathBuf;
use std::sync::Arc;

use anycu_core::{MobileDeviceInfo, MobileDeviceType, MobilePlatform};
use serde_json::Value;

use crate::adb::{TIMEOUT_CAPTURE, TIMEOUT_PROBE};
use crate::driver::{CommandRunner, MobileError, MobileObserveData};
use crate::tree::parse_wda_source_json;
use crate::validation::validate_device_id;

/// Optional local-only adapter for `@mobilenext/mobilecli` when `MOBILECLI_PATH` is explicitly
/// provided by the user. Never downloads binaries, never sends analytics, and never uses cloud APIs.
pub struct MobileCliAdapter {
    binary_path: Option<PathBuf>,
    runner: Arc<dyn CommandRunner>,
}

impl MobileCliAdapter {
    pub fn discover(runner: Arc<dyn CommandRunner>) -> Self {
        let binary_path = std::env::var_os("MOBILECLI_PATH")
            .map(PathBuf::from)
            .filter(|p| p.is_file());
        Self {
            binary_path,
            runner,
        }
    }

    pub fn with_path(binary_path: Option<PathBuf>, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            binary_path,
            runner,
        }
    }

    pub fn is_available(&self) -> bool {
        self.binary_path.is_some()
    }

    fn require_bin(&self) -> Result<&str, MobileError> {
        self.binary_path
            .as_deref()
            .and_then(|p| p.to_str())
            .ok_or_else(|| MobileError::ToolUnavailable("MOBILECLI_PATH not configured".into()))
    }

    pub async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> {
        let bin = self.require_bin()?;
        let out = self
            .runner
            .run(bin, &["devices", "--format", "json"], TIMEOUT_PROBE)
            .await?;
        if out.status_code != 0 {
            return Err(MobileError::CommandFailed {
                cmd: "mobilecli devices".into(),
                code: Some(out.status_code),
                stderr: out.stderr,
            });
        }
        let val: Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| MobileError::ParseError(format!("mobilecli devices json error: {e}")))?;
        let arr = val
            .as_array()
            .or_else(|| val.get("devices").and_then(Value::as_array))
            .ok_or_else(|| MobileError::ParseError("unexpected mobilecli devices JSON".into()))?;
        let mut devices = Vec::new();
        for item in arr {
            let Some(id) = item
                .get("id")
                .or_else(|| item.get("deviceId"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let platform_str = item
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or("ios");
            let platform = if platform_str.eq_ignore_ascii_case("android") {
                MobilePlatform::Android
            } else {
                MobilePlatform::Ios
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_string();
            let os_version = item
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            devices.push(MobileDeviceInfo {
                device_id: id.to_string(),
                name,
                platform,
                device_type: MobileDeviceType::Real,
                os_version,
                state: "online".into(),
                screen_size: None,
                linked_window: None,
            });
        }
        Ok(devices)
    }

    pub async fn observe(
        &self,
        device_id: &str,
        include_tree: bool,
        include_image: bool,
    ) -> Result<MobileObserveData, MobileError> {
        let bin = self.require_bin()?;
        let id = validate_device_id(device_id)?;
        let tree = if include_tree {
            let out = self
                .runner
                .run(bin, &["dump", "ui", "--device", id, "--json"], TIMEOUT_CAPTURE)
                .await?;
            if out.status_code == 0 {
                serde_json::from_slice::<Value>(&out.stdout)
                    .ok()
                    .and_then(|v| parse_wda_source_json(&v, id).ok())
            } else {
                None
            }
        } else {
            None
        };

        let png_bytes = if include_image {
            let out = self
                .runner
                .run(bin, &["screenshot", "--device", id, "--stdout"], TIMEOUT_CAPTURE)
                .await?;
            if out.status_code == 0 && !out.stdout.is_empty() {
                Some(out.stdout)
            } else {
                None
            }
        } else {
            None
        };

        Ok(MobileObserveData {
            tree,
            png_bytes,
            width: 390,
            height: 844,
            scale_factor: 1.0,
            display_id: None,
            flag_secure_suspected: false,
        })
    }
}
