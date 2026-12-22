//! Unprivileged RAII OS wake / display-sleep assertions and physical-touch lock helper.

use crate::PlatformError;

/// Scoped OS assertion keeping the display and system awake while automation runs.
/// Drops automatically when idle so zero background power overrides persist (`ZERO_IDLE_OVERHEAD`).
pub struct WakeAssertionGuard {
    #[cfg(target_os = "macos")]
    display_id: Option<u32>,
    #[cfg(target_os = "macos")]
    system_id: Option<u32>,
    #[cfg(target_os = "windows")]
    request_handle: isize,
    #[cfg(target_os = "windows")]
    display_active: bool,
    #[cfg(target_os = "windows")]
    system_active: bool,
}

impl WakeAssertionGuard {
    pub fn acquire(reason: &str) -> Self {
        #[cfg(target_os = "macos")]
        {
            macos_wake::acquire(reason)
        }
        #[cfg(target_os = "windows")]
        {
            windows_wake::acquire(reason)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = reason;
            Self {}
        }
    }

    pub fn is_active(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.display_id.is_some() || self.system_id.is_some()
        }
        #[cfg(target_os = "windows")]
        {
            self.request_handle != 0 && (self.display_active || self.system_active)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            false
        }
    }
}

impl Drop for WakeAssertionGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            macos_wake::release(self.display_id.take(), self.system_id.take());
        }
        #[cfg(target_os = "windows")]
        {
            windows_wake::release(
                self.request_handle,
                self.display_active,
                self.system_active,
            );
            self.request_handle = 0;
            self.display_active = false;
            self.system_active = false;
        }
    }
}

/// Immediately locks the local screen when the user touches peripherals during L1 Leave Privacy Curtain.
pub fn lock_screen_immediate() -> Result<(), PlatformError> {
    #[cfg(target_os = "macos")]
    {
        macos_wake::lock_screen()
    }
    #[cfg(target_os = "linux")]
    {
        let status = std::process::Command::new("loginctl")
            .arg("lock-session")
            .status()
            .map_err(|e| PlatformError::Internal(format!("loginctl failed: {e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(PlatformError::Internal("loginctl lock-session failed".into()))
        }
    }
    #[cfg(target_os = "windows")]
    {
        let status = std::process::Command::new("rundll32.exe")
            .arg("user32.dll,LockWorkStation")
            .status()
            .map_err(|e| PlatformError::Internal(format!("LockWorkStation failed: {e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(PlatformError::Internal("LockWorkStation exited non-zero".into()))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_wake {
    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};

    use super::WakeAssertionGuard;
    use crate::PlatformError;

    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            assertion_level: u32,
            assertion_name: CFStringRef,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    }

    fn create_assertion(kind: &str, name: &str) -> Option<u32> {
        let cf_kind = CFString::new(kind);
        let cf_name = CFString::new(name);
        let mut id: u32 = 0;
        // SAFETY: Valid CFStringRefs and stack-allocated `u32` pointer.
        let rc = unsafe {
            IOPMAssertionCreateWithName(
                cf_kind.as_concrete_TypeRef(),
                K_IOPM_ASSERTION_LEVEL_ON,
                cf_name.as_concrete_TypeRef(),
                &mut id,
            )
        };
        if rc == 0 && id != 0 {
            Some(id)
        } else {
            None
        }
    }

    pub fn acquire(reason: &str) -> WakeAssertionGuard {
        let display_id = create_assertion("PreventUserIdleDisplaySleep", reason);
        let system_id = create_assertion("PreventUserIdleSystemSleep", reason);
        WakeAssertionGuard {
            display_id,
            system_id,
        }
    }

    pub fn release(display_id: Option<u32>, system_id: Option<u32>) {
        if let Some(id) = display_id {
            // SAFETY: Releases IOKit assertion ID returned by IOPMAssertionCreateWithName.
            unsafe {
                let _ = IOPMAssertionRelease(id);
            }
        }
        if let Some(id) = system_id {
            // SAFETY: Releases IOKit assertion ID returned by IOPMAssertionCreateWithName.
            unsafe {
                let _ = IOPMAssertionRelease(id);
            }
        }
    }

    pub fn lock_screen() -> Result<(), PlatformError> {
        let path = b"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login\0";
        let sym = b"SACLockScreenImmediate\0";
        // SAFETY: Runtime symbol resolution via dlopen/dlsym with C-callable zero-arg signature.
        unsafe {
            let handle = libc::dlopen(path.as_ptr().cast(), libc::RTLD_LAZY);
            if !handle.is_null() {
                let ptr = libc::dlsym(handle, sym.as_ptr().cast());
                if !ptr.is_null() {
                    let f: extern "C" fn() = std::mem::transmute(ptr);
                    f();
                    return Ok(());
                }
            }
        }
        let status = std::process::Command::new("/usr/bin/pmset")
            .arg("displaysleepnow")
            .status()
            .map_err(|e| PlatformError::Internal(format!("pmset displaysleepnow failed: {e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(PlatformError::Internal("unable to trigger macOS lock screen".into()))
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_wake {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Power::{
        PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired,
        PowerRequestSystemRequired, PowerSetRequest,
    };
    use windows::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };
    use windows::core::PWSTR;

    use super::WakeAssertionGuard;

    const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;

    pub fn acquire(reason: &str) -> WakeAssertionGuard {
        let mut reason_w: Vec<u16> = reason.encode_utf16().collect();
        reason_w.push(0);
        let ctx = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason_w.as_mut_ptr()),
            },
        };
        // SAFETY: `ctx` and `reason_w` remain live for the duration of `PowerCreateRequest`.
        let Ok(handle) = (unsafe { PowerCreateRequest(&ctx) }) else {
            return WakeAssertionGuard {
                request_handle: 0,
                display_active: false,
                system_active: false,
            };
        };
        let display_active = unsafe { PowerSetRequest(handle, PowerRequestDisplayRequired) }.is_ok();
        let system_active = unsafe { PowerSetRequest(handle, PowerRequestSystemRequired) }.is_ok();
        if !display_active && !system_active {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return WakeAssertionGuard {
                request_handle: 0,
                display_active: false,
                system_active: false,
            };
        }
        WakeAssertionGuard {
            request_handle: handle.0 as isize,
            display_active,
            system_active,
        }
    }

    pub fn release(request_handle: isize, display_active: bool, system_active: bool) {
        if request_handle == 0 {
            return;
        }
        let handle = HANDLE(request_handle as *mut core::ffi::c_void);
        // SAFETY: Process-scoped Power Request handle created by `PowerCreateRequest` may be
        // cleared and closed safely from any thread.
        unsafe {
            if display_active {
                let _ = PowerClearRequest(handle, PowerRequestDisplayRequired);
            }
            if system_active {
                let _ = PowerClearRequest(handle, PowerRequestSystemRequired);
            }
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_assertion_guard_acquires_and_releases_cleanly() {
        let guard = WakeAssertionGuard::acquire("anycu unit test wake assertion");
        #[cfg(target_os = "macos")]
        assert!(guard.is_active(), "IOPMAssertion should acquire on macOS");
        #[cfg(target_os = "windows")]
        assert!(guard.is_active(), "PowerCreateRequest should acquire on Windows");
        drop(guard);
    }

    #[test]
    fn wake_assertion_guard_supports_cross_thread_drop_and_repeat() {
        for i in 0..2 {
            let guard = WakeAssertionGuard::acquire(&format!("anycu cross-thread test {i}"));
            std::thread::spawn(move || {
                drop(guard);
            })
            .join()
            .expect("cross-thread WakeAssertionGuard drop must not panic");
        }
    }
}
