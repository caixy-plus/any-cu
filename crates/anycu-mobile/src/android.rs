use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anycu_core::{MobileDeviceInfo, MobilePlatform, OfflineEmulatorProfile};
use base64::Engine;
use image::GenericImageView;

use crate::adb::{
    AdbClient, TIMEOUT_ACTION, TIMEOUT_CAPTURE, TIMEOUT_CONNECT, TIMEOUT_INSTALL, TIMEOUT_PROBE,
    parse_adb_devices_l, parse_avd_list, parse_wm_density, parse_wm_size,
};
use crate::driver::{
    MobileAppInfo, MobileCrashInfo, MobileError, MobileObserveData, MobileScreenSize,
};
use crate::tree::{extract_uiautomator_xml, parse_uiautomator_xml};
use crate::validation::{
    escape_adb_shell_text, validate_avd_name, validate_connect_address, validate_device_id,
    validate_locale, validate_open_url, validate_package_name, validate_safe_input_file,
};

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

pub struct AndroidBackend {
    adb: AdbClient,
}

impl AndroidBackend {
    pub fn new(adb: AdbClient) -> Self {
        Self { adb }
    }

    pub fn adb(&self) -> &AdbClient {
        &self.adb
    }

    pub async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> {
        let out = self.adb.run_adb(&["devices", "-l"], TIMEOUT_PROBE).await?;
        let entries = parse_adb_devices_l(&out.stdout_lossy());

        let mut devices = Vec::with_capacity(entries.len());
        for entry in entries {
            let device_type = entry.inferred_device_type();
            if entry.state != "online" {
                // Skip getprop / wm size / detail probes for offline or unauthorized devices.
                devices.push(MobileDeviceInfo {
                    name: entry.model.clone().unwrap_or_else(|| entry.serial.clone()),
                    device_id: entry.serial,
                    platform: MobilePlatform::Android,
                    device_type,
                    os_version: String::new(),
                    state: entry.state,
                    screen_size: None,
                    linked_window: None,
                });
                continue;
            }

            let serial = entry.serial.as_str();
            let (avd_res, model_res, release_res, size_res) = tokio::join!(
                self.getprop(serial, "ro.boot.qemu.avd_name"),
                self.getprop(serial, "ro.product.model"),
                self.getprop(serial, "ro.build.version.release"),
                self.adb.run_adb_device(serial, &["shell", "wm", "size"], TIMEOUT_PROBE),
            );

            let avd_name = avd_res.filter(|s| !s.is_empty());
            let model = model_res.filter(|s| !s.is_empty()).or(entry.model.clone());
            let name = match (avd_name, model) {
                (Some(avd), Some(m)) if avd != m => format!("{avd} ({m})"),
                (Some(avd), _) => avd,
                (None, Some(m)) => m,
                (None, None) => entry.serial.clone(),
            };
            let os_version = release_res.unwrap_or_default();
            let screen_size = size_res
                .ok()
                .and_then(|o| parse_wm_size(&o.stdout_lossy()));

            devices.push(MobileDeviceInfo {
                device_id: entry.serial,
                name,
                platform: MobilePlatform::Android,
                device_type,
                os_version,
                state: "online".into(),
                screen_size,
                linked_window: None,
            });
        }
        Ok(devices)
    }

    async fn getprop(&self, serial: &str, key: &str) -> Option<String> {
        let out = self
            .adb
            .run_adb_device(serial, &["shell", "getprop", key], TIMEOUT_PROBE)
            .await
            .ok()?;
        let val = out.stdout_lossy().trim().to_string();
        (!val.is_empty()).then_some(val)
    }

    pub async fn list_offline_avds(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError> {
        let out = self
            .adb
            .run_emulator(&["-list-avds"], TIMEOUT_PROBE)
            .await?;
        Ok(parse_avd_list(&out.stdout_lossy()))
    }

    pub async fn connect(&self, address: &str) -> Result<String, MobileError> {
        let addr = validate_connect_address(address)?;
        let out = self
            .adb
            .run_adb(&["connect", addr], TIMEOUT_CONNECT)
            .await?;
        let text = out.stdout_lossy().trim().to_string();
        let lower = text.to_ascii_lowercase();
        if lower.contains("unable to connect")
            || lower.contains("cannot connect")
            || lower.contains("failed to connect")
        {
            return Err(MobileError::CommandFailed {
                cmd: format!("adb connect {addr}"),
                code: Some(out.status_code),
                stderr: text,
            });
        }
        Ok(text)
    }

    pub async fn disconnect(&self, address: &str) -> Result<String, MobileError> {
        let addr = validate_connect_address(address)?;
        let out = self
            .adb
            .run_adb(&["disconnect", addr], TIMEOUT_CONNECT)
            .await?;
        Ok(out.stdout_lossy().trim().to_string())
    }

    pub async fn launch_avd(&self, name: &str, headless: bool) -> Result<String, MobileError> {
        let avd = validate_avd_name(name)?;
        let mut args = vec!["-avd", avd, "-no-boot-anim"];
        if headless {
            args.push("-no-window");
        }
        let pid = self.adb.spawn_emulator_detached(&args).await?;
        Ok(format!("Launched Android AVD '{avd}' (pid={pid})"))
    }

    pub async fn get_screen_size(&self, device_id: &str) -> Result<MobileScreenSize, MobileError> {
        let serial = validate_device_id(device_id)?;
        let (size_out, density_out) = tokio::join!(
            self.adb
                .run_adb_device(serial, &["shell", "wm", "size"], TIMEOUT_PROBE),
            self.adb
                .run_adb_device(serial, &["shell", "wm", "density"], TIMEOUT_PROBE),
        );
        let (width, height) = size_out
            .ok()
            .and_then(|o| parse_wm_size(&o.stdout_lossy()))
            .ok_or_else(|| {
                MobileError::ParseError(format!(
                    "could not determine screen size for '{serial}'"
                ))
            })?;
        let density = density_out
            .ok()
            .and_then(|o| parse_wm_density(&o.stdout_lossy()));
        Ok(MobileScreenSize {
            width,
            height,
            density,
        })
    }

    async fn select_display_id(&self, serial: &str) -> Option<String> {
        let out = self
            .adb
            .run_adb_device(
                serial,
                &["shell", "dumpsys", "SurfaceFlinger", "--display-id"],
                TIMEOUT_PROBE,
            )
            .await
            .ok()?;
        let text = out.stdout_lossy();
        let ids: Vec<&str> = text
            .lines()
            .filter_map(|line| {
                let trimmed = line.trim();
                let rest = trimmed.strip_prefix("Display ")?;
                let id = rest.split([' ', '(']).next()?.trim();
                (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
            })
            .collect();
        if ids.len() > 1 {
            ids.first().map(|s| (*s).to_string())
        } else {
            None
        }
    }

    pub async fn screenshot_png(&self, device_id: &str) -> Result<Vec<u8>, MobileError> {
        let serial = validate_device_id(device_id)?;
        let display_id = self.select_display_id(serial).await;
        let out = match display_id.as_deref() {
            Some(d) => {
                self.adb
                    .run_adb_device(
                        serial,
                        &["exec-out", "screencap", "-p", "-d", d],
                        TIMEOUT_CAPTURE,
                    )
                    .await?
            }
            None => {
                self.adb
                    .run_adb_device(serial, &["exec-out", "screencap", "-p"], TIMEOUT_CAPTURE)
                    .await?
            }
        };
        if !out.stdout.starts_with(PNG_MAGIC) {
            return Err(MobileError::CommandFailed {
                cmd: "adb exec-out screencap -p".into(),
                code: Some(out.status_code),
                stderr: "screencap returned empty or non-PNG output (possible FLAG_SECURE)".into(),
            });
        }
        Ok(out.stdout)
    }

    async fn dump_uiautomator_xml(&self, serial: &str) -> Result<String, MobileError> {
        for attempt in 0..2 {
            if let Ok(out) = self
                .adb
                .run_adb_device_raw(
                    serial,
                    &["exec-out", "uiautomator", "dump", "/dev/tty"],
                    TIMEOUT_CAPTURE,
                )
                .await
            {
                let text = out.stdout_lossy();
                if text.contains("null root node returned") && attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    continue;
                }
                if let Some(xml) = extract_uiautomator_xml(&text) {
                    return Ok(xml.to_string());
                }
            }
        }

        // Fallback to device temp file if /dev/tty streaming failed or was truncated
        let tmp_remote = "/data/local/tmp/anycu_uidump.xml";
        let dump_res = self
            .adb
            .run_adb_device(
                serial,
                &["shell", "uiautomator", "dump", tmp_remote],
                TIMEOUT_CAPTURE,
            )
            .await;
        if let Err(err) = dump_res {
            let _ = self
                .adb
                .run_adb_device_raw(serial, &["shell", "rm", "-f", tmp_remote], TIMEOUT_PROBE)
                .await;
            return Err(err);
        }

        let cat_res = self
            .adb
            .run_adb_device(serial, &["exec-out", "cat", tmp_remote], TIMEOUT_CAPTURE)
            .await;
        let _ = self
            .adb
            .run_adb_device_raw(serial, &["shell", "rm", "-f", tmp_remote], TIMEOUT_PROBE)
            .await;
        let cat_out = cat_res?;
        let text = cat_out.stdout_lossy();
        extract_uiautomator_xml(&text)
            .map(str::to_string)
            .ok_or_else(|| {
                MobileError::ParseError("UIAutomator temp dump did not contain <hierarchy>".into())
            })
    }

    pub async fn observe(
        &self,
        device_id: &str,
        include_tree: bool,
        include_image: bool,
    ) -> Result<MobileObserveData, MobileError> {
        let serial = validate_device_id(device_id)?;
        let display_id = self.select_display_id(serial).await;
        let screen_size = self.get_screen_size(serial).await.ok();

        let mut png_bytes: Option<Vec<u8>> = None;
        let mut flag_secure_suspected = false;
        let mut img_dims = None;

        if include_image {
            match self.screenshot_png(serial).await {
                Ok(bytes) => {
                    if let Ok(img) = image::load_from_memory(&bytes) {
                        img_dims = Some(img.dimensions());
                    }
                    png_bytes = Some(bytes);
                }
                Err(MobileError::CommandFailed { .. }) => {
                    flag_secure_suspected = true;
                }
                Err(e) => return Err(e),
            }
        }

        let tree = if include_tree {
            match self.dump_uiautomator_xml(serial).await {
                Ok(xml) => parse_uiautomator_xml(&xml, serial).ok(),
                Err(_) => None,
            }
        } else {
            None
        };

        let (width, height) = img_dims
            .or_else(|| screen_size.as_ref().map(|s| (s.width, s.height)))
            .unwrap_or((1080, 1920));

        Ok(MobileObserveData {
            tree,
            png_bytes,
            width,
            height,
            scale_factor: 1.0,
            display_id,
            flag_secure_suspected,
        })
    }

    pub async fn tap(
        &self,
        device_id: &str,
        x: f64,
        y: f64,
        count: u8,
        hold_ms: u64,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let xi = x.round() as i64;
        let yi = y.round() as i64;
        let xs = xi.to_string();
        let ys = yi.to_string();

        if hold_ms > 250 {
            let dur = hold_ms.clamp(250, 10_000).to_string();
            self.adb
                .run_adb_device(
                    serial,
                    &["shell", "input", "swipe", &xs, &ys, &xs, &ys, &dur],
                    TIMEOUT_ACTION,
                )
                .await?;
            return Ok(());
        }

        let taps = count.max(1);
        for i in 0..taps {
            self.adb
                .run_adb_device(serial, &["shell", "input", "tap", &xs, &ys], TIMEOUT_ACTION)
                .await?;
            if i + 1 < taps {
                tokio::time::sleep(Duration::from_millis(55)).await;
            }
        }
        Ok(())
    }

    pub async fn swipe(
        &self,
        device_id: &str,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let x1s = (x1.round() as i64).to_string();
        let y1s = (y1.round() as i64).to_string();
        let x2s = (x2.round() as i64).to_string();
        let y2s = (y2.round() as i64).to_string();
        let dur = duration_ms.clamp(50, 10_000).to_string();
        self.adb
            .run_adb_device(
                serial,
                &["shell", "input", "swipe", &x1s, &y1s, &x2s, &y2s, &dur],
                TIMEOUT_ACTION,
            )
            .await?;
        Ok(())
    }

    pub async fn press_button(&self, device_id: &str, button: &str) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let keycode = map_android_button_to_keycode(button)?;
        self.adb
            .run_adb_device(
                serial,
                &["shell", "input", "keyevent", &keycode],
                TIMEOUT_ACTION,
            )
            .await?;
        Ok(())
    }

    pub async fn type_text(
        &self,
        device_id: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        match escape_adb_shell_text(text) {
            Ok(escaped) => {
                if !escaped.is_empty() {
                    self.adb
                        .run_adb_device(
                            serial,
                            &["shell", "input", "text", &escaped],
                            TIMEOUT_ACTION,
                        )
                        .await?;
                }
            }
            Err(non_ascii_err) => {
                // Check if ADBKeyboard IME helper is installed for Unicode text broadcast
                let pkgs_out = self
                    .adb
                    .run_adb_device(
                        serial,
                        &["shell", "pm", "list", "packages", "com.android.adbkeyboard"],
                        TIMEOUT_PROBE,
                    )
                    .await
                    .ok();
                let has_adb_kb = pkgs_out
                    .as_ref()
                    .is_some_and(|o| o.stdout_lossy().contains("com.android.adbkeyboard"));
                if has_adb_kb {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
                    self.adb
                        .run_adb_device(
                            serial,
                            &[
                                "shell",
                                "am",
                                "broadcast",
                                "-a",
                                "ADB_INPUT_B64",
                                "--es",
                                "msg",
                                &b64,
                            ],
                            TIMEOUT_ACTION,
                        )
                        .await?;
                } else {
                    return Err(non_ascii_err);
                }
            }
        }

        if submit {
            self.adb
                .run_adb_device(
                    serial,
                    &["shell", "input", "keyevent", "KEYCODE_ENTER"],
                    TIMEOUT_ACTION,
                )
                .await?;
        }
        Ok(())
    }

    pub async fn list_apps(&self, device_id: &str) -> Result<Vec<MobileAppInfo>, MobileError> {
        let serial = validate_device_id(device_id)?;
        let (all_out, sys_out) = tokio::join!(
            self.adb
                .run_adb_device(serial, &["shell", "pm", "list", "packages"], TIMEOUT_ACTION),
            self.adb
                .run_adb_device(serial, &["shell", "pm", "list", "packages", "-s"], TIMEOUT_ACTION),
        );
        let all_stdout = all_out?.stdout_lossy();
        let sys_set: std::collections::HashSet<String> = sys_out
            .ok()
            .map(|o| parse_pm_list_packages(&o.stdout_lossy()).into_iter().collect())
            .unwrap_or_default();

        let apps = parse_pm_list_packages(&all_stdout)
            .into_iter()
            .map(|pkg| MobileAppInfo {
                is_system: sys_set.contains(&pkg),
                package_name: pkg,
                label: None,
                version: None,
            })
            .collect();
        Ok(apps)
    }

    pub async fn foreground_app(&self, device_id: &str) -> Result<Option<String>, MobileError> {
        let serial = validate_device_id(device_id)?;
        if let Ok(out) = self
            .adb
            .run_adb_device(
                serial,
                &["shell", "dumpsys", "window", "displays"],
                TIMEOUT_PROBE,
            )
            .await
            && let Some(pkg) = parse_foreground_package(&out.stdout_lossy())
        {
            return Ok(Some(pkg));
        }
        let out = self
            .adb
            .run_adb_device(
                serial,
                &["shell", "dumpsys", "activity", "activities"],
                TIMEOUT_PROBE,
            )
            .await?;
        Ok(parse_foreground_package(&out.stdout_lossy()))
    }

    pub async fn launch_app(
        &self,
        device_id: &str,
        package_name: &str,
        locale: Option<&str>,
        _arguments: Option<&[String]>,
        _environment: Option<&BTreeMap<String, String>>,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let pkg = validate_package_name(package_name)?;
        if let Some(loc) = locale {
            let _ = validate_locale(loc)?;
        }
        self.adb
            .run_adb_device(
                serial,
                &[
                    "shell",
                    "monkey",
                    "-p",
                    pkg,
                    "-c",
                    "android.intent.category.LAUNCHER",
                    "1",
                ],
                TIMEOUT_ACTION,
            )
            .await?;
        Ok(())
    }

    pub async fn terminate_app(
        &self,
        device_id: &str,
        package_name: &str,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let pkg = validate_package_name(package_name)?;
        self.adb
            .run_adb_device(serial, &["shell", "am", "force-stop", pkg], TIMEOUT_ACTION)
            .await?;
        Ok(())
    }

    pub async fn clear_app_data(
        &self,
        device_id: &str,
        package_name: &str,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let pkg = validate_package_name(package_name)?;
        self.adb
            .run_adb_device(serial, &["shell", "pm", "clear", pkg], TIMEOUT_ACTION)
            .await?;
        Ok(())
    }

    pub async fn install_app(&self, device_id: &str, path: &Path) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let raw = path
            .to_str()
            .ok_or_else(|| MobileError::InvalidInput("non-UTF8 package path".into()))?;
        let safe_path = validate_safe_input_file(raw, &["apk", "aab"])?;
        let safe_str = safe_path
            .to_str()
            .ok_or_else(|| MobileError::InvalidInput("non-UTF8 canonical path".into()))?;
        self.adb
            .run_adb_device(serial, &["install", "-r", safe_str], TIMEOUT_INSTALL)
            .await?;
        Ok(())
    }

    pub async fn uninstall_app(
        &self,
        device_id: &str,
        package_name: &str,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let pkg = validate_package_name(package_name)?;
        self.adb
            .run_adb_device(serial, &["uninstall", pkg], TIMEOUT_ACTION)
            .await?;
        Ok(())
    }

    pub async fn open_url(&self, device_id: &str, url: &str) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let valid_url = validate_open_url(url)?;
        let quoted_url = quote_adb_shell_arg(valid_url);
        self.adb
            .run_adb_device(
                serial,
                &[
                    "shell",
                    "am",
                    "start",
                    "-a",
                    "android.intent.action.VIEW",
                    "-d",
                    &quoted_url,
                ],
                TIMEOUT_ACTION,
            )
            .await?;
        Ok(())
    }

    pub async fn get_orientation(&self, device_id: &str) -> Result<String, MobileError> {
        let serial = validate_device_id(device_id)?;
        let out = self
            .adb
            .run_adb_device(
                serial,
                &["shell", "settings", "get", "system", "user_rotation"],
                TIMEOUT_PROBE,
            )
            .await?;
        let rot = out.stdout_lossy().trim().to_string();
        let orientation = match rot.as_str() {
            "1" | "3" => "landscape",
            _ => "portrait",
        };
        Ok(orientation.to_string())
    }

    pub async fn set_orientation(
        &self,
        device_id: &str,
        orientation: &str,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let val = match orientation.trim().to_ascii_lowercase().as_str() {
            "portrait" | "0" => "0",
            "landscape" | "1" => "1",
            "portrait_upside_down" | "2" => "2",
            "landscape_left" | "3" => "3",
            other => {
                return Err(MobileError::InvalidInput(format!(
                    "invalid orientation '{other}': expected portrait or landscape"
                )));
            }
        };
        self.adb
            .run_adb_device(
                serial,
                &["shell", "settings", "put", "system", "accelerometer_rotation", "0"],
                TIMEOUT_ACTION,
            )
            .await?;
        self.adb
            .run_adb_device(
                serial,
                &["shell", "settings", "put", "system", "user_rotation", val],
                TIMEOUT_ACTION,
            )
            .await?;
        Ok(())
    }

    pub async fn fold(
        &self,
        device_id: &str,
        posture: Option<&str>,
        angle: Option<f64>,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let state_id = if let Some(p) = posture {
            match p.trim().to_ascii_lowercase().as_str() {
                "closed" | "folded" | "0" => "0",
                "half_opened" | "half-opened" | "tent" | "1" => "1",
                "opened" | "open" | "flat" | "2" | "3" => "2",
                other => {
                    return Err(MobileError::InvalidInput(format!(
                        "invalid fold posture '{other}'"
                    )));
                }
            }
        } else if let Some(deg) = angle {
            if !deg.is_finite() {
                return Err(MobileError::InvalidInput("angle must be finite".into()));
            }
            if deg < 45.0 {
                "0"
            } else if deg < 155.0 {
                "1"
            } else {
                "2"
            }
        } else {
            return Err(MobileError::InvalidInput(
                "fold requires posture or angle".into(),
            ));
        };
        self.adb
            .run_adb_device(
                serial,
                &["shell", "cmd", "device_state", "state", state_id],
                TIMEOUT_ACTION,
            )
            .await?;
        Ok(())
    }

    pub async fn set_location(
        &self,
        device_id: &str,
        latitude: Option<f64>,
        longitude: Option<f64>,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let (Some(lat), Some(lon)) = (latitude, longitude) else {
            return Err(MobileError::InvalidInput(
                "set_location requires both latitude and longitude".into(),
            ));
        };
        if !lat.is_finite() || !lon.is_finite() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return Err(MobileError::InvalidInput(
                "invalid latitude/longitude coordinates".into(),
            ));
        }
        let lon_s = lon.to_string();
        let lat_s = lat.to_string();
        self.adb
            .run_adb_device(serial, &["emu", "geo", "fix", &lon_s, &lat_s], TIMEOUT_ACTION)
            .await?;
        Ok(())
    }

    pub async fn get_clipboard(&self, device_id: &str) -> Result<String, MobileError> {
        let serial = validate_device_id(device_id)?;
        let out = self
            .adb
            .run_adb_device(serial, &["shell", "cmd", "clipboard", "get"], TIMEOUT_PROBE)
            .await?;
        Ok(out.stdout_lossy().trim().to_string())
    }

    pub async fn set_clipboard(&self, device_id: &str, text: &str) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        if text.contains('\0') {
            return Err(MobileError::InvalidInput(
                "clipboard text cannot contain NUL bytes".into(),
            ));
        }
        let quoted_text = quote_adb_shell_arg(text);
        self.adb
            .run_adb_device(
                serial,
                &["shell", "cmd", "clipboard", "set", &quoted_text],
                TIMEOUT_ACTION,
            )
            .await?;
        Ok(())
    }

    pub async fn get_logs(
        &self,
        device_id: &str,
        limit: usize,
        filter: Option<&[String]>,
    ) -> Result<Vec<String>, MobileError> {
        let serial = validate_device_id(device_id)?;
        let clamped = limit.clamp(1, 5000);
        let tail_arg = clamped.to_string();
        let out = self
            .adb
            .run_adb_device(
                serial,
                &["logcat", "-d", "-t", &tail_arg],
                TIMEOUT_CAPTURE,
            )
            .await?;
        let text = out.stdout_lossy();
        let lines: Vec<String> = text
            .lines()
            .filter(|line| {
                let Some(filters) = filter else {
                    return true;
                };
                if filters.is_empty() {
                    return true;
                }
                let lc = line.to_ascii_lowercase();
                filters.iter().any(|f| lc.contains(&f.to_ascii_lowercase()))
            })
            .map(str::to_string)
            .collect();
        Ok(lines)
    }

    pub async fn list_crashes(&self, device_id: &str) -> Result<Vec<MobileCrashInfo>, MobileError> {
        let serial = validate_device_id(device_id)?;
        let out = self
            .adb
            .run_adb_device(serial, &["shell", "dumpsys", "dropbox"], TIMEOUT_CAPTURE)
            .await?;
        Ok(parse_dropbox_crashes(&out.stdout_lossy()))
    }

    pub async fn get_crash(&self, device_id: &str, id: &str) -> Result<String, MobileError> {
        let serial = validate_device_id(device_id)?;
        let clean_id = id.trim();
        if clean_id.is_empty()
            || clean_id.len() > 128
            || !clean_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '@'))
        {
            return Err(MobileError::InvalidInput(format!(
                "invalid crash id '{id}'"
            )));
        }
        let out = self
            .adb
            .run_adb_device(
                serial,
                &["shell", "dumpsys", "dropbox", "--print", clean_id],
                TIMEOUT_CAPTURE,
            )
            .await?;
        Ok(out.stdout_lossy())
    }

    pub async fn start_recording(
        &self,
        device_id: &str,
        remote_path: &str,
        time_limit_secs: Option<u64>,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;
        let mut args = vec!["shell", "screenrecord"];
        let limit_str;
        if let Some(secs) = time_limit_secs {
            let clamped = secs.clamp(1, 180);
            limit_str = clamped.to_string();
            args.push("--time-limit");
            args.push(&limit_str);
        }
        args.push(remote_path);
        let _pid = self.adb.spawn_adb_device_detached(serial, &args).await?;
        Ok(())
    }

    pub async fn stop_recording(
        &self,
        device_id: &str,
        remote_path: &str,
        host_output: &Path,
    ) -> Result<(), MobileError> {
        let serial = validate_device_id(device_id)?;

        // Cross-OS graceful SIGINT on device so MP4 moov atom flushes cleanly.
        let pkill_res = self
            .adb
            .run_adb_device_raw(
                serial,
                &["shell", "pkill", "-INT", "screenrecord"],
                TIMEOUT_PROBE,
            )
            .await;

        let pkill_ok = pkill_res.as_ref().is_ok_and(|o| o.status_code == 0);
        if !pkill_ok
            && let Ok(pid_out) = self
                .adb
                .run_adb_device_raw(serial, &["shell", "pidof", "screenrecord"], TIMEOUT_PROBE)
                .await
        {
            for pid in pid_out.stdout_lossy().split_whitespace() {
                if pid.bytes().all(|b| b.is_ascii_digit()) {
                    let _ = self
                        .adb
                        .run_adb_device_raw(serial, &["shell", "kill", "-2", pid], TIMEOUT_PROBE)
                        .await;
                }
            }
        }

        // Wait up to 5 seconds for remote screenrecord process to flush & exit.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let check = self
                .adb
                .run_adb_device_raw(serial, &["shell", "pidof", "screenrecord"], TIMEOUT_PROBE)
                .await;
            match check {
                Ok(out) if out.stdout_lossy().trim().is_empty() || out.status_code != 0 => break,
                Err(_) => break,
                _ => {}
            }
        }

        let parent = host_output.parent().ok_or_else(|| {
            MobileError::UnsafePath("recording output missing parent directory".into())
        })?;
        let fname = host_output
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                MobileError::UnsafePath("recording output missing file name".into())
            })?;
        let tmp_host = parent.join(format!(".{fname}.tmp.{}", std::process::id()));
        let tmp_str = tmp_host
            .to_str()
            .ok_or_else(|| MobileError::UnsafePath("non-UTF8 temp output path".into()))?;

        let pull_res = self
            .adb
            .run_adb_device(serial, &["pull", remote_path, tmp_str], Duration::from_secs(30))
            .await;

        // Always attempt remote cleanup
        let _ = self
            .adb
            .run_adb_device_raw(serial, &["shell", "rm", "-f", remote_path], TIMEOUT_PROBE)
            .await;

        pull_res?;
        if let Err(e) = std::fs::rename(&tmp_host, host_output) {
            let _ = std::fs::remove_file(&tmp_host);
            return Err(MobileError::Io(e));
        }
        Ok(())
    }
}

pub fn quote_adb_shell_arg(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

pub fn map_android_button_to_keycode(button: &str) -> Result<String, MobileError> {
    let trimmed = button.trim();
    if trimmed.is_empty() {
        return Err(MobileError::InvalidInput("button cannot be empty".into()));
    }
    let lower = trimmed.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "home" => "KEYCODE_HOME",
        "back" => "KEYCODE_BACK",
        "recents" | "overview" | "app_switch" => "KEYCODE_APP_SWITCH",
        "enter" | "return" => "KEYCODE_ENTER",
        "backspace" | "del" | "delete" => "KEYCODE_DEL",
        "volume_up" => "KEYCODE_VOLUME_UP",
        "volume_down" => "KEYCODE_VOLUME_DOWN",
        "power" => "KEYCODE_POWER",
        "menu" => "KEYCODE_MENU",
        "search" => "KEYCODE_SEARCH",
        "tab" => "KEYCODE_TAB",
        "escape" | "esc" => "KEYCODE_ESCAPE",
        "space" => "KEYCODE_SPACE",
        "up" | "dpad_up" => "KEYCODE_DPAD_UP",
        "down" | "dpad_down" => "KEYCODE_DPAD_DOWN",
        "left" | "dpad_left" => "KEYCODE_DPAD_LEFT",
        "right" | "dpad_right" => "KEYCODE_DPAD_RIGHT",
        "center" | "dpad_center" => "KEYCODE_DPAD_CENTER",
        "camera" => "KEYCODE_CAMERA",
        "notifications" => "KEYCODE_NOTIFICATION",
        _ => {
            let upper = trimmed.to_ascii_uppercase();
            if upper.starts_with("KEYCODE_")
                && upper
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            {
                return Ok(upper);
            }
            return Err(MobileError::InvalidInput(format!(
                "unsupported mobile button '{button}'"
            )));
        }
    };
    Ok(mapped.to_string())
}

pub fn parse_pm_list_packages(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let pkg = trimmed.strip_prefix("package:")?.trim();
            (!pkg.is_empty()).then(|| pkg.to_string())
        })
        .collect()
}

pub fn parse_foreground_package(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if (trimmed.contains("mCurrentFocus=")
            || trimmed.contains("mFocusedApp=")
            || trimmed.contains("topResumedActivity=")
            || trimmed.contains("ResumedActivity:"))
            && let Some(slash_idx) = trimmed.find('/')
        {
            let before = &trimmed[..slash_idx];
            if let Some(pkg) = before
                .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '_' && c != '-')
                .next()
                && pkg.contains('.')
            {
                return Some(pkg.to_string());
            }
        }
    }
    None
}

pub fn parse_dropbox_crashes(stdout: &str) -> Vec<MobileCrashInfo> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let tag = if trimmed.contains("data_app_crash") {
            "data_app_crash"
        } else if trimmed.contains("data_app_anr") {
            "data_app_anr"
        } else if trimmed.contains("system_app_crash") {
            "system_app_crash"
        } else {
            continue;
        };
        let mut parts = trimmed.split_whitespace();
        let timestamp = match (parts.next(), parts.next()) {
            (Some(date), Some(time)) if date.contains('-') && time.contains(':') => {
                Some(format!("{date} {time}"))
            }
            (Some(first), _) if !first.is_empty() && first != tag => Some(first.to_string()),
            _ => None,
        };
        let id = timestamp
            .as_deref()
            .map(|ts| format!("{tag}@{}", ts.replace(' ', "_")))
            .unwrap_or_else(|| tag.to_string());
        out.push(MobileCrashInfo {
            id,
            app_name: None,
            timestamp,
            summary: trimmed.to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_packages_foreground_and_crashes() {
        let pkgs = parse_pm_list_packages("package:com.android.settings\npackage:com.example.app\n");
        assert_eq!(pkgs, vec!["com.android.settings", "com.example.app"]);

        let fg = parse_foreground_package(
            "  mCurrentFocus=Window{a1b2c3d u0 com.android.settings/com.android.settings.Settings}",
        );
        assert_eq!(fg.as_deref(), Some("com.android.settings"));

        let crashes = parse_dropbox_crashes(
            "2026-12-23 10:00:00 data_app_crash (text, 1234 bytes)\n2026-12-23 10:01:00 other_tag",
        );
        assert_eq!(crashes.len(), 1);
        assert!(crashes[0].id.contains("data_app_crash"));
    }

    #[test]
    fn maps_android_buttons() {
        assert_eq!(map_android_button_to_keycode("home").unwrap(), "KEYCODE_HOME");
        assert_eq!(map_android_button_to_keycode("BACK").unwrap(), "KEYCODE_BACK");
        assert_eq!(
            map_android_button_to_keycode("KEYCODE_MEDIA_PLAY").unwrap(),
            "KEYCODE_MEDIA_PLAY"
        );
        assert!(map_android_button_to_keycode("bad;cmd").is_err());
    }
}
