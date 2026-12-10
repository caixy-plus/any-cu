//! Pure cross-platform PP-OCRv5 Mobile pre/post-processing pipeline
//! (aspect-preserving resize + mod-32 padding, DBNet horizontal text-box extraction,
//! dynamic-width height-48 batched crop preprocessing, and CTC greedy decoding).
//! Zero runtime/FFI dependencies so every stage is unit-tested on all operating systems.

use anycu_core::Rect;
use image::{ImageBuffer, Rgba, imageops};

pub const DEFAULT_DET_MAX_SIDE: u32 = 1280;
pub const REC_TARGET_HEIGHT: u32 = 48;
pub const DEFAULT_REC_MAX_WIDTH: u32 = 640;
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

    let src_img: ImageBuffer<Rgba<u8>, &[u8]> =
        ImageBuffer::from_raw(width, height, &rgba[..expected])?;
    let resized_owned;
    let src_slice: &[u8] = if resized_w == width && resized_h == height {
        &rgba[..expected]
    } else {
        resized_owned =
            imageops::resize(&src_img, resized_w, resized_h, imageops::FilterType::Triangle);
        resized_owned.as_raw()
    };

    let plane = (pad_w as usize) * (pad_h as usize);
    let mut tensor = vec![0.0f32; 3 * plane];
    let (ch_b, rest) = tensor.split_at_mut(plane);
    let (ch_g, ch_r) = rest.split_at_mut(plane);

    let rw = resized_w as usize;
    let rh = resized_h as usize;
    let pw = pad_w as usize;

    for y in 0..rh {
        let row_src = &src_slice[y * rw * 4..(y + 1) * rw * 4];
        let dst_row = y * pw;
        for (x, px) in row_src.chunks_exact(4).enumerate() {
            let b = f32::from(px[2]) / 255.0;
            let g = f32::from(px[1]) / 255.0;
            let r = f32::from(px[0]) / 255.0;
            let idx = dst_row + x;
            ch_b[idx] = (b - DET_MEAN_BGR[0]) / DET_STD_BGR[0];
            ch_g[idx] = (g - DET_MEAN_BGR[1]) / DET_STD_BGR[1];
            ch_r[idx] = (r - DET_MEAN_BGR[2]) / DET_STD_BGR[2];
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
        let rw = ((f64::from(b.width.max(1)) / f64::from(b.height.max(1)))
            * f64::from(REC_TARGET_HEIGHT))
        .round()
        .clamp(8.0, f64::from(max_rec_w)) as u32;
        max_w = max_w.max(rw);
        target_widths.push(rw);
    }

    let batch_w = max_w.div_ceil(4).min(max_rec_w.div_ceil(4)) * 4;
    let bw_us = batch_w.max(8) as usize;
    let rh_us = REC_TARGET_HEIGHT as usize;
    let batch = boxes.len();
    let sample_stride = 3 * rh_us * bw_us;
    let plane = rh_us * bw_us;

    let mut tensor = vec![0.0f32; batch * sample_stride];
    let img_stride = (img_w as usize) * 4;

    for (bi, (b, &rw)) in boxes.iter().zip(target_widths.iter()).enumerate() {
        let cx = b.x.min(img_w.saturating_sub(1));
        let cy = b.y.min(img_h.saturating_sub(1));
        let cw = b.width.clamp(1, img_w - cx);
        let ch = b.height.clamp(1, img_h - cy);
        let mut crop_buf = Vec::with_capacity((cw as usize) * (ch as usize) * 4);
        let row_bytes = (cw as usize) * 4;
        for row in cy..(cy + ch) {
            let start = (row as usize) * img_stride + (cx as usize) * 4;
            crop_buf.extend_from_slice(&rgba[start..start + row_bytes]);
        }
        let crop: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(cw, ch, crop_buf)?;
        let draw_w = rw.min(bw_us as u32).max(1);
        let resized = imageops::resize(&crop, draw_w, REC_TARGET_HEIGHT, imageops::FilterType::Triangle);
        let raw = resized.as_raw();

        let sample = &mut tensor[bi * sample_stride..(bi + 1) * sample_stride];
        let (ch_b, rest) = sample.split_at_mut(plane);
        let (ch_g, ch_r) = rest.split_at_mut(plane);

        let dw = draw_w as usize;
        for y in 0..rh_us {
            let src_row = &raw[y * dw * 4..(y + 1) * dw * 4];
            let dst_row = y * bw_us;
            for (x, px) in src_row.chunks_exact(4).enumerate() {
                let idx = dst_row + x;
                ch_b[idx] = f32::from(px[2]) / 127.5 - 1.0;
                ch_g[idx] = f32::from(px[1]) / 127.5 - 1.0;
                ch_r[idx] = f32::from(px[0]) / 127.5 - 1.0;
            }
        }
    }

    Some(RecBatchInput {
        tensor,
        batch,
        height: rh_us,
        width: bw_us,
    })
}

/// Parses `ppocrv5_dict.txt` (`\n`-delimited lines, preserving literal whitespace tokens).
pub fn parse_ppocrv5_dict(content: &str) -> Vec<String> {
    content
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect()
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
            let mut best_idx = 0usize;
            let mut best_val = f32::NEG_INFINITY;
            for (c, &val) in step.iter().enumerate() {
                if val > best_val {
                    best_val = val;
                    best_idx = c;
                }
            }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn det_preprocess_preserves_aspect_ratio_pads_to_32_and_normalizes_bgr() {
        // Non-multiple-of-32 image: 200x100 solid RGB(255, 128, 0) -> BGR(0, 128, 255).
        let mut rgba = vec![0u8; 200 * 100 * 4];
        for px in rgba.chunks_exact_mut(4) {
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
    }
}
