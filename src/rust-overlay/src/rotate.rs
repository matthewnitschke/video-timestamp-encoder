//! Display-matrix (phone rotation) handling.
//!
//! Camera files often store landscape frames plus a rotation matrix telling
//! players to turn them upright. The `drawtext` pipeline this tool replaces
//! autorotates before filtering, so the burned date ends up in the top-left of
//! the *displayed* video. To match that, rotated inputs are turned upright here
//! and the output carries no rotation metadata.

use anyhow::{bail, Result};
use ffmpeg::frame;
use ffmpeg::format::Pixel;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rotation {
    None,
    Clockwise90,
    Clockwise180,
    Clockwise270,
}

impl Rotation {
    /// Read the rotation from a stream's display matrix.
    pub fn from_stream(stream: &ffmpeg::Stream) -> Self {
        use ffmpeg::packet::side_data::Type;

        for side_data in stream.side_data() {
            if side_data.kind() != Type::DisplayMatrix {
                continue;
            }
            let data = side_data.data();
            if data.len() < 9 * std::mem::size_of::<i32>() {
                continue;
            }
            let matrix = data.as_ptr() as *const i32;
            // ffmpeg's own autorotate uses the negated value, then rounds.
            let theta = unsafe { -ffmpeg::ffi::av_display_rotation_get(matrix) };
            if !theta.is_finite() {
                return Rotation::None;
            }
            let normalized = theta.rem_euclid(360.0);
            return match normalized {
                t if (t - 90.0).abs() < 2.0 => Rotation::Clockwise90,
                t if (t - 180.0).abs() < 2.0 => Rotation::Clockwise180,
                t if (t - 270.0).abs() < 2.0 => Rotation::Clockwise270,
                _ => Rotation::None,
            };
        }

        Rotation::None
    }

    pub fn swapped(self) -> bool {
        matches!(self, Rotation::Clockwise90 | Rotation::Clockwise270)
    }

    /// Produce an upright frame. Returns `None` when no rotation is needed.
    ///
    /// Only planar 8-bit YUV frames are supported, which is what the pipeline
    /// normalizes to before calling this.
    pub fn apply(self, src: &frame::Video) -> Result<Option<frame::Video>> {
        if self == Rotation::None {
            return Ok(None);
        }
        if src.format() != Pixel::YUV420P {
            bail!("internal error: rotation expects yuv420p frames");
        }

        let (src_w, src_h) = (src.width(), src.height());
        let (dst_w, dst_h) = if self.swapped() {
            (src_h, src_w)
        } else {
            (src_w, src_h)
        };
        if dst_w % 2 != 0 || dst_h % 2 != 0 {
            bail!(
                "cannot rotate {src_w}x{src_h} video: yuv420p needs even dimensions"
            );
        }

        let mut dst = frame::Video::new(Pixel::YUV420P, dst_w, dst_h);
        for plane in 0..3 {
            let sw = src.plane_width(plane) as usize;
            let sh = src.plane_height(plane) as usize;
            let sstride = src.stride(plane);
            let dstride = dst.stride(plane);

            let sdata = src.data(plane);
            let ddata = dst.data_mut(plane);

            match self {
                // dst(sh - 1 - y, x) = src(x, y)
                Rotation::Clockwise90 => {
                    for y in 0..sh {
                        let src_row = y * sstride;
                        let dst_x = sh - 1 - y;
                        for x in 0..sw {
                            ddata[x * dstride + dst_x] = sdata[src_row + x];
                        }
                    }
                }
                // dst(y, sw - 1 - x) = src(x, y)
                Rotation::Clockwise270 => {
                    for y in 0..sh {
                        let src_row = y * sstride;
                        let dst_x = y;
                        for x in 0..sw {
                            ddata[(sw - 1 - x) * dstride + dst_x] = sdata[src_row + x];
                        }
                    }
                }
                // dst(x, y) = src(sw - 1 - x, sh - 1 - y)
                Rotation::Clockwise180 => {
                    for y in 0..sh {
                        let src_row = (sh - 1 - y) * sstride;
                        let dst_row = y * dstride;
                        for x in 0..sw {
                            ddata[dst_row + x] = sdata[src_row + sw - 1 - x];
                        }
                    }
                }
                Rotation::None => unreachable!(),
            }
        }

        Ok(Some(dst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_with_quadrants(w: u32, h: u32) -> frame::Video {
        // Y plane is filled with 1..=4 in reading order, chroma 128.
        let mut frame = frame::Video::new(Pixel::YUV420P, w, h);
        {
            let stride = frame.stride(0);
            let data = frame.data_mut(0);
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let quadrant = (y >= h as usize / 2) as usize * 2
                        + (x >= w as usize / 2) as usize;
                    data[y * stride + x] = (quadrant + 1) as u8;
                }
            }
        }
        for plane in 1..3 {
            let stride = frame.stride(plane);
            let height = frame.plane_height(plane) as usize;
            let width = frame.plane_width(plane) as usize;
            frame.data_mut(plane)[..stride * height].fill(128);
            let _ = width;
        }
        frame
    }

    fn quadrants(frame: &frame::Video) -> [u8; 4] {
        let w = frame.width() as usize;
        let h = frame.height() as usize;
        let stride = frame.stride(0);
        let data = frame.data(0);
        let at = |x: usize, y: usize| data[y * stride + x];
        [
            at(w / 4, h / 4),
            at(3 * w / 4, h / 4),
            at(w / 4, 3 * h / 4),
            at(3 * w / 4, 3 * h / 4),
        ]
    }

    #[test]
    fn clockwise_90_moves_bottom_left_to_top_left() {
        let src = frame_with_quadrants(8, 4);
        let dst = Rotation::Clockwise90.apply(&src).unwrap().unwrap();
        assert_eq!((dst.width(), dst.height()), (4, 8));
        // Original quadrants: TL=1 TR=2 BL=3 BR=4.
        assert_eq!(quadrants(&dst), [3, 1, 4, 2]);
    }

    #[test]
    fn clockwise_180_flips_both_axes() {
        let src = frame_with_quadrants(8, 4);
        let dst = Rotation::Clockwise180.apply(&src).unwrap().unwrap();
        assert_eq!(quadrants(&dst), [4, 3, 2, 1]);
    }

    #[test]
    fn clockwise_270_moves_top_right_to_top_left() {
        let src = frame_with_quadrants(8, 4);
        let dst = Rotation::Clockwise270.apply(&src).unwrap().unwrap();
        assert_eq!((dst.width(), dst.height()), (4, 8));
        assert_eq!(quadrants(&dst), [2, 4, 1, 3]);
    }

    #[test]
    fn none_is_a_no_op() {
        let src = frame_with_quadrants(8, 4);
        assert!(Rotation::None.apply(&src).unwrap().is_none());
    }
}
