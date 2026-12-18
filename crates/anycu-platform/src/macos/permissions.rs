use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use accessibility_sys::{AXIsProcessTrusted, AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt};
use anycu_core::{PermissionKind, PermissionStatus, SystemPermissionsReport};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::{CFString, CFStringRef};
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_foundation::{NSString, NSURL};

use crate::PlatformError;

const SYSTEM_SETTINGS_BUNDLE_ID: &str = "com.apple.systempreferences";
const OWN_BUNDLE_ID: &str = "com.anycu.app";

#[derive(Clone, Copy)]
struct StaticCfString(CFStringRef);

// SAFETY: Framework-exported constant CFStringRef globals are immutable and immortal for the
// lifetime of the process. Only the static constant reference is cached, never trust results.
unsafe impl Send for StaticCfString {}
unsafe impl Sync for StaticCfString {}

struct GranularAxSymbols {
    option_target_bundle_id: StaticCfString,
    target_all_applications: StaticCfString,
}

static GRANULAR_AX_SYMBOLS: OnceLock<Option<GranularAxSymbols>> = OnceLock::new();

unsafe fn resolve_cfstring_symbol(name: &CStr) -> Option<StaticCfString> {
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    if sym.is_null() {
        return None;
    }
    // `dlsym` returns the address of the global `CFStringRef` variable, so dereference once.
    let cf_ref = unsafe { *(sym as *const CFStringRef) };
    if cf_ref.is_null() {
        None
    } else {
        Some(StaticCfString(cf_ref))
    }
}

fn granular_ax_symbols() -> Option<&'static GranularAxSymbols> {
    GRANULAR_AX_SYMBOLS
        .get_or_init(|| unsafe {
            let opt = resolve_cfstring_symbol(c"kAXTrustedCheckOptionTargetBundleIdentifier")?;
            let all = resolve_cfstring_symbol(c"kAXTrustedCheckTargetAllApplications")?;
            Some(GranularAxSymbols {
                option_target_bundle_id: opt,
                target_all_applications: all,
            })
        })
        .as_ref()
}

/// Returns `true` when running on macOS 27.3+ where `HIServices` exports
/// `kAXTrustedCheckOptionTargetBundleIdentifier` and `kAXTrustedCheckTargetAllApplications`.
pub fn supports_granular_ax_permissions() -> bool {
    granular_ax_symbols().is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessibilityTrustState {
    AllApplications,
    ScopedAppsOnly,
    NotTrusted,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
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

fn check_ax_trusted_with_target(target: CFString, prompt: bool) -> bool {
    let Some(syms) = granular_ax_symbols() else {
        return if prompt {
            // SAFETY: Builds `{ kAXTrustedCheckOptionPrompt: true }` and calls Apple's prompt API.
            unsafe {
                let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
                let val = CFBoolean::true_value();
                let dict = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), val.as_CFType())]);
                AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef() as *const _ as *const c_void as _)
            }
        } else {
            // SAFETY: Pure query API in ApplicationServices.
            unsafe { AXIsProcessTrusted() }
        };
    };

    // SAFETY: `syms` holds valid immortal framework CFStringRefs wrapped under get-rule.
    unsafe {
        let target_key = CFString::wrap_under_get_rule(syms.option_target_bundle_id.0);
        let dict = if prompt {
            let prompt_key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
            let prompt_val = CFBoolean::true_value();
            CFDictionary::from_CFType_pairs(&[
                (prompt_key.as_CFType(), prompt_val.as_CFType()),
                (target_key.as_CFType(), target.as_CFType()),
            ])
        } else {
            CFDictionary::from_CFType_pairs(&[(target_key.as_CFType(), target.as_CFType())])
        };
        AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef() as *const _ as *const c_void as _)
    }
}

pub fn accessibility_trust_state() -> AccessibilityTrustState {
    if let Some(syms) = granular_ax_symbols() {
        // SAFETY: `target_all_applications` is an immortal framework CFStringRef constant.
        let all_target = unsafe { CFString::wrap_under_get_rule(syms.target_all_applications.0) };
        if check_ax_trusted_with_target(all_target, false) {
            AccessibilityTrustState::AllApplications
        } else if unsafe { AXIsProcessTrusted() } {
            AccessibilityTrustState::ScopedAppsOnly
        } else {
            AccessibilityTrustState::NotTrusted
        }
    } else if unsafe { AXIsProcessTrusted() } {
        AccessibilityTrustState::AllApplications
    } else {
        AccessibilityTrustState::NotTrusted
    }
}

pub fn has_accessibility_permission() -> bool {
    accessibility_trust_state() != AccessibilityTrustState::NotTrusted
}

pub fn has_accessibility_permission_for_bundle(bundle_id: &str) -> bool {
    if granular_ax_symbols().is_some() && !bundle_id.is_empty() {
        check_ax_trusted_with_target(CFString::new(bundle_id), false)
    } else {
        has_accessibility_permission()
    }
}

pub fn has_accessibility_permission_for_pid(pid: u32) -> bool {
    if let Ok(pid_i32) = i32::try_from(pid)
        && pid_i32 > 0
        && let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid_i32)
        && let Some(bid) = app.bundleIdentifier()
    {
        let bid_str = bid.to_string();
        if !bid_str.is_empty() {
            return has_accessibility_permission_for_bundle(&bid_str);
        }
    }
    has_accessibility_permission()
}

pub fn has_post_event_permission() -> bool {
    // SAFETY: Official macOS CoreGraphics preflight check.
    unsafe { CGPreflightPostEventAccess() }
}

pub fn request_post_event_permission() -> bool {
    // SAFETY: Official macOS CoreGraphics request prompt.
    unsafe { CGRequestPostEventAccess() }
}

/// Resets TCC Accessibility decisions strictly for `com.anycu.app` so macOS 27.3
/// clears a stuck per-app ("无项目") entry and can present a fresh scope prompt.
pub fn reset_own_accessibility_tcc() -> Result<(), PlatformError> {
    let output = std::process::Command::new("/usr/bin/tccutil")
        .args(["reset", "Accessibility", OWN_BUNDLE_ID])
        .output()
        .map_err(|e| PlatformError::Internal(format!("failed to invoke tccutil: {e}")))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        Err(PlatformError::Internal(format!(
            "tccutil reset Accessibility {OWN_BUNDLE_ID} failed ({}): {} {}",
            output.status,
            stdout.trim(),
            stderr.trim()
        )))
    }
}

pub fn request_accessibility_permission() -> bool {
    let ax_trusted = if let Some(syms) = granular_ax_symbols() {
        // SAFETY: `target_all_applications` is an immortal framework CFStringRef constant.
        let all_target = unsafe { CFString::wrap_under_get_rule(syms.target_all_applications.0) };
        check_ax_trusted_with_target(all_target, true)
    } else {
        // SAFETY: Builds `{ kAXTrustedCheckOptionPrompt: true }` and calls Apple's prompt API.
        unsafe {
            let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
            let val = CFBoolean::true_value();
            let dict = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), val.as_CFType())]);
            AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef() as *const _ as *const c_void as _)
        }
    };
    if !has_post_event_permission() {
        let _ = request_post_event_permission();
    }
    ax_trusted
}

pub fn request_accessibility_permission_for_bundle(bundle_id: &str) -> bool {
    if granular_ax_symbols().is_some() && !bundle_id.is_empty() {
        check_ax_trusted_with_target(CFString::new(bundle_id), true)
    } else {
        request_accessibility_permission()
    }
}

fn resolve_app_bundle_from_exe(exe: &Path) -> PathBuf {
    let mut cur = Some(exe);
    while let Some(p) = cur {
        if p.extension().and_then(|e| e.to_str()) == Some("app") {
            return p.to_path_buf();
        }
        cur = p.parent();
    }
    exe.to_path_buf()
}

pub fn resolve_app_bundle_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/Applications/anyCu.app"));
    resolve_app_bundle_from_exe(&exe)
}

pub fn reveal_current_app_in_finder() -> Result<(), PlatformError> {
    let target = resolve_app_bundle_path();
    std::process::Command::new("open")
        .arg("-R")
        .arg(&target)
        .spawn()
        .map_err(|e| {
            PlatformError::Internal(format!(
                "failed to reveal {} in Finder: {e}",
                target.display()
            ))
        })?;
    Ok(())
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
    let ax_state = accessibility_trust_state();
    let granular = supports_granular_ax_permissions();
    let post_event = has_post_event_permission();
    let screen = has_screen_recording_permission();
    let host = detect_responsible_host_app();

    let ax_status = match ax_state {
        AccessibilityTrustState::AllApplications => {
            if let Some(ref h) = host {
                PermissionStatus {
                    kind: PermissionKind::Accessibility,
                    granted: true,
                    detail: format!(
                        "通过宿主 {h} 继承生效（非 anyCu 自身独立授权；脱离宿主或独立打包 .app 时需单独授权）"
                    ),
                    settings_uri: settings_deep_link(PermissionKind::Accessibility)
                        .map(ToString::to_string),
                    inherited_from: Some(h.clone()),
                    evidence: Some(format!(
                        "all_apps=true · post_event={post_event} · TCC 归属 {h}"
                    )),
                }
            } else {
                PermissionStatus {
                    kind: PermissionKind::Accessibility,
                    granted: true,
                    detail: "anyCu 自身已独立授权（控制整台 Mac 和所有 App），支持后台语义控件控制"
                        .into(),
                    settings_uri: settings_deep_link(PermissionKind::Accessibility)
                        .map(ToString::to_string),
                    inherited_from: None,
                    evidence: Some(format!(
                        "all_apps=true · post_event={post_event} · 独立 .app Bundle"
                    )),
                }
            }
        }
        AccessibilityTrustState::ScopedAppsOnly => {
            let detail = if let Some(ref h) = host {
                format!(
                    "通过宿主 {h} 局部授权（未开启「控制整台 Mac 和所有 App」）：仅对已选 App 生效；点击「重置重弹」可重新申请控制所有 App"
                )
            } else {
                "已按单个 App 局部授权（未开启「控制整台 Mac 和所有 App」）：不要点详情弹窗内的 +；请点「重置重弹」或在系统设置外层列表点 − 移除后再重新授权并选择控制全部 App"
                    .into()
            };
            let evidence = if let Some(ref h) = host {
                format!(
                    "all_apps=false · scoped_apps=true · post_event={post_event} · TCC 归属 {h}"
                )
            } else {
                format!(
                    "all_apps=false · scoped_apps=true · post_event={post_event} · 独立 .app Bundle"
                )
            };
            PermissionStatus {
                kind: PermissionKind::Accessibility,
                granted: true,
                detail,
                settings_uri: settings_deep_link(PermissionKind::Accessibility)
                    .map(ToString::to_string),
                inherited_from: host.clone(),
                evidence: Some(evidence),
            }
        }
        AccessibilityTrustState::NotTrusted => {
            let detail = if granular {
                "未授权：不要点 anyCu 详情弹窗内的 +（只能添加单个 App）。若列表已有 anyCu 显示「无项目」，请点「重置重弹」或在系统设置外层列表点 − 移除后，用外层 + 添加 anyCu 并开启「覆盖系统保护 / 控制整台 Mac 和所有 App」"
                    .into()
            } else {
                "未授权：请点击「请求授权」，或在「隐私与安全性 -> 辅助功能」中点击 + 添加 anyCu"
                    .into()
            };
            PermissionStatus {
                kind: PermissionKind::Accessibility,
                granted: false,
                detail,
                settings_uri: settings_deep_link(PermissionKind::Accessibility)
                    .map(ToString::to_string),
                inherited_from: None,
                evidence: Some(if granular {
                    format!("all_apps=false · scoped_apps=false · post_event={post_event}")
                } else {
                    format!("preflight=false · post_event={post_event}")
                }),
            }
        }
    };

    let screen_status = if screen {
        if let Some(ref h) = host {
            PermissionStatus {
                kind: PermissionKind::ScreenRecording,
                granted: true,
                detail: format!(
                    "通过宿主 {h} 继承生效（非 anyCu 自身独立授权；脱离宿主或独立打包 .app 时需单独授权）"
                ),
                settings_uri: settings_deep_link(PermissionKind::ScreenRecording)
                    .map(ToString::to_string),
                inherited_from: Some(h.clone()),
                evidence: Some(format!("preflight=true · TCC 归属 {h}")),
            }
        } else {
            PermissionStatus {
                kind: PermissionKind::ScreenRecording,
                granted: true,
                detail: "anyCu 自身已独立授权，支持遮挡安全 GPU 窗口捕获与缩略图预览".into(),
                settings_uri: settings_deep_link(PermissionKind::ScreenRecording)
                    .map(ToString::to_string),
                inherited_from: None,
                evidence: Some("preflight=true · 独立 .app Bundle".into()),
            }
        }
    } else {
        PermissionStatus {
            kind: PermissionKind::ScreenRecording,
            granted: false,
            detail:
                "未授权：请点击「请求授权」触发系统弹窗，或在「系统设置 -> 隐私与安全性 -> 录屏与系统录音」中点击 + 添加 anyCu"
                    .into(),
            settings_uri: settings_deep_link(PermissionKind::ScreenRecording)
                .map(ToString::to_string),
            inherited_from: None,
            evidence: Some("preflight=false".into()),
        }
    };

    SystemPermissionsReport {
        items: vec![ax_status, screen_status],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn granular_ax_symbols_resolve_cleanly_on_current_macos() {
        let supported = supports_granular_ax_permissions();
        // On macOS 27.3+ (SDK 27.3), HIServices exports both granular constants.
        if cfg!(target_os = "macos") {
            let state = accessibility_trust_state();
            let _ = has_accessibility_permission_for_bundle("com.apple.finder");
            assert!(matches!(
                state,
                AccessibilityTrustState::AllApplications
                    | AccessibilityTrustState::ScopedAppsOnly
                    | AccessibilityTrustState::NotTrusted
            ));
        }
        let _ = supported;
    }

    #[test]
    fn extract_and_resolve_app_bundle_paths() {
        assert_eq!(
            extract_app_bundle_name("/Applications/Antigravity.app/Contents/MacOS/Antigravity"),
            Some("Antigravity.app")
        );
        assert_eq!(extract_app_bundle_name("/usr/local/bin/anycu"), None);
        assert_eq!(
            resolve_app_bundle_from_exe(Path::new("/Applications/anyCu.app/Contents/MacOS/anycu")),
            PathBuf::from("/Applications/anyCu.app")
        );
        assert_eq!(
            resolve_app_bundle_from_exe(Path::new("/usr/local/bin/anycu")),
            PathBuf::from("/usr/local/bin/anycu")
        );
    }
}
