//! One-bit output: halftone screens and error diffusion.

use std::borrow::Cow;

use crate::sample::Sample;
use crate::{Depth, Pixmap, PixmapError};

/// Longest side of a halftone tile, which bounds its memory to a few megabytes.
const MAX_TILE_SIDE: u32 = 2048;

/// An image with one bit per colorant.
///
/// Rows run from top to bottom and start on a byte. Colorants of a pixel are neighbors, and the
/// first is in the highest bit. A bit is set where the colorant has its highest value, so in gray 0
/// is black, and in CMYK 1 is ink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap {
    width: u32,
    height: u32,
    colorants: usize,
    stride: usize,
    data: Vec<u8>,
}

impl Bitmap {
    /// Returns the number of columns.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the number of rows.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the number of bits per pixel.
    #[must_use]
    pub const fn colorants(&self) -> usize {
        self.colorants
    }

    /// Returns the number of bytes from one row to the next.
    #[must_use]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    /// Returns the packed bits. Unused bits at the end of a row are 0.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Returns one bit, or `None` outside the image.
    #[must_use]
    pub fn bit(&self, x: u32, y: u32, colorant: usize) -> Option<bool> {
        if x >= self.width || y >= self.height || colorant >= self.colorants {
            return None;
        }
        let bit = x as usize * self.colorants + colorant;
        let byte = self.data.get(y as usize * self.stride + bit / 8)?;
        Some((byte >> (7 - bit % 8)) & 1 == 1)
    }

    fn empty(source: &Pixmap) -> Self {
        let colorants = source.format().colorants();
        let stride = (source.width() as usize * colorants).div_ceil(8);
        Self {
            width: source.width(),
            height: source.height(),
            colorants,
            stride,
            // At most as large as the pixmap, which passed its own limit.
            data: vec![0; stride * source.height() as usize],
        }
    }
}

/// One repeated grid of thresholds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tile {
    width: u32,
    height: u32,
    /// From 0 to 254: a sample must be greater to set its bit.
    thresholds: Vec<u8>,
}

/// A line screen for one colorant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    /// Rows of dots per inch.
    pub lines_per_inch: f32,
    /// Direction of the rows in degrees.
    pub angle: f32,
}

/// Threshold patterns that turn shades into dots.
///
/// The patterns are tied to the pixel grid of the page, so bands of a page fit together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Halftone {
    /// One per colorant; the last also serves all others.
    tiles: Vec<Tile>,
}

impl Default for Halftone {
    fn default() -> Self {
        Self::ordered()
    }
}

impl Halftone {
    /// Spreads single pixels evenly, for screens and inkjet printers.
    #[must_use]
    pub fn ordered() -> Self {
        let thresholds = (0..256_u32)
            .map(|index| {
                let (x, y) = (index % 16, index / 16);
                // Interleaving the bits of `x ^ y` and `y`, lowest first, gives the Bayer order.
                let rank = (0..4).fold(0, |rank, bit| {
                    (rank << 2) | ((((x ^ y) >> bit) & 1) << 1) | ((y >> bit) & 1)
                });
                (rank * 255 / 256) as u8
            })
            .collect();
        Self {
            tiles: vec![Tile {
                width: 16,
                height: 16,
                thresholds,
            }],
        }
    }

    /// Grows round dots in rows, for laser printers and presses. One screen per colorant.
    ///
    /// Angles and frequencies are rounded so that the pattern repeats on whole pixels. The usual
    /// angles for CMYK are 15, 75, 0, and 45 degrees. Without any screen this is
    /// [`Halftone::ordered`].
    #[must_use]
    pub fn screens(resolution: f32, screens: &[Screen]) -> Self {
        if screens.is_empty() {
            return Self::ordered();
        }
        Self {
            tiles: screens
                .iter()
                .map(|screen| Tile::dots(resolution, *screen))
                .collect(),
        }
    }

    /// Uses your own thresholds from 0 to 254, row by row; samples above them set the bit.
    ///
    /// Returns `None` if a side is 0 or over 2048, or if the number of thresholds does not fit.
    #[must_use]
    pub fn from_thresholds(width: u32, height: u32, thresholds: Vec<u8>) -> Option<Self> {
        let sides = 1..=MAX_TILE_SIDE;
        let fits = sides.contains(&width)
            && sides.contains(&height)
            && thresholds.len() == width as usize * height as usize;
        fits.then(|| Self {
            tiles: vec![Tile {
                width,
                height,
                thresholds,
            }],
        })
    }
}

impl Tile {
    fn dots(resolution: f32, screen: Screen) -> Self {
        let period = f64::from(resolution / screen.lines_per_inch);
        let period = if period.is_finite() {
            period.clamp(2.0, 32.0)
        } else {
            8.0
        };
        let angle = f64::from(screen.angle);
        let angle = if angle.is_finite() { angle } else { 45.0 };
        let (sin, cos) = angle.to_radians().sin_cos();
        // One step along a row of dots, in whole pixels.
        let (a, b) = ((period * cos).round() as i64, (period * sin).round() as i64);
        let square = a * a + b * b;
        // The pattern repeats after this many pixels in both directions.
        let side = square / gcd(a.abs(), b.abs()).max(1);
        let size = side.clamp(1, i64::from(MAX_TILE_SIDE));
        let mut order: Vec<(i64, usize)> = Vec::with_capacity((size * size) as usize);
        for y in 0..size {
            for x in 0..size {
                let turn = |v: i64| {
                    (v.rem_euclid(square) as f64 / square as f64 * std::f64::consts::TAU).cos()
                };
                // Rounding hides differences between math libraries.
                let height = ((turn(x * a + y * b) + turn(y * a - x * b)) * 1e6).round() as i64;
                order.push((height, order.len()));
            }
        }
        order.sort_unstable();
        let mut thresholds = vec![0; order.len()];
        let count = order.len();
        for (rank, (_, index)) in order.into_iter().enumerate() {
            thresholds[index] = (rank * 255 / count) as u8;
        }
        Self {
            width: size as u32,
            height: size as u32,
            thresholds,
        }
    }

    fn row(&self, y: i32) -> &[u8] {
        let width = self.width as usize;
        let y = y.rem_euclid(self.height as i32) as usize;
        self.thresholds
            .get(y * width..(y + 1) * width)
            .unwrap_or(&[])
    }
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

impl Pixmap {
    /// Returns this pixmap in one bit per colorant, using dot patterns.
    ///
    /// # Errors
    ///
    /// Fails if the pixmap has alpha but its color space has no paper color.
    pub fn to_bitmap(&self, halftone: &Halftone) -> Result<Bitmap, PixmapError> {
        fn run<S: Sample>(source: &Pixmap, halftone: &Halftone, out: &mut Bitmap) {
            let colorants = out.colorants;
            let rows = source.area().y0..source.area().y1;
            for (y, bits) in rows.zip(out.data.chunks_exact_mut(out.stride)) {
                let Some(row) = source.row::<S>(y) else {
                    continue;
                };
                for colorant in 0..colorants {
                    let index = colorant.min(halftone.tiles.len() - 1);
                    let thresholds = halftone.tiles[index].row(y);
                    let shift = source.area().x0.rem_euclid(thresholds.len() as i32) as usize;
                    let samples = row.iter().skip(colorant).step_by(colorants);
                    let thresholds = thresholds.iter().cycle().skip(shift);
                    for (x, (sample, threshold)) in samples.zip(thresholds).enumerate() {
                        if sample.to_u16() > u16::from(*threshold) * 257 {
                            let bit = x * colorants + colorant;
                            bits[bit / 8] |= 0x80 >> (bit % 8);
                        }
                    }
                }
            }
        }
        let source = self.without_alpha()?;
        let mut out = Bitmap::empty(&source);
        match source.format().depth {
            Depth::Eight => run::<u8>(&source, halftone, &mut out),
            Depth::Sixteen => run::<u16>(&source, halftone, &mut out),
        }
        Ok(out)
    }

    /// Returns this pixmap in one bit per colorant, passing rounding errors on to neighbors.
    ///
    /// This shows more detail than dots, but errors do not cross from one band of a page to the
    /// next, so use it on whole pages.
    ///
    /// # Errors
    ///
    /// Fails if the pixmap has alpha but its color space has no paper color.
    pub fn to_diffused_bitmap(&self) -> Result<Bitmap, PixmapError> {
        fn run<S: Sample>(source: &Pixmap, out: &mut Bitmap) {
            let (width, colorants) = (out.width as usize, out.colorants);
            // One unused pixel on each side takes the errors that leave the row.
            let mut errors = vec![0_i32; (width + 2) * colorants];
            let mut below = errors.clone();
            let rows = source.area().y0..source.area().y1;
            for (index, (y, bits)) in rows.zip(out.data.chunks_exact_mut(out.stride)).enumerate() {
                let Some(row) = source.row::<S>(y) else {
                    continue;
                };
                below.fill(0);
                // Changing direction on every row avoids slanted patterns.
                let forward = index % 2 == 0;
                for step in 0..width {
                    let x = if forward { step } else { width - 1 - step };
                    for colorant in 0..colorants {
                        let bit = x * colorants + colorant;
                        let at = bit + colorants;
                        let wanted = i32::from(row[bit].to_u16()) + errors[at] / 16;
                        let is_set = wanted > 32_767;
                        if is_set {
                            bits[bit / 8] |= 0x80 >> (bit % 8);
                        }
                        let error = wanted - if is_set { 65_535 } else { 0 };
                        let (ahead, behind) = if forward {
                            (at + colorants, at - colorants)
                        } else {
                            (at - colorants, at + colorants)
                        };
                        errors[ahead] += error * 7;
                        below[behind] += error * 3;
                        below[at] += error * 5;
                        below[ahead] += error;
                    }
                }
                std::mem::swap(&mut errors, &mut below);
            }
        }
        let source = self.without_alpha()?;
        let mut out = Bitmap::empty(&source);
        match source.format().depth {
            Depth::Eight => run::<u8>(&source, &mut out),
            Depth::Sixteen => run::<u16>(&source, &mut out),
        }
        Ok(out)
    }

    fn without_alpha(&self) -> Result<Cow<'_, Self>, PixmapError> {
        if self.has_alpha() {
            self.to_opaque().map(Cow::Owned)
        } else {
            Ok(Cow::Borrowed(self))
        }
    }
}

#[cfg(test)]
mod tests {
    use rupdf_color::ColorSpace;
    use rupdf_core::IntRect;

    use super::*;
    use crate::{PixelFormat, Samples};

    fn gray(width: i32, height: i32, value: u8) -> Pixmap {
        Pixmap::from_samples(
            IntRect::new(0, 0, width, height),
            PixelFormat::new(ColorSpace::device_gray()),
            width as usize,
            Samples::Eight(vec![value; (width * height) as usize]),
        )
        .expect("sizes match")
    }

    fn set(bitmap: &Bitmap) -> u32 {
        bitmap.data().iter().map(|byte| byte.count_ones()).sum()
    }

    #[test]
    fn patterns_keep_the_average_shade() {
        let screens = Halftone::screens(
            600.0,
            &[Screen {
                lines_per_inch: 85.0,
                angle: 45.0,
            }],
        );
        for halftone in [Halftone::ordered(), screens] {
            for value in [0_u8, 64, 128, 192, 255] {
                let image = gray(160, 160, value);
                let share = f64::from(set(&image.to_bitmap(&halftone).expect("gray"))) / 25_600.0;
                let want = f64::from(value) / 255.0;
                assert!((share - want).abs() < 0.03, "{value}: {share}");
            }
        }
    }

    #[test]
    fn the_smallest_bayer_pattern_is_spread_out() {
        // The darkest quarter of the thresholds falls on every other pixel of every other row.
        let bitmap = gray(16, 16, 63)
            .to_bitmap(&Halftone::ordered())
            .expect("gray");
        for y in 0..16 {
            for x in 0..16 {
                let expected = x % 2 == 0 && y % 2 == 0;
                assert_eq!(bitmap.bit(x, y, 0), Some(expected), "{x} {y}");
            }
        }
        assert_eq!(bitmap.bit(16, 0, 0), None);
    }

    #[test]
    fn diffusion_keeps_the_average_shade() {
        for value in [0_u8, 50, 128, 255] {
            let share = f64::from(set(&gray(64, 64, value)
                .to_diffused_bitmap()
                .expect("gray")))
                / 4096.0;
            assert!((share - f64::from(value) / 255.0).abs() < 0.02, "{value}");
        }
    }

    #[test]
    fn patterns_continue_across_bands() {
        let whole = gray(20, 20, 90)
            .to_bitmap(&Halftone::ordered())
            .expect("gray");
        let band = gray(20, 20, 90)
            .crop(IntRect::new(3, 5, 20, 20))
            .expect("inside")
            .to_bitmap(&Halftone::ordered())
            .expect("gray");
        for y in 0..15 {
            for x in 0..17 {
                assert_eq!(band.bit(x, y, 0), whole.bit(x + 3, y + 5, 0));
            }
        }
    }

    #[test]
    fn thresholds_are_checked() {
        assert!(Halftone::from_thresholds(2, 2, vec![0; 3]).is_none());
        assert!(Halftone::from_thresholds(0, 0, Vec::new()).is_none());
        assert!(Halftone::from_thresholds(2, 1, vec![0, 127]).is_some());
    }
}
