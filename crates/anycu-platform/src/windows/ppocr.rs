//! Windows `PP-OCRv5 Mobile` (ONNX) persistent inference runtime via `ort`
//! with DirectML hardware acceleration and automatic CPU fallback.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use anycu_core::{Rect, UiNode};
use ort::ep::{CPU, DirectML};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;

use crate::PlatformError;
use crate::ppocr_logic::{
    DEFAULT_DET_BOX_THRESH, DEFAULT_DET_MAX_SIDE, DEFAULT_DET_THRESH, DEFAULT_DET_UNCLIP_RATIO,
    DEFAULT_REC_MAX_WIDTH, decode_ctc_batch, map_det_box_to_window_rect, parse_ppocrv5_dict,
    postprocess_det_prob_map, preprocess_det_rgba, preprocess_rec_batch,
};
use crate::windows::ocr_models::{PpOcrAssetPaths, ensure_assets_downloaded_sync, verified_assets_if_ready};
use crate::windows_logic::deduplicate_ocr_lines;

const REC_BATCH_SIZE: usize = 8;
const REC_SCORE_THRESH: f32 = 0.50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WindowsOcrEngineKind {
    WinRt = 0,
    PpOcrV5Cpu = 1,
    PpOcrV5DirectMl = 2,
}

impl WindowsOcrEngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PpOcrV5DirectMl => "pp-ocrv5-dml",
            Self::PpOcrV5Cpu => "pp-ocrv5-cpu",
            Self::WinRt => "winrt",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            2 => Self::PpOcrV5DirectMl,
            1 => Self::PpOcrV5Cpu,
            _ => Self::WinRt,
        }
    }
}

static LAST_ACTIVE_ENGINE: AtomicU8 = AtomicU8::new(WindowsOcrEngineKind::WinRt as u8);
static RUNTIME_CELL: OnceLock<Mutex<Option<PpOcrRuntime>>> = OnceLock::new();

pub fn record_active_engine(kind: WindowsOcrEngineKind) {
    LAST_ACTIVE_ENGINE.store(kind as u8, Ordering::Release);
}

pub fn last_active_engine() -> WindowsOcrEngineKind {
    WindowsOcrEngineKind::from_u8(LAST_ACTIVE_ENGINE.load(Ordering::Acquire))
}

struct PpOcrRuntime {
    det_session: Session,
    rec_session: Session,
    dict: Vec<String>,
    engine_kind: WindowsOcrEngineKind,
}

fn runtime_cell() -> &'static Mutex<Option<PpOcrRuntime>> {
    RUNTIME_CELL.get_or_init(|| Mutex::new(None))
}

fn build_session_pair(
    assets: &PpOcrAssetPaths,
    use_directml: bool,
) -> Result<(Session, Session), PlatformError> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4);

    let build_one = |path: &std::path::Path| -> Result<Session, PlatformError> {
        let mut builder = Session::builder()
            .map_err(|e| PlatformError::Internal(format!("ort Session::builder failed: {e}")))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| PlatformError::Internal(format!("ort opt level failed: {e}")))?;

        builder = if use_directml {
            builder
                .with_memory_pattern(false)
                .map_err(|e| PlatformError::Internal(format!("ort memory_pattern failed: {e}")))?
                .with_parallel_execution(false)
                .map_err(|e| PlatformError::Internal(format!("ort parallel_exec failed: {e}")))?
                .with_execution_providers([DirectML::default().build().error_on_failure()])
                .map_err(|e| PlatformError::Internal(format!("ort DirectML EP failed: {e}")))?
        } else {
            builder
                .with_intra_threads(threads)
                .map_err(|e| PlatformError::Internal(format!("ort intra_threads failed: {e}")))?
                .with_execution_providers([CPU::default().build()])
                .map_err(|e| PlatformError::Internal(format!("ort CPU EP failed: {e}")))?
        };

        builder
            .commit_from_file(path)
            .map_err(|e| PlatformError::Internal(format!("ort load {}: {e}", path.display())))
    };

    let det = build_one(&assets.det_model)?;
    let rec = build_one(&assets.rec_model)?;
    Ok((det, rec))
}

fn init_runtime(assets: &PpOcrAssetPaths) -> Result<PpOcrRuntime, PlatformError> {
    let _committed = ort::init_from(&assets.ort_dll)
        .map_err(|e| PlatformError::Internal(format!("ort::init_from {} failed: {e}", assets.ort_dll.display())))?
        .with_name("anycu-ppocrv5")
        .commit();

    let dict_txt = std::fs::read_to_string(&assets.dict_file).map_err(|e| {
        PlatformError::Internal(format!("read dict {} failed: {e}", assets.dict_file.display()))
    })?;
    let dict = parse_ppocrv5_dict(&dict_txt);

    let (det_session, rec_session, engine_kind) = match build_session_pair(assets, true) {
        Ok((det, rec)) => (det, rec, WindowsOcrEngineKind::PpOcrV5DirectMl),
        Err(dml_err) => {
            tracing::warn!("DirectML EP unavailable ({dml_err}); falling back to ONNX Runtime CPU");
            let (det, rec) = build_session_pair(assets, false)?;
            (det, rec, WindowsOcrEngineKind::PpOcrV5Cpu)
        }
    };

    tracing::info!(
        "Initialized persistent PP-OCRv5 runtime (engine={}, dict_chars={})",
        engine_kind.as_str(),
        dict.len()
    );
    Ok(PpOcrRuntime {
        det_session,
        rec_session,
        dict,
        engine_kind,
    })
}

impl PpOcrRuntime {
    fn recognize_rgba(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        window_bounds: Rect,
    ) -> Result<Vec<UiNode>, PlatformError> {
        let Some(det_in) = preprocess_det_rgba(rgba, width, height, DEFAULT_DET_MAX_SIDE) else {
            return Ok(Vec::new());
        };

        let det_shape = [1usize, 3, det_in.pad_h as usize, det_in.pad_w as usize];
        let det_tensor = Tensor::from_array((det_shape, det_in.tensor.clone()))
            .map_err(|e| PlatformError::Internal(format!("det Tensor::from_array failed: {e}")))?;
        let det_outputs = self
            .det_session
            .run(ort::inputs![det_tensor])
            .map_err(|e| PlatformError::Internal(format!("det session.run failed: {e}")))?;
        let (out_shape, prob_slice) = det_outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| PlatformError::Internal(format!("det extract tensor failed: {e}")))?;

        let dims: &[i64] = out_shape;
        if dims.len() < 4 {
            return Err(PlatformError::Internal(format!(
                "unexpected PP-OCRv5 det output shape: {dims:?}"
            )));
        }
        let map_h = usize::try_from(dims[dims.len() - 2]).unwrap_or(0);
        let map_w = usize::try_from(dims[dims.len() - 1]).unwrap_or(0);

        let mut boxes = postprocess_det_prob_map(
            prob_slice,
            map_w,
            map_h,
            &det_in,
            DEFAULT_DET_THRESH,
            DEFAULT_DET_BOX_THRESH,
            DEFAULT_DET_UNCLIP_RATIO,
        );
        drop(det_outputs);

        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        // Group crops of similar aspect ratios together to minimize right-side batch padding.
        boxes.sort_by(|a, b| {
            let ar_a = f64::from(a.width) / f64::from(a.height.max(1));
            let ar_b = f64::from(b.width) / f64::from(b.height.max(1));
            ar_a.total_cmp(&ar_b)
        });

        let mut raw_lines = Vec::with_capacity(boxes.len());
        for chunk in boxes.chunks(REC_BATCH_SIZE) {
            let Some(rec_in) = preprocess_rec_batch(rgba, width, height, chunk, DEFAULT_REC_MAX_WIDTH)
            else {
                continue;
            };
            let rec_shape = [rec_in.batch, 3, rec_in.height, rec_in.width];
            let rec_tensor = Tensor::from_array((rec_shape, rec_in.tensor))
                .map_err(|e| PlatformError::Internal(format!("rec Tensor::from_array failed: {e}")))?;
            let rec_outputs = self
                .rec_session
                .run(ort::inputs![rec_tensor])
                .map_err(|e| PlatformError::Internal(format!("rec session.run failed: {e}")))?;
            let (rec_out_shape, logits) = rec_outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| PlatformError::Internal(format!("rec extract tensor failed: {e}")))?;

            let rdims: &[i64] = rec_out_shape;
            if rdims.len() != 3 {
                return Err(PlatformError::Internal(format!(
                    "unexpected PP-OCRv5 rec output shape: {rdims:?}"
                )));
            }
            let out_b = usize::try_from(rdims[0]).unwrap_or(0);
            let seq_len = usize::try_from(rdims[1]).unwrap_or(0);
            let num_classes = usize::try_from(rdims[2]).unwrap_or(0);

            let decoded = decode_ctc_batch(logits, out_b, seq_len, num_classes, &self.dict);
            for (det_box, (text, score)) in chunk.iter().zip(decoded.into_iter()) {
                if text.is_empty() || score < REC_SCORE_THRESH {
                    continue;
                }
                let rect = map_det_box_to_window_rect(det_box, width, height, window_bounds);
                raw_lines.push((text, rect));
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
}

/// Attempts recognition using cached PP-OCRv5 models & persistent ORT runtime.
/// Returns `None` if local assets are not yet downloaded/verified (caller should fall back to WinRT).
pub fn try_recognize_with_ppocr(
    rgba: &[u8],
    width: u32,
    height: u32,
    window_bounds: Rect,
) -> Option<Result<(Vec<UiNode>, WindowsOcrEngineKind), PlatformError>> {
    let assets = verified_assets_if_ready()?;
    let mut guard = runtime_cell().lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        match init_runtime(assets) {
            Ok(rt) => *guard = Some(rt),
            Err(e) => return Some(Err(e)),
        }
    }
    let rt = guard.as_mut()?;
    let kind = rt.engine_kind;
    match rt.recognize_rgba(rgba, width, height, window_bounds) {
        Ok(nodes) => {
            record_active_engine(kind);
            Some(Ok((nodes, kind)))
        }
        Err(e) => Some(Err(e)),
    }
}

/// Downloads/verifies models synchronously and warms up the persistent `PP-OCRv5` runtime
/// (`anycu init-ocr` / `anycu bench-ocr`).
pub fn warm_up_ppocr_sync() -> Result<(WindowsOcrEngineKind, PpOcrAssetPaths), PlatformError> {
    let assets = ensure_assets_downloaded_sync()?;
    let mut guard = runtime_cell().lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let rt = init_runtime(&assets)?;
        *guard = Some(rt);
    }
    let kind = guard
        .as_ref()
        .map(|rt| rt.engine_kind)
        .unwrap_or(WindowsOcrEngineKind::WinRt);
    record_active_engine(kind);
    Ok((kind, assets))
}
