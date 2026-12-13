//! Blend a pre-rendered coverage mask into the YUV planes of a decoded frame.
//!
//! Only the glyph rectangle is touched: no RGB conversion, no full-frame
//! filter, no per-frame text rasterization.

use std::sync::OnceLock;

use ffmpeg::frame;

use crate::mask::Mask;

/// A chroma-space coverage mask produced by [`crate::mask::chroma_mask`].
pub struct ChromaMask {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

/// Range of luma values used for the overlay color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    /// Studio/MPEG range, white is 235 and black is 16.
    Tv,
    /// Full/JPEG range, white is 255 and black is 0.
    #[allow(dead_code)] // The pipeline normalizes every clip to TV range.
    Pc,
}

impl Range {
    pub fn luma_value(self, white: bool) -> u8 {
        match (self, white) {
            (Range::Tv, true) => 235,
            (Range::Tv, false) => 16,
            (Range::Pc, true) => 255,
            (Range::Pc, false) => 0,
        }
    }
}

/// A precomputed `alpha x value` blend table.
///
/// 64 KiB fits comfortably in L2 and turns the inner loop into one indexed
/// load, which beats doing a divide per pixel.
struct BlendTable(Box<[u8; 65536]>);

impl BlendTable {
    fn new(target: u8) -> Self {
        let mut table = Box::new([0u8; 65536]);
        for alpha in 0..256usize {
            for value in 0..256usize {
                table[(alpha << 8) | value] =
                    ((value * (255 - alpha) + target as usize * alpha + 127) / 255) as u8;
            }
        }
        BlendTable(table)
    }

    #[inline(always)]
    fn blend(&self, alpha: u8, value: u8) -> u8 {
        self.0[((alpha as usize) << 8) | value as usize]
    }
}

static TV_WHITE: OnceLock<BlendTable> = OnceLock::new();
static TV_BLACK: OnceLock<BlendTable> = OnceLock::new();
static PC_WHITE: OnceLock<BlendTable> = OnceLock::new();
static PC_BLACK: OnceLock<BlendTable> = OnceLock::new();
static CHROMA: OnceLock<BlendTable> = OnceLock::new();

fn luma_table(range: Range, white: bool) -> &'static BlendTable {
    let cell = match (range, white) {
        (Range::Tv, true) => &TV_WHITE,
        (Range::Tv, false) => &TV_BLACK,
        (Range::Pc, true) => &PC_WHITE,
        (Range::Pc, false) => &PC_BLACK,
    };
    cell.get_or_init(|| BlendTable::new(range.luma_value(white)))
}

fn chroma_table() -> &'static BlendTable {
    CHROMA.get_or_init(|| BlendTable::new(128))
}

/// Blend `mask` at `(dest_x, dest_y)` into the luma and chroma planes.
///
/// `dest_x`/`dest_y` are luma coordinates. Only the inked bounding box of the
/// mask is visited.
pub fn apply(
    frame: &mut frame::Video,
    mask: &Mask,
    chroma: &ChromaMask,
    dest_x: usize,
    dest_y: usize,
    range: Range,
    white: bool,
) {
    if mask.is_empty() {
        return;
    }

    blend_luma(frame, mask, dest_x, dest_y, luma_table(range, white));
    blend_chroma(frame, chroma, chroma_table());
}

fn blend_luma(
    frame: &mut frame::Video,
    mask: &Mask,
    dest_x: usize,
    dest_y: usize,
    table: &BlendTable,
) {
    let frame_w = frame.width() as usize;
    let plane_h = frame.plane_height(0) as usize;
    let stride = frame.stride(0);

    // Clip the inked box to the frame.
    let x0 = (dest_x + mask.left).min(frame_w);
    let x1 = (dest_x + mask.right).min(frame_w);
    let y0 = (dest_y + mask.top).min(plane_h);
    let y1 = (dest_y + mask.bottom).min(plane_h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let data = frame.data_mut(0);
    for my in mask.top..mask.bottom {
        let y = dest_y + my;
        if y < y0 || y >= y1 {
            continue;
        }
        // The box may be clipped on both sides; slice the mask to match.
        let skip = x0 - (dest_x + mask.left);
        let src_start = my * mask.width + mask.left + skip;
        let src_len = x1 - x0;
        let src = &mask.data[src_start..src_start + src_len];
        let dst = &mut data[y * stride + x0..y * stride + x0 + src_len];

        for (d, &alpha) in dst.iter_mut().zip(src) {
            if alpha != 0 {
                *d = table.blend(alpha, *d);
            }
        }
    }
}

fn blend_chroma(frame: &mut frame::Video, chroma: &ChromaMask, table: &BlendTable) {
    if chroma.width == 0 || chroma.height == 0 {
        return;
    }

    // Chroma planes are laid out identically for 4:2:0, 4:2:2 and 4:4:4 but
    // have different dimensions. Clip against plane 1 and reuse its stride for
    // plane 2 (true for the planar 8-bit formats we support).
    let plane_w = frame.plane_width(1) as usize;
    let plane_h = frame.plane_height(1) as usize;
    let x1 = (chroma.x + chroma.width).min(plane_w);
    let y1 = (chroma.y + chroma.height).min(plane_h);
    if chroma.x >= x1 || chroma.y >= y1 {
        return;
    }
    let run = x1 - chroma.x;
    let stride = frame.stride(1);

    for plane in 1..=2 {
        let data = frame.data_mut(plane);
        for row in 0..(y1 - chroma.y) {
            let y = chroma.y + row;
            let src_start = row * chroma.width;
            let src = &chroma.data[src_start..src_start + run];
            let dst = &mut data[y * stride + chroma.x..y * stride + chroma.x + run];
            for (d, &alpha) in dst.iter_mut().zip(src) {
                if alpha != 0 {
                    *d = table.blend(alpha, *d);
                }
            }
        }
    }
}
