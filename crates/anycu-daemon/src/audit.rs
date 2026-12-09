use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MAX_AUDIT_LOG_BYTES: u64 = 2 * 1024 * 1024;
static AUDIT_FILE_LOCK: Mutex<()> = Mutex::new(());

/// Privacy-safe structured audit entry recorded by `anycu` daemon operations.
/// Never stores clipboard, typed text, or script source contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub ts_unix_ms: u64,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_note: Option<String>,
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn default_audit_log_path() -> PathBuf {
    let base = dirs::home_dir()
        .map(|h| h.join(".anycu"))
        .unwrap_or_else(|| std::env::temp_dir().join("anycu"));
    base.join("daemon.log")
}

pub fn record_audit_entry(entry: &AuditEntry) {
    let path = default_audit_log_path();
    let _ = record_audit_entry_at(&path, entry);
}

pub fn record_audit_entry_at(path: &Path, entry: &AuditEntry) -> std::io::Result<()> {
    let _guard = AUDIT_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(path)
        && meta.len() >= MAX_AUDIT_LOG_BYTES
    {
        let backup = path.with_extension("log.1");
        let _ = fs::remove_file(&backup);
        let _ = fs::rename(path, backup);
    }
    let line = serde_json::to_string(entry).unwrap_or_default();
    if line.is_empty() {
        return Ok(());
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")?;
    Ok(())
}

pub fn read_recent_audit_entries(path: &Path, limit: usize) -> Vec<AuditEntry> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<AuditEntry> = raw
        .lines()
        .rev()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                None
            } else {
                serde_json::from_str::<AuditEntry>(trimmed).ok()
            }
        })
        .take(limit)
        .collect();
    entries.reverse();
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn audit_log_appends_reads_and_rotates() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("daemon.log");

        for i in 0..5 {
            let entry = AuditEntry {
                ts_unix_ms: 1_700_000_000_000 + i,
                op: "click".into(),
                target: Some("com.example.App".into()),
                channel: Some("bg_msg".into()),
                ok: i != 2,
                verified: Some(i != 2),
                elapsed_ms: if i == 4 { 820 } else { 18 },
                error_code: if i == 2 {
                    Some("background_delivery_unsupported".into())
                } else {
                    None
                },
                delivery_note: Some("delivered via CGEventPostToPid".into()),
            };
            record_audit_entry_at(&path, &entry).unwrap();
        }

        let recent = read_recent_audit_entries(&path, 3);
        assert_eq!(recent.len(), 3);
        assert!(!recent[0].ok);
        assert_eq!(recent[2].elapsed_ms, 820);

        // Exceed rotation threshold and ensure `.log.1` backup is created cleanly.
        fs::write(&path, vec![b'x'; (MAX_AUDIT_LOG_BYTES as usize) + 8]).unwrap();
        record_audit_entry_at(&path, &recent[0]).unwrap();
        assert!(path.with_extension("log.1").exists());
        assert_eq!(read_recent_audit_entries(&path, 10).len(), 1);
    }
}
