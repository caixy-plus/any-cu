//! Read-only physical HID activity watchdog for L3 `LockScreenGuardian`.
//! Observes physical idle time strictly read-only (`NO_GLOBAL_HID_INJECTION`);
//! revokes lease and triggers immediate lock upon any human touch.

use std::path::PathBuf;

use crate::lease::revoke_lease_at;

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(source_state_id: i32, event_type: u32) -> f64;
}

/// Read-only query returning seconds since any physical HID input event on macOS.
pub fn hid_idle_seconds() -> Option<f64> {
    #[cfg(target_os = "macos")]
    {
        // kCGEventSourceStateHIDSystemState = 1, kCGAnyInputEventType = !0u32
        let secs = unsafe { CGEventSourceSecondsSinceLastEventType(1, u32::MAX) };
        if secs.is_finite() && secs >= 0.0 {
            Some(secs)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Pure transition detector: returns `true` when physical idle time dropped (fresh physical event)
/// or sits below the immediate touch threshold `< 0.25s`.
pub fn detect_physical_hid_touch(prev_idle_secs: f64, curr_idle_secs: f64) -> bool {
    if !prev_idle_secs.is_finite() || !curr_idle_secs.is_finite() || curr_idle_secs < 0.0 {
        return false;
    }
    curr_idle_secs < 0.25 || curr_idle_secs + 0.05 < prev_idle_secs
}

pub struct LockScreenGuardian {
    lease_path: PathBuf,
    last_idle_secs: f64,
    on_relock: Box<dyn FnMut() + Send>,
}

impl LockScreenGuardian {
    pub fn with_callbacks(
        lease_path: PathBuf,
        initial_idle_secs: f64,
        on_relock: impl FnMut() + Send + 'static,
    ) -> Self {
        Self {
            lease_path,
            last_idle_secs: initial_idle_secs,
            on_relock: Box::new(on_relock),
        }
    }

    pub fn new(lease_path: PathBuf) -> Self {
        let initial = hid_idle_seconds().unwrap_or(5.0);
        Self::with_callbacks(lease_path, initial, || {
            let _ = anycu_platform::wake::lock_screen_immediate();
        })
    }

    /// Inspects a newly sampled HID idle duration; if physical interaction occurred,
    /// immediately revokes the lease file and runs the lock callback.
    pub fn evaluate_idle_sample(&mut self, curr_idle_secs: f64) -> bool {
        if !curr_idle_secs.is_finite() || curr_idle_secs < 0.0 {
            return false;
        }
        let touched = detect_physical_hid_touch(self.last_idle_secs, curr_idle_secs);
        self.last_idle_secs = curr_idle_secs;
        if touched {
            let _ = revoke_lease_at(&self.lease_path);
            (self.on_relock)();
            return true;
        }
        false
    }

    pub fn poll_once(&mut self) -> bool {
        if let Some(secs) = hid_idle_seconds() {
            self.evaluate_idle_sample(secs)
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::*;
    use crate::lease::{GuardianLease, read_lease_from, write_lease_to};

    #[test]
    fn hid_watchdog_triggers_immediate_relock_on_physical_activity() {
        let dir = std::env::temp_dir().join(format!("anycu-watchdog-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("lease.json");
        let lease = GuardianLease::new("w-1", 1000, 600, "guarded");
        write_lease_to(&path, &lease).unwrap();

        let locked = Arc::new(AtomicBool::new(false));
        let locked_cb = Arc::clone(&locked);
        let mut guardian = LockScreenGuardian::with_callbacks(path.clone(), 4.0, move || {
            locked_cb.store(true, Ordering::SeqCst);
        });

        // No physical touch when idle time keeps climbing cleanly.
        assert!(!guardian.evaluate_idle_sample(5.2));
        assert!(!locked.load(Ordering::SeqCst));

        // Idle time drops suddenly when user touches trackpad/keyboard -> immediate revoke + lock.
        assert!(guardian.evaluate_idle_sample(0.12));
        assert!(locked.load(Ordering::SeqCst));
        assert!(read_lease_from(&path).unwrap().revoked);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hid_watchdog_ignores_non_finite_and_negative_samples() {
        let dir = std::env::temp_dir().join(format!("anycu-watchdog-nan-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("lease.json");
        let lease = GuardianLease::new("w-nan", 1000, 600, "guarded");
        write_lease_to(&path, &lease).unwrap();

        let locked = Arc::new(AtomicBool::new(false));
        let locked_cb = Arc::clone(&locked);
        let mut guardian = LockScreenGuardian::with_callbacks(path.clone(), 4.0, move || {
            locked_cb.store(true, Ordering::SeqCst);
        });

        assert!(!guardian.evaluate_idle_sample(f64::NAN));
        assert!(!guardian.evaluate_idle_sample(f64::INFINITY));
        assert!(!guardian.evaluate_idle_sample(f64::NEG_INFINITY));
        assert!(!guardian.evaluate_idle_sample(-1.0));
        assert!(!locked.load(Ordering::SeqCst));
        assert!(!read_lease_from(&path).unwrap().revoked);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
