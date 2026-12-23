use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anycu_core::{
    MobileDeviceInfo, MobilePlatform, OfflineEmulatorProfile,
};
use base64::Engine;
use image::GenericImageView;
use serde_json::{Value, json};
use tokio::sync::RwLock;

use crate::adb::{TIMEOUT_ACTION, TIMEOUT_CAPTURE, TIMEOUT_CONNECT, TIMEOUT_PROBE};
use crate::driver::{
    CommandRunner, MobileAppInfo, MobileCrashInfo, MobileError, MobileObserveData, MobileScreenSize,
};
use crate::tree::parse_wda_source_json;
use crate::validation::{validate_device_id, validate_open_url, validate_package_name};

#[cfg(target_os = "macos")]
use crate::adb::TIMEOUT_INSTALL;
#[cfg(target_os = "macos")]
use crate::validation::validate_safe_input_file;

const DEFAULT_WDA_URL: &str = "http://127.0.0.1:8100";

pub struct WdaClient {
    base_url: String,
    http: reqwest::Client,
    session_id: RwLock<Option<String>>,
}

impl WdaClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT_CAPTURE)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
            session_id: RwLock::new(None),
        }
    }

    pub fn from_env() -> Self {
        let url = std::env::var("ANYCU_WDA_URL").unwrap_or_else(|_| DEFAULT_WDA_URL.to_string());
        Self::new(url)
    }

    async fn get_json(&self, path: &str, timeout: Duration) -> Result<Value, MobileError> {
        let url = format!("{}{path}", self.base_url);
        let resp = self
            .http
            .get(&url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| MobileError::Http(format!("WDA GET {url} failed: {e}")))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MobileError::Http(format!("WDA GET {url} body error: {e}")))?;
        if !status.is_success() {
            return Err(MobileError::Http(format!(
                "WDA GET {url} returned {status}: {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| MobileError::ParseError(format!("WDA invalid JSON: {e}")))
    }

    async fn post_json(
        &self,
        path: &str,
        body: &Value,
        timeout: Duration,
    ) -> Result<Value, MobileError> {
        let url = format!("{}{path}", self.base_url);
        let payload = serde_json::to_vec(body)
            .map_err(|e| MobileError::ParseError(format!("WDA serialize failed: {e}")))?;
        let resp = self
            .http
            .post(&url)
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .body(payload)
            .send()
            .await
            .map_err(|e| MobileError::Http(format!("WDA POST {url} failed: {e}")))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MobileError::Http(format!("WDA POST {url} body error: {e}")))?;
        if !status.is_success() {
            return Err(MobileError::Http(format!(
                "WDA POST {url} returned {status}: {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        if bytes.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| MobileError::ParseError(format!("WDA invalid JSON: {e}")))
    }

    pub async fn status(&self) -> Result<Value, MobileError> {
        self.get_json("/status", TIMEOUT_PROBE).await
    }

    pub async fn ensure_session(&self) -> Result<String, MobileError> {
        if let Some(existing) = self.session_id.read().await.clone() {
            return Ok(existing);
        }
        if let Ok(status) = self.status().await
            && let Some(sid) = status.get("sessionId").and_then(Value::as_str)
            && !sid.is_empty()
        {
            *self.session_id.write().await = Some(sid.to_string());
            return Ok(sid.to_string());
        }
        let created = self
            .post_json("/session", &json!({ "capabilities": {} }), TIMEOUT_CONNECT)
            .await?;
        let sid = created
            .get("sessionId")
            .and_then(Value::as_str)
            .or_else(|| {
                created
                    .get("value")
                    .and_then(|v| v.get("sessionId"))
                    .and_then(Value::as_str)
            })
            .ok_or_else(|| MobileError::ParseError("WDA /session did not return sessionId".into()))?
            .to_string();
        *self.session_id.write().await = Some(sid.clone());
        Ok(sid)
    }

    pub async fn source_json(&self) -> Result<Value, MobileError> {
        self.get_json("/source?format=json", TIMEOUT_CAPTURE).await
    }

    pub async fn screenshot_png(&self) -> Result<Vec<u8>, MobileError> {
        let val = self.get_json("/screenshot", TIMEOUT_CAPTURE).await?;
        let b64 = val
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| MobileError::ParseError("WDA /screenshot missing base64 value".into()))?;
        base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| MobileError::ParseError(format!("WDA /screenshot invalid base64: {e}")))
    }

    pub async fn wda_screen_size(&self) -> Result<MobileScreenSize, MobileError> {
        let sid = self.ensure_session().await?;
        let val = self
            .get_json(&format!("/session/{sid}/window/size"), TIMEOUT_PROBE)
            .await?;
        let v = val.get("value").unwrap_or(&val);
        let width = v.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
        let height = v.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
        if width == 0 || height == 0 {
            return Err(MobileError::ParseError(
                "WDA returned invalid window size".into(),
            ));
        }
        Ok(MobileScreenSize {
            width,
            height,
            density: None,
        })
    }

    pub async fn tap(&self, x: f64, y: f64, hold_ms: u64) -> Result<(), MobileError> {
        let sid = self.ensure_session().await?;
        let actions = json!({
            "actions": [{
                "type": "pointer",
                "id": "finger1",
                "parameters": { "pointerType": "touch" },
                "actions": [
                    { "type": "pointerMove", "duration": 0, "x": x.round() as i64, "y": y.round() as i64 },
                    { "type": "pointerDown", "button": 0 },
                    { "type": "pause", "duration": hold_ms.clamp(20, 10_000) },
                    { "type": "pointerUp", "button": 0 }
                ]
            }]
        });
        self.post_json(&format!("/session/{sid}/actions"), &actions, TIMEOUT_ACTION)
            .await?;
        Ok(())
    }

    pub async fn swipe(
        &self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    ) -> Result<(), MobileError> {
        let sid = self.ensure_session().await?;
        let actions = json!({
            "actions": [{
                "type": "pointer",
                "id": "finger1",
                "parameters": { "pointerType": "touch" },
                "actions": [
                    { "type": "pointerMove", "duration": 0, "x": x1.round() as i64, "y": y1.round() as i64 },
                    { "type": "pointerDown", "button": 0 },
                    { "type": "pointerMove", "duration": duration_ms.clamp(50, 10_000), "x": x2.round() as i64, "y": y2.round() as i64 },
                    { "type": "pointerUp", "button": 0 }
                ]
            }]
        });
        self.post_json(&format!("/session/{sid}/actions"), &actions, TIMEOUT_ACTION)
            .await?;
        Ok(())
    }

    pub async fn type_text(&self, text: &str, submit: bool) -> Result<(), MobileError> {
        let sid = self.ensure_session().await?;
        let mut chars: Vec<String> = text.chars().map(|c| c.to_string()).collect();
        if submit {
            chars.push("\n".to_string());
        }
        self.post_json(
            &format!("/session/{sid}/wda/keys"),
            &json!({ "value": chars }),
            TIMEOUT_ACTION,
        )
        .await?;
        Ok(())
    }

    pub async fn press_button(&self, button: &str) -> Result<(), MobileError> {
        let sid = self.ensure_session().await?;
        let mapped = match button.trim().to_ascii_lowercase().as_str() {
            "home" => "home",
            "volume_up" => "volumeUp",
            "volume_down" => "volumeDown",
            other => {
                return Err(MobileError::InvalidInput(format!(
                    "unsupported WDA hardware button '{other}'"
                )));
            }
        };
        self.post_json(
            &format!("/session/{sid}/wda/pressButton"),
            &json!({ "name": mapped }),
            TIMEOUT_ACTION,
        )
        .await?;
        Ok(())
    }

    pub async fn get_orientation(&self) -> Result<String, MobileError> {
        let sid = self.ensure_session().await?;
        let val = self
            .get_json(&format!("/session/{sid}/orientation"), TIMEOUT_PROBE)
            .await?;
        let raw = val
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("PORTRAIT");
        Ok(raw.to_ascii_lowercase())
    }

    pub async fn set_orientation(&self, orientation: &str) -> Result<(), MobileError> {
        let sid = self.ensure_session().await?;
        let wda_ori = match orientation.trim().to_ascii_lowercase().as_str() {
            "portrait" => "PORTRAIT",
            "landscape" => "LANDSCAPE",
            other => {
                return Err(MobileError::InvalidInput(format!(
                    "invalid iOS orientation '{other}'"
                )));
            }
        };
        self.post_json(
            &format!("/session/{sid}/orientation"),
            &json!({ "orientation": wda_ori }),
            TIMEOUT_ACTION,
        )
        .await?;
        Ok(())
    }
}

pub struct IosBackend {
    #[allow(dead_code)]
    runner: Arc<dyn CommandRunner>,
    wda: WdaClient,
}

impl IosBackend {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            wda: WdaClient::from_env(),
        }
    }

    pub fn simctl_available(&self) -> bool {
        cfg!(target_os = "macos")
    }

    #[cfg(target_os = "macos")]
    async fn run_simctl(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<crate::driver::CommandOutput, MobileError> {
        let mut full_args = Vec::with_capacity(args.len() + 1);
        full_args.push("simctl");
        full_args.extend_from_slice(args);
        let out = self.runner.run("xcrun", &full_args, timeout).await?;
        if out.status_code != 0 {
            return Err(MobileError::CommandFailed {
                cmd: format!("xcrun simctl {}", args.join(" ")),
                code: Some(out.status_code),
                stderr: out.stderr.trim().to_string(),
            });
        }
        Ok(out)
    }

    #[cfg(target_os = "macos")]
    pub async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> {
        let out = self.run_simctl(&["list", "devices", "-j"], TIMEOUT_PROBE).await?;
        let val: Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| MobileError::ParseError(format!("simctl list json error: {e}")))?;
        Ok(parse_simctl_devices(&val, true))
    }

    #[cfg(not(target_os = "macos"))]
    pub async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> {
        Ok(Vec::new())
    }

    #[cfg(target_os = "macos")]
    pub async fn list_offline_simulators(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError> {
        let out = self.run_simctl(&["list", "devices", "-j"], TIMEOUT_PROBE).await?;
        let val: Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| MobileError::ParseError(format!("simctl list json error: {e}")))?;
        Ok(parse_simctl_offline_profiles(&val))
    }

    #[cfg(not(target_os = "macos"))]
    pub async fn list_offline_simulators(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError> {
        Ok(Vec::new())
    }

    #[cfg(target_os = "macos")]
    pub async fn boot_simulator(&self, name: &str) -> Result<String, MobileError> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            return Err(MobileError::InvalidInput(format!(
                "invalid simulator name '{name}'"
            )));
        }
        self.run_simctl(&["boot", trimmed], TIMEOUT_CONNECT).await?;
        let _ = self
            .runner
            .spawn_detached("open", &["-a", "Simulator"])
            .await;
        Ok(format!("Booted iOS Simulator '{trimmed}'"))
    }

    #[cfg(not(target_os = "macos"))]
    pub async fn boot_simulator(&self, _name: &str) -> Result<String, MobileError> {
        Err(MobileError::Unsupported(
            "iOS Simulator is only available on macOS".into(),
        ))
    }

    pub async fn get_screen_size(&self, _device_id: &str) -> Result<MobileScreenSize, MobileError> {
        self.wda.wda_screen_size().await
    }

    pub async fn screenshot_png(&self, device_id: &str) -> Result<Vec<u8>, MobileError> {
        let id = validate_device_id(device_id)?;
        #[cfg(target_os = "macos")]
        {
            let tmp = std::env::temp_dir().join(format!(
                "anycu_sim_{}_{}.png",
                id.replace(':', "_"),
                std::process::id()
            ));
            if let Some(tmp_str) = tmp.to_str()
                && self
                    .run_simctl(&["io", id, "screenshot", tmp_str], TIMEOUT_CAPTURE)
                    .await
                    .is_ok()
            {
                let bytes = std::fs::read(&tmp);
                let _ = std::fs::remove_file(&tmp);
                if let Ok(b) = bytes
                    && !b.is_empty()
                {
                    return Ok(b);
                }
            }
        }
        let _ = id;
        self.wda.screenshot_png().await
    }

    pub async fn observe(
        &self,
        device_id: &str,
        include_tree: bool,
        include_image: bool,
    ) -> Result<MobileObserveData, MobileError> {
        let id = validate_device_id(device_id)?;
        let png_bytes = if include_image {
            Some(self.screenshot_png(id).await?)
        } else {
            None
        };
        let tree = if include_tree {
            match self.wda.source_json().await {
                Ok(val) => parse_wda_source_json(&val, id).ok(),
                Err(_) => None,
            }
        } else {
            None
        };
        let img_dims = png_bytes
            .as_deref()
            .and_then(|b| image::load_from_memory(b).ok())
            .map(|i| i.dimensions());
        let (width, height) = self
            .wda
            .wda_screen_size()
            .await
            .map(|s| (s.width, s.height))
            .ok()
            .or(img_dims)
            .unwrap_or((390, 844));
        Ok(MobileObserveData {
            tree,
            png_bytes,
            width,
            height,
            scale_factor: 1.0,
            display_id: None,
            flag_secure_suspected: false,
        })
    }

    pub async fn tap(
        &self,
        _device_id: &str,
        x: f64,
        y: f64,
        count: u8,
        hold_ms: u64,
    ) -> Result<(), MobileError> {
        for i in 0..count.max(1) {
            self.wda.tap(x, y, hold_ms).await?;
            if i + 1 < count.max(1) {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        }
        Ok(())
    }

    pub async fn swipe(
        &self,
        _device_id: &str,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    ) -> Result<(), MobileError> {
        self.wda.swipe(x1, y1, x2, y2, duration_ms).await
    }

    pub async fn press_button(&self, _device_id: &str, button: &str) -> Result<(), MobileError> {
        self.wda.press_button(button).await
    }

    pub async fn type_text(
        &self,
        _device_id: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), MobileError> {
        self.wda.type_text(text, submit).await
    }

    pub async fn list_apps(&self, device_id: &str) -> Result<Vec<MobileAppInfo>, MobileError> {
        let _id = validate_device_id(device_id)?;
        #[cfg(target_os = "macos")]
        {
            let out = self
                .run_simctl(&["listapps", _id], TIMEOUT_PROBE)
                .await?;
            let text = out.stdout_lossy();
            let mut apps = Vec::new();
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix('"')
                    && let Some((bundle_id, after)) = rest.split_once('"')
                    && after.trim_start().starts_with('=')
                    && bundle_id.contains('.')
                {
                    apps.push(MobileAppInfo {
                        package_name: bundle_id.to_string(),
                        label: None,
                        version: None,
                        is_system: bundle_id.starts_with("com.apple."),
                    });
                }
            }
            return Ok(apps);
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(MobileError::Unsupported(
                "iOS list_apps requires macOS simctl or mobilecli".into(),
            ))
        }
    }

    pub async fn foreground_app(&self, _device_id: &str) -> Result<Option<String>, MobileError> {
        let val = self
            .wda
            .get_json("/wda/activeAppInfo", TIMEOUT_PROBE)
            .await?;
        let bundle = val
            .get("value")
            .and_then(|v| v.get("bundleId"))
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(bundle)
    }

    pub async fn launch_app(
        &self,
        device_id: &str,
        package_name: &str,
        _locale: Option<&str>,
        _arguments: Option<&[String]>,
        _environment: Option<&BTreeMap<String, String>>,
    ) -> Result<(), MobileError> {
        let _id = validate_device_id(device_id)?;
        let _pkg = validate_package_name(package_name)?;
        #[cfg(target_os = "macos")]
        {
            self.run_simctl(&["launch", _id, _pkg], TIMEOUT_ACTION).await?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(MobileError::Unsupported(
                "iOS launch_app requires macOS simctl".into(),
            ))
        }
    }

    pub async fn terminate_app(
        &self,
        device_id: &str,
        package_name: &str,
    ) -> Result<(), MobileError> {
        let _id = validate_device_id(device_id)?;
        let _pkg = validate_package_name(package_name)?;
        #[cfg(target_os = "macos")]
        {
            self.run_simctl(&["terminate", _id, _pkg], TIMEOUT_ACTION)
                .await?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(MobileError::Unsupported(
                "iOS terminate_app requires macOS simctl".into(),
            ))
        }
    }

    pub async fn clear_app_data(
        &self,
        _device_id: &str,
        _package_name: &str,
    ) -> Result<(), MobileError> {
        Err(MobileError::Unsupported(
            "clear_app_data is not supported directly via simctl; reinstall app instead".into(),
        ))
    }

    pub async fn install_app(&self, device_id: &str, path: &Path) -> Result<(), MobileError> {
        let _id = validate_device_id(device_id)?;
        #[cfg(target_os = "macos")]
        {
            let raw = path
                .to_str()
                .ok_or_else(|| MobileError::InvalidInput("non-UTF8 app path".into()))?;
            let safe = validate_safe_input_file(raw, &["app", "ipa", "zip"])?;
            let safe_str = safe
                .to_str()
                .ok_or_else(|| MobileError::InvalidInput("non-UTF8 canonical path".into()))?;
            self.run_simctl(&["install", _id, safe_str], TIMEOUT_INSTALL)
                .await?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Err(MobileError::Unsupported(
                "iOS install_app requires macOS simctl".into(),
            ))
        }
    }

    pub async fn uninstall_app(
        &self,
        device_id: &str,
        package_name: &str,
    ) -> Result<(), MobileError> {
        let _id = validate_device_id(device_id)?;
        let _pkg = validate_package_name(package_name)?;
        #[cfg(target_os = "macos")]
        {
            self.run_simctl(&["uninstall", _id, _pkg], TIMEOUT_ACTION)
                .await?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(MobileError::Unsupported(
                "iOS uninstall_app requires macOS simctl".into(),
            ))
        }
    }

    pub async fn open_url(&self, device_id: &str, url: &str) -> Result<(), MobileError> {
        let _id = validate_device_id(device_id)?;
        let _valid_url = validate_open_url(url)?;
        #[cfg(target_os = "macos")]
        {
            self.run_simctl(&["openurl", _id, _valid_url], TIMEOUT_ACTION)
                .await?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            let sid = self.wda.ensure_session().await?;
            self.wda
                .post_json(
                    &format!("/session/{sid}/url"),
                    &json!({ "url": _valid_url }),
                    TIMEOUT_ACTION,
                )
                .await?;
            Ok(())
        }
    }

    pub async fn get_orientation(&self, _device_id: &str) -> Result<String, MobileError> {
        self.wda.get_orientation().await
    }

    pub async fn set_orientation(
        &self,
        _device_id: &str,
        orientation: &str,
    ) -> Result<(), MobileError> {
        self.wda.set_orientation(orientation).await
    }

    pub async fn set_location(
        &self,
        device_id: &str,
        latitude: Option<f64>,
        longitude: Option<f64>,
    ) -> Result<(), MobileError> {
        let _id = validate_device_id(device_id)?;
        let (Some(lat), Some(lon)) = (latitude, longitude) else {
            return Err(MobileError::InvalidInput(
                "set_location requires latitude and longitude".into(),
            ));
        };
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
        {
            return Err(MobileError::InvalidInput(
                "invalid latitude/longitude coordinates".into(),
            ));
        }
        #[cfg(target_os = "macos")]
        {
            let coords = format!("{lat},{lon}");
            self.run_simctl(&["location", _id, "set", &coords], TIMEOUT_ACTION)
                .await?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(MobileError::Unsupported(
                "iOS set_location requires macOS simctl".into(),
            ))
        }
    }

    pub async fn get_logs(
        &self,
        device_id: &str,
        limit: usize,
        filter: Option<&[String]>,
    ) -> Result<Vec<String>, MobileError> {
        let _id = validate_device_id(device_id)?;
        #[cfg(target_os = "macos")]
        {
            let out = self
                .run_simctl(
                    &["spawn", _id, "log", "show", "--last", "2m", "--style", "compact"],
                    TIMEOUT_CAPTURE,
                )
                .await?;
            let text = out.stdout_lossy();
            let mut lines: Vec<String> = text
                .lines()
                .filter(|line| {
                    filter.is_none_or(|fs| {
                        fs.is_empty()
                            || fs
                                .iter()
                                .any(|f| line.to_ascii_lowercase().contains(&f.to_ascii_lowercase()))
                    })
                })
                .map(str::to_string)
                .collect();
            let clamped = limit.clamp(1, 5000);
            if lines.len() > clamped {
                lines.drain(0..lines.len() - clamped);
            }
            return Ok(lines);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (limit, filter);
            Err(MobileError::Unsupported(
                "iOS get_logs requires macOS simctl".into(),
            ))
        }
    }

    pub async fn list_crashes(&self, _device_id: &str) -> Result<Vec<MobileCrashInfo>, MobileError> {
        Ok(Vec::new())
    }

    pub async fn get_crash(&self, _device_id: &str, id: &str) -> Result<String, MobileError> {
        Err(MobileError::InvalidInput(format!(
            "iOS crash report '{id}' not found"
        )))
    }
}

pub fn parse_simctl_devices(val: &Value, booted_only: bool) -> Vec<MobileDeviceInfo> {
    let mut out = Vec::new();
    let Some(runtimes) = val.get("devices").and_then(Value::as_object) else {
        return out;
    };
    for (runtime, arr) in runtimes {
        let os_version = runtime
            .rsplit('.')
            .next()
            .unwrap_or(runtime)
            .replace("iOS-", "iOS ")
            .replace('-', ".");
        let Some(list) = arr.as_array() else {
            continue;
        };
        for item in list {
            let state_raw = item.get("state").and_then(Value::as_str).unwrap_or("");
            if booted_only && state_raw != "Booted" {
                continue;
            }
            let Some(udid) = item.get("udid").and_then(Value::as_str) else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(udid)
                .to_string();
            let state = if state_raw == "Booted" {
                "online".to_string()
            } else {
                "offline".to_string()
            };
            out.push(MobileDeviceInfo {
                device_id: udid.to_string(),
                name,
                platform: MobilePlatform::Ios,
                device_type: anycu_core::MobileDeviceType::Simulator,
                os_version: os_version.clone(),
                state,
                screen_size: None,
                linked_window: None,
            });
        }
    }
    out
}

pub fn parse_simctl_offline_profiles(val: &Value) -> Vec<OfflineEmulatorProfile> {
    let mut out = Vec::new();
    let Some(runtimes) = val.get("devices").and_then(Value::as_object) else {
        return out;
    };
    for arr in runtimes.values().filter_map(Value::as_array) {
        for item in arr {
            let is_avail = item
                .get("isAvailable")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let state = item.get("state").and_then(Value::as_str).unwrap_or("");
            if !is_avail || state == "Booted" {
                continue;
            }
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                out.push(OfflineEmulatorProfile {
                    name: name.to_string(),
                    platform: MobilePlatform::Ios,
                    emulator_kind: anycu_core::EmulatorKind::IosSimulator,
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simctl_devices_json() {
        let json = json!({
            "devices": {
                "com.apple.CoreSimulator.SimRuntime.iOS-17-5": [
                    {
                        "udid": "11111111-2222-3333-4444-555555555555",
                        "name": "iPhone 15 Pro",
                        "state": "Booted",
                        "isAvailable": true
                    },
                    {
                        "udid": "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE",
                        "name": "iPhone 14",
                        "state": "Shutdown",
                        "isAvailable": true
                    }
                ]
            }
        });
        let booted = parse_simctl_devices(&json, true);
        assert_eq!(booted.len(), 1);
        assert_eq!(booted[0].name, "iPhone 15 Pro");
        assert_eq!(booted[0].os_version, "iOS 17.5");

        let offline = parse_simctl_offline_profiles(&json);
        assert_eq!(offline.len(), 1);
        assert_eq!(offline[0].name, "iPhone 14");
    }
}
