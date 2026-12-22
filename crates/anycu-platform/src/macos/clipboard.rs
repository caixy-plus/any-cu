use std::path::PathBuf;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use anycu_core::{GridSignature, compute_grid_signature, diff_dirty_roi};
use core_foundation::runloop::{CFRunLoop, CFRunLoopRunResult, kCFRunLoopDefaultMode};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSData, NSString, NSURL};

use crate::PlatformError;
use crate::macos::burst_stream;
use crate::macos::input::post_key_sequence_to_pid;

const MAX_CLIPBOARD_BACKUP_BYTES: usize = 32 * 1024 * 1024;
static PASTEBOARD_OP_LOCK: Mutex<()> = Mutex::new(());

enum ClipboardBackup {
    Items(Vec<Vec<(String, Vec<u8>)>>),
    PlainText(Option<String>),
}

struct ClipboardRestoreGuard<'a> {
    pb: &'a NSPasteboard,
    before_change_count: isize,
    after_write_count: Option<isize>,
    backup: Option<ClipboardBackup>,
}

impl<'a> ClipboardRestoreGuard<'a> {
    fn new(pb: &'a NSPasteboard, backup: ClipboardBackup) -> Self {
        Self {
            pb,
            before_change_count: pb.changeCount(),
            after_write_count: None,
            backup: Some(backup),
        }
    }

    fn mark_written(&mut self, after_write_count: isize) {
        self.after_write_count = Some(after_write_count);
    }

    fn restore_now(&mut self) -> bool {
        let Some(backup) = self.backup.take() else {
            return false;
        };
        let curr = self.pb.changeCount();
        let should_restore = match self.after_write_count {
            Some(expected) => curr == expected,
            None => curr != self.before_change_count,
        };
        if should_restore {
            restore_clipboard(self.pb, backup);
            true
        } else {
            false
        }
    }
}

impl Drop for ClipboardRestoreGuard<'_> {
    fn drop(&mut self) {
        let _ = self.restore_now();
    }
}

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

/// Waits at least `min_settle`, then exits early ONLY if an already-active `BurstWindowStreamPool`
/// delivers a newer frame with visual delta; otherwise waits the full `max_settle` ceiling.
fn settle_paste_with_early_exit(
    window_id: u64,
    min_settle: Duration,
    max_settle: Duration,
    before_seq: Option<u64>,
    before_sig: Option<&GridSignature>,
) {
    let deadline = Instant::now() + max_settle;
    settle_with_runloop(min_settle);

    let (Some(seq0), Some(sig0)) = (before_seq, before_sig) else {
        let rem = deadline.saturating_duration_since(Instant::now());
        if !rem.is_zero() {
            settle_with_runloop(rem);
        }
        return;
    };

    while Instant::now() < deadline {
        if let Some(frame) = burst_stream::peek_hot_burst_frame(window_id)
            && frame.seq > seq0
            && let Some(curr_sig) = compute_grid_signature(&frame.rgba, frame.width, frame.height)
            && diff_dirty_roi(sig0, &curr_sig, 4).is_some()
        {
            let margin = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(25));
            if !margin.is_zero() {
                settle_with_runloop(margin);
            }
            return;
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(25));
        if step.is_zero() {
            break;
        }
        settle_with_runloop(step);
    }
}

fn snapshot_pasteboard(pb: &NSPasteboard) -> ClipboardBackup {
    // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
    let string_type = unsafe { NSPasteboardTypeString };
    let fallback_text = pb.stringForType(string_type).map(|s| s.to_string());

    let Some(items) = pb.pasteboardItems() else {
        return ClipboardBackup::Items(Vec::new());
    };
    if items.is_empty() {
        return ClipboardBackup::Items(Vec::new());
    }

    let mut total_bytes = 0usize;
    let mut captured = Vec::with_capacity(items.len());
    for item in items.iter() {
        let mut entry = Vec::new();
        for uti in item.types().iter() {
            let Some(data) = item.dataForType(&uti) else {
                continue;
            };
            let slice = data.to_vec();
            total_bytes = total_bytes.saturating_add(slice.len());
            if total_bytes > MAX_CLIPBOARD_BACKUP_BYTES {
                return ClipboardBackup::PlainText(fallback_text);
            }
            entry.push((uti.to_string(), slice));
        }
        if !entry.is_empty() {
            captured.push(entry);
        }
    }
    ClipboardBackup::Items(captured)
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

fn restore_clipboard(pb: &NSPasteboard, backup: ClipboardBackup) {
    match backup {
        ClipboardBackup::PlainText(text) => restore_clipboard_text(pb, text.as_deref()),
        ClipboardBackup::Items(items) => {
            pb.clearContents();
            if items.is_empty() {
                return;
            }
            let mut writers: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> =
                Vec::with_capacity(items.len());
            for entry in items {
                let pb_item = NSPasteboardItem::new();
                let mut wrote_any = false;
                for (uti, bytes) in entry {
                    let ns_data = NSData::with_bytes(&bytes);
                    let ns_uti = NSString::from_str(&uti);
                    if pb_item.setData_forType(&ns_data, &ns_uti) {
                        wrote_any = true;
                    }
                }
                if wrote_any {
                    writers.push(ProtocolObject::from_retained(pb_item));
                }
            }
            if !writers.is_empty() {
                let ns_items = NSArray::from_retained_slice(&writers);
                let _ = pb.writeObjects(&ns_items);
            }
        }
    }
}

/// Performs a background paste without polluting the user's clipboard:
/// snapshots `changeCount` and all `NSPasteboardItem` UTI payloads (with 32 MiB cap), writes eager
/// concrete pasteboard data (`owner: nil` so zero lazy `CFRunLoop` promises can deadlock on worker
/// threads), pastes via `Cmd+V` to `pid`, and restores the previous clipboard ONLY if
/// `changeCount` was not bumped by a concurrent user copy.
pub fn clipboard_safe_paste_to_pid(
    pid: u32,
    window_id: u64,
    text: &str,
) -> Result<bool, PlatformError> {
    let _pb_guard = PASTEBOARD_OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pb = NSPasteboard::generalPasteboard();
    let backup = snapshot_pasteboard(&pb);
    let mut restore_guard = ClipboardRestoreGuard::new(&pb, backup);
    // SAFETY: `NSPasteboardTypeString` is a constant Apple framework NSString.
    let string_type = unsafe { NSPasteboardTypeString };

    let after_clear = pb.clearContents();
    restore_guard.mark_written(after_clear);
    let types = NSArray::from_slice(&[string_type]);
    let null_owner: Option<&AnyObject> = None;
    let after_declare: isize =
        unsafe { objc2::msg_send![&*pb, declareTypes: &*types, owner: null_owner] };
    restore_guard.mark_written(after_declare);
    let ns_text = NSString::from_str(text);
    let ok = pb.setString_forType(&ns_text, string_type);
    if !ok {
        return Err(PlatformError::Internal(
            "failed to write temporary pasteboard text".into(),
        ));
    }
    let after_write_count = pb.changeCount();
    restore_guard.mark_written(after_write_count);
    let before_hot = burst_stream::peek_hot_burst_frame(window_id);
    let before_seq = before_hot.as_ref().map(|f| f.seq);
    let before_sig = before_hot
        .as_ref()
        .and_then(|f| compute_grid_signature(&f.rgba, f.width, f.height));

    post_key_sequence_to_pid(pid, window_id, "cmd+v")?;
    settle_paste_with_early_exit(
        window_id,
        Duration::from_millis(45),
        Duration::from_millis(180),
        before_seq,
        before_sig.as_ref(),
    );

    // Only restore if the user did not perform a new copy during the settle window.
    Ok(restore_guard.restore_now())
}

/// Writes concrete file URL and legacy `NSFilenamesPboardType` payloads eagerly onto `pb`.
#[cfg(test)]
pub(crate) fn write_files_to_pasteboard(
    pb: &NSPasteboard,
    paths: &[PathBuf],
) -> Result<(), PlatformError> {
    write_files_to_pasteboard_with_hook(pb, paths, |_| {})
}

fn write_files_to_pasteboard_with_hook(
    pb: &NSPasteboard,
    paths: &[PathBuf],
    mut on_clear: impl FnMut(isize),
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

    let after_clear = pb.clearContents();
    on_clear(after_clear);
    // SAFETY: `declareTypes:owner:nil` registers eager concrete flavors flushed directly to macOS
    // `pboard` without lazy runloop promise callbacks.
    let after_declare: isize =
        unsafe { objc2::msg_send![pb, declareTypes: &*file_types, owner: null_owner] };
    on_clear(after_declare);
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
    let _pb_guard = PASTEBOARD_OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pb = NSPasteboard::generalPasteboard();
    let backup = snapshot_pasteboard(&pb);
    let mut restore_guard = ClipboardRestoreGuard::new(&pb, backup);

    write_files_to_pasteboard_with_hook(&pb, paths, |after_clear| {
        restore_guard.mark_written(after_clear);
    })?;
    let after_write_count = pb.changeCount();
    restore_guard.mark_written(after_write_count);
    let before_hot = burst_stream::peek_hot_burst_frame(window_id);
    let before_seq = before_hot.as_ref().map(|f| f.seq);
    let before_sig = before_hot
        .as_ref()
        .and_then(|f| compute_grid_signature(&f.rgba, f.width, f.height));

    post_key_sequence_to_pid(pid, window_id, "cmd+v")?;
    settle_paste_with_early_exit(
        window_id,
        Duration::from_millis(90),
        Duration::from_millis(450),
        before_seq,
        before_sig.as_ref(),
    );

    Ok(restore_guard.restore_now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasteboard_writes_eager_file_url_and_filenames() {
        let _guard = PASTEBOARD_OP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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

    #[test]
    fn multi_uti_clipboard_backup_restores_non_text_flavors() {
        let _guard = PASTEBOARD_OP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pb = NSPasteboard::generalPasteboard();
        let backup = snapshot_pasteboard(&pb);

        let custom_uti = NSString::from_str("public.png");
        let payload = vec![0x89u8, b'P', b'N', b'G', 1, 2, 3, 4];
        pb.clearContents();
        let item = NSPasteboardItem::new();
        assert!(item.setData_forType(&NSData::with_bytes(&payload), &custom_uti));
        let w: Retained<ProtocolObject<dyn NSPasteboardWriting>> =
            ProtocolObject::from_retained(item);
        let arr = NSArray::from_retained_slice(&[w]);
        assert!(pb.writeObjects(&arr));

        let saved_custom = snapshot_pasteboard(&pb);
        pb.clearContents();
        pb.setString_forType(&NSString::from_str("temporary"), unsafe { NSPasteboardTypeString });
        restore_clipboard(&pb, saved_custom);

        let restored = pb
            .pasteboardItems()
            .and_then(|items| items.iter().next())
            .and_then(|it| it.dataForType(&custom_uti))
            .map(|d| d.to_vec());

        restore_clipboard(&pb, backup);
        assert_eq!(restored.as_deref(), Some(payload.as_slice()));
    }
}
