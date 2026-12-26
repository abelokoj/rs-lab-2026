//! Glyphs with colors of their own: layered paint, embedded images, and SVG documents.

use read_fonts::TableProvider;
use read_fonts::model::glyph::bitmap::Pixels;
use read_fonts::model::glyph::color::{
    Brush, Color, ColorStop, CompositeMode as RawCompositeMode, Extend, PaintSink,
};
use read_fonts::types::{
    BoundingBox, GlyphId as RawGlyphId, Matrix as RawMatrix, Point as RawPoint,
};
use rupdf_core::{ColorRgba8, Matrix, Path, Point, Rect};

use crate::font::{Face, ModelFace};
use crate::{Font, GlyphId};

/// The palette index that stands for the color of the surrounding text.
const FOREGROUND: u16 = 0xFFFF;
/// Nodes and path segments one glyph may produce; real emoji need a few thousand.
const MAX_TREE_SIZE: usize = 1 << 20;

/// A glyph that brings its own colors. Coordinates are in em with y pointing up.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ColorGlyph {
    /// Vector paint from the COLR table, drawn in order.
    Paint(Vec<PaintNode>),
    /// An image from the sbix, CBDT, or EBDT table.
    Bitmap(GlyphBitmap),
    /// A document from the SVG table, possibly compressed with gzip.
    ///
    /// It may cover many glyphs: draw only the element with the ID `glyph` plus the glyph number.
    /// One unit is one font unit, and y points down.
    Svg(Vec<u8>),
}

/// One step of painting a color glyph.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum PaintNode {
    /// Fills everything the enclosing clips let through.
    Fill(PaintBrush),
    /// Draws the children with their coordinates mapped through a matrix.
    Transform(Matrix, Vec<Self>),
    /// Draws the children inside a path, filled by the nonzero rule.
    ClipPath(Path, Vec<Self>),
    /// Draws the children inside a rectangle.
    ClipRect(Rect, Vec<Self>),
    /// Draws the children into a transparent layer, then combines it with what lies below.
    Layer(CompositeMode, Vec<Self>),
}

/// A color or gradient in a [`PaintNode`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum PaintBrush {
    /// One color.
    Solid(GlyphColor),
    /// Colors that change along a line.
    Linear {
        /// Where offset 0 lies.
        start: Point,
        /// Where offset 1 lies.
        end: Point,
        /// The colors on the way.
        stops: Vec<GradientStop>,
        /// What lies before the start and past the end.
        extend: GradientExtend,
    },
    /// Colors that change between two circles.
    Radial {
        /// Center of the circle at offset 0.
        start: Point,
        /// Radius of the circle at offset 0. A negative radius cuts the gradient off where the
        /// radius in between reaches zero.
        start_radius: f32,
        /// Center of the circle at offset 1.
        end: Point,
        /// Radius of the circle at offset 1, negative with the same meaning.
        end_radius: f32,
        /// The colors on the way.
        stops: Vec<GradientStop>,
        /// What lies inside the first and outside the last circle.
        extend: GradientExtend,
    },
    /// Colors that change around a point.
    Sweep {
        /// The point the colors turn around.
        center: Point,
        /// Angle of offset 0 in degrees clockwise from the x axis, as seen with y pointing up.
        start_angle: f32,
        /// Angle of offset 1. Only angles from 0 to 360 are drawn.
        end_angle: f32,
        /// The colors on the way.
        stops: Vec<GradientStop>,
        /// What lies before the start and past the end.
        extend: GradientExtend,
    },
}

/// A color inside a color glyph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GlyphColor {
    /// A color from the palette of the font.
    Fixed(ColorRgba8),
    /// The color of the text around the glyph, made more transparent by `alpha`.
    Foreground {
        /// Opacity from 0 to 1.
        alpha: f32,
    },
}

/// A color at a position along a gradient.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientStop {
    /// Position from 0 to 1.
    pub offset: f32,
    /// The color there.
    pub color: GlyphColor,
}

/// How a gradient goes on outside its ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GradientExtend {
    /// The color at the nearest end continues.
    #[default]
    Pad,
    /// The gradient starts over.
    Repeat,
    /// The gradient runs back and forth.
    Reflect,
}

/// How a layer combines with what lies below it.
///
/// The names and formulas are those of the W3C compositing and blending specification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[allow(missing_docs, reason = "the names are the documentation")]
pub enum CompositeMode {
    Clear,
    Source,
    Destination,
    #[default]
    SourceOver,
    DestinationOver,
    SourceIn,
    DestinationIn,
    SourceOut,
    DestinationOut,
    SourceAtop,
    DestinationAtop,
    Xor,
    Plus,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Multiply,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

/// An image that stands for a glyph.
#[derive(Clone, Debug, PartialEq)]
pub struct GlyphBitmap {
    /// The image data.
    pub pixels: BitmapPixels,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Where the image goes, in em with y pointing up.
    pub bounds: Rect,
}

/// The data of a [`GlyphBitmap`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BitmapPixels {
    /// A PNG file.
    Png(Vec<u8>),
    /// Rows from the top, four bytes per pixel: red, green, blue, alpha, premultiplied.
    Rgba(Vec<u8>),
}

impl Font {
    /// Returns the colored form of a glyph, or `None` if it only has a plain outline.
    ///
    /// Vector paint is preferred to images, and images to SVG. Damaged paint returns the part that
    /// could be read. Artificial slant applies to vector paint only.
    #[must_use]
    pub fn color_glyph(&self, glyph: GlyphId) -> Option<ColorGlyph> {
        let Face::Model(face) = self.face() else {
            return None;
        };
        let raw = RawGlyphId::new(glyph.0);
        self.paint(face, raw)
            .map(ColorGlyph::Paint)
            .or_else(|| bitmap(face, raw, self.units_per_em()).map(ColorGlyph::Bitmap))
            .or_else(|| {
                let svg = face.font.tables().svg().ok()?;
                Some(ColorGlyph::Svg(svg.glyph_data(raw)?.to_vec()))
            })
    }

    fn paint(&self, face: &ModelFace, glyph: RawGlyphId) -> Option<Vec<PaintNode>> {
        let glyph = face.font.color_glyphs().get(glyph)?;
        let palette = face.font.palettes().get(0);
        let mut builder = TreeBuilder {
            font: self,
            units: self.units_per_em(),
            palette: palette.map(|palette| palette.colors()).unwrap_or_default(),
            root: Vec::new(),
            open: Vec::new(),
            budget: MAX_TREE_SIZE,
        };
        // On an error the callbacks so far still describe the first part of the glyph.
        let _ = glyph.paint(&mut builder);
        while !builder.open.is_empty() {
            builder.pop();
        }
        let nodes = builder.root;
        let slant = self.synthetic().slant;
        if nodes.is_empty() {
            None
        } else if slant == 0.0 {
            Some(nodes)
        } else {
            Some(vec![PaintNode::Transform(Matrix::shear(slant, 0.0), nodes)])
        }
    }
}

fn bitmap(face: &ModelFace, glyph: RawGlyphId, units: f32) -> Option<GlyphBitmap> {
    let bitmap = face.font.bitmap_strikes().select_bitmap(glyph, None)?;
    let pixels = match bitmap.pixels() {
        Pixels::Png(data) => BitmapPixels::Png(data.to_vec()),
        Pixels::Bgra(image) => BitmapPixels::Rgba(
            image
                .data()
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[2], pixel[1], pixel[0], pixel[3]])
                .collect(),
        ),
        // Bitmaps without color are drawings of the plain glyph for low resolutions.
        Pixels::Mask(_) => return None,
    };
    let extents = bitmap.extents();
    Some(GlyphBitmap {
        pixels,
        width: bitmap.width(),
        height: bitmap.height(),
        bounds: Rect::new(
            extents.x_bearing / units,
            (extents.y_bearing - extents.height) / units,
            (extents.x_bearing + extents.width) / units,
            extents.y_bearing / units,
        ),
    })
}

enum Group {
    Transform(Matrix),
    ClipPath(Path),
    ClipRect(Rect),
    Layer(CompositeMode),
}

/// Turns the callbacks of `read-fonts` into a tree.
struct TreeBuilder<'a> {
    font: &'a Font,
    units: f32,
    palette: &'a [Color],
    root: Vec<PaintNode>,
    open: Vec<(Group, Vec<PaintNode>)>,
    budget: usize,
}

impl TreeBuilder<'_> {
    /// Takes `cost` from the budget; returns whether that much was left.
    fn spend(&mut self, cost: usize) -> bool {
        let left = self.budget.checked_sub(cost);
        self.budget = left.unwrap_or(0);
        left.is_some()
    }

    fn push(&mut self, group: Group) {
        self.open.push((group, Vec::new()));
    }

    fn pop(&mut self) {
        let Some((group, children)) = self.open.pop() else {
            return;
        };
        // An empty layer can still erase what lies below it; the other groups do nothing.
        if children.is_empty() && !matches!(group, Group::Layer(_)) {
            return;
        }
        self.add(match group {
            Group::Transform(matrix) => PaintNode::Transform(matrix, children),
            Group::ClipPath(path) => PaintNode::ClipPath(path, children),
            Group::ClipRect(rect) => PaintNode::ClipRect(rect, children),
            Group::Layer(mode) => PaintNode::Layer(mode, children),
        });
    }

    fn add(&mut self, node: PaintNode) {
        if !self.spend(1) {
            return;
        }
        self.open
            .last_mut()
            .map_or(&mut self.root, |(_, children)| children)
            .push(node);
    }

    fn point(&self, point: RawPoint<f32>) -> Point {
        Point::new(point.x / self.units, point.y / self.units)
    }

    fn color(&self, palette_index: u16, alpha: f32) -> GlyphColor {
        let alpha = alpha.clamp(0.0, 1.0);
        let entry = self.palette.get(usize::from(palette_index));
        match entry.filter(|_| palette_index != FOREGROUND) {
            Some(color) => {
                let opacity = (f32::from(color.alpha()) * alpha).round() as u8;
                GlyphColor::Fixed(ColorRgba8::rgba(
                    color.red(),
                    color.green(),
                    color.blue(),
                    opacity,
                ))
            }
            None => GlyphColor::Foreground { alpha },
        }
    }

    fn stops(&self, stops: &[ColorStop]) -> Vec<GradientStop> {
        stops
            .iter()
            .map(|stop| GradientStop {
                offset: stop.offset,
                color: self.color(stop.palette_index, stop.alpha),
            })
            .collect()
    }
}

impl PaintSink for TreeBuilder<'_> {
    fn push_transform(&mut self, transform: RawMatrix<f32>) {
        self.push(Group::Transform(Matrix::new(
            transform.xx,
            transform.yx,
            transform.xy,
            transform.yy,
            transform.dx / self.units,
            transform.dy / self.units,
        )));
    }

    fn pop_transform(&mut self) {
        self.pop();
    }

    fn push_clip_glyph(&mut self, glyph: RawGlyphId) {
        // Without budget the clip stays empty, so that nothing is drawn too large.
        let path = if self.budget > 0 {
            self.font
                .design_outline(GlyphId(glyph.to_u32()))
                .unwrap_or_default()
        } else {
            Path::new()
        };
        let path = if self.spend(path.segments().len()) {
            path
        } else {
            Path::new()
        };
        self.push(Group::ClipPath(path));
    }

    fn push_clip_box(&mut self, clip_box: BoundingBox<f32>) {
        self.push(Group::ClipRect(Rect::new(
            clip_box.x_min / self.units,
            clip_box.y_min / self.units,
            clip_box.x_max / self.units,
            clip_box.y_max / self.units,
        )));
    }

    fn pop_clip(&mut self) {
        self.pop();
    }

    fn fill(&mut self, brush: Brush<'_>) {
        let stops = match &brush {
            Brush::Solid { .. } => 0,
            Brush::LinearGradient { color_stops, .. }
            | Brush::RadialGradient { color_stops, .. }
            | Brush::SweepGradient { color_stops, .. } => color_stops.len(),
        };
        if !self.spend(stops) {
            return;
        }
        let brush = match brush {
            Brush::Solid {
                palette_index,
                alpha,
            } => PaintBrush::Solid(self.color(palette_index, alpha)),
            Brush::LinearGradient {
                p0,
                p1,
                color_stops,
                extend,
            } => PaintBrush::Linear {
                start: self.point(p0),
                end: self.point(p1),
                stops: self.stops(color_stops),
                extend: gradient_extend(extend),
            },
            Brush::RadialGradient {
                c0,
                r0,
                c1,
                r1,
                color_stops,
                extend,
            } => PaintBrush::Radial {
                start: self.point(c0),
                start_radius: r0 / self.units,
                end: self.point(c1),
                end_radius: r1 / self.units,
                stops: self.stops(color_stops),
                extend: gradient_extend(extend),
            },
            Brush::SweepGradient {
                c0,
                start_angle,
                end_angle,
                color_stops,
                extend,
            } => PaintBrush::Sweep {
                center: self.point(c0),
                start_angle,
                end_angle,
                stops: self.stops(color_stops),
                extend: gradient_extend(extend),
            },
        };
        self.add(PaintNode::Fill(brush));
    }

    fn push_layer(&mut self, composite_mode: RawCompositeMode) {
        self.push(Group::Layer(convert_mode(composite_mode)));
    }

    fn pop_layer(&mut self) {
        self.pop();
    }
}

fn gradient_extend(extend: Extend) -> GradientExtend {
    match extend {
        Extend::Repeat => GradientExtend::Repeat,
        Extend::Reflect => GradientExtend::Reflect,
        _ => GradientExtend::Pad,
    }
}

fn convert_mode(mode: RawCompositeMode) -> CompositeMode {
    match mode {
        RawCompositeMode::Clear => CompositeMode::Clear,
        RawCompositeMode::Src => CompositeMode::Source,
        RawCompositeMode::Dest => CompositeMode::Destination,
        RawCompositeMode::DestOver => CompositeMode::DestinationOver,
        RawCompositeMode::SrcIn => CompositeMode::SourceIn,
        RawCompositeMode::DestIn => CompositeMode::DestinationIn,
        RawCompositeMode::SrcOut => CompositeMode::SourceOut,
        RawCompositeMode::DestOut => CompositeMode::DestinationOut,
        RawCompositeMode::SrcAtop => CompositeMode::SourceAtop,
        RawCompositeMode::DestAtop => CompositeMode::DestinationAtop,
        RawCompositeMode::Xor => CompositeMode::Xor,
        RawCompositeMode::Plus => CompositeMode::Plus,
        RawCompositeMode::Screen => CompositeMode::Screen,
        RawCompositeMode::Overlay => CompositeMode::Overlay,
        RawCompositeMode::Darken => CompositeMode::Darken,
        RawCompositeMode::Lighten => CompositeMode::Lighten,
        RawCompositeMode::ColorDodge => CompositeMode::ColorDodge,
        RawCompositeMode::ColorBurn => CompositeMode::ColorBurn,
        RawCompositeMode::HardLight => CompositeMode::HardLight,
        RawCompositeMode::SoftLight => CompositeMode::SoftLight,
        RawCompositeMode::Difference => CompositeMode::Difference,
        RawCompositeMode::Exclusion => CompositeMode::Exclusion,
        RawCompositeMode::Multiply => CompositeMode::Multiply,
        RawCompositeMode::HslHue => CompositeMode::Hue,
        RawCompositeMode::HslSaturation => CompositeMode::Saturation,
        RawCompositeMode::HslColor => CompositeMode::Color,
        RawCompositeMode::HslLuminosity => CompositeMode::Luminosity,
        _ => CompositeMode::SourceOver,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SyntheticStyle;
    use crate::testing::TestFont;

    fn build_cpal_v0() -> Vec<u8> {
        let mut cpal = Vec::new();
        cpal.extend_from_slice(&0_u16.to_be_bytes()); // version 0
        cpal.extend_from_slice(&2_u16.to_be_bytes()); // numPaletteEntries
        cpal.extend_from_slice(&1_u16.to_be_bytes()); // numPalettes
        cpal.extend_from_slice(&2_u16.to_be_bytes()); // numColorRecords
        cpal.extend_from_slice(&14_u32.to_be_bytes()); // colorRecordsArrayOffset
        cpal.extend_from_slice(&0_u16.to_be_bytes()); // colorRecordIndices[0]
        // BGRA records: (B=0x10, G=0x20, R=0xE0, A=0xFF) and (B=0xFF, G=0x80, R=0x00, A=0x80)
        cpal.extend_from_slice(&[0x10, 0x20, 0xE0, 0xFF, 0xFF, 0x80, 0x00, 0x80]);
        cpal
    }

    fn build_colr_v0() -> Vec<u8> {
        let mut colr = Vec::new();
        colr.extend_from_slice(&0_u16.to_be_bytes()); // version 0
        colr.extend_from_slice(&1_u16.to_be_bytes()); // numBaseGlyphRecords
        colr.extend_from_slice(&14_u32.to_be_bytes()); // baseGlyphRecordsOffset
        colr.extend_from_slice(&20_u32.to_be_bytes()); // layerRecordsOffset
        colr.extend_from_slice(&2_u16.to_be_bytes()); // numLayerRecords
        // BaseGlyphRecord for glyph 1: firstLayerIndex = 0, numLayers = 2
        colr.extend_from_slice(&1_u16.to_be_bytes());
        colr.extend_from_slice(&0_u16.to_be_bytes());
        colr.extend_from_slice(&2_u16.to_be_bytes());
        // Layer 0: glyph 1 with palette index 0; Layer 1: glyph 2 with foreground (0xFFFF)
        colr.extend_from_slice(&1_u16.to_be_bytes());
        colr.extend_from_slice(&0_u16.to_be_bytes());
        colr.extend_from_slice(&2_u16.to_be_bytes());
        colr.extend_from_slice(&FOREGROUND.to_be_bytes());
        colr
    }

    fn minimal_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1A\n".to_vec();
        png.extend_from_slice(&13_u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&0_u32.to_be_bytes()); // CRC placeholder
        png.extend_from_slice(&0_u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&0xAE42_6082_u32.to_be_bytes());
        png
    }

    fn build_sbix(glyph_count: usize, png: &[u8]) -> Vec<u8> {
        // Strike header: ppem (2) + ppi (2) + (glyph_count + 1) * 4 offsets.
        let strike_hdr_len = 4 + (glyph_count + 1) * 4;
        let rec_len = 8 + png.len();
        let mut strike = Vec::new();
        strike.extend_from_slice(&32_u16.to_be_bytes()); // ppem
        strike.extend_from_slice(&72_u16.to_be_bytes()); // ppi
        // Glyph 0 empty, Glyph 1 has the PNG record, remaining glyphs empty.
        for g in 0..=glyph_count {
            let off = if g <= 1 {
                strike_hdr_len
            } else {
                strike_hdr_len + rec_len
            };
            strike.extend_from_slice(&(off as u32).to_be_bytes());
        }
        strike.extend_from_slice(&4_i16.to_be_bytes()); // originOffsetX
        strike.extend_from_slice(&(-2_i16).to_be_bytes()); // originOffsetY
        strike.extend_from_slice(b"png ");
        strike.extend_from_slice(png);

        let mut sbix = Vec::new();
        sbix.extend_from_slice(&1_u16.to_be_bytes()); // version 1
        sbix.extend_from_slice(&1_u16.to_be_bytes()); // flags
        sbix.extend_from_slice(&1_u32.to_be_bytes()); // numStrikes
        sbix.extend_from_slice(&12_u32.to_be_bytes()); // strikeOffsets[0]
        sbix.extend_from_slice(&strike);
        sbix
    }

    #[test]
    fn colr_v0_layers_and_sbix_png_bitmaps_extract_cleanly() {
        let mut colr_font = TestFont::squares("ColrFont", "ab");
        colr_font.extra = vec![(*b"CPAL", build_cpal_v0()), (*b"COLR", build_colr_v0())];
        let font = colr_font.font();

        let Some(ColorGlyph::Paint(nodes)) = font.color_glyph(GlyphId(1)) else {
            panic!("expected COLR v0 paint tree for glyph 1");
        };
        assert_eq!(nodes.len(), 2);
        match &nodes[0] {
            PaintNode::ClipPath(path, children) => {
                assert!(!path.is_empty());
                assert_eq!(
                    children.as_slice(),
                    &[PaintNode::Fill(PaintBrush::Solid(GlyphColor::Fixed(
                        ColorRgba8::rgba(0xE0, 0x20, 0x10, 0xFF)
                    )))]
                );
            }
            other => panic!("unexpected first layer node: {other:?}"),
        }
        match &nodes[1] {
            PaintNode::ClipPath(_, children) => {
                assert_eq!(
                    children.as_slice(),
                    &[PaintNode::Fill(PaintBrush::Solid(GlyphColor::Foreground {
                        alpha: 1.0
                    }))]
                );
            }
            other => panic!("unexpected second layer node: {other:?}"),
        }
        assert!(font.color_glyph(GlyphId(2)).is_none());

        let slanted = font.with_synthetic(SyntheticStyle {
            embolden: 0.0,
            slant: 0.2,
        });
        assert!(matches!(
            slanted.color_glyph(GlyphId(1)),
            Some(ColorGlyph::Paint(ref root))
                if root.len() == 1 && matches!(root[0], PaintNode::Transform(_, _))
        ));

        let png = minimal_png_header(16, 12);
        let mut sbix_font = TestFont::squares("SbixFont", "ab");
        sbix_font.extra = vec![(*b"sbix", build_sbix(3, &png))];
        let bitmap_font = sbix_font.font();
        let Some(ColorGlyph::Bitmap(bmp)) = bitmap_font.color_glyph(GlyphId(1)) else {
            panic!("expected sbix PNG bitmap glyph for glyph 1");
        };
        assert_eq!((bmp.width, bmp.height), (16, 12));
        assert_eq!(bmp.pixels, BitmapPixels::Png(png));
        assert!(bmp.bounds.width() > 0.0 && bmp.bounds.height() > 0.0);
    }
}
