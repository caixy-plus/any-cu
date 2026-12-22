//! Dedicated windowless OS worker thread pinned to an isolated `CreateDesktopW` (`HDESK`)
//! via `SetThreadDesktop`, avoiding `ERROR_BUSY` on shared Tokio / Tauri UI threads.

use std::sync::mpsc;

use tokio::sync::oneshot;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, HDESK, OpenDesktopW, SetThreadDesktop,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::PCWSTR;

use crate::PlatformError;

type DesktopJob = Box<dyn FnOnce() + Send + 'static>;

enum WorkerCmd {
    Run(DesktopJob),
    Shutdown,
}

const DESKTOP_WORKER_ACCESS: u32 = 0x0001 | 0x0002 | 0x0040 | 0x0080 | 0x0100;

pub struct DesktopWorker {
    tx: mpsc::Sender<WorkerCmd>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl DesktopWorker {
    pub fn spawn(desktop_name: &str) -> Result<Self, PlatformError> {
        let (tx, rx) = mpsc::channel::<WorkerCmd>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let name_owned = desktop_name.to_string();

        let join = std::thread::Builder::new()
            .name(format!("anycu-hdesk-{name_owned}"))
            .spawn(move || {
                let mut wide: Vec<u16> = name_owned.encode_utf16().collect();
                wide.push(0);

                struct HdeskGuard(HDESK);
                impl Drop for HdeskGuard {
                    fn drop(&mut self) {
                        let _ = unsafe { CloseDesktop(self.0) };
                    }
                }
                struct ComGuard(bool);
                impl Drop for ComGuard {
                    fn drop(&mut self) {
                        if self.0 {
                            unsafe { CoUninitialize() };
                        }
                    }
                }
                struct RoGuard(bool);
                impl Drop for RoGuard {
                    fn drop(&mut self) {
                        if self.0 {
                            unsafe { RoUninitialize() };
                        }
                    }
                }

                let hdesk = match unsafe {
                    OpenDesktopW(
                        PCWSTR(wide.as_ptr()),
                        Default::default(),
                        false,
                        DESKTOP_ACCESS_FLAGS(DESKTOP_WORKER_ACCESS).0,
                    )
                } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("OpenDesktopW failed: {e}")));
                        return;
                    }
                };
                let hdesk_guard = HdeskGuard(hdesk);

                if let Err(e) = unsafe { SetThreadDesktop(hdesk_guard.0) } {
                    let _ = ready_tx.send(Err(format!("SetThreadDesktop failed: {e}")));
                    return;
                }

                let _com_guard = ComGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());
                let _ro_guard = RoGuard(unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok());
                let _ = ready_tx.send(Ok(()));

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WorkerCmd::Run(job) => job(),
                        WorkerCmd::Shutdown => break,
                    }
                }
            })
            .map_err(|e| PlatformError::Internal(format!("spawn desktop worker failed: {e}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                join: Some(join),
            }),
            Ok(Err(msg)) => {
                let _ = join.join();
                Err(PlatformError::Internal(msg))
            }
            Err(_) => {
                let _ = join.join();
                Err(PlatformError::Internal(
                    "desktop worker exited before ready".into(),
                ))
            }
        }
    }

    pub async fn run<F, R>(&self, f: F) -> Result<R, PlatformError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel::<R>();
        self.tx
            .send(WorkerCmd::Run(Box::new(move || {
                let _ = reply_tx.send(f());
            })))
            .map_err(|_| PlatformError::Internal("desktop worker channel closed".into()))?;
        reply_rx
            .await
            .map_err(|_| PlatformError::Internal("desktop worker dropped task reply".into()))
    }
}

impl Drop for DesktopWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerCmd::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}
