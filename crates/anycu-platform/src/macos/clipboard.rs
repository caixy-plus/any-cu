use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use core_foundation::runloop::{CFRunLoop, CFRunLoopRunResult, kCFRunLoopDefaultMode};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::{NSArray, NSString, NSURL};

use crate::PlatformError;
use crate::macos::input::post_key_sequence_to_pid;

/// Waits for `duration` while pumping the current thread's `CFRunLoop` so macOS `pboard` XPC
/// callbacks never stall if called on a thread with pasteboard runloop sources.
fn settle_with_runloop(duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        let slice = rem.min(Duration::from_millis(40));
        if slice.is_zero() {
            break;
        }
        // SAFETY: `kCFRunLoopDefaultMode` is an immutable CoreFoundation global CFStringRef.
        let res = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, slice, false);
        if matches!(res, CFRunLoopRunResult::Finished | CFRunLoopRunResult::Stopped) {
            let rem_after = deadline.saturating_duration_since(Instant::now());
            if !rem_after.is_zero() {
                thread::sleep(rem_after.min(Duration::from_millis(20)));
            }
        }
    }
}

fn restore_clipboard_text(pb: &NSPasteboard, text: Option<&str>) {
    pb.clearContents();
    if let Some(old) = text {
        // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
        let string_type = unsafe { NSPasteboardTypeString };
        let types = NSArray::from_slice(&[string_type]);
        let null_owner: Option<&AnyObject> = None;
        let _: isize = unsafe { objc2::msg_send![pb, declareTypes: &*types, owner: null_owner] };
        let ns_old = NSString::from_str(old);
        pb.setString_forType(&ns_old, string_type);
    }
}

/// Performs a background paste without polluting the user's clipboard:
/// snapshots `changeCount` and current string contents, writes eager concrete pasteboard data
/// (`owner: nil` so zero lazy `CFRunLoop` promises can deadlock on worker threads), pastes via
/// `Cmd+V` to `pid`, and restores the previous clipboard ONLY if `changeCount` was not bumped by
/// a concurrent user copy.
pub fn clipboard_safe_paste_to_pid(
    pid: u32,
    window_id: u64,
    text: &str,
) -> Result<bool, PlatformError> {
    let pb = NSPasteboard::generalPasteboard();
    // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
    let string_type = unsafe { NSPasteboardTypeString };

    let prev_text = pb.stringForType(string_type).map(|s| s.to_string());

    pb.clearContents();
    let types = NSArray::from_slice(&[string_type]);
    let null_owner: Option<&AnyObject> = None;
    let _: isize = unsafe { objc2::msg_send![&*pb, declareTypes: &*types, owner: null_owner] };
    let ns_text = NSString::from_str(text);
    let ok = pb.setString_forType(&ns_text, string_type);
    if !ok {
        return Err(PlatformError::Internal(
            "failed to write temporary pasteboard text".into(),
        ));
    }
    let after_write_count = pb.changeCount();

    post_key_sequence_to_pid(pid, window_id, "cmd+v")?;
    settle_with_runloop(Duration::from_millis(180));

    // Only restore if the user did not perform a new copy during the settle window.
    if pb.changeCount() == after_write_count {
        restore_clipboard_text(&pb, prev_text.as_deref());
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Writes concrete file URL and legacy `NSFilenamesPboardType` payloads eagerly onto `pb`.
pub(crate) fn write_files_to_pasteboard(
    pb: &NSPasteboard,
    paths: &[PathBuf],
) -> Result<(), PlatformError> {
    if paths.is_empty() {
        return Err(PlatformError::NotFound(
            "no file paths supplied for file paste".into(),
        ));
    }
    let mut url_strings: Vec<Retained<NSString>> = Vec::with_capacity(paths.len());
    let mut ns_paths: Vec<Retained<NSString>> = Vec::with_capacity(paths.len());
    for p in paths {
        if !p.exists() {
            return Err(PlatformError::NotFound(format!(
                "file path does not exist: {}",
                p.display()
            )));
        }
        let abs = p.canonicalize().unwrap_or_else(|_| p.clone());
        if abs.is_file() {
            if let Err(e) = std::fs::File::open(&abs) {
                return Err(PlatformError::Internal(format!(
                    "cannot read file for paste `{}`: {e} (macOS may restrict ~/Downloads, ~/Desktop, or ~/Documents for anyCu.app)",
                    abs.display()
                )));
            }
        } else if abs.is_dir()
            && let Err(e) = std::fs::read_dir(&abs)
        {
            return Err(PlatformError::Internal(format!(
                "cannot read directory for paste `{}`: {e} (macOS may restrict ~/Downloads, ~/Desktop, or ~/Documents for anyCu.app)",
                abs.display()
            )));
        }
        let ns_path = NSString::from_str(&abs.to_string_lossy());
        let url = NSURL::fileURLWithPath(&ns_path);
        if let Some(s) = url.absoluteString() {
            url_strings.push(s);
        }
        ns_paths.push(ns_path);
    }

    let file_url_type = NSString::from_str("public.file-url");
    let filenames_type = NSString::from_str("NSFilenamesPboardType");
    let file_types = NSArray::from_retained_slice(&[file_url_type.clone(), filenames_type.clone()]);
    let ns_path_array = NSArray::from_retained_slice(&ns_paths);
    let null_owner: Option<&AnyObject> = None;

    pb.clearContents();
    // SAFETY: `declareTypes:owner:nil` registers eager concrete flavors flushed directly to macOS
    // `pboard` without lazy runloop promise callbacks.
    let _: isize =
        unsafe { objc2::msg_send![pb, declareTypes: &*file_types, owner: null_owner] };
    let url_ok = if let Some(first_url) = url_strings.first() {
        pb.setString_forType(first_url, &file_url_type)
    } else {
        false
    };
    let plist_ok: bool = unsafe {
        objc2::msg_send![pb, setPropertyList: &*ns_path_array, forType: &*filenames_type]
    };

    let read_url = pb.stringForType(&file_url_type);
    let read_plist = pb.propertyListForType(&filenames_type);
    if (!url_ok && !plist_ok) || (read_url.is_none() && read_plist.is_none()) {
        return Err(PlatformError::Internal(format!(
            "NSPasteboard eager file write verification failed (url_ok={url_ok}, plist_ok={plist_ok}, read_url={}, read_plist={})",
            read_url.is_some(),
            read_plist.is_some(),
        )));
    }
    Ok(())
}

/// Performs a background file/folder paste (`PasteFormat::Files`) using eager `declareTypes(..., owner: nil)`
/// with concrete `public.file-url` + `NSFilenamesPboardType` payloads (avoiding lazy `NSURL`
/// `NSPasteboardWriting` promises that stall on Tokio blocking threads), restoring prior clipboard
/// string contents afterwards if the user did not copy concurrently.
pub fn clipboard_safe_paste_files_to_pid(
    pid: u32,
    window_id: u64,
    paths: &[PathBuf],
) -> Result<bool, PlatformError> {
    let pb = NSPasteboard::generalPasteboard();
    // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
    let string_type = unsafe { NSPasteboardTypeString };
    let prev_text = pb.stringForType(string_type).map(|s| s.to_string());

    write_files_to_pasteboard(&pb, paths)?;
    let after_write_count = pb.changeCount();

    post_key_sequence_to_pid(pid, window_id, "cmd+v")?;
    settle_with_runloop(Duration::from_millis(450));

    if pb.changeCount() == after_write_count {
        restore_clipboard_text(&pb, prev_text.as_deref());
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasteboard_writes_eager_file_url_and_filenames() {
        let tmp_path = std::env::temp_dir().join("anycu_测试指南.docx");
        std::fs::write(&tmp_path, b"test docx content").expect("write temp file");

        let pb = NSPasteboard::generalPasteboard();
        // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
        let string_type = unsafe { NSPasteboardTypeString };
        let saved_text = pb.stringForType(string_type).map(|s| s.to_string());

        let path_for_thread = tmp_path.clone();
        std::thread::spawn(move || {
            let worker_pb = NSPasteboard::generalPasteboard();
            write_files_to_pasteboard(&worker_pb, &[path_for_thread])
                .expect("write_files_to_pasteboard should succeed");
        })
        .join()
        .expect("worker thread panicked");

        let types: Vec<String> = pb
            .types()
            .map(|arr| arr.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();
        let file_url = pb
            .stringForType(&NSString::from_str("public.file-url"))
            .map(|s| s.to_string());
        let filenames = pb.propertyListForType(&NSString::from_str("NSFilenamesPboardType"));
        eprintln!(
            "DIAG types={types:?} file_url={file_url:?} has_filenames={}",
            filenames.is_some()
        );

        restore_clipboard_text(&pb, saved_text.as_deref());
        let _ = std::fs::remove_file(&tmp_path);

        assert!(
            types.iter().any(|t| t == "public.file-url"),
            "missing public.file-url in types={types:?}"
        );
        assert!(
            types.iter().any(|t| t == "NSFilenamesPboardType"),
            "missing NSFilenamesPboardType in types={types:?}"
        );
        assert!(
            file_url.as_deref().is_some_and(|s| s.starts_with("file://")),
            "expected file:// URL readback, got {file_url:?}"
        );
        assert!(filenames.is_some(), "expected NSFilenamesPboardType plist readback");
    }
}
