use std::io::Cursor;

use image::{ExtendedColorType, ImageEncoder, codecs::jpeg::JpegEncoder};

use crate::types::Rect;

const DIGITS_3X5: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b001, 0b010, 0b010], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
];

fn set_px(buf: &mut [u8], width: usize, height: usize, x: i32, y: i32, rgba: [u8; 4]) {
    if x < 0 || y < 0 || (x as usize) >= width || (y as usize) >= height {
        return;
    }
    let off = ((y as usize) * width + (x as usize)) * 4;
    if off + 4 <= buf.len() {
        buf[off..off + 4].copy_from_slice(&rgba);
    }
}

fn fill_rect(
    buf: &mut [u8],
    width: usize,
    height: usize,
    rect: (i32, i32, i32, i32),
    rgba: [u8; 4],
) {
    let (x0, y0, rw, rh) = rect;
    for y in y0..y0 + rh {
        for x in x0..x0 + rw {
            set_px(buf, width, height, x, y, rgba);
        }
    }
}

fn draw_box(buf: &mut [u8], width: usize, height: usize, r: Rect, rgba: [u8; 4]) {
    let x0 = r.x.round() as i32;
    let y0 = r.y.round() as i32;
    let x1 = (r.x + r.width).round() as i32;
    let y1 = (r.y + r.height).round() as i32;
    for t in 0..2 {
        for x in x0..=x1 {
            set_px(buf, width, height, x, y0 + t, rgba);
            set_px(buf, width, height, x, y1 - t, rgba);
        }
        for y in y0..=y1 {
            set_px(buf, width, height, x0 + t, y, rgba);
            set_px(buf, width, height, x1 - t, y, rgba);
        }
    }
}

fn draw_number_badge(buf: &mut [u8], width: usize, height: usize, num: u32, x0: i32, y0: i32) {
    let s = num.to_string();
    let pad = 3i32;
    let scale = 2i32;
    let digit_w = 3 * scale;
    let gap = 2i32;
    let badge_w = pad * 2 + (s.len() as i32) * (digit_w + gap) - gap;
    let badge_h = pad * 2 + 5 * scale;

    fill_rect(buf, width, height, (x0, y0, badge_w, badge_h), [10, 102, 255, 255]);
    for (idx, ch) in s.bytes().enumerate() {
        let d = (ch.saturating_sub(b'0') as usize).min(9);
        let glyph = DIGITS_3X5[d];
        let gx = x0 + pad + (idx as i32) * (digit_w + gap);
        let gy = y0 + pad;
        for (row_idx, row_bits) in glyph.iter().enumerate() {
            for col_idx in 0..3usize {
                if (row_bits >> (2 - col_idx)) & 1 == 1 {
                    fill_rect(
                        buf,
                        width,
                        height,
                        (gx + (col_idx as i32) * scale, gy + (row_idx as i32) * scale, scale, scale),
                        [255, 255, 255, 255],
                    );
                }
            }
        }
    }
}

/// Renders high-contrast Set-of-Mark (`[1]..[N]`) numbered bounding boxes onto an RGBA frame
/// and encodes it as compact JPEG Q80 bytes (`candidates` rects are in image pixel coordinates).
pub fn render_som_annotated_jpeg(
    rgba: &[u8],
    width: u32,
    height: u32,
    candidates: &[(u32, Rect)],
) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    let expected = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "image size overflow".to_string())?;
    if rgba.len() < expected || w == 0 || h == 0 {
        return Err("invalid RGBA buffer for SoM annotation".into());
    }

    let mut annotated = rgba[..expected].to_vec();
    for &(label_num, rect) in candidates {
        draw_box(&mut annotated, w, h, rect, [10, 102, 255, 255]);
        let bx = (rect.x.round() as i32).clamp(0, (w as i32).saturating_sub(24));
        let by = ((rect.y.round() as i32) - 16).max(0);
        draw_number_badge(&mut annotated, w, h, label_num, bx, by);
    }

    let mut rgb = Vec::with_capacity(w * h * 3);
    for px in annotated.chunks_exact(4) {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }

    let mut out = Vec::new();
    let encoder = JpegEncoder::new_with_quality(Cursor::new(&mut out), 80);
    encoder
        .write_image(&rgb, width, height, ExtendedColorType::Rgb8)
        .map_err(|e| format!("SoM JPEG encode failed: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn som_renderer_draws_numbered_boxes_and_encodes_valid_jpeg() {
        let w = 320u32;
        let h = 200u32;
        let rgba = vec![240u8; (w * h * 4) as usize];
        let candidates = vec![
            (
                1,
                Rect {
                    x: 20.0,
                    y: 30.0,
                    width: 80.0,
                    height: 32.0,
                },
            ),
            (
                12,
                Rect {
                    x: 150.0,
                    y: 90.0,
                    width: 110.0,
                    height: 44.0,
                },
            ),
        ];

        let jpeg = render_som_annotated_jpeg(&rgba, w, h, &candidates).unwrap();
        assert!(jpeg.len() > 200);
        // Valid JPEG SOI marker FF D8 FF and EOI marker FF D9.
        assert_eq!(&jpeg[0..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
    }
}
