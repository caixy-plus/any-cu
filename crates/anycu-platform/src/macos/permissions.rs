use std::ffi::{CStr, c_void};
use std::path::Path;

use accessibility_sys::{AXIsProcessTrusted, AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt};
use anycu_core::{PermissionKind, PermissionStatus, SystemPermissionsReport};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};

use crate::PlatformError;

const SYSTEM_SETTINGS_BUNDLE_ID: &str = "com.apple.systempreferences";

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

fn proc_executable_path(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: `proc_pidpath` writes a NUL-terminated path into `buf` up to `buf.len()`.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    let slice = &buf[..len as usize];
    let s = CStr::from_bytes_until_nul(slice)
        .ok()
        .map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from_utf8_lossy(slice).into_owned());
    Some(s)
}

fn proc_parent_pid(pid: i32) -> Option<i32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: `info` is valid for `PROC_PIDTBSDINFO` of `size` bytes.
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut c_void,
            size,
        )
    };
    if ret <= 0 {
        None
    } else {
        Some(info.pbi_ppid as i32)
    }
}

fn extract_app_bundle_name(path: &str) -> Option<&str> {
    let marker = ".app/Contents/MacOS/";
    let idx = path.find(marker)?;
    let up_to_app = &path[..idx + 4];
    Path::new(up_to_app).file_name()?.to_str()
}

/// Detects when `anycu` runs as a bare CLI binary under an ancestor `.app` bundle (e.g. `Antigravity.app`),
/// which causes macOS TCC to evaluate Accessibility / Screen Recording against the responsible host app.
pub fn detect_responsible_host_app() -> Option<String> {
    if let Ok(exe) = std::env::current_exe()
        && exe.to_string_lossy().contains(".app/Contents/MacOS/")
    {
        return None;
    }

    let mut pid = unsafe { libc::getppid() };
    let mut fallback: Option<String> = None;

    for _ in 0..16 {
        if pid <= 1 {
            break;
        }
        if let Some(path) = proc_executable_path(pid) {
            if let Some(app_name) = extract_app_bundle_name(&path) {
                return Some(format!("{app_name} (PID {pid})"));
            }
            if fallback.is_none()
                && let Some(base) = Path::new(&path).file_name().and_then(|n| n.to_str())
            {
                fallback = Some(format!("{base} (PID {pid})"));
            }
        }
        let Some(ppid) = proc_parent_pid(pid) else {
            break;
        };
        if ppid == pid {
            break;
        }
        pid = ppid;
    }

    Some(fallback.unwrap_or_else(|| "终端 / CLI 宿主进程".into()))
}

pub fn has_accessibility_permission() -> bool {
    // SAFETY: Pure query API in ApplicationServices.
    unsafe { AXIsProcessTrusted() }
}

pub fn request_accessibility_permission() -> bool {
    // SAFETY: Builds a CFDictionary `{ kAXTrustedCheckOptionPrompt: true }` and calls Apple's prompt API.
    unsafe {
        let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let val = CFBoolean::true_value();
        let dict = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), val.as_CFType())]);
        AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef() as *const _ as *const c_void as _)
    }
}

pub fn has_screen_recording_permission() -> bool {
    // SAFETY: Official macOS CoreGraphics preflight check.
    unsafe { CGPreflightScreenCaptureAccess() }
}

pub fn request_screen_recording_permission() -> bool {
    // SAFETY: Official macOS CoreGraphics request prompt.
    unsafe { CGRequestScreenCaptureAccess() }
}

pub fn settings_deep_link(kind: PermissionKind) -> Option<&'static str> {
    match kind {
        PermissionKind::Accessibility => {
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        }
        PermissionKind::ScreenRecording => {
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        }
        PermissionKind::ChromeRemoteDebugging => {
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")
        }
    }
}

pub fn open_permission_settings(kind: PermissionKind) -> Result<(), PlatformError> {
    let Some(uri) = settings_deep_link(kind) else {
        return Ok(());
    };
    let ns_str = NSString::from_str(uri);
    let url = NSURL::URLWithString(&ns_str)
        .ok_or_else(|| PlatformError::Internal(format!("invalid settings URI: {uri}")))?;
    let ws = NSWorkspace::sharedWorkspace();
    if ws.openURL(&url) {
        Ok(())
    } else {
        Err(PlatformError::Internal(format!(
            "failed to open System Settings URI: {uri}"
        )))
    }
}

pub fn is_system_settings_active() -> bool {
    let ws = NSWorkspace::sharedWorkspace();
    let Some(app) = ws.frontmostApplication() else {
        return false;
    };
    let Some(bid) = app.bundleIdentifier() else {
        return false;
    };
    bid.to_string() == SYSTEM_SETTINGS_BUNDLE_ID
}

pub fn check_permissions() -> SystemPermissionsReport {
    let ax = has_accessibility_permission();
    let screen = has_screen_recording_permission();
    let host = detect_responsible_host_app();

    let make_desktop_status = |kind: PermissionKind, granted: bool, capability: &str| {
        if granted {
            if let Some(ref h) = host {
                PermissionStatus {
                    kind,
                    granted: true,
                    detail: format!(
                        "通过宿主 {h} 继承生效（非 anyCu 自身独立授权；脱离宿主或独立打包 .app 时需单独授权）"
                    ),
                    settings_uri: settings_deep_link(kind).map(ToString::to_string),
                    inherited_from: Some(h.clone()),
                    evidence: Some(format!("preflight=true · TCC 归属 {h}")),
                }
            } else {
                PermissionStatus {
                    kind,
                    granted: true,
                    detail: format!("anyCu 自身已独立授权，{capability}"),
                    settings_uri: settings_deep_link(kind).map(ToString::to_string),
                    inherited_from: None,
                    evidence: Some("preflight=true · 独立 .app Bundle".into()),
                }
            }
        } else {
            PermissionStatus {
                kind,
                granted: false,
                detail: format!(
                    "未授权：请将 anyCu 拖入「隐私与安全性 -> {}」",
                    kind.display_name()
                ),
                settings_uri: settings_deep_link(kind).map(ToString::to_string),
                inherited_from: None,
                evidence: Some("preflight=false".into()),
            }
        }
    };

    SystemPermissionsReport {
        items: vec![
            make_desktop_status(
                PermissionKind::Accessibility,
                ax,
                "支持后台语义控件控制",
            ),
            make_desktop_status(
                PermissionKind::ScreenRecording,
                screen,
                "支持遮挡安全 GPU 窗口捕获与缩略图预览",
            ),
        ],
    }
}
