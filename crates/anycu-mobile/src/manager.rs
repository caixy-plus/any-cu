use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anycu_core::{
    LinkedEmulatorWindow, MobileDeviceInfo, MobileEnvironmentStatus, MobilePlatform,
    OfflineEmulatorProfile, WindowInfo,
};
use async_trait::async_trait;
use image::ImageFormat;
use tokio::sync::{Mutex, Notify, RwLock};

use crate::driver::{
    ActiveRecording, DefaultMobileDriver, MobileAppInfo, MobileCrashInfo, MobileDriver,
    MobileError, MobileObserveData, MobileScreenSize,
};
use crate::emulator::{match_emulator_windows, rebase_viewport};
use crate::validation::{
    anycu_mobile_data_dir, atomic_write_bytes, validate_device_id, validate_safe_output_path,
};

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub struct MobileManager {
    driver: Arc<dyn MobileDriver>,
    linked_overrides: RwLock<HashMap<String, LinkedEmulatorWindow>>,
    active_recordings: Mutex<HashMap<String, ActiveRecording>>,
    last_status: Arc<RwLock<Option<MobileEnvironmentStatus>>>,
    refresh_in_flight: Arc<Mutex<Option<Arc<Notify>>>>,
}

impl MobileManager {
    pub fn new(driver: Arc<dyn MobileDriver>) -> Self {
        Self {
            driver,
            linked_overrides: RwLock::new(HashMap::new()),
            active_recordings: Mutex::new(HashMap::new()),
            last_status: Arc::new(RwLock::new(None)),
            refresh_in_flight: Arc::new(Mutex::new(None)),
        }
    }

    pub fn system() -> Self {
        Self::new(Arc::new(DefaultMobileDriver::system()))
    }

    pub fn noop() -> Self {
        Self::new(Arc::new(NoopMobileDriver))
    }

    pub fn driver(&self) -> &Arc<dyn MobileDriver> {
        &self.driver
    }

    /// Probes raw mobile environment status. When `soft_budget` is `Some`, spawns at most one
    /// single-flight refresh task (zero background timers when idle) and returns cached status
    /// if a cold-start `adb` probe exceeds the budget.
    pub async fn probe_raw_environment(
        &self,
        soft_budget: Option<Duration>,
    ) -> MobileEnvironmentStatus {
        let Some(budget) = soft_budget else {
            let fresh = self.driver.environment_status().await;
            *self.last_status.write().await = Some(fresh.clone());
            return fresh;
        };

        let mut in_flight = self.refresh_in_flight.lock().await;
        let notify = if let Some(existing) = in_flight.as_ref() {
            Arc::clone(existing)
        } else {
            let notify = Arc::new(Notify::new());
            *in_flight = Some(Arc::clone(&notify));
            let driver = Arc::clone(&self.driver);
            let cache = Arc::clone(&self.last_status);
            let slot = Arc::clone(&self.refresh_in_flight);
            let notify_task = Arc::clone(&notify);
            tokio::spawn(async move {
                let fresh = driver.environment_status().await;
                *cache.write().await = Some(fresh);
                let mut guard = slot.lock().await;
                if guard.as_ref().is_some_and(|n| Arc::ptr_eq(n, &notify_task)) {
                    *guard = None;
                }
                notify_task.notify_waiters();
            });
            notify
        };

        // Register waiter while still holding `in_flight` so a fast task cannot notify before we listen.
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        drop(in_flight);
        let _ = tokio::time::timeout(budget, notified).await;

        self.last_status
            .read()
            .await
            .clone()
            .unwrap_or_default()
    }

    pub async fn link_environment_windows(
        &self,
        mut status: MobileEnvironmentStatus,
        desktop_windows: &[WindowInfo],
    ) -> MobileEnvironmentStatus {
        let auto_links = match_emulator_windows(&status.devices, desktop_windows);
        let overrides = self.linked_overrides.read().await;

        for dev in &mut status.devices {
            if dev.state != "online" {
                dev.linked_window = None;
                continue;
            }
            if let Some(custom) = overrides.get(&dev.device_id) {
                let mut rebased = custom.clone();
                if let Some(live_win) = desktop_windows
                    .iter()
                    .find(|w| w.target == custom.window_target)
                {
                    rebased.viewport_rect = rebase_viewport(custom, live_win.bounds);
                    rebased.window_bounds = live_win.bounds;
                }
                dev.linked_window = Some(rebased);
            } else if let Some(auto) = auto_links.get(&dev.device_id) {
                dev.linked_window = Some(auto.clone());
            }
        }

        status
    }

    pub async fn discover_environment(
        &self,
        desktop_windows: &[WindowInfo],
    ) -> MobileEnvironmentStatus {
        let status = self.probe_raw_environment(None).await;
        self.link_environment_windows(status, desktop_windows).await
    }

    pub async fn set_linked_window(
        &self,
        device_id: &str,
        linked: Option<LinkedEmulatorWindow>,
    ) -> Result<(), MobileError> {
        let id = validate_device_id(device_id)?;
        let mut guard = self.linked_overrides.write().await;
        match linked {
            Some(win) => {
                guard.insert(id.to_string(), win);
            }
            None => {
                guard.remove(id);
            }
        }
        Ok(())
    }

    pub async fn resolve_linked_window(
        &self,
        device_id: &str,
        devices: &[MobileDeviceInfo],
        desktop_windows: &[WindowInfo],
    ) -> Option<LinkedEmulatorWindow> {
        let id = validate_device_id(device_id).ok()?;
        if let Some(custom) = self.linked_overrides.read().await.get(id).cloned() {
            let mut rebased = custom.clone();
            if let Some(live_win) = desktop_windows
                .iter()
                .find(|w| w.target == custom.window_target)
            {
                rebased.viewport_rect = rebase_viewport(&custom, live_win.bounds);
                rebased.window_bounds = live_win.bounds;
            }
            return Some(rebased);
        }
        match_emulator_windows(devices, desktop_windows).remove(id)
    }

    pub async fn start_recording(
        &self,
        device_id: &str,
        output: Option<&str>,
        time_limit: Option<u64>,
    ) -> Result<ActiveRecording, MobileError> {
        let id = validate_device_id(device_id)?;

        let host_output_path = if let Some(raw_out) = output {
            validate_safe_output_path(raw_out, &["mp4"])?
        } else {
            let base_dir = anycu_mobile_data_dir().unwrap_or_else(std::env::temp_dir);
            let _ = std::fs::create_dir_all(&base_dir);
            let safe_id = id.replace([':', '.'], "_");
            let file_name = format!("anycu_rec_{safe_id}_{}.mp4", now_unix_ms());
            let candidate = base_dir.join(file_name);
            let candidate_str = candidate
                .to_str()
                .ok_or_else(|| MobileError::UnsafePath("non-UTF8 recording path".into()))?;
            validate_safe_output_path(candidate_str, &["mp4"])?
        };

        let mut guard = self.active_recordings.lock().await;
        if guard.contains_key(id) {
            return Err(MobileError::DuplicateRecording(id.to_string()));
        }

        let ts = now_unix_ms();
        let remote_path = format!("/sdcard/anycu_rec_{ts}.mp4");
        self.driver
            .start_recording(id, &remote_path, time_limit)
            .await?;

        let rec = ActiveRecording {
            device_id: id.to_string(),
            remote_path,
            host_output_path,
            started_at_unix_ms: ts,
        };
        guard.insert(id.to_string(), rec.clone());
        Ok(rec)
    }

    pub async fn stop_recording(&self, device_id: &str) -> Result<PathBuf, MobileError> {
        let id = validate_device_id(device_id)?;
        let rec = {
            let mut guard = self.active_recordings.lock().await;
            guard
                .remove(id)
                .ok_or_else(|| MobileError::RecordingNotActive(id.to_string()))?
        };
        self.driver
            .stop_recording(&rec.device_id, &rec.remote_path, &rec.host_output_path)
            .await?;
        Ok(rec.host_output_path)
    }

    pub async fn stop_all_recordings(&self) -> Vec<(String, Result<PathBuf, String>)> {
        let pending: Vec<ActiveRecording> = {
            let mut guard = self.active_recordings.lock().await;
            guard.drain().map(|(_, v)| v).collect()
        };
        let mut results = Vec::with_capacity(pending.len());
        for rec in pending {
            let res = self
                .driver
                .stop_recording(&rec.device_id, &rec.remote_path, &rec.host_output_path)
                .await
                .map(|_| rec.host_output_path.clone())
                .map_err(|e| e.to_string());
            results.push((rec.device_id, res));
        }
        results
    }

    pub async fn active_recording_devices(&self) -> Vec<String> {
        self.active_recordings
            .lock()
            .await
            .keys()
            .cloned()
            .collect()
    }

    pub async fn save_screenshot(
        &self,
        device_id: &str,
        save_to: &str,
        max_size: Option<u32>,
    ) -> Result<PathBuf, MobileError> {
        let id = validate_device_id(device_id)?;
        let dest = validate_safe_output_path(save_to, &["png", "jpg", "jpeg"])?;
        let png_bytes = self.driver.screenshot_png(id).await?;

        let ext = dest
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "png".into());

        let out_bytes = if max_size.is_some() || ext != "png" {
            let mut img = image::load_from_memory(&png_bytes).map_err(|e| {
                MobileError::ParseError(format!("failed to decode mobile screenshot: {e}"))
            })?;
            if let Some(max_dim) = max_size.filter(|&m| m > 0)
                && (img.width() > max_dim || img.height() > max_dim)
            {
                img = img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle);
            }
            let fmt = if ext == "jpg" || ext == "jpeg" {
                ImageFormat::Jpeg
            } else {
                ImageFormat::Png
            };
            let mut buf = Cursor::new(Vec::new());
            img.write_to(&mut buf, fmt).map_err(|e| {
                MobileError::ParseError(format!("failed to encode mobile screenshot: {e}"))
            })?;
            buf.into_inner()
        } else {
            png_bytes
        };

        atomic_write_bytes(&dest, &out_bytes)?;
        Ok(dest)
    }

    pub async fn get_logs(
        &self,
        device_id: &str,
        limit: Option<usize>,
        filter: Option<&[String]>,
        save_to: Option<&str>,
    ) -> Result<Vec<String>, MobileError> {
        let id = validate_device_id(device_id)?;
        let dest = match save_to {
            Some(path) => Some(validate_safe_output_path(path, &["log", "txt"])?),
            None => None,
        };
        let lines = self
            .driver
            .get_logs(id, limit.unwrap_or(200), filter)
            .await?;
        if let Some(path) = dest {
            let joined = lines.join("\n");
            atomic_write_bytes(&path, joined.as_bytes())?;
        }
        Ok(lines)
    }
}

impl Drop for MobileManager {
    fn drop(&mut self) {
        let Ok(mut guard) = self.active_recordings.try_lock() else {
            return;
        };
        if guard.is_empty() {
            return;
        }
        let pending: Vec<ActiveRecording> = guard.drain().map(|(_, v)| v).collect();
        drop(guard);

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let driver = self.driver.clone();
            handle.spawn(async move {
                for rec in pending {
                    if let Err(e) = driver
                        .stop_recording(&rec.device_id, &rec.remote_path, &rec.host_output_path)
                        .await
                    {
                        tracing::warn!(
                            device_id = %rec.device_id,
                            "MobileManager::drop failed to stop active screenrecord: {e}"
                        );
                    }
                }
            });
        }
    }
}

struct NoopMobileDriver;

#[async_trait]
impl MobileDriver for NoopMobileDriver {
    async fn environment_status(&self) -> MobileEnvironmentStatus {
        MobileEnvironmentStatus::default()
    }

    async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> {
        Ok(Vec::new())
    }

    async fn list_offline_emulators(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError> {
        Ok(Vec::new())
    }

    async fn connect(&self, _address: &str) -> Result<String, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn disconnect(&self, _address: &str) -> Result<String, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn launch_emulator(
        &self,
        _name: &str,
        _platform: Option<MobilePlatform>,
        _headless: bool,
    ) -> Result<String, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn get_screen_size(&self, _device_id: &str) -> Result<MobileScreenSize, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn observe(
        &self,
        _device_id: &str,
        _include_tree: bool,
        _include_image: bool,
    ) -> Result<MobileObserveData, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn screenshot_png(&self, _device_id: &str) -> Result<Vec<u8>, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn tap(
        &self,
        _device_id: &str,
        _x: f64,
        _y: f64,
        _count: u8,
        _hold_ms: u64,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn swipe(
        &self,
        _device_id: &str,
        _x1: f64,
        _y1: f64,
        _x2: f64,
        _y2: f64,
        _duration_ms: u64,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn press_button(&self, _device_id: &str, _button: &str) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn type_text(
        &self,
        _device_id: &str,
        _text: &str,
        _submit: bool,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn list_apps(&self, _device_id: &str) -> Result<Vec<MobileAppInfo>, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn foreground_app(&self, _device_id: &str) -> Result<Option<String>, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn launch_app(
        &self,
        _device_id: &str,
        _package_name: &str,
        _locale: Option<&str>,
        _arguments: Option<&[String]>,
        _environment: Option<&BTreeMap<String, String>>,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn terminate_app(&self, _device_id: &str, _package_name: &str) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn clear_app_data(&self, _device_id: &str, _package_name: &str) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn install_app(&self, _device_id: &str, _path: &Path) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn uninstall_app(&self, _device_id: &str, _package_name: &str) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn open_url(&self, _device_id: &str, _url: &str) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn get_orientation(&self, _device_id: &str) -> Result<String, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn set_orientation(
        &self,
        _device_id: &str,
        _orientation: &str,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn fold(
        &self,
        _device_id: &str,
        _posture: Option<&str>,
        _angle: Option<f64>,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn set_location(
        &self,
        _device_id: &str,
        _latitude: Option<f64>,
        _longitude: Option<f64>,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn get_clipboard(&self, _device_id: &str) -> Result<String, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn set_clipboard(&self, _device_id: &str, _text: &str) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn get_logs(
        &self,
        _device_id: &str,
        _limit: usize,
        _filter: Option<&[String]>,
    ) -> Result<Vec<String>, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn list_crashes(&self, _device_id: &str) -> Result<Vec<MobileCrashInfo>, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn get_crash(&self, _device_id: &str, _id: &str) -> Result<String, MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn start_recording(
        &self,
        _device_id: &str,
        _remote_path: &str,
        _time_limit_secs: Option<u64>,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }

    async fn stop_recording(
        &self,
        _device_id: &str,
        _remote_path: &str,
        _host_output: &Path,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported("mobile driver disabled (noop)".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn noop_manager_returns_empty_env_and_unsupported_actions() {
        let mgr = MobileManager::noop();
        let env = mgr.discover_environment(&[]).await;
        assert!(env.devices.is_empty());
        assert!(env.offline_emulators.is_empty());
        assert!(env.adb_path.is_none());
        assert!(mgr.driver().list_devices().await.unwrap().is_empty());
        assert!(matches!(
            mgr.driver().tap("emulator-5554", 10.0, 20.0, 1, 35).await,
            Err(MobileError::Unsupported(_))
        ));
    }

    #[tokio::test]
    async fn probe_raw_environment_respects_soft_budget_and_warms_cache() {
        struct SlowDriver;

        #[async_trait]
        impl MobileDriver for SlowDriver {
            async fn environment_status(&self) -> MobileEnvironmentStatus {
                tokio::time::sleep(Duration::from_millis(200)).await;
                MobileEnvironmentStatus {
                    adb_path: Some("/usr/bin/adb".into()),
                    ..Default::default()
                }
            }
            async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> { Ok(vec![]) }
            async fn list_offline_emulators(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError> { Ok(vec![]) }
            async fn connect(&self, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn disconnect(&self, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn launch_emulator(&self, _: &str, _: Option<MobilePlatform>, _: bool) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_screen_size(&self, _: &str) -> Result<MobileScreenSize, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn observe(&self, _: &str, _: bool, _: bool) -> Result<MobileObserveData, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn screenshot_png(&self, _: &str) -> Result<Vec<u8>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn tap(&self, _: &str, _: f64, _: f64, _: u8, _: u64) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn swipe(&self, _: &str, _: f64, _: f64, _: f64, _: f64, _: u64) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn press_button(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn type_text(&self, _: &str, _: &str, _: bool) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn list_apps(&self, _: &str) -> Result<Vec<MobileAppInfo>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn foreground_app(&self, _: &str) -> Result<Option<String>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn launch_app(&self, _: &str, _: &str, _: Option<&str>, _: Option<&[String]>, _: Option<&BTreeMap<String, String>>) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn terminate_app(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn clear_app_data(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn install_app(&self, _: &str, _: &Path) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn uninstall_app(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn open_url(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_orientation(&self, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn set_orientation(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn fold(&self, _: &str, _: Option<&str>, _: Option<f64>) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn set_location(&self, _: &str, _: Option<f64>, _: Option<f64>) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_clipboard(&self, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn set_clipboard(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_logs(&self, _: &str, _: usize, _: Option<&[String]>) -> Result<Vec<String>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn list_crashes(&self, _: &str) -> Result<Vec<MobileCrashInfo>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_crash(&self, _: &str, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn start_recording(&self, _: &str, _: &str, _: Option<u64>) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn stop_recording(&self, _: &str, _: &str, _: &Path) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
        }

        let mgr = MobileManager::new(Arc::new(SlowDriver));
        let started = std::time::Instant::now();
        let first = mgr.probe_raw_environment(Some(Duration::from_millis(40))).await;
        assert!(started.elapsed() < Duration::from_millis(160));
        assert!(first.adb_path.is_none());

        tokio::time::sleep(Duration::from_millis(240)).await;
        let second = mgr.probe_raw_environment(Some(Duration::from_millis(20))).await;
        assert_eq!(second.adb_path.as_deref(), Some("/usr/bin/adb"));

        // Fast driver (0ms) must return well before a large soft_budget without missed-notify stall.
        struct FastDriver;
        #[async_trait]
        impl MobileDriver for FastDriver {
            async fn environment_status(&self) -> MobileEnvironmentStatus {
                MobileEnvironmentStatus { adb_path: Some("/fast/adb".into()), ..Default::default() }
            }
            async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> { Ok(vec![]) }
            async fn list_offline_emulators(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError> { Ok(vec![]) }
            async fn connect(&self, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn disconnect(&self, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn launch_emulator(&self, _: &str, _: Option<MobilePlatform>, _: bool) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_screen_size(&self, _: &str) -> Result<MobileScreenSize, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn observe(&self, _: &str, _: bool, _: bool) -> Result<MobileObserveData, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn screenshot_png(&self, _: &str) -> Result<Vec<u8>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn tap(&self, _: &str, _: f64, _: f64, _: u8, _: u64) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn swipe(&self, _: &str, _: f64, _: f64, _: f64, _: f64, _: u64) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn press_button(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn type_text(&self, _: &str, _: &str, _: bool) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn list_apps(&self, _: &str) -> Result<Vec<MobileAppInfo>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn foreground_app(&self, _: &str) -> Result<Option<String>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn launch_app(&self, _: &str, _: &str, _: Option<&str>, _: Option<&[String]>, _: Option<&BTreeMap<String, String>>) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn terminate_app(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn clear_app_data(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn install_app(&self, _: &str, _: &Path) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn uninstall_app(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn open_url(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_orientation(&self, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn set_orientation(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn fold(&self, _: &str, _: Option<&str>, _: Option<f64>) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn set_location(&self, _: &str, _: Option<f64>, _: Option<f64>) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_clipboard(&self, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn set_clipboard(&self, _: &str, _: &str) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_logs(&self, _: &str, _: usize, _: Option<&[String]>) -> Result<Vec<String>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn list_crashes(&self, _: &str) -> Result<Vec<MobileCrashInfo>, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn get_crash(&self, _: &str, _: &str) -> Result<String, MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn start_recording(&self, _: &str, _: &str, _: Option<u64>) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
            async fn stop_recording(&self, _: &str, _: &str, _: &Path) -> Result<(), MobileError> { Err(MobileError::Unsupported("".into())) }
        }
        let fast_mgr = MobileManager::new(Arc::new(FastDriver));
        let fast_start = std::time::Instant::now();
        let fast = fast_mgr.probe_raw_environment(Some(Duration::from_millis(500))).await;
        assert_eq!(fast.adb_path.as_deref(), Some("/fast/adb"));
        assert!(fast_start.elapsed() < Duration::from_millis(150));
    }
}
