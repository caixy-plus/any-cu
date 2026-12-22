//! Windows OCR orchestrator:
//! - Primary: `PP-OCRv5 Mobile` (ONNX Runtime with DirectML GPU acceleration + CPU AVX2 fallback)
//! - Offline Fallback: Fixed `Windows.Media.Ocr` preferring `zh-Hans-CN` + `Bgra8` (`BitmapAlphaMode::Ignore`)

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anycu_core::{Rect, UiNode};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::HSTRING;

use crate::PlatformError;
use crate::ppocr_logic::compute_frame_hash64;
use crate::windows::ocr_models::trigger_background_download_if_needed;
use crate::windows::ppocr::{
    WindowsOcrEngineKind, last_active_engine, record_active_engine, try_recognize_with_ppocr,
};
use crate::windows_logic::{deduplicate_ocr_lines, merge_ocr_word_rects};

static LOGGED_WINRT_FALLBACK: AtomicBool = AtomicBool::new(false);

const WINDOW_OCR_CACHE_MAX: usize = 32;
const WINDOW_OCR_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct CachedWindowOcr {
    width: u32,
    height: u32,
    bounds_key: (i64, i64, i64, i64),
    frame_hash: u64,
    engine_kind: WindowsOcrEngineKind,
    nodes: Vec<UiNode>,
    cached_at: Instant,
}

static WINDOW_OCR_CACHE: OnceLock<Mutex<HashMap<u64, CachedWindowOcr>>> = OnceLock::new();

fn window_ocr_cache() -> &'static Mutex<HashMap<u64, CachedWindowOcr>> {
    WINDOW_OCR_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn bounds_cache_key(b: Rect) -> (i64, i64, i64, i64) {
    (
        b.x.round() as i64,
        b.y.round() as i64,
        b.width.round() as i64,
        b.height.round() as i64,
    )
}

pub fn current_ocr_engine_label() -> &'static str {
    last_active_engine().as_str()
}

fn create_zh_friendly_winrt_engine() -> Result<(OcrEngine, String), PlatformError> {
    if let Ok(zh_lang) = Language::CreateLanguage(&HSTRING::from("zh-Hans-CN"))
        && OcrEngine::IsLanguageSupported(&zh_lang).unwrap_or(false)
        && let Ok(engine) = OcrEngine::TryCreateFromLanguage(&zh_lang)
    {
        return Ok((engine, "zh-Hans-CN".into()));
    }

    if let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() {
        let count = langs.Size().unwrap_or(0);
        let mut best: Option<(u8, Language, String)> = None;
        for idx in 0..count {
            let Ok(lang) = langs.GetAt(idx) else {
                continue;
            };
            let tag = lang
                .LanguageTag()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let lc = tag.to_ascii_lowercase();
            let rank = if lc == "zh-hans-cn" {
                0
            } else if lc.starts_with("zh-hans") {
                1
            } else if lc.starts_with("zh-") || lc == "zh" {
                2
            } else {
                10
            };
            if best.as_ref().is_none_or(|(best_r, _, _)| rank < *best_r) {
                best = Some((rank, lang, tag));
                if rank == 0 {
                    break;
                }
            }
        }
        if let Some((rank, lang, tag)) = best
            && rank < 10
            && let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang)
        {
            return Ok((engine, tag));
        }
    }

    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        let tag = engine
            .RecognizerLanguage()
            .and_then(|l| l.LanguageTag())
            .map(|s| s.to_string())
            .unwrap_or_else(|_| "user-profile".into());
        return Ok((engine, tag));
    }

    let langs = OcrEngine::AvailableRecognizerLanguages().map_err(|e| {
        PlatformError::Internal(format!("OcrEngine::AvailableRecognizerLanguages failed: {e}"))
    })?;
    let first = langs.GetAt(0).map_err(|_| {
        PlatformError::Internal("no Windows.Media.Ocr language packs installed on host".into())
    })?;
    let tag = first
        .LanguageTag()
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "unknown".into());
    let engine = OcrEngine::TryCreateFromLanguage(&first)
        .map_err(|e| PlatformError::Internal(format!("OcrEngine::TryCreateFromLanguage failed: {e}")))?;
    Ok((engine, tag))
}

/// Runs fixed Windows `Windows.Media.Ocr` (preferring `zh-Hans-CN` and converting RGBA8 -> BGRA8
/// with `BitmapAlphaMode::Ignore`) as the instant offline fallback engine.
pub fn recognize_window_text_nodes_with_winrt(
    rgba: &[u8],
    width: u32,
    height: u32,
    window_bounds: Rect,
) -> Result<Vec<UiNode>, PlatformError> {
    if width == 0 || height == 0 || window_bounds.width <= 1.0 || window_bounds.height <= 1.0 {
        return Ok(Vec::new());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| PlatformError::Internal("OCR buffer size overflow".into()))?;
    if rgba.len() < expected {
        return Err(PlatformError::Internal(
            "OCR RGBA buffer shorter than width*height*4".into(),
        ));
    }

    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    let (engine, lang_tag) = create_zh_friendly_winrt_engine()?;
    tracing::debug!("WinRT OCR active language tag: {lang_tag}");

    // Convert RGBA8 -> BGRA8 with opaque alpha (WinRT OCR recommends Bgra8 + BitmapAlphaMode::Ignore).
    let mut bgra = Vec::with_capacity(expected);
    for px in rgba[..expected].as_chunks::<4>().0 {
        bgra.push(px[2]);
        bgra.push(px[1]);
        bgra.push(px[0]);
        bgra.push(255);
    }

    let writer = DataWriter::new()
        .map_err(|e| PlatformError::Internal(format!("DataWriter::new failed: {e}")))?;
    writer
        .WriteBytes(&bgra)
        .map_err(|e| PlatformError::Internal(format!("DataWriter::WriteBytes failed: {e}")))?;
    let ibuf = writer
        .DetachBuffer()
        .map_err(|e| PlatformError::Internal(format!("DataWriter::DetachBuffer failed: {e}")))?;

    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &ibuf,
        BitmapPixelFormat::Bgra8,
        width as i32,
        height as i32,
        BitmapAlphaMode::Ignore,
    )
    .map_err(|e| {
        PlatformError::Internal(format!("SoftwareBitmap::CreateCopyWithAlphaFromBuffer failed: {e}"))
    })?;

    let op = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| PlatformError::Internal(format!("OcrEngine::RecognizeAsync failed: {e}")))?;
    let result = op
        .get()
        .map_err(|e| PlatformError::Internal(format!("OcrResult::get failed: {e}")))?;

    let lines = result
        .Lines()
        .map_err(|e| PlatformError::Internal(format!("OcrResult::Lines failed: {e}")))?;

    let scale_x = window_bounds.width / f64::from(width);
    let scale_y = window_bounds.height / f64::from(height);
    let mut raw_lines = Vec::new();

    for line in lines {
        let Ok(text_hs) = line.Text() else {
            continue;
        };
        let text = text_hs.to_string();
        let Ok(words) = line.Words() else {
            continue;
        };
        let mut word_rects = Vec::new();
        for w in words {
            if let Ok(br) = w.BoundingRect() {
                word_rects.push(Rect {
                    x: f64::from(br.X) * scale_x,
                    y: f64::from(br.Y) * scale_y,
                    width: f64::from(br.Width) * scale_x,
                    height: f64::from(br.Height) * scale_y,
                });
            }
        }
        if let Some(screen_rect) = merge_ocr_word_rects(&word_rects, window_bounds) {
            raw_lines.push((text, screen_rect));
        }
    }

    let nodes = deduplicate_ocr_lines(raw_lines)
        .into_iter()
        .map(|(text, rect)| UiNode {
            ref_id: String::new(),
            role: "OcrText".into(),
            name: Some(text),
            value: None,
            description: None,
            url: None,
            identifier: None,
            placeholder: None,
            bounds: Some(rect),
            enabled: true,
            focused: false,
            checked: None,
            actions: vec!["Click".into()],
            children: Vec::new(),
            backend_key: Some("ocr".into()),
        })
        .collect();

    Ok(nodes)
}

/// Runs Windows OCR over an RGBA8 frame (`PP-OCRv5` DirectML/CPU preferred, triggering async
/// background download when not cached yet and falling back cleanly to fixed WinRT `zh-Hans-CN`).
pub fn recognize_window_text_nodes_with_engine(
    rgba: &[u8],
    width: u32,
    height: u32,
    window_bounds: Rect,
) -> Result<(Vec<UiNode>, WindowsOcrEngineKind), PlatformError> {
    if width == 0 || height == 0 || window_bounds.width <= 1.0 || window_bounds.height <= 1.0 {
        return Ok((Vec::new(), last_active_engine()));
    }

    match try_recognize_with_ppocr(rgba, width, height, window_bounds) {
        Some(Ok((nodes, kind))) => return Ok((nodes, kind)),
        Some(Err(err)) => {
            tracing::warn!("PP-OCRv5 inference error ({err}); falling back to WinRT OCR");
        }
        None => {
            if !LOGGED_WINRT_FALLBACK.swap(true, Ordering::AcqRel) {
                tracing::info!(
                    "PP-OCRv5 models/runtime not cached yet; starting background download and using WinRT zh-Hans-CN fallback for this observe"
                );
            }
            trigger_background_download_if_needed();
        }
    }

    record_active_engine(WindowsOcrEngineKind::WinRt);
    let nodes = recognize_window_text_nodes_with_winrt(rgba, width, height, window_bounds)?;
    Ok((nodes, WindowsOcrEngineKind::WinRt))
}

pub fn recognize_window_text_nodes(
    rgba: &[u8],
    width: u32,
    height: u32,
    window_bounds: Rect,
) -> Result<Vec<UiNode>, PlatformError> {
    let (nodes, _) = recognize_window_text_nodes_with_engine(rgba, width, height, window_bounds)?;
    Ok(nodes)
}

/// Whole-frame per-window OCR with sub-millisecond strided FNV-1a frame-hash caching so
/// unchanged static windows skip PP-OCRv5 inference & `RUNTIME_CELL` lock contention completely.
/// Returns `(nodes, engine_kind, ocr_cached)`.
pub fn recognize_window_text_nodes_cached(
    hwnd_u64: u64,
    rgba: &[u8],
    width: u32,
    height: u32,
    window_bounds: Rect,
) -> Result<(Vec<UiNode>, WindowsOcrEngineKind, bool), PlatformError> {
    if width == 0 || height == 0 || window_bounds.width <= 1.0 || window_bounds.height <= 1.0 {
        return Ok((Vec::new(), last_active_engine(), false));
    }

    let frame_hash = compute_frame_hash64(rgba, width, height);
    let bkey = bounds_cache_key(window_bounds);
    {
        let mut cache = window_ocr_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&hwnd_u64) {
            if entry.cached_at.elapsed() <= WINDOW_OCR_CACHE_TTL
                && entry.width == width
                && entry.height == height
                && entry.bounds_key == bkey
                && entry.frame_hash == frame_hash
            {
                let nodes = entry.nodes.clone();
                let kind = entry.engine_kind;
                record_active_engine(kind);
                return Ok((nodes, kind, true));
            }
            cache.remove(&hwnd_u64);
        }
    }

    let (nodes, engine_kind) =
        recognize_window_text_nodes_with_engine(rgba, width, height, window_bounds)?;

    // Only cache PP-OCRv5 results (never cache temporary WinRT cold-start fallback).
    if engine_kind != WindowsOcrEngineKind::WinRt {
        let mut cache = window_ocr_cache().lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= WINDOW_OCR_CACHE_MAX {
            cache.retain(|_, v| v.cached_at.elapsed() <= WINDOW_OCR_CACHE_TTL);
            if cache.len() >= WINDOW_OCR_CACHE_MAX {
                cache.clear();
            }
        }
        cache.insert(
            hwnd_u64,
            CachedWindowOcr {
                width,
                height,
                bounds_key: bkey,
                frame_hash,
                engine_kind,
                nodes: nodes.clone(),
                cached_at: Instant::now(),
            },
        );
    }

    Ok((nodes, engine_kind, false))
}
