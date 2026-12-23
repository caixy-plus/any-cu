use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::driver::MobileError;

fn device_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9._:\-]+$").expect("valid device id regex"))
}

fn connect_address_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9._:\-\[\]]+$").expect("valid connect address regex"))
}

fn package_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9._\-]+$").expect("valid package regex"))
}

fn locale_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9,\- ]+$").expect("valid locale regex"))
}

fn avd_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9._\- ]+$").expect("valid avd name regex"))
}

pub fn validate_device_id(device_id: &str) -> Result<&str, MobileError> {
    let trimmed = device_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.starts_with('-')
        || !device_id_regex().is_match(trimmed)
    {
        return Err(MobileError::InvalidInput(format!(
            "invalid mobile device_id '{device_id}'"
        )));
    }
    Ok(trimmed)
}

pub fn validate_connect_address(address: &str) -> Result<&str, MobileError> {
    let trimmed = address.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.starts_with('-')
        || !connect_address_regex().is_match(trimmed)
    {
        return Err(MobileError::InvalidInput(format!(
            "invalid ADB connect address '{address}'"
        )));
    }
    Ok(trimmed)
}

pub fn validate_package_name(package_name: &str) -> Result<&str, MobileError> {
    let trimmed = package_name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.starts_with('-')
        || !package_name_regex().is_match(trimmed)
    {
        return Err(MobileError::InvalidInput(format!(
            "invalid mobile package_name '{package_name}'"
        )));
    }
    Ok(trimmed)
}

pub fn validate_locale(locale: &str) -> Result<&str, MobileError> {
    let trimmed = locale.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || !locale_regex().is_match(trimmed) {
        return Err(MobileError::InvalidInput(format!(
            "invalid locale '{locale}'"
        )));
    }
    Ok(trimmed)
}

pub fn validate_avd_name(name: &str) -> Result<&str, MobileError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.starts_with('-')
        || !avd_name_regex().is_match(trimmed)
    {
        return Err(MobileError::InvalidInput(format!(
            "invalid emulator profile name '{name}'"
        )));
    }
    Ok(trimmed)
}

/// Escapes printable ASCII text for `adb shell input text <escaped>`.
/// Rejects non-ASCII and control characters so callers fall back to IME broadcast or
/// desktop-window clipboard paste instead of silently dropping characters.
pub fn escape_adb_shell_text(text: &str) -> Result<String, MobileError> {
    let mut out = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if !ch.is_ascii() || ch.is_ascii_control() {
            return Err(MobileError::NonAsciiInput(
                "text contains non-ASCII or control characters not supported by `adb shell input text`"
                    .into(),
            ));
        }
        match ch {
            ' ' => out.push_str("%s"),
            '\\' | '"' | '\'' | '(' | ')' | '<' | '>' | '|' | ';' | '&' | '*' | '~' | '`'
            | '$' | '#' | '!' | '?' | '[' | ']' | '{' | '}' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    Ok(out)
}

pub fn validate_open_url(url: &str) -> Result<&str, MobileError> {
    let allow_unsafe = std::env::var("ANYCU_MOBILE_ALLOW_UNSAFE_URLS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    validate_open_url_with_policy(url, allow_unsafe)
}

pub fn validate_open_url_with_policy(url: &str, allow_unsafe: bool) -> Result<&str, MobileError> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.len() > 4096
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(MobileError::InvalidInput("invalid URL".into()));
    }

    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(MobileError::InvalidInput(format!(
            "URL must contain '://': '{trimmed}'"
        )));
    };

    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return Err(MobileError::InvalidInput(format!(
            "invalid URL scheme '{scheme}'"
        )));
    }

    let host_part = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host_part.is_empty() && !allow_unsafe {
        return Err(MobileError::InvalidInput("URL host cannot be empty".into()));
    }

    let lower_scheme = scheme.to_ascii_lowercase();
    if lower_scheme == "http" || lower_scheme == "https" {
        return Ok(trimmed);
    }

    if allow_unsafe && !matches!(lower_scheme.as_str(), "javascript" | "data" | "vbscript") {
        return Ok(trimmed);
    }

    Err(MobileError::InvalidInput(format!(
        "URL scheme '{scheme}' is blocked (only http:// and https:// are allowed unless ANYCU_MOBILE_ALLOW_UNSAFE_URLS=1)"
    )))
}

pub fn anycu_mobile_data_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".anycu").join("mobile"))
}

fn contains_traversal_or_nul(raw: &str) -> bool {
    if raw.contains('\0') {
        return true;
    }
    Path::new(raw)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

fn allowed_output_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(tmp) = std::env::temp_dir().canonicalize() {
        roots.push(tmp);
    }
    if let Ok(cwd) = std::env::current_dir().and_then(|p| p.canonicalize()) {
        roots.push(cwd);
    }
    if let Some(mobile_dir) = anycu_mobile_data_dir() {
        if !mobile_dir.exists() {
            let _ = std::fs::create_dir_all(&mobile_dir);
        }
        if let Ok(canon) = mobile_dir.canonicalize() {
            roots.push(canon);
        }
    }
    roots
}

/// Validates and canonicalizes an output file path, confining it to `temp_dir`, `cwd`, or
/// `~/.anycu/mobile` with an allowed file extension and rejecting traversal / symlinks.
pub fn validate_safe_output_path(
    raw: &str,
    allowed_extensions: &[&str],
) -> Result<PathBuf, MobileError> {
    let extra_roots = allowed_output_roots();
    validate_safe_output_path_within(raw, allowed_extensions, &extra_roots)
}

pub fn validate_safe_output_path_within(
    raw: &str,
    allowed_extensions: &[&str],
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, MobileError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || contains_traversal_or_nul(trimmed) {
        return Err(MobileError::UnsafePath(format!(
            "unsafe output path '{raw}'"
        )));
    }

    let path = Path::new(trimmed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .ok_or_else(|| MobileError::UnsafePath(format!("missing file name in '{raw}'")))?;

    if !allowed_extensions.is_empty() {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !allowed_extensions
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&ext))
        {
            return Err(MobileError::UnsafePath(format!(
                "disallowed file extension '.{ext}' in '{raw}'; expected one of: {}",
                allowed_extensions.join(", ")
            )));
        }
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| MobileError::UnsafePath(format!("cannot resolve cwd: {e}")))?
            .join(path)
    };

    let parent = abs
        .parent()
        .ok_or_else(|| MobileError::UnsafePath(format!("missing parent dir in '{raw}'")))?;
    let canon_parent = parent.canonicalize().map_err(|e| {
        MobileError::UnsafePath(format!(
            "output parent directory '{}' does not exist or cannot be canonicalized: {e}",
            parent.display()
        ))
    })?;

    if !allowed_roots
        .iter()
        .any(|root| canon_parent.starts_with(root))
    {
        return Err(MobileError::UnsafePath(format!(
            "output path '{}' is outside permitted directories (temp, cwd, ~/.anycu/mobile)",
            canon_parent.display()
        )));
    }

    let candidate = canon_parent.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&candidate)
        && meta.file_type().is_symlink()
    {
        return Err(MobileError::UnsafePath(format!(
            "refusing to overwrite symlink '{}'",
            candidate.display()
        )));
    }

    Ok(candidate)
}

pub fn validate_safe_input_file(
    raw: &str,
    allowed_extensions: &[&str],
) -> Result<PathBuf, MobileError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || contains_traversal_or_nul(trimmed) {
        return Err(MobileError::UnsafePath(format!(
            "unsafe input path '{raw}'"
        )));
    }
    let path = Path::new(trimmed);
    if !allowed_extensions.is_empty() {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !allowed_extensions
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&ext))
        {
            return Err(MobileError::UnsafePath(format!(
                "disallowed app package extension '.{ext}' in '{raw}'"
            )));
        }
    }
    let canon = path.canonicalize().map_err(|e| {
        MobileError::InvalidInput(format!("package file '{raw}' not accessible: {e}"))
    })?;
    if !canon.exists() {
        return Err(MobileError::InvalidInput(format!(
            "package file '{}' does not exist",
            canon.display()
        )));
    }
    Ok(canon)
}

pub fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> Result<(), MobileError> {
    let parent = dest
        .parent()
        .ok_or_else(|| MobileError::UnsafePath("missing parent for atomic write".into()))?;
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| MobileError::UnsafePath("missing file name for atomic write".into()))?;
    let tmp_name = format!(
        ".{file_name}.tmp.{}",
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    std::fs::write(&tmp_path, bytes)?;
    if let Err(e) = std::fs::rename(&tmp_path, dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(MobileError::Io(e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_device_id_package_and_locale() {
        assert!(validate_device_id("emulator-5554").is_ok());
        assert!(validate_device_id("127.0.0.1:16384").is_ok());
        assert!(validate_device_id("00008110-001234567890001E").is_ok());
        assert!(validate_device_id("").is_err());
        assert!(validate_device_id("-bad").is_err());
        assert!(validate_device_id("a;rm -rf /").is_err());

        assert!(validate_package_name("com.example.app_1-beta").is_ok());
        assert!(validate_package_name("").is_err());
        assert!(validate_package_name("-rf").is_err());
        assert!(validate_package_name("com.example;id").is_err());

        assert!(validate_locale("en-US").is_ok());
        assert!(validate_locale("zh-Hans, en").is_ok());
        assert!(validate_locale("en;id").is_err());
    }

    #[test]
    fn escapes_adb_shell_text_and_rejects_non_ascii() {
        assert_eq!(escape_adb_shell_text("hello world!").unwrap(), "hello%sworld\\!");
        assert_eq!(
            escape_adb_shell_text("a$b&c(d)").unwrap(),
            "a\\$b\\&c\\(d\\)"
        );
        assert!(escape_adb_shell_text("你好世界").is_err());
        assert!(escape_adb_shell_text("line1\nline2").is_err());
    }

    #[test]
    fn validates_open_urls() {
        assert!(validate_open_url_with_policy("https://example.com/path?a=1", false).is_ok());
        assert!(validate_open_url_with_policy("http://localhost:8080", false).is_ok());
        assert!(validate_open_url_with_policy("intent://scan", false).is_err());
        assert!(validate_open_url_with_policy("file:///etc/passwd", false).is_err());
        assert!(validate_open_url_with_policy("javascript:alert(1)", false).is_err());
        assert!(validate_open_url_with_policy("myapp://open/item", true).is_ok());
        assert!(validate_open_url_with_policy("javascript://alert(1)", true).is_err());
    }

    #[test]
    fn safe_output_path_rejects_traversal_and_outside_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ok_file = root.join("shot.png");
        let resolved = validate_safe_output_path_within(
            ok_file.to_str().unwrap(),
            &["png", "jpg"],
            std::slice::from_ref(&root),
        )
        .unwrap();
        assert_eq!(resolved, ok_file);

        // Traversal rejected
        assert!(
            validate_safe_output_path_within(
                "../evil.png",
                &["png"],
                std::slice::from_ref(&root)
            )
            .is_err()
        );
        // Wrong extension rejected
        assert!(
            validate_safe_output_path_within(
                root.join("evil.exe").to_str().unwrap(),
                &["png"],
                std::slice::from_ref(&root)
            )
            .is_err()
        );
        // Outside root rejected
        let other = tempfile::tempdir().unwrap();
        assert!(
            validate_safe_output_path_within(
                other.path().join("shot.png").to_str().unwrap(),
                &["png"],
                &[root]
            )
            .is_err()
        );
    }
}
