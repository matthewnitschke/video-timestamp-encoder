//! Display-matrix (phone rotation) handling.
//!
//! Camera files often store landscape frames plus a rotation matrix telling
//! players to turn them upright. Rather than rotating every frame, the text mask
//! is rotated once into the stored orientation and the matrix is copied to the
//! output, so the player's own rotation puts the date upright in the top-left.

use anyhow::{Context, Result};

use crate::mask::Mask;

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

    /// Turn an upright mask placed at `(x, y)` in display coordinates into the
    /// equivalent mask and position in stored-frame coordinates.
    pub fn to_stored(
        self,
        mask: Mask,
        x: usize,
        y: usize,
        stored_w: usize,
        stored_h: usize,
    ) -> Result<(Mask, usize, usize)> {
        let (w, h) = (mask.width, mask.height);
        let from_end = |size: usize, offset: usize, len: usize| {
            size.checked_sub(offset + len)
                .context("overlay text does not fit in the frame")
        };
        let at = |dx: usize, dy: usize| mask.data[dy * w + dx];

        Ok(match self {
            Rotation::None => (mask, x, y),
            Rotation::Clockwise90 => (
                Mask::from_fn(h, w, |cx, cy| at(w - 1 - cy, cx)),
                y,
                from_end(stored_h, x, w)?,
            ),
            Rotation::Clockwise180 => (
                Mask::from_fn(w, h, |cx, cy| at(w - 1 - cx, h - 1 - cy)),
                from_end(stored_w, x, w)?,
                from_end(stored_h, y, h)?,
            ),
            Rotation::Clockwise270 => (
                Mask::from_fn(h, w, |cx, cy| at(cy, h - 1 - cx)),
                from_end(stored_w, y, h)?,
                x,
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Place a 3x2 mask at display (1, 2), then rotate the stored frame the way
    /// a player would and check that the mask is upright at (1, 2).
    fn check(rotation: Rotation) {
        let (sw, sh) = (12usize, 8usize);
        let mask = Mask::from_fn(3, 2, |x, y| (y * 3 + x + 1) as u8);
        let (m, mx, my) = rotation.to_stored(mask, 1, 2, sw, sh).unwrap();
        let (dw, dh) = if rotation.swapped() { (sh, sw) } else { (sw, sh) };
        let mut display = vec![0u8; dw * dh];
        for cy in 0..m.height {
            for cx in 0..m.width {
                let (x, y) = (mx + cx, my + cy);
                let (dx, dy) = match rotation {
                    Rotation::None => (x, y),
                    Rotation::Clockwise90 => (sh - 1 - y, x),
                    Rotation::Clockwise180 => (sw - 1 - x, sh - 1 - y),
                    Rotation::Clockwise270 => (y, sw - 1 - x),
                };
                display[dy * dw + dx] = m.data[cy * m.width + cx];
            }
        }
        let mut expected = vec![0u8; dw * dh];
        for y in 0..2 {
            for x in 0..3 {
                expected[(y + 2) * dw + x + 1] = (y * 3 + x + 1) as u8;
            }
        }
        assert_eq!(display, expected, "{rotation:?}");
    }

    #[test]
    fn mask_displays_upright_for_every_rotation() {
        for rotation in [
            Rotation::None,
            Rotation::Clockwise90,
            Rotation::Clockwise180,
            Rotation::Clockwise270,
        ] {
            check(rotation);
        }
    }

    #[test]
    fn oversized_text_is_an_error() {
        let mask = Mask::from_fn(20, 2, |_, _| 255);
        assert!(Rotation::Clockwise90.to_stored(mask, 1, 1, 12, 8).is_err());
    }
}
