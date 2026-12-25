//! Color conversion and sample formats of JPEG XR (T.832 clause 9.10).

use super::header::{ImageHeader, OutputColor, OutputDepth, PlaneHeader};
use super::plane::{Grid, Plane};
use crate::CodecError;
use crate::image::bytes::{half_to_f32, linear_to_srgb};
use crate::image::{AlphaMode, ImageData, SampleModel};

/// What [`compose`] needs besides the planes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Target {
    pub(super) premultiplied: bool,
    /// Whether fixed-point and floating-point colors, which are linear, become sRGB. This is
    /// not wanted when an ICC profile describes them.
    pub(super) to_srgb: bool,
    pub(super) limit: usize,
}

/// A decoded plane with the header fields that explain its samples.
#[derive(Debug, Clone, Copy)]
pub(super) struct Decoded<'a> {
    pub(super) header: &'a ImageHeader,
    pub(super) plane_header: &'a PlaneHeader,
    pub(super) plane: &'a Plane,
}

/// The color model of a decoded image.
pub(super) fn model(header: &ImageHeader, plane: &PlaneHeader) -> SampleModel {
    match header.color {
        OutputColor::Gray => SampleModel::Gray,
        OutputColor::Cmyk | OutputColor::CmykDirect => SampleModel::Cmyk,
        // Annex C.2 gives these meanings to channels that no profile describes.
        OutputColor::NComponent => match plane.components {
            1 => SampleModel::Gray,
            3 => SampleModel::Rgb,
            4 => SampleModel::Cmyk,
            n => SampleModel::Other(n as u8),
        },
        _ => SampleModel::Rgb,
    }
}

/// Bits per sample of a decoded image.
pub(super) fn bits(header: &ImageHeader, has_alpha: bool) -> u8 {
    match header.depth {
        OutputDepth::Bit1White1 | OutputDepth::Bit1Black1
            if header.color == OutputColor::Gray && !has_alpha =>
        {
            1
        }
        OutputDepth::Bit1White1
        | OutputDepth::Bit1Black1
        | OutputDepth::U8
        | OutputDepth::Rgb555
        | OutputDepth::Rgb565
            if header.color != OutputColor::Rgbe =>
        {
            8
        }
        _ => 16,
    }
}

/// Builds the finished image from the reconstructed planes.
pub(super) fn compose(
    colors: Decoded<'_>,
    alpha: Option<Decoded<'_>>,
    target: Target,
) -> Result<ImageData, CodecError> {
    let header = colors.header;
    let bits = bits(header, alpha.is_some());
    let mode = match alpha {
        None => AlphaMode::None,
        Some(_) if target.premultiplied => AlphaMode::Premultiplied,
        Some(_) => AlphaMode::Straight,
    };
    let mut image = ImageData::new(
        header.width,
        header.height,
        bits,
        model(header, colors.plane_header),
        mode,
        target.limit,
    )?;

    let color_format = Format::new(colors, header.color, target.to_srgb);
    let alpha_format = alpha.map(|alpha| {
        // An alpha plane is coded like a gray image, and is never gamma coded.
        Format::new(alpha, OutputColor::Gray, false)
    });
    let sources: Vec<Source<'_>> = colors
        .plane
        .components
        .iter()
        .map(|component| Source::new(&component.high, &colors.plane.components[0].high))
        .collect();
    let alpha_source = alpha.map(|alpha| {
        let grid = &alpha.plane.components[0].high;
        (Source::new(grid, grid), alpha.header.left, alpha.header.top)
    });

    let channels = image.samples_per_pixel();
    let color_channels = image.model.components();
    let mut pixel = vec![0_i64; sources.len().max(4)];
    let mut row = vec![0_u16; header.width as usize * channels];
    let stride = image.stride;
    for (y, out) in image.data.chunks_exact_mut(stride).enumerate() {
        for (x, samples) in row.chunks_exact_mut(channels).enumerate() {
            for (value, source) in pixel.iter_mut().zip(&sources) {
                *value = i64::from(source.at(x + header.left, y + header.top));
            }
            color_format.colors(&mut pixel, &mut samples[..color_channels]);
            if let (Some((source, left, top)), Some(format), Some(sample)) =
                (&alpha_source, &alpha_format, samples.last_mut())
            {
                *sample = format.sample(i64::from(source.at(x + left, y + top)), 0);
            }
        }
        match bits {
            1 => {
                for (byte, samples) in out.iter_mut().zip(row.chunks(8)) {
                    *byte = samples.iter().enumerate().fold(0, |byte, (i, &sample)| {
                        byte | u8::from(sample != 0) << (7 - i)
                    });
                }
            }
            8 => {
                for (byte, &sample) in out.iter_mut().zip(&row) {
                    *byte = (sample >> 8) as u8;
                }
            }
            _ => {
                for (bytes, sample) in out.as_chunks_mut::<2>().0.iter_mut().zip(&row) {
                    bytes.copy_from_slice(&sample.to_be_bytes());
                }
            }
        }
    }
    Ok(image)
}

/// Samples of one component, read at the size of the first component.
struct Source<'a> {
    grid: &'a Grid,
    half_width: bool,
    half_height: bool,
}

impl<'a> Source<'a> {
    fn new(grid: &'a Grid, full: &Grid) -> Self {
        Self {
            grid,
            half_width: grid.width < full.width,
            half_height: grid.height < full.height,
        }
    }

    /// The sample at (`x`, `y`). Subsampled chroma lies between luma samples, and is blended
    /// from the four nearest ones.
    fn at(&self, x: usize, y: usize) -> i32 {
        let value = |x: usize, y: usize| self.grid.data[y * self.grid.width + x].0;
        // Two positions and the weight of the second, in quarters.
        let split = |at: usize, half: bool, size: usize| {
            if !half {
                (at, at, 0)
            } else if at % 2 == 0 {
                (at / 2, (at / 2).saturating_sub(1), 1)
            } else {
                (at / 2, (at / 2 + 1).min(size - 1), 1)
            }
        };
        if !self.half_width {
            // Vertical subsampling never comes alone.
            return value(x, y);
        }
        let (x0, x1, across) = split(x, self.half_width, self.grid.width);
        let (y0, y1, down) = split(y, self.half_height, self.grid.height);
        let row =
            |y: usize| i64::from(value(x0, y)) * (4 - across) + i64::from(value(x1, y)) * across;
        ((row(y0) * (4 - down) + row(y1) * down + 8) >> 4) as i32
    }
}

/// How to turn plane values into samples.
struct Format {
    color: OutputColor,
    depth: OutputDepth,
    yuvk: bool,
    single: bool,
    bias: i64,
    round: i64,
    shift: u32,
    shift_bits: u32,
    len_mantissa: u32,
    exp_bias: i32,
    to_srgb: bool,
}

impl Format {
    fn new(source: Decoded<'_>, color: OutputColor, to_srgb: bool) -> Self {
        let depth = source.header.depth;
        let header = source.plane_header;
        // AddBias
        let bias = match depth {
            _ if color == OutputColor::Rgbe => 0,
            OutputDepth::Rgb555 => 1 << 4,
            OutputDepth::Rgb565 => 1 << 5,
            OutputDepth::U8 => 1 << 7,
            OutputDepth::Rgb101010 => 1 << 9,
            OutputDepth::U16 => (1 << 15) >> header.shift_bits,
            _ => 0,
        };
        // ComputeScaling
        let shift = if header.scaled { 3 } else { 0 };
        let round = match depth {
            _ if !header.scaled => 0,
            OutputDepth::Bit1White1 | OutputDepth::Bit1Black1 | OutputDepth::U16 => 4,
            _ => 3,
        };
        Self {
            color,
            depth,
            yuvk: header.components == 4,
            single: header.components == 1,
            bias: bias << shift,
            round,
            shift,
            shift_bits: header.shift_bits,
            len_mantissa: header.len_mantissa,
            exp_bias: header.exp_bias,
            to_srgb,
        }
    }

    /// Converts the plane values of one pixel, which are overwritten, to 16-bit samples.
    fn colors(&self, plane: &mut [i64], out: &mut [u16]) {
        match self.color {
            OutputColor::Gray | OutputColor::NComponent => {}
            OutputColor::Cmyk if self.yuvk => {
                // InvColorFmtConvert3
                let [y, u, v, k] = [plane[0], plane[1], plane[2], plane[3]];
                let black = k + (y >> 1);
                let magenta = black - y - (u >> 1);
                let cyan = u + magenta + (v >> 1);
                let half = self.bias >> 1;
                let ink = [cyan, magenta, cyan - v];
                for (sample, value) in out.iter_mut().zip(ink) {
                    *sample = self.finish(value + half, 0);
                }
                out[3] = self.finish(black - half, 0);
                return;
            }
            OutputColor::Cmyk | OutputColor::CmykDirect => {
                // InvColorFmtConvert4
                let [k, c, m, y] = [plane[0], plane[1], plane[2], plane[3]];
                plane[..4].copy_from_slice(&[c, m, y, k]);
            }
            OutputColor::Rgb | OutputColor::Rgbe if self.single => {
                plane[1] = plane[0];
                plane[2] = plane[0];
            }
            OutputColor::Rgb | OutputColor::Rgbe => {
                // InvColorFmtConvert2. The packed formats may store red and blue in either
                // order, but these are always the real colors.
                let t = -plane[1];
                let green = plane[0] - (t >> 1);
                let red = t + green - ((plane[2] + 1) >> 1);
                let blue = plane[2] + red;
                plane[..3].copy_from_slice(&[red, green, blue]);
            }
            OutputColor::Yuv420 | OutputColor::Yuv422 | OutputColor::Yuv444 => {
                if self.single {
                    plane[1] = 0;
                    plane[2] = 0;
                }
                let mut ycc = [0.0; 3];
                for (i, value) in ycc.iter_mut().enumerate() {
                    *value = f64::from(self.sample(plane[i], i));
                }
                // shortcut: always full-range BT.601, read PTM_COLOR_INFO if files need others
                let [y, cb, cr] = [ycc[0], ycc[1] - 32_896.0, ycc[2] - 32_896.0];
                out[0] = (y + 1.402 * cr + 0.5) as u16;
                out[1] = (y - 0.344_136 * cb - 0.714_136 * cr + 0.5) as u16;
                out[2] = (y + 1.772 * cb + 0.5) as u16;
                return;
            }
        }
        for (i, (sample, &value)) in out.iter_mut().zip(plane.iter()).enumerate() {
            *sample = self.sample(value, i);
        }
    }

    /// Converts one value, before its bias, to a 16-bit sample of component `i`.
    fn sample(&self, value: i64, i: usize) -> u16 {
        self.finish(value + self.bias, i)
    }

    /// Scales, clips and widens one value.
    fn finish(&self, value: i64, i: usize) -> u16 {
        // In 5-6-5 pixels, red and blue are stored with one bit more than they keep.
        let narrow = self.depth == OutputDepth::Rgb565 && i != 1;
        let value = (value + self.round) >> (self.shift + u32::from(narrow));
        let widen = |max: i64| (value.clamp(0, max) * 65_535 / max) as u16;
        if self.color == OutputColor::Rgbe {
            return self.linear(rgbe(value));
        }
        match self.depth {
            OutputDepth::Bit1White1 | OutputDepth::Bit1Black1 => widen(1),
            OutputDepth::U8 => widen(255),
            OutputDepth::U16 => (value << self.shift_bits).clamp(0, 65_535) as u16,
            OutputDepth::Rgb555 => widen(31),
            OutputDepth::Rgb565 if narrow => widen(31),
            OutputDepth::Rgb565 => widen(63),
            OutputDepth::Rgb101010 => widen(1023),
            OutputDepth::S16 if self.is_yuv() => {
                ((value << self.shift_bits) + 32_768).clamp(0, 65_535) as u16
            }
            // One is 2^13 in 16-bit fixed point, and 2^24 in 32-bit.
            OutputDepth::S16 => self.linear((value << self.shift_bits) as f32 / 8192.0),
            OutputDepth::S32 => self.linear((value << self.shift_bits) as f32 / 16_777_216.0),
            OutputDepth::F16 => {
                let size = half_to_f32(value.unsigned_abs().min(0x7fff) as u16);
                self.linear(if value < 0 { -size } else { size })
            }
            OutputDepth::F32 => self.linear(self.float(value)),
        }
    }

    fn is_yuv(&self) -> bool {
        matches!(
            self.color,
            OutputColor::Yuv420 | OutputColor::Yuv422 | OutputColor::Yuv444
        )
    }

    /// `PostScalingFl` for 32-bit floating point.
    fn float(&self, value: i64) -> f32 {
        let size = value.unsigned_abs();
        let one = 1_u64 << self.len_mantissa;
        let exponent = (size >> self.len_mantissa) as i32;
        let mantissa = size & (one - 1);
        // An exponent of 0 marks numbers without the leading 1, as in IEEE 754.
        let (mantissa, exponent) = if exponent == 0 {
            (mantissa, 1)
        } else {
            (mantissa | one, exponent)
        };
        let power = exponent.saturating_sub(self.exp_bias).clamp(-300, 300);
        let size = mantissa as f64 / one as f64 * f64::from(power).exp2();
        (if value < 0 { -size } else { size }) as f32
    }

    /// Converts a linear value, where 1 is white, to a sample.
    fn linear(&self, value: f32) -> u16 {
        let colors = matches!(
            self.color,
            OutputColor::Gray | OutputColor::Rgb | OutputColor::Rgbe
        );
        if self.to_srgb && colors {
            linear_to_srgb(value)
        } else {
            // The conversion to an integer turns NaN into 0 and clips the rest.
            (value * 65_535.0 + 0.5) as u16
        }
    }
}

/// The value of one color of an RGBE pixel. The shared exponent only matters for storage, so
/// this skips `PostScalingF2` and reads the exponent of each color itself.
fn rgbe(value: i64) -> f32 {
    if value <= 0 {
        return 0.0;
    }
    let (mantissa, exponent) = if value >> 7 > 1 {
        ((value & 0x7f) + 128, value >> 7)
    } else {
        (value, 1)
    };
    // A mantissa of 128 with an exponent of 129 is 1.
    mantissa as f32 * (exponent.min(255) as f32 - 136.0).exp2()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(color: OutputColor, depth: OutputDepth) -> Format {
        Format {
            color,
            depth,
            yuvk: false,
            single: false,
            bias: 0,
            round: 0,
            shift: 0,
            shift_bits: 0,
            len_mantissa: 13,
            exp_bias: 4,
            to_srgb: false,
        }
    }

    #[test]
    fn short_floats() {
        let format = format(OutputColor::Gray, OutputDepth::F32);
        // Exponent 4 is the bias, so the value is 1.5 times 2^0.
        assert_eq!(format.float(4 << 13 | 1 << 12), 1.5);
        assert_eq!(format.float(-(3 << 13)), -0.5);
        assert_eq!(format.float(0), 0.0);
    }

    #[test]
    fn reversible_color_conversion() {
        // Forward conversion of clause D.3.2.
        let (r, g, b) = (10_i64, 200, 33);
        let v = b - r;
        let t = r - g + ((v + 1) >> 1);
        let mut plane = [g + (t >> 1), -t, v, 0];
        let mut out = [0; 3];
        format(OutputColor::Rgb, OutputDepth::U8).colors(&mut plane, &mut out);
        assert_eq!(out.map(|sample| sample >> 8), [10, 200, 33]);
    }

    #[test]
    fn upsampling_keeps_flat_areas_flat() {
        let mut chroma = Grid::new(8, 8);
        chroma.data.fill(std::num::Wrapping(-5));
        let source = Source::new(&chroma, &Grid::new(16, 16));
        for at in 0..16 {
            assert_eq!(source.at(at, 15 - at), -5);
        }
    }

    #[test]
    fn extreme_values_are_clipped() {
        let format = format(OutputColor::Gray, OutputDepth::U8);
        assert_eq!(format.sample(i64::from(i32::MIN), 0), 0);
        assert_eq!(format.sample(i64::from(i32::MAX), 0), 65_535);
    }
}
