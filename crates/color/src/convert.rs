//! Conversion between any two color spaces, one color or whole rows at a time.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

use rupdf_core::Cache;

use crate::error::ColorError;
use crate::math::{
    Axis, D50, Mat3, Xyz, clean, copy, grid_axes, mul, mul_vec, narrow, simplex, widen, with_buffer,
};
use crate::params::{BlackPoint, ColorParams, RenderingIntent};
use crate::space::{ColorSpace, ColorSpaceKind, MAX_NESTING, Marking, Polarity};

/// Memory the converters made by [`Converter::new`] may take together.
const SHARED_CACHE_BYTES: usize = 64 << 20;
/// Grid points per axis for three and four components.
const GRID_POINTS: [usize; 2] = [33, 17];
/// Entries of the tables from light to device values.
const ENCODE_STEPS: usize = 4096;
/// Colors a row conversion remembers when it has no table.
const MEMO_SLOTS: usize = 1024;

/// Colorants that rows carry after the color components, such as alpha.
///
/// They are copied unchanged. Missing ones are filled with the largest value, which
/// means opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtraChannels {
    /// Extra channels of each source pixel.
    pub source: usize,
    /// Extra channels of each destination pixel.
    pub destination: usize,
}

/// Converts colors from one space to another.
///
/// Cheap to clone and safe to use from many threads. Lookup tables are filled on first
/// use, and the result never depends on which thread or call filled them.
#[derive(Clone)]
pub struct Converter(Arc<Link>);

/// Identifies a converter. Overprinting does not affect values, so it is left out.
type Key = ([u8; 32], [u8; 32], RenderingIntent, BlackPoint);

/// Keeps converters for reuse, up to a limit in bytes.
pub struct ConverterCache(Cache<Key, Link>);

impl ConverterCache {
    /// Creates a cache that keeps converters taking at most `max_bytes` together.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self(Cache::new(max_bytes))
    }

    /// Returns the converter for these spaces, making it if needed.
    ///
    /// # Errors
    ///
    /// Returns [`ColorError::NestingTooDeep`] when a space is based on more than eight
    /// levels of other spaces.
    pub fn converter(
        &self,
        from: &ColorSpace,
        to: &ColorSpace,
        params: ColorParams,
    ) -> Result<Converter, ColorError> {
        let key = (from.id(), to.id(), params.intent, params.black_point);
        if let Some(link) = self.0.get(&key) {
            return Ok(Converter(link));
        }
        let link = Link::new(from, to, params)?;
        let cost = link.cost();
        Ok(Converter(self.0.insert(key, Arc::new(link), cost)))
    }
}

impl fmt::Debug for ConverterCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConverterCache").finish_non_exhaustive()
    }
}

impl fmt::Debug for Converter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Converter")
            .field("from", &self.0.from)
            .field("to", &self.0.to)
            .finish_non_exhaustive()
    }
}

impl Converter {
    /// Returns a converter, reusing a recent one from a cache shared by the process.
    ///
    /// Use a [`ConverterCache`] to choose the memory limit.
    ///
    /// # Errors
    ///
    /// Returns [`ColorError::NestingTooDeep`] when a space is based on more than eight
    /// levels of other spaces.
    pub fn new(
        from: &ColorSpace,
        to: &ColorSpace,
        params: ColorParams,
    ) -> Result<Self, ColorError> {
        static SHARED: LazyLock<ConverterCache> =
            LazyLock::new(|| ConverterCache::new(SHARED_CACHE_BYTES));
        SHARED.converter(from, to, params)
    }

    /// The space colors come from.
    #[must_use]
    pub fn source(&self) -> &ColorSpace {
        &self.0.from
    }

    /// The space colors are converted to.
    #[must_use]
    pub fn destination(&self) -> &ColorSpace {
        &self.0.to
    }

    /// Converts one color.
    ///
    /// Values out of range are clamped, NaN becomes the lowest value, and missing input
    /// counts as 0. Output beyond the destination's components is left alone.
    pub fn convert(&self, input: &[f32], output: &mut [f32]) {
        let link = &*self.0;
        with_buffer(link.from.components(), |color| {
            link.from.clean_input(input, color);
            match output.get_mut(..link.to.components()) {
                Some(exact) => link.eval(color, exact),
                None => with_buffer(link.to.components(), |all| {
                    link.eval(color, all);
                    copy(output, all);
                }),
            }
        });
    }

    /// Converts interleaved 8-bit pixels.
    ///
    /// Sample 0 is the lowest value of a component and 255 the highest, as
    /// [`ColorSpace::component_range`] gives them; an index is used as it is. Stops at
    /// the end of the shorter slice.
    pub fn convert_samples_8(&self, input: &[u8], output: &mut [u8]) {
        self.convert_pixels_8(input, output, ExtraChannels::default());
    }

    /// As [`Self::convert_samples_8`], for pixels that carry alpha or other channels.
    ///
    /// Alpha must be straight, not premultiplied.
    pub fn convert_pixels_8(&self, input: &[u8], output: &mut [u8], extra: ExtraChannels) {
        let link = &*self.0;
        let rows = Rows::new(link, extra);
        if link.is_plain() {
            rows.each(input, output, |color, out| link.move_samples(color, out));
        } else if link.from.components() == 1 {
            let table = link.byte_table();
            let width = link.to.components();
            rows.each(input, output, |color, out| {
                let start = color.first().map_or(0, |v| usize::from(*v)) * width;
                if let Some(entry) = table.get(start..start + width) {
                    out.copy_from_slice(entry);
                }
            });
        } else if let Some(shaper) = link.shaper() {
            rows.each(input, output, |color, out| shaper.convert(color, out));
        } else {
            link.convert_rows(&rows, input, output);
        }
    }

    /// Converts interleaved 16-bit pixels in native byte order.
    ///
    /// Works as [`Self::convert_samples_8`], with 65535 as the highest value.
    pub fn convert_samples_16(&self, input: &[u16], output: &mut [u16]) {
        self.convert_pixels_16(input, output, ExtraChannels::default());
    }

    /// As [`Self::convert_samples_16`], for pixels that carry alpha or other channels.
    ///
    /// Alpha must be straight, not premultiplied.
    pub fn convert_pixels_16(&self, input: &[u16], output: &mut [u16], extra: ExtraChannels) {
        let link = &*self.0;
        let rows = Rows::new(link, extra);
        if link.is_plain() {
            rows.each(input, output, |color, out| link.move_samples(color, out));
        } else {
            link.convert_rows(&rows, input, output);
        }
    }
}

/// How a color gets from one space to the other.
enum Plan {
    Copy,
    /// RGB to BGR or back.
    Reverse,
    GrayToRgb,
    GrayToCmyk,
    /// The colorant `All`: the same amount of every ink, or of darkness.
    Registration(Polarity),
    /// The colorant `None`: no ink at all.
    Paper,
    /// Look up the base color, then convert that.
    Palette(Box<Link>),
    /// Run the tint transform, then convert the alternate color.
    Tint(Box<Link>),
    /// Through D50 XYZ, scaled and shifted for the white and black points.
    Connect {
        intent: RenderingIntent,
        scale: Xyz,
        offset: Xyz,
    },
}

/// A conversion and its lookup tables.
struct Link {
    from: ColorSpace,
    to: ColorSpace,
    plan: Plan,
    byte_table: OnceLock<Box<[u8]>>,
    shaper: OnceLock<Option<Shaper>>,
    grid: OnceLock<Option<Grid>>,
}

impl Link {
    fn new(from: &ColorSpace, to: &ColorSpace, params: ColorParams) -> Result<Self, ColorError> {
        if from.depth() > MAX_NESTING || to.depth() > MAX_NESTING {
            return Err(ColorError::NestingTooDeep);
        }
        Ok(Self {
            from: from.clone(),
            to: to.clone(),
            plan: Self::plan(from, to, params)?,
            byte_table: OnceLock::new(),
            shaper: OnceLock::new(),
            grid: OnceLock::new(),
        })
    }

    fn plan(from: &ColorSpace, to: &ColorSpace, params: ColorParams) -> Result<Plan, ColorError> {
        use ColorSpaceKind::{Bgr, Cmyk, DeviceN, Gray, Indexed, Rgb, Separation};
        if from == to {
            return Ok(Plan::Copy);
        }
        match (from.kind(), to.kind()) {
            (Rgb, Bgr) | (Bgr, Rgb) => return Ok(Plan::Reverse),
            (Gray, Rgb | Bgr) => return Ok(Plan::GrayToRgb),
            (Gray, Cmyk) => return Ok(Plan::GrayToCmyk),
            _ => {}
        }
        match (from.marking(), to.polarity()) {
            (Marking::Nothing, _) => return Ok(Plan::Paper),
            (Marking::Registration, Some(polarity)) => return Ok(Plan::Registration(polarity)),
            _ => {}
        }
        if let Some(base) = from.base() {
            // Going on from the base keeps, for example, CMYK inks exactly as given.
            let next = Box::new(Self::new(base, to, params)?);
            match from.kind() {
                Indexed => return Ok(Plan::Palette(next)),
                Separation | DeviceN => return Ok(Plan::Tint(next)),
                _ => {}
            }
        }
        Ok(connect(from, to, params))
    }

    /// Converts clean values; both slices have exactly the components of their space.
    fn eval(&self, input: &[f32], out: &mut [f32]) {
        let first = input.first().copied().unwrap_or(0.0);
        match &self.plan {
            Plan::Copy => copy(out, input),
            Plan::Reverse => {
                for (o, v) in out.iter_mut().zip(input.iter().rev()) {
                    *o = *v;
                }
            }
            Plan::GrayToRgb | Plan::Registration(Polarity::Subtractive) => out.fill(first),
            Plan::GrayToCmyk => copy(out, &[0.0, 0.0, 0.0, 1.0 - first]),
            Plan::Registration(Polarity::Additive) => out.fill(1.0 - first),
            Plan::Paper => {
                self.to
                    .from_xyz(D50, RenderingIntent::RelativeColorimetric, out);
            }
            Plan::Palette(next) => with_buffer(next.from.components(), |entry| {
                self.from.palette_entry(first, entry);
                next.eval(entry, out);
            }),
            Plan::Tint(next) => with_buffer(next.from.components(), |alternate| {
                self.from.eval_tint(input, alternate);
                next.eval(alternate, out);
            }),
            Plan::Connect {
                intent,
                scale,
                offset,
            } => {
                let xyz = self.from.to_xyz(input, *intent);
                self.to.from_xyz(adjust(xyz, scale, offset), *intent, out);
            }
        }
    }

    /// Whether samples only have to be moved.
    fn is_plain(&self) -> bool {
        matches!(self.plan, Plan::Copy | Plan::Reverse | Plan::GrayToRgb)
    }

    fn move_samples<S: Sample>(&self, color: &[S], out: &mut [S]) {
        match self.plan {
            Plan::Reverse => {
                for (o, v) in out.iter_mut().zip(color.iter().rev()) {
                    *o = *v;
                }
            }
            Plan::GrayToRgb => out.fill(color.first().copied().unwrap_or_default()),
            _ => out.copy_from_slice(color),
        }
    }

    /// The results for all 256 samples of a one-component source.
    fn byte_table(&self) -> &[u8] {
        self.byte_table.get_or_init(|| {
            let codec = Codec::new(self);
            let width = self.to.components();
            let mut table = vec![0; 256 * width].into_boxed_slice();
            for (sample, out) in (0..=255_u8).zip(table.chunks_exact_mut(width)) {
                codec.convert(self, &[sample], out);
            }
            table
        })
    }

    fn shaper(&self) -> Option<&Shaper> {
        self.shaper.get_or_init(|| Shaper::new(self)).as_ref()
    }

    /// The interpolation grid, for smooth conversions of three or four components.
    fn grid(&self) -> Option<&Grid> {
        self.grid.get_or_init(|| Grid::new(self)).as_ref()
    }

    /// Converts rows through the grid, or color by color when there is none.
    fn convert_rows<S: Sample>(&self, rows: &Rows, input: &[S], output: &mut [S]) {
        let codec = Codec::new(self);
        if let Some(grid) = self.grid() {
            rows.each(input, output, |color, out| {
                let mut unit = [0.0; 4];
                for (u, sample) in unit.iter_mut().zip(color) {
                    *u = sample.to_f32() / S::MAX;
                }
                let result = grid.eval(self, &unit);
                for (o, v) in out.iter_mut().zip(result) {
                    *o = S::from_f32(v * S::MAX);
                }
            });
            return;
        }
        let pixels = input.len() / rows.source.max(1);
        let mut memo = Memo::new(self, pixels);
        rows.each(input, output, |color, out| {
            memo.convert(color, out, |color, out| codec.convert(self, color, out));
        });
    }

    /// Bytes this may take once every table is filled.
    fn cost(&self) -> usize {
        let tables = match self.from.components() {
            1 => 256 * self.to.components(),
            // The grid for 4 components is the larger one.
            3 | 4 => {
                GRID_POINTS[1].pow(4) * size_of::<AtomicU64>() + 3 * ENCODE_STEPS * size_of::<f32>()
            }
            _ => 0,
        };
        let next = match &self.plan {
            Plan::Palette(next) | Plan::Tint(next) => next.cost(),
            _ => 0,
        };
        self.from
            .cost()
            .saturating_add(self.to.cost())
            .saturating_add(tables)
            .saturating_add(next)
    }
}

/// Plans a conversion through XYZ, with white and black points matched as asked.
fn connect(from: &ColorSpace, to: &ColorSpace, params: ColorParams) -> Plan {
    let intent = params.intent;
    let mut scale = [1.0; 3];
    let mut offset = [0.0; 3];
    if intent == RenderingIntent::AbsoluteColorimetric {
        let (source, target) = (from.media_white(), to.media_white());
        scale = std::array::from_fn(|i| source[i] / target[i]);
    } else if params.black_point == BlackPoint::On {
        // ISO 18619: a straight line in XYZ that keeps white and moves black.
        let source = from.black_luminance(intent);
        let target = to.black_luminance(intent);
        let factor = (1.0 - target) / (1.0 - source);
        if factor.is_finite() {
            scale = [factor; 3];
            offset = D50.map(|w| w * (1.0 - factor));
        }
    }
    Plan::Connect {
        intent,
        scale,
        offset,
    }
}

fn adjust(xyz: Xyz, scale: &Xyz, offset: &Xyz) -> Xyz {
    std::array::from_fn(|i| xyz[i] * scale[i] + offset[i])
}

/// An 8- or 16-bit sample.
trait Sample: Copy + Default + PartialEq {
    const MAX: f32;
    fn to_f32(self) -> f32;
    /// Rounds and saturates; NaN becomes 0.
    fn from_f32(value: f32) -> Self;
    fn to_index(self) -> usize;
}

impl Sample for u8 {
    const MAX: f32 = 255.0;

    fn to_f32(self) -> f32 {
        f32::from(self)
    }

    fn from_f32(value: f32) -> Self {
        (value + 0.5) as Self
    }

    fn to_index(self) -> usize {
        usize::from(self)
    }
}

impl Sample for u16 {
    const MAX: f32 = 65535.0;

    fn to_f32(self) -> f32 {
        f32::from(self)
    }

    fn from_f32(value: f32) -> Self {
        (value + 0.5) as Self
    }

    fn to_index(self) -> usize {
        usize::from(self)
    }
}

/// How the pixels of a row are laid out.
struct Rows {
    /// Color components and total channels of a source pixel.
    source_colors: usize,
    source: usize,
    /// The same for a destination pixel.
    target_colors: usize,
    target: usize,
}

impl Rows {
    fn new(link: &Link, extra: ExtraChannels) -> Self {
        let (source_colors, target_colors) = (link.from.components(), link.to.components());
        Self {
            source_colors,
            source: source_colors.saturating_add(extra.source),
            target_colors,
            target: target_colors.saturating_add(extra.destination),
        }
    }

    /// Calls `convert` with the color part of every pixel and copies the other channels.
    fn each<S: Sample>(
        &self,
        input: &[S],
        output: &mut [S],
        mut convert: impl FnMut(&[S], &mut [S]),
    ) {
        // Every space has at least one component, so no chunk is empty.
        let pixels = input
            .chunks_exact(self.source)
            .zip(output.chunks_exact_mut(self.target));
        for (from, to) in pixels {
            let (color, extra) = from.split_at(self.source_colors);
            let (out, extra_out) = to.split_at_mut(self.target_colors);
            convert(color, out);
            for (i, o) in extra_out.iter_mut().enumerate() {
                *o = extra.get(i).copied().unwrap_or(S::from_f32(S::MAX));
            }
        }
    }
}

/// Maps samples to component values and back.
struct Codec {
    source: Vec<(f32, f32)>,
    target: Vec<(f32, f32)>,
    source_is_index: bool,
    target_is_index: bool,
}

impl Codec {
    fn new(link: &Link) -> Self {
        let ranges = |space: &ColorSpace| -> Vec<(f32, f32)> {
            (0..space.components())
                .map(|c| space.component_range(c))
                .collect()
        };
        Self {
            source: ranges(&link.from),
            target: ranges(&link.to),
            source_is_index: link.from.kind() == ColorSpaceKind::Indexed,
            target_is_index: link.to.kind() == ColorSpaceKind::Indexed,
        }
    }

    /// Converts one color exactly.
    fn convert<S: Sample>(&self, link: &Link, color: &[S], out: &mut [S]) {
        with_buffer(self.source.len(), |input| {
            for ((value, sample), (lo, hi)) in input.iter_mut().zip(color).zip(&self.source) {
                *value = if self.source_is_index {
                    sample.to_f32()
                } else {
                    lo + (hi - lo) * (sample.to_f32() / S::MAX)
                };
            }
            with_buffer(self.target.len(), |result| {
                link.eval(input, result);
                for ((sample, value), (lo, hi)) in out.iter_mut().zip(result).zip(&self.target) {
                    *sample = S::from_f32(if self.target_is_index {
                        *value
                    } else {
                        (*value - lo) / (hi - lo) * S::MAX
                    });
                }
            });
        });
    }
}

/// Remembers recent colors, because most graphics use few of them.
struct Memo<S> {
    slots: usize,
    source: usize,
    target: usize,
    keys: Vec<S>,
    values: Vec<S>,
    filled: Vec<bool>,
}

impl<S: Sample> Memo<S> {
    fn new(link: &Link, pixels: usize) -> Self {
        let slots = pixels.clamp(1, MEMO_SLOTS).next_power_of_two();
        let (source, target) = (link.from.components(), link.to.components());
        Self {
            slots,
            source,
            target,
            keys: vec![S::default(); slots * source],
            values: vec![S::default(); slots * target],
            filled: vec![false; slots],
        }
    }

    fn convert(&mut self, color: &[S], out: &mut [S], exact: impl FnOnce(&[S], &mut [S])) {
        let hash = color.iter().fold(0_usize, |hash, sample| {
            hash.wrapping_mul(31).wrapping_add(sample.to_index())
        });
        let slot = (hash ^ (hash >> 10)) & (self.slots - 1);
        let key = &mut self.keys[slot * self.source..][..self.source];
        let value = &mut self.values[slot * self.target..][..self.target];
        if !self.filled[slot] || *key != *color {
            exact(color, value);
            key.copy_from_slice(color);
            self.filled[slot] = true;
        }
        out.copy_from_slice(value);
    }
}

/// The last step to a space made of curves and a matrix, with the curves tabulated.
struct Encoder {
    matrix: Mat3,
    offset: [f32; 3],
    /// Device values by the square root of light, which spreads out the dark end.
    tables: [Vec<f32>; 3],
    order: [usize; 3],
}

impl Encoder {
    /// `to_xyz` turns the input of [`Self::eval`] into XYZ, to which `offset` is added.
    fn new(target: &ColorSpace, to_xyz: &Mat3, offset: &Xyz) -> Option<Self> {
        let model = target.target_matrix()?;
        let inverse = model.inverse_matrix?;
        let last = (ENCODE_STEPS - 1) as f32;
        Some(Self {
            matrix: narrow(&mul(&widen(&inverse), &widen(to_xyz))),
            offset: mul_vec(&inverse, *offset),
            tables: std::array::from_fn(|c| {
                (0..ENCODE_STEPS)
                    .map(|i| {
                        let root = i as f32 / last;
                        model.inverses[c].eval(root * root)
                    })
                    .collect()
            }),
            order: channel_order(target),
        })
    }

    fn eval(&self, input: [f32; 3]) -> [f32; 3] {
        let light = mul_vec(&self.matrix, input);
        let mut out = [0.0; 3];
        for (c, table) in self.tables.iter().enumerate() {
            let root = clean(light[c] + self.offset[c], 0.0, 1.0).sqrt();
            let position = root * (ENCODE_STEPS - 1) as f32;
            let index = position as usize;
            let low = table.get(index).copied().unwrap_or(1.0);
            let high = table.get(index + 1).copied().unwrap_or(low);
            out[self.order[c]] = low + (high - low) * (position - index as f32);
        }
        out
    }
}

/// Where red, green and blue are stored.
fn channel_order(space: &ColorSpace) -> [usize; 3] {
    match space.kind() {
        ColorSpaceKind::Bgr => [2, 1, 0],
        _ => [0, 1, 2],
    }
}

/// Tables for 8-bit conversion between two spaces made of curves and a matrix.
struct Shaper {
    linear: [Vec<f32>; 3],
    order: [usize; 3],
    encoder: Encoder,
}

impl Shaper {
    fn new(link: &Link) -> Option<Self> {
        let Plan::Connect { scale, offset, .. } = &link.plan else {
            return None;
        };
        let source = link.from.source_matrix()?;
        let scaled: Mat3 = std::array::from_fn(|i| source.matrix[i] * scale[i / 3]);
        Some(Self {
            linear: std::array::from_fn(|c| {
                (0..=255_u8)
                    .map(|v| source.curves[c].eval(f32::from(v) / 255.0))
                    .collect()
            }),
            order: channel_order(&link.from),
            encoder: Encoder::new(&link.to, &scaled, offset)?,
        })
    }

    fn convert(&self, color: &[u8], out: &mut [u8]) {
        let light = std::array::from_fn(|c| {
            let sample = color.get(self.order[c]).copied().unwrap_or(0);
            self.linear[c][usize::from(sample)]
        });
        for (o, v) in out.iter_mut().zip(self.encoder.eval(light)) {
            *o = u8::from_f32(v * 255.0);
        }
    }
}

/// Exact results at regular grid points, computed when first needed.
///
/// Each node packs up to four 15-bit results and a flag into one atomic number, so
/// threads can fill it without locks. Every thread computes the same value for a node,
/// which keeps results independent of timing.
///
/// When the destination is made of curves and a matrix, nodes hold square roots of XYZ
/// relative to white, and the [`Encoder`] finishes the job. Clipping and dark tones then
/// stay sharp, which interpolating the clipped device values would blur.
struct Grid {
    axes: Vec<Axis>,
    nodes: Vec<AtomicU64>,
    source: Vec<(f32, f32)>,
    target: Vec<(f32, f32)>,
    encoder: Option<Encoder>,
}

impl Grid {
    const MAX_OUTPUTS: usize = 4;
    const FILLED: u64 = 1 << 63;
    const BITS: usize = 15;
    const LEVELS: u64 = (1 << Self::BITS) - 1;
    /// Roots are stored as `(root + 0.5) * 16384`: room for colors past black and white,
    /// with both of these exact.
    const ROOT_SCALE: f32 = 16384.0;
    const ROOT_OFFSET: f32 = 0.5;

    /// Returns `None` when the conversion is not smooth, has too many components, or is
    /// only curves and a matrix, which is faster and exact without a grid.
    fn new(link: &Link) -> Option<Self> {
        let points = match link.from.components() {
            3 => GRID_POINTS[0],
            4 => GRID_POINTS[1],
            _ => return None,
        };
        if !matches!(link.plan, Plan::Connect { .. })
            || link.to.kind() == ColorSpaceKind::Indexed
            || link.to.components() > Self::MAX_OUTPUTS
        {
            return None;
        }
        let white = [D50[0], 0.0, 0.0, 0.0, D50[1], 0.0, 0.0, 0.0, D50[2]];
        let encoder = Encoder::new(&link.to, &white, &[0.0; 3]);
        if encoder.is_some() && link.from.source_matrix().is_some() {
            return None;
        }
        let (axes, count) = grid_axes(&vec![points; link.from.components()], 1)?;
        let codec = Codec::new(link);
        Some(Self {
            axes,
            nodes: (0..count).map(|_| AtomicU64::new(0)).collect(),
            source: codec.source,
            target: codec.target,
            encoder,
        })
    }

    /// Interpolates; input and result are fractions of the component ranges.
    fn eval(&self, link: &Link, unit: &[f32; 4]) -> [f32; 4] {
        let mut sums = [0.0_f32; Self::MAX_OUTPUTS];
        simplex(unit, &self.axes, |index, weight| {
            let node = self.node(link, index);
            for (i, sum) in sums.iter_mut().enumerate() {
                *sum += weight * ((node >> (Self::BITS * i)) & Self::LEVELS) as f32;
            }
        });
        let Some(encoder) = &self.encoder else {
            return sums.map(|s| s / Self::LEVELS as f32);
        };
        let light = std::array::from_fn(|i| {
            let root = sums[i] / Self::ROOT_SCALE - Self::ROOT_OFFSET;
            root * root.abs()
        });
        let [a, b, c] = encoder.eval(light);
        [a, b, c, 0.0]
    }

    fn node(&self, link: &Link, index: usize) -> u64 {
        let Some(cell) = self.nodes.get(index) else {
            return 0;
        };
        let stored = cell.load(Ordering::Relaxed);
        if stored & Self::FILLED != 0 {
            return stored;
        }
        let mut input = [0.0; 4];
        for ((value, axis), (lo, hi)) in input.iter_mut().zip(&self.axes).zip(&self.source) {
            let point = index / axis.stride % axis.points;
            *value = lo + (hi - lo) * (point as f32 / (axis.points - 1) as f32);
        }
        let color = &input[..self.axes.len()];
        let mut levels = [0.0; Self::MAX_OUTPUTS];
        match (&self.encoder, &link.plan) {
            (
                Some(_),
                Plan::Connect {
                    intent,
                    scale,
                    offset,
                },
            ) => {
                let xyz = adjust(link.from.to_xyz(color, *intent), scale, offset);
                for ((level, v), white) in levels.iter_mut().zip(xyz).zip(D50) {
                    let root = (v.abs() / white).sqrt().copysign(v);
                    *level = (root + Self::ROOT_OFFSET) * Self::ROOT_SCALE;
                }
            }
            _ => {
                let result = &mut levels[..self.target.len()];
                link.eval(color, result);
                for (value, (lo, hi)) in result.iter_mut().zip(&self.target) {
                    *value = (*value - lo) / (hi - lo) * Self::LEVELS as f32;
                }
            }
        }
        let mut packed = Self::FILLED;
        for (i, level) in levels.iter().enumerate() {
            let level = clean(level.round(), 0.0, Self::LEVELS as f32) as u64;
            packed |= level << (Self::BITS * i);
        }
        cell.store(packed, Ordering::Relaxed);
        packed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icc::{IccVersion, ProfileModel, ProfileSpec, write_profile};
    use crate::params::Overprint;

    fn converter(from: &ColorSpace, to: &ColorSpace) -> Converter {
        Converter::new(from, to, ColorParams::default()).expect("simple spaces")
    }

    #[test]
    fn cache_returns_the_same_converter_and_keeps_its_limit() {
        let cache = ConverterCache::new(4 << 20);
        let (rgb, cmyk) = (ColorSpace::device_rgb(), ColorSpace::device_cmyk());
        let params = ColorParams::default();
        let first = cache.converter(&rgb, &cmyk, params).expect("simple spaces");
        let overprinting = ColorParams {
            overprint: Overprint::On,
            ..params
        };
        let second = cache
            .converter(&rgb, &cmyk, overprinting)
            .expect("simple spaces");
        assert!(Arc::ptr_eq(&first.0, &second.0));
        for i in 0..100 {
            let gray = ColorSpace::cal_gray(D50, [0.0; 3], 1.0 + i as f32 / 100.0);
            cache
                .converter(&gray, &cmyk, params)
                .expect("simple spaces");
        }
        assert!(cache.0.bytes() <= 4 << 20);
    }

    #[test]
    fn grid_is_close_to_the_exact_conversion() {
        let link = converter(&ColorSpace::device_cmyk(), &ColorSpace::device_rgb());
        assert!(link.0.grid().is_some());
        let (mut worst, mut sum) = (0.0_f32, 0.0_f32);
        for seed in 0..500_u32 {
            let bytes = seed.wrapping_mul(2_654_435_761).to_le_bytes();
            let mut row = [0_u8; 3];
            link.convert_samples_8(&bytes, &mut row);
            let mut exact = [0.0; 3];
            link.convert(&bytes.map(|b| f32::from(b) / 255.0), &mut exact);
            for (a, b) in row.iter().zip(exact) {
                let error = (f32::from(*a) - b * 255.0).abs();
                worst = worst.max(error);
                sum += error;
            }
        }
        let mean = sum / 1500.0;
        assert!(
            mean < 1.5 && worst < 16.0,
            "mean {mean}, worst {worst} of 255"
        );
    }

    #[test]
    fn shaper_agrees_with_the_exact_conversion() {
        let profile = write_profile(&ProfileSpec {
            version: IccVersion::V2,
            description: "sRGB",
            model: ProfileModel::srgb(),
        });
        let icc = ColorSpace::from_icc(&profile, 3).expect("our own profile");
        let link = converter(&icc, &ColorSpace::device_bgr());
        assert!(link.0.shaper().is_some());
        for color in [[0, 0, 0], [255, 255, 255], [12, 130, 251], [3, 2, 1]] {
            let mut out = [0; 3];
            link.convert_samples_8(&color, &mut out);
            out.reverse();
            for (a, b) in out.iter().zip(color) {
                assert!(a.abs_diff(b) <= 1, "{color:?} became {out:?}");
            }
        }
    }

    #[test]
    fn nested_spaces_are_refused_past_the_limit() {
        let mut space = ColorSpace::device_rgb();
        for _ in 0..=MAX_NESTING {
            space = ColorSpace::indexed(space, 255, vec![0; 768]);
        }
        let result = Converter::new(&space, &ColorSpace::device_rgb(), ColorParams::default());
        assert_eq!(result.err(), Some(ColorError::NestingTooDeep));
    }

    #[test]
    fn black_points_meet() {
        let plan = connect(
            &ColorSpace::device_rgb(),
            &ColorSpace::device_cmyk(),
            ColorParams::default(),
        );
        let Plan::Connect { scale, offset, .. } = plan else {
            panic!("expected a conversion through XYZ");
        };
        assert_eq!((scale, offset), ([1.0; 3], [0.0; 3]));
    }
}
