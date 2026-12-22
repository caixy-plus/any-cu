use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::LockHelperError;

pub const MAX_LEASE_TTL_SECS: u64 = 3600;
pub const DEFAULT_LEASE_PATH: &str = "/Library/Application Support/anyCu/guardian-lease.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardianLease {
    pub lease_id: String,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    pub task_summary: String,
    pub revoked: bool,
}

impl GuardianLease {
    pub fn new(
        lease_id: impl Into<String>,
        now_unix: u64,
        ttl_secs: u64,
        task_summary: impl Into<String>,
    ) -> Self {
        let clamped_ttl = ttl_secs.clamp(1, MAX_LEASE_TTL_SECS);
        Self {
            lease_id: lease_id.into(),
            issued_at_unix: now_unix,
            expires_at_unix: now_unix.saturating_add(clamped_ttl),
            task_summary: task_summary.into(),
            revoked: false,
        }
    }

    pub fn is_valid_at(&self, now_unix: u64) -> bool {
        !self.revoked && now_unix >= self.issued_at_unix && now_unix < self.expires_at_unix
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn default_lease_path() -> PathBuf {
    PathBuf::from(DEFAULT_LEASE_PATH)
}

pub fn read_lease_from(path: &Path) -> Option<GuardianLease> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<GuardianLease>(&raw).ok()
}

pub fn write_lease_to(path: &Path, lease: &GuardianLease) -> Result<(), LockHelperError> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static LEASE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    if let Some(parent) = path.parent() {
        if std::fs::symlink_metadata(parent)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(LockHelperError::Io(format!(
                "refusing to write lease under symlinked directory {}",
                parent.display()
            )));
        }
        std::fs::create_dir_all(parent).map_err(|e| LockHelperError::Io(e.to_string()))?;
    }
    let json = serde_json::to_string_pretty(lease)
        .map_err(|e| LockHelperError::Io(format!("serialize lease failed: {e}")))?;

    let seq = LEASE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("lease.json");
    let tmp = path.with_file_name(format!(".{fname}.tmp.{}.{seq}", std::process::id()));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let write_res = (|| -> Result<(), LockHelperError> {
        let mut f = opts
            .open(&tmp)
            .map_err(|e| LockHelperError::Io(format!("create temp lease failed: {e}")))?;
        f.write_all(json.as_bytes())
            .map_err(|e| LockHelperError::Io(format!("write temp lease failed: {e}")))?;
        f.sync_all()
            .map_err(|e| LockHelperError::Io(format!("sync temp lease failed: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| LockHelperError::Io(format!("chmod temp lease failed: {e}")))?;
        }
        std::fs::rename(&tmp, path)
            .map_err(|e| LockHelperError::Io(format!("rename temp lease failed: {e}")))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}

pub fn revoke_lease_at(path: &Path) -> Result<(), LockHelperError> {
    if !path.exists() {
        return Ok(());
    }
    if let Some(mut lease) = read_lease_from(path) {
        lease.revoked = true;
        return write_lease_to(path, &lease);
    }
    std::fs::remove_file(path).map_err(|e| LockHelperError::Io(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guardian_lease_validates_ttl_and_revocation() {
        let dir = std::env::temp_dir().join(format!("anycu-lease-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("lease.json");

        // Excess TTL clamps to MAX_LEASE_TTL_SECS (3600s).
        let mut lease = GuardianLease::new("l-1", 1000, 999_999, "batch job");
        assert_eq!(lease.expires_at_unix, 1000 + MAX_LEASE_TTL_SECS);
        assert!(lease.is_valid_at(1000));
        assert!(lease.is_valid_at(4599));
        assert!(!lease.is_valid_at(4600));

        write_lease_to(&path, &lease).unwrap();
        let read_back = read_lease_from(&path).unwrap();
        assert_eq!(read_back, lease);

        revoke_lease_at(&path).unwrap();
        let after_revoke = read_lease_from(&path).unwrap();
        assert!(after_revoke.revoked);
        assert!(!after_revoke.is_valid_at(1500));

        lease.revoked = true;
        assert!(!lease.is_valid_at(1500));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
