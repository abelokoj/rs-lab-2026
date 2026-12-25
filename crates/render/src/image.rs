//! Images: decoding at a useful size, shrinking, converting, and placing on the pixel grid.

use std::borrow::Cow;
use std::sync::Arc;

use rupdf_codec::CodecError;
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind};
use rupdf_core::{IntRect, Matrix, Rect};
use rupdf_display::{
    Image, ImageFit, ImageRequest, ImageSourceError, Interpolation, Raster, RasterSamples,
};

use crate::Depth;
use crate::cache::{ImageKey, RenderCache};
use crate::coverage::{Coverage, CoverageBuilder};
use crate::geom::{Affine, Vec2};
use crate::inks::{Inks, Link};
use crate::layer::{RowBuffer, RowSource};
use crate::options::{ImageFilter, RenderOptions};
use crate::sample::{Sample, Samples, premultiply, unpremultiply, with_samples};

/// The area every image covers before its transform.
pub(crate) const UNIT_SQUARE: Rect = Rect {
    x0: 0.0,
    y0: 0.0,
    x1: 1.0,
    y1: 1.0,
};
/// Image pixels this many times larger than page pixels are meant to be seen, as in bar codes.
const SHARP_FROM: f64 = 6.0;
/// Most halvings asked of a decoder.
const MAX_REDUCE: u8 = 7;

/// An image resized and converted for one use.
pub(crate) struct Prepared {
    width: usize,
    height: usize,
    /// Samples per pixel: premultiplied colorants and alpha, or one coverage value.
    channels: usize,
    samples: Samples,
    /// Keeps the image alive, whose address is part of the cache key.
    _image: Image,
}

/// Where an image lies on the pixel grid.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Placement {
    /// The pixels it fills, when its sides follow the axes.
    pub(crate) rect: Option<IntRect>,
    /// Maps the unit square to pixels, moved to the borders of `rect`.
    matrix: Affine,
    /// Pixels along the width and the height of the image.
    lengths: (f64, f64),
}

impl Placement {
    /// Without a `fit`, the image keeps its exact place between pixels.
    ///
    /// Returns `None` when the image covers no pixel.
    pub(crate) fn new(matrix: Matrix, fit: Option<ImageFit>) -> Option<Self> {
        if !matrix.is_finite() {
            return None;
        }
        let exact = Affine::from(matrix);
        let Some(fit) = fit.filter(|_| matrix.is_rectilinear()) else {
            exact.invert()?;
            return Some(Self {
                rect: None,
                matrix: exact,
                lengths: (exact.a.hypot(exact.b), exact.c.hypot(exact.d)),
            });
        };
        let bounds = matrix.transform_rect(UNIT_SQUARE);
        let rect = match fit {
            ImageFit::Cover => {
                let rect = bounds.round_out_within(1e-3);
                IntRect {
                    x1: rect.x1.max(rect.x0.saturating_add(1)),
                    y1: rect.y1.max(rect.y0.saturating_add(1)),
                    ..rect
                }
            }
            ImageFit::Tiled => IntRect {
                x0: bounds.x0.round() as i32,
                y0: bounds.y0.round() as i32,
                x1: bounds.x1.round() as i32,
                y1: bounds.y1.round() as i32,
            },
        };
        if rect.is_empty() {
            return None;
        }
        let (width, height) = (f64::from(rect.width()), f64::from(rect.height()));
        let (left, top) = (f64::from(rect.x0), f64::from(rect.y0));
        let side = |negative: bool, start: f64, length: f64| {
            if negative {
                (-length, start + length)
            } else {
                (length, start)
            }
        };
        let is_turned = matrix.a.abs().max(matrix.d.abs()) < matrix.b.abs().max(matrix.c.abs());
        let (matrix, lengths) = if is_turned {
            let (c, e) = side(matrix.c < 0.0, left, width);
            let (b, f) = side(matrix.b < 0.0, top, height);
            let matrix = Affine {
                a: 0.0,
                b,
                c,
                d: 0.0,
                e,
                f,
            };
            (matrix, (height, width))
        } else {
            let (a, e) = side(matrix.a < 0.0, left, width);
            let (d, f) = side(matrix.d < 0.0, top, height);
            let matrix = Affine {
                a,
                b: 0.0,
                c: 0.0,
                d,
                e,
                f,
            };
            (matrix, (width, height))
        };
        Some(Self {
            rect: Some(rect),
            matrix,
            lengths,
        })
    }

    /// The size to which an image is shrunk; images are never enlarged beforehand.
    fn size(&self, image: &Image) -> (u32, u32) {
        let limit = |length: f64, own: u32| (length.ceil().max(1.0) as u32).min(own.max(1));
        (
            limit(self.lengths.0, image.width()),
            limit(self.lengths.1, image.height()),
        )
    }

    /// Maps pixels of the page to pixels of the prepared image.
    fn to_image(self, image: &Prepared) -> Option<Affine> {
        // The top row of an image is at y = 1.
        let (width, height) = (image.width as f64, image.height as f64);
        let from_unit = Affine {
            a: width,
            b: 0.0,
            c: 0.0,
            d: -height,
            e: 0.0,
            f: height,
        };
        if let (Some(rect), true) = (self.rect, self.matrix.b == 0.0 && self.matrix.c == 0.0) {
            // Written out so that an image of the same size maps with factors of exactly 1.
            let x = width / f64::from(rect.width());
            let y = height / f64::from(rect.height());
            let (left, right) = (f64::from(rect.x0), f64::from(rect.x1));
            let (top, bottom) = (f64::from(rect.y0), f64::from(rect.y1));
            let (a, e) = if self.matrix.a > 0.0 {
                (x, -left * x)
            } else {
                (-x, right * x)
            };
            // With y down, the usual image has a negative d.
            let (d, f) = if self.matrix.d < 0.0 {
                (y, -top * y)
            } else {
                (-y, bottom * y)
            };
            return Some(Affine {
                a,
                b: 0.0,
                c: 0.0,
                d,
                e,
                f,
            });
        }
        Some(self.matrix.invert()?.then(&from_unit))
    }

    fn sampler(
        &self,
        image: &Image,
        prepared: Arc<Prepared>,
        filter: ImageFilter,
    ) -> Option<Sampler> {
        let (width, height) = (prepared.width as f64, prepared.height as f64);
        let enlarged = (self.lengths.0 / width).max(self.lengths.1 / height);
        let is_exact = self.rect.is_some() && self.lengths == (width, height);
        let filter = match (image.interpolation(), filter) {
            _ if is_exact => ImageFilter::Nearest,
            (Interpolation::Nearest, _) => ImageFilter::Nearest,
            (Interpolation::Smooth, ImageFilter::Nearest) => ImageFilter::Linear,
            (Interpolation::Automatic, _) if enlarged >= SHARP_FROM => ImageFilter::Nearest,
            (_, filter) => filter,
        };
        Some(Sampler {
            matrix: self.to_image(&prepared)?,
            image: prepared,
            filter,
        })
    }
}

/// Loads images through the cache.
pub(crate) struct Loader<'a> {
    pub(crate) options: &'a RenderOptions,
    pub(crate) cache: &'a RenderCache,
    pub(crate) depth: Depth,
}

/// The colors an image is converted from and to.
pub(crate) struct Conversion<'a> {
    pub(crate) inks: &'a Inks,
    pub(crate) source: ColorSpace,
    pub(crate) params: ColorParams,
    pub(crate) link: Link,
}

impl Loader<'_> {
    /// Prepares an image with colors, and its soft mask.
    pub(crate) fn colors(
        &self,
        image: &Image,
        placement: &Placement,
        alpha: f32,
        conversion: &Conversion<'_>,
    ) -> Result<Option<ImageRows>, ImageSourceError> {
        let size = placement.size(image);
        let key = ImageKey {
            id: image.id(),
            size,
            colors: Some((
                conversion.source.clone(),
                conversion.inks.space.clone(),
                conversion.params,
            )),
            depth: self.depth,
        };
        let prepared = match self.cache.images.get(&key) {
            Some(prepared) => prepared,
            None => {
                let prepared = match self.depth {
                    Depth::Eight => self.convert::<u8>(image, size, conversion)?,
                    Depth::Sixteen => self.convert::<u16>(image, size, conversion)?,
                };
                let cost = prepared.bytes();
                self.cache.images.insert(key, Arc::new(prepared), cost)
            }
        };
        let filter = self.options.image_filter;
        let Some(colors) = placement.sampler(image, prepared, filter) else {
            return Ok(None);
        };
        let mask = match image.soft_mask() {
            Some(mask) => {
                let prepared = self.mask(mask, placement.size(mask))?;
                placement.sampler(mask, prepared, filter)
            }
            None => None,
        };
        Ok(Some(ImageRows {
            colors,
            mask,
            alpha,
        }))
    }

    /// Computes the coverage of a stencil for the pixels in `window`.
    pub(crate) fn stencil(
        &self,
        image: &Image,
        placement: &Placement,
        window: IntRect,
    ) -> Result<Coverage, ImageSourceError> {
        let prepared = self.mask(image, placement.size(image))?;
        let filter = self.options.image_filter;
        let Some(sampler) = placement.sampler(image, prepared, filter) else {
            return Ok(Coverage::default());
        };
        let window = placement.rect.map_or(window, |rect| window.intersect(rect));
        let mut builder = CoverageBuilder::new(window.y0);
        let mut row = vec![0_u8; window.width() as usize];
        for y in window.y0..window.y1 {
            sampler.row(y, window.x0, 1, &mut row);
            builder.dense(window.x0, &row);
            builder.end_row();
        }
        Ok(builder.finish())
    }

    fn mask(&self, image: &Image, size: (u32, u32)) -> Result<Arc<Prepared>, ImageSourceError> {
        // Coverage has 8 bits, so masks do too.
        let key = ImageKey {
            id: image.id(),
            size,
            colors: None,
            depth: Depth::Eight,
        };
        if let Some(prepared) = self.cache.images.get(&key) {
            return Ok(prepared);
        }
        let raster = self.decode(image, reduction(image, size))?;
        if raster.components != 1 {
            return Err(ImageSourceError::Invalid("mask with several components"));
        }
        let mut samples = samples_as::<u8>(&raster, Scale::Fraction);
        if raster.has_alpha {
            samples = samples
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pixel| pixel[0])
                .collect();
        }
        let (width, height) = (raster.width as usize, raster.height as usize);
        let target = shrunk_size((width, height), size);
        let samples = shrink(samples, (width, height), 1, target);
        let prepared = Prepared {
            width: target.0,
            height: target.1,
            channels: 1,
            samples: Samples::Eight(samples.into_owned()),
            _image: image.clone(),
        };
        let cost = prepared.bytes();
        Ok(self.cache.images.insert(key, Arc::new(prepared), cost))
    }

    fn decode(&self, image: &Image, reduce: u8) -> Result<Arc<Raster>, ImageSourceError> {
        let request = ImageRequest {
            reduce,
            limit: self.options.limits.max_bitmap,
        };
        let raster = image.decode(request, &self.options.cancel)?;
        let channels = usize::from(raster.components) + usize::from(raster.has_alpha);
        let needed = (raster.width as usize)
            .checked_mul(raster.height as usize)
            .and_then(|pixels| pixels.checked_mul(channels));
        let found = match &raster.samples {
            RasterSamples::Eight(samples) => samples.len(),
            RasterSamples::Sixteen(samples) => samples.len(),
        };
        if raster.components == 0 || needed.is_none_or(|needed| needed == 0 || needed > found) {
            return Err(ImageSourceError::Invalid("missing samples"));
        }
        Ok(raster)
    }

    fn convert<S: Sample>(
        &self,
        image: &Image,
        size: (u32, u32),
        conversion: &Conversion<'_>,
    ) -> Result<Prepared, ImageSourceError> {
        let reduce = reduction(image, size);
        let raster = self.decode(image, reduce)?;
        let source = &conversion.source;
        let components = source.components();
        if usize::from(raster.components) != components {
            return Err(ImageSourceError::Invalid("wrong number of components"));
        }
        let (mut width, mut height) = (raster.width as usize, raster.height as usize);
        let target = shrunk_size((width, height), size);
        let colorants = conversion.inks.colorants();
        // Checked before anything of this size is allocated.
        let is_index = source.kind() == ColorSpaceKind::Indexed;
        let pixels = if is_index {
            width * height
        } else {
            target.0 * target.1
        };
        let bytes = pixels
            .checked_mul(colorants + 1)
            .and_then(|samples| samples.checked_mul(size_of::<S>()));
        if bytes.is_none_or(|bytes| bytes > self.options.limits.max_bitmap) {
            return Err(ImageSourceError::Codec(CodecError::LimitExceeded));
        }
        let channels = components + usize::from(raster.has_alpha);
        let scale = if is_index {
            Scale::Index
        } else {
            Scale::Fraction
        };
        let mut samples = samples_as::<S>(&raster, scale);
        if let (Some(matte), Some(mask)) = (image.matte(), image.soft_mask()) {
            let mask = self.decode(mask, reduce)?;
            remove_matte(
                samples.to_mut(),
                (width, height),
                channels,
                source,
                matte,
                &mask,
            );
        }
        if !is_index {
            if raster.has_alpha && target != (width, height) {
                for pixel in samples.to_mut().chunks_exact_mut(channels) {
                    premultiply(pixel, components);
                }
                samples = shrink(samples, (width, height), channels, target);
                for pixel in samples.to_mut().chunks_exact_mut(channels) {
                    unpremultiply(pixel, components);
                }
            } else {
                samples = shrink(samples, (width, height), channels, target);
            }
            (width, height) = target;
        }
        let mut converted = vec![S::MAX; width * height * (colorants + 1)];
        if raster.has_alpha {
            conversion
                .link
                .convert_samples(source, &samples, &mut converted, colorants, true);
            for pixel in converted.chunks_exact_mut(colorants + 1) {
                premultiply(pixel, colorants);
            }
        } else {
            let mut colors = vec![S::default(); width * height * colorants];
            conversion
                .link
                .convert_samples(source, &samples, &mut colors, colorants, false);
            let pixels = converted.chunks_exact_mut(colorants + 1);
            for (pixel, color) in pixels.zip(colors.chunks_exact(colorants)) {
                pixel[..colorants].copy_from_slice(color);
            }
        }
        let converted = shrink(
            Cow::Owned(converted),
            (width, height),
            colorants + 1,
            target,
        )
        .into_owned();
        Ok(Prepared {
            width: target.0,
            height: target.1,
            channels: colorants + 1,
            samples: S::store(converted),
            _image: image.clone(),
        })
    }
}

impl Prepared {
    fn bytes(&self) -> usize {
        self.samples.len() * self.samples.depth().bytes() + size_of::<Self>()
    }
}

/// How often the size can be halved without falling below the size wanted.
fn reduction(image: &Image, (width, height): (u32, u32)) -> u8 {
    (0..MAX_REDUCE)
        .take_while(|shift| {
            image.width() >> (shift + 1) >= width && image.height() >> (shift + 1) >= height
        })
        .count() as u8
}

/// The size after shrinking, which is never larger than what was decoded.
fn shrunk_size((width, height): (usize, usize), wanted: (u32, u32)) -> (usize, usize) {
    (
        width.min(wanted.0 as usize).max(1),
        height.min(wanted.1 as usize).max(1),
    )
}

/// What the samples of a raster mean.
#[derive(Clone, Copy, PartialEq)]
enum Scale {
    /// A share of the largest sample.
    Fraction,
    /// The number of a table entry.
    Index,
}

/// The samples in another depth, borrowed when it is the same.
fn samples_as<S: Sample>(raster: &Raster, scale: Scale) -> Cow<'_, [S]> {
    let own = S::of_raster(&raster.samples);
    if !own.is_empty() {
        return Cow::Borrowed(own);
    }
    Cow::Owned(match (&raster.samples, scale) {
        (RasterSamples::Eight(samples), Scale::Fraction) => {
            samples.iter().map(|v| S::from_u8(*v)).collect()
        }
        (RasterSamples::Sixteen(samples), Scale::Fraction) => {
            samples.iter().map(|v| S::from_u16(*v)).collect()
        }
        (RasterSamples::Eight(samples), Scale::Index) => {
            samples.iter().map(|v| S::from_index(*v)).collect()
        }
        (RasterSamples::Sixteen(samples), Scale::Index) => samples
            .iter()
            .map(|v| S::from_index(u8::try_from(*v).unwrap_or(u8::MAX)))
            .collect(),
    })
}

/// Undoes earlier blending with a matte color: `c = m + (c' - m) / alpha`.
fn remove_matte<S: Sample>(
    samples: &mut [S],
    (width, height): (usize, usize),
    channels: usize,
    source: &ColorSpace,
    matte: &[f32],
    mask: &Raster,
) {
    let matte: Vec<f32> = (0..source.components())
        .map(|component| {
            let (low, high) = source.component_range(component);
            let value = matte.get(component).copied().unwrap_or(0.0);
            ((value - low) / (high - low)).clamp(0.0, 1.0)
        })
        .collect();
    let opacity = samples_as::<u16>(mask, Scale::Fraction);
    let step = usize::from(mask.components) + usize::from(mask.has_alpha);
    let (mask_width, mask_height) = (mask.width as usize, mask.height as usize);
    for (y, row) in samples
        .chunks_exact_mut(width * channels)
        .take(height)
        .enumerate()
    {
        // The mask should have the size of the image; the nearest pixel serves when it does not.
        let start = y * mask_height / height * mask_width;
        for (x, pixel) in row.chunks_exact_mut(channels).enumerate() {
            let index = (start + x * mask_width / width) * step;
            let alpha = opacity.get(index).map_or(1.0, |v| v.to_unit());
            for (sample, matte) in pixel.iter_mut().zip(&matte) {
                let value = if alpha > 0.0 {
                    matte + (sample.to_unit() - matte) / alpha
                } else {
                    *matte
                };
                *sample = S::from_unit(value);
            }
        }
    }
}

/// The source pixels that one shrunk pixel covers, and how much of the first and last.
struct Reach {
    first: usize,
    end: usize,
    first_weight: f32,
    last_weight: f32,
}

impl Reach {
    fn all(from: usize, to: usize) -> Vec<Self> {
        let (from_f, to_f) = (from as u64, to as u64);
        (0..to_f)
            .map(|index| {
                // Exact in whole numbers of 1 / `to` source pixels.
                let (start, end) = (index * from_f, (index + 1) * from_f);
                let (first, last) = (start / to_f, (end - 1) / to_f);
                let share = |units: u64| units as f32 / to_f as f32;
                let (first_weight, last_weight) = if first == last {
                    (share(end - start), 0.0)
                } else {
                    (share((first + 1) * to_f - start), share(end - last * to_f))
                };
                Self {
                    first: first as usize,
                    end: last as usize + 1,
                    first_weight,
                    last_weight,
                }
            })
            .collect()
    }

    fn weight(&self, index: usize) -> f32 {
        if index == self.first {
            self.first_weight
        } else if index + 1 == self.end {
            self.last_weight
        } else {
            1.0
        }
    }
}

/// Shrinks interleaved pixels by averaging all source pixels under each new one.
fn shrink<S: Sample>(
    samples: Cow<'_, [S]>,
    (width, height): (usize, usize),
    channels: usize,
    (new_width, new_height): (usize, usize),
) -> Cow<'_, [S]> {
    if (width, height) == (new_width, new_height) {
        return samples;
    }
    let columns = Reach::all(width, new_width);
    let rows = Reach::all(height, new_height);
    let scale = (new_width as f32 / width as f32) * (new_height as f32 / height as f32);
    let mut out = Vec::with_capacity(new_width * new_height * channels);
    let mut line = vec![0.0_f32; new_width * channels];
    let mut sums = line.clone();
    let mut loaded = None;
    for reach in &rows {
        sums.fill(0.0);
        for y in reach.first..reach.end {
            if loaded != Some(y) {
                let start = y * width * channels;
                let row = samples.get(start..start + width * channels).unwrap_or(&[]);
                average_row(row, channels, &columns, &mut line);
                loaded = Some(y);
            }
            let weight = reach.weight(y);
            for (sum, value) in sums.iter_mut().zip(&line) {
                *sum += weight * value;
            }
        }
        out.extend(sums.iter().map(|sum| S::from_unit(sum * scale)));
    }
    Cow::Owned(out)
}

fn average_row<S: Sample>(row: &[S], channels: usize, columns: &[Reach], line: &mut [f32]) {
    for (reach, out) in columns.iter().zip(line.chunks_exact_mut(channels)) {
        out.fill(0.0);
        let pixels = row
            .get(reach.first * channels..reach.end * channels)
            .unwrap_or(&[]);
        for (index, pixel) in pixels.chunks_exact(channels).enumerate() {
            let weight = reach.weight(reach.first + index);
            for (sum, sample) in out.iter_mut().zip(pixel) {
                *sum += weight * sample.to_unit();
            }
        }
    }
}

/// Reads an image at any position.
#[derive(Clone)]
struct Sampler {
    image: Arc<Prepared>,
    /// Maps pixels of the page to pixels of the image.
    matrix: Affine,
    filter: ImageFilter,
}

impl Sampler {
    /// Writes the pixels from `x0` on; only the first `channels` samples of each are written.
    fn row<S: Sample>(&self, y: i32, x0: i32, channels: usize, out: &mut [S]) {
        let samples = S::of(&self.image.samples);
        let center = |x: i32| {
            self.matrix
                .apply(Vec2::new(f64::from(x) + 0.5, f64::from(y) + 0.5))
        };
        let is_copy = self.filter == ImageFilter::Nearest
            && self.matrix.a == 1.0
            && self.matrix.b == 0.0
            && channels == self.image.channels;
        if is_copy {
            let start = center(x0);
            if start.x >= 0.0 && start.y >= 0.0 && start.y < self.image.height as f64 {
                let first = start.y as usize * self.image.width + start.x as usize;
                let source = samples.get(first * channels..first * channels + out.len());
                let fits = start.x as usize + out.len() / channels <= self.image.width;
                if let (Some(source), true) = (source, fits) {
                    out.copy_from_slice(source);
                    return;
                }
            }
        }
        for (x, pixel) in (x0..).zip(out.chunks_exact_mut(channels)) {
            let at = center(x);
            match self.filter {
                ImageFilter::Nearest => {
                    let from = self.pixel(samples, at.x.floor(), at.y.floor());
                    for (o, i) in pixel.iter_mut().zip(from) {
                        *o = *i;
                    }
                }
                ImageFilter::Linear => {
                    self.mix(samples, at, pixel, 0.0, |t| [1.0 - t, t, 0.0, 0.0]);
                }
                ImageFilter::Cubic => self.mix(samples, at, pixel, -1.0, cubic_weights),
            }
        }
    }

    /// The nearest pixel to a position in whole pixels.
    fn pixel<'a, S>(&self, samples: &'a [S], x: f64, y: f64) -> &'a [S] {
        // Casts turn negative numbers into 0.
        let x = (x as usize).min(self.image.width - 1);
        let y = (y as usize).min(self.image.height - 1);
        let start = (y * self.image.width + x) * self.image.channels;
        samples
            .get(start..start + self.image.channels)
            .unwrap_or(&[])
    }

    /// Mixes the pixels around a position, starting `offset` pixels from the one before it.
    fn mix<S: Sample>(
        &self,
        samples: &[S],
        at: Vec2,
        out: &mut [S],
        offset: f64,
        weights: impl Fn(f32) -> [f32; 4],
    ) {
        let (x, y) = (at.x - 0.5, at.y - 0.5);
        let (left, top) = (x.floor(), y.floor());
        let across = weights((x - left) as f32);
        let down = weights((y - top) as f32);
        let mut row_index = offset;
        // Colors may not exceed alpha, which is the last sample.
        let mut pixels: [&[S]; 16] = [&[]; 16];
        let mut factors = [0.0_f32; 16];
        for (row, down) in down.into_iter().enumerate() {
            let mut column_index = offset;
            for (column, across) in across.into_iter().enumerate() {
                let factor = across * down;
                if factor != 0.0 {
                    let index = row * 4 + column;
                    pixels[index] = self.pixel(samples, left + column_index, top + row_index);
                    factors[index] = factor;
                }
                column_index += 1.0;
            }
            row_index += 1.0;
        }
        for (channel, sample) in out.iter_mut().enumerate() {
            let mut sum = 0.0;
            for (pixel, factor) in pixels.iter().zip(factors) {
                if let Some(value) = pixel.get(channel) {
                    sum += value.to_unit() * factor;
                }
            }
            *sample = S::from_unit(sum);
        }
        if let Some((alpha, colors)) = out.split_last_mut() {
            for color in colors {
                if color.to_u16() > alpha.to_u16() {
                    *color = *alpha;
                }
            }
        }
    }
}

/// Catmull-Rom weights for the pixels at -1, 0, 1, and 2.
fn cubic_weights(t: f32) -> [f32; 4] {
    [
        ((-0.5 * t + 1.0) * t - 0.5) * t,
        (1.5 * t - 2.5) * t * t + 1.0,
        ((-1.5 * t + 2.0) * t + 0.5) * t,
        (0.5 * t - 0.5) * t * t,
    ]
}

/// Paints an image with colors.
pub(crate) struct ImageRows {
    colors: Sampler,
    mask: Option<Sampler>,
    alpha: f32,
}

impl RowSource for ImageRows {
    fn fill(&mut self, y: i32, x0: i32, _x1: i32, out: &mut RowBuffer) {
        with_samples!(&mut out.samples, samples => self.fill_in(y, x0, samples));
    }
}

impl ImageRows {
    fn fill_in<S: Sample>(&self, y: i32, x0: i32, out: &mut [S]) {
        let channels = self.colors.image.channels;
        self.colors.row(y, x0, channels, out);
        let alpha = S::from_unit(self.alpha);
        if let Some(mask) = &self.mask {
            let mut opacity = vec![0_u8; out.len() / channels];
            mask.row(y, x0, 1, &mut opacity);
            for (pixel, opacity) in out.chunks_exact_mut(channels).zip(opacity) {
                let opacity = S::from_u8(opacity).mul(alpha);
                for sample in pixel {
                    *sample = sample.mul(opacity);
                }
            }
        } else if alpha != S::MAX {
            for sample in out {
                *sample = sample.mul(alpha);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rupdf_color::Separations;
    use rupdf_core::CancelToken;
    use rupdf_display::{ImageKind, ImageSource};

    use super::*;

    struct Fixed(Raster);

    impl ImageSource for Fixed {
        fn decode(
            &self,
            _: ImageRequest,
            _: &CancelToken,
        ) -> Result<Arc<Raster>, ImageSourceError> {
            Ok(Arc::new(self.0.clone()))
        }
    }

    fn gray(width: u32, height: u32, samples: &[u8]) -> Image {
        let raster = Raster {
            width,
            height,
            components: 1,
            has_alpha: false,
            samples: RasterSamples::Eight(samples.to_vec()),
        };
        let kind = ImageKind::Color(ColorSpace::device_gray());
        Image::new((width, height), 8, kind, Arc::new(Fixed(raster)))
    }

    fn draw(image: &Image, matrix: Matrix, window: IntRect) -> Vec<u8> {
        let options = RenderOptions::default();
        let cache = RenderCache::new(1 << 20);
        let loader = Loader {
            options: &options,
            cache: &cache,
            depth: Depth::Eight,
        };
        let space = ColorSpace::device_gray();
        let inks = Inks::new(&space, Separations::new()).expect("gray");
        let params = ColorParams::default();
        let conversion = Conversion {
            inks: &inks,
            source: space.clone(),
            params,
            link: inks.link(&space, params).expect("gray"),
        };
        let placement = Placement::new(matrix, Some(ImageFit::Cover)).expect("visible");
        let mut rows = loader
            .colors(image, &placement, 1.0, &conversion)
            .expect("decodes")
            .expect("not flat");
        let mut out = Vec::new();
        for y in window.y0..window.y1 {
            let mut buffer = RowBuffer::new(Depth::Eight);
            buffer.samples.reset(window.width() as usize * 2);
            rows.fill(y, window.x0, window.x1, &mut buffer);
            out.extend(
                u8::of(&buffer.samples)
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pixel| pixel[0]),
            );
        }
        out
    }

    /// Draws upright into `width` by `height` pixels.
    fn upright(width: f32, height: f32) -> Matrix {
        Matrix::new(width, 0.0, 0.0, -height, 0.0, height)
    }

    #[test]
    fn images_of_the_same_size_are_copied() {
        let image = gray(2, 2, &[1, 2, 3, 4]);
        let window = IntRect::new(0, 0, 2, 2);
        assert_eq!(draw(&image, upright(2.0, 2.0), window), [1, 2, 3, 4]);
        let mirrored = Matrix::new(-2.0, 0.0, 0.0, -2.0, 2.0, 2.0);
        assert_eq!(draw(&image, mirrored, window), [2, 1, 4, 3]);
        let flipped = Matrix::new(2.0, 0.0, 0.0, 2.0, 0.0, 0.0);
        assert_eq!(draw(&image, flipped, window), [3, 4, 1, 2]);
        // A quarter turn clockwise: the left column becomes the top row.
        let turned = Matrix::new(0.0, 2.0, 2.0, 0.0, 0.0, 0.0);
        assert_eq!(draw(&image, turned, window), [3, 1, 4, 2]);
    }

    #[test]
    fn shrinking_averages_every_pixel() {
        let image = gray(4, 2, &[0, 100, 10, 30, 200, 100, 50, 70]);
        assert_eq!(
            draw(&image, upright(2.0, 1.0), IntRect::new(0, 0, 2, 1)),
            [100, 40]
        );
        let uneven = gray(3, 1, &[30, 60, 90]);
        assert_eq!(
            draw(&uneven, upright(2.0, 1.0), IntRect::new(0, 0, 2, 1)),
            [40, 80]
        );
    }

    #[test]
    fn enlarging_is_smooth_up_to_a_point() {
        let image = gray(2, 1, &[0, 100]);
        assert_eq!(
            draw(&image, upright(4.0, 1.0), IntRect::new(0, 0, 4, 1)),
            [0, 25, 75, 100]
        );
        let sharp = image.with_interpolation(Interpolation::Nearest);
        assert_eq!(
            draw(&sharp, upright(4.0, 1.0), IntRect::new(0, 0, 4, 1)),
            [0, 0, 100, 100]
        );
    }

    #[test]
    fn cubic_weights_add_up_to_one() {
        for step in 0..=10_u8 {
            let sum: f32 = cubic_weights(f32::from(step) / 10.0).iter().sum();
            assert!((sum - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn a_matte_is_taken_out() {
        let mask = gray(1, 1, &[128]);
        // Color 200 blended with a matte of 0 at half opacity.
        let image = gray(1, 1, &[100]).with_soft_mask(mask, Some(Arc::new([0.0])));
        let got = draw(&image, upright(1.0, 1.0), IntRect::new(0, 0, 1, 1));
        // The result is premultiplied again.
        assert!(got[0].abs_diff(100) <= 1, "{got:?}");
    }

    #[test]
    fn tiled_images_share_their_borders() {
        let place = |x0: f32, x1: f32| {
            let matrix = Matrix::new(x1 - x0, 0.0, 0.0, 5.0, x0, 0.0);
            Placement::new(matrix, Some(ImageFit::Tiled))
                .and_then(|placement| placement.rect)
                .map(|rect| (rect.x0, rect.x1))
        };
        assert_eq!(place(0.0, 3.4), Some((0, 3)));
        assert_eq!(place(3.4, 6.7), Some((3, 7)));
        assert_eq!(place(3.1, 3.2), None);
    }

    #[test]
    fn missing_samples_are_an_error() {
        let options = RenderOptions::default();
        let cache = RenderCache::new(0);
        let loader = Loader {
            options: &options,
            cache: &cache,
            depth: Depth::Eight,
        };
        assert!(loader.mask(&gray(9, 9, &[1, 2]), (9, 9)).is_err());
    }
}
