use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anycu_core::{EmulatorKind, LinkedEmulatorWindow, Rect, TargetId, WindowInfo};
use anycu_mobile::{
    CommandOutput, CommandRunner, DefaultMobileDriver, MobileDriver, MobileError, MobileManager,
};
use async_trait::async_trait;
use image::{ImageBuffer, Rgba};

type CommandKey = Vec<String>;

struct MockCommandRunner {
    calls: Mutex<Vec<CommandKey>>,
    responses: Mutex<VecDeque<(String, Result<CommandOutput, MobileError>)>>,
    /// Side effect when `adb -s ... pull remote local` runs: write dummy bytes to `local`
    pull_payload: Mutex<Option<Vec<u8>>>,
}

impl MockCommandRunner {
    fn new(responses: Vec<(impl Into<String>, Result<CommandOutput, MobileError>)>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            responses: Mutex::new(
                responses
                    .into_iter()
                    .map(|(k, v)| (k.into(), v))
                    .collect(),
            ),
            pull_payload: Mutex::new(None),
        }
    }

    fn with_pull_payload(self, bytes: Vec<u8>) -> Self {
        *self.pull_payload.lock().unwrap() = Some(bytes);
        self
    }

    fn recorded_calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

fn ok_out(stdout: impl Into<Vec<u8>>) -> Result<CommandOutput, MobileError> {
    Ok(CommandOutput {
        status_code: 0,
        stdout: stdout.into(),
        stderr: String::new(),
    })
}

fn fail_out(code: i32, stderr: &str) -> Result<CommandOutput, MobileError> {
    Ok(CommandOutput {
        status_code: code,
        stdout: Vec::new(),
        stderr: stderr.to_string(),
    })
}

#[async_trait]
impl CommandRunner for MockCommandRunner {
    async fn run(
        &self,
        program: &str,
        args: &[&str],
        _timeout: Duration,
    ) -> Result<CommandOutput, MobileError> {
        let mut full = vec![program.to_string()];
        full.extend(args.iter().map(|s| (*s).to_string()));
        self.calls.lock().unwrap().push(full.clone());

        if let Some(pull_idx) = args.iter().position(|a| *a == "pull")
            && let Some(local_path) = args.get(pull_idx + 2)
            && let Some(bytes) = self.pull_payload.lock().unwrap().clone()
        {
            std::fs::write(local_path, bytes).unwrap();
        }

        let joined = args.join(" ");
        let mut queue = self.responses.lock().unwrap();
        if let Some(pos) = queue.iter().position(|(pat, _)| joined.contains(pat.as_str())) {
            let (_, res) = queue.remove(pos).unwrap();
            return res;
        }
        ok_out(Vec::new())
    }

    async fn spawn_detached(&self, program: &str, args: &[&str]) -> Result<u32, MobileError> {
        let mut full = vec![format!("detached:{program}")];
        full.extend(args.iter().map(|s| (*s).to_string()));
        self.calls.lock().unwrap().push(full);
        Ok(9876)
    }
}

fn sample_png(w: u32, h: u32) -> Vec<u8> {
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_pixel(w, h, Rgba([10, 20, 30, 255]));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
    buf.into_inner()
}

#[tokio::test]
async fn list_devices_skips_detail_queries_for_offline_and_unauthorized_devices() {
    let runner = Arc::new(MockCommandRunner::new(vec![
        (
            "devices -l",
            ok_out(
                b"List of devices attached\n\
                  emulator-5554 device product:sdk_gphone model:Pixel_7 transport_id:1\n\
                  127.0.0.1:16384 offline transport_id:2\n\
                  USB999 unauthorized transport_id:3\n"
                    .to_vec(),
            ),
        ),
        ("ro.boot.qemu.avd_name", ok_out(b"twinklebot_e2e\n".to_vec())),
        ("ro.product.model", ok_out(b"sdk_gphone64_x86_64\n".to_vec())),
        ("ro.build.version.release", ok_out(b"14\n".to_vec())),
        ("wm size", ok_out(b"Physical size: 1080x2400\n".to_vec())),
    ]));

    let driver = DefaultMobileDriver::with_runner(
        runner.clone(),
        Some(PathBuf::from("adb")),
        Some(PathBuf::from("emulator")),
    );

    let devices = driver.list_devices().await.unwrap();
    assert_eq!(devices.len(), 3);
    assert_eq!(devices[0].state, "online");
    assert_eq!(devices[0].os_version, "14");
    assert_eq!(devices[0].screen_size, Some((1080, 2400)));
    assert_eq!(devices[1].state, "offline");
    assert!(devices[1].screen_size.is_none());
    assert_eq!(devices[2].state, "unauthorized");
    assert!(devices[2].screen_size.is_none());

    // Ensure no getprop/wm size calls were made for offline or unauthorized serials
    let calls = runner.recorded_calls();
    assert!(!calls.iter().any(|c| c.iter().any(|a| a == "127.0.0.1:16384")));
    assert!(!calls.iter().any(|c| c.iter().any(|a| a == "USB999")));
}

#[tokio::test]
async fn uiautomator_retries_null_root_and_falls_back_to_temp_file_and_detects_flag_secure() {
    let xml = r#"<hierarchy rotation="0"><node text="OK" class="android.widget.Button" bounds="[10,10][200,80]" enabled="true" clickable="true"/></hierarchy>"#;
    let runner = Arc::new(MockCommandRunner::new(vec![
        ("SurfaceFlinger --display-id", ok_out(b"Display 0 (HWC display 0)\n".to_vec())),
        ("wm size", ok_out(b"Physical size: 1080x2400\n".to_vec())),
        ("wm density", ok_out(b"Physical density: 420\n".to_vec())),
        // Empty screencap -> FLAG_SECURE suspected
        ("screencap -p", ok_out(Vec::new())),
        // First uiautomator /dev/tty hits null root node, second fails, falls back to temp file
        (
            "uiautomator dump /dev/tty",
            ok_out(b"ERROR: null root node returned by UiTestAutomationBridge.\n".to_vec()),
        ),
        ("uiautomator dump /dev/tty", fail_out(1, "failed")),
        (
            "uiautomator dump /data/local/tmp/anycu_uidump.xml",
            ok_out(b"UI hierchary dumped to: /data/local/tmp/anycu_uidump.xml\n".to_vec()),
        ),
        ("cat /data/local/tmp/anycu_uidump.xml", ok_out(xml.as_bytes().to_vec())),
    ]));

    let driver = DefaultMobileDriver::with_runner(
        runner.clone(),
        Some(PathBuf::from("adb")),
        None,
    );

    let obs = driver.observe("emulator-5554", true, true).await.unwrap();
    assert!(obs.flag_secure_suspected);
    assert!(obs.png_bytes.is_none());
    let tree = obs.tree.expect("fallback XML should parse");
    assert_eq!(tree.roots[0].name.as_deref(), Some("OK"));
    assert_eq!(tree.roots[0].ref_id, "e1");

    let calls = runner.recorded_calls();
    assert!(calls.iter().any(|c| c.windows(2).any(|w| w == ["rm", "-f"])));
}

#[tokio::test]
async fn non_ascii_type_text_uses_adbkeyboard_or_returns_non_ascii_error() {
    // Case 1: No ADBKeyboard -> NonAsciiInput error
    let runner_no_ime = Arc::new(MockCommandRunner::new(vec![(
        "pm list packages com.android.adbkeyboard",
        ok_out(Vec::new()),
    )]));
    let driver_no_ime =
        DefaultMobileDriver::with_runner(runner_no_ime, Some(PathBuf::from("adb")), None);
    let err = driver_no_ime
        .type_text("emulator-5554", "你好", false)
        .await
        .unwrap_err();
    assert!(matches!(err, MobileError::NonAsciiInput(_)));

    // Case 2: ADBKeyboard installed -> broadcasts ADB_INPUT_B64
    let runner_ime = Arc::new(MockCommandRunner::new(vec![
        (
            "pm list packages com.android.adbkeyboard",
            ok_out(b"package:com.android.adbkeyboard\n".to_vec()),
        ),
        ("ADB_INPUT_B64", ok_out(b"Broadcast completed: result=0\n".to_vec())),
    ]));
    let driver_ime =
        DefaultMobileDriver::with_runner(runner_ime.clone(), Some(PathBuf::from("adb")), None);
    driver_ime
        .type_text("emulator-5554", "你好", false)
        .await
        .unwrap();
    assert!(
        runner_ime
            .recorded_calls()
            .iter()
            .any(|c| c.iter().any(|a| a == "ADB_INPUT_B64"))
    );
}

#[tokio::test]
async fn screenrecord_rejects_duplicate_and_gracefully_stops_and_pulls_mp4() {
    let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
    let runner = Arc::new(
        MockCommandRunner::new(vec![
            ("pkill -INT screenrecord", fail_out(1, "pkill not found")),
            ("pidof screenrecord", ok_out(b"4321\n".to_vec())),
            ("kill -2 4321", ok_out(Vec::new())),
            ("pidof screenrecord", ok_out(Vec::new())),
        ])
        .with_pull_payload(mp4_bytes.clone()),
    );
    let driver = Arc::new(DefaultMobileDriver::with_runner(
        runner.clone(),
        Some(PathBuf::from("adb")),
        None,
    ));
    let manager = MobileManager::new(driver);

    let tmp_dir = tempfile::tempdir().unwrap();
    let out_mp4 = tmp_dir.path().join("demo.mp4");
    let rec = manager
        .start_recording("emulator-5554", Some(out_mp4.to_str().unwrap()), Some(30))
        .await
        .unwrap();
    assert_eq!(rec.device_id, "emulator-5554");

    // Duplicate recording on same device must be rejected
    let dup = manager
        .start_recording("emulator-5554", Some(out_mp4.to_str().unwrap()), None)
        .await
        .unwrap_err();
    assert!(matches!(dup, MobileError::DuplicateRecording(_)));

    // Graceful stop signals SIGINT / kill -2, pulls MP4, and cleans remote file
    let final_path = manager.stop_recording("emulator-5554").await.unwrap();
    assert_eq!(std::fs::read(&final_path).unwrap(), mp4_bytes);
    let calls = runner.recorded_calls();
    assert!(calls.iter().any(|c| c.iter().any(|a| a == "pkill")));
    assert!(calls.iter().any(|c| c.windows(2).any(|w| w == ["kill", "-2"])));
    assert!(calls.iter().any(|c| c.windows(2).any(|w| w == ["rm", "-f"])));
}

#[tokio::test]
async fn manager_save_screenshot_get_logs_and_link_override_work() {
    let png = sample_png(200, 400);
    let runner = Arc::new(MockCommandRunner::new(vec![
        ("devices -l", ok_out(b"List of devices attached\nemulator-5554 device\n".to_vec())),
        ("ro.boot.qemu.avd_name", ok_out(b"twinklebot_e2e\n".to_vec())),
        ("ro.product.model", ok_out(b"Pixel\n".to_vec())),
        ("ro.build.version.release", ok_out(b"14\n".to_vec())),
        ("wm size", ok_out(b"Physical size: 1080x2400\n".to_vec())),
        ("-list-avds", ok_out(b"twinklebot_e2e\n".to_vec())),
        ("SurfaceFlinger --display-id", ok_out(b"Display 0\n".to_vec())),
        ("screencap -p", ok_out(png)),
        ("logcat -d -t 50", ok_out(b"I/ActivityManager: Displayed\nE/Crash: boom\n".to_vec())),
    ]));

    let driver = Arc::new(DefaultMobileDriver::with_runner(
        runner,
        Some(PathBuf::from("adb")),
        Some(PathBuf::from("emulator")),
    ));
    let manager = MobileManager::new(driver);

    // Save resized screenshot atomically inside temp_dir
    let tmp_dir = tempfile::tempdir().unwrap();
    let out_jpg = tmp_dir.path().join("scaled.jpg");
    let saved = manager
        .save_screenshot("emulator-5554", out_jpg.to_str().unwrap(), Some(100))
        .await
        .unwrap();
    let decoded = image::open(&saved).unwrap();
    assert_eq!(decoded.width(), 50);
    assert_eq!(decoded.height(), 100);

    // Filter and save logs atomically
    let out_log = tmp_dir.path().join("app.log");
    let logs = manager
        .get_logs(
            "emulator-5554",
            Some(50),
            Some(&["crash".to_string()]),
            Some(out_log.to_str().unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(logs, vec!["E/Crash: boom"]);
    assert_eq!(std::fs::read_to_string(&out_log).unwrap(), "E/Crash: boom");

    // Link override rebases viewport when live window resizes
    let win = WindowInfo {
        target: TargetId::DesktopWindow {
            app_id: "qemu-system-x86_64.exe".into(),
            pid: 55,
            window_id: 99,
        },
        app_name: "qemu-system-x86_64".into(),
        title: "Android Emulator - twinklebot_e2e:5554".into(),
        bounds: Rect {
            x: 100.0,
            y: 100.0,
            width: 800.0,
            height: 1600.0,
        },
        is_minimized: false,
        is_focused: false,
    };
    manager
        .set_linked_window(
            "emulator-5554",
            Some(LinkedEmulatorWindow {
                window_target: win.target.clone(),
                emulator_kind: EmulatorKind::AndroidStudioAvd,
                window_bounds: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 400.0,
                    height: 800.0,
                },
                viewport_rect: Rect {
                    x: 10.0,
                    y: 20.0,
                    width: 380.0,
                    height: 760.0,
                },
                calibrated: true,
            }),
        )
        .await
        .unwrap();

    let env = manager.discover_environment(&[win]).await;
    assert_eq!(env.devices.len(), 1);
    assert_eq!(env.offline_emulators.len(), 1);
    let linked = env.devices[0].linked_window.as_ref().unwrap();
    assert_eq!(linked.platform_kind_check(), EmulatorKind::AndroidStudioAvd);
    assert!((linked.viewport_rect.width - 760.0).abs() < 1e-6);
}

trait LinkedExt {
    fn platform_kind_check(&self) -> EmulatorKind;
}
impl LinkedExt for LinkedEmulatorWindow {
    fn platform_kind_check(&self) -> EmulatorKind {
        self.emulator_kind
    }
}

#[test]
fn validation_boundary_cases_flags_whitespace_symlinks_and_shell_escapes() {
    use anycu_mobile::validation::validate_safe_output_path_within;
    use anycu_mobile::{
        escape_adb_shell_text, validate_connect_address, validate_device_id,
        validate_package_name, validate_safe_output_path,
    };

    // Connect address: reject flags, whitespace, shell metachars; allow IPv4/IPv6 + port
    assert!(validate_connect_address("127.0.0.1:5555").is_ok());
    assert!(validate_connect_address("[::1]:5555").is_ok());
    assert!(validate_connect_address("  127.0.0.1:5555  ").is_ok());
    assert!(validate_connect_address("-s").is_err());
    assert!(validate_connect_address("--help").is_err());
    assert!(validate_connect_address("127.0.0.1:5555 --flag").is_err());
    assert!(validate_connect_address("127.0.0.1:5555;id").is_err());
    assert!(validate_connect_address("127.0.0.1:5555\nid").is_err());
    assert!(validate_connect_address("").is_err());
    assert!(validate_connect_address(&"a".repeat(257)).is_err());

    assert!(validate_device_id("-t").is_err());
    assert!(validate_device_id("dev 1").is_err());
    assert!(validate_package_name("com.example.app;rm").is_err());

    // Shell escaping for every shell metacharacter
    let special = r#"$`\; &|"'( )<> *~#!?[]{}"#;
    let escaped = escape_adb_shell_text(special).unwrap();
    assert_eq!(
        escaped,
        r#"\$\`\\\;%s\&\|\"\'\(%s\)\<\>%s\*\~\#\!\?\[\]\{\}"#
    );
    assert!(escape_adb_shell_text("a\tb").is_err());
    assert!(escape_adb_shell_text("a\0b").is_err());

    // Output path safety: traversal, NUL, and symlinks
    let root_dir = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let root = root_dir.path().canonicalize().unwrap();
    let outside = outside_dir.path().canonicalize().unwrap();

    assert!(validate_safe_output_path("../evil.png", &["png"]).is_err());
    assert!(validate_safe_output_path_within("sub/../../evil.png", &["png"], std::slice::from_ref(&root)).is_err());
    assert!(validate_safe_output_path_within("evil\0.png", &["png"], std::slice::from_ref(&root)).is_err());

    // Symlink tests on platforms / privileges that allow creating symlinks
    #[cfg(unix)]
    {
        let target_file = outside.join("secret.png");
        std::fs::write(&target_file, b"secret").unwrap();
        let sym_file = root.join("link.png");
        std::os::unix::fs::symlink(&target_file, &sym_file).unwrap();
        assert!(
            validate_safe_output_path_within(
                sym_file.to_str().unwrap(),
                &["png"],
                std::slice::from_ref(&root)
            )
            .is_err(),
            "must refuse overwriting symlink output file"
        );

        let sym_dir = root.join("escape_dir");
        std::os::unix::fs::symlink(&outside, &sym_dir).unwrap();
        assert!(
            validate_safe_output_path_within(
                sym_dir.join("out.png").to_str().unwrap(),
                &["png"],
                std::slice::from_ref(&root)
            )
            .is_err(),
            "must refuse symlink parent escaping allowed root"
        );
    }
    #[cfg(windows)]
    {
        let _ = outside;
    }
}

#[test]
fn uiautomator_xml_entities_cjk_zero_negative_bounds_and_nested_containers() {
    use anycu_mobile::parse_uiautomator_xml;
    use anycu_mobile::tree::parse_uiautomator_bounds;

    // Zero-area and inverted bounds return None; negative coordinates with positive span are kept
    assert!(parse_uiautomator_bounds("[10,10][10,100]").is_none());
    assert!(parse_uiautomator_bounds("[200,200][100,100]").is_none());
    assert!(parse_uiautomator_bounds("bad").is_none());
    let partial_offscreen = parse_uiautomator_bounds("[-40,10][60,110]").unwrap();
    assert_eq!(partial_offscreen.x, -40.0);
    assert_eq!(partial_offscreen.width, 100.0);

    // Non-finite right/bottom bounds must be rejected (not produce width = inf)
    assert!(
        parse_uiautomator_bounds("[0,0][inf,100]").is_none(),
        "infinite right bound must be rejected"
    );

    let xml = r#"
<hierarchy rotation="0">
  <node class="android.widget.FrameLayout" bounds="[0,0][1080,2400]" enabled="true" clickable="false">
    <node class="android.widget.LinearLayout" bounds="[0,100][1080,500]" enabled="true" clickable="false">
      <node text="设置 &amp; 隐私 &lt;1&gt; &quot;测试&quot;" content-desc="中文标签" class="android.widget.Button" bounds="[20,120][500,220]" enabled="true" clickable="true" />
      <node text="Zero" class="android.view.View" bounds="[0,0][0,0]" enabled="true" clickable="false" />
    </node>
  </node>
</hierarchy>
"#;
    let tree = parse_uiautomator_xml(xml, "dev").unwrap();
    assert_eq!(tree.roots.len(), 1);
    let inner = &tree.roots[0].children[0];
    assert_eq!(inner.ref_id, "e2");
    assert_eq!(inner.children.len(), 2);
    let btn = &inner.children[0];
    assert_eq!(btn.ref_id, "e3");
    assert_eq!(btn.name.as_deref(), Some("设置 & 隐私 <1> \"测试\""));
    assert_eq!(btn.description.as_deref(), Some("中文标签"));
    assert!(inner.children[1].bounds.is_none());

    // Malformed mismatched closing tag returns ParseError
    assert!(parse_uiautomator_xml("<hierarchy><node></wrong></hierarchy>", "dev").is_err());
}

#[test]
fn uiautomator_extract_self_closing_and_reject_truncated_xml() {
    use anycu_mobile::parse_uiautomator_xml;
    use anycu_mobile::tree::extract_uiautomator_xml;

    let empty_screen = "UI hierchary dumped to: /dev/tty\n<hierarchy rotation=\"0\" />\n";
    assert!(
        extract_uiautomator_xml(empty_screen).is_some(),
        "self-closing <hierarchy ... /> must be extracted"
    );

    let truncated = r#"<hierarchy rotation="0"><node text="Pay" class="android.widget.Button" bounds="[10,10][200,80]" clickable="true">"#;
    assert!(
        parse_uiautomator_xml(truncated, "dev").is_err(),
        "truncated UIAutomator XML with unclosed <node> must return ParseError instead of silent empty tree"
    );
}

#[tokio::test]
async fn concurrent_start_and_stop_recording_enforce_uniqueness_and_cleanup() {
    let mp4_bytes = b"\x00\x00\x00\x18ftypmp42".to_vec();
    let runner = Arc::new(
        MockCommandRunner::new(vec![
            ("pkill -INT screenrecord", ok_out(Vec::new())),
            ("pidof screenrecord", ok_out(Vec::new())),
            ("pkill -INT screenrecord", ok_out(Vec::new())),
            ("pidof screenrecord", ok_out(Vec::new())),
        ])
        .with_pull_payload(mp4_bytes),
    );
    let driver = Arc::new(DefaultMobileDriver::with_runner(
        runner,
        Some(PathBuf::from("adb")),
        None,
    ));
    let manager = Arc::new(MobileManager::new(driver));
    let tmp_dir = tempfile::tempdir().unwrap();
    let out1 = tmp_dir.path().join("r1.mp4");
    let out2 = tmp_dir.path().join("r2.mp4");

    let (r1, r2) = tokio::join!(
        manager.start_recording("emulator-5554", Some(out1.to_str().unwrap()), Some(10)),
        manager.start_recording("emulator-5554", Some(out2.to_str().unwrap()), Some(10)),
    );
    assert!(r1.is_ok() ^ r2.is_ok(), "exactly one concurrent start_recording must win");
    let err = r1.err().or_else(|| r2.err()).unwrap();
    assert!(matches!(err, MobileError::DuplicateRecording(_)));

    let (s1, s2) = tokio::join!(
        manager.stop_recording("emulator-5554"),
        manager.stop_recording("emulator-5554"),
    );
    assert!(s1.is_ok() ^ s2.is_ok(), "exactly one concurrent stop_recording must succeed");
    assert!(manager.active_recording_devices().await.is_empty());
}

#[tokio::test]
async fn adb_open_url_and_set_clipboard_shell_quote_arguments_against_splitting_and_injection() {
    let runner = Arc::new(MockCommandRunner::new(Vec::<(&str, Result<CommandOutput, MobileError>)>::new()));
    let driver = DefaultMobileDriver::with_runner(
        runner.clone(),
        Some(PathBuf::from("adb")),
        None,
    );

    driver
        .open_url("emulator-5554", "https://example.com/search?a=1&b=$(id)")
        .await
        .unwrap();
    driver
        .set_clipboard("emulator-5554", "hello world; rm -rf /tmp/x")
        .await
        .unwrap();

    let calls = runner.recorded_calls();
    let open_call = calls
        .iter()
        .find(|c| c.iter().any(|a| a == "am"))
        .expect("am start call recorded");
    let url_arg = open_call.last().unwrap();
    assert!(
        url_arg.starts_with('\'') && url_arg.ends_with('\''),
        "adb shell am start URL argument must be POSIX-single-quoted so '&' and '$(...)' are not interpreted by device /system/bin/sh; got {url_arg:?}"
    );

    let clip_call = calls
        .iter()
        .find(|c| c.iter().any(|a| a == "clipboard"))
        .expect("clipboard set call recorded");
    let clip_arg = clip_call.last().unwrap();
    assert!(
        clip_arg.starts_with('\'') && clip_arg.ends_with('\''),
        "adb shell cmd clipboard set text must be POSIX-single-quoted so spaces and ';' are not interpreted by device /system/bin/sh; got {clip_arg:?}"
    );
}

#[tokio::test]
async fn rotated_landscape_observe_uses_live_screenshot_orientation_over_portrait_wm_size() {
    let landscape_png = sample_png(2400, 1080);
    let runner = Arc::new(MockCommandRunner::new(vec![
        ("SurfaceFlinger --display-id", ok_out(b"Display 0\n".to_vec())),
        // wm size reports physical panel dimensions (1080x2400) even in landscape
        ("wm size", ok_out(b"Physical size: 1080x2400\n".to_vec())),
        ("wm density", ok_out(b"Physical density: 420\n".to_vec())),
        ("SurfaceFlinger --display-id", ok_out(b"Display 0\n".to_vec())),
        ("screencap -p", ok_out(landscape_png)),
    ]));
    let driver = DefaultMobileDriver::with_runner(runner, Some(PathBuf::from("adb")), None);

    let obs = driver.observe("emulator-5554", false, true).await.unwrap();
    assert_eq!(
        (obs.width, obs.height),
        (2400, 1080),
        "landscape screencap (2400x1080) must override portrait physical wm size (1080x2400)"
    );
}
