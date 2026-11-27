//! Project canvas selection and aspect-ratio-preserving fit (no cropping).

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

/// iMovie-style project settings: the first clip sets the orientation, and the
/// largest clip of that orientation sets the resolution. Every clip is then
/// scaled to fit inside this canvas with black bars, never cropped.
pub fn choose_canvas(infos: &[InputInfo], width: Option<u32>, height: Option<u32>) -> Result<Size> {
    let first = &infos[0].video;
    let first_landscape = first.display_width >= first.display_height;
    let dar = first.display_width as f64 / first.display_height as f64;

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
        (None, None) => {
            let mut scale = 1.0f64;
            for info in infos {
                let video = &info.video;
                if (video.display_width >= video.display_height) != first_landscape {
                    continue;
                }
                scale = scale.max(video.display_width as f64 / first.display_width as f64);
                scale = scale.max(video.display_height as f64 / first.display_height as f64);
            }
            Size {
                width: even_ceil(first.display_width as f64 * scale),
                height: even_ceil(first.display_height as f64 * scale),
            }
        }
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
    use super::*;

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
