use std::path::Path;
use std::process::Command;

use crate::LockHelperError;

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

pub fn patch_screensaver_mechanisms_plist(xml: &str) -> Result<String, LockHelperError> {
    if xml.contains(MECHANISM_ENTRY) {
        return Ok(xml.to_string());
    }
    let Some(mech_pos) = xml.find("<key>mechanisms</key>") else {
        return Err(LockHelperError::Plist(
            "authorizationdb plist missing <key>mechanisms</key>".into(),
        ));
    };
    let tail = &xml[mech_pos..];
    let Some(arr_rel) = tail.find("<array>") else {
        return Err(LockHelperError::Plist(
            "authorizationdb plist missing <array> after <key>mechanisms</key>".into(),
        ));
    };
    let insert_at = mech_pos + arr_rel + "<array>".len();
    let entry_line = format!("\n\t\t<string>{MECHANISM_ENTRY}</string>");
    let mut patched = String::with_capacity(xml.len() + entry_line.len());
    patched.push_str(&xml[..insert_at]);
    patched.push_str(&entry_line);
    patched.push_str(&xml[insert_at..]);
    Ok(patched)
}

pub fn unpatch_screensaver_mechanisms_plist(xml: &str) -> String {
    let mut lines = Vec::new();
    for line in xml.lines() {
        if line.contains("<string>AnyCuLockGuardian:") {
            continue;
        }
        lines.push(line);
    }
    let mut out = lines.join("\n");
    if xml.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    out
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
    let macos_dir = bundle.join("Contents").join("MacOS");
    std::fs::create_dir_all(&macos_dir).map_err(|e| LockHelperError::Io(e.to_string()))?;
    std::fs::copy(dylib_path, macos_dir.join("AnyCuLockGuardian"))
        .map_err(|e| LockHelperError::Io(e.to_string()))?;
    std::fs::write(bundle.join("Contents").join("Info.plist"), render_info_plist())
        .map_err(|e| LockHelperError::Io(e.to_string()))?;

    let read_out = Command::new("/usr/bin/security")
        .args(["authorizationdb", "read", AUTHDB_RIGHT])
        .output()
        .map_err(|e| LockHelperError::Io(format!("security authorizationdb read failed: {e}")))?;
    if !read_out.status.success() {
        return Err(LockHelperError::CommandFailed(
            String::from_utf8_lossy(&read_out.stderr).into_owned(),
        ));
    }
    let orig_xml = String::from_utf8_lossy(&read_out.stdout).into_owned();

    let backup_path = Path::new(BACKUP_PLIST_PATH);
    if !backup_path.exists() {
        if let Some(parent) = backup_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(backup_path, &orig_xml).map_err(|e| LockHelperError::Io(e.to_string()))?;
    }

    let patched = patch_screensaver_mechanisms_plist(&orig_xml)?;
    write_authdb(AUTHDB_RIGHT, &patched)?;
    Ok(format!(
        "Installed {PLUGIN_BUNDLE_NAME} and registered `{MECHANISM_ENTRY}` into `{AUTHDB_RIGHT}` (backup at {BACKUP_PLIST_PATH})"
    ))
}

pub fn uninstall() -> Result<String, LockHelperError> {
    if !is_current_user_root() {
        return Err(LockHelperError::RootRequired);
    }
    let backup_path = Path::new(BACKUP_PLIST_PATH);
    if backup_path.is_file() {
        let orig = std::fs::read_to_string(backup_path)
            .map_err(|e| LockHelperError::Io(e.to_string()))?;
        let cleaned = unpatch_screensaver_mechanisms_plist(&orig);
        write_authdb(AUTHDB_RIGHT, &cleaned)?;
    } else if let Ok(out) = Command::new("/usr/bin/security")
        .args(["authorizationdb", "read", AUTHDB_RIGHT])
        .output()
        && out.status.success()
    {
        let cleaned = unpatch_screensaver_mechanisms_plist(&String::from_utf8_lossy(&out.stdout));
        write_authdb(AUTHDB_RIGHT, &cleaned)?;
    }

    let bundle = Path::new(PLUGIN_BUNDLE_DIR);
    if bundle.exists() {
        std::fs::remove_dir_all(bundle).map_err(|e| LockHelperError::Io(e.to_string()))?;
    }
    Ok(format!(
        "Uninstalled {PLUGIN_BUNDLE_NAME} and restored `{AUTHDB_RIGHT}`"
    ))
}

fn write_authdb(right: &str, xml: &str) -> Result<(), LockHelperError> {
    use std::io::Write;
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
}
