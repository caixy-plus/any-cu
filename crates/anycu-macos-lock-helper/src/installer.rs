use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::LockHelperError;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub const PLUGIN_BUNDLE_NAME: &str = "AnyCuLockGuardian.bundle";
pub const PLUGIN_BUNDLE_DIR: &str = "/Library/Security/SecurityAgentPlugins/AnyCuLockGuardian.bundle";
pub const MECHANISM_ENTRY: &str = "AnyCuLockGuardian:guardian,privileged";
pub const AUTHDB_RIGHT: &str = "system.login.screensaver";
pub const BACKUP_PLIST_PATH: &str = "/Library/Application Support/anyCu/system.login.screensaver.backup.plist";

#[derive(Debug, Clone)]
pub struct LockHelperStatus {
    pub bundle_installed: bool,
    pub bundle_path: String,
    pub mechanism_registered: bool,
    pub is_root: bool,
    pub authdb_available: bool,
}

pub fn is_current_user_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

pub fn render_info_plist() -> String {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>English</string>
	<key>CFBundleExecutable</key>
	<string>AnyCuLockGuardian</string>
	<key>CFBundleIdentifier</key>
	<string>com.anycu.lock-guardian</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>AnyCuLockGuardian</string>
	<key>CFBundlePackageType</key>
	<string>BNDL</string>
	<key>CFBundleShortVersionString</key>
	<string>0.1.0</string>
	<key>CFBundleVersion</key>
	<string>1</string>
</dict>
</plist>
"#
    .to_string()
}

enum MechanismsArraySpan {
    SelfClosing {
        start: usize,
        end: usize,
    },
    Block {
        open_end: usize,
        close_start: usize,
    },
}

fn find_mechanisms_array_span(xml: &str) -> Option<MechanismsArraySpan> {
    let key_tag = "<key>mechanisms</key>";
    let key_pos = xml.find(key_tag)?;
    let mut cursor = key_pos + key_tag.len();
    let tail = &xml[cursor..];
    let ws_len = tail.bytes().take_while(|b| b.is_ascii_whitespace()).count();
    cursor += ws_len;
    let rest = &xml[cursor..];

    if rest.starts_with("<array>") {
        let open_end = cursor + "<array>".len();
        let close_rel = xml[open_end..].find("</array>")?;
        return Some(MechanismsArraySpan::Block {
            open_end,
            close_start: open_end + close_rel,
        });
    }

    if let Some(after_name) = rest.strip_prefix("<array") {
        let mut idx = 0usize;
        let bytes = after_name.as_bytes();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if after_name[idx..].starts_with("/>") {
            let end = cursor + "<array".len() + idx + 2;
            return Some(MechanismsArraySpan::SelfClosing { start: cursor, end });
        }
        if after_name[idx..].starts_with('>') {
            let open_end = cursor + "<array".len() + idx + 1;
            let close_rel = xml[open_end..].find("</array>")?;
            return Some(MechanismsArraySpan::Block {
                open_end,
                close_start: open_end + close_rel,
            });
        }
    }

    None
}

pub fn patch_screensaver_mechanisms_plist(xml: &str) -> Result<String, LockHelperError> {
    let Some(span) = find_mechanisms_array_span(xml) else {
        return Err(LockHelperError::Plist(
            "authorizationdb plist missing <array> or <array/> immediately after <key>mechanisms</key>"
                .into(),
        ));
    };

    let target_entry = format!("<string>{MECHANISM_ENTRY}</string>");
    match span {
        MechanismsArraySpan::SelfClosing { start, end } => {
            let replacement = format!("<array>\n\t\t{target_entry}\n\t</array>");
            let mut patched = String::with_capacity(xml.len() + replacement.len());
            patched.push_str(&xml[..start]);
            patched.push_str(&replacement);
            patched.push_str(&xml[end..]);
            Ok(patched)
        }
        MechanismsArraySpan::Block {
            open_end,
            close_start,
        } => {
            let inner = &xml[open_end..close_start];
            if inner.contains(&target_entry) {
                return Ok(xml.to_string());
            }
            let multiline = inner.contains('\n');
            let insertion = if multiline {
                format!("\n\t\t{target_entry}")
            } else {
                target_entry
            };
            let mut patched = String::with_capacity(xml.len() + insertion.len());
            patched.push_str(&xml[..open_end]);
            patched.push_str(&insertion);
            patched.push_str(&xml[open_end..]);
            Ok(patched)
        }
    }
}

pub fn unpatch_screensaver_mechanisms_plist(xml: &str) -> String {
    let Some(MechanismsArraySpan::Block {
        open_end,
        close_start,
    }) = find_mechanisms_array_span(xml)
    else {
        return xml.to_string();
    };

    let inner = &xml[open_end..close_start];
    let prefix = "<string>AnyCuLockGuardian:";
    let suffix = "</string>";
    let mut cleaned_inner = String::with_capacity(inner.len());
    let mut pos = 0usize;

    while let Some(rel_start) = inner[pos..].find(prefix) {
        let tag_start = pos + rel_start;
        let Some(rel_end) = inner[tag_start..].find(suffix) else {
            break;
        };
        let tag_end = tag_start + rel_end + suffix.len();

        // Check if this entry sits on its own line (only horizontal whitespace before and after up to newline).
        let line_ws_start = inner[pos..tag_start]
            .rfind('\n')
            .map(|i| pos + i + 1)
            .unwrap_or(pos);
        let leading_only_ws = inner[line_ws_start..tag_start]
            .bytes()
            .all(|b| b == b' ' || b == b'\t');
        let after = &inner[tag_end..];
        let trailing_ws_len = after
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        let after_ws = &after[trailing_ws_len..];

        if leading_only_ws && (after_ws.starts_with("\r\n") || after_ws.starts_with('\n')) {
            let nl_len = if after_ws.starts_with("\r\n") { 2 } else { 1 };
            if line_ws_start > pos && inner.as_bytes()[line_ws_start - 1] == b'\n' {
                // Keep preceding newline only if it wasn't introduced solely for this entry;
                // remove from `line_ws_start` through this entry's trailing newline (or CRLF before it).
                let trim_before = if line_ws_start >= 2
                    && inner.as_bytes()[line_ws_start - 2] == b'\r'
                    && line_ws_start - 2 >= pos
                {
                    line_ws_start - 2
                } else {
                    line_ws_start - 1
                };
                cleaned_inner.push_str(&inner[pos..trim_before]);
                pos = tag_end + trailing_ws_len;
            } else {
                cleaned_inner.push_str(&inner[pos..line_ws_start]);
                pos = tag_end + trailing_ws_len + nl_len;
            }
        } else {
            cleaned_inner.push_str(&inner[pos..tag_start]);
            pos = tag_end;
        }
    }
    cleaned_inner.push_str(&inner[pos..]);

    let mut out = String::with_capacity(xml.len());
    out.push_str(&xml[..open_end]);
    out.push_str(&cleaned_inner);
    out.push_str(&xml[close_start..]);
    out
}

fn ensure_not_symlink(path: &Path) -> Result<(), LockHelperError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(LockHelperError::Io(format!(
            "refusing to follow symlink at {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(LockHelperError::Io(format!(
            "symlink_metadata failed for {}: {e}",
            path.display()
        ))),
    }
}

fn temp_sibling_path(dest: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    dest.with_file_name(format!(".{name}.tmp.{pid}.{seq}"))
}

fn atomic_write_file(dest: &Path, bytes: &[u8], mode: u32) -> Result<(), LockHelperError> {
    if let Some(parent) = dest.parent() {
        ensure_not_symlink(parent)?;
    }
    ensure_not_symlink(dest)?;
    let tmp = temp_sibling_path(dest);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    let _ = mode;

    let write_res = (|| -> Result<(), LockHelperError> {
        let mut f = opts
            .open(&tmp)
            .map_err(|e| LockHelperError::Io(format!("create temp {}: {e}", tmp.display())))?;
        f.write_all(bytes)
            .map_err(|e| LockHelperError::Io(format!("write temp {}: {e}", tmp.display())))?;
        f.sync_all()
            .map_err(|e| LockHelperError::Io(format!("sync temp {}: {e}", tmp.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
                .map_err(|e| LockHelperError::Io(format!("chmod temp {}: {e}", tmp.display())))?;
        }
        std::fs::rename(&tmp, dest).map_err(|e| {
            LockHelperError::Io(format!("rename {} -> {}: {e}", tmp.display(), dest.display()))
        })?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}

fn set_unix_mode(path: &Path, mode: u32) -> Result<(), LockHelperError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| LockHelperError::Io(format!("chmod {}: {e}", path.display())))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn read_authdb_xml(right: &str) -> Result<String, LockHelperError> {
    let read_out = Command::new("/usr/bin/security")
        .args(["authorizationdb", "read", right])
        .output()
        .map_err(|e| LockHelperError::Io(format!("security authorizationdb read failed: {e}")))?;
    if !read_out.status.success() {
        return Err(LockHelperError::CommandFailed(
            String::from_utf8_lossy(&read_out.stderr).into_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&read_out.stdout).into_owned())
}

fn validate_plist_xml(xml: &str) -> Result<(), LockHelperError> {
    let tmp = std::env::temp_dir().join(format!(
        "anycu-authdb-lint-{}-{}.plist",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts
        .open(&tmp)
        .map_err(|e| LockHelperError::Io(format!("create lint temp file failed: {e}")))?;
    let write_ok = f.write_all(xml.as_bytes()).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = write_ok {
        let _ = std::fs::remove_file(&tmp);
        return Err(LockHelperError::Io(format!("write lint temp file failed: {e}")));
    }

    let out = Command::new("/usr/bin/plutil")
        .arg("-lint")
        .arg(&tmp)
        .output();
    let _ = std::fs::remove_file(&tmp);
    let out = out.map_err(|e| LockHelperError::Io(format!("plutil -lint failed to launch: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(LockHelperError::Plist(format!(
            "plutil -lint rejected plist: {stdout}{stderr}"
        )));
    }
    Ok(())
}

pub fn status() -> LockHelperStatus {
    let bundle_installed = Path::new(PLUGIN_BUNDLE_DIR).exists();
    let (authdb_available, mechanism_registered) = match Command::new("/usr/bin/security")
        .args(["authorizationdb", "read", AUTHDB_RIGHT])
        .output()
    {
        Ok(out) if out.status.success() => {
            let xml = String::from_utf8_lossy(&out.stdout);
            (true, xml.contains(MECHANISM_ENTRY))
        }
        _ => (false, false),
    };

    LockHelperStatus {
        bundle_installed,
        bundle_path: PLUGIN_BUNDLE_DIR.into(),
        mechanism_registered,
        is_root: is_current_user_root(),
        authdb_available,
    }
}

pub fn install(dylib_path: &Path, confirm_system_auth: bool) -> Result<String, LockHelperError> {
    if !confirm_system_auth {
        return Err(LockHelperError::ConfirmationRequired);
    }
    if !is_current_user_root() {
        return Err(LockHelperError::RootRequired);
    }
    if !dylib_path.is_file() {
        return Err(LockHelperError::Io(format!(
            "compiled plugin dylib not found at {}",
            dylib_path.display()
        )));
    }

    let bundle = Path::new(PLUGIN_BUNDLE_DIR);
    if let Some(parent) = bundle.parent() {
        ensure_not_symlink(parent)?;
    }
    ensure_not_symlink(bundle)?;
    let created_bundle = !bundle.exists();
    let contents_dir = bundle.join("Contents");
    let macos_dir = contents_dir.join("MacOS");

    let res = (|| -> Result<String, LockHelperError> {
        std::fs::create_dir_all(&macos_dir).map_err(|e| LockHelperError::Io(e.to_string()))?;
        set_unix_mode(bundle, 0o755)?;
        set_unix_mode(&contents_dir, 0o755)?;
        set_unix_mode(&macos_dir, 0o755)?;

        let dylib_bytes = std::fs::read(dylib_path)
            .map_err(|e| LockHelperError::Io(format!("read dylib failed: {e}")))?;
        atomic_write_file(&macos_dir.join("AnyCuLockGuardian"), &dylib_bytes, 0o755)?;
        atomic_write_file(
            &contents_dir.join("Info.plist"),
            render_info_plist().as_bytes(),
            0o644,
        )?;

        let orig_xml = read_authdb_xml(AUTHDB_RIGHT)?;

        let backup_path = Path::new(BACKUP_PLIST_PATH);
        if !backup_path.exists() && !orig_xml.contains("AnyCuLockGuardian:") {
            if let Some(parent) = backup_path.parent() {
                ensure_not_symlink(parent)?;
                std::fs::create_dir_all(parent)
                    .map_err(|e| LockHelperError::Io(e.to_string()))?;
            }
            atomic_write_file(backup_path, orig_xml.as_bytes(), 0o600)?;
        }

        let patched = patch_screensaver_mechanisms_plist(&orig_xml)?;
        validate_plist_xml(&patched)?;
        write_authdb(AUTHDB_RIGHT, &patched)?;
        Ok(format!(
            "Installed {PLUGIN_BUNDLE_NAME} and registered `{MECHANISM_ENTRY}` into `{AUTHDB_RIGHT}` (backup at {BACKUP_PLIST_PATH})"
        ))
    })();

    if res.is_err() && created_bundle {
        let _ = std::fs::remove_dir_all(bundle);
    }
    res
}

pub fn uninstall() -> Result<String, LockHelperError> {
    if !is_current_user_root() {
        return Err(LockHelperError::RootRequired);
    }
    let live_xml = read_authdb_xml(AUTHDB_RIGHT)?;
    let cleaned = unpatch_screensaver_mechanisms_plist(&live_xml);
    if cleaned != live_xml {
        validate_plist_xml(&cleaned)?;
        write_authdb(AUTHDB_RIGHT, &cleaned)?;
    }

    let bundle = Path::new(PLUGIN_BUNDLE_DIR);
    ensure_not_symlink(bundle)?;
    if bundle.exists() {
        std::fs::remove_dir_all(bundle).map_err(|e| LockHelperError::Io(e.to_string()))?;
    }
    Ok(format!(
        "Uninstalled {PLUGIN_BUNDLE_NAME} and restored `{AUTHDB_RIGHT}`"
    ))
}

fn write_authdb(right: &str, xml: &str) -> Result<(), LockHelperError> {
    use std::process::Stdio;

    let mut child = Command::new("/usr/bin/security")
        .args(["authorizationdb", "write", right])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| LockHelperError::Io(format!("failed to launch security: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(xml.as_bytes())
            .map_err(|e| LockHelperError::Io(e.to_string()))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| LockHelperError::Io(e.to_string()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(LockHelperError::CommandFailed(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_AUTHDB_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>class</key>
	<string>rule</string>
	<key>mechanisms</key>
	<array>
		<string>builtin:authenticate,privileged</string>
		<string>loginwindow:done</string>
	</array>
</dict>
</plist>
"#;

    #[test]
    fn screensaver_plist_patch_and_rollback_are_idempotent() {
        let patched_once = patch_screensaver_mechanisms_plist(SAMPLE_AUTHDB_PLIST).unwrap();
        assert!(patched_once.contains(MECHANISM_ENTRY));
        let mech_idx = patched_once.find(MECHANISM_ENTRY).unwrap();
        let builtin_idx = patched_once.find("builtin:authenticate").unwrap();
        assert!(mech_idx < builtin_idx);

        // Idempotent second patch produces exact same plist.
        let patched_twice = patch_screensaver_mechanisms_plist(&patched_once).unwrap();
        assert_eq!(patched_once, patched_twice);

        // Rollback removes our mechanism cleanly leaving original entries intact.
        let restored = unpatch_screensaver_mechanisms_plist(&patched_twice);
        assert_eq!(restored, SAMPLE_AUTHDB_PLIST);
    }

    #[test]
    fn install_refuses_without_explicit_confirmation() {
        let err = install(Path::new("/nonexistent.dylib"), false).unwrap_err();
        assert!(matches!(err, LockHelperError::ConfirmationRequired));
    }

    #[test]
    fn screensaver_plist_handles_self_closing_empty_array() {
        let empty = "<plist version=\"1.0\"><dict><key>mechanisms</key><array/></dict></plist>\n";
        let patched = patch_screensaver_mechanisms_plist(empty).unwrap();
        assert!(patched.contains(&format!("<string>{MECHANISM_ENTRY}</string>")));
        assert!(!patched.contains("<array/>"));

        let restored = unpatch_screensaver_mechanisms_plist(&patched);
        assert!(!restored.contains("AnyCuLockGuardian:"));
        assert!(restored.contains("<array>") && restored.contains("</array>"));
    }

    #[test]
    fn screensaver_plist_targets_only_mechanisms_array_with_multiple_arrays() {
        let multi = r#"<plist version="1.0">
<dict>
	<key>allow-list</key>
	<array>
		<string>AnyCuLockGuardian:keep-this-comment,not-mech</string>
		<string>other:entry</string>
	</array>
	<key>mechanisms</key>
	<array>
		<string>builtin:authenticate,privileged</string>
	</array>
</dict>
</plist>
"#;
        let patched = patch_screensaver_mechanisms_plist(multi).unwrap();
        let allow_pos = patched.find("<key>allow-list</key>").unwrap();
        let mech_key_pos = patched.find("<key>mechanisms</key>").unwrap();
        let inserted_pos = patched.find(&format!("<string>{MECHANISM_ENTRY}</string>")).unwrap();
        assert!(inserted_pos > mech_key_pos, "must insert inside mechanisms array");
        assert!(allow_pos < mech_key_pos);

        let restored = unpatch_screensaver_mechanisms_plist(&patched);
        assert_eq!(restored, multi);
        assert!(restored.contains("AnyCuLockGuardian:keep-this-comment,not-mech"));
    }

    #[test]
    fn screensaver_plist_handles_minified_single_line_xml() {
        let minified = "<plist><dict><key>mechanisms</key><array><string>builtin:authenticate,privileged</string></array></dict></plist>";
        let patched = patch_screensaver_mechanisms_plist(minified).unwrap();
        assert_eq!(
            patched,
            format!(
                "<plist><dict><key>mechanisms</key><array><string>{MECHANISM_ENTRY}</string><string>builtin:authenticate,privileged</string></array></dict></plist>"
            )
        );
        let patched_twice = patch_screensaver_mechanisms_plist(&patched).unwrap();
        assert_eq!(patched_twice, patched);
        let restored = unpatch_screensaver_mechanisms_plist(&patched);
        assert_eq!(restored, minified);
    }
}
