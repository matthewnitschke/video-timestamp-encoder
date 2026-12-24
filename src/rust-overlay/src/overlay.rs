//! Blend a pre-rendered coverage mask into the YUV planes of a decoded frame.
//!
//! Only the glyph rectangle is touched: no RGB conversion, no full-frame
//! filter, no per-frame text rasterization. Both 8-bit and 10/12-bit planar
//! YUV are supported directly so the source's pixel format and colors stay
//! untouched.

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
    /// Studio/MPEG range: white is 235, black is 16 (scaled for 10/12-bit).
    Tv,
    /// Full/JPEG range: white is 255, black is 0 (scaled for 10/12-bit).
    Pc,
}

impl Range {
    pub fn luma_value(self, white: bool, depth: u32) -> u32 {
        let base = match (self, white) {
            (Range::Tv, true) => 235,
            (Range::Tv, false) => 16,
            (Range::Pc, true) => 255,
            (Range::Pc, false) => 0,
        };
        base << (depth - 8)
    }

    pub fn chroma_value(depth: u32) -> u32 {
        128 << (depth - 8)
    }
}

/// A precomputed `alpha x value` blend table for 8-bit samples.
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
    cell.get_or_init(|| {
        BlendTable::new(range.luma_value(white, 8) as u8)
    })
}

/// Describe the planar YUV sample layout of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub pixel: ffmpeg::format::Pixel,
    pub bytes_per_sample: usize,
    pub depth: u32,
    pub log2_chroma_w: u32,
    pub log2_chroma_h: u32,
}

impl Layout {
    pub fn from_format(format: ffmpeg::format::Pixel) -> Option<Self> {
        let descriptor = format.descriptor()?;
        if descriptor.nb_components() < 3 {
            return None;
        }
        // SAFETY: the descriptor is a valid AV_PIXFMT_DESC pointer returned by
        // ffmpeg for this pixel format.
        let (step, depth) = unsafe {
            let comp = &(*descriptor.as_ptr()).comp;
            if comp[0].step != comp[1].step || comp[0].step != comp[2].step {
                return None;
            }
            (comp[0].step as usize, comp[0].depth as u32)
        };
        if !(1..=2).contains(&step) || !(8..=16).contains(&depth) {
            return None;
        }
        Some(Layout {
            pixel: format,
            bytes_per_sample: step,
            depth,
            log2_chroma_w: descriptor.log2_chroma_w() as u32,
            log2_chroma_h: descriptor.log2_chroma_h() as u32,
        })
    }
}

#[inline]
fn blend_wide(value: u32, target: u32, alpha: u8) -> u32 {
    (value * (255 - alpha as u32) + target * alpha as u32 + 127) / 255
}

/// Blend `mask` at `(dest_x, dest_y)` into the luma and chroma planes.
///
/// `dest_x`/`dest_y` are luma coordinates of the mask's inked bounding box.
/// Only the inked box is visited.
pub fn apply(
    frame: &mut frame::Video,
    mask: &Mask,
    chroma: &ChromaMask,
    dest_x: usize,
    dest_y: usize,
    range: Range,
    white: bool,
    layout: Layout,
) {
    if mask.is_empty() {
        return;
    }

    let luma_target = range.luma_value(white, layout.depth);
    let chroma_target = Range::chroma_value(layout.depth);
    let luma_table8 = if layout.bytes_per_sample == 1 {
        Some(luma_table(range, white))
    } else {
        None
    };
    blend_luma(
        frame,
        mask,
        dest_x,
        dest_y,
        luma_target,
        luma_table8,
        layout.bytes_per_sample,
    );
    blend_chroma(frame, chroma, chroma_target, layout.bytes_per_sample);
}

fn blend_luma(
    frame: &mut frame::Video,
    mask: &Mask,
    dest_x: usize,
    dest_y: usize,
    target: u32,
    table8: Option<&'static BlendTable>,
    step: usize,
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
    if step == 1 {
        let table = table8.expect("8-bit luma table");
        for my in mask.top..mask.bottom {
            let y = dest_y + my;
            if y < y0 || y >= y1 {
                continue;
            }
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
    } else {
        for my in mask.top..mask.bottom {
            let y = dest_y + my;
            if y < y0 || y >= y1 {
                continue;
            }
            let skip = x0 - (dest_x + mask.left);
            let src_start = my * mask.width + mask.left + skip;
            let src_len = x1 - x0;
            let src = &mask.data[src_start..src_start + src_len];
            for (i, &alpha) in src.iter().enumerate() {
                if alpha == 0 {
                    continue;
                }
                let at = y * stride + (x0 + i) * step;
                let value = u16::from_le_bytes([data[at], data[at + 1]]) as u32;
                let mixed = blend_wide(value, target, alpha) as u16;
                data[at..at + 2].copy_from_slice(&mixed.to_le_bytes());
            }
        }
    }
}

fn blend_chroma(
    frame: &mut frame::Video,
    chroma: &ChromaMask,
    target: u32,
    step: usize,
) {
    if chroma.width == 0 || chroma.height == 0 {
        return;
    }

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
        if step == 1 {
            let table = &*CHROMA.get_or_init(|| BlendTable::new(Range::chroma_value(8) as u8));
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
        } else {
            for row in 0..(y1 - chroma.y) {
                let y = chroma.y + row;
                let src_start = row * chroma.width;
                let src = &chroma.data[src_start..src_start + run];
                for (i, &alpha) in src.iter().enumerate() {
                    if alpha == 0 {
                        continue;
                    }
                    let at = y * stride + (chroma.x + i) * step;
                    let value = u16::from_le_bytes([data[at], data[at + 1]]) as u32;
                    let mixed = blend_wide(value, target, alpha) as u16;
                    data[at..at + 2].copy_from_slice(&mixed.to_le_bytes());
                }
            }
        }
    }
}


