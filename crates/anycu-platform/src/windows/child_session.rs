//! Windows official `Child Sessions` (PiP session-level zero-hijack workspace) probing,
//! explicit user opt-in policy enablement, and IPC forwarding.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anycu_core::{DaemonRequest, DaemonResponse};
use serde::{Deserialize, Serialize};
use windows::Win32::System::RemoteDesktop::{
    WTSEnableChildSessions, WTSGetChildSessionId, WTSIsChildSessionsEnabled,
};
use windows::core::BOOL;

use crate::PlatformError;

pub const DEFAULT_CHILD_SESSION_IPC_ADDR: &str = "127.0.0.1:47891";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildSessionCapability {
    pub supported_os_sku: bool,
    pub policy_enabled: bool,
    pub active_child_session_id: Option<u32>,
    pub ipc_endpoint: String,
    pub ipc_reachable: bool,
    pub detail: String,
}

pub fn configured_child_session_endpoint() -> String {
    std::env::var("ANYCU_CHILD_SESSION_IPC")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CHILD_SESSION_IPC_ADDR.to_string())
}

fn check_endpoint_reachable(endpoint: &str) -> bool {
    let Ok(addr) = endpoint.parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(60)).is_ok()
}

pub fn probe_child_session_support() -> ChildSessionCapability {
    let mut enabled = BOOL(0);
    let supported = unsafe { WTSIsChildSessionsEnabled(&mut enabled) }.as_bool();
    let policy_enabled = supported && enabled.as_bool();

    let mut session_id: u32 = 0;
    let active_child_session_id = if policy_enabled
        && unsafe { WTSGetChildSessionId(&mut session_id) }.as_bool()
        && session_id > 0
    {
        Some(session_id)
    } else {
        None
    };

    let ipc_endpoint = configured_child_session_endpoint();
    let ipc_reachable =
        active_child_session_id.is_some() && check_endpoint_reachable(&ipc_endpoint);

    let detail = if !supported {
        "Child Sessions API unavailable on this Windows SKU (using CreateDesktopW worker)".into()
    } else if !policy_enabled {
        "Child Sessions disabled by policy (enable via admin `WTSEnableChildSessions`; using CreateDesktopW worker)".into()
    } else if active_child_session_id.is_none() {
        "Child Sessions policy enabled, no active child session yet (using CreateDesktopW worker)"
            .into()
    } else if !ipc_reachable {
        format!(
            "Child Session #{:?} active but daemon endpoint {ipc_endpoint} unreachable (using CreateDesktopW worker)",
            active_child_session_id
        )
    } else {
        format!(
            "Child Session #{:?} PiP ready via {ipc_endpoint} (independent DWM & lock-immune)",
            active_child_session_id
        )
    };

    ChildSessionCapability {
        supported_os_sku: supported,
        policy_enabled,
        active_child_session_id,
        ipc_endpoint,
        ipc_reachable,
        detail,
    }
}

/// Explicitly enables Windows Child Sessions policy when confirmed by an administrator CLI action.
/// Never invoked silently in background.
pub fn enable_child_sessions_policy() -> Result<(), PlatformError> {
    let ok = unsafe { WTSEnableChildSessions(true) }.as_bool();
    if !ok {
        return Err(PlatformError::PermissionRequired(
            anycu_core::PermissionKind::Accessibility,
        ));
    }
    Ok(())
}

pub fn send_child_session_rpc(
    endpoint: &str,
    req: &DaemonRequest,
) -> Result<DaemonResponse, PlatformError> {
    let addr: SocketAddr = endpoint
        .parse()
        .map_err(|e| PlatformError::Internal(format!("invalid child-session endpoint: {e}")))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| PlatformError::Internal(format!("connect child-session IPC failed: {e}")))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut payload = serde_json::to_string(req)
        .map_err(|e| PlatformError::Internal(format!("serialize IPC request failed: {e}")))?;
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| PlatformError::Internal(format!("write child-session IPC failed: {e}")))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| PlatformError::Internal(format!("read child-session IPC failed: {e}")))?;
    serde_json::from_str::<DaemonResponse>(line.trim())
        .map_err(|e| PlatformError::Internal(format!("parse child-session response failed: {e}")))
}
