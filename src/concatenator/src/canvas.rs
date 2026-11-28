//! Project canvas selection and aspect-ratio-preserving fit (no cropping).
//!
//! The largest clip in the set defines the project, regardless of input order.
//! A landscape clip wins a resolution tie so mixed sets get a landscape canvas.

use anyhow::{bail, Result};

use crate::probe::InputInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Index of the clip that defines the project canvas: the largest display
/// resolution, with landscape winning ties. Earlier clips win exact ties.
pub fn choose_reference(infos: &[InputInfo]) -> usize {
    let mut best = 0;
    for index in 1..infos.len() {
        let candidate = &infos[index].video;
        let current = &infos[best].video;
        if better(
            candidate.display_width,
            candidate.display_height,
            current.display_width,
            current.display_height,
        ) {
            best = index;
        }
    }
    best
}

fn better(width: u32, height: u32, current_width: u32, current_height: u32) -> bool {
    let area = width as u64 * height as u64;
    let current_area = current_width as u64 * current_height as u64;
    if area != current_area {
        return area > current_area;
    }
    let landscape = width >= height;
    if landscape != (current_width >= current_height) {
        return landscape;
    }
    if width.max(height) != current_width.max(current_height) {
        return width.max(height) > current_width.max(current_height);
    }
    width > current_width
}

/// The canvas is the largest clip's display size. Every clip is then scaled to
/// fit inside it with black bars, never cropped.
pub fn choose_canvas(infos: &[InputInfo], width: Option<u32>, height: Option<u32>) -> Result<Size> {
    let reference = &infos[choose_reference(infos)].video;
    let dar = reference.display_width as f64 / reference.display_height as f64;

    let size = match (width, height) {
        (Some(width), Some(height)) => Size { width, height },
        (Some(width), None) => Size {
            width,
            height: even_ceil(width as f64 / dar),
        },
        (None, Some(height)) => Size {
            width: even_ceil(height as f64 * dar),
            height,
        },
        (None, None) => Size {
            width: even_ceil(reference.display_width as f64),
            height: even_ceil(reference.display_height as f64),
        },
    };

    if size.width < 16 || size.height < 16 {
        bail!("canvas {}x{} is too small", size.width, size.height);
    }
    Ok(size)
}

/// Fit a source with the given display aspect ratio inside `canvas`, centred.
pub fn fit(display_aspect: f64, canvas: Size) -> Rect {
    let canvas_aspect = canvas.width as f64 / canvas.height as f64;
    let (width, height) = if display_aspect >= canvas_aspect {
        (
            canvas.width,
            even_floor(canvas.width as f64 / display_aspect.max(1e-6)),
        )
    } else {
        (
            even_floor(canvas.height as f64 * display_aspect.max(1e-6)),
            canvas.height,
        )
    };
    let width = width.clamp(2, canvas.width);
    let height = height.clamp(2, canvas.height);
    Rect {
        x: even_floor((canvas.width - width) as f64 / 2.0),
        y: even_floor((canvas.height - height) as f64 / 2.0),
        width,
        height,
    }
}

fn even_floor(value: f64) -> u32 {
    let value = value.max(0.0).round() as u32;
    value & !1
}

fn even_ceil(value: f64) -> u32 {
    let value = value.max(0.0).ceil() as u32;
    (value + 1) & !1
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ffmpeg::{codec, color, format::Pixel, Rational};

    use super::*;
    use crate::probe::{ColorInfo, InputInfo, VideoInfo};
    use crate::rotate::Rotation;

    fn info(width: u32, height: u32) -> InputInfo {
        InputInfo {
            path: PathBuf::from(format!("{width}x{height}.mp4")),
            video: VideoInfo {
                codec_id: codec::Id::H264,
                coded_width: width,
                coded_height: height,
                display_width: width,
                display_height: height,
                pixel_format: Pixel::YUV420P,
                color: ColorInfo {
                    space: color::Space::BT2020NCL,
                    range: color::Range::MPEG,
                    primaries: color::Primaries::BT2020,
                    transfer: color::TransferCharacteristic::ARIB_STD_B67,
                },
                rotation: Rotation::None,
                fps: Rational::new(30, 1),
                time_base: Rational::new(1, 30),
            },
            audio: None,
            duration: 1.0,
            stream_count: 1,
        }
    }

    #[test]
    fn largest_clip_wins_and_landscape_wins_a_tie() {
        assert!(better(1920, 1080, 1080, 1920));
        assert!(!better(1080, 1920, 1920, 1080));
        assert!(better(2560, 1440, 1920, 1080));
        assert!(!better(1280, 720, 1920, 1080));
    }

    #[test]
    fn canvas_uses_largest_clip_even_when_it_is_last() {
        let infos = [info(1080, 1920), info(1920, 1080)];
        assert_eq!(choose_reference(&infos), 1);
        assert_eq!(
            choose_canvas(&infos, None, None).unwrap(),
            Size { width: 1920, height: 1080 }
        );
        assert_eq!(
            choose_canvas(&infos, Some(1280), None).unwrap(),
            Size { width: 1280, height: 720 }
        );
    }

    #[test]
    fn landscape_wide_fills_width_with_bars_top_and_bottom() {
        let canvas = Size { width: 1920, height: 1080 };
        assert_eq!(
            fit(16.0 / 9.0, canvas),
            Rect { x: 0, y: 0, width: 1920, height: 1080 }
        );
        assert_eq!(
            fit(4.0 / 3.0, canvas),
            Rect { x: 240, y: 0, width: 1440, height: 1080 }
        );
    }

    #[test]
    fn portrait_in_landscape_is_pillarboxed() {
        let canvas = Size { width: 1920, height: 1080 };
        let rect = fit(9.0 / 16.0, canvas);
        assert_eq!(rect, Rect { x: 656, y: 0, width: 608, height: 1080 });
    }

    #[test]
    fn rounds_to_even_for_chroma() {
        let canvas = Size { width: 1920, height: 1080 };
        let rect = fit(1.0, canvas);
        assert_eq!(rect.width % 2, 0);
        assert_eq!(rect.height % 2, 0);
        assert_eq!(rect.x % 2, 0);
        assert_eq!(rect.y % 2, 0);
    }
}
