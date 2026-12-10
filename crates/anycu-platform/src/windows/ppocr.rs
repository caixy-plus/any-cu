//! Windows `PP-OCRv5 Mobile` (ONNX) persistent inference runtime via `ort`
//! with DirectML hardware acceleration and automatic CPU fallback.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use anycu_core::{Rect, UiNode};
use ort::ep::directml::PerformancePreference;
use ort::ep::{CPU, DirectML};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;

use crate::PlatformError;
use crate::ppocr_logic::{
    DEFAULT_DET_BOX_THRESH, DEFAULT_DET_MAX_SIDE, DEFAULT_DET_THRESH, DEFAULT_DET_UNCLIP_RATIO,
    DEFAULT_REC_MAX_WIDTH, DetBox, compute_det_box_hash64, decode_ctc_batch_probs,
    map_det_box_to_window_rect, parse_ppocrv5_dict, postprocess_det_prob_map, preprocess_det_rgba,
    preprocess_rec_batch, preprocess_rec_batch_fixed, rec_target_width,
};
use crate::windows::ocr_models::{PpOcrAssetPaths, ensure_assets_downloaded_sync, verified_assets_if_ready};
use crate::windows_logic::deduplicate_ocr_lines;

const CPU_REC_BATCH_SIZE: usize = 16;
const DML_NARROW_BATCH: usize = 16;
const DML_NARROW_WIDTH: usize = 320;
const DML_WIDE_BATCH: usize = 8;
const DML_WIDE_WIDTH: usize = 768;
const REC_SCORE_THRESH: f32 = 0.50;
const BOX_REC_CACHE_MAX_ENTRIES: usize = 1024;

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
static ORT_INIT_ONCE: OnceLock<Result<(), String>> = OnceLock::new();

pub fn record_active_engine(kind: WindowsOcrEngineKind) {
    LAST_ACTIVE_ENGINE.store(kind as u8, Ordering::Release);
}

pub fn last_active_engine() -> WindowsOcrEngineKind {
    WindowsOcrEngineKind::from_u8(LAST_ACTIVE_ENGINE.load(Ordering::Acquire))
}

enum RecSessions {
    DirectMlBuckets { narrow: Session, wide: Session },
    CpuDynamic(Session),
}

struct PpOcrRuntime {
    det_session: Session,
    rec_sessions: RecSessions,
    dict: Vec<String>,
    engine_kind: WindowsOcrEngineKind,
    box_rec_cache: HashMap<u64, (String, f32)>,
}

fn runtime_cell() -> &'static Mutex<Option<PpOcrRuntime>> {
    RUNTIME_CELL.get_or_init(|| Mutex::new(None))
}

fn ensure_ort_initialized(ort_dll: &std::path::Path) -> Result<(), PlatformError> {
    let res = ORT_INIT_ONCE.get_or_init(|| {
        ort::init_from(ort_dll)
            .map(|b| {
                let _ = b.with_name("anycu-ppocrv5").commit();
            })
            .map_err(|e| format!("ort::init_from {} failed: {e}", ort_dll.display()))
    });
    res.as_ref()
        .map(|_| ())
        .map_err(|msg| PlatformError::Internal(msg.clone()))
}

fn build_session(
    path: &std::path::Path,
    use_directml: bool,
    dim_overrides: &[(&str, i64)],
) -> Result<Session, PlatformError> {
    let threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(4, 8))
        .unwrap_or(4);

    let mut builder = Session::builder()
        .map_err(|e| PlatformError::Internal(format!("ort Session::builder failed: {e}")))?
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(|e| PlatformError::Internal(format!("ort opt level failed: {e}")))?;

    for (name, size) in dim_overrides {
        builder = builder
            .with_dimension_override(name, *size)
            .map_err(|e| PlatformError::Internal(format!("ort dim override {name}={size} failed: {e}")))?;
    }

    builder = if use_directml {
        builder
            .with_memory_pattern(false)
            .map_err(|e| PlatformError::Internal(format!("ort memory_pattern failed: {e}")))?
            .with_parallel_execution(false)
            .map_err(|e| PlatformError::Internal(format!("ort parallel_exec failed: {e}")))?
            .with_execution_providers([DirectML::default()
                .with_performance_preference(PerformancePreference::HighPerformance)
                .build()
                .error_on_failure()])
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
}

fn init_runtime_for_mode(
    assets: &PpOcrAssetPaths,
    use_directml: bool,
) -> Result<PpOcrRuntime, PlatformError> {
    ensure_ort_initialized(&assets.ort_dll)?;

    let dict_txt = std::fs::read_to_string(&assets.dict_file).map_err(|e| {
        PlatformError::Internal(format!("read dict {} failed: {e}", assets.dict_file.display()))
    })?;
    let dict = parse_ppocrv5_dict(&dict_txt);

    let det_session = build_session(&assets.det_model, use_directml, &[])?;
    let rec_sessions = if use_directml {
        RecSessions::DirectMlBuckets {
            narrow: build_session(
                &assets.rec_model,
                true,
                &[
                    ("DynamicDimension.0", DML_NARROW_BATCH as i64),
                    ("DynamicDimension.1", DML_NARROW_WIDTH as i64),
                ],
            )?,
            wide: build_session(
                &assets.rec_model,
                true,
                &[
                    ("DynamicDimension.0", DML_WIDE_BATCH as i64),
                    ("DynamicDimension.1", DML_WIDE_WIDTH as i64),
                ],
            )?,
        }
    } else {
        RecSessions::CpuDynamic(build_session(&assets.rec_model, false, &[])?)
    };
    let engine_kind = if use_directml {
        WindowsOcrEngineKind::PpOcrV5DirectMl
    } else {
        WindowsOcrEngineKind::PpOcrV5Cpu
    };

    tracing::info!(
        "Initialized PP-OCRv5 runtime (engine={}, dict_chars={})",
        engine_kind.as_str(),
        dict.len()
    );
    Ok(PpOcrRuntime {
        det_session,
        rec_sessions,
        dict,
        engine_kind,
        box_rec_cache: HashMap::with_capacity(256),
    })
}

fn init_runtime(assets: &PpOcrAssetPaths) -> Result<PpOcrRuntime, PlatformError> {
    match init_runtime_for_mode(assets, true) {
        Ok(rt) => Ok(rt),
        Err(dml_err) => {
            tracing::warn!("DirectML EP unavailable ({dml_err}); falling back to ONNX Runtime CPU");
            init_runtime_for_mode(assets, false)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PpOcrStageTimings {
    pub det_pre_ms: u128,
    pub det_ort_ms: u128,
    pub det_post_ms: u128,
    pub rec_pre_ms: u128,
    pub rec_ort_ms: u128,
    pub rec_ctc_ms: u128,
    pub box_count: usize,
    pub rec_batches: usize,
    pub max_rec_w: usize,
    pub max_seq_len: usize,
    pub num_classes: usize,
}

impl PpOcrRuntime {
    fn recognize_rgba(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        window_bounds: Rect,
        use_box_cache: bool,
    ) -> Result<Vec<UiNode>, PlatformError> {
        self.recognize_rgba_with_timings(rgba, width, height, window_bounds, use_box_cache)
            .map(|(nodes, _)| nodes)
    }

    fn recognize_rgba_with_timings(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        window_bounds: Rect,
        use_box_cache: bool,
    ) -> Result<(Vec<UiNode>, PpOcrStageTimings), PlatformError> {
        let mut timings = PpOcrStageTimings::default();

        let t_det_pre = std::time::Instant::now();
        let Some(mut det_in) = preprocess_det_rgba(rgba, width, height, DEFAULT_DET_MAX_SIDE) else {
            return Ok((Vec::new(), timings));
        };
        timings.det_pre_ms = t_det_pre.elapsed().as_millis();

        let t_det_ort = std::time::Instant::now();
        let det_shape = [1usize, 3, det_in.pad_h as usize, det_in.pad_w as usize];
        let det_tensor_data = std::mem::take(&mut det_in.tensor);
        let det_tensor = Tensor::from_array((det_shape, det_tensor_data))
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
        timings.det_ort_ms = t_det_ort.elapsed().as_millis();

        let t_det_post = std::time::Instant::now();
        let boxes = postprocess_det_prob_map(
            prob_slice,
            map_w,
            map_h,
            &det_in,
            DEFAULT_DET_THRESH,
            DEFAULT_DET_BOX_THRESH,
            DEFAULT_DET_UNCLIP_RATIO,
        );
        drop(det_outputs);
        timings.det_post_ms = t_det_post.elapsed().as_millis();
        timings.box_count = boxes.len();

        if boxes.is_empty() {
            return Ok((Vec::new(), timings));
        }

        let mut raw_lines = Vec::with_capacity(boxes.len());
        let mut pending_boxes: Vec<(DetBox, u64)> = Vec::with_capacity(boxes.len());
        if use_box_cache {
            for &b in &boxes {
                let bh = compute_det_box_hash64(rgba, width, height, &b);
                if let Some((text, score)) = self.box_rec_cache.get(&bh) {
                    if !text.is_empty() && *score >= REC_SCORE_THRESH {
                        let rect = map_det_box_to_window_rect(&b, width, height, window_bounds);
                        raw_lines.push((text.clone(), rect));
                    }
                } else {
                    pending_boxes.push((b, bh));
                }
            }
        } else {
            for &b in &boxes {
                pending_boxes.push((b, 0));
            }
        }

        let dict = &self.dict;
        let box_cache = &mut self.box_rec_cache;
        let run_rec_batch = |session: &mut Session,
                             chunk: &[(DetBox, u64)],
                             rec_in: crate::ppocr_logic::RecBatchInput,
                             timings: &mut PpOcrStageTimings,
                             raw_lines: &mut Vec<(String, Rect)>,
                             box_cache: &mut HashMap<u64, (String, f32)>|
         -> Result<(), PlatformError> {
            timings.rec_batches += 1;
            timings.max_rec_w = timings.max_rec_w.max(rec_in.width);

            let t_rec_ort = std::time::Instant::now();
            let rec_shape = [rec_in.batch, 3, rec_in.height, rec_in.width];
            let rec_tensor = Tensor::from_array((rec_shape, rec_in.tensor))
                .map_err(|e| PlatformError::Internal(format!("rec Tensor::from_array failed: {e}")))?;
            let rec_outputs = session
                .run(ort::inputs![rec_tensor])
                .map_err(|e| PlatformError::Internal(format!("rec session.run failed: {e}")))?;
            let (rec_out_shape, probs) = rec_outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| PlatformError::Internal(format!("rec extract tensor failed: {e}")))?;

            let rdims: &[i64] = rec_out_shape;
            if rdims.len() != 3 {
                return Err(PlatformError::Internal(format!(
                    "unexpected PP-OCRv5 rec output shape: {rdims:?}"
                )));
            }
            let out_b = usize::try_from(rdims[0]).unwrap_or(0).min(chunk.len());
            let seq_len = usize::try_from(rdims[1]).unwrap_or(0);
            let num_classes = usize::try_from(rdims[2]).unwrap_or(0);
            timings.rec_ort_ms += t_rec_ort.elapsed().as_millis();
            timings.max_seq_len = timings.max_seq_len.max(seq_len);
            timings.num_classes = timings.num_classes.max(num_classes);

            let t_ctc = std::time::Instant::now();
            let decoded = decode_ctc_batch_probs(probs, out_b, seq_len, num_classes, dict);
            for ((det_box, bh), (text, score)) in chunk.iter().zip(decoded) {
                if use_box_cache {
                    if box_cache.len() >= BOX_REC_CACHE_MAX_ENTRIES {
                        box_cache.clear();
                    }
                    box_cache.insert(*bh, (text.clone(), score));
                }
                if text.is_empty() || score < REC_SCORE_THRESH {
                    continue;
                }
                let rect = map_det_box_to_window_rect(det_box, width, height, window_bounds);
                raw_lines.push((text, rect));
            }
            timings.rec_ctc_ms += t_ctc.elapsed().as_millis();
            Ok(())
        };

        if !pending_boxes.is_empty() {
            match &mut self.rec_sessions {
                RecSessions::DirectMlBuckets { narrow, wide } => {
                    let mut narrow_boxes = Vec::new();
                    let mut wide_boxes = Vec::new();
                    for &(b, bh) in &pending_boxes {
                        if rec_target_width(&b, DML_WIDE_WIDTH as u32) <= DML_NARROW_WIDTH as u32 {
                            narrow_boxes.push((b, bh));
                        } else {
                            wide_boxes.push((b, bh));
                        }
                    }
                    for chunk in narrow_boxes.chunks(DML_NARROW_BATCH) {
                        let t_rec_pre = std::time::Instant::now();
                        let det_chunk: Vec<DetBox> = chunk.iter().map(|(b, _)| *b).collect();
                        let Some(rec_in) = preprocess_rec_batch_fixed(
                            rgba,
                            width,
                            height,
                            &det_chunk,
                            DML_NARROW_BATCH,
                            DML_NARROW_WIDTH,
                        ) else {
                            continue;
                        };
                        timings.rec_pre_ms += t_rec_pre.elapsed().as_millis();
                        run_rec_batch(narrow, chunk, rec_in, &mut timings, &mut raw_lines, box_cache)?;
                    }
                    for chunk in wide_boxes.chunks(DML_WIDE_BATCH) {
                        let t_rec_pre = std::time::Instant::now();
                        let det_chunk: Vec<DetBox> = chunk.iter().map(|(b, _)| *b).collect();
                        let Some(rec_in) = preprocess_rec_batch_fixed(
                            rgba,
                            width,
                            height,
                            &det_chunk,
                            DML_WIDE_BATCH,
                            DML_WIDE_WIDTH,
                        ) else {
                            continue;
                        };
                        timings.rec_pre_ms += t_rec_pre.elapsed().as_millis();
                        run_rec_batch(wide, chunk, rec_in, &mut timings, &mut raw_lines, box_cache)?;
                    }
                }
                RecSessions::CpuDynamic(session) => {
                    // Group crops of similar aspect ratios together to minimize right-side batch padding.
                    pending_boxes.sort_by(|(a, _), (b, _)| {
                        let ar_a = f64::from(a.width) / f64::from(a.height.max(1));
                        let ar_b = f64::from(b.width) / f64::from(b.height.max(1));
                        ar_a.total_cmp(&ar_b)
                    });
                    for chunk in pending_boxes.chunks(CPU_REC_BATCH_SIZE) {
                        let t_rec_pre = std::time::Instant::now();
                        let det_chunk: Vec<DetBox> = chunk.iter().map(|(b, _)| *b).collect();
                        let Some(rec_in) = preprocess_rec_batch(
                            rgba,
                            width,
                            height,
                            &det_chunk,
                            DEFAULT_REC_MAX_WIDTH,
                        ) else {
                            continue;
                        };
                        timings.rec_pre_ms += t_rec_pre.elapsed().as_millis();
                        run_rec_batch(session, chunk, rec_in, &mut timings, &mut raw_lines, box_cache)?;
                    }
                }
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

        Ok((nodes, timings))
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
    match rt.recognize_rgba(rgba, width, height, window_bounds, true) {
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

#[derive(Debug, Clone)]
pub struct PpOcrBenchmarkReport {
    pub engine_kind: WindowsOcrEngineKind,
    pub runs: Vec<(u128, PpOcrStageTimings)>,
    pub nodes: Vec<UiNode>,
}

/// Benchmarks `PP-OCRv5` explicitly with either DirectML (`use_directml = true`) or CPU (`false`),
/// returning per-run `(total_ms, stage_timings)` and the last recognized `UiNode` list.
pub fn benchmark_ppocr_mode(
    rgba: &[u8],
    width: u32,
    height: u32,
    window_bounds: Rect,
    use_directml: bool,
    runs: usize,
) -> Result<PpOcrBenchmarkReport, PlatformError> {
    let assets = ensure_assets_downloaded_sync()?;
    let iters = runs.max(1);
    let run_on = |rt: &mut PpOcrRuntime| -> Result<PpOcrBenchmarkReport, PlatformError> {
        let kind = rt.engine_kind;
        let mut results = Vec::with_capacity(iters);
        let mut last_nodes = Vec::new();
        for _ in 0..iters {
            let t0 = std::time::Instant::now();
            let (nodes, timings) =
                rt.recognize_rgba_with_timings(rgba, width, height, window_bounds, false)?;
            results.push((t0.elapsed().as_millis(), timings));
            last_nodes = nodes;
        }
        Ok(PpOcrBenchmarkReport {
            engine_kind: kind,
            runs: results,
            nodes: last_nodes,
        })
    };

    if use_directml {
        let mut guard = runtime_cell().lock().unwrap_or_else(|e| e.into_inner());
        let needs_dml = guard
            .as_ref()
            .is_none_or(|rt| rt.engine_kind != WindowsOcrEngineKind::PpOcrV5DirectMl);
        if needs_dml {
            *guard = Some(init_runtime_for_mode(&assets, true)?);
        }
        let rt = guard
            .as_mut()
            .ok_or_else(|| PlatformError::Internal("DirectML runtime unavailable".into()))?;
        run_on(rt)
    } else {
        let mut rt = init_runtime_for_mode(&assets, false)?;
        run_on(&mut rt)
    }
}
