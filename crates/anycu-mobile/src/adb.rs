use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anycu_core::{EmulatorKind, MobileDeviceType, MobilePlatform, OfflineEmulatorProfile};

use crate::driver::{CommandOutput, CommandRunner, MobileError};
use crate::validation::validate_device_id;

pub const TIMEOUT_PROBE: Duration = Duration::from_secs(4);
pub const TIMEOUT_CONNECT: Duration = Duration::from_secs(5);
pub const TIMEOUT_CAPTURE: Duration = Duration::from_secs(10);
pub const TIMEOUT_ACTION: Duration = Duration::from_secs(8);
pub const TIMEOUT_INSTALL: Duration = Duration::from_secs(120);

fn executable_name(stem: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

fn find_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn candidate_sdk_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for env_key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(val) = std::env::var_os(env_key) {
            roots.push(PathBuf::from(val));
        }
    }
    if cfg!(target_os = "windows")
        && let Some(local) = std::env::var_os("LOCALAPPDATA")
    {
        roots.push(PathBuf::from(local).join("Android").join("Sdk"));
    }
    if let Some(home) = dirs::home_dir() {
        if cfg!(target_os = "macos") {
            roots.push(home.join("Library").join("Android").join("sdk"));
        }
        roots.push(home.join("Android").join("Sdk"));
        roots.push(home.join("Android").join("sdk"));
    }
    roots
}

pub fn discover_adb_path() -> Option<PathBuf> {
    let adb_bin = executable_name("adb");
    if let Some(explicit) = std::env::var_os("ANYCU_ADB_PATH") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    for root in candidate_sdk_roots() {
        let candidate = root.join("platform-tools").join(&adb_bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    find_in_path(&adb_bin)
}

pub fn discover_emulator_path() -> Option<PathBuf> {
    let emu_bin = executable_name("emulator");
    if let Some(explicit) = std::env::var_os("ANYCU_EMULATOR_PATH") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    for root in candidate_sdk_roots() {
        let candidate = root.join("emulator").join(&emu_bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    find_in_path(&emu_bin)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbDeviceEntry {
    pub serial: String,
    /// Normalized state: "online" | "offline" | "unauthorized" | raw state
    pub state: String,
    pub model: Option<String>,
    pub product: Option<String>,
    pub device: Option<String>,
    pub transport_id: Option<String>,
}

impl AdbDeviceEntry {
    pub fn inferred_device_type(&self) -> MobileDeviceType {
        let s = self.serial.to_ascii_lowercase();
        let model_lc = self
            .model
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if s.starts_with("emulator-")
            || s.starts_with("127.0.0.1:")
            || s.starts_with("localhost:")
            || model_lc.contains("sdk_gphone")
            || model_lc.contains("emulator")
            || model_lc.contains("qemu")
        {
            MobileDeviceType::Emulator
        } else {
            MobileDeviceType::Real
        }
    }
}

pub fn parse_adb_devices_l(stdout: &str) -> Vec<AdbDeviceEntry> {
    let mut out = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with("List of devices")
            || line.starts_with('*')
        {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(raw_state) = parts.next() else {
            continue;
        };
        let state = match raw_state {
            "device" => "online".to_string(),
            other => other.to_string(),
        };

        let mut model = None;
        let mut product = None;
        let mut device = None;
        let mut transport_id = None;
        for token in parts {
            if let Some((k, v)) = token.split_once(':') {
                match k {
                    "model" => model = Some(v.replace('_', " ")),
                    "product" => product = Some(v.to_string()),
                    "device" => device = Some(v.to_string()),
                    "transport_id" => transport_id = Some(v.to_string()),
                    _ => {}
                }
            }
        }
        out.push(AdbDeviceEntry {
            serial: serial.to_string(),
            state,
            model,
            product,
            device,
            transport_id,
        });
    }
    out
}

pub fn parse_wm_size(stdout: &str) -> Option<(u32, u32)> {
    let mut physical = None;
    let mut override_size = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Override size:") {
            override_size = parse_wxh(rest);
        } else if let Some(rest) = trimmed.strip_prefix("Physical size:") {
            physical = parse_wxh(rest);
        } else if physical.is_none()
            && let Some(parsed) = parse_wxh(trimmed)
        {
            physical = Some(parsed);
        }
    }
    override_size.or(physical)
}

fn parse_wxh(raw: &str) -> Option<(u32, u32)> {
    let (w, h) = raw.trim().split_once('x')?;
    let width = w.trim().parse::<u32>().ok()?;
    let height = h.trim().parse::<u32>().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

pub fn parse_wm_density(stdout: &str) -> Option<u32> {
    let mut physical = None;
    let mut override_d = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Override density:") {
            override_d = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = trimmed.strip_prefix("Physical density:") {
            physical = rest.trim().parse::<u32>().ok();
        }
    }
    override_d.or(physical)
}

pub fn parse_avd_list(stdout: &str) -> Vec<OfflineEmulatorProfile> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("INFO")
                && !line.starts_with("WARNING")
                && !line.starts_with("ERROR")
        })
        .map(|name| OfflineEmulatorProfile {
            name: name.to_string(),
            platform: MobilePlatform::Android,
            emulator_kind: EmulatorKind::AndroidStudioAvd,
        })
        .collect()
}

pub struct AdbClient {
    adb_path: Option<PathBuf>,
    emulator_path: Option<PathBuf>,
    runner: Arc<dyn CommandRunner>,
}

impl AdbClient {
    pub fn discover_with_runner(
        runner: Arc<dyn CommandRunner>,
        emulator_override: Option<PathBuf>,
    ) -> Self {
        Self {
            adb_path: discover_adb_path(),
            emulator_path: emulator_override.or_else(discover_emulator_path),
            runner,
        }
    }

    pub fn with_paths(
        adb_path: Option<PathBuf>,
        emulator_path: Option<PathBuf>,
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            adb_path,
            emulator_path,
            runner,
        }
    }

    pub fn adb_path(&self) -> Option<&Path> {
        self.adb_path.as_deref()
    }

    pub fn emulator_path(&self) -> Option<&Path> {
        self.emulator_path.as_deref()
    }

    fn require_adb(&self) -> Result<&str, MobileError> {
        self.adb_path
            .as_deref()
            .and_then(|p| p.to_str())
            .ok_or_else(|| {
                MobileError::ToolUnavailable(
                    "adb executable not found (set ANDROID_HOME or add platform-tools to PATH)"
                        .into(),
                )
            })
    }

    fn require_emulator(&self) -> Result<&str, MobileError> {
        self.emulator_path
            .as_deref()
            .and_then(|p| p.to_str())
            .ok_or_else(|| {
                MobileError::ToolUnavailable(
                    "Android emulator binary not found (set ANDROID_HOME or add emulator/ to PATH)"
                        .into(),
                )
            })
    }

    pub async fn run_adb(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, MobileError> {
        let adb = self.require_adb()?;
        let out = self.runner.run(adb, args, timeout).await?;
        if out.status_code != 0 {
            return Err(MobileError::CommandFailed {
                cmd: format!("adb {}", args.join(" ")),
                code: Some(out.status_code),
                stderr: out.stderr.trim().to_string(),
            });
        }
        Ok(out)
    }

    pub async fn run_adb_device(
        &self,
        device_id: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, MobileError> {
        let serial = validate_device_id(device_id)?;
        let mut full_args = Vec::with_capacity(args.len() + 2);
        full_args.push("-s");
        full_args.push(serial);
        full_args.extend_from_slice(args);
        self.run_adb(&full_args, timeout).await
    }

    pub async fn run_adb_device_raw(
        &self,
        device_id: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, MobileError> {
        let adb = self.require_adb()?;
        let serial = validate_device_id(device_id)?;
        let mut full_args = Vec::with_capacity(args.len() + 2);
        full_args.push("-s");
        full_args.push(serial);
        full_args.extend_from_slice(args);
        self.runner.run(adb, &full_args, timeout).await
    }

    pub async fn spawn_adb_device_detached(
        &self,
        device_id: &str,
        args: &[&str],
    ) -> Result<u32, MobileError> {
        let adb = self.require_adb()?;
        let serial = validate_device_id(device_id)?;
        let mut full_args = Vec::with_capacity(args.len() + 2);
        full_args.push("-s");
        full_args.push(serial);
        full_args.extend_from_slice(args);
        self.runner.spawn_detached(adb, &full_args).await
    }

    pub async fn run_emulator(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, MobileError> {
        let emu = self.require_emulator()?;
        let out = self.runner.run(emu, args, timeout).await?;
        if out.status_code != 0 {
            return Err(MobileError::CommandFailed {
                cmd: format!("emulator {}", args.join(" ")),
                code: Some(out.status_code),
                stderr: out.stderr.trim().to_string(),
            });
        }
        Ok(out)
    }

    pub async fn spawn_emulator_detached(&self, args: &[&str]) -> Result<u32, MobileError> {
        let emu = self.require_emulator()?;
        self.runner.spawn_detached(emu, args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_devices_l_including_offline_and_unauthorized() {
        let raw = "\
List of devices attached
emulator-5554          device product:sdk_gphone64_x86_64 model:sdk_gphone64_x86_64 device:emu64xa transport_id:1
127.0.0.1:16384        offline transport_id:2
ABCDEF012345           unauthorized usb:1-2 transport_id:3
R5CX1234567            device usb:1-3 product:dm3qxxx model:SM_S918B device:dm3q transport_id:4
";
        let entries = parse_adb_devices_l(raw);
        assert_eq!(entries.len(), 4);

        assert_eq!(entries[0].serial, "emulator-5554");
        assert_eq!(entries[0].state, "online");
        assert_eq!(entries[0].inferred_device_type(), MobileDeviceType::Emulator);

        assert_eq!(entries[1].serial, "127.0.0.1:16384");
        assert_eq!(entries[1].state, "offline");
        assert_eq!(entries[1].inferred_device_type(), MobileDeviceType::Emulator);

        assert_eq!(entries[2].serial, "ABCDEF012345");
        assert_eq!(entries[2].state, "unauthorized");

        assert_eq!(entries[3].serial, "R5CX1234567");
        assert_eq!(entries[3].state, "online");
        assert_eq!(entries[3].model.as_deref(), Some("SM S918B"));
        assert_eq!(entries[3].inferred_device_type(), MobileDeviceType::Real);
    }

    #[test]
    fn parses_wm_size_and_avd_list() {
        assert_eq!(
            parse_wm_size("Physical size: 1080x2400\nOverride size: 720x1600\n"),
            Some((720, 1600))
        );
        assert_eq!(parse_wm_size("Physical size: 1080x2400\n"), Some((1080, 2400)));
        assert_eq!(
            parse_wm_density("Physical density: 420\n"),
            Some(420)
        );
        let avds = parse_avd_list("INFO    | Storing crashdata\ntwinklebot_e2e\nPixel_8_API_34\n");
        assert_eq!(avds.len(), 2);
        assert_eq!(avds[0].name, "twinklebot_e2e");
        assert_eq!(avds[1].name, "Pixel_8_API_34");
    }
}
