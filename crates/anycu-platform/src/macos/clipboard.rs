use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::{NSArray, NSString, NSURL};

use crate::PlatformError;
use crate::macos::input::post_key_sequence_to_pid;

/// Performs a background paste without polluting the user's clipboard:
/// snapshots `changeCount` and current string contents, pastes via `Cmd+V` to `pid`,
/// and restores the previous clipboard ONLY if `changeCount` was not bumped by a user copy in the meantime.
pub fn clipboard_safe_paste_to_pid(
    pid: u32,
    window_id: u64,
    text: &str,
) -> Result<bool, PlatformError> {
    let pb = NSPasteboard::generalPasteboard();
    // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
    let string_type = unsafe { NSPasteboardTypeString };

    let prev_text = pb.stringForType(string_type).map(|s| s.to_string());
    let _initial_count = pb.changeCount();

    pb.clearContents();
    let ns_text = NSString::from_str(text);
    let ok = pb.setString_forType(&ns_text, string_type);
    if !ok {
        return Err(PlatformError::Internal("failed to write temporary pasteboard text".into()));
    }
    let after_write_count = pb.changeCount();

    post_key_sequence_to_pid(pid, window_id, "cmd+v")?;
    thread::sleep(Duration::from_millis(80));

    // Only restore if the user did not perform a new copy during the 80ms paste settle window.
    let current_count = pb.changeCount();
    if current_count == after_write_count {
        pb.clearContents();
        if let Some(old) = prev_text {
            let ns_old = NSString::from_str(&old);
            pb.setString_forType(&ns_old, string_type);
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Performs a background file/folder paste (`PasteFormat::Files`) using `NSURL` file URLs written to
/// `NSPasteboard`, restoring prior clipboard string contents afterwards if the user did not copy concurrently.
pub fn clipboard_safe_paste_files_to_pid(
    pid: u32,
    window_id: u64,
    paths: &[PathBuf],
) -> Result<bool, PlatformError> {
    if paths.is_empty() {
        return Err(PlatformError::NotFound("no file paths supplied for file paste".into()));
    }
    let mut urls = Vec::with_capacity(paths.len());
    for p in paths {
        if !p.exists() {
            return Err(PlatformError::NotFound(format!(
                "file path does not exist: {}",
                p.display()
            )));
        }
        let abs = p.canonicalize().unwrap_or_else(|_| p.clone());
        let ns_path = NSString::from_str(&abs.to_string_lossy());
        let url = NSURL::fileURLWithPath(&ns_path);
        urls.push(url);
    }

    let pb = NSPasteboard::generalPasteboard();
    // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
    let string_type = unsafe { NSPasteboardTypeString };
    let prev_text = pb.stringForType(string_type).map(|s| s.to_string());

    let ns_urls = NSArray::from_retained_slice(&urls);
    pb.clearContents();
    // SAFETY: `NSArray<NSURL>` conforms to `NSPasteboardWriting` on macOS.
    let ok: bool = unsafe { objc2::msg_send![&*pb, writeObjects: &*ns_urls] };
    if !ok {
        return Err(PlatformError::Internal("NSPasteboard::writeObjects failed for file URLs".into()));
    }
    let after_write_count = pb.changeCount();

    post_key_sequence_to_pid(pid, window_id, "cmd+v")?;
    thread::sleep(Duration::from_millis(100));

    if pb.changeCount() == after_write_count {
        pb.clearContents();
        if let Some(old) = prev_text {
            let ns_old = NSString::from_str(&old);
            pb.setString_forType(&ns_old, string_type);
        }
        Ok(true)
    } else {
        Ok(false)
    }
}
