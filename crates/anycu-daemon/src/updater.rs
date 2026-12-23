//! Cross-platform self-check & SHA-256 verified self-updater for `anycu`.
//! Queries GitHub Releases (`caixy-plus/any-cu` by default, overridable via `ANYCU_UPDATE_URL`),
//! verifies `SHA256SUMS.txt` / GitHub asset digest before extraction, and atomically replaces the
//! running executable.

use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/caixy-plus/any-cu/releases/latest";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_EXTRACTED_BINARY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_METADATA_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CHECKSUMS_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 10;

/// Result of checking GitHub Releases for a newer version of `anycu`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub release_notes: String,
    pub published_at: Option<String>,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
    pub checksums_url: Option<String>,
    pub expected_sha256: Option<String>,
}

/// Result of downloading, verifying, and installing an `anycu` update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateApplyResult {
    pub updated: bool,
    pub from_version: String,
    pub to_version: String,
    pub installed_path: Option<String>,
    pub restart_required: bool,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct GithubReleaseDto {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAssetDto>,
}

#[derive(Debug, Deserialize)]
struct GithubAssetDto {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

/// Returns the enclosing `.app` bundle root when `exe` is `<bundle>/Contents/MacOS/<binary>`.
pub fn macos_app_bundle_root(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let is_app = bundle_dir
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
    is_app.then(|| bundle_dir.to_path_buf())
}

/// Resolves the canonical `.app` path for a running executable, mapping a swapped-out
/// `.anyCu.app.bak.<pid>` bundle back to its sibling `anyCu.app` when present.
pub fn canonical_macos_app_bundle(exe: &Path) -> Option<PathBuf> {
    if let Some(bundle) = macos_app_bundle_root(exe) {
        return Some(bundle);
    }
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let bundle = contents_dir.parent()?;
    let is_backup = bundle
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.starts_with(".anyCu.app.bak."));
    if is_backup && let Some(parent) = bundle.parent() {
        let canonical = parent.join("anyCu.app");
        if canonical.is_dir() {
            return Some(canonical);
        }
    }
    None
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodesignIdentity {
    pub identifier: Option<String>,
    pub team_id: Option<String>,
    pub developer_id_authority: bool,
}

/// Parses `Identifier`, `TeamIdentifier`, and `Authority` fields from `codesign -dvv` output.
pub fn parse_codesign_identity(codesign_dvv_output: &str) -> CodesignIdentity {
    let mut id = CodesignIdentity::default();
    for line in codesign_dvv_output.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("Identifier=") {
            let v = val.trim();
            if !v.is_empty() {
                id.identifier = Some(v.to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("TeamIdentifier=") {
            let v = val.trim();
            if !v.is_empty() && !v.eq_ignore_ascii_case("not set") {
                id.team_id = Some(v.to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("Authority=")
            && val.trim().starts_with("Developer ID Application:")
        {
            id.developer_id_authority = true;
        }
    }
    id
}

/// Verifies that a candidate macOS `.app` bundle carries a valid Developer ID signature for
/// `com.anycu.app` matching the current bundle's TeamIdentifier so TCC permissions persist.
pub fn verify_macos_bundle_identity_match(
    current: &CodesignIdentity,
    candidate: &CodesignIdentity,
) -> Result<(), String> {
    if !candidate.developer_id_authority {
        return Err(
            "refusing update: candidate app is not signed with a Developer ID Application certificate"
                .into(),
        );
    }
    if candidate.identifier.as_deref() != Some("com.anycu.app") {
        return Err(format!(
            "refusing update: unexpected bundle identifier {:?} (expected com.anycu.app)",
            candidate.identifier
        ));
    }
    let Some(cand_team) = candidate.team_id.as_deref() else {
        return Err("refusing update: candidate app is missing TeamIdentifier".into());
    };
    if let Some(cur_id) = current.identifier.as_deref()
        && cur_id != "com.anycu.app"
    {
        return Err(format!(
            "refusing update: current bundle identifier '{cur_id}' != 'com.anycu.app'"
        ));
    }
    if let Some(cur_team) = current.team_id.as_deref()
        && cur_team != cand_team
    {
        return Err(format!(
            "refusing update: candidate TeamIdentifier '{cand_team}' differs from installed '{cur_team}' (would reset macOS TCC permissions)"
        ));
    }
    Ok(())
}

fn select_release_asset<'a>(
    assets: &'a [GithubAssetDto],
    os: &str,
    arch: &str,
    prefer_macos_dmg: bool,
) -> Option<&'a GithubAssetDto> {
    if os == "macos" && arch == "aarch64" && prefer_macos_dmg {
        return assets.iter().find(|a| {
            let lc = a.name.to_ascii_lowercase();
            lc.starts_with("anycu-") && lc.ends_with("-macos-arm64.dmg")
        });
    }
    let suffix = expected_platform_target(os, arch).map(|(plat, ext)| format!("-{plat}.{ext}"))?;
    assets.iter().find(|a| {
        let lc = a.name.to_ascii_lowercase();
        lc.starts_with("anycu-") && lc.ends_with(&suffix)
    })
}

/// Maps `(std::env::consts::OS, std::env::consts::ARCH)` to the release archive platform label
/// and archive extension produced by `.github/workflows/release.yml`.
pub fn expected_platform_target(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    match (os, arch) {
        ("windows", "x86_64") => Some(("windows-x86_64", "zip")),
        ("macos", "aarch64") => Some(("macos-arm64", "tar.gz")),
        ("linux", "x86_64") => Some(("linux-x86_64", "tar.gz")),
        _ => None,
    }
}

/// Returns the expected executable filename inside the release archive for `os`.
pub fn expected_binary_name(os: &str) -> &'static str {
    if os == "windows" {
        "anycu.exe"
    } else {
        "anycu"
    }
}

/// Strips an optional leading `v`/`V` and compares semantic versions (`latest > current`).
pub fn is_newer_version(current: &str, latest_tag: &str) -> Option<bool> {
    let cur_str = current.trim().trim_start_matches(['v', 'V']);
    let lat_str = latest_tag.trim().trim_start_matches(['v', 'V']);
    let cur = semver::Version::parse(cur_str).ok()?;
    let lat = semver::Version::parse(lat_str).ok()?;
    Some(lat > cur)
}

/// Parses a `sha256sum` text manifest (`<64-hex>  <filename>`) for `filename` (basename match).
pub fn parse_sha256sums(content: &str, filename: &str) -> Option<String> {
    let want = Path::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let hex_part = parts.next()?.trim();
        let file_part = parts.next()?.trim();
        let cleaned_file = file_part.trim_start_matches('*').trim_start_matches("./");
        let base = Path::new(cleaned_file)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(cleaned_file);
        if base == want && hex_part.len() == 64 && hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hex_part.to_ascii_lowercase());
        }
    }
    None
}

/// Normalizes a digest string (such as GitHub Release's `"sha256:<hex>"`) to 64 lowercase hex chars.
pub fn normalize_digest_hex(raw: &str) -> Option<String> {
    let stripped = raw
        .trim()
        .strip_prefix("sha256:")
        .or_else(|| raw.trim().strip_prefix("SHA256:"))
        .unwrap_or(raw.trim());
    if stripped.len() == 64 && stripped.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(stripped.to_ascii_lowercase())
    } else {
        None
    }
}

/// Verifies `bytes` against an expected 64-character SHA-256 hex digest.
pub fn verify_sha256_bytes(bytes: &[u8], expected_hex: &str) -> bool {
    let Some(expected) = normalize_digest_hex(expected_hex) else {
        return false;
    };
    let actual = hex_lower(&Sha256::digest(bytes));
    actual == expected
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Extracts `binary_name` (matching basename) from an in-memory `.zip` release archive.
pub fn extract_binary_from_zip(zip_bytes: &[u8], binary_name: &str) -> Result<Vec<u8>, String> {
    let cursor = Cursor::new(zip_bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).map_err(|e| format!("failed to open zip archive: {e}"))?;

    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .map_err(|e| format!("failed to read zip entry {idx}: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let Some(safe_path) = entry.enclosed_name() else {
            continue;
        };
        let Some(fname) = safe_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if fname.eq_ignore_ascii_case(binary_name) {
            if entry.size() > MAX_EXTRACTED_BINARY_BYTES {
                return Err(format!(
                    "zip entry '{fname}' exceeds maximum allowed size ({} bytes)",
                    MAX_EXTRACTED_BINARY_BYTES
                ));
            }
            let mut buf = Vec::new();
            let prealloc = entry.size().min(MAX_METADATA_BYTES) as usize;
            buf.try_reserve(prealloc)
                .map_err(|e| format!("failed to allocate extraction buffer for {fname}: {e}"))?;
            entry
                .take(MAX_EXTRACTED_BINARY_BYTES + 1)
                .read_to_end(&mut buf)
                .map_err(|e| format!("failed to extract {fname}: {e}"))?;
            if buf.len() as u64 > MAX_EXTRACTED_BINARY_BYTES {
                return Err(format!(
                    "extracted binary {fname} exceeds maximum allowed size ({} bytes)",
                    MAX_EXTRACTED_BINARY_BYTES
                ));
            }
            if buf.is_empty() {
                return Err(format!("extracted binary {fname} is empty"));
            }
            return Ok(buf);
        }
    }

    Err(format!("binary '{binary_name}' not found inside zip archive"))
}

#[cfg(not(target_os = "windows"))]
fn create_exclusive_temp_dir() -> Result<PathBuf, String> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let base = std::env::temp_dir();
    let pid = std::process::id();
    for attempt in 0..64u32 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(pid);
        hasher.write_u32(attempt);
        let token = hasher.finish();
        let candidate = base.join(format!("anycu-upd-{pid}-{token:016x}"));
        let mut builder = fs::DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp dir failed: {e}")),
        }
    }
    Err("failed to allocate unique temp directory after 64 attempts".into())
}

#[cfg(not(target_os = "windows"))]
fn read_regular_file_bounded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("stat extracted binary failed: {e}")),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(format!(
            "refusing to read symlink from tar.gz archive: {}",
            path.display()
        ));
    }
    if !ft.is_file() {
        return Ok(None);
    }
    if meta.len() == 0 {
        return Err(format!("extracted binary {} is empty", path.display()));
    }
    if meta.len() > MAX_EXTRACTED_BINARY_BYTES {
        return Err(format!(
            "extracted binary {} exceeds maximum allowed size ({} bytes)",
            path.display(),
            MAX_EXTRACTED_BINARY_BYTES
        ));
    }
    let mut buf = Vec::new();
    buf.try_reserve(meta.len() as usize)
        .map_err(|e| format!("failed to allocate extraction buffer: {e}"))?;
    fs::File::open(path)
        .map_err(|e| format!("open extracted binary failed: {e}"))?
        .take(MAX_EXTRACTED_BINARY_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read extracted binary failed: {e}"))?;
    if buf.len() as u64 > MAX_EXTRACTED_BINARY_BYTES {
        return Err(format!(
            "extracted binary {} exceeds maximum allowed size ({} bytes)",
            path.display(),
            MAX_EXTRACTED_BINARY_BYTES
        ));
    }
    if buf.is_empty() {
        return Err(format!("extracted binary {} is empty", path.display()));
    }
    Ok(Some(buf))
}

/// Extracts `binary_name` from a `.tar.gz` archive (supported on Unix hosts via system `tar`).
#[cfg(not(target_os = "windows"))]
pub fn extract_binary_from_targz(archive_bytes: &[u8], binary_name: &str) -> Result<Vec<u8>, String> {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let work_dir = create_exclusive_temp_dir()?;
    let _guard = TempDirGuard(work_dir.clone());

    let archive_path = work_dir.join("release.tar.gz");
    fs::write(&archive_path, archive_bytes).map_err(|e| format!("write tar.gz failed: {e}"))?;

    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(&archive_path)
        .arg("--no-same-owner")
        .arg("--no-same-permissions")
        .arg("-C")
        .arg(&work_dir)
        .status()
        .map_err(|e| format!("failed to invoke tar: {e}"))?;
    if !status.success() {
        return Err(format!("tar extraction exited with status {status}"));
    }

    let direct = work_dir.join(binary_name);
    if let Some(bytes) = read_regular_file_bounded(&direct)? {
        return Ok(bytes);
    }
    for entry in fs::read_dir(&work_dir).map_err(|e| format!("scan extracted dir failed: {e}"))? {
        let p = entry.map_err(|e| e.to_string())?.path();
        if p.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == binary_name)
            && let Some(bytes) = read_regular_file_bounded(&p)?
        {
            return Ok(bytes);
        }
    }
    Err(format!("binary '{binary_name}' not found inside tar.gz archive"))
}

#[cfg(target_os = "windows")]
pub fn extract_binary_from_targz(
    _archive_bytes: &[u8],
    _binary_name: &str,
) -> Result<Vec<u8>, String> {
    Err("tar.gz release archives are only used on Unix platforms".into())
}

#[cfg(target_os = "macos")]
fn install_macos_dmg_bundle(current_app: &Path, dmg_bytes: &[u8]) -> Result<PathBuf, String> {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct DmgMountGuard(PathBuf);
    impl Drop for DmgMountGuard {
        fn drop(&mut self) {
            let ok = std::process::Command::new("hdiutil")
                .args(["detach", "-quiet"])
                .arg(&self.0)
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                let _ = std::process::Command::new("hdiutil")
                    .args(["detach", "-force", "-quiet"])
                    .arg(&self.0)
                    .status();
            }
        }
    }

    let app_parent = current_app
        .parent()
        .ok_or_else(|| format!("cannot determine parent directory of {}", current_app.display()))?;
    let work_dir = create_exclusive_temp_dir()?;
    let _temp_guard = TempDirGuard(work_dir.clone());

    let dmg_path = work_dir.join("update.dmg");
    fs::write(&dmg_path, dmg_bytes).map_err(|e| format!("write update dmg failed: {e}"))?;
    let mount_dir = work_dir.join("mnt");
    fs::create_dir(&mount_dir).map_err(|e| format!("create mount dir failed: {e}"))?;

    let attach = std::process::Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"])
        .arg(&mount_dir)
        .arg(&dmg_path)
        .output()
        .map_err(|e| format!("failed to run hdiutil attach: {e}"))?;
    if !attach.status.success() {
        return Err(format!(
            "hdiutil attach failed: {}",
            String::from_utf8_lossy(&attach.stderr).trim()
        ));
    }
    let _mount_guard = DmgMountGuard(mount_dir.clone());

    let candidate_app = mount_dir.join("anyCu.app");
    let meta = fs::symlink_metadata(&candidate_app)
        .map_err(|e| format!("anyCu.app missing in update dmg: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("refusing update: anyCu.app inside dmg is not a real directory".into());
    }

    let verify = std::process::Command::new("codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&candidate_app)
        .output()
        .map_err(|e| format!("failed to run codesign --verify: {e}"))?;
    if !verify.status.success() {
        return Err(format!(
            "refusing update: candidate app failed codesign verification: {}",
            String::from_utf8_lossy(&verify.stderr).trim()
        ));
    }

    let cand_info = std::process::Command::new("codesign")
        .args(["-dvv"])
        .arg(&candidate_app)
        .output()
        .map_err(|e| format!("failed to inspect candidate signature: {e}"))?;
    if !cand_info.status.success() {
        return Err(format!(
            "refusing update: failed to read candidate codesign identity: {}",
            String::from_utf8_lossy(&cand_info.stderr).trim()
        ));
    }
    let cand_id = parse_codesign_identity(&String::from_utf8_lossy(&cand_info.stderr));

    let cur_id = std::process::Command::new("codesign")
        .args(["-dvv"])
        .arg(current_app)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_codesign_identity(&String::from_utf8_lossy(&o.stderr)))
        .unwrap_or_default();

    verify_macos_bundle_identity_match(&cur_id, &cand_id)?;

    let staged_app = app_parent.join(format!(".anyCu.app.new.{}", std::process::id()));
    let _ = fs::remove_dir_all(&staged_app);
    let ditto = std::process::Command::new("ditto")
        .arg(&candidate_app)
        .arg(&staged_app)
        .output()
        .map_err(|e| format!("failed to run ditto: {e}"))?;
    if !ditto.status.success() {
        let _ = fs::remove_dir_all(&staged_app);
        return Err(format!(
            "failed to copy updated app bundle: {}",
            String::from_utf8_lossy(&ditto.stderr).trim()
        ));
    }

    let verify_staged = std::process::Command::new("codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&staged_app)
        .output()
        .map_err(|e| {
            let _ = fs::remove_dir_all(&staged_app);
            format!("failed to verify staged app bundle: {e}")
        })?;
    if !verify_staged.status.success() {
        let _ = fs::remove_dir_all(&staged_app);
        return Err(format!(
            "refusing update: staged app failed codesign verification: {}",
            String::from_utf8_lossy(&verify_staged.stderr).trim()
        ));
    }

    let backup_app = app_parent.join(format!(".anyCu.app.bak.{}", std::process::id()));
    let _ = fs::remove_dir_all(&backup_app);
    if current_app.exists()
        && let Err(e) = fs::rename(current_app, &backup_app)
    {
        let _ = fs::remove_dir_all(&staged_app);
        return Err(format!(
            "failed to move current app bundle to backup {}: {e}",
            backup_app.display()
        ));
    }
    if let Err(e) = fs::rename(&staged_app, current_app) {
        let _ = fs::remove_dir_all(&staged_app);
        if backup_app.exists() {
            let _ = fs::rename(&backup_app, current_app);
        }
        return Err(format!(
            "failed to install updated app bundle at {}: {e}",
            current_app.display()
        ));
    }
    let _ = fs::remove_dir_all(&backup_app);
    Ok(current_app.to_path_buf())
}

/// Atomically installs `new_binary` over `current_exe`, using a `.old` rename dance on Windows
/// so a running executable can be safely replaced without locking errors.
pub fn install_binary_safely(current_exe: &Path, new_binary: &[u8]) -> Result<PathBuf, String> {
    if new_binary.is_empty() {
        return Err("refusing to install empty binary".into());
    }
    let parent = current_exe
        .parent()
        .ok_or_else(|| format!("cannot determine parent directory of {}", current_exe.display()))?;
    let file_name = current_exe
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid executable name: {}", current_exe.display()))?;

    let new_path = parent.join(format!(".{file_name}.new.{}", std::process::id()));
    fs::write(&new_path, new_binary)
        .map_err(|e| format!("failed to write staged binary {}: {e}", new_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(&new_path, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&new_path);
            return Err(format!("failed to chmod staged binary: {e}"));
        }
        if let Err(e) = fs::rename(&new_path, current_exe) {
            let _ = fs::remove_file(&new_path);
            return Err(format!(
                "failed to replace executable {}: {e}",
                current_exe.display()
            ));
        }
    }

    #[cfg(windows)]
    {
        let old_path = parent.join(format!("{file_name}.old"));
        if old_path.exists()
            && let Err(e) = fs::remove_file(&old_path)
        {
            let _ = fs::remove_file(&new_path);
            return Err(format!(
                "failed to remove stale backup {}: {e}",
                old_path.display()
            ));
        }
        if current_exe.exists()
            && let Err(e) = fs::rename(current_exe, &old_path)
        {
            let _ = fs::remove_file(&new_path);
            return Err(format!(
                "failed to move running executable {} to backup: {e}",
                current_exe.display()
            ));
        }
        if let Err(e) = fs::rename(&new_path, current_exe) {
            let _ = fs::remove_file(&new_path);
            if old_path.exists()
                && let Err(rollback_err) = fs::rename(&old_path, current_exe)
            {
                return Err(format!(
                    "failed to place updated executable {}: {e}; rollback failed ({rollback_err}) — restore manually from {}",
                    current_exe.display(),
                    old_path.display()
                ));
            }
            return Err(format!(
                "failed to place updated executable {}: {e}",
                current_exe.display()
            ));
        }
    }

    Ok(current_exe.to_path_buf())
}

/// Returns the `<exe>.old` backup path created during a Windows self-update.
pub fn stale_old_binary_path(exe: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let parent = exe.parent()?;
        let file_name = exe.file_name().and_then(|s| s.to_str())?;
        Some(parent.join(format!("{file_name}.old")))
    }
    #[cfg(not(windows))]
    {
        let _ = exe;
        None
    }
}

/// Returns true when a leftover `<exe>.old` backup sits beside the running executable on Windows.
pub fn stale_old_binary_exists() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| stale_old_binary_path(&exe))
        .is_some_and(|old_path| old_path.is_file())
}

/// Normalizes a candidate relaunch path after an in-place binary replacement (stripping Linux's
/// `" (deleted)"` suffix and Windows's `.old` suffix when the replacement file exists).
pub fn resolve_relaunch_binary_path(exe: &Path) -> PathBuf {
    let raw = exe.to_string_lossy();
    if let Some(stripped) = raw.strip_suffix(" (deleted)") {
        let candidate = PathBuf::from(stripped);
        if candidate.exists() {
            return candidate;
        }
    }
    if cfg!(windows)
        && let (Some(parent), Some(file_name)) =
            (exe.parent(), exe.file_name().and_then(|s| s.to_str()))
        && file_name.len() > 4
        && file_name[file_name.len() - 4..].eq_ignore_ascii_case(".old")
    {
        let candidate = parent.join(&file_name[..file_name.len() - 4]);
        if candidate.exists() {
            return candidate;
        }
    }
    exe.to_path_buf()
}

/// Best-effort cleanup of a leftover `<exe>.old` binary from a previous Windows self-update.
pub fn cleanup_stale_old_binary() {
    if let Ok(exe) = std::env::current_exe()
        && let Some(old_path) = stale_old_binary_path(&exe)
        && old_path.is_file()
    {
        let _ = fs::remove_file(old_path);
    }
}

fn release_api_url() -> String {
    std::env::var("ANYCU_UPDATE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES_API_URL.to_string())
}

fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1"
        || host == "[::1]"
        || host == "::1"
        || host.eq_ignore_ascii_case("localhost")
}

fn validate_update_url(raw: &str, label: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|e| format!("invalid {label} URL '{raw}': {e}"))?;
    let scheme = parsed.scheme();
    if scheme.eq_ignore_ascii_case("https") {
        return Ok(());
    }
    if scheme.eq_ignore_ascii_case("http")
        && parsed.host_str().is_some_and(is_loopback_host)
    {
        return Ok(());
    }
    Err(format!(
        "refusing insecure {label} URL '{raw}': HTTPS is required (HTTP only allowed for loopback)"
    ))
}

fn check_redirect_allowed(
    had_https: bool,
    next_scheme: &str,
    next_host: Option<&str>,
    hops_so_far: usize,
) -> Result<(), &'static str> {
    if hops_so_far >= MAX_REDIRECT_HOPS {
        return Err("too many redirects");
    }
    if had_https && !next_scheme.eq_ignore_ascii_case("https") {
        return Err("refusing HTTPS downgrade redirect");
    }
    if next_scheme.eq_ignore_ascii_case("https") {
        return Ok(());
    }
    if next_scheme.eq_ignore_ascii_case("http") && next_host.is_some_and(is_loopback_host) {
        return Ok(());
    }
    Err("refusing non-HTTPS redirect")
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        let had_https = attempt
            .previous()
            .iter()
            .any(|u| u.scheme().eq_ignore_ascii_case("https"));
        let next = attempt.url();
        match check_redirect_allowed(
            had_https,
            next.scheme(),
            next.host_str(),
            attempt.previous().len(),
        ) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                reason,
            )),
        }
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(policy)
        .user_agent(format!("anyCu/{CURRENT_VERSION}"))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: u64,
    label: &str,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len > max_bytes
    {
        return Err(format!(
            "{label} exceeds maximum allowed size ({len} > {max_bytes} bytes)"
        ));
    }
    let mut buf = Vec::new();
    if let Some(len) = resp.content_length() {
        let cap = usize::try_from(len).unwrap_or(0).min(8 * 1024 * 1024);
        let _ = buf.try_reserve(cap);
    }
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed to read {label}: {e}"))?
    {
        let next_len = (buf.len() as u64).saturating_add(chunk.len() as u64);
        if next_len > max_bytes {
            return Err(format!(
                "{label} exceeds maximum allowed size ({max_bytes} bytes)"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Queries GitHub Releases for the latest non-draft release and compares against `CURRENT_VERSION`.
pub async fn check_for_updates() -> Result<UpdateCheckResult, String> {
    let url = release_api_url();
    validate_update_url(&url, "release API")?;
    let client = build_http_client(REQUEST_TIMEOUT)?;
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("update check request failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "update server returned HTTP {} for {url}",
            resp.status()
        ));
    }

    let body = read_response_bytes_bounded(resp, MAX_METADATA_BYTES, "update metadata").await?;
    let release: GithubReleaseDto =
        serde_json::from_slice(&body).map_err(|e| format!("invalid release JSON: {e}"))?;

    if release.draft || release.prerelease {
        return Err(format!("latest release '{}' is draft/prerelease", release.tag_name));
    }

    let latest_version = release.tag_name.trim_start_matches(['v', 'V']).to_string();
    let update_available = is_newer_version(CURRENT_VERSION, &release.tag_name).unwrap_or(false);

    let prefer_macos_dmg = cfg!(target_os = "macos")
        && std::env::current_exe()
            .ok()
            .and_then(|p| macos_app_bundle_root(&p))
            .is_some();
    let matched_asset = select_release_asset(
        &release.assets,
        std::env::consts::OS,
        std::env::consts::ARCH,
        prefer_macos_dmg,
    );

    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|a| a.browser_download_url.clone());

    let expected_sha256 = matched_asset
        .and_then(|a| a.digest.as_deref())
        .and_then(normalize_digest_hex);

    Ok(UpdateCheckResult {
        current_version: CURRENT_VERSION.to_string(),
        latest_version,
        update_available,
        release_url: release.html_url,
        release_notes: release.body.unwrap_or_default(),
        published_at: release.published_at,
        asset_name: matched_asset.map(|a| a.name.clone()),
        asset_url: matched_asset.map(|a| a.browser_download_url.clone()),
        asset_size: matched_asset.map(|a| a.size),
        checksums_url,
        expected_sha256,
    })
}

/// Downloads the release archive for the current OS/arch, strictly verifies its SHA-256 digest,
/// extracts the `anycu` binary, and atomically replaces the running executable.
pub async fn download_and_install_update(
    check: &UpdateCheckResult,
    force: bool,
) -> Result<UpdateApplyResult, String> {
    if !check.update_available && !force {
        return Ok(UpdateApplyResult {
            updated: false,
            from_version: check.current_version.clone(),
            to_version: check.latest_version.clone(),
            installed_path: None,
            restart_required: false,
            message: format!("already on latest version v{}", check.current_version),
        });
    }

    let asset_name = check
        .asset_name
        .as_deref()
        .ok_or_else(|| {
            format!(
                "no release archive published for {}/{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        })?;
    let asset_url = check
        .asset_url
        .as_deref()
        .ok_or_else(|| "release asset download URL missing".to_string())?;
    validate_update_url(asset_url, "release asset")?;

    let client = build_http_client(DOWNLOAD_TIMEOUT)?;

    let expected_sha256 = if let Some(ref digest) = check.expected_sha256 {
        digest.clone()
    } else if let Some(ref sums_url) = check.checksums_url {
        validate_update_url(sums_url, "SHA256SUMS.txt")?;
        let sums_resp = client
            .get(sums_url)
            .send()
            .await
            .map_err(|e| format!("failed to download SHA256SUMS.txt: {e}"))?;
        if !sums_resp.status().is_success() {
            return Err(format!(
                "failed to fetch SHA256SUMS.txt: HTTP {}",
                sums_resp.status()
            ));
        }
        let sums_bytes =
            read_response_bytes_bounded(sums_resp, MAX_CHECKSUMS_BYTES, "SHA256SUMS.txt").await?;
        let sums_text = String::from_utf8_lossy(&sums_bytes);
        parse_sha256sums(&sums_text, asset_name)
            .ok_or_else(|| format!("SHA256SUMS.txt does not list '{asset_name}'"))?
    } else {
        return Err(format!(
            "refusing unverified update: no SHA-256 digest or SHA256SUMS.txt found for {asset_name}"
        ));
    };

    let dl_resp = client
        .get(asset_url)
        .send()
        .await
        .map_err(|e| format!("failed to download {asset_name}: {e}"))?;
    if !dl_resp.status().is_success() {
        return Err(format!(
            "download {asset_name} failed with HTTP {}",
            dl_resp.status()
        ));
    }
    let archive_bytes =
        read_response_bytes_bounded(dl_resp, MAX_EXTRACTED_BINARY_BYTES, asset_name).await?;

    if !verify_sha256_bytes(&archive_bytes, &expected_sha256) {
        return Err(format!(
            "SHA-256 verification failed for {asset_name} (expected {expected_sha256})"
        ));
    }

    let current_exe =
        std::env::current_exe().map_err(|e| format!("failed to locate current_exe: {e}"))?;

    #[cfg(target_os = "macos")]
    if let Some(app_bundle) = canonical_macos_app_bundle(&current_exe) {
        if !asset_name.to_ascii_lowercase().ends_with(".dmg") {
            return Err(format!(
                "refusing to overwrite macOS .app bundle with non-DMG asset '{asset_name}'"
            ));
        }
        let installed_path = tokio::task::spawn_blocking(move || {
            install_macos_dmg_bundle(&app_bundle, &archive_bytes)
        })
        .await
        .map_err(|e| format!("macOS bundle update task panicked: {e}"))??;
        return Ok(UpdateApplyResult {
            updated: true,
            from_version: check.current_version.clone(),
            to_version: check.latest_version.clone(),
            installed_path: Some(installed_path.display().to_string()),
            restart_required: true,
            message: format!(
                "updated v{} -> v{} (SHA-256 & Developer ID verified)",
                check.current_version, check.latest_version
            ),
        });
    }

    let bin_name = expected_binary_name(std::env::consts::OS);
    let new_binary = if asset_name.ends_with(".zip") {
        extract_binary_from_zip(&archive_bytes, bin_name)?
    } else if asset_name.ends_with(".tar.gz") {
        extract_binary_from_targz(&archive_bytes, bin_name)?
    } else {
        return Err(format!("unsupported release archive format: {asset_name}"));
    };

    let installed_path = install_binary_safely(&current_exe, &new_binary)?;

    Ok(UpdateApplyResult {
        updated: true,
        from_version: check.current_version.clone(),
        to_version: check.latest_version.clone(),
        installed_path: Some(installed_path.display().to_string()),
        restart_required: true,
        message: format!(
            "updated v{} -> v{} (SHA-256 verified)",
            check.current_version, check.latest_version
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_equal_and_downgrade() {
        assert_eq!(is_newer_version("0.1.5", "v0.1.6"), Some(true));
        assert_eq!(is_newer_version("0.1.5", "v0.2.0"), Some(true));
        assert_eq!(is_newer_version("0.1.5", "v1.0.0"), Some(true));
        assert_eq!(is_newer_version("0.1.5", "v0.1.5"), Some(false));
        assert_eq!(is_newer_version("0.1.5", "0.1.4"), Some(false));
        assert_eq!(is_newer_version("0.1.5-rc.1", "v0.1.5"), Some(true));
        assert_eq!(is_newer_version("0.1.5", "invalid-tag"), None);
    }

    #[test]
    fn sha256_manifest_and_digest_verification_work() {
        let payload = b"anycu-test-binary-payload";
        let digest = hex_lower(&Sha256::digest(payload));
        let other = "0".repeat(64);
        let sums = format!(
            "# comment\n{other}  anycu-v0.1.6-linux-x86_64.tar.gz\n{digest} *./anycu-v0.1.6-windows-x86_64.zip\n"
        );
        assert_eq!(
            parse_sha256sums(&sums, "anycu-v0.1.6-windows-x86_64.zip").as_deref(),
            Some(digest.as_str())
        );
        assert_eq!(
            normalize_digest_hex(&format!("sha256:{}", digest.to_uppercase())).as_deref(),
            Some(digest.as_str())
        );
        assert!(verify_sha256_bytes(payload, &format!("sha256:{digest}")));
        assert!(!verify_sha256_bytes(payload, &other));
    }

    #[test]
    fn extract_binary_from_zip_finds_executable_and_rejects_missing() {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("README.md", opts).unwrap();
            zw.write_all(b"readme").unwrap();
            zw.start_file("bin/anycu.exe", opts).unwrap();
            zw.write_all(b"MZ-dummy-binary").unwrap();
            zw.finish().unwrap();
        }
        let archive = cursor.into_inner();
        let extracted = extract_binary_from_zip(&archive, "anycu.exe").unwrap();
        assert_eq!(extracted, b"MZ-dummy-binary");
        assert!(extract_binary_from_zip(&archive, "missing.exe").is_err());
    }

    #[test]
    fn install_binary_safely_replaces_target_in_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join("anycu.exe");
        fs::write(&exe_path, b"old-binary").unwrap();

        let installed = install_binary_safely(&exe_path, b"new-binary").unwrap();
        assert_eq!(installed, exe_path);
        assert_eq!(fs::read(&exe_path).unwrap(), b"new-binary");

        #[cfg(windows)]
        {
            let backup = dir.path().join("anycu.exe.old");
            assert_eq!(fs::read(&backup).unwrap(), b"old-binary");
        }
    }

    #[test]
    fn extract_binary_from_zip_rejects_oversized_uncompressed_size_header() {
        // Craft a minimal valid zip whose central directory and local header claim an
        // uncompressed size exceeding MAX_EXTRACTED_BINARY_BYTES so extraction rejects it
        // before attempting to allocate or decompress.
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("anycu.exe", opts).unwrap();
            zw.write_all(b"small").unwrap();
            zw.finish().unwrap();
        }
        let mut archive = cursor.into_inner();
        let fake_size: u32 = u32::try_from(MAX_EXTRACTED_BINARY_BYTES + 1).unwrap();
        let fake_le = fake_size.to_le_bytes();
        // Local file header uncompressed size sits at offset 22..26.
        assert_eq!(&archive[0..4], b"PK\x03\x04");
        archive[22..26].copy_from_slice(&fake_le);
        // Central directory header uncompressed size sits at cd_offset + 24..28.
        let cd_pos = archive
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory header present");
        archive[cd_pos + 24..cd_pos + 28].copy_from_slice(&fake_le);

        let err = extract_binary_from_zip(&archive, "anycu.exe").unwrap_err();
        assert!(
            err.contains("exceeds maximum allowed size"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_update_url_enforces_https_except_loopback() {
        assert!(validate_update_url("https://api.github.com/repos/a/b", "api").is_ok());
        assert!(validate_update_url("http://127.0.0.1:8080/release.json", "api").is_ok());
        assert!(validate_update_url("http://localhost:8080/release.json", "api").is_ok());
        assert!(validate_update_url("http://[::1]:8080/release.json", "api").is_ok());

        assert!(validate_update_url("http://example.com/release.json", "api").is_err());
        assert!(validate_update_url("http://192.168.1.1/release.json", "api").is_err());
        assert!(validate_update_url("file:///etc/passwd", "api").is_err());
        assert!(validate_update_url("not-a-url", "api").is_err());
    }

    #[test]
    fn redirect_policy_blocks_https_downgrade_non_loopback_http_and_excess_hops() {
        assert!(check_redirect_allowed(true, "https", Some("objects.githubusercontent.com"), 1).is_ok());
        assert!(check_redirect_allowed(false, "http", Some("127.0.0.1"), 1).is_ok());
        assert!(check_redirect_allowed(false, "http", Some("[::1]"), 1).is_ok());

        assert!(check_redirect_allowed(true, "http", Some("127.0.0.1"), 1).is_err());
        assert!(check_redirect_allowed(true, "http", Some("example.com"), 1).is_err());
        assert!(check_redirect_allowed(false, "http", Some("example.com"), 1).is_err());
        assert!(
            check_redirect_allowed(true, "https", Some("example.com"), MAX_REDIRECT_HOPS).is_err()
        );
    }

    #[test]
    fn macos_app_bundle_root_and_canonical_detect_bundles_and_backups() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("anyCu.app");
        let exe = app.join("Contents").join("MacOS").join("anycu");
        assert_eq!(macos_app_bundle_root(&exe).as_deref(), Some(app.as_path()));
        assert_eq!(canonical_macos_app_bundle(&exe).as_deref(), Some(app.as_path()));

        fs::create_dir_all(&app).unwrap();
        let backup = dir.path().join(".anyCu.app.bak.1234");
        let backup_exe = backup.join("Contents").join("MacOS").join("anycu");
        assert_eq!(
            canonical_macos_app_bundle(&backup_exe).as_deref(),
            Some(app.as_path())
        );

        let bare = dir.path().join("target").join("release").join("anycu");
        assert_eq!(macos_app_bundle_root(&bare), None);
        assert_eq!(canonical_macos_app_bundle(&bare), None);
    }

    #[test]
    fn select_release_asset_prefers_dmg_for_macos_app_bundle_without_targz_fallback() {
        let mk = |name: &str| GithubAssetDto {
            name: name.to_string(),
            browser_download_url: format!("https://example.com/{name}"),
            size: 10,
            digest: None,
        };
        let both = vec![
            mk("anycu-v0.2.2-macos-arm64.tar.gz"),
            mk("anyCu-v0.2.2-macos-arm64.dmg"),
        ];
        assert_eq!(
            select_release_asset(&both, "macos", "aarch64", true).map(|a| a.name.as_str()),
            Some("anyCu-v0.2.2-macos-arm64.dmg")
        );
        assert_eq!(
            select_release_asset(&both, "macos", "aarch64", false).map(|a| a.name.as_str()),
            Some("anycu-v0.2.2-macos-arm64.tar.gz")
        );

        let targz_only = vec![mk("anycu-v0.2.2-macos-arm64.tar.gz")];
        assert!(select_release_asset(&targz_only, "macos", "aarch64", true).is_none());
    }

    #[test]
    fn codesign_identity_parser_and_matcher_enforce_developer_id_and_team_parity() {
        let signed = parse_codesign_identity(
            "Identifier=com.anycu.app\n\
             Authority=Developer ID Application: Example Dev (TEAM123456)\n\
             TeamIdentifier=TEAM123456\n",
        );
        assert_eq!(signed.identifier.as_deref(), Some("com.anycu.app"));
        assert_eq!(signed.team_id.as_deref(), Some("TEAM123456"));
        assert!(signed.developer_id_authority);
        assert!(verify_macos_bundle_identity_match(&signed, &signed).is_ok());

        // Upgrading from an unsigned/ad-hoc local bundle to a Developer ID bundle is allowed.
        let adhoc = parse_codesign_identity(
            "Identifier=com.anycu.app\nTeamIdentifier=not set\n",
        );
        assert_eq!(adhoc.team_id, None);
        assert!(!adhoc.developer_id_authority);
        assert!(verify_macos_bundle_identity_match(&adhoc, &signed).is_ok());
        // Candidate must never be ad-hoc.
        assert!(verify_macos_bundle_identity_match(&signed, &adhoc).is_err());

        // Mismatched TeamIdentifier must be rejected to preserve TCC permissions.
        let other_team = parse_codesign_identity(
            "Identifier=com.anycu.app\n\
             Authority=Developer ID Application: Other Dev (OTHER99999)\n\
             TeamIdentifier=OTHER99999\n",
        );
        assert!(verify_macos_bundle_identity_match(&signed, &other_team).is_err());

        // Mismatched bundle identifier must be rejected.
        let other_id = parse_codesign_identity(
            "Identifier=com.example.imposter\n\
             Authority=Developer ID Application: Example Dev (TEAM123456)\n\
             TeamIdentifier=TEAM123456\n",
        );
        assert!(verify_macos_bundle_identity_match(&signed, &other_id).is_err());

        // Non-Developer-ID certificate (e.g. Apple Development) must be rejected.
        let dev_cert = parse_codesign_identity(
            "Identifier=com.anycu.app\n\
             Authority=Apple Development: Example Dev (DEV1234567)\n\
             TeamIdentifier=TEAM123456\n",
        );
        assert!(!dev_cert.developer_id_authority);
        assert!(verify_macos_bundle_identity_match(&signed, &dev_cert).is_err());
    }

    #[test]
    fn resolve_relaunch_binary_path_strips_deleted_and_windows_old_suffixes() {
        let dir = tempfile::tempdir().unwrap();
        let real_bin = dir.path().join("anycu.exe");
        fs::write(&real_bin, b"new").unwrap();

        let deleted = PathBuf::from(format!("{} (deleted)", real_bin.display()));
        assert_eq!(resolve_relaunch_binary_path(&deleted), real_bin);

        let missing_base = dir.path().join("missing.exe");
        let missing_deleted = PathBuf::from(format!("{} (deleted)", missing_base.display()));
        assert_eq!(resolve_relaunch_binary_path(&missing_deleted), missing_deleted);

        let old_bin = dir.path().join("anycu.exe.old");
        fs::write(&old_bin, b"old").unwrap();
        #[cfg(windows)]
        assert_eq!(resolve_relaunch_binary_path(&old_bin), real_bin);
        #[cfg(not(windows))]
        assert_eq!(resolve_relaunch_binary_path(&old_bin), old_bin);

        assert_eq!(resolve_relaunch_binary_path(&real_bin), real_bin);
    }
}
