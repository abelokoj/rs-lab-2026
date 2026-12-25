//! Pixel images in any color space.

use std::sync::Arc;

use rupdf_codec::crypto::sha256;
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind, Converter, ExtraChannels, Separations};
use rupdf_core::{ColorRgba8, IntRect, Limits};

use crate::blend::{Polarity, with_luminance};
use crate::sample::{Sample, premultiply, unpremultiply};
use crate::{Depth, PixmapError, Samples};

/// Most color components and spot colors a pixel can hold.
pub(crate) const MAX_COLORANTS: usize = 64;
/// Pixels may lie this far from the origin, so that sums of coordinates fit `i32`.
const MAX_COORDINATE: i32 = 1 << 29;

/// Whether pixels have an alpha channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AlphaChannel {
    /// Every pixel is opaque.
    #[default]
    None,
    /// Alpha follows the colorants, which are multiplied by it.
    Premultiplied,
}

/// What a pixmap is filled with before drawing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Background {
    /// Opaque white paper without ink.
    #[default]
    Paper,
    /// Nothing; opaque pixmaps get paper.
    Transparent,
}

/// The channels of a pixel: color components, spot colors, then alpha.
#[derive(Debug, Clone, PartialEq)]
pub struct PixelFormat {
    /// Space of the color components.
    pub space: ColorSpace,
    /// Names of the spot colors that have a channel; 0 is no ink.
    pub spots: Arc<[String]>,
    /// Whether an alpha channel follows.
    pub alpha: AlphaChannel,
    /// Bits per sample.
    pub depth: Depth,
}

impl PixelFormat {
    /// Creates an opaque 8-bit format without spot colors.
    #[must_use]
    pub fn new(space: ColorSpace) -> Self {
        Self {
            space,
            spots: Arc::new([]),
            alpha: AlphaChannel::None,
            depth: Depth::Eight,
        }
    }

    /// Returns this format with the given alpha channel.
    #[must_use]
    pub fn with_alpha(mut self, alpha: AlphaChannel) -> Self {
        self.alpha = alpha;
        self
    }

    /// Returns this format with the given depth.
    #[must_use]
    pub fn with_depth(mut self, depth: Depth) -> Self {
        self.depth = depth;
        self
    }

    /// Returns the number of color components and spot colors.
    #[must_use]
    pub fn colorants(&self) -> usize {
        self.space.components() + self.spots.len()
    }

    /// Returns the number of samples per pixel.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.colorants() + usize::from(self.alpha == AlphaChannel::Premultiplied)
    }
}

/// An image made of pixels, placed on the pixel grid of a page.
///
/// Rows run from top to bottom. Each sample is a share of the range of its component, so 0 is the
/// lowest value and the largest sample the highest. With alpha, colorants are premultiplied.
#[derive(Debug, Clone)]
pub struct Pixmap {
    area: IntRect,
    format: PixelFormat,
    /// Samples from one row to the next.
    stride: usize,
    resolution: (f32, f32),
    limit: usize,
    samples: Samples,
}

/// Checks a pixmap size and returns its samples per row and in total.
fn checked_size(
    area: IntRect,
    format: &PixelFormat,
    limit: usize,
) -> Result<(usize, usize), PixmapError> {
    let sides = [area.x0, area.y0, area.x1, area.y1];
    let in_range = |side: &i32| (-MAX_COORDINATE..=MAX_COORDINATE).contains(side);
    if area.is_empty() || !sides.iter().all(in_range) {
        return Err(PixmapError::InvalidArea);
    }
    if !(1..=MAX_COLORANTS).contains(&format.colorants()) {
        return Err(PixmapError::TooManyColorants);
    }
    let stride = (area.width() as usize).checked_mul(format.channels());
    let total = stride.and_then(|stride| stride.checked_mul(area.height() as usize));
    match (stride, total) {
        (Some(stride), Some(total))
            if total
                .checked_mul(format.depth.bytes())
                .is_some_and(|bytes| bytes <= limit) =>
        {
            Ok((stride, total))
        }
        _ => Err(PixmapError::LimitExceeded),
    }
}

impl Pixmap {
    /// Creates a pixmap with every sample 0, using at most `limit` bytes.
    ///
    /// The limit also applies to pixmaps made from this one.
    ///
    /// # Errors
    ///
    /// Fails before allocating anything if the area is empty or out of range, if there are too many
    /// colorants, or if the samples would not fit the limit.
    pub fn new(area: IntRect, format: PixelFormat, limit: usize) -> Result<Self, PixmapError> {
        let (stride, total) = checked_size(area, &format, limit)?;
        let samples = Samples::zeroed(format.depth, total);
        Ok(Self {
            area,
            format,
            stride,
            resolution: (72.0, 72.0),
            limit,
            samples,
        })
    }

    /// Creates a pixmap from existing samples, with `stride` samples from row to row.
    ///
    /// # Errors
    ///
    /// Fails if the area or format is invalid, if the depth differs, or if samples are missing.
    pub fn from_samples(
        area: IntRect,
        format: PixelFormat,
        stride: usize,
        samples: Samples,
    ) -> Result<Self, PixmapError> {
        let (row, _) = checked_size(area, &format, usize::MAX)?;
        let needed = stride
            .checked_mul(area.height() as usize - 1)
            .and_then(|start| start.checked_add(row));
        let fits = needed.is_some_and(|needed| needed <= samples.len());
        if stride < row || !fits || samples.depth() != format.depth {
            return Err(PixmapError::WrongSampleCount);
        }
        Ok(Self {
            area,
            format,
            stride,
            resolution: (72.0, 72.0),
            limit: Limits::default().max_bitmap,
            samples,
        })
    }

    /// Returns the pixels covered, in the pixel grid of the page.
    #[must_use]
    pub const fn area(&self) -> IntRect {
        self.area
    }

    /// Returns the number of columns.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.area.width()
    }

    /// Returns the number of rows.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.area.height()
    }

    /// Returns the channels of a pixel.
    #[must_use]
    pub const fn format(&self) -> &PixelFormat {
        &self.format
    }

    /// Returns the space of the color components.
    #[must_use]
    pub const fn color_space(&self) -> &ColorSpace {
        &self.format.space
    }

    /// Returns the number of samples per pixel.
    #[must_use]
    pub fn channels(&self) -> usize {
        self.format.channels()
    }

    /// Returns `true` when the last sample of each pixel is alpha.
    #[must_use]
    pub fn has_alpha(&self) -> bool {
        self.format.alpha == AlphaChannel::Premultiplied
    }

    /// Returns the number of samples from one row to the next.
    #[must_use]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    /// Returns every sample, row by row.
    #[must_use]
    pub const fn samples(&self) -> &Samples {
        &self.samples
    }

    /// Returns the samples and drops the rest.
    #[must_use]
    pub fn into_samples(self) -> Samples {
        self.samples
    }

    /// Returns the pixels per inch, across and down.
    #[must_use]
    pub const fn resolution(&self) -> (f32, f32) {
        self.resolution
    }

    /// Sets the pixels per inch, across and down.
    pub const fn set_resolution(&mut self, resolution: (f32, f32)) {
        self.resolution = resolution;
    }

    /// Moves the pixmap so that its first pixel is at `(x, y)`.
    ///
    /// # Errors
    ///
    /// Fails if a side would lie too far from the origin.
    pub fn move_to(&mut self, x: i32, y: i32) -> Result<(), PixmapError> {
        let in_range = |v: i32| (-MAX_COORDINATE..=MAX_COORDINATE).contains(&v);
        if !(in_range(x) && in_range(y)) {
            return Err(PixmapError::InvalidArea);
        }
        let area = self.area.translate(x - self.area.x0, y - self.area.y0);
        checked_size(area, &self.format, usize::MAX)?;
        self.area = area;
        Ok(())
    }

    /// Returns row `y` of an 8-bit pixmap, or `None` outside of it or for another depth.
    #[must_use]
    pub fn row_8(&self, y: i32) -> Option<&[u8]> {
        self.row(y)
    }

    /// Returns row `y` of a 16-bit pixmap, or `None` outside of it or for another depth.
    #[must_use]
    pub fn row_16(&self, y: i32) -> Option<&[u16]> {
        self.row(y)
    }

    /// Returns the samples of one pixel as shares from 0 to 1, or `None` outside the pixmap.
    #[must_use]
    pub fn pixel(&self, x: i32, y: i32) -> Option<Vec<f32>> {
        if !self.area.contains(x, y) {
            return None;
        }
        let channels = self.channels();
        let start = x.abs_diff(self.area.x0) as usize * channels;
        fn read<S: Sample>(row: Option<&[S]>, from: usize, to: usize) -> Option<Vec<f32>> {
            Some(row?.get(from..to)?.iter().map(|s| s.to_unit()).collect())
        }
        match self.format.depth {
            Depth::Eight => read(self.row::<u8>(y), start, start + channels),
            Depth::Sixteen => read(self.row::<u16>(y), start, start + channels),
        }
    }

    fn row_start(&self, y: i32) -> Option<usize> {
        (y >= self.area.y0 && y < self.area.y1)
            .then(|| y.abs_diff(self.area.y0) as usize * self.stride)
    }

    fn row_len(&self) -> usize {
        self.width() as usize * self.channels()
    }

    pub(crate) fn row<S: Sample>(&self, y: i32) -> Option<&[S]> {
        let start = self.row_start(y)?;
        S::of(&self.samples).get(start..start + self.row_len())
    }

    pub(crate) fn row_mut<S: Sample>(&mut self, y: i32) -> Option<&mut [S]> {
        let start = self.row_start(y)?;
        let len = self.row_len();
        S::of_mut(&mut self.samples).get_mut(start..start + len)
    }

    /// The samples of the pixels `x0..x1` of a row, which must lie inside.
    pub(crate) fn part<S: Sample>(&self, y: i32, x0: i32, x1: i32) -> Option<&[S]> {
        let channels = self.channels();
        let from = x0.checked_sub(self.area.x0)?;
        let to = x1.checked_sub(self.area.x0)?;
        let (from, to) = (usize::try_from(from).ok()?, usize::try_from(to).ok()?);
        self.row(y)?.get(from * channels..to * channels)
    }

    pub(crate) fn part_mut<S: Sample>(&mut self, y: i32, x0: i32, x1: i32) -> Option<&mut [S]> {
        let channels = self.channels();
        let from = x0.checked_sub(self.area.x0)?;
        let to = x1.checked_sub(self.area.x0)?;
        let (from, to) = (usize::try_from(from).ok()?, usize::try_from(to).ok()?);
        self.row_mut(y)?.get_mut(from * channels..to * channels)
    }

    /// Most bytes that this pixmap and those made from it may take.
    pub(crate) const fn limit(&self) -> usize {
        self.limit
    }

    /// Bytes of sample memory.
    pub(crate) fn bytes(&self) -> usize {
        self.samples.len() * self.format.depth.bytes()
    }

    /// An empty pixmap like this one with another area or format.
    fn sibling(&self, area: IntRect, format: PixelFormat) -> Result<Self, PixmapError> {
        let mut pixmap = Self::new(area, format, self.limit)?;
        pixmap.resolution = self.resolution;
        Ok(pixmap)
    }

    /// Runs `change` on the colorants and alpha of every pixel.
    fn each_pixel<S: Sample>(&mut self, mut change: impl FnMut(&mut [S])) {
        let channels = self.channels();
        for y in self.area.y0..self.area.y1 {
            if let Some(row) = self.row_mut::<S>(y) {
                for pixel in row.chunks_exact_mut(channels) {
                    change(pixel);
                }
            }
        }
    }

    /// Changes the straight process components of every pixel, given from 0 to 1.
    fn map_process(&mut self, change: impl Fn(&mut [f32])) {
        fn map<S: Sample>(pixmap: &mut Pixmap, change: impl Fn(&mut [f32])) {
            let process = pixmap.format.space.components();
            let colorants = pixmap.format.colorants();
            let mut color = [0.0; MAX_COLORANTS];
            // Neighboring pixels are often equal.
            let mut last: Vec<S> = Vec::new();
            let mut result: Vec<S> = Vec::new();
            pixmap.each_pixel(|pixel: &mut [S]| {
                if last != pixel {
                    last.clear();
                    last.extend_from_slice(pixel);
                    unpremultiply(pixel, colorants);
                    let color = &mut color[..process];
                    for (value, sample) in color.iter_mut().zip(&*pixel) {
                        *value = sample.to_unit();
                    }
                    change(color);
                    for (sample, value) in pixel.iter_mut().zip(color) {
                        *sample = S::from_unit(*value);
                    }
                    premultiply(pixel, colorants);
                    result.clear();
                    result.extend_from_slice(pixel);
                }
                pixel.copy_from_slice(&result);
            });
        }
        match self.format.depth {
            Depth::Eight => map::<u8>(self, change),
            Depth::Sixteen => map::<u16>(self, change),
        }
    }

    /// Fills the pixmap with a background.
    ///
    /// Spaces that are neither additive nor subtractive, such as L\*a\*b\*, get their lightest
    /// value in the first component and the middle of the range in the others.
    pub fn clear(&mut self, background: Background) {
        let transparent = background == Background::Transparent && self.has_alpha();
        let process = self.format.space.components();
        let colorants = self.format.colorants();
        let polarity = Polarity::of(&self.format.space);
        let pixel: Vec<f32> = (0..self.channels())
            .map(|channel| {
                if transparent {
                    0.0
                } else if channel >= colorants {
                    1.0
                } else if channel >= process {
                    0.0
                } else {
                    match polarity {
                        Some(polarity) => polarity.paper(),
                        None if channel == 0 => 1.0,
                        None => 0.5,
                    }
                }
            })
            .collect();
        self.fill(&pixel);
    }

    /// Fills every pixel with the same samples, given as shares from 0 to 1.
    ///
    /// Missing values count as 0. With alpha, colorants must already be multiplied by it.
    pub fn fill(&mut self, pixel: &[f32]) {
        fn run<S: Sample>(pixmap: &mut Pixmap, pixel: &[f32]) {
            let samples: Vec<S> = (0..pixmap.channels())
                .map(|c| S::from_unit(pixel.get(c).copied().unwrap_or(0.0)))
                .collect();
            pixmap.each_pixel(|pixel: &mut [S]| pixel.copy_from_slice(&samples));
        }
        match self.format.depth {
            Depth::Eight => run::<u8>(self, pixel),
            Depth::Sixteen => run::<u16>(self, pixel),
        }
    }

    /// Returns this pixmap in another color space. Spot colors and alpha are kept.
    ///
    /// # Errors
    ///
    /// Fails if the result would exceed the memory limit or the spaces cannot be converted.
    pub fn convert(&self, space: &ColorSpace, params: ColorParams) -> Result<Self, PixmapError> {
        fn run<S: Sample>(from: &Pixmap, to: &mut Pixmap, converter: &Converter) {
            let extra = from.channels() - from.format.space.components();
            let extra = ExtraChannels {
                source: extra,
                destination: extra,
            };
            let (channels, colorants) = (from.channels(), from.format.colorants());
            let (new_channels, new_colorants) = (to.channels(), to.format.colorants());
            let mut straight: Vec<S> = Vec::new();
            for y in from.area.y0..from.area.y1 {
                let (Some(input), Some(output)) = (from.row::<S>(y), to.row_mut::<S>(y)) else {
                    continue;
                };
                if from.has_alpha() {
                    straight.clear();
                    straight.extend_from_slice(input);
                    for pixel in straight.chunks_exact_mut(channels) {
                        unpremultiply(pixel, colorants);
                    }
                    S::convert(converter, &straight, output, extra);
                    for pixel in output.chunks_exact_mut(new_channels) {
                        premultiply(pixel, new_colorants);
                    }
                } else {
                    S::convert(converter, input, output, extra);
                }
            }
        }
        let converter = Converter::new(&self.format.space, space, params)?;
        let format = PixelFormat {
            space: space.clone(),
            ..self.format.clone()
        };
        let mut out = self.sibling(self.area, format)?;
        match self.format.depth {
            Depth::Eight => run::<u8>(self, &mut out, &converter),
            Depth::Sixteen => run::<u16>(self, &mut out, &converter),
        }
        Ok(out)
    }

    /// Returns this pixmap with the given bits per sample.
    ///
    /// # Errors
    ///
    /// Fails if the result would exceed the memory limit.
    pub fn to_depth(&self, depth: Depth) -> Result<Self, PixmapError> {
        fn run<S: Sample, T: Sample>(from: &Pixmap, to: &mut Pixmap) {
            for y in from.area.y0..from.area.y1 {
                if let (Some(input), Some(output)) = (from.row::<S>(y), to.row_mut::<T>(y)) {
                    for (o, i) in output.iter_mut().zip(input) {
                        *o = T::from_u16(i.to_u16());
                    }
                }
            }
        }
        let mut out = self.sibling(self.area, self.format.clone().with_depth(depth))?;
        match (self.format.depth, depth) {
            (Depth::Eight, Depth::Eight) => run::<u8, u8>(self, &mut out),
            (Depth::Eight, Depth::Sixteen) => run::<u8, u16>(self, &mut out),
            (Depth::Sixteen, Depth::Eight) => run::<u16, u8>(self, &mut out),
            (Depth::Sixteen, Depth::Sixteen) => run::<u16, u16>(self, &mut out),
        }
        Ok(out)
    }

    /// Returns this pixmap on white paper, without alpha.
    ///
    /// # Errors
    ///
    /// Fails if the color space has no paper color, such as L\*a\*b\*, or on the memory limit.
    pub fn to_opaque(&self) -> Result<Self, PixmapError> {
        fn run<S: Sample>(from: &Pixmap, to: &mut Pixmap, paper: S) {
            let (channels, colorants) = (from.channels(), from.format.colorants());
            let process = from.format.space.components();
            for y in from.area.y0..from.area.y1 {
                let (Some(input), Some(output)) = (from.row::<S>(y), to.row_mut::<S>(y)) else {
                    continue;
                };
                let pixels = input.chunks_exact(channels);
                for (i, o) in pixels.zip(output.chunks_exact_mut(colorants)) {
                    o.copy_from_slice(&i[..colorants]);
                    if let Some(alpha) = i.get(colorants) {
                        let light = paper.mul(alpha.invert());
                        for sample in &mut o[..process] {
                            *sample = sample.add(light);
                        }
                    }
                }
            }
        }
        let polarity = Polarity::of(&self.format.space).ok_or(PixmapError::UnsupportedSpace)?;
        let format = self.format.clone().with_alpha(AlphaChannel::None);
        let mut out = self.sibling(self.area, format)?;
        match self.format.depth {
            Depth::Eight => run(self, &mut out, u8::from_unit(polarity.paper())),
            Depth::Sixteen => run(self, &mut out, u16::from_unit(polarity.paper())),
        }
        Ok(out)
    }

    /// Returns this pixmap with its spot colors shown by process colors.
    ///
    /// `separations` must be the list the pixmap was drawn with.
    ///
    /// # Errors
    ///
    /// Fails if the spot colors differ from those in `separations`, or if the space is not gray,
    /// RGB, or CMYK.
    pub fn flatten_spots(&self, separations: &Separations) -> Result<Self, PixmapError> {
        let names = separations.spots().map(|spot| spot.name());
        if !names.eq(self.format.spots.iter().map(String::as_str)) {
            return Err(PixmapError::FormatMismatch);
        }
        if self.format.spots.is_empty() {
            return Ok(self.clone());
        }
        fn run<S: Sample>(from: &Pixmap, to: &mut Pixmap, flatten: impl Fn(&mut [f32], &[f32])) {
            let (channels, colorants) = (from.channels(), from.format.colorants());
            let process = from.format.space.components();
            let new_channels = to.channels();
            let mut color = [0.0; MAX_COLORANTS + 1];
            for y in from.area.y0..from.area.y1 {
                let (Some(input), Some(output)) = (from.row::<S>(y), to.row_mut::<S>(y)) else {
                    continue;
                };
                let pixels = input.chunks_exact(channels);
                for (i, o) in pixels.zip(output.chunks_exact_mut(new_channels)) {
                    let alpha = i.get(colorants).map_or(1.0, |a| a.to_unit());
                    let scale = if alpha > 0.0 { alpha.recip() } else { 0.0 };
                    for (value, sample) in color.iter_mut().zip(&i[..colorants]) {
                        *value = (sample.to_unit() * scale).min(1.0);
                    }
                    let (own, spots) = color.split_at_mut(process);
                    flatten(own, &spots[..colorants - process]);
                    for (sample, value) in o.iter_mut().zip(own) {
                        *sample = S::from_unit(*value * alpha);
                    }
                    if let (Some(o), Some(a)) = (o.get_mut(process), i.get(colorants)) {
                        *o = *a;
                    }
                }
            }
        }
        let flattener = separations.flattener(&self.format.space)?;
        let format = PixelFormat {
            spots: Arc::new([]),
            ..self.format.clone()
        };
        let mut out = self.sibling(self.area, format)?;
        let flatten = |process: &mut [f32], spots: &[f32]| flattener.flatten(process, spots);
        match self.format.depth {
            Depth::Eight => run::<u8>(self, &mut out, flatten),
            Depth::Sixteen => run::<u16>(self, &mut out, flatten),
        }
        Ok(out)
    }

    /// Maps black to one color and white to another, with everything else in between.
    ///
    /// The alpha of both colors is ignored.
    ///
    /// # Errors
    ///
    /// Fails unless the space is gray or RGB.
    pub fn tint(&mut self, black: ColorRgba8, white: ColorRgba8) -> Result<(), PixmapError> {
        if Polarity::of(&self.format.space) != Some(Polarity::Additive) {
            return Err(PixmapError::UnsupportedSpace);
        }
        let converter = Converter::new(
            &ColorSpace::device_rgb(),
            &self.format.space,
            ColorParams::default(),
        )?;
        let [low, high] = [black, white].map(|color| {
            let rgb = [color.r, color.g, color.b].map(|v| f32::from(v) / 255.0);
            let mut out = [0.0; MAX_COLORANTS];
            converter.convert(&rgb, &mut out);
            out
        });
        self.map_process(|color| {
            for ((value, low), high) in color.iter_mut().zip(&low).zip(&high) {
                *value = low + (high - low) * *value;
            }
        });
        Ok(())
    }

    /// Raises every color component to a power; more than 1 darkens additive colors.
    ///
    /// Powers that are not positive leave the pixmap unchanged.
    pub fn gamma(&mut self, power: f32) {
        if power > 0.0 && power.is_finite() {
            self.map_process(|color| color.iter_mut().for_each(|v| *v = v.powf(power)));
        }
    }

    /// Replaces every color component by its complement.
    pub fn invert(&mut self) {
        self.map_process(|color| color.iter_mut().for_each(|v| *v = 1.0 - *v));
    }

    /// Swaps light and dark while keeping hues.
    ///
    /// # Errors
    ///
    /// Fails unless the space is gray, RGB, or CMYK.
    pub fn invert_luminance(&mut self) -> Result<(), PixmapError> {
        let polarity = Polarity::of(&self.format.space).ok_or(PixmapError::UnsupportedSpace)?;
        let is_bgr = self.format.space.kind() == ColorSpaceKind::Bgr;
        let flip = |rgb: [f32; 3]| {
            let luminance = Polarity::Additive.luminosity(&rgb);
            with_luminance(rgb, 1.0 - luminance)
        };
        self.map_process(|color| match (polarity, color) {
            (Polarity::Additive, [r, g, b]) => {
                if is_bgr {
                    [*b, *g, *r] = flip([*b, *g, *r]);
                } else {
                    [*r, *g, *b] = flip([*r, *g, *b]);
                }
            }
            (Polarity::Subtractive, [c, m, y, black @ ..]) => {
                let k = black.first().copied().unwrap_or(0.0);
                let light = flip([*c, *m, *y].map(|ink| (1.0 - ink) * (1.0 - k)));
                let ink = light.map(|v| 1.0 - v);
                let shared = if black.is_empty() {
                    0.0
                } else {
                    ink[0].min(ink[1]).min(ink[2])
                };
                let rest = (1.0 - shared).max(f32::EPSILON);
                [*c, *m, *y] = ink.map(|v| (v - shared) / rest);
                if let Some(k) = black.first_mut() {
                    *k = shared;
                }
            }
            (_, color) => color.iter_mut().for_each(|v| *v = 1.0 - *v),
        });
        Ok(())
    }

    /// Copies the pixels that both pixmaps have.
    ///
    /// # Errors
    ///
    /// Fails if the formats differ.
    pub fn copy_from(&mut self, other: &Self) -> Result<(), PixmapError> {
        self.copy_part(other, other.area)
    }

    /// Copies the pixels inside `area` that both pixmaps have.
    pub(crate) fn copy_part(&mut self, other: &Self, area: IntRect) -> Result<(), PixmapError> {
        fn run<S: Sample>(to: &mut Pixmap, from: &Pixmap, area: IntRect) {
            for y in area.y0..area.y1 {
                let source = from.part::<S>(y, area.x0, area.x1);
                if let (Some(o), Some(i)) = (to.part_mut::<S>(y, area.x0, area.x1), source) {
                    o.copy_from_slice(i);
                }
            }
        }
        if self.format != other.format {
            return Err(PixmapError::FormatMismatch);
        }
        let area = self.area.intersect(other.area).intersect(area);
        match self.format.depth {
            Depth::Eight => run::<u8>(self, other, area),
            Depth::Sixteen => run::<u16>(self, other, area),
        }
        Ok(())
    }

    /// Returns the pixels inside `area`.
    ///
    /// # Errors
    ///
    /// Fails if `area` has no pixels in common with this pixmap, or on the memory limit.
    pub fn crop(&self, area: IntRect) -> Result<Self, PixmapError> {
        let mut out = self.sibling(self.area.intersect(area), self.format.clone())?;
        out.copy_from(self)?;
        Ok(out)
    }

    /// Returns this pixmap shrunk by averaging squares of 2^`shift` pixels.
    ///
    /// Squares cut off at the right and bottom average the pixels they have.
    ///
    /// # Errors
    ///
    /// Fails on the memory limit.
    pub fn subsample(&self, shift: u8) -> Result<Self, PixmapError> {
        fn run<S: Sample>(from: &Pixmap, to: &mut Pixmap, shift: u32) {
            let channels = from.channels();
            let block = 1_i64 << shift;
            let mut sums = vec![0_u64; to.row_len()];
            for y in to.area.y0..to.area.y1 {
                sums.fill(0);
                let first = i64::from(from.area.y0) + i64::from(y - to.area.y0) * block;
                let end = (first + block).min(i64::from(from.area.y1));
                for source in (first..end).filter_map(|y| from.row::<S>(i32::try_from(y).ok()?)) {
                    for (x, pixel) in source.chunks_exact(channels).enumerate() {
                        let sums = &mut sums[(x >> shift) * channels..][..channels];
                        for (sum, sample) in sums.iter_mut().zip(pixel) {
                            *sum += u64::from(sample.to_u16());
                        }
                    }
                }
                let rows = (end - first) as u64;
                let width = from.width() as usize;
                let Some(output) = to.row_mut::<S>(y) else {
                    continue;
                };
                for (x, (o, sums)) in output
                    .chunks_exact_mut(channels)
                    .zip(sums.chunks_exact(channels))
                    .enumerate()
                {
                    let columns = (width - (x << shift)).min(1 << shift);
                    let count = rows * columns as u64;
                    for (sample, sum) in o.iter_mut().zip(sums) {
                        *sample = S::from_u16(((sum + count / 2) / count) as u16);
                    }
                }
            }
        }
        // More than 30 halvings leave one pixel, whatever the size.
        let shift = u32::from(shift.min(30));
        let area = IntRect {
            x0: self.area.x0,
            y0: self.area.y0,
            x1: self.area.x0 + self.width().div_ceil(1 << shift) as i32,
            y1: self.area.y0 + self.height().div_ceil(1 << shift) as i32,
        };
        let mut out = self.sibling(area, self.format.clone())?;
        let scale = (1_u32 << shift) as f32;
        out.resolution = (self.resolution.0 / scale, self.resolution.1 / scale);
        match self.format.depth {
            Depth::Eight => run::<u8>(self, &mut out, shift),
            Depth::Sixteen => run::<u16>(self, &mut out, shift),
        }
        Ok(out)
    }

    /// Returns a digest of the size, format, and samples, for comparing pixmaps.
    ///
    /// It does not depend on the position, stride, or resolution, nor on the computer.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        let mut list = Vec::new();
        for value in [self.width(), self.height(), self.channels() as u32] {
            list.extend_from_slice(&value.to_be_bytes());
        }
        list.extend([
            self.format.depth.bytes() as u8,
            u8::from(self.has_alpha()),
            self.format.spots.len() as u8,
        ]);
        let mut bytes = Vec::new();
        for y in self.area.y0..self.area.y1 {
            if let Some(row) = self.row::<u8>(y) {
                list.extend_from_slice(&sha256(row));
            } else if let Some(row) = self.row::<u16>(y) {
                bytes.clear();
                bytes.extend(row.iter().flat_map(|sample| sample.to_be_bytes()));
                list.extend_from_slice(&sha256(&bytes));
            }
        }
        sha256(&list)
    }
}

/// Pixmaps are equal when they look the same in the same place; memory layout does not count.
impl PartialEq for Pixmap {
    fn eq(&self, other: &Self) -> bool {
        self.area == other.area
            && self.format == other.format
            && self.resolution == other.resolution
            && (self.area.y0..self.area.y1).all(|y| match self.format.depth {
                Depth::Eight => self.row_8(y) == other.row_8(y),
                Depth::Sixteen => self.row_16(y) == other.row_16(y),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 1 << 20;

    fn pixmap(space: ColorSpace, alpha: AlphaChannel, width: i32, samples: &[u8]) -> Pixmap {
        let format = PixelFormat::new(space).with_alpha(alpha);
        let stride = width as usize * format.channels();
        let height = (samples.len() / stride) as i32;
        Pixmap::from_samples(
            IntRect::new(0, 0, width, height),
            format,
            stride,
            Samples::Eight(samples.to_vec()),
        )
        .expect("sizes match")
    }

    fn bytes(pixmap: &Pixmap) -> &[u8] {
        match pixmap.samples() {
            Samples::Eight(samples) => samples,
            Samples::Sixteen(_) => panic!("expected 8 bits"),
        }
    }

    #[test]
    fn oversized_pixmaps_fail_before_allocating() {
        let format = PixelFormat::new(ColorSpace::device_rgb());
        let page = IntRect::new(0, 0, 833_333, 833_333);
        assert_eq!(
            Pixmap::new(page, format.clone(), 512 << 20).err(),
            Some(PixmapError::LimitExceeded)
        );
        assert_eq!(
            Pixmap::new(IntRect::INFINITE, format.clone(), LIMIT).err(),
            Some(PixmapError::InvalidArea)
        );
        assert!(Pixmap::new(IntRect::default(), format, LIMIT).is_err());
    }

    #[test]
    fn rows_respect_the_stride() {
        let format = PixelFormat::new(ColorSpace::device_gray());
        let samples = Samples::Eight(vec![1, 2, 99, 3, 4]);
        let area = IntRect::new(5, 7, 7, 9);
        let pixmap = Pixmap::from_samples(area, format.clone(), 3, samples).expect("enough");
        assert_eq!(pixmap.row_8(8), Some(&[3, 4][..]));
        assert_eq!(pixmap.row_8(9), None);
        assert_eq!(pixmap.row_16(8), None);
        assert_eq!(
            pixmap
                .crop(IntRect::new(6, 0, 99, 99))
                .expect("overlaps")
                .row_8(7),
            Some(&[2][..])
        );
        let short = Samples::Eight(vec![0; 4]);
        assert!(Pixmap::from_samples(area, format, 3, short).is_err());
    }

    #[test]
    fn clearing_gives_paper_or_nothing() {
        let area = IntRect::new(0, 0, 1, 1);
        let format = PixelFormat {
            spots: Arc::new([String::from("Gold")]),
            ..PixelFormat::new(ColorSpace::device_rgb()).with_alpha(AlphaChannel::Premultiplied)
        };
        let mut pixmap = Pixmap::new(area, format, LIMIT).expect("small");
        pixmap.clear(Background::Paper);
        assert_eq!(bytes(&pixmap), [255, 255, 255, 0, 255]);
        pixmap.clear(Background::Transparent);
        assert_eq!(bytes(&pixmap), [0; 5]);
    }

    #[test]
    fn conversion_keeps_alpha_premultiplied() {
        let gray = pixmap(
            ColorSpace::device_gray(),
            AlphaChannel::Premultiplied,
            2,
            &[64, 128, 200, 255],
        );
        let rgb = gray
            .convert(&ColorSpace::device_rgb(), ColorParams::default())
            .expect("known spaces");
        assert_eq!(bytes(&rgb), [64, 64, 64, 128, 200, 200, 200, 255]);
        let deep = gray.to_depth(Depth::Sixteen).expect("small");
        assert_eq!(deep.row_16(0).map(|row| row[1]), Some(128 * 257));
        assert_eq!(deep.to_depth(Depth::Eight).expect("small"), gray);
        assert_eq!(bytes(&gray.to_opaque().expect("gray")), [191, 200]);
    }

    #[test]
    fn color_changes_match_their_names() {
        let rgb = ColorSpace::device_rgb;
        let mut image = pixmap(rgb(), AlphaChannel::None, 1, &[0, 128, 255]);
        image.invert();
        assert_eq!(bytes(&image), [255, 127, 0]);
        let mut image = pixmap(rgb(), AlphaChannel::None, 2, &[0, 0, 0, 255, 255, 255]);
        image
            .tint(ColorRgba8::rgb(10, 20, 30), ColorRgba8::rgb(200, 210, 220))
            .expect("RGB");
        assert_eq!(bytes(&image), [10, 20, 30, 200, 210, 220]);
        let mut image = pixmap(rgb(), AlphaChannel::None, 2, &[255, 255, 255, 0, 0, 0]);
        image.invert_luminance().expect("RGB");
        assert_eq!(bytes(&image), [0, 0, 0, 255, 255, 255]);
        let mut image = pixmap(ColorSpace::device_gray(), AlphaChannel::None, 1, &[128]);
        image.gamma(2.0);
        assert_eq!(bytes(&image), [64]);
    }

    #[test]
    fn subsampling_averages_partial_blocks() {
        let image = pixmap(
            ColorSpace::device_gray(),
            AlphaChannel::None,
            3,
            &[0, 100, 50, 100, 200, 70, 8, 10, 3],
        );
        let half = image.subsample(1).expect("small");
        assert_eq!((half.width(), half.height()), (2, 2));
        assert_eq!(bytes(&half), [100, 60, 9, 3]);
    }

    #[test]
    fn digests_see_pixels_but_not_layout() {
        let format = PixelFormat::new(ColorSpace::device_gray());
        let area = IntRect::new(0, 0, 1, 2);
        let make = |stride, samples| {
            Pixmap::from_samples(area, format.clone(), stride, Samples::Eight(samples))
                .expect("enough samples")
        };
        let tight = make(1, vec![1, 2]);
        assert_eq!(tight.digest(), make(3, vec![1, 0, 0, 2]).digest());
        assert_ne!(tight.digest(), make(1, vec![1, 3]).digest());
    }
}
