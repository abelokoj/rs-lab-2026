//! Surfaces that receive paint: the page, transparency groups, and masks.
//!
//! The formulas are those of ISO 32000-2, 11.4, for premultiplied colors. Shape is where an object
//! is, alpha is how opaque it is there; they only differ inside knockout groups.

use std::sync::Arc;

use rupdf_color::{ColorSpace, ComponentMask};
use rupdf_core::IntRect;
use rupdf_display::BlendMode;

use crate::blend::Blender;
use crate::coverage::{Cover, Coverage, CoverageBuilder, scale};
use crate::inks::{Inks, Link, Solid};
use crate::pixmap::MAX_COLORANTS;
use crate::sample::{Sample, Samples, premultiply, unpremultiply};
use crate::{AlphaChannel, Depth, Pixmap, PixmapError};

/// One number from 0 to 65535 for each pixel of an area.
#[derive(Debug, Clone)]
struct Plane {
    area: IntRect,
    values: Vec<u16>,
}

impl Plane {
    /// The caller has checked that a pixmap of this area fits the limits.
    fn new(area: IntRect) -> Self {
        Self {
            area,
            values: vec![0; area.width() as usize * area.height() as usize],
        }
    }

    fn start(&self, y: i32, x: i32) -> usize {
        y.abs_diff(self.area.y0) as usize * self.area.width() as usize
            + x.abs_diff(self.area.x0) as usize
    }

    fn part(&self, y: i32, x0: i32, x1: i32) -> &[u16] {
        let start = self.start(y, x0);
        self.values
            .get(start..start + x1.abs_diff(x0) as usize)
            .unwrap_or(&[])
    }

    fn part_mut(&mut self, y: i32, x0: i32, x1: i32) -> &mut [u16] {
        let start = self.start(y, x0);
        self.values
            .get_mut(start..start + x1.abs_diff(x0) as usize)
            .unwrap_or(&mut [])
    }
}

/// A horizontal stretch of pixels to paint, inside the layer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Run<'a> {
    pub(crate) y: i32,
    pub(crate) x0: i32,
    pub(crate) x1: i32,
    /// Geometry of the object and its clips.
    pub(crate) shape: Cover<'a>,
    /// Soft masks. Always full unless the layer tracks shape.
    pub(crate) opacity: Cover<'a>,
}

/// Colors for one run.
#[derive(Debug, Clone)]
pub(crate) struct RowBuffer {
    /// Premultiplied pixels: the colorants of the layer, then alpha.
    pub(crate) samples: Samples,
    /// Shape of each pixel; empty when it follows from alpha.
    pub(crate) shape: Vec<u16>,
}

impl RowBuffer {
    pub(crate) fn new(depth: Depth) -> Self {
        Self {
            samples: Samples::zeroed(depth, 0),
            shape: Vec::new(),
        }
    }

    /// Gives every pixel that is not transparent a full shape.
    pub(crate) fn shape_from_alpha(&mut self, colorants: usize) {
        fn painted<S: Sample>(samples: &[S], colorants: usize, out: &mut Vec<u16>) {
            out.extend(samples.chunks_exact(colorants + 1).map(|pixel| {
                if pixel[colorants] == S::default() {
                    0
                } else {
                    u16::MAX
                }
            }));
        }
        match &self.samples {
            Samples::Eight(samples) => painted(samples, colorants, &mut self.shape),
            Samples::Sixteen(samples) => painted(samples, colorants, &mut self.shape),
        }
    }
}

/// Computes the colors of pixels when they are needed.
pub(crate) trait RowSource {
    /// Fills `out`, whose samples are zero and sized for the pixels `x0..x1` of row `y`.
    fn fill(&mut self, y: i32, x0: i32, x1: i32, out: &mut RowBuffer);
}

/// What to paint a run with.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Colors<'a> {
    Solid(&'a Solid),
    Pixels(&'a RowBuffer),
}

/// How colors combine with what is there.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mixing {
    pub(crate) mode: BlendMode,
    /// The colorants that change.
    pub(crate) written: ComponentMask,
}

/// The kind of group to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GroupKind {
    pub(crate) isolated: bool,
    pub(crate) knockout: bool,
}

/// A surface under construction.
#[derive(Debug)]
pub(crate) struct Layer {
    pub(crate) pixmap: Pixmap,
    pub(crate) inks: Arc<Inks>,
    /// What a non-isolated group started with.
    backdrop: Option<Pixmap>,
    /// Alpha of the group alone, when there is a backdrop.
    own_alpha: Option<Plane>,
    /// Where the group has painted, when a knockout group needs to know.
    shape: Option<Plane>,
    is_knockout: bool,
}

impl Layer {
    /// Wraps a pixmap whose format matches `inks`.
    pub(crate) fn page(pixmap: Pixmap, inks: Arc<Inks>) -> Self {
        Self {
            pixmap,
            inks,
            backdrop: None,
            own_alpha: None,
            shape: None,
            is_knockout: false,
        }
    }

    /// Creates a transparent layer of its own.
    pub(crate) fn transparent(
        area: IntRect,
        inks: Arc<Inks>,
        depth: Depth,
        limit: usize,
    ) -> Result<Self, PixmapError> {
        let format = inks.format(AlphaChannel::Premultiplied, depth);
        Ok(Self::page(Pixmap::new(area, format, limit)?, inks))
    }

    /// Creates the layer of a group drawn on this one.
    pub(crate) fn group(
        &self,
        area: IntRect,
        inks: Arc<Inks>,
        kind: GroupKind,
        limit: usize,
    ) -> Result<Self, PixmapError> {
        let mut group = Self::transparent(area, inks, self.depth(), limit)?;
        group.is_knockout = kind.knockout;
        if self.tracks_shape() {
            group.shape = Some(Plane::new(area));
        }
        // In a knockout group, elements lie on what the group started with.
        let below = if self.is_knockout {
            self.backdrop.as_ref()
        } else {
            Some(&self.pixmap)
        };
        if let (false, Some(below)) = (kind.isolated, below) {
            match self.depth() {
                Depth::Eight => copy_opaque::<u8>(below, &mut group.pixmap),
                Depth::Sixteen => copy_opaque::<u16>(below, &mut group.pixmap),
            }
            group.backdrop = Some(group.pixmap.clone());
            group.own_alpha = Some(Plane::new(area));
        }
        Ok(group)
    }

    pub(crate) fn area(&self) -> IntRect {
        self.pixmap.area()
    }

    pub(crate) fn depth(&self) -> Depth {
        self.pixmap.format().depth
    }

    /// Whether each object replaces the ones before it.
    pub(crate) const fn is_knockout(&self) -> bool {
        self.is_knockout
    }

    /// Whether painting must keep geometry and soft masks apart.
    pub(crate) fn tracks_shape(&self) -> bool {
        self.is_knockout || self.shape.is_some()
    }

    /// Rough memory use in bytes.
    pub(crate) fn bytes(&self) -> usize {
        let planes = [&self.own_alpha, &self.shape]
            .into_iter()
            .flatten()
            .map(|plane| plane.values.len() * 2)
            .sum::<usize>();
        self.pixmap.bytes() + self.backdrop.as_ref().map_or(0, Pixmap::bytes) + planes
    }

    /// Paints one run.
    pub(crate) fn composite(&mut self, run: &Run<'_>, colors: Colors<'_>, mixing: Mixing) {
        match self.depth() {
            Depth::Eight => self.composite_in::<u8>(run, colors, mixing),
            Depth::Sixteen => self.composite_in::<u16>(run, colors, mixing),
        }
    }

    fn composite_in<S: Sample>(&mut self, run: &Run<'_>, colors: Colors<'_>, mixing: Mixing) {
        let all = ComponentMask::first(self.inks.colorants());
        let writes_all = mixing.written.bits() & all.bits() == all.bits();
        if mixing.mode == BlendMode::Normal && writes_all && !self.is_knockout {
            let channels = self.pixmap.channels();
            if let Some(pixels) = self.pixmap.part_mut::<S>(run.y, run.x0, run.x1) {
                paint_over(pixels, channels, run, colors);
            }
        } else {
            self.mix::<S>(run, colors, mixing);
        }
        self.track(run, colors);
    }

    /// Paints with a blend mode, overprinting, or knockout.
    fn mix<S: Sample>(&mut self, run: &Run<'_>, colors: Colors<'_>, mixing: Mixing) {
        let colorants = self.inks.colorants();
        let channels = self.pixmap.channels();
        let blender = Blender {
            mode: mixing.mode,
            polarity: self.inks.polarity,
            process: self.inks.process(),
        };
        let start = self
            .backdrop
            .as_ref()
            .filter(|_| self.is_knockout)
            .and_then(|backdrop| backdrop.part::<S>(run.y, run.x0, run.x1));
        let is_knockout = self.is_knockout;
        let Some(pixels) = self.pixmap.part_mut::<S>(run.y, run.x0, run.x1) else {
            return;
        };
        let mut below = [0.0_f32; MAX_COLORANTS + 1];
        let mut source = [0.0_f32; MAX_COLORANTS];
        let mut mixed = [0.0_f32; MAX_COLORANTS];
        if let Colors::Solid(solid) = colors {
            for (value, unit) in source.iter_mut().zip(&solid.unit) {
                *value = *unit;
            }
        }
        for (index, pixel) in pixels.chunks_exact_mut(channels).enumerate() {
            let (shape, alpha) = strength::<S>(run, colors, index, colorants);
            if shape <= 0.0 {
                continue;
            }
            // The object lies on what the group started with, or on everything painted so far.
            let under: &[S] = if is_knockout {
                start
                    .and_then(|row| row.get(index * channels..(index + 1) * channels))
                    .unwrap_or(&[])
            } else {
                pixel
            };
            below.fill(0.0);
            for (value, sample) in below.iter_mut().zip(under) {
                *value = sample.to_unit();
            }
            // Only a page can be without alpha, and it is not a knockout group.
            let under_alpha = if channels > colorants {
                below[colorants]
            } else {
                1.0
            };
            if let Colors::Pixels(buffer) = colors {
                let from = S::of(&buffer.samples);
                let from = from.get(index * (colorants + 1)..).unwrap_or(&[]);
                let own = from.get(colorants).map_or(0.0, |a| a.to_unit());
                let scale = if own > 0.0 { own.recip() } else { 0.0 };
                for (value, sample) in source[..colorants].iter_mut().zip(from) {
                    *value = (sample.to_unit() * scale).min(1.0);
                }
            }
            let scale = if under_alpha > 0.0 {
                under_alpha.recip()
            } else {
                0.0
            };
            let mut straight = [0.0_f32; MAX_COLORANTS];
            for (value, premultiplied) in straight[..colorants].iter_mut().zip(&below) {
                *value = (premultiplied * scale).min(1.0);
            }
            blender.blend(
                &straight[..colorants],
                &source[..colorants],
                &mut mixed[..colorants],
            );
            // Outside knockout groups, shape makes no difference.
            let shape = if is_knockout { shape } else { alpha };
            for colorant in 0..colorants {
                let blended = if mixing.written.contains(colorant) {
                    mixed[colorant]
                } else {
                    straight[colorant]
                };
                let painted = (1.0 - under_alpha) * source[colorant] + under_alpha * blended;
                let value = (1.0 - shape) * pixel[colorant].to_unit()
                    + (shape - alpha) * below[colorant]
                    + alpha * painted;
                pixel[colorant] = S::from_unit(value);
            }
            if let Some(sample) = pixel.get_mut(colorants) {
                let value =
                    (1.0 - shape) * sample.to_unit() + (shape - alpha) * under_alpha + alpha;
                *sample = S::from_unit(value);
            }
        }
    }

    /// Updates the alpha and the shape of the group alone.
    fn track(&mut self, run: &Run<'_>, colors: Colors<'_>) {
        if self.own_alpha.is_none() && self.shape.is_none() {
            return;
        }
        let colorants = self.inks.colorants();
        let depth = self.depth();
        let strength = |index: usize| match depth {
            Depth::Eight => strength::<u8>(run, colors, index, colorants),
            Depth::Sixteen => strength::<u16>(run, colors, index, colorants),
        };
        if let Some(plane) = &mut self.own_alpha {
            let values = plane.part_mut(run.y, run.x0, run.x1);
            for (index, value) in values.iter_mut().enumerate() {
                let (shape, alpha) = strength(index);
                let kept = if self.is_knockout { shape } else { alpha };
                *value = u16::from_unit((1.0 - kept) * value.to_unit() + alpha);
            }
        }
        if let Some(plane) = &mut self.shape {
            let values = plane.part_mut(run.y, run.x0, run.x1);
            for (index, value) in values.iter_mut().enumerate() {
                let (shape, _) = strength(index);
                *value = u16::from_unit((1.0 - shape) * value.to_unit() + shape);
            }
        }
    }

    /// Turns a finished mask layer into coverage, changed by a table when one is given.
    pub(crate) fn to_mask(&self, kind: MaskSource, transfer: Option<&[u8; 256]>) -> Coverage {
        let area = self.area();
        let mut builder = CoverageBuilder::new(area.y0);
        let mut row = Vec::with_capacity(area.width() as usize);
        for y in area.y0..area.y1 {
            row.clear();
            match self.depth() {
                Depth::Eight => self.mask_row::<u8>(y, kind, &mut row),
                Depth::Sixteen => self.mask_row::<u16>(y, kind, &mut row),
            }
            if let Some(table) = transfer {
                for value in &mut row {
                    *value = table[usize::from(*value)];
                }
            }
            builder.dense(area.x0, &row);
            builder.end_row();
        }
        builder.finish()
    }

    fn mask_row<S: Sample>(&self, y: i32, kind: MaskSource, out: &mut Vec<u8>) {
        let colorants = self.inks.colorants();
        let process = self.inks.process();
        let pixels = self.pixmap.row::<S>(y).unwrap_or(&[]);
        out.extend(pixels.chunks_exact(self.pixmap.channels()).map(|pixel| {
            let alpha = pixel.get(colorants).copied().unwrap_or(S::MAX);
            match kind {
                MaskSource::Alpha => u8::from_u16(alpha.to_u16()),
                // The layer started opaque, so colors are not premultiplied.
                MaskSource::Luminosity => {
                    let mut color = [0.0; MAX_COLORANTS];
                    for (value, sample) in color.iter_mut().zip(pixel) {
                        *value = sample.to_unit();
                    }
                    u8::from_unit(self.inks.polarity.luminosity(&color[..process]))
                }
            }
        }));
    }
}

/// What a mask layer is measured by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaskSource {
    Alpha,
    Luminosity,
}

/// Copies pixels where both exist, adding full alpha if `from` has none.
fn copy_opaque<S: Sample>(from: &Pixmap, to: &mut Pixmap) {
    let area = from.area().intersect(to.area());
    let (channels, new_channels) = (from.channels(), to.channels());
    for y in area.y0..area.y1 {
        let source = from.part::<S>(y, area.x0, area.x1);
        let target = to.part_mut::<S>(y, area.x0, area.x1);
        if let (Some(source), Some(target)) = (source, target) {
            let pixels = source.chunks_exact(channels);
            for (i, o) in pixels.zip(target.chunks_exact_mut(new_channels)) {
                for (o, i) in o.iter_mut().zip(i.iter().chain([&S::MAX])) {
                    *o = *i;
                }
            }
        }
    }
}

/// The shape and the alpha of one pixel of a run.
fn strength<S: Sample>(
    run: &Run<'_>,
    colors: Colors<'_>,
    index: usize,
    colorants: usize,
) -> (f32, f32) {
    let shape = run.shape.at(index).to_unit();
    let opacity = run.opacity.at(index).to_unit();
    match colors {
        Colors::Solid(solid) => (shape, solid.alpha * shape * opacity),
        Colors::Pixels(buffer) => {
            let alpha = S::of(&buffer.samples)
                .get(index * (colorants + 1) + colorants)
                .map_or(0.0, |a| a.to_unit());
            let own = buffer.shape.get(index).map_or(1.0, |shape| shape.to_unit());
            // Rounding must not make alpha exceed shape.
            let own = own.max(alpha);
            (own * shape, alpha * shape * opacity)
        }
    }
}

/// Paints all colorants with the normal blend mode.
fn paint_over<S: Sample>(pixels: &mut [S], channels: usize, run: &Run<'_>, colors: Colors<'_>) {
    match colors {
        Colors::Solid(solid) => {
            let color = S::of(&solid.pixel);
            let Some(&alpha) = color.last() else {
                return;
            };
            if let (Cover::Uniform(shape), Cover::Uniform(opacity)) = (run.shape, run.opacity) {
                let level = S::from_u8(scale(shape, opacity));
                let color: Vec<S> = color.iter().map(|sample| sample.mul(level)).collect();
                let kept = alpha.mul(level).invert();
                if kept == S::default() {
                    for pixel in pixels.chunks_exact_mut(channels) {
                        pixel.copy_from_slice(&color[..channels]);
                    }
                } else {
                    for pixel in pixels.chunks_exact_mut(channels) {
                        for (below, sample) in pixel.iter_mut().zip(&color) {
                            *below = sample.add(below.mul(kept));
                        }
                    }
                }
                return;
            }
            for (index, pixel) in pixels.chunks_exact_mut(channels).enumerate() {
                over(pixel, color, alpha, run, index);
            }
        }
        Colors::Pixels(buffer) => {
            // A page without alpha has one sample less than the source.
            let Some(size) = S::of(&buffer.samples)
                .len()
                .checked_div(run.x1.abs_diff(run.x0) as usize)
                .filter(|size| *size >= channels)
            else {
                return;
            };
            let sources = S::of(&buffer.samples).chunks_exact(size);
            for (index, (pixel, color)) in
                pixels.chunks_exact_mut(channels).zip(sources).enumerate()
            {
                over(pixel, color, color[size - 1], run, index);
            }
        }
    }
}

/// Paints one premultiplied color over a pixel.
fn over<S: Sample>(pixel: &mut [S], color: &[S], alpha: S, run: &Run<'_>, index: usize) {
    let level = scale(run.shape.at(index), run.opacity.at(index));
    if level == 0 || alpha == S::default() {
        return;
    }
    if level == 255 && alpha == S::MAX {
        for (below, sample) in pixel.iter_mut().zip(color) {
            *below = *sample;
        }
        return;
    }
    let level = S::from_u8(level);
    let kept = alpha.mul(level).invert();
    for (below, sample) in pixel.iter_mut().zip(color) {
        *below = sample.mul(level).add(below.mul(kept));
    }
}

/// Hands a finished group to the layer below.
pub(crate) struct GroupRows<'a> {
    pub(crate) group: &'a Layer,
    /// Opacity of the whole group.
    pub(crate) alpha: f32,
    /// Converts colors when the layer below has other process colors.
    pub(crate) link: Option<Link>,
    /// Colorants of the layer below.
    pub(crate) colorants: usize,
}

impl RowSource for GroupRows<'_> {
    fn fill(&mut self, y: i32, x0: i32, x1: i32, out: &mut RowBuffer) {
        match self.group.depth() {
            Depth::Eight => self.fill_in::<u8>(y, x0, x1, out),
            Depth::Sixteen => self.fill_in::<u16>(y, x0, x1, out),
        }
        out.shape.clear();
        if let Some(plane) = &self.group.shape {
            out.shape.extend_from_slice(plane.part(y, x0, x1));
        }
    }
}

impl GroupRows<'_> {
    fn fill_in<S: Sample>(&self, y: i32, x0: i32, x1: i32, out: &mut RowBuffer) {
        let group = self.group;
        let own = group.inks.colorants();
        let Some(pixels) = group.pixmap.part::<S>(y, x0, x1) else {
            return;
        };
        let samples = S::of_mut(&mut out.samples);
        let mut result: Vec<S> = Vec::new();
        let pixels = if let (Some(backdrop), Some(alpha)) = (&group.backdrop, &group.own_alpha) {
            result.extend_from_slice(pixels);
            if let Some(backdrop) = backdrop.part::<S>(y, x0, x1) {
                remove_backdrop(&mut result, backdrop, alpha.part(y, x0, x1), own);
            }
            result.as_slice()
        } else {
            pixels
        };
        if let Some(link) = &self.link {
            let mut straight = pixels.to_vec();
            for pixel in straight.chunks_exact_mut(own + 1) {
                unpremultiply(pixel, own);
            }
            let source = &group.inks.space;
            // Spot colors pass through unchanged behind the process colors.
            convert_process(link, source, &straight, samples, own, self.colorants);
            for pixel in samples.chunks_exact_mut(self.colorants + 1) {
                premultiply(pixel, self.colorants);
            }
        } else {
            for (o, i) in samples.iter_mut().zip(pixels) {
                *o = *i;
            }
        }
        if self.alpha < 1.0 {
            let alpha = S::from_unit(self.alpha);
            for sample in samples {
                *sample = sample.mul(alpha);
            }
        }
    }
}

/// Converts the process part of straight pixels and copies spot colors and alpha.
fn convert_process<S: Sample>(
    link: &Link,
    source: &ColorSpace,
    input: &[S],
    output: &mut [S],
    colorants: usize,
    new_colorants: usize,
) {
    let process = source.components();
    let new_process = new_colorants + process - colorants;
    let count = input.len() / (colorants + 1);
    let mut colors = Vec::with_capacity(count * process);
    for pixel in input.chunks_exact(colorants + 1) {
        colors.extend_from_slice(&pixel[..process]);
    }
    let mut converted = vec![S::default(); count * new_process];
    link.convert_samples(source, &colors, &mut converted, new_process, false);
    for ((out, color), pixel) in output
        .chunks_exact_mut(new_colorants + 1)
        .zip(converted.chunks_exact(new_process))
        .zip(input.chunks_exact(colorants + 1))
    {
        out[..new_process].copy_from_slice(color);
        out[new_process..].copy_from_slice(&pixel[process..]);
    }
}

/// Takes the backdrop out of the result of a non-isolated group (11.4.8).
fn remove_backdrop<S: Sample>(
    pixels: &mut [S],
    backdrop: &[S],
    own_alpha: &[u16],
    colorants: usize,
) {
    let below = backdrop.chunks_exact(colorants + 1);
    for ((pixel, below), own) in pixels
        .chunks_exact_mut(colorants + 1)
        .zip(below)
        .zip(own_alpha)
    {
        if *own == 0 {
            pixel.fill(S::default());
            continue;
        }
        if *own == u16::MAX {
            // Alpha is full too, and nothing of the backdrop is left.
            continue;
        }
        let own = own.to_unit();
        let (total, start) = (pixel[colorants].to_unit(), below[colorants].to_unit());
        let factor = start * (own.recip() - 1.0);
        for (sample, below) in pixel[..colorants].iter_mut().zip(below) {
            let result = if total > 0.0 {
                sample.to_unit() / total
            } else {
                0.0
            };
            let first = if start > 0.0 {
                below.to_unit() / start
            } else {
                0.0
            };
            let color = (result + (result - first) * factor).clamp(0.0, 1.0);
            *sample = S::from_unit(color * own);
        }
        pixel[colorants] = S::from_unit(own);
    }
}

#[cfg(test)]
mod tests {
    use rupdf_color::Separations;

    use super::*;
    use crate::Background;

    const LIMIT: usize = 1 << 20;

    fn inks(space: &ColorSpace) -> Arc<Inks> {
        Arc::new(Inks::new(space, Separations::new()).expect("device space"))
    }

    fn page(level: f32) -> Layer {
        let inks = inks(&ColorSpace::device_gray());
        let format = inks.format(AlphaChannel::None, Depth::Eight);
        let mut pixmap = Pixmap::new(IntRect::new(0, 0, 4, 1), format, LIMIT).expect("small");
        pixmap.fill(&[level]);
        Layer::page(pixmap, inks)
    }

    fn solid(level: f32, alpha: f32) -> Solid {
        Solid::new(vec![level], alpha, ComponentMask::first(1), Depth::Eight)
    }

    fn mixing(mode: BlendMode) -> Mixing {
        Mixing {
            mode,
            written: ComponentMask::first(1),
        }
    }

    fn run(cover: Cover<'_>) -> Run<'_> {
        Run {
            y: 0,
            x0: 0,
            x1: 4,
            shape: cover,
            opacity: Cover::FULL,
        }
    }

    fn row(layer: &Layer) -> &[u8] {
        layer.pixmap.row_8(0).expect("one row of 8 bits")
    }

    /// Paints a finished group on `below`.
    fn finish(below: &mut Layer, group: &Layer, alpha: f32, mode: BlendMode) {
        let mut buffer = RowBuffer::new(Depth::Eight);
        buffer.samples.reset(4 * 2);
        GroupRows {
            group,
            alpha,
            link: None,
            colorants: 1,
        }
        .fill(0, 0, 4, &mut buffer);
        below.composite(&run(Cover::FULL), Colors::Pixels(&buffer), mixing(mode));
    }

    #[test]
    fn coverage_and_alpha_mix_colors() {
        let mut layer = page(1.0);
        let black = solid(0.0, 1.0);
        let cover = Cover::Values(&[0, 128, 255, 51]);
        layer.composite(
            &run(cover),
            Colors::Solid(&black),
            mixing(BlendMode::Normal),
        );
        assert_eq!(row(&layer), [255, 127, 0, 204]);
        let half = solid(1.0, 0.5);
        layer.composite(
            &run(Cover::FULL),
            Colors::Solid(&half),
            mixing(BlendMode::Normal),
        );
        assert_eq!(row(&layer), [255, 191, 128, 230]);
    }

    #[test]
    fn the_general_path_agrees_with_the_fast_one() {
        let cover = Cover::Values(&[10, 100, 200, 255]);
        let color = solid(0.3, 0.7);
        let mut fast = page(0.8);
        fast.composite(
            &run(cover),
            Colors::Solid(&color),
            mixing(BlendMode::Normal),
        );
        let mut general = page(0.8);
        general.mix::<u8>(
            &run(cover),
            Colors::Solid(&color),
            mixing(BlendMode::Normal),
        );
        for (a, b) in row(&fast).iter().zip(row(&general)) {
            assert!(a.abs_diff(*b) <= 1, "{a} {b}");
        }
    }

    #[test]
    fn multiply_darkens() {
        let mut layer = page(0.5);
        let color = solid(0.5, 1.0);
        layer.composite(
            &run(Cover::FULL),
            Colors::Solid(&color),
            mixing(BlendMode::Multiply),
        );
        assert_eq!(row(&layer), [64; 4]);
    }

    #[test]
    fn unwritten_colorants_stay() {
        let mut layer = page(0.5);
        let color = solid(0.0, 1.0);
        let nothing = Mixing {
            mode: BlendMode::Normal,
            written: ComponentMask::NONE,
        };
        layer.composite(&run(Cover::FULL), Colors::Solid(&color), nothing);
        assert_eq!(row(&layer), [128; 4]);
    }

    #[test]
    fn non_isolated_groups_see_the_page_once() {
        let mut layer = page(0.5);
        let kind = GroupKind {
            isolated: false,
            knockout: false,
        };
        let mut group = layer
            .group(layer.area(), Arc::clone(&layer.inks), kind, LIMIT)
            .expect("small");
        let color = solid(0.5, 1.0);
        let cover = Cover::Values(&[0, 255, 255, 128]);
        group.composite(
            &run(cover),
            Colors::Solid(&color),
            mixing(BlendMode::Multiply),
        );
        finish(&mut layer, &group, 1.0, BlendMode::Normal);
        assert_eq!(row(&layer)[..3], [128, 64, 64]);
        assert!(row(&layer)[3].abs_diff(96) <= 1);
    }

    #[test]
    fn isolated_groups_do_not() {
        let mut layer = page(0.5);
        let kind = GroupKind {
            isolated: true,
            knockout: false,
        };
        let mut group = layer
            .group(layer.area(), Arc::clone(&layer.inks), kind, LIMIT)
            .expect("small");
        let color = solid(0.5, 1.0);
        group.composite(
            &run(Cover::FULL),
            Colors::Solid(&color),
            mixing(BlendMode::Multiply),
        );
        finish(&mut layer, &group, 0.5, BlendMode::Normal);
        assert_eq!(row(&layer), [128; 4]);
    }

    #[test]
    fn knockout_groups_show_only_the_top_element() {
        let mut layer = page(1.0);
        let kind = GroupKind {
            isolated: true,
            knockout: true,
        };
        let mut group = layer
            .group(layer.area(), Arc::clone(&layer.inks), kind, LIMIT)
            .expect("small");
        let mode = mixing(BlendMode::Normal);
        group.composite(&run(Cover::FULL), Colors::Solid(&solid(0.0, 1.0)), mode);
        let cover = Cover::Values(&[0, 255, 255, 0]);
        group.composite(&run(cover), Colors::Solid(&solid(0.0, 0.5)), mode);
        finish(&mut layer, &group, 1.0, BlendMode::Normal);
        // Where the second element lies, the first one no longer shows through.
        assert_eq!(row(&layer), [0, 127, 127, 0]);
    }

    #[test]
    fn luminosity_masks_measure_brightness() {
        let inks = inks(&ColorSpace::device_rgb());
        let area = IntRect::new(0, 0, 2, 1);
        let mut layer = Layer::transparent(area, inks, Depth::Eight, LIMIT).expect("small");
        layer.pixmap.clear(Background::Paper);
        let mask = layer.to_mask(MaskSource::Luminosity, None);
        assert_eq!(crate::coverage::tests::pixels(&mask, area), [255; 2]);
        let table = std::array::from_fn(|i| 255 - i as u8);
        let mask = layer.to_mask(MaskSource::Luminosity, Some(&table));
        assert!(mask.area().is_empty());
    }
}
