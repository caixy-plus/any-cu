pub mod audit;
pub mod engine;
pub mod ipc;
pub mod preview;
pub mod updater;

pub use audit::{
    AuditEntry, ObserveStageTimings, ObserveStats, default_audit_log_path,
    read_recent_audit_entries, record_audit_entry,
};
pub use engine::{AnyCuEngine, DetectedBrowserSummary, compute_highlight_norm};
pub use ipc::{
    DEFAULT_RELAUNCH_WAIT_LOCK_MS, IpcError, RELAUNCH_DEADLINE_UNIX_MS_ENV, SingleInstanceGuard,
    acquire_single_instance_lock, acquire_single_instance_lock_at,
    acquire_single_instance_lock_with_wait, acquire_single_instance_lock_with_wait_at,
    bind_ipc_listener, bind_ipc_listener_with_retry, default_ipc_socket_path,
    default_lock_file_path, parse_relaunch_wait_timeout, relaunch_deadline_unix_ms,
    relaunch_lock_wait_timeout, send_ipc_request, serve_ipc, serve_ipc_listener,
};
pub use preview::PreviewHub;
