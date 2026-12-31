use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anycu_core::{
    MobileDeviceInfo, MobileEnvironmentStatus, MobilePlatform, OfflineEmulatorProfile, UiTree,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::RwLock;

use crate::adb::AdbClient;
use crate::android::AndroidBackend;
use crate::ios::IosBackend;
use crate::mobilecli::MobileCliAdapter;
use crate::validation::validate_device_id;

#[derive(Debug, Error)]
pub enum MobileError {
    #[error("mobile tool unavailable: {0}")]
    ToolUnavailable(String),
    #[error("mobile device not found: {0}")]
    DeviceNotFound(String),
    #[error("mobile device '{device_id}' is {state}")]
    DeviceOffline { device_id: String, state: String },
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("unsafe file path: {0}")]
    UnsafePath(String),
    #[error("non-ASCII input unsupported over ADB shell: {0}")]
    NonAsciiInput(String),
    #[error("screen recording already active for '{0}'")]
    DuplicateRecording(String),
    #[error("no active screen recording for '{0}'")]
    RecordingNotActive(String),
    #[error("command '{cmd}' timed out after {timeout_ms}ms")]
    CommandTimeout { cmd: String, timeout_ms: u64 },
    #[error("command '{cmd}' failed (exit {code:?}): {stderr}")]
    CommandFailed {
        cmd: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("unsupported mobile operation: {0}")]
    Unsupported(String),
    #[error("failed to parse mobile output: {0}")]
    ParseError(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("HTTP error: {0}")]
    Http(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl CommandOutput {
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, MobileError>;

    async fn spawn_detached(&self, program: &str, args: &[&str]) -> Result<u32, MobileError>;
}

#[derive(Debug, Default)]
pub struct TokioCommandRunner;

impl TokioCommandRunner {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl CommandRunner for TokioCommandRunner {
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, MobileError> {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(target_os = "windows")]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MobileError::ToolUnavailable(format!("executable '{program}' not found: {e}"))
            } else {
                MobileError::Io(e)
            }
        })?;

        let cmd_desc = format!("{program} {}", args.join(" "));
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| MobileError::CommandTimeout {
                cmd: cmd_desc.clone(),
                timeout_ms: timeout.as_millis() as u64,
            })??;

        Ok(CommandOutput {
            status_code: output.status.code().unwrap_or(-1),
            stdout: output.stdout,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn spawn_detached(&self, program: &str, args: &[&str]) -> Result<u32, MobileError> {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
        }

        let child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MobileError::ToolUnavailable(format!("executable '{program}' not found: {e}"))
            } else {
                MobileError::Io(e)
            }
        })?;
        Ok(child.id().unwrap_or(0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileScreenSize {
    pub width: u32,
    pub height: u32,
    pub density: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct MobileObserveData {
    pub tree: Option<UiTree>,
    pub png_bytes: Option<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
    pub display_id: Option<String>,
    pub flag_secure_suspected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileAppInfo {
    pub package_name: String,
    pub label: Option<String>,
    pub version: Option<String>,
    pub is_system: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileCrashInfo {
    pub id: String,
    pub app_name: Option<String>,
    pub timestamp: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRecording {
    pub device_id: String,
    pub remote_path: String,
    pub host_output_path: PathBuf,
    pub started_at_unix_ms: u64,
}

#[async_trait]
pub trait MobileDriver: Send + Sync {
    async fn environment_status(&self) -> MobileEnvironmentStatus;
    async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError>;
    async fn list_offline_emulators(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError>;
    async fn connect(&self, address: &str) -> Result<String, MobileError>;
    async fn disconnect(&self, address: &str) -> Result<String, MobileError>;
    async fn launch_emulator(
        &self,
        name: &str,
        platform: Option<MobilePlatform>,
        headless: bool,
    ) -> Result<String, MobileError>;

    async fn get_screen_size(&self, device_id: &str) -> Result<MobileScreenSize, MobileError>;
    async fn observe(
        &self,
        device_id: &str,
        include_tree: bool,
        include_image: bool,
    ) -> Result<MobileObserveData, MobileError>;
    async fn screenshot_png(&self, device_id: &str) -> Result<Vec<u8>, MobileError>;

    async fn tap(
        &self,
        device_id: &str,
        x: f64,
        y: f64,
        count: u8,
        hold_ms: u64,
    ) -> Result<(), MobileError>;
    async fn swipe(
        &self,
        device_id: &str,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    ) -> Result<(), MobileError>;
    async fn press_button(&self, device_id: &str, button: &str) -> Result<(), MobileError>;
    async fn type_text(
        &self,
        device_id: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), MobileError>;

    async fn list_apps(&self, device_id: &str) -> Result<Vec<MobileAppInfo>, MobileError>;
    async fn foreground_app(&self, device_id: &str) -> Result<Option<String>, MobileError>;
    async fn launch_app(
        &self,
        device_id: &str,
        package_name: &str,
        locale: Option<&str>,
        arguments: Option<&[String]>,
        environment: Option<&BTreeMap<String, String>>,
    ) -> Result<(), MobileError>;
    async fn terminate_app(&self, device_id: &str, package_name: &str) -> Result<(), MobileError>;
    async fn clear_app_data(&self, device_id: &str, package_name: &str) -> Result<(), MobileError>;
    async fn install_app(&self, device_id: &str, path: &Path) -> Result<(), MobileError>;
    async fn uninstall_app(&self, device_id: &str, package_name: &str) -> Result<(), MobileError>;
    async fn open_url(&self, device_id: &str, url: &str) -> Result<(), MobileError>;

    async fn get_orientation(&self, device_id: &str) -> Result<String, MobileError>;
    async fn set_orientation(&self, device_id: &str, orientation: &str)
    -> Result<(), MobileError>;
    async fn fold(
        &self,
        device_id: &str,
        posture: Option<&str>,
        angle: Option<f64>,
    ) -> Result<(), MobileError>;
    async fn set_location(
        &self,
        device_id: &str,
        latitude: Option<f64>,
        longitude: Option<f64>,
    ) -> Result<(), MobileError>;
    async fn get_clipboard(&self, device_id: &str) -> Result<String, MobileError>;
    async fn set_clipboard(&self, device_id: &str, text: &str) -> Result<(), MobileError>;
    async fn get_logs(
        &self,
        device_id: &str,
        limit: usize,
        filter: Option<&[String]>,
    ) -> Result<Vec<String>, MobileError>;
    async fn list_crashes(&self, device_id: &str) -> Result<Vec<MobileCrashInfo>, MobileError>;
    async fn get_crash(&self, device_id: &str, id: &str) -> Result<String, MobileError>;

    async fn start_recording(
        &self,
        device_id: &str,
        remote_path: &str,
        time_limit_secs: Option<u64>,
    ) -> Result<(), MobileError>;
    async fn stop_recording(
        &self,
        device_id: &str,
        remote_path: &str,
        host_output: &Path,
    ) -> Result<(), MobileError>;
}

const OFFLINE_EMULATORS_CACHE_TTL: Duration = Duration::from_secs(60);

pub struct DefaultMobileDriver {
    android: AndroidBackend,
    ios: IosBackend,
    mobilecli: MobileCliAdapter,
    platform_cache: RwLock<HashMap<String, MobilePlatform>>,
    offline_cache: RwLock<Option<(Instant, Vec<OfflineEmulatorProfile>)>>,
}

impl DefaultMobileDriver {
    pub fn system() -> Self {
        let runner: Arc<dyn CommandRunner> = Arc::new(TokioCommandRunner::new());
        Self::with_runner(runner, None, None)
    }

    pub fn with_runner(
        runner: Arc<dyn CommandRunner>,
        adb_override: Option<PathBuf>,
        emulator_override: Option<PathBuf>,
    ) -> Self {
        let adb = match adb_override {
            Some(path) => AdbClient::with_paths(Some(path), emulator_override, runner.clone()),
            None => AdbClient::discover_with_runner(runner.clone(), emulator_override),
        };
        let android = AndroidBackend::new(adb);
        let ios = IosBackend::new(runner.clone());
        let mobilecli = MobileCliAdapter::discover(runner);
        Self {
            android,
            ios,
            mobilecli,
            platform_cache: RwLock::new(HashMap::new()),
            offline_cache: RwLock::new(None),
        }
    }

    pub fn looks_like_ios_device_id(device_id: &str) -> bool {
        let s = device_id.trim();
        // iOS Simulator UUID (8-4-4-4-12 = 36 hex+dash) or physical Apple UDID (24-40 chars)
        let is_uuid = s.len() == 36
            && s.chars().enumerate().all(|(i, c)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    c == '-'
                } else {
                    c.is_ascii_hexdigit()
                }
            });
        let is_apple_udid = s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
            || (s.len() == 25
                && s.as_bytes()[8] == b'-'
                && s.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
        is_uuid || is_apple_udid
    }

    async fn resolve_platform(&self, device_id: &str) -> Result<MobilePlatform, MobileError> {
        let id = validate_device_id(device_id)?;
        if let Some(p) = self.platform_cache.read().await.get(id).copied() {
            return Ok(p);
        }
        if Self::looks_like_ios_device_id(id) {
            return Ok(MobilePlatform::Ios);
        }
        Ok(MobilePlatform::Android)
    }

    async fn cache_devices(&self, devices: &[MobileDeviceInfo]) {
        let mut guard = self.platform_cache.write().await;
        for d in devices {
            guard.insert(d.device_id.clone(), d.platform);
        }
    }
    async fn cached_offline_emulators(&self) -> Vec<OfflineEmulatorProfile> {
        if let Some((fetched_at, cached)) = self.offline_cache.read().await.as_ref()
            && fetched_at.elapsed() < OFFLINE_EMULATORS_CACHE_TTL
        {
            return cached.clone();
        }
        let fresh = self.list_offline_emulators().await.unwrap_or_default();
        *self.offline_cache.write().await = Some((Instant::now(), fresh.clone()));
        fresh
    }
}

#[async_trait]
impl MobileDriver for DefaultMobileDriver {
    async fn environment_status(&self) -> MobileEnvironmentStatus {
        let (devices_res, offline_emulators) = tokio::join!(
            self.list_devices(),
            self.cached_offline_emulators(),
        );
        let devices = devices_res.unwrap_or_default();
        MobileEnvironmentStatus {
            adb_path: self
                .android
                .adb()
                .adb_path()
                .map(|p| p.display().to_string()),
            emulator_path: self
                .android
                .adb()
                .emulator_path()
                .map(|p| p.display().to_string()),
            simctl_available: self.ios.simctl_available(),
            devices,
            offline_emulators,
        }
    }

    async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> {
        let mut devices = Vec::new();
        let mut android_err = None;
        match self.android.list_devices().await {
            Ok(list) => devices.extend(list),
            Err(e) => android_err = Some(e),
        }

        if let Ok(ios_list) = self.ios.list_devices().await {
            devices.extend(ios_list);
        }

        // Only use optional MOBILECLI_PATH for devices not already discovered via adb/simctl
        if self.mobilecli.is_available()
            && let Ok(cli_devices) = self.mobilecli.list_devices().await
        {
            for d in cli_devices {
                if !devices.iter().any(|existing| existing.device_id == d.device_id) {
                    devices.push(d);
                }
            }
        }

        if devices.is_empty()
            && let Some(err) = android_err
            && !matches!(err, MobileError::ToolUnavailable(_))
        {
            return Err(err);
        }

        self.cache_devices(&devices).await;
        Ok(devices)
    }

    async fn list_offline_emulators(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError> {
        let mut profiles = self.android.list_offline_avds().await.unwrap_or_default();
        if let Ok(ios_sims) = self.ios.list_offline_simulators().await {
            profiles.extend(ios_sims);
        }
        Ok(profiles)
    }

    async fn connect(&self, address: &str) -> Result<String, MobileError> {
        self.android.connect(address).await
    }

    async fn disconnect(&self, address: &str) -> Result<String, MobileError> {
        self.android.disconnect(address).await
    }

    async fn launch_emulator(
        &self,
        name: &str,
        platform: Option<MobilePlatform>,
        headless: bool,
    ) -> Result<String, MobileError> {
        *self.offline_cache.write().await = None;
        match platform {
            Some(MobilePlatform::Ios) => self.ios.boot_simulator(name).await,
            Some(MobilePlatform::Android) | None => self.android.launch_avd(name, headless).await,
        }
    }

    async fn get_screen_size(&self, device_id: &str) -> Result<MobileScreenSize, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.get_screen_size(device_id).await,
            MobilePlatform::Ios => self.ios.get_screen_size(device_id).await,
        }
    }

    async fn observe(
        &self,
        device_id: &str,
        include_tree: bool,
        include_image: bool,
    ) -> Result<MobileObserveData, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => {
                self.android
                    .observe(device_id, include_tree, include_image)
                    .await
            }
            MobilePlatform::Ios => {
                match self.ios.observe(device_id, include_tree, include_image).await {
                    Ok(obs) => Ok(obs),
                    Err(err) if self.mobilecli.is_available() => {
                        self.mobilecli
                            .observe(device_id, include_tree, include_image)
                            .await
                            .or(Err(err))
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    async fn screenshot_png(&self, device_id: &str) -> Result<Vec<u8>, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.screenshot_png(device_id).await,
            MobilePlatform::Ios => self.ios.screenshot_png(device_id).await,
        }
    }

    async fn tap(
        &self,
        device_id: &str,
        x: f64,
        y: f64,
        count: u8,
        hold_ms: u64,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.tap(device_id, x, y, count, hold_ms).await,
            MobilePlatform::Ios => self.ios.tap(device_id, x, y, count, hold_ms).await,
        }
    }

    async fn swipe(
        &self,
        device_id: &str,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => {
                self.android
                    .swipe(device_id, x1, y1, x2, y2, duration_ms)
                    .await
            }
            MobilePlatform::Ios => {
                self.ios
                    .swipe(device_id, x1, y1, x2, y2, duration_ms)
                    .await
            }
        }
    }

    async fn press_button(&self, device_id: &str, button: &str) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.press_button(device_id, button).await,
            MobilePlatform::Ios => self.ios.press_button(device_id, button).await,
        }
    }

    async fn type_text(
        &self,
        device_id: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.type_text(device_id, text, submit).await,
            MobilePlatform::Ios => self.ios.type_text(device_id, text, submit).await,
        }
    }

    async fn list_apps(&self, device_id: &str) -> Result<Vec<MobileAppInfo>, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.list_apps(device_id).await,
            MobilePlatform::Ios => self.ios.list_apps(device_id).await,
        }
    }

    async fn foreground_app(&self, device_id: &str) -> Result<Option<String>, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.foreground_app(device_id).await,
            MobilePlatform::Ios => self.ios.foreground_app(device_id).await,
        }
    }

    async fn launch_app(
        &self,
        device_id: &str,
        package_name: &str,
        locale: Option<&str>,
        arguments: Option<&[String]>,
        environment: Option<&BTreeMap<String, String>>,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => {
                self.android
                    .launch_app(device_id, package_name, locale, arguments, environment)
                    .await
            }
            MobilePlatform::Ios => {
                self.ios
                    .launch_app(device_id, package_name, locale, arguments, environment)
                    .await
            }
        }
    }

    async fn terminate_app(&self, device_id: &str, package_name: &str) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.terminate_app(device_id, package_name).await,
            MobilePlatform::Ios => self.ios.terminate_app(device_id, package_name).await,
        }
    }

    async fn clear_app_data(&self, device_id: &str, package_name: &str) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.clear_app_data(device_id, package_name).await,
            MobilePlatform::Ios => self.ios.clear_app_data(device_id, package_name).await,
        }
    }

    async fn install_app(&self, device_id: &str, path: &Path) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.install_app(device_id, path).await,
            MobilePlatform::Ios => self.ios.install_app(device_id, path).await,
        }
    }

    async fn uninstall_app(&self, device_id: &str, package_name: &str) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.uninstall_app(device_id, package_name).await,
            MobilePlatform::Ios => self.ios.uninstall_app(device_id, package_name).await,
        }
    }

    async fn open_url(&self, device_id: &str, url: &str) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.open_url(device_id, url).await,
            MobilePlatform::Ios => self.ios.open_url(device_id, url).await,
        }
    }

    async fn get_orientation(&self, device_id: &str) -> Result<String, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.get_orientation(device_id).await,
            MobilePlatform::Ios => self.ios.get_orientation(device_id).await,
        }
    }

    async fn set_orientation(
        &self,
        device_id: &str,
        orientation: &str,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.set_orientation(device_id, orientation).await,
            MobilePlatform::Ios => self.ios.set_orientation(device_id, orientation).await,
        }
    }

    async fn fold(
        &self,
        device_id: &str,
        posture: Option<&str>,
        angle: Option<f64>,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.fold(device_id, posture, angle).await,
            MobilePlatform::Ios => Err(MobileError::Unsupported(
                "fold posture is only supported on Android foldables".into(),
            )),
        }
    }

    async fn set_location(
        &self,
        device_id: &str,
        latitude: Option<f64>,
        longitude: Option<f64>,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => {
                self.android.set_location(device_id, latitude, longitude).await
            }
            MobilePlatform::Ios => self.ios.set_location(device_id, latitude, longitude).await,
        }
    }

    async fn get_clipboard(&self, device_id: &str) -> Result<String, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.get_clipboard(device_id).await,
            MobilePlatform::Ios => Err(MobileError::Unsupported(
                "iOS clipboard read requires WDA session extension".into(),
            )),
        }
    }

    async fn set_clipboard(&self, device_id: &str, text: &str) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.set_clipboard(device_id, text).await,
            MobilePlatform::Ios => Err(MobileError::Unsupported(
                "iOS clipboard write requires WDA session extension".into(),
            )),
        }
    }

    async fn get_logs(
        &self,
        device_id: &str,
        limit: usize,
        filter: Option<&[String]>,
    ) -> Result<Vec<String>, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.get_logs(device_id, limit, filter).await,
            MobilePlatform::Ios => self.ios.get_logs(device_id, limit, filter).await,
        }
    }

    async fn list_crashes(&self, device_id: &str) -> Result<Vec<MobileCrashInfo>, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.list_crashes(device_id).await,
            MobilePlatform::Ios => self.ios.list_crashes(device_id).await,
        }
    }

    async fn get_crash(&self, device_id: &str, id: &str) -> Result<String, MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => self.android.get_crash(device_id, id).await,
            MobilePlatform::Ios => self.ios.get_crash(device_id, id).await,
        }
    }

    async fn start_recording(
        &self,
        device_id: &str,
        remote_path: &str,
        time_limit_secs: Option<u64>,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => {
                self.android
                    .start_recording(device_id, remote_path, time_limit_secs)
                    .await
            }
            MobilePlatform::Ios => Err(MobileError::Unsupported(
                "screen recording is currently supported on Android via ADB screenrecord".into(),
            )),
        }
    }

    async fn stop_recording(
        &self,
        device_id: &str,
        remote_path: &str,
        host_output: &Path,
    ) -> Result<(), MobileError> {
        match self.resolve_platform(device_id).await? {
            MobilePlatform::Android => {
                self.android
                    .stop_recording(device_id, remote_path, host_output)
                    .await
            }
            MobilePlatform::Ios => Err(MobileError::Unsupported(
                "screen recording is currently supported on Android via ADB screenrecord".into(),
            )),
        }
    }
}
