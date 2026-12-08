//! Windows built-in `Windows.Media.Ocr` offline OCR fallback for custom-rendered / sparse UIA apps
//! (WeChat 4.x, DirectUI, Electron canvas, games), mirroring macOS `Vision.framework`.

use anycu_core::{Rect, UiNode};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};

use crate::PlatformError;
use crate::windows_logic::{deduplicate_ocr_lines, merge_ocr_word_rects};

fn create_ocr_engine() -> Result<OcrEngine, PlatformError> {
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(engine);
    }
    let langs = OcrEngine::AvailableRecognizerLanguages().map_err(|e| {
        PlatformError::Internal(format!("OcrEngine::AvailableRecognizerLanguages failed: {e}"))
    })?;
    let first = langs.GetAt(0).map_err(|_| {
        PlatformError::Internal("no Windows.Media.Ocr language packs installed on host".into())
    })?;
    OcrEngine::TryCreateFromLanguage(&first)
        .map_err(|e| PlatformError::Internal(format!("OcrEngine::TryCreateFromLanguage failed: {e}")))
}

/// Runs Windows `Windows.Media.Ocr` over an RGBA8 frame and emits clickable `OcrText` `UiNode`
/// elements mapped to top-left `window_bounds`.
pub fn recognize_window_text_nodes(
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
    let engine = create_ocr_engine()?;

    let writer = DataWriter::new()
        .map_err(|e| PlatformError::Internal(format!("DataWriter::new failed: {e}")))?;
    writer
        .WriteBytes(&rgba[..expected])
        .map_err(|e| PlatformError::Internal(format!("DataWriter::WriteBytes failed: {e}")))?;
    let ibuf = writer
        .DetachBuffer()
        .map_err(|e| PlatformError::Internal(format!("DataWriter::DetachBuffer failed: {e}")))?;

    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &ibuf,
        BitmapPixelFormat::Rgba8,
        width as i32,
        height as i32,
    )
    .map_err(|e| {
        PlatformError::Internal(format!("SoftwareBitmap::CreateCopyFromBuffer failed: {e}"))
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
