//! Render the overlay text once into an 8-bit coverage mask.
//!
//! The mask is rendered at luma resolution and reused for every frame, so the
//! per-frame cost is a rectangular alpha blend instead of font rasterization.

use anyhow::Result;
use fontdue::{Font, FontSettings};

pub struct Mask {
    /// Width of the tight bounding box in pixels.
    pub width: usize,
    /// Height of the tight bounding box in pixels.
    pub height: usize,
    /// Row-major coverage values, `width * height` entries.
    pub data: Vec<u8>,
    /// First row that contains any coverage, relative to `data`.
    pub top: usize,
    /// One past the last row that contains any coverage.
    pub bottom: usize,
    /// First column that contains any coverage.
    pub left: usize,
    /// One past the last column that contains any coverage.
    pub right: usize,
}

impl Mask {
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.top >= self.bottom
    }
}

/// Load a font from raw bytes.
pub fn load_font(bytes: &[u8]) -> Result<Font> {
    Font::from_bytes(bytes, FontSettings::default())
        .map_err(|error| anyhow::anyhow!("parsing font: {error}"))
}

/// Render `text` at `px` (em size in pixels) into a tight alpha mask.
///
/// The glyphs are laid out on a single baseline using the font's advance
/// widths and the bounding box is cropped to the inked pixels.
pub fn render(font: &Font, text: &str, px: f32) -> Mask {
    if text.is_empty() || px <= 0.0 {
        return Mask {
            width: 0,
            height: 0,
            data: Vec::new(),
            top: 0,
            bottom: 0,
            left: 0,
            right: 0,
        };
    }

    struct Glyph {
        bitmap: Vec<u8>,
        x: i32,
        y: i32,
        width: usize,
        height: usize,
    }

    let mut glyphs = Vec::with_capacity(text.chars().count());
    let mut pen_x = 0.0f32;
    let (mut min_x, mut min_y) = (i32::MAX, i32::MAX);
    let (mut max_x, mut max_y) = (i32::MIN, i32::MIN);

    for ch in text.chars() {
        let (metrics, bitmap) = font.rasterize(ch, px);
        if metrics.width != 0 && metrics.height != 0 {
            let x = metrics.xmin + pen_x.round() as i32;
            let y = metrics.ymin;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x + metrics.width as i32);
            max_y = max_y.max(y + metrics.height as i32);
            glyphs.push(Glyph {
                bitmap,
                x,
                y,
                width: metrics.width,
                height: metrics.height,
            });
        }
        pen_x += metrics.advance_width;
    }

    if glyphs.is_empty() {
        return Mask {
            width: 0,
            height: 0,
            data: Vec::new(),
            top: 0,
            bottom: 0,
            left: 0,
            right: 0,
        };
    }

    let width = (max_x - min_x) as usize;
    let height = (max_y - min_y) as usize;
    let mut data = vec![0u8; width * height];

    for glyph in &glyphs {
        let dx = (glyph.x - min_x) as usize;
        // fontdue bitmaps are top-down. `glyph.y + glyph.height` is the top of
        // the glyph in y-up font space; convert it into a top-down row.
        let dy = (max_y - (glyph.y + glyph.height as i32)) as usize;

        for row in 0..glyph.height {
            let src = &glyph.bitmap[row * glyph.width..(row + 1) * glyph.width];
            let dst_start = (dy + row) * width + dx;
            let dst = &mut data[dst_start..dst_start + glyph.width];
            for (d, s) in dst.iter_mut().zip(src) {
                *d = (*d).max(*s);
            }
        }
    }

    let (top, bottom, left, right) = ink_bounds(&data, width, height);

    Mask {
        width,
        height,
        data,
        top,
        bottom,
        left,
        right,
    }
}

/// Compute the tight inked rectangle of an alpha mask.
fn ink_bounds(data: &[u8], width: usize, height: usize) -> (usize, usize, usize, usize) {
    let mut top = height;
    let mut bottom = 0;
    let mut left = width;
    let mut right = 0;

    for row in 0..height {
        let line = &data[row * width..(row + 1) * width];
        let Some(first) = line.iter().position(|&a| a != 0) else {
            continue;
        };
        let last = line.iter().rposition(|&a| a != 0).unwrap();
        top = top.min(row);
        bottom = bottom.max(row + 1);
        left = left.min(first);
        right = right.max(last + 1);
    }

    if top >= bottom {
        (0, 0, 0, 0)
    } else {
        (top, bottom, left, right)
    }
}

/// Downsample coverage into chroma sample space, accounting for a luma offset
/// that is not aligned to the chroma grid.
///
/// Returns `(x0, y0, width, height, data)` where `x0`/`y0` are chroma plane
/// coordinates and `data` is the box-filtered alpha.
pub fn chroma_mask(
    mask: &Mask,
    luma_x: usize,
    luma_y: usize,
    log2_w: u32,
    log2_h: u32,
) -> (usize, usize, usize, usize, Vec<u8>) {
    let step_x = 1usize << log2_w;
    let step_y = 1usize << log2_h;

    let luma_x0 = luma_x;
    let luma_y0 = luma_y;
    let luma_x1 = luma_x + mask.width;
    let luma_y1 = luma_y + mask.height;

    let x0 = luma_x0 >> log2_w;
    let y0 = luma_y0 >> log2_h;
    let x1 = luma_x1.div_ceil(step_x);
    let y1 = luma_y1.div_ceil(step_y);

    let width = x1.saturating_sub(x0);
    let height = y1.saturating_sub(y0);
    let mut data = vec![0u8; width * height];

    for cy in 0..height {
        let block_y0 = (y0 + cy) * step_y;
        let block_y1 = block_y0 + step_y;
        // Rows of the mask covered by this chroma block.
        let my0 = block_y0.max(luma_y0) - luma_y0;
        let my1 = block_y1.min(luma_y1).saturating_sub(luma_y0);

        for cx in 0..width {
            let block_x0 = (x0 + cx) * step_x;
            let block_x1 = block_x0 + step_x;
            let mx0 = block_x0.max(luma_x0) - luma_x0;
            let mx1 = block_x1.min(luma_x1).saturating_sub(luma_x0);

            let mut sum = 0u32;
            let mut count = 0u32;
            for my in my0..my1 {
                let row = &mask.data[my * mask.width..(my + 1) * mask.width];
                for &alpha in &row[mx0..mx1] {
                    sum += alpha as u32;
                    count += 1;
                }
            }
            data[cy * width + cx] = if count == 0 {
                0
            } else {
                (sum / count) as u8
            };
        }
    }

    (x0, y0, width, height, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FONT: &[u8] = include_bytes!("../fonts/B612Mono-Regular.ttf");

    #[test]
    fn renders_something() {
        let font = load_font(FONT).unwrap();
        let mask = render(&font, "01/21/2025", 64.0);
        assert!(mask.width > 0);
        assert!(mask.height > 0);
        assert!(mask.data.iter().any(|&a| a != 0));
        assert!(mask.top < mask.bottom);
        assert!(mask.left < mask.right);
    }

    #[test]
    fn chroma_mask_stays_in_bounds() {
        let font = load_font(FONT).unwrap();
        let mask = render(&font, "01/21/2025", 32.0);
        let (x, y, w, h, data) = chroma_mask(&mask, 21, 13, 1, 1);
        assert!(x > 0 && y > 0);
        assert_eq!(w * h, data.len());
    }
}
