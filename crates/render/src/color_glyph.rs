//! Glyphs made of layered paint (the COLR table of OpenType fonts) or of images.

use std::sync::Arc;

use rupdf_codec::CodecError;
use rupdf_codec::image::{AlphaMode, DecodeOptions, ImageData, SampleModel, decode_image};
use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, IntRect, Matrix, Rect};
use rupdf_display::{
    BlendMode, DeviceError, FillRule, Image, ImageKind, ImageRequest, ImageSource,
    ImageSourceError, Raster, RasterSamples,
};
use rupdf_font::{
    BitmapPixels, CompositeMode, GlyphBitmap, GlyphColor, GradientExtend, GradientStop, PaintBrush,
    PaintNode,
};

use crate::blend::{Blender, Polarity};
use crate::coverage::{Cover, Coverage};
use crate::geom::{Affine, Vec2, corners};
use crate::options::RenderOptions;
use crate::raster::{AntiAliasing, Rasterizer};
use crate::sample::Sample;
use crate::shading::Circles;

/// Layers inside layers that one glyph may have.
const MAX_DEPTH: usize = 64;

/// Premultiplied red, green, blue, and alpha.
type Pixel = [f32; 4];

/// The area that paint can touch, before `matrix`.
pub(crate) fn paint_bounds(nodes: &[PaintNode], matrix: Matrix, depth: usize) -> Rect {
    if depth > MAX_DEPTH {
        return Rect::INVALID;
    }
    nodes.iter().fold(Rect::INVALID, |area, node| {
        area.enclose(match node {
            PaintNode::Transform(own, children) => {
                paint_bounds(children, own.concat(matrix), depth + 1)
            }
            PaintNode::ClipPath(path, _) => matrix.transform_rect(path.control_bounds()),
            PaintNode::ClipRect(rect, _) => matrix.transform_rect(*rect),
            PaintNode::Layer(_, children) => paint_bounds(children, matrix, depth + 1),
            _ => Rect::INFINITE,
        })
    })
}

/// Draws layered paint into its own small bitmap.
pub(crate) struct GlyphPainter<'a> {
    pub(crate) options: &'a RenderOptions,
    /// Color of the surrounding text.
    pub(crate) foreground: [f32; 3],
    pub(crate) area: IntRect,
}

impl GlyphPainter<'_> {
    /// Returns the pixels of the area, row by row.
    pub(crate) fn draw(
        &self,
        nodes: &[PaintNode],
        matrix: &Affine,
    ) -> Result<Vec<Pixel>, DeviceError> {
        let mut pixels = self.transparent(0)?;
        self.nodes(&mut pixels, nodes, matrix, None, 0)?;
        Ok(pixels)
    }

    fn transparent(&self, depth: usize) -> Result<Vec<Pixel>, DeviceError> {
        let pixels = self.area.width() as usize * self.area.height() as usize;
        // Every enclosing layer has one as large.
        let bytes = pixels.saturating_mul(size_of::<Pixel>() * (depth + 1));
        if bytes > self.options.limits.max_bitmap {
            return Err(DeviceError::LimitExceeded("color glyph"));
        }
        Ok(vec![[0.0; 4]; pixels])
    }

    fn nodes(
        &self,
        pixels: &mut [Pixel],
        nodes: &[PaintNode],
        matrix: &Affine,
        clip: Option<&Coverage>,
        depth: usize,
    ) -> Result<(), DeviceError> {
        if depth > MAX_DEPTH {
            return Err(DeviceError::LimitExceeded("color glyph"));
        }
        for node in nodes {
            self.options.cancel.check()?;
            match node {
                PaintNode::Fill(brush) => {
                    let Some(brush) = Brush::new(brush, matrix, self.foreground) else {
                        continue;
                    };
                    self.each(clip, |center, index, cover| {
                        let source = brush.color(center).map(|v| v * cover);
                        for (below, sample) in pixels[index].iter_mut().zip(source) {
                            *below = sample + *below * (1.0 - source[3]);
                        }
                    });
                }
                PaintNode::Transform(own, children) => {
                    let matrix = Affine::from(*own).then(matrix);
                    self.nodes(pixels, children, &matrix, clip, depth + 1)?;
                }
                PaintNode::ClipPath(path, children) => {
                    let mut outline = self.rasterizer();
                    outline.path(path, matrix);
                    let own = outline.finish(FillRule::NonZero)?;
                    self.clipped(pixels, children, matrix, clip, own, depth)?;
                }
                PaintNode::ClipRect(rect, children) => {
                    let mut outline = self.rasterizer();
                    outline.polygon(&corners(*rect, matrix));
                    let own = outline.finish(FillRule::NonZero)?;
                    self.clipped(pixels, children, matrix, clip, own, depth)?;
                }
                PaintNode::Layer(mode, children) => {
                    let mut layer = self.transparent(depth + 1)?;
                    self.nodes(&mut layer, children, matrix, None, depth + 1)?;
                    self.each(clip, |_, index, cover| {
                        let below = pixels[index];
                        let mixed = composite(*mode, layer[index], below);
                        pixels[index] =
                            std::array::from_fn(|i| below[i] + (mixed[i] - below[i]) * cover);
                    });
                }
                // Kinds of paint added to fonts later.
                _ => {}
            }
        }
        Ok(())
    }

    fn clipped(
        &self,
        pixels: &mut [Pixel],
        children: &[PaintNode],
        matrix: &Affine,
        clip: Option<&Coverage>,
        own: Coverage,
        depth: usize,
    ) -> Result<(), DeviceError> {
        let clip = match clip {
            Some(clip) => clip.intersect(&own),
            None => own,
        };
        if clip.area().is_empty() {
            return Ok(());
        }
        self.nodes(pixels, children, matrix, Some(&clip), depth + 1)
    }

    fn rasterizer(&self) -> Rasterizer {
        let mode = match self.options.text_anti_aliasing {
            // Edges of neighboring layers would show gaps or thick lines otherwise.
            AntiAliasing::Off | AntiAliasing::AnyPartOfPixel => AntiAliasing::CenterOfPixel,
            mode => mode,
        };
        let limit = self.options.limits.max_bitmap;
        Rasterizer::new(self.area, mode, self.options.tolerance(), limit)
    }

    /// Calls `paint` with the center, index, and coverage of every pixel inside the clip.
    fn each(&self, clip: Option<&Coverage>, mut paint: impl FnMut(Vec2, usize, f32)) {
        let width = self.area.width() as usize;
        for y in self.area.y0..self.area.y1 {
            let row = y.abs_diff(self.area.y0) as usize * width;
            let mut span = |x0: i32, x1: i32, cover: Cover<'_>| {
                for (offset, x) in (x0..x1).enumerate() {
                    let level = cover.at(offset);
                    if level > 0 {
                        let center = Vec2::new(f64::from(x) + 0.5, f64::from(y) + 0.5);
                        let index = row + x.abs_diff(self.area.x0) as usize;
                        paint(center, index, level.to_unit());
                    }
                }
            };
            let range = (self.area.x0, self.area.x1);
            match clip {
                Some(clip) => clip.spans_within(y, range, span),
                None => span(range.0, range.1, Cover::FULL),
            }
        }
    }
}

/// A brush ready to be evaluated at pixels.
struct Brush {
    shape: Shape,
    stops: Vec<(f64, Pixel)>,
    extend: GradientExtend,
    /// Maps pixels to glyph space.
    inverse: Affine,
}

enum Shape {
    Solid(Pixel),
    Linear { start: Vec2, across: Vec2 },
    Radial(Circles),
    Sweep { center: Vec2, start: f64, end: f64 },
}

impl Brush {
    /// Returns `None` for brushes that paint nothing.
    fn new(brush: &PaintBrush, matrix: &Affine, foreground: [f32; 3]) -> Option<Self> {
        let resolve = |color: GlyphColor| -> Pixel {
            let ([r, g, b], alpha) = match color {
                GlyphColor::Fixed(color) => (
                    [color.r, color.g, color.b].map(|v| v.to_unit()),
                    color.a.to_unit(),
                ),
                GlyphColor::Foreground { alpha } => (foreground, alpha.clamp(0.0, 1.0)),
            };
            [r * alpha, g * alpha, b * alpha, alpha]
        };
        let (shape, stops, extend): (Shape, &[GradientStop], GradientExtend) = match brush {
            PaintBrush::Solid(color) => (Shape::Solid(resolve(*color)), &[], GradientExtend::Pad),
            PaintBrush::Linear {
                start,
                end,
                stops,
                extend,
            } => {
                let start = Vec2::from(*start);
                let across = Vec2::from(*end) - start;
                (Shape::Linear { start, across }, stops, *extend)
            }
            PaintBrush::Radial {
                start,
                start_radius,
                end,
                end_radius,
                stops,
                extend,
            } => {
                let circles = Circles {
                    start: Vec2::from(*start),
                    start_radius: f64::from(*start_radius),
                    end: Vec2::from(*end),
                    end_radius: f64::from(*end_radius),
                };
                (Shape::Radial(circles), stops, *extend)
            }
            PaintBrush::Sweep {
                center,
                start_angle,
                end_angle,
                stops,
                extend,
            } => {
                let shape = Shape::Sweep {
                    center: Vec2::from(*center),
                    start: f64::from(*start_angle),
                    end: f64::from(*end_angle),
                };
                (shape, stops, *extend)
            }
            _ => return None,
        };
        let mut stops: Vec<(f64, Pixel)> = stops
            .iter()
            .map(|stop| (f64::from(stop.offset), resolve(stop.color)))
            .collect();
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        Some(Self {
            shape,
            stops,
            extend,
            inverse: matrix.invert()?,
        })
    }

    fn color(&self, center: Vec2) -> Pixel {
        let p = self.inverse.apply(center);
        let position = match &self.shape {
            Shape::Solid(color) => return *color,
            Shape::Linear { start, across } => {
                Some((p - *start).dot(*across) / across.dot(*across))
            }
            Shape::Radial(circles) => circles.position(p, |_| true),
            Shape::Sweep { center, start, end } => {
                let from = p - *center;
                let angle = (-from.y).atan2(from.x).to_degrees().rem_euclid(360.0);
                if start == end {
                    // The whole gradient happens at one angle.
                    Some(if angle < *start { 0.0 } else { 1.0 })
                } else {
                    Some((angle - start) / (end - start))
                }
            }
        };
        match position {
            Some(position) if position.is_finite() => self.at(position),
            _ => [0.0; 4],
        }
    }

    /// The color at a position along the gradient.
    fn at(&self, position: f64) -> Pixel {
        let position = match self.extend {
            GradientExtend::Pad => position.clamp(0.0, 1.0),
            GradientExtend::Repeat => position.rem_euclid(1.0),
            GradientExtend::Reflect => 1.0 - (position.rem_euclid(2.0) - 1.0).abs(),
        };
        let next = self.stops.partition_point(|stop| stop.0 <= position);
        match (
            next.checked_sub(1).and_then(|i| self.stops.get(i)),
            self.stops.get(next),
        ) {
            (Some(a), Some(b)) => {
                let part = ((position - a.0) / (b.0 - a.0)) as f32;
                std::array::from_fn(|i| a.1[i] + (b.1[i] - a.1[i]) * part)
            }
            (Some(only), None) | (None, Some(only)) => only.1,
            (None, None) => [0.0; 4],
        }
    }
}

/// Combines premultiplied pixels by the formulas of the W3C compositing specification.
fn composite(mode: CompositeMode, source: Pixel, below: Pixel) -> Pixel {
    use CompositeMode as Mode;
    let (sa, ba) = (source[3], below[3]);
    // How much of the source and of what is below remains.
    let (keep_source, keep_below) = match mode {
        Mode::Clear => (0.0, 0.0),
        Mode::Source => (1.0, 0.0),
        Mode::Destination => (0.0, 1.0),
        Mode::SourceOver => (1.0, 1.0 - sa),
        Mode::DestinationOver => (1.0 - ba, 1.0),
        Mode::SourceIn => (ba, 0.0),
        Mode::DestinationIn => (0.0, sa),
        Mode::SourceOut => (1.0 - ba, 0.0),
        Mode::DestinationOut => (0.0, 1.0 - sa),
        Mode::SourceAtop => (ba, 1.0 - sa),
        Mode::DestinationAtop => (1.0 - ba, sa),
        Mode::Xor => (1.0 - ba, 1.0 - sa),
        Mode::Plus => (1.0, 1.0),
        Mode::Screen => return blended(BlendMode::Screen, source, below),
        Mode::Overlay => return blended(BlendMode::Overlay, source, below),
        Mode::Darken => return blended(BlendMode::Darken, source, below),
        Mode::Lighten => return blended(BlendMode::Lighten, source, below),
        Mode::ColorDodge => return blended(BlendMode::ColorDodge, source, below),
        Mode::ColorBurn => return blended(BlendMode::ColorBurn, source, below),
        Mode::HardLight => return blended(BlendMode::HardLight, source, below),
        Mode::SoftLight => return blended(BlendMode::SoftLight, source, below),
        Mode::Difference => return blended(BlendMode::Difference, source, below),
        Mode::Exclusion => return blended(BlendMode::Exclusion, source, below),
        Mode::Multiply => return blended(BlendMode::Multiply, source, below),
        Mode::Hue => return blended(BlendMode::Hue, source, below),
        Mode::Saturation => return blended(BlendMode::Saturation, source, below),
        Mode::Color => return blended(BlendMode::Color, source, below),
        Mode::Luminosity => return blended(BlendMode::Luminosity, source, below),
    };
    std::array::from_fn(|i| (source[i] * keep_source + below[i] * keep_below).min(1.0))
}

fn blended(mode: BlendMode, source: Pixel, below: Pixel) -> Pixel {
    let straight = |pixel: Pixel| {
        let scale = if pixel[3] > 0.0 {
            pixel[3].recip()
        } else {
            0.0
        };
        [pixel[0], pixel[1], pixel[2]].map(|v| (v * scale).min(1.0))
    };
    let blender = Blender {
        mode,
        polarity: Polarity::Additive,
        process: 3,
    };
    let mut mixed = [0.0; 3];
    blender.blend(&straight(below), &straight(source), &mut mixed);
    let (sa, ba) = (source[3], below[3]);
    std::array::from_fn(|i| {
        let own = source[i] * (1.0 - ba) + below[i] * (1.0 - sa);
        own + sa * ba * mixed.get(i).copied().unwrap_or(1.0)
    })
}

/// Makes an image from a bitmap glyph. It fills the unit square, like every image.
pub(crate) fn bitmap_image(bitmap: GlyphBitmap) -> Image {
    let size = (bitmap.width, bitmap.height);
    let kind = ImageKind::Color(ColorSpace::device_rgb());
    Image::new(size, 8, kind, Arc::new(BitmapSource(bitmap)))
}

/// Decodes the image of a glyph.
struct BitmapSource(GlyphBitmap);

impl ImageSource for BitmapSource {
    fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        cancel.check()?;
        let raster = match &self.0.pixels {
            BitmapPixels::Png(file) => {
                let options = DecodeOptions {
                    reduce: request.reduce,
                    limit: request.limit,
                    ..DecodeOptions::default()
                };
                rgba(&decode_image(file, &options)?, request.limit)?
            }
            BitmapPixels::Rgba(pixels) => {
                let (width, height) = (self.0.width, self.0.height);
                let needed = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|count| count.checked_mul(4));
                if needed.is_none_or(|needed| needed == 0 || needed > pixels.len()) {
                    return Err(ImageSourceError::Invalid("glyph image is cut off"));
                }
                Raster {
                    width,
                    height,
                    components: 3,
                    has_alpha: true,
                    samples: RasterSamples::Eight(
                        pixels
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .flat_map(straight_pixel)
                            .collect(),
                    ),
                }
            }
            _ => return Err(ImageSourceError::Invalid("unknown glyph image")),
        };
        Ok(Arc::new(raster))
    }
}

/// Undoes the multiplication by alpha.
fn straight_pixel(pixel: &[u8; 4]) -> [u8; 4] {
    let [r, g, b, alpha] = *pixel;
    let color = |value: u8| {
        (u32::from(value) * 255 + u32::from(alpha) / 2)
            .checked_div(u32::from(alpha))
            .map_or(0, |v| v.min(255) as u8)
    };
    [color(r), color(g), color(b), alpha]
}

/// Turns a decoded gray, RGB, or palette image into 8-bit RGB with alpha.
fn rgba(image: &ImageData, limit: usize) -> Result<Raster, CodecError> {
    let size = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|size| *size <= limit)
        .ok_or(CodecError::LimitExceeded)?;
    let mut samples = Vec::with_capacity(size);
    let channels = image.samples_per_pixel();
    for y in 0..image.height {
        let row = image
            .row(y)
            .ok_or(CodecError::Corrupt("glyph image is cut off"))?;
        let sample = |index: usize| -> u8 {
            match image.bits_per_component {
                1 => {
                    let byte = row.get(index / 8).copied().unwrap_or(0);
                    ((byte >> (7 - index % 8)) & 1) * 255
                }
                // The high byte comes first.
                16 => row.get(index * 2).copied().unwrap_or(0),
                _ => row.get(index).copied().unwrap_or(0),
            }
        };
        for x in 0..image.width as usize {
            let at = x * channels;
            let color = match &image.model {
                SampleModel::Gray => [sample(at); 3],
                SampleModel::Rgb => [sample(at), sample(at + 1), sample(at + 2)],
                SampleModel::Indexed { palette } => {
                    let entry = usize::from(sample(at)) * 3;
                    [0, 1, 2].map(|i| palette.get(entry + i).copied().unwrap_or(0))
                }
                _ => return Err(CodecError::Unsupported("glyph image colors")),
            };
            let alpha = if image.alpha == AlphaMode::None {
                255
            } else {
                sample(at + channels - 1)
            };
            let pixel = [color[0], color[1], color[2], alpha];
            samples.extend(if image.alpha == AlphaMode::Premultiplied {
                straight_pixel(&pixel)
            } else {
                pixel
            });
        }
    }
    Ok(Raster {
        width: image.width,
        height: image.height,
        components: 3,
        has_alpha: true,
        samples: RasterSamples::Eight(samples),
    })
}

#[cfg(test)]
mod tests {
    use rupdf_core::{ColorRgba8, Path, Point};

    use super::*;

    const RED: GlyphColor = GlyphColor::Fixed(ColorRgba8::rgb(255, 0, 0));
    const BLUE: GlyphColor = GlyphColor::Fixed(ColorRgba8::rgb(0, 0, 255));

    fn draw(nodes: &[PaintNode]) -> Vec<Pixel> {
        let options = RenderOptions::default();
        GlyphPainter {
            options: &options,
            foreground: [0.0, 1.0, 0.0],
            area: IntRect::new(0, 0, 4, 1),
        }
        .draw(nodes, &Affine::IDENTITY)
        .expect("small")
    }

    fn fill(color: GlyphColor) -> PaintNode {
        PaintNode::Fill(PaintBrush::Solid(color))
    }

    #[test]
    fn clips_and_layers_nest() {
        let mut path = Path::new();
        path.rect(Rect::new(1.0, 0.0, 3.0, 1.0));
        let got = draw(&[
            fill(GlyphColor::Foreground { alpha: 1.0 }),
            PaintNode::ClipPath(
                path,
                vec![PaintNode::Layer(CompositeMode::Source, vec![fill(RED)])],
            ),
        ]);
        let (green, red) = ([0.0, 1.0, 0.0, 1.0], [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(got, [green, red, red, green]);
    }

    #[test]
    fn gradients_extend_in_three_ways() {
        let linear = |extend| {
            let stop = |offset, color| GradientStop { offset, color };
            draw(&[PaintNode::Fill(PaintBrush::Linear {
                start: Point::new(0.0, 0.0),
                end: Point::new(2.0, 0.0),
                stops: vec![stop(0.0, RED), stop(1.0, BLUE)],
                extend,
            })])
            .iter()
            .map(|pixel| pixel[2])
            .collect::<Vec<_>>()
        };
        assert_eq!(linear(GradientExtend::Pad), [0.25, 0.75, 1.0, 1.0]);
        assert_eq!(linear(GradientExtend::Repeat), [0.25, 0.75, 0.25, 0.75]);
        assert_eq!(linear(GradientExtend::Reflect), [0.25, 0.75, 0.75, 0.25]);
    }

    #[test]
    fn composite_modes_keep_pixels_premultiplied() {
        let (source, below) = ([0.5, 0.0, 0.0, 0.5], [0.0, 0.0, 0.8, 0.8]);
        assert_eq!(composite(CompositeMode::Clear, source, below), [0.0; 4]);
        assert_eq!(
            composite(CompositeMode::DestinationIn, source, below),
            [0.0, 0.0, 0.4, 0.4]
        );
        let normal = composite(CompositeMode::SourceOver, source, below);
        assert!((normal[3] - 0.9).abs() < 1e-6);
        let multiplied = composite(CompositeMode::Multiply, source, below);
        assert!((multiplied[3] - 0.9).abs() < 1e-6, "{multiplied:?}");
        // Red times blue is black, so only the parts without overlap keep their colors.
        assert!((multiplied[0] - 0.1).abs() < 1e-6, "{multiplied:?}");
    }

    #[test]
    fn premultiplied_glyph_images_are_undone() {
        assert_eq!(straight_pixel(&[64, 0, 128, 128]), [128, 0, 255, 128]);
        assert_eq!(straight_pixel(&[9, 9, 9, 0]), [0; 4]);
    }

    #[test]
    fn endless_nesting_is_refused() {
        let mut node = fill(RED);
        for _ in 0..100 {
            node = PaintNode::Transform(Matrix::IDENTITY, vec![node]);
        }
        let options = RenderOptions::default();
        let painter = GlyphPainter {
            options: &options,
            foreground: [0.0; 3],
            area: IntRect::new(0, 0, 1, 1),
        };
        assert!(painter.draw(&[node], &Affine::IDENTITY).is_err());
    }
}
