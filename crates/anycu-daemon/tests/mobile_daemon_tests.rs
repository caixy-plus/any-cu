use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anycu_browser::BrowserManager;
use anycu_core::{
    ActionChannelPreference, ActionErrorCode, ActionReceipt, ActionRequest, AppInfo, ChannelKind,
    DaemonRequest, DaemonResponse, GridSignature, HudEvent, MobileAction, MobileBatchStep,
    MobileDeviceInfo, MobileDeviceType, MobileEnvironmentStatus, MobilePlatform, MouseButton,
    ObservationMode, ObservationView, OfflineEmulatorProfile, PermissionKind, Point, Rect,
    SnapshotId, SystemPermissionsReport, TargetId, TargetLocator, UiNode, UiTree,
    WindowInfo,
};
use anycu_daemon::AnyCuEngine;
use anycu_mobile::{
    MobileAppInfo, MobileCrashInfo, MobileDriver, MobileError, MobileManager, MobileObserveData,
    MobileScreenSize,
};
use anycu_platform::{
    DesktopBackend, DesktopObserveData, DesktopObserveOptions, DesktopPreviewFrame, PlatformError,
    create_workspace_provider,
};
use async_trait::async_trait;
use image::{ImageFormat, Rgba, RgbaImage};
use tokio::sync::broadcast;

fn make_solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(width, height, Rgba(rgba));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).unwrap();
    out.into_inner()
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum RecordedMobileCall {
    Observe {
        device_id: String,
        include_tree: bool,
        include_image: bool,
    },
    Tap {
        device_id: String,
        x: f64,
        y: f64,
        count: u8,
        hold_ms: u64,
    },
    Swipe {
        device_id: String,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    },
    PressButton {
        device_id: String,
        button: String,
    },
    TypeText {
        device_id: String,
        text: String,
        submit: bool,
    },
    StartRecording {
        device_id: String,
        remote_path: String,
    },
    StopRecording {
        device_id: String,
        remote_path: String,
    },
}

struct MockMobileDriver {
    devices: Mutex<Vec<MobileDeviceInfo>>,
    screen_size: Mutex<(u32, u32)>,
    png_bytes: Mutex<Option<Vec<u8>>>,
    tree: Mutex<Option<UiTree>>,
    flag_secure: AtomicBool,
    fail_tap: AtomicBool,
    fail_swipe: AtomicBool,
    reject_non_ascii: AtomicBool,
    fail_clipboard: AtomicBool,
    screenshot_calls: AtomicUsize,
    calls: Mutex<Vec<RecordedMobileCall>>,
}

impl MockMobileDriver {
    fn new_android_emulator(device_id: &str, name: &str, w: u32, h: u32) -> Self {
        let png = make_solid_png(w, h, [20, 40, 80, 255]);
        let tree = UiTree {
            title: device_id.into(),
            url: None,
            roots: vec![UiNode {
                ref_id: "e1".into(),
                role: "Button".into(),
                name: Some("Settings".into()),
                value: Some("old".into()),
                description: None,
                url: None,
                identifier: Some("com.android.settings:id/btn".into()),
                placeholder: None,
                bounds: Some(Rect {
                    x: 100.0,
                    y: 200.0,
                    width: 200.0,
                    height: 80.0,
                }),
                enabled: true,
                focused: false,
                checked: None,
                actions: vec!["click".into()],
                backend_key: Some("android:0".into()),
                children: vec![],
            }],
        };
        Self {
            devices: Mutex::new(vec![MobileDeviceInfo {
                device_id: device_id.into(),
                name: name.into(),
                platform: MobilePlatform::Android,
                device_type: MobileDeviceType::Emulator,
                os_version: "14".into(),
                state: "online".into(),
                screen_size: Some((w, h)),
                linked_window: None,
            }]),
            screen_size: Mutex::new((w, h)),
            png_bytes: Mutex::new(Some(png)),
            tree: Mutex::new(Some(tree)),
            flag_secure: AtomicBool::new(false),
            fail_tap: AtomicBool::new(false),
            fail_swipe: AtomicBool::new(false),
            reject_non_ascii: AtomicBool::new(false),
            fail_clipboard: AtomicBool::new(true),
            screenshot_calls: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl MobileDriver for MockMobileDriver {
    async fn environment_status(&self) -> MobileEnvironmentStatus {
        MobileEnvironmentStatus {
            adb_path: Some("/mock/adb".into()),
            emulator_path: Some("/mock/emulator".into()),
            simctl_available: false,
            devices: self.devices.lock().unwrap().clone(),
            offline_emulators: vec![OfflineEmulatorProfile {
                name: "offline_avd".into(),
                platform: MobilePlatform::Android,
                emulator_kind: anycu_core::EmulatorKind::AndroidStudioAvd,
            }],
        }
    }

    async fn list_devices(&self) -> Result<Vec<MobileDeviceInfo>, MobileError> {
        Ok(self.devices.lock().unwrap().clone())
    }

    async fn list_offline_emulators(&self) -> Result<Vec<OfflineEmulatorProfile>, MobileError> {
        Ok(vec![])
    }

    async fn connect(&self, address: &str) -> Result<String, MobileError> {
        Ok(format!("connected to {address}"))
    }

    async fn disconnect(&self, address: &str) -> Result<String, MobileError> {
        Ok(format!("disconnected {address}"))
    }

    async fn launch_emulator(
        &self,
        name: &str,
        _platform: Option<MobilePlatform>,
        _headless: bool,
    ) -> Result<String, MobileError> {
        Ok(format!("launched {name}"))
    }

    async fn get_screen_size(&self, _device_id: &str) -> Result<MobileScreenSize, MobileError> {
        let (width, height) = *self.screen_size.lock().unwrap();
        Ok(MobileScreenSize {
            width,
            height,
            density: Some(420),
        })
    }

    async fn observe(
        &self,
        device_id: &str,
        include_tree: bool,
        include_image: bool,
    ) -> Result<MobileObserveData, MobileError> {
        self.calls.lock().unwrap().push(RecordedMobileCall::Observe {
            device_id: device_id.into(),
            include_tree,
            include_image,
        });
        let (width, height) = *self.screen_size.lock().unwrap();
        let flag_secure = self.flag_secure.load(Ordering::SeqCst);
        let png_bytes = if include_image && !flag_secure {
            self.png_bytes.lock().unwrap().clone()
        } else {
            None
        };
        let tree = if include_tree {
            self.tree.lock().unwrap().clone()
        } else {
            None
        };
        Ok(MobileObserveData {
            tree,
            png_bytes,
            width,
            height,
            scale_factor: 1.0,
            display_id: None,
            flag_secure_suspected: flag_secure,
        })
    }

    async fn screenshot_png(&self, _device_id: &str) -> Result<Vec<u8>, MobileError> {
        self.screenshot_calls.fetch_add(1, Ordering::SeqCst);
        if self.flag_secure.load(Ordering::SeqCst) {
            return Err(MobileError::CommandFailed {
                cmd: "screencap".into(),
                code: Some(1),
                stderr: "FLAG_SECURE".into(),
            });
        }
        Ok(self
            .png_bytes
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| make_solid_png(100, 200, [10, 20, 30, 255])))
    }

    async fn tap(
        &self,
        device_id: &str,
        x: f64,
        y: f64,
        count: u8,
        hold_ms: u64,
    ) -> Result<(), MobileError> {
        self.calls.lock().unwrap().push(RecordedMobileCall::Tap {
            device_id: device_id.into(),
            x,
            y,
            count,
            hold_ms,
        });
        if self.fail_tap.load(Ordering::SeqCst) {
            return Err(MobileError::CommandFailed {
                cmd: "adb shell input tap".into(),
                code: Some(1),
                stderr: "tap failed".into(),
            });
        }
        Ok(())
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
        self.calls.lock().unwrap().push(RecordedMobileCall::Swipe {
            device_id: device_id.into(),
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        });
        if self.fail_swipe.load(Ordering::SeqCst) {
            return Err(MobileError::CommandFailed {
                cmd: "adb shell input swipe".into(),
                code: Some(1),
                stderr: "swipe failed".into(),
            });
        }
        Ok(())
    }

    async fn press_button(&self, device_id: &str, button: &str) -> Result<(), MobileError> {
        self.calls
            .lock()
            .unwrap()
            .push(RecordedMobileCall::PressButton {
                device_id: device_id.into(),
                button: button.into(),
            });
        Ok(())
    }

    async fn type_text(
        &self,
        device_id: &str,
        text: &str,
        submit: bool,
    ) -> Result<(), MobileError> {
        self.calls.lock().unwrap().push(RecordedMobileCall::TypeText {
            device_id: device_id.into(),
            text: text.into(),
            submit,
        });
        if self.reject_non_ascii.load(Ordering::SeqCst) && !text.is_ascii() {
            return Err(MobileError::NonAsciiInput(
                "non-ASCII characters rejected by mock ADB".into(),
            ));
        }
        Ok(())
    }

    async fn list_apps(&self, _device_id: &str) -> Result<Vec<MobileAppInfo>, MobileError> {
        Ok(vec![])
    }
    async fn foreground_app(&self, _device_id: &str) -> Result<Option<String>, MobileError> {
        Ok(Some("com.android.settings".into()))
    }
    async fn launch_app(
        &self,
        _device_id: &str,
        _package_name: &str,
        _locale: Option<&str>,
        _arguments: Option<&[String]>,
        _environment: Option<&BTreeMap<String, String>>,
    ) -> Result<(), MobileError> {
        Ok(())
    }
    async fn terminate_app(&self, _device_id: &str, _package_name: &str) -> Result<(), MobileError> {
        Ok(())
    }
    async fn clear_app_data(
        &self,
        _device_id: &str,
        _package_name: &str,
    ) -> Result<(), MobileError> {
        Ok(())
    }
    async fn install_app(&self, _device_id: &str, _path: &Path) -> Result<(), MobileError> {
        Ok(())
    }
    async fn uninstall_app(&self, _device_id: &str, _package_name: &str) -> Result<(), MobileError> {
        Ok(())
    }
    async fn open_url(&self, _device_id: &str, _url: &str) -> Result<(), MobileError> {
        Ok(())
    }
    async fn get_orientation(&self, _device_id: &str) -> Result<String, MobileError> {
        Ok("portrait".into())
    }
    async fn set_orientation(
        &self,
        _device_id: &str,
        _orientation: &str,
    ) -> Result<(), MobileError> {
        Ok(())
    }
    async fn fold(
        &self,
        _device_id: &str,
        _posture: Option<&str>,
        _angle: Option<f64>,
    ) -> Result<(), MobileError> {
        Ok(())
    }
    async fn set_location(
        &self,
        _device_id: &str,
        _latitude: Option<f64>,
        _longitude: Option<f64>,
    ) -> Result<(), MobileError> {
        Ok(())
    }
    async fn get_clipboard(&self, _device_id: &str) -> Result<String, MobileError> {
        Ok(String::new())
    }
    async fn set_clipboard(&self, _device_id: &str, _text: &str) -> Result<(), MobileError> {
        if self.fail_clipboard.load(Ordering::SeqCst) {
            return Err(MobileError::Unsupported("clipboard disabled".into()));
        }
        Ok(())
    }
    async fn get_logs(
        &self,
        _device_id: &str,
        _limit: usize,
        _filter: Option<&[String]>,
    ) -> Result<Vec<String>, MobileError> {
        Ok(vec!["line1".into()])
    }
    async fn list_crashes(&self, _device_id: &str) -> Result<Vec<MobileCrashInfo>, MobileError> {
        Ok(vec![])
    }
    async fn get_crash(&self, _device_id: &str, _id: &str) -> Result<String, MobileError> {
        Ok(String::new())
    }
    async fn start_recording(
        &self,
        device_id: &str,
        remote_path: &str,
        _time_limit_secs: Option<u64>,
    ) -> Result<(), MobileError> {
        self.calls
            .lock()
            .unwrap()
            .push(RecordedMobileCall::StartRecording {
                device_id: device_id.into(),
                remote_path: remote_path.into(),
            });
        Ok(())
    }
    async fn stop_recording(
        &self,
        device_id: &str,
        remote_path: &str,
        host_output: &Path,
    ) -> Result<(), MobileError> {
        self.calls
            .lock()
            .unwrap()
            .push(RecordedMobileCall::StopRecording {
                device_id: device_id.into(),
                remote_path: remote_path.into(),
            });
        std::fs::write(host_output, b"mock-mp4").map_err(MobileError::Io)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct RecordedDesktopAction {
    req: ActionRequest,
    resolved_rect: Option<Rect>,
}

struct MockEmulatorDesktopBackend {
    windows: Mutex<Vec<WindowInfo>>,
    owner_matches: AtomicBool,
    actions: Mutex<Vec<RecordedDesktopAction>>,
    luma_calls: AtomicUsize,
    preview_calls: AtomicUsize,
    observe_crops: Mutex<Vec<Option<Rect>>>,
    fallback_tree: Mutex<Option<UiTree>>,
}

impl MockEmulatorDesktopBackend {
    fn with_qemu_window(pid: u32, window_id: u64, bounds: Rect) -> Self {
        Self {
            windows: Mutex::new(vec![WindowInfo {
                target: TargetId::DesktopWindow {
                    app_id: "qemu-system-x86_64.exe".into(),
                    pid,
                    window_id,
                },
                app_name: "qemu-system-x86_64".into(),
                title: "Android Emulator - twinklebot_e2e:5554".into(),
                bounds,
                is_minimized: false,
                is_focused: false,
            }]),
            owner_matches: AtomicBool::new(true),
            actions: Mutex::new(Vec::new()),
            luma_calls: AtomicUsize::new(0),
            preview_calls: AtomicUsize::new(0),
            observe_crops: Mutex::new(Vec::new()),
            fallback_tree: Mutex::new(None),
        }
    }
}

#[async_trait]
impl DesktopBackend for MockEmulatorDesktopBackend {
    async fn list_apps(&self, _running_only: bool) -> Result<Vec<AppInfo>, PlatformError> {
        Ok(vec![])
    }

    async fn list_windows(&self, _app_id: Option<&str>) -> Result<Vec<WindowInfo>, PlatformError> {
        Ok(self.windows.lock().unwrap().clone())
    }

    async fn launch_app_background(&self, _app_id: &str) -> Result<(), PlatformError> {
        Ok(())
    }

    async fn observe_window(
        &self,
        _pid: u32,
        _window_id: u64,
        _mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
    ) -> Result<DesktopObserveData, PlatformError> {
        self.observe_crops.lock().unwrap().push(crop);
        let w = 400u32;
        let h = 800u32;
        let png = make_solid_png(w, h, [200, 100, 50, 255]);
        let rgba = include_raw_rgba.then(|| vec![128u8; (w * h * 4) as usize]);
        Ok(DesktopObserveData {
            capture: None,
            tree: self.fallback_tree.lock().unwrap().clone(),
            png_bytes: Some(png),
            image_mime: Some("image/png".into()),
            rgba_bytes: rgba,
            width: w,
            height: h,
            screen_locked: false,
            window_minimized: false,
            timings: None,
        })
    }

    async fn observe_window_with_options(
        &self,
        pid: u32,
        window_id: u64,
        mode: ObservationMode,
        crop: Option<Rect>,
        include_raw_rgba: bool,
        _options: DesktopObserveOptions,
    ) -> Result<DesktopObserveData, PlatformError> {
        self.observe_window(pid, window_id, mode, crop, include_raw_rgba)
            .await
    }

    async fn capture_window_preview(
        &self,
        _pid: u32,
        _window_id: u64,
        _max_width: u32,
    ) -> Result<DesktopPreviewFrame, PlatformError> {
        self.preview_calls.fetch_add(1, Ordering::SeqCst);
        Ok(DesktopPreviewFrame {
            rgba_bytes: vec![255u8; 64 * 64 * 4],
            width: 64,
            height: 64,
        })
    }

    async fn execute_action(
        &self,
        req: &ActionRequest,
        _resolved_backend_key: Option<&str>,
        resolved_rect: Option<Rect>,
    ) -> ActionReceipt {
        self.actions.lock().unwrap().push(RecordedDesktopAction {
            req: req.clone(),
            resolved_rect,
        });
        let mut r = ActionReceipt::success(ChannelKind::BgMsg, 5, true);
        r.delivery_note = Some("mock bg_msg delivered".into());
        r
    }

    fn check_permissions(&self) -> SystemPermissionsReport {
        SystemPermissionsReport { items: vec![] }
    }
    fn open_permission_settings(&self, _kind: PermissionKind) -> Result<(), PlatformError> {
        Ok(())
    }
    fn request_system_permission(&self, _kind: PermissionKind) -> bool {
        true
    }
    fn is_system_settings_active(&self) -> bool {
        false
    }

    fn window_bounds(&self, window_id: u64) -> Option<Rect> {
        self.windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| matches!(w.target, TargetId::DesktopWindow { window_id: wid, .. } if wid == window_id))
            .map(|w| w.bounds)
    }

    fn matches_window_owner(&self, _app_id: &str, _pid: u32, _window_id: u64) -> bool {
        self.owner_matches.load(Ordering::SeqCst)
    }

    async fn sample_window_luma_signature(&self, _window_id: u64) -> Option<GridSignature> {
        self.luma_calls.fetch_add(1, Ordering::SeqCst);
        Some(GridSignature {
            luma_16x16: [120; 256],
            width: 450,
            height: 900,
        })
    }
}

fn build_test_engine(
    driver: Arc<MockMobileDriver>,
    desktop: Arc<MockEmulatorDesktopBackend>,
) -> Arc<AnyCuEngine> {
    let mobile = Arc::new(MobileManager::new(driver));
    AnyCuEngine::new_with_mobile(
        desktop,
        Arc::new(BrowserManager::new()),
        Arc::from(create_workspace_provider()),
        mobile,
    )
}

#[tokio::test]
async fn list_targets_discovers_mobile_devices_links_emulator_and_skips_offline() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    driver.devices.lock().unwrap().push(MobileDeviceInfo {
        device_id: "emulator-5556".into(),
        name: "Offline".into(),
        platform: MobilePlatform::Android,
        device_type: MobileDeviceType::Emulator,
        os_version: "".into(),
        state: "offline".into(),
        screen_size: None,
        linked_window: None,
    });
    driver.devices.lock().unwrap().push(MobileDeviceInfo {
        device_id: "00008110-001234567890001E".into(),
        name: "iPhone 15 Sim".into(),
        platform: MobilePlatform::Ios,
        device_type: MobileDeviceType::Simulator,
        os_version: "iOS 17.5".into(),
        state: "online".into(),
        screen_size: Some((390, 844)),
        linked_window: None,
    });

    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        Rect {
            x: 100.0,
            y: 50.0,
            width: 450.0,
            height: 932.0,
        },
    ));
    let engine = build_test_engine(driver, desktop);

    let DaemonResponse::Targets { targets, mobile, .. } = engine
        .dispatch(DaemonRequest::ListTargets { running_only: true })
        .await
    else {
        panic!("expected Targets");
    };

    let env = mobile.expect("expected MobileEnvironmentStatus");
    assert_eq!(env.devices.len(), 3);
    assert!(
        env.devices[0].linked_window.is_some(),
        "online AVD should auto-link to matching QEMU window"
    );
    assert!(env.devices[1].linked_window.is_none(), "offline must not link");

    let android_sum = targets
        .iter()
        .find(|t| {
            matches!(
                &t.target,
                TargetId::MobileDevice { device_id, platform: MobilePlatform::Android } if device_id == "emulator-5554"
            )
        })
        .expect("online Android MobileDevice target missing");
    assert_eq!(android_sum.channel, ChannelKind::Adb);
    assert!(android_sum.title.contains("linked:qemu-system-x86_64.exe"));

    let ios_sum = targets
        .iter()
        .find(|t| {
            matches!(
                &t.target,
                TargetId::MobileDevice { device_id, platform: MobilePlatform::Ios } if device_id == "00008110-001234567890001E"
            )
        })
        .expect("online iOS MobileDevice target missing");
    assert_eq!(ios_sum.channel, ChannelKind::Mobile);

    assert!(
        !targets.iter().any(|t| t.target.app_identifier() == "emulator-5556"),
        "offline device must not be emitted as an actionable TargetSummary"
    );
}

#[tokio::test]
async fn observe_normalizes_fast_jpeg_crop_and_flag_secure_to_device_pixel_space() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1440,
        2880,
    ));
    let win_bounds = Rect {
        x: 100.0,
        y: 50.0,
        width: 444.0,
        height: 832.0,
    };
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        win_bounds,
    ));
    let engine = build_test_engine(driver.clone(), desktop.clone());
    let target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };

    // 1) fast_jpeg downscale (1440x2880 -> 640x1280): clicking center (320, 640) maps to (720, 1440)
    let DaemonResponse::Observed(obs_jpeg) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: true,
            include_ocr: None,
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected Observed");
    };
    assert_eq!(obs_jpeg.image_mime.as_deref(), Some("image/jpeg"));
    assert_eq!(obs_jpeg.image_width, Some(640));
    assert_eq!(obs_jpeg.image_height, Some(1280));
    assert_eq!(
        obs_jpeg.screen_bounds,
        Some(Rect {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 2880.0
        })
    );
    let shot_jpeg = obs_jpeg.screenshot_id.unwrap();

    let click_jpeg = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: target.clone(),
                locator: TargetLocator::Coords {
                    x: 320.0,
                    y: 640.0,
                    screenshot_id: shot_jpeg,
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::Public,
            },
        })
        .await;
    assert!(matches!(click_jpeg, DaemonResponse::Action(r) if r.ok));
    let tap1 = driver
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|c| match c {
            RecordedMobileCall::Tap { x, y, .. } => Some((*x, *y)),
            _ => None,
        })
        .unwrap();
    assert!((tap1.0 - 720.0).abs() < 1.5 && (tap1.1 - 1440.0).abs() < 1.5);

    // 2) rect crop (100, 200, 400, 600): clicking (50, 50) maps to (150, 250) in device space
    let DaemonResponse::Observed(obs_crop) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Image,
            view: ObservationView::Compact,
            filter: None,
            rect: Some(Rect {
                x: 100.0,
                y: 200.0,
                width: 400.0,
                height: 600.0,
            }),
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected cropped Observed");
    };
    assert_eq!(obs_crop.image_width, Some(400));
    assert_eq!(obs_crop.image_height, Some(600));
    let shot_crop = obs_crop.screenshot_id.unwrap();

    let click_crop = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: target.clone(),
                locator: TargetLocator::Coords {
                    x: 50.0,
                    y: 50.0,
                    screenshot_id: shot_crop,
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::Public,
            },
        })
        .await;
    assert!(matches!(click_crop, DaemonResponse::Action(r) if r.ok));
    let tap2 = driver
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|c| match c {
            RecordedMobileCall::Tap { x, y, .. } => Some((*x, *y)),
            _ => None,
        })
        .unwrap();
    assert!((tap2.0 - 150.0).abs() < 1.0 && (tap2.1 - 250.0).abs() < 1.0);

    // 3) FLAG_SECURE + empty tree fallback -> desktop window capture & OCR tree translated to device pixel space
    driver.flag_secure.store(true, Ordering::SeqCst);
    *driver.tree.lock().unwrap() = None;
    let vp = anycu_mobile::estimate_emulator_viewport(
        anycu_core::EmulatorKind::AndroidStudioAvd,
        win_bounds,
        Some((1440, 2880)),
    );
    // Place an OCR node at the exact center of the linked viewport in global desktop screen coords
    let screen_center = anycu_mobile::device_to_desktop_screen(
        Point {
            x: 720.0,
            y: 1440.0,
        },
        (1440, 2880),
        win_bounds,
        vp,
    );
    *desktop.fallback_tree.lock().unwrap() = Some(UiTree {
        title: "Fallback".into(),
        url: None,
        roots: vec![UiNode {
            ref_id: "e1".into(),
            role: "AXOcrText".into(),
            name: Some("Confirm".into()),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(Rect {
                x: screen_center.x - 20.0,
                y: screen_center.y - 10.0,
                width: 40.0,
                height: 20.0,
            }),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec![],
            backend_key: Some("desktop:ocr:1".into()),
            children: vec![],
        }],
    });

    let DaemonResponse::Observed(obs_fb) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: Some(true),
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected fallback Observed");
    };
    assert!(obs_fb.screenshot_id.is_some());
    let snap_fb = obs_fb.snapshot_id.expect("fallback OCR tree snapshot_id");
    let tree_fb = obs_fb.tree.expect("fallback tree");
    let node_bounds = tree_fb.roots[0].bounds.unwrap();
    let node_center = node_bounds.center();
    assert!(
        (node_center.x - 720.0).abs() < 2.0 && (node_center.y - 1440.0).abs() < 2.0,
        "fallback tree bounds must be normalized into device pixel space, got {node_center:?}"
    );
    assert!(
        tree_fb.roots[0].backend_key.is_none(),
        "desktop backend_key must be cleared when translating to mobile device space"
    );
    assert!(!desktop.observe_crops.lock().unwrap().is_empty());

    // Clicking the fallback ref via Public routes to device pixel (720, 1440)
    let click_fb = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: target.clone(),
                locator: TargetLocator::Ref {
                    ref_id: "e1".into(),
                    snapshot_id: snap_fb,
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::Public,
            },
        })
        .await;
    assert!(matches!(click_fb, DaemonResponse::Action(r) if r.ok));
    let tap3 = driver
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|c| match c {
            RecordedMobileCall::Tap { x, y, .. } => Some((*x, *y)),
            _ => None,
        })
        .unwrap();
    assert!((tap3.0 - 720.0).abs() < 2.0 && (tap3.1 - 1440.0).abs() < 2.0);

    // 4) Stale / mismatched IDs are rejected
    let other_target = TargetId::MobileDevice {
        device_id: "emulator-9999".into(),
        platform: MobilePlatform::Android,
    };
    let mismatch = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: other_target,
                locator: TargetLocator::Coords {
                    x: 10.0,
                    y: 10.0,
                    screenshot_id: obs_fb.screenshot_id.unwrap(),
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::Public,
            },
        })
        .await;
    assert!(matches!(
        mismatch,
        DaemonResponse::Error {
            code: ActionErrorCode::StaleSnapshot | ActionErrorCode::StaleScreenshot,
            ..
        }
    ));

    let stale = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target,
                locator: TargetLocator::Ref {
                    ref_id: "e1".into(),
                    snapshot_id: SnapshotId("snap_missing".into()),
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::Public,
            },
        })
        .await;
    assert!(matches!(
        stale,
        DaemonResponse::Error {
            code: ActionErrorCode::StaleSnapshot,
            ..
        }
    ));
}

#[tokio::test]
async fn r2_bg_msg_routes_global_screen_coords_checks_policy_and_enforces_auto_vs_public() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    let win_bounds = Rect {
        x: 200.0,
        y: 120.0,
        width: 444.0,
        height: 832.0,
    };
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        win_bounds,
    ));
    let engine = build_test_engine(driver.clone(), desktop.clone());
    let target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };

    let DaemonResponse::Observed(obs) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected Observed");
    };
    let shot_id = obs.screenshot_id.unwrap();

    let vp = anycu_mobile::estimate_emulator_viewport(
        anycu_core::EmulatorKind::AndroidStudioAvd,
        win_bounds,
        Some((1080, 2400)),
    );
    let expected_click = anycu_mobile::device_to_desktop_screen(
        Point { x: 540.0, y: 1200.0 },
        (1080, 2400),
        win_bounds,
        vp,
    );

    // 1) Explicit BgMsg click maps to global desktop screen coords on linked DesktopWindow
    let click_bg = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: target.clone(),
                locator: TargetLocator::Coords {
                    x: 540.0,
                    y: 1200.0,
                    screenshot_id: shot_id.clone(),
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::BgMsg,
            },
        })
        .await;
    let DaemonResponse::Action(click_receipt) = click_bg else {
        panic!("expected ActionReceipt, got {click_bg:?}");
    };
    assert!(click_receipt.ok);
    assert_eq!(click_receipt.channel, ChannelKind::BgMsg);
    assert!(!click_receipt.cursor_moved);
    assert!(!click_receipt.foreground_changed);

    {
        let acts = desktop.actions.lock().unwrap();
        assert_eq!(acts.len(), 1);
        match &acts[0].req {
            ActionRequest::Click {
                target: TargetId::DesktopWindow { window_id, .. },
                channel_pref: ActionChannelPreference::BgMsg,
                ..
            } => assert_eq!(*window_id, 77),
            other => panic!("unexpected rewritten req: {other:?}"),
        }
        let rr = acts[0].resolved_rect.unwrap();
        assert!((rr.x - expected_click.x).abs() < 0.01);
        assert!((rr.y - expected_click.y).abs() < 0.01);
    }

    // 2) Explicit BgMsg scroll & drag & MobileAction::Swipe
    let scroll_bg = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Scroll {
                target: target.clone(),
                locator: Some(TargetLocator::Coords {
                    x: 540.0,
                    y: 1200.0,
                    screenshot_id: shot_id.clone(),
                }),
                page: None,
                dx: Some(0.0),
                dy: Some(480.0),
                channel_pref: ActionChannelPreference::BgMsg,
            },
        })
        .await;
    assert!(matches!(scroll_bg, DaemonResponse::Action(r) if r.ok && r.channel == ChannelKind::BgMsg));

    let drag_bg = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Drag {
                target: target.clone(),
                from: Point { x: 200.0, y: 1800.0 },
                to: Point { x: 200.0, y: 600.0 },
                screenshot_id: shot_id.clone(),
                steps: 10,
                channel_pref: ActionChannelPreference::BgMsg,
            },
        })
        .await;
    assert!(matches!(drag_bg, DaemonResponse::Action(r) if r.ok && r.channel == ChannelKind::BgMsg));

    let swipe_bg = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::Swipe {
                    device_id: "emulator-5554".into(),
                    direction: "up".into(),
                    x: Some(540.0),
                    y: Some(1500.0),
                    screenshot_id: Some(shot_id.clone()),
                    distance: Some(500.0),
                    channel_pref: ActionChannelPreference::BgMsg,
                },
            },
        })
        .await;
    assert!(matches!(swipe_bg, DaemonResponse::Action(r) if r.ok && r.channel == ChannelKind::BgMsg));
    assert_eq!(desktop.actions.lock().unwrap().len(), 4);

    // 3) Auto falls back to BgMsg when ADB fails; Public does NOT fall back
    driver.fail_tap.store(true, Ordering::SeqCst);
    let pub_fail = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: target.clone(),
                locator: TargetLocator::Coords {
                    x: 540.0,
                    y: 1200.0,
                    screenshot_id: shot_id.clone(),
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::Public,
            },
        })
        .await;
    assert!(matches!(pub_fail, DaemonResponse::Action(r) if !r.ok));
    assert_eq!(desktop.actions.lock().unwrap().len(), 4);

    let auto_fb = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: target.clone(),
                locator: TargetLocator::Coords {
                    x: 540.0,
                    y: 1200.0,
                    screenshot_id: shot_id.clone(),
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::Auto,
            },
        })
        .await;
    assert!(matches!(auto_fb, DaemonResponse::Action(r) if r.ok && r.channel == ChannelKind::BgMsg));
    assert_eq!(desktop.actions.lock().unwrap().len(), 5);

    // 4) Policy re-evaluation on rewritten DesktopWindow blocks self-PID / hard-denied window
    let self_pid = std::process::id();
    desktop.windows.lock().unwrap()[0].target = TargetId::DesktopWindow {
        app_id: "com.anycu.app".into(),
        pid: self_pid,
        window_id: 77,
    };
    let policy_blocked = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target,
                locator: TargetLocator::Coords {
                    x: 540.0,
                    y: 1200.0,
                    screenshot_id: shot_id,
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::BgMsg,
            },
        })
        .await;
    assert!(matches!(
        policy_blocked,
        DaemonResponse::Error {
            code: ActionErrorCode::PolicyDenied,
            ..
        }
    ));
    assert_eq!(
        desktop.actions.lock().unwrap().len(),
        5,
        "desktop execute_action must not be called when rewritten DesktopWindow fails policy"
    );
}

#[tokio::test]
async fn non_ascii_type_text_set_value_and_select_behavior() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    driver.reject_non_ascii.store(true, Ordering::SeqCst);
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        Rect {
            x: 0.0,
            y: 0.0,
            width: 450.0,
            height: 900.0,
        },
    ));
    let engine = build_test_engine(driver.clone(), desktop.clone());
    let target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };

    let DaemonResponse::Observed(obs) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected Observed");
    };
    let snap_id = obs.snapshot_id.unwrap();

    // 1) Pure ASCII uses ADB type_text directly
    let ascii_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::TypeText {
                target: target.clone(),
                locator: None,
                text: "hello".into(),
                clear: false,
                submit: true,
            },
        })
        .await;
    assert!(matches!(ascii_resp, DaemonResponse::Action(r) if r.ok && r.channel == ChannelKind::Adb));
    assert_eq!(desktop.actions.lock().unwrap().len(), 0);

    // 2) CJK with linked_window falls back to clipboard-guarded Paste on linked_window
    let cjk_linked = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::TypeText {
                target: target.clone(),
                locator: None,
                text: "你好世界".into(),
                clear: false,
                submit: false,
            },
        })
        .await;
    assert!(matches!(cjk_linked, DaemonResponse::Action(r) if r.ok && r.channel == ChannelKind::BgMsg));
    assert!(matches!(
        &desktop.actions.lock().unwrap()[0].req,
        ActionRequest::Paste { text, .. } if text == "你好世界"
    ));

    // 3) CJK without linked_window fails explicitly with BackgroundDeliveryUnsupported
    desktop.windows.lock().unwrap().clear();
    let cjk_unlinked = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::TypeText {
                target: target.clone(),
                locator: None,
                text: "你好世界".into(),
                clear: false,
                submit: false,
            },
        })
        .await;
    assert!(matches!(
        cjk_unlinked,
        DaemonResponse::Action(r) if !r.ok && r.error_code == Some(ActionErrorCode::BackgroundDeliveryUnsupported)
    ));

    // 4) set_value taps grounded ref, clears, and injects text + enter
    let set_val = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::SetValue {
                target: target.clone(),
                locator: TargetLocator::Ref {
                    ref_id: "e1".into(),
                    snapshot_id: snap_id.clone(),
                },
                value: "new_val".into(),
                autosubmit: true,
            },
        })
        .await;
    assert!(matches!(set_val, DaemonResponse::Action(r) if r.ok));
    let calls = driver.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|c| matches!(c, RecordedMobileCall::Tap { x, y, .. } if (*x - 200.0).abs() < 1.0 && (*y - 240.0).abs() < 1.0)));
    assert!(calls.iter().any(|c| matches!(c, RecordedMobileCall::PressButton { button, .. } if button == "KEYCODE_DEL")));
    assert!(calls.iter().any(|c| matches!(c, RecordedMobileCall::TypeText { text, submit: true, .. } if text == "new_val")));

    // 5) select maps grounded ref to tap
    let select_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Select {
                target,
                locator: TargetLocator::Ref {
                    ref_id: "e1".into(),
                    snapshot_id: snap_id,
                },
                value: "Settings".into(),
            },
        })
        .await;
    assert!(matches!(select_resp, DaemonResponse::Action(r) if r.ok));
}

#[tokio::test]
async fn emergency_stop_and_pause_clean_up_active_screen_recordings() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        Rect {
            x: 0.0,
            y: 0.0,
            width: 450.0,
            height: 900.0,
        },
    ));
    let engine = build_test_engine(driver.clone(), desktop);
    let tmp = tempfile::tempdir().unwrap();
    let rec_path = tmp.path().join("demo.mp4");

    let start_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::StartRecording {
                    device_id: "emulator-5554".into(),
                    output: Some(rec_path.to_str().unwrap().into()),
                    time_limit: Some(15),
                },
            },
        })
        .await;
    assert!(matches!(start_resp, DaemonResponse::Action(r) if r.ok));
    assert_eq!(engine.mobile_manager().active_recording_devices().await.len(), 1);

    let stop_resp = engine.dispatch(DaemonRequest::EmergencyStop).await;
    assert!(matches!(stop_resp, DaemonResponse::Ack { ok: true, .. }));
    assert!(engine.is_paused());
    assert!(
        engine
            .mobile_manager()
            .active_recording_devices()
            .await
            .is_empty(),
        "EmergencyStop must stop and drain all active mobile recordings"
    );
    assert!(
        driver
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, RecordedMobileCall::StopRecording { device_id, .. } if device_id == "emulator-5554"))
    );
}

#[tokio::test]
async fn wait_settled_uses_luma_when_linked_and_bounded_sleep_when_unlinked() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        Rect {
            x: 0.0,
            y: 0.0,
            width: 450.0,
            height: 900.0,
        },
    ));
    let engine = build_test_engine(driver.clone(), desktop.clone());
    let target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };

    let obs_before = driver.calls.lock().unwrap().len();
    let settled_linked = engine
        .dispatch(DaemonRequest::WaitSettled {
            target: target.clone(),
            stable: false,
            min_quiet_ms: 20,
            timeout_ms: 150,
        })
        .await;
    assert!(matches!(settled_linked, DaemonResponse::Action(r) if r.ok && r.verified));
    assert!(desktop.luma_calls.load(Ordering::SeqCst) > 0);
    assert_eq!(
        driver.calls.lock().unwrap().len(),
        obs_before,
        "wait_settled must not poll ADB uiautomator"
    );

    // Unlinked: bounded quiet sleep (<= 500ms even if min_quiet_ms > 500)
    desktop.windows.lock().unwrap().clear();
    let t0 = Instant::now();
    let settled_unlinked = engine
        .dispatch(DaemonRequest::WaitSettled {
            target,
            stable: false,
            min_quiet_ms: 1500,
            timeout_ms: 3000,
        })
        .await;
    let elapsed = t0.elapsed();
    assert!(matches!(settled_unlinked, DaemonResponse::Action(r) if r.ok && r.verified));
    assert!(
        elapsed < Duration::from_millis(900),
        "unlinked wait_settled must clamp quiet sleep to <=500ms, took {elapsed:?}"
    );
}

#[tokio::test]
async fn preview_hub_is_zero_fps_when_idle_and_throttles_unlinked_screencap() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        240,
        480,
    ));
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        Rect {
            x: 0.0,
            y: 0.0,
            width: 450.0,
            height: 900.0,
        },
    ));
    let engine = build_test_engine(driver.clone(), desktop.clone());
    let target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };

    // 0 subscribers => 0 FPS
    assert_eq!(engine.preview_hub().subscriber_count(), 0);
    assert!(!engine.preview_hub().is_streaming().await);
    assert_eq!(driver.screenshot_calls.load(Ordering::SeqCst), 0);
    assert_eq!(desktop.preview_calls.load(Ordering::SeqCst), 0);

    // 1) Unlinked: throttled screencap (>= 750ms)
    desktop.windows.lock().unwrap().clear();
    let mut rx: broadcast::Receiver<HudEvent> = engine.subscribe_hud();
    engine
        .dispatch(DaemonRequest::SetPreviewSubscription {
            target: Some(target.clone()),
            enabled: true,
        })
        .await;
    tokio::time::sleep(Duration::from_millis(1050)).await;
    let calls_after_1s = driver.screenshot_calls.load(Ordering::SeqCst);
    assert!(
        (1..=2).contains(&calls_after_1s),
        "unlinked mobile preview must be throttled >=750ms (got {calls_after_1s} calls in 1.05s)"
    );

    let mut got_preview_frame = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, HudEvent::PreviewFrame(f) if f.target == target) {
            got_preview_frame = true;
        }
    }
    assert!(got_preview_frame, "expected PreviewFrame for MobileDevice");

    engine
        .dispatch(DaemonRequest::SetPreviewSubscription {
            target: None,
            enabled: false,
        })
        .await;
    assert_eq!(engine.preview_hub().subscriber_count(), 0);
    assert!(!engine.preview_hub().is_streaming().await);
}

#[tokio::test]
async fn mobile_batch_and_link_window_validation() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        Rect {
            x: 100.0,
            y: 50.0,
            width: 444.0,
            height: 832.0,
        },
    ));
    let engine = build_test_engine(driver.clone(), desktop.clone());
    let target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };

    // LinkWindow rejects owner mismatch
    desktop.owner_matches.store(false, Ordering::SeqCst);
    let bad_link = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::LinkWindow {
                    device_id: "emulator-5554".into(),
                    window_target: Some(TargetId::DesktopWindow {
                        app_id: "qemu-system-x86_64.exe".into(),
                        pid: 4001,
                        window_id: 77,
                    }),
                    viewport: None,
                },
            },
        })
        .await;
    assert!(matches!(
        bad_link,
        DaemonResponse::Error {
            code: ActionErrorCode::TargetNotFound,
            ..
        }
    ));
    desktop.owner_matches.store(true, Ordering::SeqCst);

    // Observe first to obtain valid ScreenshotId for batch
    let DaemonResponse::Observed(obs) = engine
        .dispatch(DaemonRequest::Observe {
            target,
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected Observed");
    };
    let shot_id = obs.screenshot_id.unwrap();

    // Batch routes grounded click via BgMsg, press_button, and optional observe_after
    let batch_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::Batch {
                    device_id: "emulator-5554".into(),
                    steps: vec![
                        MobileBatchStep::Click {
                            locator: TargetLocator::Coords {
                                x: 540.0,
                                y: 1200.0,
                                screenshot_id: shot_id,
                            },
                            count: 1,
                            hold_ms: 35,
                            channel_pref: ActionChannelPreference::BgMsg,
                        },
                        MobileBatchStep::PressButton {
                            button: "home".into(),
                        },
                    ],
                    stop_on_error: Some(true),
                    observe_after: Some(true),
                },
            },
        })
        .await;
    let DaemonResponse::Action(r) = batch_resp else {
        panic!("expected batch ActionReceipt, got {batch_resp:?}");
    };
    assert!(r.ok);
    let data = r.data.unwrap();
    assert_eq!(data["steps_completed"], 2);
    assert!(data["after_observe"]["snapshot_id"].is_string());
    assert_eq!(desktop.actions.lock().unwrap().len(), 1);
    assert!(
        driver
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, RecordedMobileCall::PressButton { button, .. } if button == "home"))
    );
}

#[tokio::test]
async fn concurrent_mobile_bg_msg_and_direct_desktop_observe_click_never_deadlock() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    let win_bounds = Rect {
        x: 100.0,
        y: 50.0,
        width: 444.0,
        height: 832.0,
    };
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        win_bounds,
    ));
    let engine = build_test_engine(driver.clone(), desktop.clone());
    let mobile_target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };
    let desktop_target = TargetId::DesktopWindow {
        app_id: "qemu-system-x86_64.exe".into(),
        pid: 4001,
        window_id: 77,
    };

    let DaemonResponse::Observed(mob_obs) = engine
        .dispatch(DaemonRequest::Observe {
            target: mobile_target.clone(),
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected mobile Observed");
    };
    let mob_shot = mob_obs.screenshot_id.unwrap();

    let DaemonResponse::Observed(desk_obs) = engine
        .dispatch(DaemonRequest::Observe {
            target: desktop_target.clone(),
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected desktop Observed");
    };
    let desk_shot = desk_obs.screenshot_id.unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..10 {
            let (r_mob_click, r_desk_obs, r_desk_click, r_mob_obs) = tokio::join!(
                engine.dispatch(DaemonRequest::ExecuteAction {
                    request: ActionRequest::Click {
                        target: mobile_target.clone(),
                        locator: TargetLocator::Coords {
                            x: 540.0,
                            y: 1200.0,
                            screenshot_id: mob_shot.clone(),
                        },
                        button: MouseButton::Left,
                        count: 1,
                        hold_ms: 35,
                        channel_pref: ActionChannelPreference::BgMsg,
                    },
                }),
                engine.dispatch(DaemonRequest::Observe {
                    target: desktop_target.clone(),
                    mode: ObservationMode::Image,
                    view: ObservationView::Compact,
                    filter: None,
                    rect: None,
                    disable_diff: true,
                    offset: 0,
                    limit: 50,
                    fast_jpeg: false,
                    include_ocr: None,
                    som: false,
                    include_offscreen: None,
                    wait_for_ms: None,
                    wait_gone: false,
                }),
                engine.dispatch(DaemonRequest::ExecuteAction {
                    request: ActionRequest::Click {
                        target: desktop_target.clone(),
                        locator: TargetLocator::Coords {
                            x: 100.0,
                            y: 100.0,
                            screenshot_id: desk_shot.clone(),
                        },
                        button: MouseButton::Left,
                        count: 1,
                        hold_ms: 35,
                        channel_pref: ActionChannelPreference::BgMsg,
                    },
                }),
                engine.dispatch(DaemonRequest::Observe {
                    target: mobile_target.clone(),
                    mode: ObservationMode::Full,
                    view: ObservationView::Compact,
                    filter: None,
                    rect: None,
                    disable_diff: true,
                    offset: 0,
                    limit: 50,
                    fast_jpeg: false,
                    include_ocr: None,
                    som: false,
                    include_offscreen: None,
                    wait_for_ms: None,
                    wait_gone: false,
                }),
            );
            assert!(matches!(r_mob_click, DaemonResponse::Action(r) if r.ok));
            assert!(matches!(r_desk_obs, DaemonResponse::Observed(_)));
            assert!(matches!(r_desk_click, DaemonResponse::Action(r) if r.ok));
            assert!(matches!(r_mob_obs, DaemonResponse::Observed(_)));
        }
    })
    .await
    .expect("concurrent mobile BgMsg + desktop observe/click must never deadlock");
}

#[tokio::test]
async fn mobile_batch_stop_on_error_false_and_paused_mid_batch() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        Rect {
            x: 0.0,
            y: 0.0,
            width: 450.0,
            height: 900.0,
        },
    ));
    let engine = build_test_engine(driver.clone(), desktop);

    // stop_on_error: false runs remaining steps after a stale_snapshot failure
    let partial = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::Batch {
                    device_id: "emulator-5554".into(),
                    steps: vec![
                        MobileBatchStep::Click {
                            locator: TargetLocator::Ref {
                                ref_id: "e1".into(),
                                snapshot_id: SnapshotId("snap_bad".into()),
                            },
                            count: 1,
                            hold_ms: 35,
                            channel_pref: ActionChannelPreference::Public,
                        },
                        MobileBatchStep::PressButton {
                            button: "back".into(),
                        },
                    ],
                    stop_on_error: Some(false),
                    observe_after: Some(false),
                },
            },
        })
        .await;
    let DaemonResponse::Action(r) = partial else {
        panic!("expected ActionReceipt, got {partial:?}");
    };
    assert!(!r.ok);
    assert_eq!(r.error_code, Some(ActionErrorCode::StaleSnapshot));
    let data = r.data.unwrap();
    assert_eq!(data["steps_completed"], 2);
    assert_eq!(data["results"][0]["ok"], false);
    assert_eq!(data["results"][1]["ok"], true);

    // Paused engine rejects MobileAction::Batch immediately with PausedByUser
    engine
        .dispatch(DaemonRequest::SetPaused { paused: true })
        .await;
    let paused_resp = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::Batch {
                    device_id: "emulator-5554".into(),
                    steps: vec![MobileBatchStep::PressButton {
                        button: "home".into(),
                    }],
                    stop_on_error: Some(true),
                    observe_after: Some(false),
                },
            },
        })
        .await;
    assert!(matches!(
        paused_resp,
        DaemonResponse::Error {
            code: ActionErrorCode::PausedByUser,
            ..
        }
    ));
}

#[tokio::test]
async fn r2_bg_msg_rejects_minimized_or_zero_size_linked_emulator_window() {
    let driver = Arc::new(MockMobileDriver::new_android_emulator(
        "emulator-5554",
        "twinklebot_e2e",
        1080,
        2400,
    ));
    let desktop = Arc::new(MockEmulatorDesktopBackend::with_qemu_window(
        4001,
        77,
        Rect {
            x: 100.0,
            y: 50.0,
            width: 444.0,
            height: 832.0,
        },
    ));
    let engine = build_test_engine(driver, desktop.clone());
    let target = TargetId::MobileDevice {
        device_id: "emulator-5554".into(),
        platform: MobilePlatform::Android,
    };

    // Link explicitly while visible, then observe
    let link_ok = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Mobile {
                mobile_action: MobileAction::LinkWindow {
                    device_id: "emulator-5554".into(),
                    window_target: Some(TargetId::DesktopWindow {
                        app_id: "qemu-system-x86_64.exe".into(),
                        pid: 4001,
                        window_id: 77,
                    }),
                    viewport: None,
                },
            },
        })
        .await;
    assert!(matches!(link_ok, DaemonResponse::Action(r) if r.ok));

    let DaemonResponse::Observed(obs) = engine
        .dispatch(DaemonRequest::Observe {
            target: target.clone(),
            mode: ObservationMode::Full,
            view: ObservationView::Compact,
            filter: None,
            rect: None,
            disable_diff: true,
            offset: 0,
            limit: 120,
            fast_jpeg: false,
            include_ocr: None,
            som: false,
            include_offscreen: None,
            wait_for_ms: None,
            wait_gone: false,
        })
        .await
    else {
        panic!("expected Observed");
    };
    let shot_id = obs.screenshot_id.unwrap();

    // Simulate user minimizing the emulator window (Windows-style minimized bounds + is_minimized)
    {
        let mut wins = desktop.windows.lock().unwrap();
        wins[0].is_minimized = true;
        wins[0].bounds = Rect {
            x: -32000.0,
            y: -32000.0,
            width: 160.0,
            height: 28.0,
        };
    }

    let minimized_click = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target: target.clone(),
                locator: TargetLocator::Coords {
                    x: 540.0,
                    y: 1200.0,
                    screenshot_id: shot_id.clone(),
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::BgMsg,
            },
        })
        .await;
    assert!(
        !matches!(minimized_click, DaemonResponse::Action(ref r) if r.ok),
        "BgMsg click must not succeed against a minimized linked emulator window: {minimized_click:?}"
    );
    assert!(
        desktop.actions.lock().unwrap().is_empty(),
        "desktop.execute_action must not be invoked when linked emulator window is minimized"
    );

    // Simulate zero-size linked window
    {
        let mut wins = desktop.windows.lock().unwrap();
        wins[0].is_minimized = false;
        wins[0].bounds = Rect {
            x: 100.0,
            y: 50.0,
            width: 0.0,
            height: 0.0,
        };
    }
    let zero_click = engine
        .dispatch(DaemonRequest::ExecuteAction {
            request: ActionRequest::Click {
                target,
                locator: TargetLocator::Coords {
                    x: 540.0,
                    y: 1200.0,
                    screenshot_id: shot_id,
                },
                button: MouseButton::Left,
                count: 1,
                hold_ms: 35,
                channel_pref: ActionChannelPreference::BgMsg,
            },
        })
        .await;
    assert!(
        !matches!(zero_click, DaemonResponse::Action(ref r) if r.ok),
        "BgMsg click must not succeed against a zero-size linked emulator window: {zero_click:?}"
    );
    assert!(
        desktop.actions.lock().unwrap().is_empty(),
        "desktop.execute_action must not be invoked when linked emulator window is zero-size"
    );
}
