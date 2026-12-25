//! 8- and 16-bit samples behind one interface.

use rupdf_color::{Converter, ExtraChannels};
use rupdf_display::RasterSamples;

/// Bits per sample of a [`Pixmap`](crate::Pixmap).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Depth {
    /// 8 bits.
    #[default]
    Eight,
    /// 16 bits.
    Sixteen,
}

impl Depth {
    /// Returns the bytes one sample takes.
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::Eight => 1,
            Self::Sixteen => 2,
        }
    }
}

/// Sample storage of a [`Pixmap`](crate::Pixmap).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Samples {
    /// 8 bits per sample.
    Eight(Vec<u8>),
    /// 16 bits per sample, in native byte order.
    Sixteen(Vec<u16>),
}

impl Samples {
    pub(crate) fn zeroed(depth: Depth, len: usize) -> Self {
        match depth {
            Depth::Eight => Self::Eight(vec![0; len]),
            Depth::Sixteen => Self::Sixteen(vec![0; len]),
        }
    }

    /// Returns the bits per sample.
    #[must_use]
    pub const fn depth(&self) -> Depth {
        match self {
            Self::Eight(_) => Depth::Eight,
            Self::Sixteen(_) => Depth::Sixteen,
        }
    }

    /// Returns the number of samples.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Eight(samples) => samples.len(),
            Self::Sixteen(samples) => samples.len(),
        }
    }

    /// Returns `true` when there are no samples.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Makes room for `len` samples, all 0.
    pub(crate) fn reset(&mut self, len: usize) {
        match self {
            Self::Eight(samples) => {
                samples.clear();
                samples.resize(len, 0);
            }
            Self::Sixteen(samples) => {
                samples.clear();
                samples.resize(len, 0);
            }
        }
    }
}

/// Runs the same code for either depth, with the vector bound to a name.
macro_rules! with_samples {
    ($samples:expr, $name:ident => $body:expr) => {
        match $samples {
            $crate::sample::Samples::Eight($name) => $body,
            $crate::sample::Samples::Sixteen($name) => $body,
        }
    };
}
pub(crate) use with_samples;

/// A sample as a fraction from 0 to its largest value.
pub(crate) trait Sample: Copy + Default + PartialEq + Send + Sync + 'static {
    const MAX: Self;
    /// The largest sample as a number.
    const SCALE: f32;

    fn to_unit(self) -> f32;
    /// Rounds and clamps; NaN becomes 0.
    fn from_unit(value: f32) -> Self;
    fn from_u8(value: u8) -> Self;
    fn from_u16(value: u16) -> Self;
    /// A number that is not a fraction, such as the index of a table entry.
    fn from_index(value: u8) -> Self;
    fn store(samples: Vec<Self>) -> Samples;
    fn to_u16(self) -> u16;
    /// The rounded product of two fractions.
    fn mul(self, other: Self) -> Self;
    fn add(self, other: Self) -> Self;
    /// One minus this fraction.
    fn invert(self) -> Self;
    /// The samples if they have this depth, else an empty slice.
    fn of(samples: &Samples) -> &[Self];
    fn of_mut(samples: &mut Samples) -> &mut [Self];
    fn of_raster(samples: &RasterSamples) -> &[Self];
    fn convert(converter: &Converter, input: &[Self], output: &mut [Self], extra: ExtraChannels);
}

impl Sample for u8 {
    const MAX: Self = Self::MAX;
    const SCALE: f32 = 255.0;

    fn to_unit(self) -> f32 {
        f32::from(self) / 255.0
    }

    fn from_unit(value: f32) -> Self {
        // Float casts saturate and turn NaN into 0.
        (value * 255.0 + 0.5) as Self
    }

    fn from_u8(value: u8) -> Self {
        value
    }

    fn from_index(value: u8) -> Self {
        value
    }

    fn store(samples: Vec<Self>) -> Samples {
        Samples::Eight(samples)
    }

    fn from_u16(value: u16) -> Self {
        ((u32::from(value) * 255 + 32_767) / 65_535) as Self
    }

    fn to_u16(self) -> u16 {
        u16::from(self) * 257
    }

    fn mul(self, other: Self) -> Self {
        let product = u32::from(self) * u32::from(other) + 128;
        ((product + (product >> 8)) >> 8) as Self
    }

    fn add(self, other: Self) -> Self {
        self.saturating_add(other)
    }

    fn invert(self) -> Self {
        Self::MAX - self
    }

    fn of(samples: &Samples) -> &[Self] {
        match samples {
            Samples::Eight(samples) => samples,
            Samples::Sixteen(_) => &[],
        }
    }

    fn of_mut(samples: &mut Samples) -> &mut [Self] {
        match samples {
            Samples::Eight(samples) => samples,
            Samples::Sixteen(_) => &mut [],
        }
    }

    fn of_raster(samples: &RasterSamples) -> &[Self] {
        match samples {
            RasterSamples::Eight(samples) => samples,
            RasterSamples::Sixteen(_) => &[],
        }
    }

    fn convert(converter: &Converter, input: &[Self], output: &mut [Self], extra: ExtraChannels) {
        converter.convert_pixels_8(input, output, extra);
    }
}

impl Sample for u16 {
    const MAX: Self = Self::MAX;
    const SCALE: f32 = 65_535.0;

    fn to_unit(self) -> f32 {
        f32::from(self) / 65_535.0
    }

    fn from_unit(value: f32) -> Self {
        (value * 65_535.0 + 0.5) as Self
    }

    fn from_u8(value: u8) -> Self {
        Self::from(value) * 257
    }

    fn from_index(value: u8) -> Self {
        Self::from(value)
    }

    fn store(samples: Vec<Self>) -> Samples {
        Samples::Sixteen(samples)
    }

    fn from_u16(value: u16) -> Self {
        value
    }

    fn to_u16(self) -> u16 {
        self
    }

    fn mul(self, other: Self) -> Self {
        // The largest sum is 4,294,934,527, which still fits 32 bits.
        let product = u32::from(self) * u32::from(other) + 32_768;
        ((product + (product >> 16)) >> 16) as Self
    }

    fn add(self, other: Self) -> Self {
        self.saturating_add(other)
    }

    fn invert(self) -> Self {
        Self::MAX - self
    }

    fn of(samples: &Samples) -> &[Self] {
        match samples {
            Samples::Eight(_) => &[],
            Samples::Sixteen(samples) => samples,
        }
    }

    fn of_mut(samples: &mut Samples) -> &mut [Self] {
        match samples {
            Samples::Eight(_) => &mut [],
            Samples::Sixteen(samples) => samples,
        }
    }

    fn of_raster(samples: &RasterSamples) -> &[Self] {
        match samples {
            RasterSamples::Eight(_) => &[],
            RasterSamples::Sixteen(samples) => samples,
        }
    }

    fn convert(converter: &Converter, input: &[Self], output: &mut [Self], extra: ExtraChannels) {
        converter.convert_pixels_16(input, output, extra);
    }
}

/// Divides the first `colorants` samples of a pixel by its alpha, the sample after them.
pub(crate) fn unpremultiply<S: Sample>(pixel: &mut [S], colorants: usize) {
    let Some(&alpha) = pixel.get(colorants) else {
        return;
    };
    if alpha == S::MAX {
        return;
    }
    let scale = if alpha == S::default() {
        0.0
    } else {
        alpha.to_unit().recip()
    };
    for sample in &mut pixel[..colorants] {
        *sample = S::from_unit((sample.to_unit() * scale).min(1.0));
    }
}

/// Multiplies the first `colorants` samples of a pixel by its alpha, the sample after them.
pub(crate) fn premultiply<S: Sample>(pixel: &mut [S], colorants: usize) {
    let Some(&alpha) = pixel.get(colorants) else {
        return;
    };
    if alpha != S::MAX {
        for sample in &mut pixel[..colorants] {
            *sample = sample.mul(alpha);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn products_are_rounded_exactly() {
        for a in 0..=255_u8 {
            for b in 0..=255_u8 {
                let exact = (f64::from(a) * f64::from(b) / 255.0).round() as u8;
                assert_eq!(a.mul(b), exact, "{a} * {b}");
            }
        }
        assert_eq!(u16::MAX.mul(u16::MAX), u16::MAX);
        assert_eq!(Sample::mul(32_768_u16, u16::MAX), 32_768);
    }

    #[test]
    fn depths_convert_without_loss_from_8_bits() {
        for value in 0..=255_u8 {
            assert_eq!(u8::from_u16(value.to_u16()), value);
            assert_eq!(u8::from_unit(value.to_unit()), value);
        }
        assert_eq!(u8::from_unit(f32::NAN), 0);
        assert_eq!(u8::from_unit(7.0), 255);
    }

    #[test]
    fn premultiplying_round_trips_opaque_and_clear_pixels() {
        let mut pixel = [10_u8, 200, 255];
        premultiply(&mut pixel, 2);
        unpremultiply(&mut pixel, 2);
        assert_eq!(pixel, [10, 200, 255]);
        let mut clear = [10_u8, 200, 0];
        premultiply(&mut clear, 2);
        assert_eq!(clear, [0, 0, 0]);
        unpremultiply(&mut clear, 2);
        assert_eq!(clear, [0, 0, 0]);
    }
}
