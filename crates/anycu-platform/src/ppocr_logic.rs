//! Pure cross-platform PP-OCRv5 Mobile pre/post-processing pipeline
//! (aspect-preserving resize + mod-32 padding, DBNet horizontal text-box extraction,
//! dynamic-width height-48 batched crop preprocessing, and CTC greedy decoding).
//! Zero runtime/FFI dependencies so every stage is unit-tested on all operating systems.

use anycu_core::Rect;

pub const DEFAULT_DET_MAX_SIDE: u32 = 960;
pub const REC_TARGET_HEIGHT: u32 = 48;
pub const DEFAULT_REC_MAX_WIDTH: u32 = 960;
pub const DEFAULT_DET_THRESH: f32 = 0.30;
pub const DEFAULT_DET_BOX_THRESH: f32 = 0.55;
pub const DEFAULT_DET_UNCLIP_RATIO: f32 = 1.5;

const DET_MEAN_BGR: [f32; 3] = [0.485, 0.456, 0.406];
const DET_STD_BGR: [f32; 3] = [0.229, 0.224, 0.225];

#[derive(Debug, Clone)]
pub struct DetInput {
    /// NCHW float32 tensor in BGR order, `[1, 3, pad_h, pad_w]`.
    pub tensor: Vec<f32>,
    pub orig_w: u32,
    pub orig_h: u32,
    pub resized_w: u32,
    pub resized_h: u32,
    pub pad_w: u32,
    pub pad_h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetBox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub score: f32,
}

#[derive(Debug, Clone)]
pub struct RecBatchInput {
    /// NCHW float32 tensor in BGR order, `[batch, 3, 48, width]`.
    pub tensor: Vec<f32>,
    pub batch: usize,
    pub height: usize,
    pub width: usize,
}

/// Resizes an RGBA frame preserving aspect ratio (limiting longest edge to `max_side_len`),
/// zero-pads bottom-right to multiples of 32, and emits BGR NCHW ImageNet-normalized tensor.
pub fn preprocess_det_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    max_side_len: u32,
) -> Option<DetInput> {
    if width == 0 || height == 0 || max_side_len < 32 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if rgba.len() < expected {
        return None;
    }

    let max_dim = width.max(height);
    let scale = if max_dim > max_side_len {
        f64::from(max_side_len) / f64::from(max_dim)
    } else {
        1.0
    };

    let resized_w = ((f64::from(width) * scale).round() as u32).max(1);
    let resized_h = ((f64::from(height) * scale).round() as u32).max(1);
    let pad_w = resized_w.div_ceil(32).max(1) * 32;
    let pad_h = resized_h.div_ceil(32).max(1) * 32;

    let plane = (pad_w as usize) * (pad_h as usize);
    let mut tensor = vec![0.0f32; 3 * plane];
    let (ch_b, rest) = tensor.split_at_mut(plane);
    let (ch_g, ch_r) = rest.split_at_mut(plane);

    let rw = resized_w as usize;
    let rh = resized_h as usize;
    let pw = pad_w as usize;
    let scale_b = 1.0 / (255.0 * DET_STD_BGR[0]);
    let bias_b = -DET_MEAN_BGR[0] / DET_STD_BGR[0];
    let scale_g = 1.0 / (255.0 * DET_STD_BGR[1]);
    let bias_g = -DET_MEAN_BGR[1] / DET_STD_BGR[1];
    let scale_r = 1.0 / (255.0 * DET_STD_BGR[2]);
    let bias_r = -DET_MEAN_BGR[2] / DET_STD_BGR[2];

    if resized_w == width && resized_h == height {
        let src_slice = &rgba[..expected];
        for y in 0..rh {
            let row_src = &src_slice[y * rw * 4..(y + 1) * rw * 4];
            let dst_row = y * pw;
            for (x, px) in row_src.as_chunks::<4>().0.iter().enumerate() {
                let idx = dst_row + x;
                ch_b[idx] = f32::from(px[2]) * scale_b + bias_b;
                ch_g[idx] = f32::from(px[1]) * scale_g + bias_g;
                ch_r[idx] = f32::from(px[0]) * scale_r + bias_r;
            }
        }
    } else {
        let src_w = width as usize;
        let src_h = height as usize;
        let sx_ratio = (src_w as f32) / (rw as f32);
        let sy_ratio = (src_h as f32) / (rh as f32);

        // Precompute horizontal sampling indices and weights once for all rows.
        let mut x0s = Vec::with_capacity(rw);
        let mut x1s = Vec::with_capacity(rw);
        let mut xws = Vec::with_capacity(rw);
        for x in 0..rw {
            let gx = ((x as f32 + 0.5) * sx_ratio - 0.5).clamp(0.0, (src_w - 1) as f32);
            let x0 = gx.floor() as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            x0s.push(x0 * 4);
            x1s.push(x1 * 4);
            xws.push(gx - (x0 as f32));
        }

        let src_stride = src_w * 4;
        for y in 0..rh {
            let gy = ((y as f32 + 0.5) * sy_ratio - 0.5).clamp(0.0, (src_h - 1) as f32);
            let y0 = gy.floor() as usize;
            let y1 = (y0 + 1).min(src_h - 1);
            let wy = gy - (y0 as f32);
            let row0 = &rgba[y0 * src_stride..(y0 + 1) * src_stride];
            let row1 = &rgba[y1 * src_stride..(y1 + 1) * src_stride];
            let dst_row = y * pw;
            let wy0 = 1.0 - wy;

            for x in 0..rw {
                let o0 = x0s[x];
                let o1 = x1s[x];
                let wx = xws[x];
                let wx0 = 1.0 - wx;
                let w00 = wy0 * wx0;
                let w01 = wy0 * wx;
                let w10 = wy * wx0;
                let w11 = wy * wx;

                let r = f32::from(row0[o0]) * w00
                    + f32::from(row0[o1]) * w01
                    + f32::from(row1[o0]) * w10
                    + f32::from(row1[o1]) * w11;
                let g = f32::from(row0[o0 + 1]) * w00
                    + f32::from(row0[o1 + 1]) * w01
                    + f32::from(row1[o0 + 1]) * w10
                    + f32::from(row1[o1 + 1]) * w11;
                let b = f32::from(row0[o0 + 2]) * w00
                    + f32::from(row0[o1 + 2]) * w01
                    + f32::from(row1[o0 + 2]) * w10
                    + f32::from(row1[o1 + 2]) * w11;

                let idx = dst_row + x;
                ch_b[idx] = b * scale_b + bias_b;
                ch_g[idx] = g * scale_g + bias_g;
                ch_r[idx] = r * scale_r + bias_r;
            }
        }
    }

    Some(DetInput {
        tensor,
        orig_w: width,
        orig_h: height,
        resized_w,
        resized_h,
        pad_w,
        pad_h,
    })
}

/// Extracts horizontal desktop-UI text bounding boxes from a DBNet probability map,
/// ignoring bottom/right padding, applying mean-score filtering + DB unclip expansion,
/// and rescaling cleanly back to `[0..orig_w, 0..orig_h]`.
pub fn postprocess_det_prob_map(
    prob: &[f32],
    map_w: usize,
    map_h: usize,
    input: &DetInput,
    thresh: f32,
    box_thresh: f32,
    unclip_ratio: f32,
) -> Vec<DetBox> {
    if map_w == 0 || map_h == 0 || prob.len() < map_w.saturating_mul(map_h) {
        return Vec::new();
    }
    let valid_w = (input.resized_w as usize).min(map_w);
    let valid_h = (input.resized_h as usize).min(map_h);
    if valid_w < 3 || valid_h < 3 {
        return Vec::new();
    }

    let mut visited = vec![false; valid_w * valid_h];
    let mut queue: Vec<(usize, usize)> = Vec::new();
    let mut boxes = Vec::new();

    for sy in 0..valid_h {
        for sx in 0..valid_w {
            let vidx = sy * valid_w + sx;
            if visited[vidx] || prob[sy * map_w + sx] < thresh {
                continue;
            }
            visited[vidx] = true;
            queue.clear();
            queue.push((sx, sy));

            let mut head = 0usize;
            let mut min_x = sx;
            let mut min_y = sy;
            let mut max_x = sx;
            let mut max_y = sy;
            let mut count = 0usize;

            while head < queue.len() {
                let (cx, cy) = queue[head];
                head += 1;
                count += 1;
                min_x = min_x.min(cx);
                min_y = min_y.min(cy);
                max_x = max_x.max(cx);
                max_y = max_y.max(cy);

                if cx > 0 {
                    let ni = cy * valid_w + (cx - 1);
                    if !visited[ni] && prob[cy * map_w + (cx - 1)] >= thresh {
                        visited[ni] = true;
                        queue.push((cx - 1, cy));
                    }
                }
                if cx + 1 < valid_w {
                    let ni = cy * valid_w + (cx + 1);
                    if !visited[ni] && prob[cy * map_w + (cx + 1)] >= thresh {
                        visited[ni] = true;
                        queue.push((cx + 1, cy));
                    }
                }
                if cy > 0 {
                    let ni = (cy - 1) * valid_w + cx;
                    if !visited[ni] && prob[(cy - 1) * map_w + cx] >= thresh {
                        visited[ni] = true;
                        queue.push((cx, cy - 1));
                    }
                }
                if cy + 1 < valid_h {
                    let ni = (cy + 1) * valid_w + cx;
                    if !visited[ni] && prob[(cy + 1) * map_w + cx] >= thresh {
                        visited[ni] = true;
                        queue.push((cx, cy + 1));
                    }
                }
            }

            let bw = max_x - min_x + 1;
            let bh = max_y - min_y + 1;
            if count < 4 || bw < 3 || bh < 3 {
                continue;
            }

            // Compute fast mean probability inside the candidate rectangle (standard DBFast score).
            let mut sum = 0.0f64;
            for py in min_y..=max_y {
                let row = &prob[py * map_w..py * map_w + valid_w];
                for &p in &row[min_x..=max_x] {
                    sum += f64::from(p);
                }
            }
            let mean_score = (sum / ((bw * bh) as f64)) as f32;
            if mean_score < box_thresh {
                continue;
            }

            // Axis-aligned DBNet unclip expansion: dist = area * unclip_ratio / perimeter.
            let area = (bw * bh) as f64;
            let perimeter = 2.0 * ((bw + bh) as f64);
            let expand = if perimeter > 0.0 {
                (area * f64::from(unclip_ratio)) / perimeter
            } else {
                0.0
            };

            let ux0 = ((min_x as f64) - expand).max(0.0);
            let uy0 = ((min_y as f64) - expand).max(0.0);
            let ux1 = (((max_x + 1) as f64) + expand).min(valid_w as f64);
            let uy1 = (((max_y + 1) as f64) + expand).min(valid_h as f64);

            // Map from detection map space back to original RGBA pixel space.
            let scale_x = f64::from(input.orig_w) / f64::from(valid_w as u32);
            let scale_y = f64::from(input.orig_h) / f64::from(valid_h as u32);

            let ox0 = (ux0 * scale_x).floor().clamp(0.0, f64::from(input.orig_w)) as u32;
            let oy0 = (uy0 * scale_y).floor().clamp(0.0, f64::from(input.orig_h)) as u32;
            let ox1 = (ux1 * scale_x).ceil().clamp(0.0, f64::from(input.orig_w)) as u32;
            let oy1 = (uy1 * scale_y).ceil().clamp(0.0, f64::from(input.orig_h)) as u32;

            let ow = ox1.saturating_sub(ox0);
            let oh = oy1.saturating_sub(oy0);
            if ow >= 4 && oh >= 4 {
                boxes.push(DetBox {
                    x: ox0,
                    y: oy0,
                    width: ow,
                    height: oh,
                    score: mean_score,
                });
            }
        }
    }

    boxes.sort_by(|a, b| {
        let row_a = (f64::from(a.y) / 12.0).round() as i64;
        let row_b = (f64::from(b.y) / 12.0).round() as i64;
        row_a.cmp(&row_b).then_with(|| a.x.cmp(&b.x))
    });
    boxes
}

/// Computes the aspect-preserved recognition width at `REC_TARGET_HEIGHT` (48px), clamped to `[8, max_rec_w]`.
pub fn rec_target_width(b: &DetBox, max_rec_w: u32) -> u32 {
    ((f64::from(b.width.max(1)) / f64::from(b.height.max(1))) * f64::from(REC_TARGET_HEIGHT))
        .round()
        .clamp(8.0, f64::from(max_rec_w)) as u32
}

/// Samples a single text box directly from an RGBA8 frame using bilinear interpolation into a
/// `[3, 48, stride_w]` NCHW BGR slice normalized to `[-1.0, 1.0]`.
fn fill_rec_sample_bilinear(
    rgba: &[u8],
    img_w: u32,
    img_h: u32,
    b: &DetBox,
    draw_w: u32,
    stride_w: usize,
    sample: &mut [f32],
) {
    let cx = b.x.min(img_w.saturating_sub(1)) as usize;
    let cy = b.y.min(img_h.saturating_sub(1)) as usize;
    let cw = b.width.clamp(1, img_w - cx as u32) as usize;
    let ch = b.height.clamp(1, img_h - cy as u32) as usize;

    let dw = (draw_w as usize).clamp(1, stride_w);
    let rh_us = REC_TARGET_HEIGHT as usize;
    let plane = rh_us * stride_w;
    let (ch_b, rest) = sample.split_at_mut(plane);
    let (ch_g, ch_r) = rest.split_at_mut(plane);

    let img_stride = (img_w as usize) * 4;
    let sx_ratio = (cw as f32) / (dw as f32);
    let sy_ratio = (ch as f32) / (rh_us as f32);
    let max_cx = cx + cw - 1;
    let max_cy = cy + ch - 1;

    let mut x0s = [0usize; 1024];
    let mut x1s = [0usize; 1024];
    let mut xws = [0.0f32; 1024];
    let mut x0_dyn = Vec::new();
    let mut x1_dyn = Vec::new();
    let mut xw_dyn = Vec::new();

    let (rx0, rx1, rxw) = if dw <= x0s.len() {
        (&mut x0s[..dw], &mut x1s[..dw], &mut xws[..dw])
    } else {
        x0_dyn.resize(dw, 0);
        x1_dyn.resize(dw, 0);
        xw_dyn.resize(dw, 0.0);
        (&mut x0_dyn[..], &mut x1_dyn[..], &mut xw_dyn[..])
    };

    for x in 0..dw {
        let gx = (cx as f32 + (x as f32 + 0.5) * sx_ratio - 0.5).clamp(cx as f32, max_cx as f32);
        let x0 = gx.floor() as usize;
        let x1 = (x0 + 1).min(max_cx);
        rx0[x] = x0 * 4;
        rx1[x] = x1 * 4;
        rxw[x] = gx - (x0 as f32);
    }

    let inv_norm = 1.0f32 / 127.5f32;
    for y in 0..rh_us {
        let gy = (cy as f32 + (y as f32 + 0.5) * sy_ratio - 0.5).clamp(cy as f32, max_cy as f32);
        let y0 = gy.floor() as usize;
        let y1 = (y0 + 1).min(max_cy);
        let wy = gy - (y0 as f32);
        let wy0 = 1.0 - wy;
        let row0 = &rgba[y0 * img_stride..(y0 + 1) * img_stride];
        let row1 = &rgba[y1 * img_stride..(y1 + 1) * img_stride];
        let dst_row = y * stride_w;

        for x in 0..dw {
            let o0 = rx0[x];
            let o1 = rx1[x];
            let wx = rxw[x];
            let wx0 = 1.0 - wx;
            let w00 = wy0 * wx0;
            let w01 = wy0 * wx;
            let w10 = wy * wx0;
            let w11 = wy * wx;

            let r = f32::from(row0[o0]) * w00
                + f32::from(row0[o1]) * w01
                + f32::from(row1[o0]) * w10
                + f32::from(row1[o1]) * w11;
            let g = f32::from(row0[o0 + 1]) * w00
                + f32::from(row0[o1 + 1]) * w01
                + f32::from(row1[o0 + 1]) * w10
                + f32::from(row1[o1 + 1]) * w11;
            let b = f32::from(row0[o0 + 2]) * w00
                + f32::from(row0[o1 + 2]) * w01
                + f32::from(row1[o0 + 2]) * w10
                + f32::from(row1[o1 + 2]) * w11;

            let idx = dst_row + x;
            ch_b[idx] = b * inv_norm - 1.0;
            ch_g[idx] = g * inv_norm - 1.0;
            ch_r[idx] = r * inv_norm - 1.0;
        }
    }
}

/// Prepares a batched NCHW BGR tensor for `PP-OCRv5_mobile_rec` (height fixed at 48px,
/// aspect-preserved dynamic width right-padded to the batch max, normalized `(px/127.5)-1.0`).
pub fn preprocess_rec_batch(
    rgba: &[u8],
    img_w: u32,
    img_h: u32,
    boxes: &[DetBox],
    max_rec_w: u32,
) -> Option<RecBatchInput> {
    if boxes.is_empty() || img_w == 0 || img_h == 0 || max_rec_w < 16 {
        return None;
    }
    let expected = (img_w as usize).checked_mul(img_h as usize)?.checked_mul(4)?;
    if rgba.len() < expected {
        return None;
    }

    let mut target_widths = Vec::with_capacity(boxes.len());
    let mut max_w = 16u32;
    for b in boxes {
        let rw = rec_target_width(b, max_rec_w);
        max_w = max_w.max(rw);
        target_widths.push(rw);
    }

    let batch_w = max_w.div_ceil(4).min(max_rec_w.div_ceil(4)) * 4;
    let bw_us = batch_w.max(8) as usize;
    let rh_us = REC_TARGET_HEIGHT as usize;
    let batch = boxes.len();
    let sample_stride = 3 * rh_us * bw_us;

    let mut tensor = vec![0.0f32; batch * sample_stride];
    for (bi, (b, &rw)) in boxes.iter().zip(target_widths.iter()).enumerate() {
        let draw_w = rw.min(bw_us as u32).max(1);
        let sample = &mut tensor[bi * sample_stride..(bi + 1) * sample_stride];
        fill_rec_sample_bilinear(rgba, img_w, img_h, b, draw_w, bw_us, sample);
    }

    Some(RecBatchInput {
        tensor,
        batch,
        height: rh_us,
        width: bw_us,
    })
}

/// Prepares a fixed-shape NCHW BGR tensor `[fixed_batch, 3, 48, fixed_width]` for DirectML
/// so every session invocation uses an invariant tensor shape without GPU shader recompilation.
pub fn preprocess_rec_batch_fixed(
    rgba: &[u8],
    img_w: u32,
    img_h: u32,
    boxes: &[DetBox],
    fixed_batch: usize,
    fixed_width: usize,
) -> Option<RecBatchInput> {
    if boxes.is_empty() || fixed_batch == 0 || fixed_width < 16 || img_w == 0 || img_h == 0 {
        return None;
    }
    let expected = (img_w as usize).checked_mul(img_h as usize)?.checked_mul(4)?;
    if rgba.len() < expected {
        return None;
    }

    let rh_us = REC_TARGET_HEIGHT as usize;
    let sample_stride = 3 * rh_us * fixed_width;
    let mut tensor = vec![0.0f32; fixed_batch * sample_stride];
    let max_w_u32 = u32::try_from(fixed_width).unwrap_or(u32::MAX);

    for (bi, b) in boxes.iter().take(fixed_batch).enumerate() {
        let draw_w = rec_target_width(b, max_w_u32).min(max_w_u32).max(1);
        let sample = &mut tensor[bi * sample_stride..(bi + 1) * sample_stride];
        fill_rec_sample_bilinear(rgba, img_w, img_h, b, draw_w, fixed_width, sample);
    }

    Some(RecBatchInput {
        tensor,
        batch: fixed_batch,
        height: rh_us,
        width: fixed_width,
    })
}

/// Parses `ppocrv5_dict.txt` (`\n`-delimited lines, preserving literal whitespace tokens).
pub fn parse_ppocrv5_dict(content: &str) -> Vec<String> {
    content
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect()
}

fn decode_ctc_batch_impl(
    preds: &[f32],
    batch: usize,
    seq_len: usize,
    num_classes: usize,
    dict: &[String],
    assume_probs: bool,
) -> Vec<(String, f32)> {
    if batch == 0 || seq_len == 0 || num_classes == 0 || preds.len() < batch * seq_len * num_classes
    {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(batch);
    for b in 0..batch {
        let mut text = String::new();
        let mut prev_idx: Option<usize> = None;
        let mut score_sum = 0.0f64;
        let mut emitted = 0usize;

        for t in 0..seq_len {
            let off = (b * seq_len + t) * num_classes;
            let step = &preds[off..off + num_classes];
            let (best_idx, best_val) = if assume_probs && step[0] > 0.5 {
                (0usize, step[0])
            } else {
                let mut idx = 0usize;
                let mut best = f32::NEG_INFINITY;
                for (c, &val) in step.iter().enumerate() {
                    if val > best {
                        best = val;
                        idx = c;
                        if assume_probs && val > 0.5 {
                            break;
                        }
                    }
                }
                (idx, best)
            };

            if best_idx > 0 && prev_idx != Some(best_idx) {
                if let Some(ch) = dict.get(best_idx - 1) {
                    text.push_str(ch);
                } else if best_idx == dict.len() + 1 {
                    text.push(' ');
                }
                score_sum += f64::from(best_val.clamp(0.0, 1.0));
                emitted += 1;
            }
            prev_idx = Some(best_idx);
        }

        let avg = if emitted > 0 {
            (score_sum / (emitted as f64)) as f32
        } else {
            0.0
        };
        out.push((text.trim().to_string(), avg));
    }
    out
}

/// Performs greedy CTC decoding on `[batch, seq_len, num_classes]` probability/logit slices.
/// Index `0` is blank; indices `1..=dict.len()` map to dictionary characters; index `dict.len() + 1`
/// (if present in model head) maps to space `" "`.
pub fn decode_ctc_batch(
    preds: &[f32],
    batch: usize,
    seq_len: usize,
    num_classes: usize,
    dict: &[String],
) -> Vec<(String, f32)> {
    decode_ctc_batch_impl(preds, batch, seq_len, num_classes, dict, false)
}

/// Fast greedy CTC decoding for post-Softmax probability outputs (`sum == 1.0`), short-circuiting
/// blank timesteps (`step[0] > 0.5`) and high-confidence tokens (`val > 0.5`) in O(1)/early-exit.
pub fn decode_ctc_batch_probs(
    preds: &[f32],
    batch: usize,
    seq_len: usize,
    num_classes: usize,
    dict: &[String],
) -> Vec<(String, f32)> {
    decode_ctc_batch_impl(preds, batch, seq_len, num_classes, dict, true)
}

/// Maps a detection box in original image pixel space `[0..img_w, 0..img_h]`
/// back to desktop top-left logical/screen `window_bounds`.
pub fn map_det_box_to_window_rect(b: &DetBox, img_w: u32, img_h: u32, window_bounds: Rect) -> Rect {
    let sx = window_bounds.width / f64::from(img_w.max(1));
    let sy = window_bounds.height / f64::from(img_h.max(1));
    Rect {
        x: window_bounds.x + f64::from(b.x) * sx,
        y: window_bounds.y + f64::from(b.y) * sy,
        width: (f64::from(b.width) * sx).max(4.0),
        height: (f64::from(b.height) * sy).max(4.0),
    }
}

/// Computes a fast 64-bit strided FNV-1a signature over an RGBA8 frame (sub-millisecond on 4K)
/// so unchanged windows skip redundant OCR inference completely.
pub fn compute_frame_hash64(rgba: &[u8], width: u32, height: u32) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |hash: &mut u64, v: u64| {
        *hash ^= v;
        *hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    mix(&mut h, u64::from(width));
    mix(&mut h, u64::from(height));

    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    let len = rgba.len().min(expected);
    if len < 4 {
        return h;
    }
    // Sample roughly ~8,000 pixels across the frame (stride in pixels * 4 bytes).
    let total_px = len / 4;
    let px_stride = (total_px / 8192).max(1);
    let byte_stride = px_stride * 4;
    let mut off = 0usize;
    while off + 4 <= len {
        let px = u32::from_le_bytes([rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]);
        mix(&mut h, u64::from(px));
        off += byte_stride;
    }
    h
}

/// Computes a fast 64-bit FNV-1a signature of a cropped text box's pixels (`cw`, `ch`, sampled RGB)
/// so unchanged UI labels/lines across dynamic windows skip `rec` ONNX inference.
pub fn compute_det_box_hash64(rgba: &[u8], img_w: u32, img_h: u32, b: &DetBox) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |hash: &mut u64, v: u64| {
        *hash ^= v;
        *hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    if img_w == 0 || img_h == 0 {
        return h;
    }
    let cx = b.x.min(img_w.saturating_sub(1)) as usize;
    let cy = b.y.min(img_h.saturating_sub(1)) as usize;
    let cw = b.width.clamp(1, img_w - cx as u32) as usize;
    let ch = b.height.clamp(1, img_h - cy as u32) as usize;
    mix(&mut h, cw as u64);
    mix(&mut h, ch as u64);

    let stride = (img_w as usize) * 4;
    if rgba.len() < (cy + ch).saturating_mul(stride) {
        return h;
    }
    let y_step = (ch / 8).max(1);
    let x_step = (cw / 32).max(1);
    let mut y = cy;
    while y < cy + ch {
        let row_base = y * stride;
        let mut x = cx;
        while x < cx + cw {
            let off = row_base + x * 4;
            let rgb = u32::from(rgba[off])
                | (u32::from(rgba[off + 1]) << 8)
                | (u32::from(rgba[off + 2]) << 16);
            mix(&mut h, u64::from(rgb));
            x += x_step;
        }
        y += y_step;
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn det_preprocess_preserves_aspect_ratio_pads_to_32_and_normalizes_bgr() {
        // Non-multiple-of-32 image: 200x100 solid RGB(255, 128, 0) -> BGR(0, 128, 255).
        let mut rgba = vec![0u8; 200 * 100 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 255;
            px[1] = 128;
            px[2] = 0;
            px[3] = 255;
        }
        let det = preprocess_det_rgba(&rgba, 200, 100, DEFAULT_DET_MAX_SIDE).unwrap();
        assert_eq!(det.resized_w, 200);
        assert_eq!(det.resized_h, 100);
        assert_eq!(det.pad_w, 224); // 200 -> ceil to 32 = 224
        assert_eq!(det.pad_h, 128); // 100 -> ceil to 32 = 128
        assert_eq!(det.tensor.len(), 3 * 224 * 128);

        let plane = 224 * 128;
        // Channel 0 (Blue=0): (0 - 0.485)/0.229
        assert!((det.tensor[0] - (-0.485 / 0.229)).abs() < 1e-4);
        // Channel 2 (Red=1): (1 - 0.406)/0.225
        assert!((det.tensor[2 * plane] - ((1.0 - 0.406) / 0.225)).abs() < 1e-4);
        // Padded pixel beyond x=200 stays 0.0
        assert_eq!(det.tensor[205], 0.0);

        // Large image 2560x1440 shrinks preserving 16:9 ratio to max_side=1280 -> 1280x720 -> pad 1280x736
        let big = vec![0u8; 2560 * 1440 * 4];
        let det_big = preprocess_det_rgba(&big, 2560, 1440, 1280).unwrap();
        assert_eq!(det_big.resized_w, 1280);
        assert_eq!(det_big.resized_h, 720);
        assert_eq!(det_big.pad_w, 1280);
        assert_eq!(det_big.pad_h, 736);
    }

    #[test]
    fn det_postprocess_extracts_horizontal_boxes_unclips_and_maps_to_window_bounds() {
        let input = DetInput {
            tensor: Vec::new(),
            orig_w: 1000,
            orig_h: 500,
            resized_w: 100,
            resized_h: 50,
            pad_w: 128,
            pad_h: 64,
        };
        let mut prob = vec![0.0f32; 128 * 64];
        // Draw two crisp horizontal text bands in valid region (x=10..40, y=10..15) & (x=20..50, y=30..36)
        for y in 10..15 {
            for x in 10..40 {
                prob[y * 128 + x] = 0.9;
            }
        }
        for y in 30..36 {
            for x in 20..50 {
                prob[y * 128 + x] = 0.85;
            }
        }
        // Noise inside padding area (x >= 100) must be ignored.
        for y in 10..20 {
            for x in 105..120 {
                prob[y * 128 + x] = 0.99;
            }
        }

        let boxes = postprocess_det_prob_map(&prob, 128, 64, &input, 0.3, 0.55, 1.5);
        assert_eq!(boxes.len(), 2);
        // Mapped to original 1000x500 pixels (10x scale) and unclipped slightly beyond [100..400, 100..150]
        assert!(boxes[0].x < 100 && boxes[0].x + boxes[0].width > 400);
        assert!(boxes[0].y < 100 && boxes[0].y + boxes[0].height > 150);

        let win = Rect {
            x: 100.0,
            y: 200.0,
            width: 500.0,
            height: 250.0,
        };
        let mapped = map_det_box_to_window_rect(&boxes[0], 1000, 500, win);
        assert!(mapped.x >= win.x && mapped.y >= win.y);
        assert!(mapped.x + mapped.width <= win.x + win.width);
    }

    #[test]
    fn rec_preprocess_preserves_aspect_ratio_at_height_48_and_pads_batch() {
        let rgba = vec![255u8; 400 * 120 * 4];
        let boxes = vec![
            DetBox {
                x: 10,
                y: 10,
                width: 80,
                height: 20, // aspect 4:1 -> width 192 at height 48
                score: 0.9,
            },
            DetBox {
                x: 10,
                y: 50,
                width: 40,
                height: 20, // aspect 2:1 -> width 96 at height 48 (padded to 192)
                score: 0.9,
            },
        ];
        let rec = preprocess_rec_batch(&rgba, 400, 120, &boxes, DEFAULT_REC_MAX_WIDTH).unwrap();
        assert_eq!(rec.batch, 2);
        assert_eq!(rec.height, 48);
        assert_eq!(rec.width, 192);
        assert_eq!(rec.tensor.len(), 2 * 3 * 48 * 192);
        // Active white pixel normalized to (255/127.5 - 1.0) = +1.0
        assert!((rec.tensor[0] - 1.0).abs() < 1e-4);
        // Right-padded pixels in sample 1 (x >= 96) remain 0.0
        let sample1_offset = 3 * 48 * 192;
        assert_eq!(rec.tensor[sample1_offset + 110], 0.0);
    }

    #[test]
    fn ctc_decode_collapses_repeats_skips_blank_and_maps_cjk_and_code_tokens() {
        let dict = parse_ppocrv5_dict("测\n试\n_\na\nn\ny\nC\nu\n");
        // Classes: 0=blank, 1=测, 2=试, 3=_, 4=a, 5=n, 6=y, 7=C, 8=u, 9=' '
        let num_classes = 10;
        let seq = [1usize, 1, 0, 2, 3, 4, 5, 6, 7, 7, 8];
        let mut preds = vec![0.0f32; seq.len() * num_classes];
        for (t, &cls) in seq.iter().enumerate() {
            preds[t * num_classes + cls] = 0.96;
        }
        let decoded = decode_ctc_batch(&preds, 1, seq.len(), num_classes, &dict);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].0, "测试_anyCu");
        assert!(decoded[0].1 > 0.9);

        // Probability fast-path must yield identical output for valid probability distributions.
        let mut prob_preds = vec![0.004f32; seq.len() * num_classes];
        for (t, &cls) in seq.iter().enumerate() {
            prob_preds[t * num_classes + cls] = 0.96;
        }
        let decoded_fast = decode_ctc_batch_probs(&prob_preds, 1, seq.len(), num_classes, &dict);
        assert_eq!(decoded_fast, decoded);
    }

    #[test]
    fn rec_preprocess_fixed_pads_batch_slots_and_width() {
        let rgba = vec![255u8; 400 * 120 * 4];
        let boxes = vec![DetBox {
            x: 10,
            y: 10,
            width: 80,
            height: 20,
            score: 0.9,
        }];
        let rec = preprocess_rec_batch_fixed(&rgba, 400, 120, &boxes, 4, 320).unwrap();
        assert_eq!(rec.batch, 4);
        assert_eq!(rec.height, 48);
        assert_eq!(rec.width, 320);
        assert_eq!(rec.tensor.len(), 4 * 3 * 48 * 320);
        // Sample 0 active pixel normalized to +1.0; right-padded pixel stays 0.0.
        assert!((rec.tensor[0] - 1.0).abs() < 1e-4);
        assert_eq!(rec.tensor[210], 0.0);
        // Unused batch slot 1 remains zeroed.
        let sample1_offset = 3 * 48 * 320;
        assert_eq!(rec.tensor[sample1_offset], 0.0);
    }

    #[test]
    fn frame_and_box_hashes_detect_pixel_edits() {
        let mut rgba = vec![42u8; 200 * 100 * 4];
        let b = DetBox {
            x: 20,
            y: 20,
            width: 40,
            height: 16,
            score: 0.9,
        };
        let fh1 = compute_frame_hash64(&rgba, 200, 100);
        let bh1 = compute_det_box_hash64(&rgba, 200, 100, &b);
        assert_eq!(fh1, compute_frame_hash64(&rgba, 200, 100));
        assert_eq!(bh1, compute_det_box_hash64(&rgba, 200, 100, &b));

        // Mutate a pixel inside `b` -> both frame and box hashes change.
        let off = (20 * 200 + 20) * 4;
        rgba[off] = 200;
        assert_ne!(fh1, compute_frame_hash64(&rgba, 200, 100));
        assert_ne!(bh1, compute_det_box_hash64(&rgba, 200, 100, &b));
    }
}
