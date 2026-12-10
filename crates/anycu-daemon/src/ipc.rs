use std::path::{Path, PathBuf};
use std::sync::Arc;

use anycu_core::{ActionErrorCode, DaemonRequest, DaemonResponse};
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::{
    GenericFilePath, ListenerOptions, Name,
    tokio::{Stream, prelude::*},
};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::engine::AnyCuEngine;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub fn default_ipc_socket_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".anycu")
        .join("anycu.sock")
}

pub fn default_lock_file_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".anycu")
        .join("anycu.lock")
}

pub struct SingleInstanceGuard {
    _lock_file: std::fs::File,
    socket_path: Option<PathBuf>,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if let Some(sock) = &self.socket_path
            && sock.exists()
        {
            let _ = std::fs::remove_file(sock);
        }
    }
}

pub fn acquire_single_instance_lock_at(
    lock_path: &Path,
    socket_path: Option<PathBuf>,
) -> Result<Option<SingleInstanceGuard>, IpcError> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(SingleInstanceGuard {
            _lock_file: file,
            socket_path,
        })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(IpcError::Io(e)),
    }
}

pub fn acquire_single_instance_lock() -> Result<Option<SingleInstanceGuard>, IpcError> {
    let sock = (!cfg!(windows)).then(default_ipc_socket_path);
    acquire_single_instance_lock_at(&default_lock_file_path(), sock)
}

pub fn resolve_socket_name(custom_path: Option<&Path>) -> Result<Name<'static>, IpcError> {
    if let Some(p) = custom_path {
        #[cfg(windows)]
        {
            let s = p.to_string_lossy();
            if s.starts_with(r"\\.\pipe\") {
                return Ok(p.to_path_buf().to_fs_name::<GenericFilePath>()?);
            }
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for &b in s.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            return Ok(format!("anycu-ipc-{h:016x}").to_ns_name::<GenericNamespaced>()?);
        }
        #[cfg(not(windows))]
        {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            return Ok(p.to_path_buf().to_fs_name::<GenericFilePath>()?);
        }
    }

    #[cfg(windows)]
    {
        Ok("anycu-daemon.sock".to_ns_name::<GenericNamespaced>()?)
    }
    #[cfg(not(windows))]
    {
        let p = default_ipc_socket_path();
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Ok(p.to_fs_name::<GenericFilePath>()?)
    }
}

pub async fn bind_ipc_listener(
    custom_path: Option<PathBuf>,
) -> Result<interprocess::local_socket::tokio::Listener, IpcError> {
    if let Some(p) = &custom_path
        && p.exists()
    {
        let _ = std::fs::remove_file(p);
    } else if !cfg!(windows) {
        let p = default_ipc_socket_path();
        if p.exists() && Stream::connect(resolve_socket_name(None)?).await.is_err() {
            let _ = std::fs::remove_file(&p);
        }
    }

    let name = resolve_socket_name(custom_path.as_deref())?;
    let listener = ListenerOptions::new().name(name).create_tokio()?;
    Ok(listener)
}

pub async fn serve_ipc_listener(
    engine: Arc<AnyCuEngine>,
    listener: interprocess::local_socket::tokio::Listener,
) -> Result<(), IpcError> {
    engine.set_runtime_handle(tokio::runtime::Handle::current());

    loop {
        let conn = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("IPC accept error: {e}");
                continue;
            }
        };
        let eng = Arc::clone(&engine);
        tokio::spawn(async move {
            let mut reader = BufReader::new(&conn);
            let mut writer = &conn;
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let resp = match serde_json::from_str::<DaemonRequest>(line.trim()) {
                            Ok(req) => eng.dispatch(req).await,
                            Err(e) => DaemonResponse::Error {
                                code: ActionErrorCode::InternalError,
                                message: format!("invalid request JSON: {e}"),
                                missing_permission: None,
                                suggested_action: None,
                            },
                        };
                        let Ok(mut json) = serde_json::to_string(&resp) else {
                            break;
                        };
                        json.push('\n');
                        if writer.write_all(json.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = writer.flush().await;
                    }
                }
            }
        });
    }
}

pub async fn serve_ipc(
    engine: Arc<AnyCuEngine>,
    custom_path: Option<PathBuf>,
) -> Result<(), IpcError> {
    let listener = bind_ipc_listener(custom_path).await?;
    serve_ipc_listener(engine, listener).await
}

async fn connect_ipc_stream(custom_path: Option<&Path>) -> Result<Stream, IpcError> {
    #[cfg(windows)]
    {
        const ERROR_PIPE_BUSY: i32 = 231;
        for attempt in 0..20 {
            let name = resolve_socket_name(custom_path)?;
            match Stream::connect(name).await {
                Ok(conn) => return Ok(conn),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempt < 19 => {
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
                Err(e) => return Err(IpcError::Io(e)),
            }
        }
        unreachable!("loop returns on final attempt");
    }
    #[cfg(not(windows))]
    {
        let name = resolve_socket_name(custom_path)?;
        Ok(Stream::connect(name).await?)
    }
}

pub async fn send_ipc_request(
    custom_path: Option<&Path>,
    req: &DaemonRequest,
) -> Result<DaemonResponse, IpcError> {
    let conn = connect_ipc_stream(custom_path).await?;
    let mut reader = BufReader::new(&conn);
    let mut writer = &conn;

    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;

    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await?;
    let resp = serde_json::from_str::<DaemonResponse>(resp_line.trim())?;
    Ok(resp)
}
