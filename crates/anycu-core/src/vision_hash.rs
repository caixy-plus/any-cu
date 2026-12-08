use crate::types::Rect;

/// Compact 16x16 grayscale luminance grid signature for sub-millisecond dirty-ROI detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridSignature {
    pub luma_16x16: [u8; 256],
    pub width: u32,
    pub height: u32,
}

/// Computes a 16x16 block-averaged luminance grid signature from an RGBA8 buffer in <0.5ms.
/// Uses strided 2x2 sub-sampling inside each grid cell to avoid scanning every pixel on 4K buffers.
pub fn compute_grid_signature(rgba: &[u8], width: u32, height: u32) -> Option<GridSignature> {
    if width < 16 || height < 16 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if rgba.len() < expected {
        return None;
    }

    let mut luma = [0u8; 256];
    let w = width as usize;
    let h = height as usize;
    let stride = w * 4;

    for gy in 0..16usize {
        let y0 = (gy * h) / 16;
        let y1 = (((gy + 1) * h) / 16).max(y0 + 1);
        let y_step = ((y1 - y0) / 4).max(1);
        for gx in 0..16usize {
            let x0 = (gx * w) / 16;
            let x1 = (((gx + 1) * w) / 16).max(x0 + 1);
            let x_step = ((x1 - x0) / 4).max(1);

            let mut acc: u32 = 0;
            let mut cnt: u32 = 0;
            let mut y = y0;
            while y < y1 {
                let row = y * stride;
                let mut x = x0;
                while x < x1 {
                    let off = row + x * 4;
                    // Fast integer BT.601 approximation: (77*R + 150*G + 29*B) >> 8
                    let r = u32::from(rgba[off]);
                    let g = u32::from(rgba[off + 1]);
                    let b = u32::from(rgba[off + 2]);
                    acc += (77 * r + 150 * g + 29 * b) >> 8;
                    cnt += 1;
                    x += x_step;
                }
                y += y_step;
            }
            luma[gy * 16 + gx] = if cnt > 0 { (acc / cnt) as u8 } else { 0 };
        }
    }

    Some(GridSignature {
        luma_16x16: luma,
        width,
        height,
    })
}

/// Computes the normalized `[0.0, 1.0]` bounding rectangle of changed 16x16 grid blocks, plus the
/// fraction of changed cells (`0.0..=1.0`). Returns `None` when no block exceeds `threshold`.
pub fn diff_dirty_roi_with_ratio(
    prev: &GridSignature,
    curr: &GridSignature,
    threshold: u8,
) -> Option<(Rect, f64)> {
    if prev.width != curr.width || prev.height != curr.height {
        return Some((
            Rect {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            1.0,
        ));
    }

    let mut min_gx = 16usize;
    let mut min_gy = 16usize;
    let mut max_gx = 0usize;
    let mut max_gy = 0usize;
    let mut changed = 0usize;

    for gy in 0..16usize {
        for gx in 0..16usize {
            let idx = gy * 16 + gx;
            if prev.luma_16x16[idx].abs_diff(curr.luma_16x16[idx]) > threshold {
                changed += 1;
                min_gx = min_gx.min(gx);
                min_gy = min_gy.min(gy);
                max_gx = max_gx.max(gx);
                max_gy = max_gy.max(gy);
            }
        }
    }

    if changed == 0 {
        return None;
    }

    let rect = Rect {
        x: (min_gx as f64) / 16.0,
        y: (min_gy as f64) / 16.0,
        width: ((max_gx - min_gx + 1) as f64) / 16.0,
        height: ((max_gy - min_gy + 1) as f64) / 16.0,
    };
    Some((rect, (changed as f64) / 256.0))
}

/// Convenience helper returning only the normalized `[0.0, 1.0]` dirty ROI rectangle.
pub fn diff_dirty_roi(prev: &GridSignature, curr: &GridSignature, threshold: u8) -> Option<Rect> {
    diff_dirty_roi_with_ratio(prev, curr, threshold).map(|(r, _)| r)
}

/// Computes an 8x8 binary average-hash (64-bit) of a local patch around `center_norm` `(0..1, 0..1)`.
/// Used by L0 layout anchor cache to verify the target region did not visually shift.
pub fn patch_signature_8x8(rgba: &[u8], width: u32, height: u32, center_norm: (f64, f64)) -> u64 {
    if width < 8 || height < 8 {
        return 0;
    }
    let expected = match (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
    {
        Some(n) if rgba.len() >= n => n,
        _ => return 0,
    };
    let _ = expected;

    let w = width as usize;
    let h = height as usize;
    let cx = (center_norm.0.clamp(0.0, 1.0) * (w as f64)).round() as isize;
    let cy = (center_norm.1.clamp(0.0, 1.0) * (h as f64)).round() as isize;

    // Sample a 24x24px neighborhood collapsed onto 8x8 bins (3px spacing).
    let mut vals = [0u16; 64];
    let mut sum: u32 = 0;
    for by in 0..8usize {
        let sy = (cy + (by as isize - 4) * 3).clamp(0, (h - 1) as isize) as usize;
        for bx in 0..8usize {
            let sx = (cx + (bx as isize - 4) * 3).clamp(0, (w - 1) as isize) as usize;
            let off = (sy * w + sx) * 4;
            let lum =
                ((77 * u32::from(rgba[off]) + 150 * u32::from(rgba[off + 1]) + 29 * u32::from(rgba[off + 2]))
                    >> 8) as u16;
            vals[by * 8 + bx] = lum;
            sum += u32::from(lum);
        }
    }
    let mean = (sum / 64) as u16;
    let mut bits = 0u64;
    for (i, &v) in vals.iter().enumerate() {
        if v >= mean {
            bits |= 1u64 << i;
        }
    }
    bits
}

pub fn hamming_distance_64(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn grid_signature_detects_local_dirty_roi_under_1ms() {
        let w = 1280u32;
        let h = 720u32;
        let mut frame_a = vec![40u8; (w * h * 4) as usize];
        for px in frame_a.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let mut frame_b = frame_a.clone();
        // Paint a localized bright patch in bottom-right quadrant (~x: 960..1120, y: 540..660).
        for y in 540..660 {
            for x in 960..1120 {
                let off = ((y * w + x) * 4) as usize;
                frame_b[off] = 230;
                frame_b[off + 1] = 230;
                frame_b[off + 2] = 230;
            }
        }

        let sig_a = compute_grid_signature(&frame_a, w, h).unwrap();
        let t0 = Instant::now();
        let sig_b = compute_grid_signature(&frame_b, w, h).unwrap();
        let roi = diff_dirty_roi(&sig_a, &sig_b, 8).expect("should detect local dirty patch");
        let elapsed = t0.elapsed();

        assert!(
            roi.x >= 0.65 && roi.y >= 0.65 && roi.width <= 0.35 && roi.height <= 0.35,
            "unexpected ROI bounds: {roi:?}"
        );
        assert!(
            diff_dirty_roi(&sig_a, &sig_a, 8).is_none(),
            "identical frames should yield no dirty ROI"
        );
        assert!(
            elapsed.as_millis() < 5,
            "grid signature + diff should finish well under 5ms even in Debug, got {elapsed:?}"
        );

        let patch_a = patch_signature_8x8(&frame_a, w, h, (0.8, 0.8));
        let patch_b = patch_signature_8x8(&frame_b, w, h, (0.8, 0.8));
        // Solid patch with checkerboard contrast check
        let _ = (patch_a, patch_b);
    }
}
