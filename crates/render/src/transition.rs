//! Animated changes from one page to the next.

use rupdf_core::IntRect;

use crate::sample::Sample;
use crate::{Depth, Pixmap, PixmapError};

/// Where a moving border goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Direction {
    /// From the left side to the right side.
    #[default]
    Right,
    /// From the right side to the left side.
    Left,
    /// From the top to the bottom.
    Down,
    /// From the bottom to the top.
    Up,
}

/// How the next page appears.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Transition {
    /// The pages are mixed, with more and more of the next one.
    Fade,
    /// Strips open like window blinds.
    Blinds {
        /// Where the border of each strip goes.
        direction: Direction,
        /// Number of strips; 0 counts as 1.
        strips: u32,
    },
    /// One border moves over the page.
    Wipe(Direction),
}

impl Transition {
    /// Returns the picture at a moment from 0 (all `from`) to 1 (all `to`).
    ///
    /// The result lies where `from` does.
    ///
    /// # Errors
    ///
    /// Fails if the pixmaps differ in size or format.
    pub fn frame(self, from: &Pixmap, to: &Pixmap, moment: f32) -> Result<Pixmap, PixmapError> {
        let size = |pixmap: &Pixmap| (pixmap.width(), pixmap.height());
        if from.format() != to.format() || size(from) != size(to) {
            return Err(PixmapError::FormatMismatch);
        }
        let moment = if moment.is_nan() {
            0.0
        } else {
            moment.clamp(0.0, 1.0)
        };
        let mut to = to.clone();
        to.move_to(from.area().x0, from.area().y0)?;
        let mut out = from.clone();
        match self {
            Self::Fade => match from.format().depth {
                Depth::Eight => fade::<u8>(&mut out, &to, moment),
                Depth::Sixteen => fade::<u16>(&mut out, &to, moment),
            },
            Self::Blinds { direction, strips } => open(&mut out, &to, direction, strips, moment)?,
            Self::Wipe(direction) => open(&mut out, &to, direction, 1, moment)?,
        }
        Ok(out)
    }
}

fn fade<S: Sample>(out: &mut Pixmap, to: &Pixmap, moment: f32) {
    let area = out.area();
    for y in area.y0..area.y1 {
        if let (Some(row), Some(next)) = (out.row_mut::<S>(y), to.row::<S>(y)) {
            for (a, b) in row.iter_mut().zip(next) {
                *a = S::from_unit(a.to_unit() + (b.to_unit() - a.to_unit()) * moment);
            }
        }
    }
}

/// Copies the open part of every strip.
fn open(
    out: &mut Pixmap,
    to: &Pixmap,
    direction: Direction,
    strips: u32,
    moment: f32,
) -> Result<(), PixmapError> {
    let area = out.area();
    let (start, length) = match direction {
        Direction::Right | Direction::Left => (area.x0, area.width()),
        Direction::Down | Direction::Up => (area.y0, area.height()),
    };
    let strips = strips.clamp(1, length);
    // Below the length, which fits `i32`.
    let border = |strip: u32| (u64::from(length) * u64::from(strip) / u64::from(strips)) as i32;
    for strip in 0..strips {
        let (low, high) = (start + border(strip), start + border(strip + 1));
        let done = (f64::from(high - low) * f64::from(moment)).round() as i32;
        let (low, high) = match direction {
            Direction::Right | Direction::Down => (low, low + done),
            Direction::Left | Direction::Up => (high - done, high),
        };
        let part = match direction {
            Direction::Right | Direction::Left => IntRect {
                x0: low,
                x1: high,
                ..area
            },
            Direction::Down | Direction::Up => IntRect {
                y0: low,
                y1: high,
                ..area
            },
        };
        if !part.is_empty() {
            out.copy_part(to, part)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rupdf_color::ColorSpace;

    use super::*;
    use crate::{PixelFormat, Samples};

    fn row(x: i32, value: u8) -> Pixmap {
        Pixmap::from_samples(
            IntRect::new(x, 0, x + 8, 1),
            PixelFormat::new(ColorSpace::device_gray()),
            8,
            Samples::Eight(vec![value; 8]),
        )
        .expect("8 samples")
    }

    fn frame(transition: Transition, moment: f32) -> Vec<u8> {
        let frame = transition
            .frame(&row(0, 0), &row(5, 200), moment)
            .expect("same format");
        frame.row_8(0).expect("one row").to_vec()
    }

    #[test]
    fn transitions_start_and_end_with_whole_pages() {
        let blinds = Transition::Blinds {
            direction: Direction::Left,
            strips: 3,
        };
        for transition in [Transition::Fade, blinds, Transition::Wipe(Direction::Down)] {
            assert_eq!(frame(transition, 0.0), [0; 8]);
            assert_eq!(frame(transition, 1.0), [200; 8]);
        }
    }

    #[test]
    fn halfway_pictures_show_both() {
        assert_eq!(frame(Transition::Fade, 0.5), [100; 8]);
        let wipe = |direction| frame(Transition::Wipe(direction), 0.25);
        assert_eq!(wipe(Direction::Right), [200, 200, 0, 0, 0, 0, 0, 0]);
        assert_eq!(wipe(Direction::Left), [0, 0, 0, 0, 0, 0, 200, 200]);
        let blinds = Transition::Blinds {
            direction: Direction::Right,
            strips: 2,
        };
        assert_eq!(frame(blinds, 0.5), [200, 200, 0, 0, 200, 200, 0, 0]);
    }

    #[test]
    fn different_pages_are_refused() {
        let small = row(0, 0).crop(IntRect::new(0, 0, 4, 1)).expect("inside");
        assert!(Transition::Fade.frame(&row(0, 0), &small, 0.5).is_err());
    }
}
