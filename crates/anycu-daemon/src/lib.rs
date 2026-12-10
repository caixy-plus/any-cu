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
    IpcError, SingleInstanceGuard, acquire_single_instance_lock, acquire_single_instance_lock_at,
    bind_ipc_listener, default_ipc_socket_path, default_lock_file_path, send_ipc_request,
    serve_ipc, serve_ipc_listener,
};
pub use preview::PreviewHub;
