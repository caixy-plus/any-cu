//! Windows `PP-OCRv5 Mobile` ONNX model & DirectML runtime cache manager.
//! Stores models in `%LOCALAPPDATA%\anycu\models\pp-ocrv5\` (never checked into Git),
//! verifies SHA-256 digests on every asset, and triggers non-blocking background initialization.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::PlatformError;

const DET_FILENAME: &str = "ch_PP-OCRv5_det_mobile.onnx";
const REC_FILENAME: &str = "ch_PP-OCRv5_rec_mobile.onnx";
const DICT_FILENAME: &str = "ppocrv5_dict.txt";
const ORT_DLL_FILENAME: &str = "onnxruntime.dll";
const ORT_SHARED_DLL_FILENAME: &str = "onnxruntime_providers_shared.dll";

const DET_SOURCES: &[(&str, &str)] = &[
    (
        "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/master/onnx/PP-OCRv5/det/ch_PP-OCRv5_det_mobile.onnx",
        "4d97c44a20d30a81aad087d6a396b08f786c4635742afc391f6621f5c6ae78ae",
    ),
    (
        "https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_det_onnx/resolve/main/inference.onnx",
        "a431985659dc921974177a95adcfbb90fd9e51989a5e04d70d0b75f597b6e61d",
    ),
];

const REC_SOURCES: &[(&str, &str)] = &[
    (
        "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/master/onnx/PP-OCRv5/rec/ch_PP-OCRv5_rec_mobile.onnx",
        "5825fc7ebf84ae7a412be049820b4d86d77620f204a041697b0494669b1742c5",
    ),
    (
        "https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_rec_onnx/resolve/main/inference.onnx",
        "da72dc72ca4dc220df0dfde68c1dedc31c58d3e76a25871122e5056227d50092",
    ),
];

const DICT_SOURCES: &[(&str, &str)] = &[(
    "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/master/paddle/PP-OCRv5/rec/ch_PP-OCRv5_rec_mobile/ppocrv5_dict.txt",
    "d1979e9f794c464c0d2e0b70a7fe14dd978e9dc644c0e71f14158cdf8342af1b",
)];

const ORT_DML_NUPKG_URL: &str = "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.directml/1.22.1/microsoft.ml.onnxruntime.directml.1.22.1.nupkg";
const ORT_DML_NUPKG_SHA256: &str =
    "210823f9932f81f222e2d05d04531d948a4d75dbf527dfb94195ad61371ab728";
const ORT_DLL_SHA256: &str =
    "f722dd91a311b9fa4b7f2341d22c379a72fb7bc5b639df18b64821f23cdde14b";
const ORT_SHARED_DLL_SHA256: &str =
    "7de6659e55a0e02a8e7ca94ab2864d0e6ea59add87c3e947e8990229ae7f5e3a";

#[derive(Debug, Clone)]
pub struct PpOcrAssetPaths {
    pub model_dir: PathBuf,
    pub det_model: PathBuf,
    pub rec_model: PathBuf,
    pub dict_file: PathBuf,
    pub ort_dll: PathBuf,
}

static VERIFIED_PATHS_CACHE: OnceLock<PpOcrAssetPaths> = OnceLock::new();
static BG_DOWNLOAD_ACTIVE: AtomicBool = AtomicBool::new(false);
static BG_DOWNLOAD_FAILED: AtomicBool = AtomicBool::new(false);

pub fn default_model_cache_dir() -> PathBuf {
    dirs::data_local_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("anycu")
        .join("models")
        .join("pp-ocrv5")
}

fn runtime_dll_dir(model_dir: &Path) -> PathBuf {
    model_dir.join("runtime")
}

fn find_verified_ort_dll(model_dir: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(ORT_DLL_FILENAME));
    }
    candidates.push(runtime_dll_dir(model_dir).join(ORT_DLL_FILENAME));

    for path in candidates {
        if verify_file_sha256_any(&path, &[ORT_DLL_SHA256]) {
            let shared_ok = path
                .parent()
                .map(|p| verify_file_sha256_any(&p.join(ORT_SHARED_DLL_FILENAME), &[ORT_SHARED_DLL_SHA256]))
                .unwrap_or(false);
            if shared_ok {
                return Some(path);
            }
        }
    }
    None
}

/// Fast non-blocking check returning verified asset paths if all models and ORT DirectML DLLs are cached.
pub fn verified_assets_if_ready() -> Option<&'static PpOcrAssetPaths> {
    if let Some(cached) = VERIFIED_PATHS_CACHE.get() {
        return Some(cached);
    }
    let dir = default_model_cache_dir();
    let det = dir.join(DET_FILENAME);
    let rec = dir.join(REC_FILENAME);
    let dict = dir.join(DICT_FILENAME);

    let det_hashes = [DET_SOURCES[0].1, DET_SOURCES[1].1];
    let rec_hashes = [REC_SOURCES[0].1, REC_SOURCES[1].1];
    let dict_hashes = [DICT_SOURCES[0].1];

    if !verify_file_sha256_any(&det, &det_hashes)
        || !verify_file_sha256_any(&rec, &rec_hashes)
        || !verify_file_sha256_any(&dict, &dict_hashes)
    {
        return None;
    }

    let ort_dll = find_verified_ort_dll(&dir)?;
    let _ = VERIFIED_PATHS_CACHE.set(PpOcrAssetPaths {
        model_dir: dir,
        det_model: det,
        rec_model: rec,
        dict_file: dict,
        ort_dll,
    });
    VERIFIED_PATHS_CACHE.get()
}

/// Spawns at most one background download thread to fetch & verify PP-OCRv5 models + ORT DirectML runtime
/// so the caller can fall back to WinRT immediately on cold start without blocking `observe`.
pub fn trigger_background_download_if_needed() {
    if VERIFIED_PATHS_CACHE.get().is_some() || BG_DOWNLOAD_FAILED.load(Ordering::Acquire) {
        return;
    }
    if BG_DOWNLOAD_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("anycu-ppocr-download".into())
        .spawn(|| {
            match ensure_assets_downloaded_sync() {
                Ok(paths) => {
                    tracing::info!(
                        "PP-OCRv5 models & DirectML runtime ready at {}",
                        paths.model_dir.display()
                    );
                }
                Err(err) => {
                    BG_DOWNLOAD_FAILED.store(true, Ordering::Release);
                    tracing::warn!("background PP-OCRv5 asset download skipped/failed: {err}");
                }
            }
            BG_DOWNLOAD_ACTIVE.store(false, Ordering::Release);
        });
}

/// Synchronously ensures all PP-OCRv5 ONNX models, dictionary, and ONNX Runtime DirectML DLLs
/// are present and SHA-256 verified in `%LOCALAPPDATA%\anycu\models\pp-ocrv5\`.
pub fn ensure_assets_downloaded_sync() -> Result<PpOcrAssetPaths, PlatformError> {
    if let Some(cached) = verified_assets_if_ready() {
        return Ok(cached.clone());
    }
    let dir = default_model_cache_dir();
    fs::create_dir_all(&dir).map_err(|e| {
        PlatformError::Internal(format!("create PP-OCRv5 cache dir {}: {e}", dir.display()))
    })?;

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent("anycu-ppocr-downloader/0.1")
        .build()
        .map_err(|e| PlatformError::Internal(format!("HTTP client init failed: {e}")))?;

    let det = ensure_file_with_sources(&client, &dir.join(DET_FILENAME), DET_SOURCES)?;
    let rec = ensure_file_with_sources(&client, &dir.join(REC_FILENAME), REC_SOURCES)?;
    let dict = ensure_file_with_sources(&client, &dir.join(DICT_FILENAME), DICT_SOURCES)?;
    let ort_dll = ensure_ort_directml_dlls(&client, &dir)?;

    let paths = PpOcrAssetPaths {
        model_dir: dir,
        det_model: det,
        rec_model: rec,
        dict_file: dict,
        ort_dll,
    };
    let _ = VERIFIED_PATHS_CACHE.set(paths.clone());
    Ok(paths)
}

fn ensure_file_with_sources(
    client: &reqwest::blocking::Client,
    dest: &Path,
    sources: &[(&str, &str)],
) -> Result<PathBuf, PlatformError> {
    let accepted: Vec<&str> = sources.iter().map(|(_, h)| *h).collect();
    if verify_file_sha256_any(dest, &accepted) {
        return Ok(dest.to_path_buf());
    }

    let mut last_err = String::new();
    for (url, expected_sha) in sources {
        match download_verified_bytes(client, url, expected_sha) {
            Ok(bytes) => {
                atomic_write(dest, &bytes)?;
                return Ok(dest.to_path_buf());
            }
            Err(e) => {
                last_err = format!("{url}: {e}");
                tracing::debug!("PP-OCRv5 download mirror failed ({last_err})");
            }
        }
    }
    Err(PlatformError::Internal(format!(
        "failed to download {}: {last_err}",
        dest.display()
    )))
}

fn ensure_ort_directml_dlls(
    client: &reqwest::blocking::Client,
    model_dir: &Path,
) -> Result<PathBuf, PlatformError> {
    if let Some(existing) = find_verified_ort_dll(model_dir) {
        return Ok(existing);
    }

    let rt_dir = runtime_dll_dir(model_dir);
    fs::create_dir_all(&rt_dir).map_err(|e| {
        PlatformError::Internal(format!("create ORT runtime dir {}: {e}", rt_dir.display()))
    })?;

    let nupkg_bytes = download_verified_bytes(client, ORT_DML_NUPKG_URL, ORT_DML_NUPKG_SHA256)?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(nupkg_bytes))
        .map_err(|e| PlatformError::Internal(format!("invalid ORT DirectML nupkg zip: {e}")))?;

    let dll_specs = [
        ("runtimes/win-x64/native/onnxruntime.dll", ORT_DLL_FILENAME, ORT_DLL_SHA256),
        (
            "runtimes/win-x64/native/onnxruntime_providers_shared.dll",
            ORT_SHARED_DLL_FILENAME,
            ORT_SHARED_DLL_SHA256,
        ),
    ];

    for (entry_path, out_name, expected_sha) in dll_specs {
        let mut entry = archive.by_name(entry_path).map_err(|e| {
            PlatformError::Internal(format!("missing {entry_path} in DirectML nupkg: {e}"))
        })?;
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry
            .read_to_end(&mut buf)
            .map_err(|e| PlatformError::Internal(format!("read {entry_path} failed: {e}")))?;
        let actual = sha256_hex(&buf);
        if actual != expected_sha {
            return Err(PlatformError::Internal(format!(
                "SHA-256 mismatch for {out_name}: expected {expected_sha}, got {actual}"
            )));
        }
        atomic_write(&rt_dir.join(out_name), &buf)?;
    }

    Ok(rt_dir.join(ORT_DLL_FILENAME))
}

const MAX_MODEL_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn download_verified_bytes(
    client: &reqwest::blocking::Client,
    url: &str,
    expected_sha256: &str,
) -> Result<Vec<u8>, PlatformError> {
    let mut resp = client
        .get(url)
        .send()
        .map_err(|e| PlatformError::Internal(format!("HTTP GET failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(PlatformError::Internal(format!("HTTP status {}", resp.status())));
    }
    let mut bytes = Vec::new();
    resp.by_ref()
        .take(MAX_MODEL_DOWNLOAD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| PlatformError::Internal(format!("HTTP body read failed: {e}")))?;
    if bytes.len() as u64 > MAX_MODEL_DOWNLOAD_BYTES {
        return Err(PlatformError::Internal(format!(
            "HTTP body exceeded {MAX_MODEL_DOWNLOAD_BYTES} bytes for {url}"
        )));
    }
    let actual = sha256_hex(&bytes);
    if actual != expected_sha256 {
        return Err(PlatformError::Internal(format!(
            "SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
        )));
    }
    Ok(bytes)
}

fn atomic_write(dest: &Path, bytes: &[u8]) -> Result<(), PlatformError> {
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("asset");
    let tmp = dest.with_file_name(format!(".{fname}.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> Result<(), PlatformError> {
        let mut file = fs::File::create(&tmp)
            .map_err(|e| PlatformError::Internal(format!("create {}: {e}", tmp.display())))?;
        file.write_all(bytes)
            .map_err(|e| PlatformError::Internal(format!("write {}: {e}", tmp.display())))?;
        file.sync_all()
            .map_err(|e| PlatformError::Internal(format!("sync {}: {e}", tmp.display())))?;
        drop(file);
        fs::rename(&tmp, dest).map_err(|e| {
            PlatformError::Internal(format!("rename {} -> {}: {e}", tmp.display(), dest.display()))
        })?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

fn verify_file_sha256_any(path: &Path, expected_hashes: &[&str]) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    let digest = format!("{:x}", hasher.finalize());
    expected_hashes.iter().any(|&h| h == digest)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}
