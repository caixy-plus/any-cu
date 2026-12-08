pub mod installer;
pub mod lease;
pub mod plugin_abi;
pub mod watchdog;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum LockHelperError {
    #[error(
        "explicit `--confirm-system-auth` flag is required before modifying macOS authorizationdb"
    )]
    ConfirmationRequired,
    #[error("root administrator privileges required (run with `sudo`)")]
    RootRequired,
    #[error("plist error: {0}")]
    Plist(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("system command failed: {0}")]
    CommandFailed(String),
}
