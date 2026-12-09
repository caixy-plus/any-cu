use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MAX_AUDIT_LOG_BYTES: u64 = 4 * 1024 * 1024;
static AUDIT_FILE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObserveStageTimings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ax_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObserveStats {
    pub mode: String,
    pub ax_nodes: usize,
    pub ocr_nodes: usize,
    pub ocr_cached: bool,
    pub dirty_roi: bool,
    pub payload_bytes: usize,
}

/// Privacy-safe structured audit entry recorded by `anycu` daemon operations.
/// Never stores clipboard, typed text, or script source contents.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stages_ms: Option<ObserveStageTimings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obs_stats: Option<ObserveStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_script: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_streak: Option<u32>,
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
        let backup1 = path.with_extension("log.1");
        let backup2 = path.with_extension("log.2");
        if backup1.exists() {
            let _ = fs::remove_file(&backup2);
            let _ = fs::rename(&backup1, &backup2);
        }
        let _ = fs::rename(path, &backup1);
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
                ..Default::default()
            };
            record_audit_entry_at(&path, &entry).unwrap();
        }

        let recent = read_recent_audit_entries(&path, 3);
        assert_eq!(recent.len(), 3);
        assert!(!recent[0].ok);
        assert_eq!(recent[2].elapsed_ms, 820);

        // Exceed rotation threshold twice and ensure `.log.1` and `.log.2` are both maintained cleanly.
        fs::write(&path, vec![b'x'; (MAX_AUDIT_LOG_BYTES as usize) + 8]).unwrap();
        record_audit_entry_at(&path, &recent[0]).unwrap();
        assert!(path.with_extension("log.1").exists());
        fs::write(&path, vec![b'y'; (MAX_AUDIT_LOG_BYTES as usize) + 8]).unwrap();
        record_audit_entry_at(&path, &recent[0]).unwrap();
        assert!(path.with_extension("log.1").exists());
        assert!(path.with_extension("log.2").exists());
        assert_eq!(read_recent_audit_entries(&path, 10).len(), 1);

        // Backward-compatible deserialization of legacy AuditEntry lines without P4 fields.
        let legacy = r#"{"ts_unix_ms":1700000000000,"op":"observe","ok":true,"elapsed_ms":42}"#;
        let parsed: AuditEntry = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.op, "observe");
        assert!(parsed.stages_ms.is_none());
        assert!(parsed.stall_tag.is_none());
    }
}
