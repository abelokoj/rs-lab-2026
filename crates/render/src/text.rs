//! Drawing glyphs: from a cache of masks when small, as paths when large.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rupdf_color::{ColorParams, ColorSpace, Converter};
use rupdf_core::{IntRect, Matrix, Path, Rect};
use rupdf_display::{
    BlendMode, DeviceError, DisplayList, Event, FillRule, GlyphDrawing, GlyphProgram, Group, Paint,
    StrokeStyle, Text, TextFont,
};
use rupdf_font::{BitmapPixels, ColorGlyph, Font, GlyphBitmap, GlyphId, PaintNode};

use crate::Depth;
use crate::cache::{FontKey, GlyphKey, GlyphMask};
use crate::clip::Placed;
use crate::color_glyph::{GlyphPainter, bitmap_image, paint_bounds};
use crate::coverage::Coverage;
use crate::device::{RasterDevice, Shared};
use crate::error::device_error;
use crate::geom::{Affine, pixel_bounds};
use crate::inks::Solid;
use crate::layer::{Layer, MaskSource};
use crate::sample::Sample;
use crate::stroke::stroke_path;

/// Glyphs with a longer side in pixels are drawn at their exact place and not kept.
const MAX_CACHED_SIDE: u32 = 256;
/// Positions between two pixels at which glyphs are kept, in each direction.
const PHASES: i32 = 4;
/// Glyph programs that may draw text with glyph programs.
const MAX_PROGRAM_DEPTH: usize = 4;
/// Glyphs this far from the origin are never visible.
const MAX_POSITION: f32 = (1 << 28) as f32;

/// What there is to draw for a glyph.
enum Look {
    Outline,
    /// A drawing that only gives a shape.
    Shape(Arc<DisplayList>),
    /// A drawing with its own colors.
    Colored(Arc<DisplayList>),
    Layers(Vec<PaintNode>),
    Bitmap(GlyphBitmap),
    Nothing,
}

/// Which glyphs of a text count for its shape.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Glyphs {
    /// All, colored ones by their outline.
    All,
    /// Those painted with the text color.
    Plain,
}

/// A glyph and the font it comes from.
#[derive(Clone, Copy)]
struct Source<'a> {
    font: &'a TextFont,
    id: GlyphId,
}

impl Source<'_> {
    /// The identity of a glyph program, which is unique while it is alive.
    fn address(program: &Arc<dyn GlyphProgram>) -> usize {
        Arc::as_ptr(program).cast::<()>() as usize
    }

    fn key(&self) -> FontKey {
        match self.font {
            TextFont::Font(font) => FontKey::Font(font.id()),
            TextFont::Program(program) => FontKey::Program(Self::address(program)),
        }
    }

    fn look(&self, shared: &Shared, glyphs: Glyphs) -> Look {
        match self.font {
            TextFont::Font(font) if glyphs == Glyphs::All || !may_have_color(font) => Look::Outline,
            TextFont::Font(font) => match font.color_glyph(self.id) {
                None => Look::Outline,
                Some(ColorGlyph::Paint(nodes)) => Look::Layers(nodes),
                Some(ColorGlyph::Bitmap(bitmap)) => Look::Bitmap(bitmap),
                Some(ColorGlyph::Svg(svg)) => Self::svg(shared, font, self.id, &svg),
                Some(_) => Look::Outline,
            },
            TextFont::Program(program) => match program.glyph(self.id) {
                None => Look::Nothing,
                Some(GlyphDrawing::Shape(list)) => Look::Shape(list),
                Some(GlyphDrawing::Colored(list)) if glyphs == Glyphs::All => Look::Shape(list),
                Some(GlyphDrawing::Colored(list)) => Look::Colored(list),
            },
        }
    }

    fn svg(shared: &Shared, font: &Font, id: GlyphId, svg: &[u8]) -> Look {
        let drawing = match &shared.options.svg_glyphs {
            Some(renderer) => renderer.draw(font, id, svg),
            None => {
                shared.warn("SVG glyph drawn as a plain outline: no SVG renderer is set");
                None
            }
        };
        drawing.map_or(Look::Outline, Look::Colored)
    }
}

/// A glyph transform near the origin, its subpixel phase, and its whole-pixel offset.
type SplitPosition = (Matrix, (u8, u8), (i32, i32));

/// Splits a glyph matrix into whole pixels and a matrix near the origin.
///
/// Returns `None` for glyphs that cannot be on any page.
fn split_position(matrix: Matrix) -> Option<SplitPosition> {
    let is_near = |v: f32| v.abs() < MAX_POSITION;
    if !matrix.is_finite() || !is_near(matrix.e) || !is_near(matrix.f) {
        return None;
    }
    let split = |v: f32| {
        // At most 2^30, so the cast is exact.
        let steps = (f64::from(v) * f64::from(PHASES)).round() as i32;
        (steps.div_euclid(PHASES), steps.rem_euclid(PHASES) as u8)
    };
    let ((x, phase_x), (y, phase_y)) = (split(matrix.e), split(matrix.f));
    let near = Matrix {
        e: f32::from(phase_x) / PHASES as f32,
        f: f32::from(phase_y) / PHASES as f32,
        ..matrix
    };
    Some((near, (phase_x, phase_y), (x, y)))
}

/// The pixels a mask near the origin needs, or `None` if it is too large to keep.
fn cached_area(bounds: Rect, matrix: Matrix) -> Option<IntRect> {
    let area = pixel_bounds(bounds, matrix, IntRect::INFINITE);
    let fits = area.width() <= MAX_CACHED_SIDE && area.height() <= MAX_CACHED_SIDE;
    fits.then_some(area)
}

impl RasterDevice {
    /// Paints text with one color; colored glyphs keep their own.
    pub(crate) fn fill_text(
        &mut self,
        text: &Text,
        transform: Matrix,
        paint: &Paint,
    ) -> Result<(), DeviceError> {
        let Some(solid) = self.solid(paint) else {
            return Ok(());
        };
        let count: usize = text.spans.iter().map(|span| span.glyphs.len()).sum();
        // Where translucent glyphs overlap, the color must not get darker.
        let is_merged = solid.alpha < 1.0 && count > 1;
        if is_merged {
            let shape = self.text_shape(text, transform, None, Glyphs::Plain)?;
            self.paint_solid(&solid, Some(Placed::new(&shape)), shape.area());
        }
        self.glyphs(text, transform, paint, (!is_merged).then_some(&solid))
    }

    /// Strokes the outlines of text. Glyphs drawn by programs are painted as usual.
    pub(crate) fn stroke_text(
        &mut self,
        text: &Text,
        style: &StrokeStyle,
        transform: Matrix,
        paint: &Paint,
    ) -> Result<(), DeviceError> {
        let Some(solid) = self.solid(paint) else {
            return Ok(());
        };
        let shape = self.text_shape(text, transform, Some(style), Glyphs::Plain)?;
        self.paint_solid(&solid, Some(Placed::new(&shape)), shape.area());
        self.glyphs(text, transform, paint, None)
    }

    /// Draws glyph by glyph. Without a `solid`, glyphs in the text color are already painted.
    fn glyphs(
        &mut self,
        text: &Text,
        transform: Matrix,
        paint: &Paint,
        solid: Option<&Solid>,
    ) -> Result<(), DeviceError> {
        for span in &text.spans {
            if solid.is_none()
                && matches!(&span.font, TextFont::Font(font) if !may_have_color(font))
            {
                continue;
            }
            for glyph in &span.glyphs {
                let Some(id) = glyph.id else {
                    continue;
                };
                let source = Source {
                    font: &span.font,
                    id,
                };
                let matrix = span.glyph_matrix(glyph).concat(transform);
                match source.look(&self.shared, Glyphs::Plain) {
                    Look::Nothing => {}
                    look @ (Look::Outline | Look::Shape(_)) => {
                        let Some(solid) = solid else {
                            continue;
                        };
                        if let Some((mask, dx, dy)) = self.glyph_mask(source, &look, matrix)? {
                            let placed = Placed {
                                coverage: &mask.coverage,
                                dx,
                                dy,
                            };
                            let area = mask.coverage.area().translate(dx, dy);
                            self.paint_solid(solid, Some(placed), area);
                        }
                    }
                    Look::Colored(list) => {
                        let key = (source.key(), id.0);
                        if self.enter_program(key) {
                            let result = self.draw_list(&list, matrix, paint.alpha);
                            self.programs.pop();
                            result?;
                        }
                    }
                    Look::Layers(nodes) => self.layered_glyph(&nodes, matrix, paint)?,
                    Look::Bitmap(bitmap) => {
                        let FontKey::Font(font) = source.key() else {
                            continue;
                        };
                        let bounds = bitmap.bounds;
                        let place = Matrix::new(
                            bounds.width(),
                            0.0,
                            0.0,
                            bounds.height(),
                            bounds.x0,
                            bounds.y0,
                        );
                        let key = (font, id.0);
                        let image = match self.shared.cache.glyph_images.get(&key) {
                            Some(image) => image,
                            None => {
                                let cost = bitmap_cost(&bitmap);
                                let image = Arc::new(bitmap_image(bitmap));
                                self.shared.cache.glyph_images.insert(key, image, cost)
                            }
                        };
                        self.draw_image(
                            &image,
                            place.concat(matrix),
                            None,
                            paint.alpha,
                            ColorParams::default(),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Starts drawing a glyph program, unless it is already being drawn or nested too deeply.
    fn enter_program(&mut self, key: (FontKey, u32)) -> bool {
        if self.programs.contains(&key) || self.programs.len() >= MAX_PROGRAM_DEPTH {
            self.is_cut.store(true, Ordering::Relaxed);
            self.shared
                .warn("glyph program left out: it draws itself or is nested too deeply");
            return false;
        }
        self.programs.push(key);
        true
    }

    /// The coverage of one glyph, and how far to move it.
    fn glyph_mask(
        &self,
        source: Source<'_>,
        look: &Look,
        matrix: Matrix,
    ) -> Result<Option<(Arc<GlyphMask>, i32, i32)>, DeviceError> {
        let Some((near, phase, (dx, dy))) = split_position(matrix) else {
            return Ok(None);
        };
        let mode = self.shared.options.text_anti_aliasing;
        let key = GlyphKey {
            font: source.key(),
            glyph: source.id.0,
            matrix: [near.a, near.b, near.c, near.d].map(f32::to_bits),
            phase,
            mode,
            nesting: self.programs.len(),
        };
        if let Some(mask) = self.shared.cache.glyphs.get(&key) {
            return Ok(Some((mask, dx, dy)));
        }
        let owner = match source.font {
            TextFont::Font(_) => None,
            TextFont::Program(program) => Some(Arc::clone(program)),
        };
        let keep = |coverage: Coverage| {
            let cost = coverage.bytes() + size_of::<GlyphKey>();
            let mask = Arc::new(GlyphMask {
                coverage,
                _owner: owner.clone(),
            });
            self.shared.cache.glyphs.insert(key.clone(), mask, cost)
        };
        let once = |coverage: Coverage| {
            let mask = GlyphMask {
                coverage,
                _owner: None,
            };
            Some((Arc::new(mask), 0, 0))
        };
        match (look, source.font) {
            (Look::Outline, TextFont::Font(font)) => {
                let Some(outline) = font.outline(source.id) else {
                    return Ok(None);
                };
                if let Some(area) = cached_area(outline.control_bounds(), near) {
                    let coverage = self.outline_mask(&outline, near, area)?;
                    return Ok(Some((keep(coverage), dx, dy)));
                }
                self.outline_mask(&outline, matrix, self.clip.area)
                    .map(once)
            }
            (Look::Shape(list), TextFont::Program(_)) => {
                let entry = (key.font, key.glyph);
                if let Some(area) = cached_area(list.bounds(), near) {
                    let (coverage, is_cut) = self.program_mask(entry, list, near, area)?;
                    // What is missing depends on the programs around this one.
                    let mask = if is_cut {
                        Arc::new(GlyphMask {
                            coverage,
                            _owner: None,
                        })
                    } else {
                        keep(coverage)
                    };
                    return Ok(Some((mask, dx, dy)));
                }
                let (coverage, _) = self.program_mask(entry, list, matrix, self.clip.area)?;
                Ok(once(coverage))
            }
            _ => Ok(None),
        }
    }

    fn outline_mask(
        &self,
        outline: &Path,
        matrix: Matrix,
        area: IntRect,
    ) -> Result<Coverage, DeviceError> {
        let mut rasterizer = self.rasterizer(area, self.shared.options.text_anti_aliasing);
        rasterizer.path(outline, &Affine::from(matrix));
        rasterizer.finish(FillRule::NonZero)
    }

    /// Draws a glyph program and keeps only where it paints.
    ///
    /// Also returns whether glyph programs inside it were left out.
    fn program_mask(
        &self,
        key: (FontKey, u32),
        list: &DisplayList,
        matrix: Matrix,
        area: IntRect,
    ) -> Result<(Coverage, bool), DeviceError> {
        let area = pixel_bounds(list.bounds(), matrix, area);
        if area.is_empty() {
            return Ok((Coverage::default(), false));
        }
        let inks = self.shared.mask_inks(&ColorSpace::device_gray())?;
        let layer = Layer::transparent(area, inks, Depth::Eight, self.layer_limit())
            .map_err(device_error)?;
        let mut child = self.child(layer);
        let is_cut = Arc::new(AtomicBool::new(false));
        child.is_cut = Arc::clone(&is_cut);
        if child.enter_program(key) {
            child.draw_list(list, matrix, 1.0)?;
        }
        let coverage = child.into_layer()?.to_mask(MaskSource::Alpha, None);
        let is_cut = is_cut.load(Ordering::Relaxed);
        self.is_cut.fetch_or(is_cut, Ordering::Relaxed);
        Ok((coverage, is_cut))
    }

    /// The union of all glyphs, or of their strokes.
    pub(crate) fn text_shape(
        &self,
        text: &Text,
        transform: Matrix,
        style: Option<&StrokeStyle>,
        glyphs: Glyphs,
    ) -> Result<Coverage, DeviceError> {
        let matrix = Affine::from(transform);
        let mode = self.shared.options.text_anti_aliasing;
        let mut union: Option<Coverage> = None;
        let mut add = |coverage: Coverage| {
            if !coverage.area().is_empty() {
                union = Some(match union.take() {
                    Some(union) => union.union(&coverage),
                    None => coverage,
                });
            }
        };
        for span in &text.spans {
            // Outlines of one font turn the same way, so they can share a rasterizer.
            let mut outlines = self.rasterizer(self.clip.area, mode);
            for glyph in &span.glyphs {
                let Some(id) = glyph.id else {
                    continue;
                };
                let source = Source {
                    font: &span.font,
                    id,
                };
                let own = span.glyph_matrix(glyph);
                match (source.look(&self.shared, glyphs), source.font) {
                    (Look::Outline, TextFont::Font(font)) => {
                        let Some(outline) = font.outline(id) else {
                            continue;
                        };
                        match style {
                            Some(style) => stroke_path(
                                &mut outlines,
                                &outline.transformed(own),
                                style,
                                &matrix,
                                self.stroke_settings(),
                            ),
                            None => outlines.path(&outline, &Affine::from(own).then(&matrix)),
                        }
                    }
                    (Look::Shape(list), _) => {
                        let key = (source.key(), id.0);
                        let own = own.concat(transform);
                        add(self.program_mask(key, &list, own, self.clip.area)?.0);
                    }
                    _ => {}
                }
            }
            add(outlines.finish(FillRule::NonZero)?);
        }
        Ok(union.unwrap_or_default())
    }

    /// Draws a glyph made of layered paint.
    fn layered_glyph(
        &mut self,
        nodes: &[PaintNode],
        matrix: Matrix,
        paint: &Paint,
    ) -> Result<(), DeviceError> {
        fn store<S: Sample>(layer: &mut Layer, pixels: &[[f32; 4]]) {
            let channels = layer.pixmap.channels();
            let area = layer.area();
            let rows = pixels.chunks_exact(area.width() as usize);
            for (y, colors) in (area.y0..area.y1).zip(rows) {
                let Some(row) = layer.pixmap.row_mut::<S>(y) else {
                    continue;
                };
                for (pixel, [r, g, b, a]) in row.chunks_exact_mut(channels).zip(colors) {
                    // Spot colors, if any, lie between blue and alpha and stay 0.
                    for (sample, value) in pixel.iter_mut().zip([r, g, b]) {
                        *sample = S::from_unit(*value);
                    }
                    if let Some(sample) = pixel.last_mut() {
                        *sample = S::from_unit(*a);
                    }
                }
            }
        }
        let bounds = paint_bounds(nodes, matrix, 0);
        let area = pixel_bounds(bounds, Matrix::IDENTITY, self.clip.area);
        if area.is_empty() {
            return Ok(());
        }
        let rgb = ColorSpace::device_rgb();
        let mut foreground = [0.0; 3];
        match Converter::new(&self.resolve(&paint.space), &rgb, paint.params) {
            Ok(converter) => converter.convert(&paint.components, &mut foreground),
            Err(error) => self.shared.warn(format!("text color ignored: {error}")),
        }
        let pixels = GlyphPainter {
            options: &self.shared.options,
            foreground,
            area,
        }
        .draw(nodes, &Affine::from(matrix))?;
        let inks = self.layer.inks.with_space(&rgb).map_err(device_error)?;
        let depth = self.layer.depth();
        let mut layer = Layer::transparent(area, Arc::new(inks), depth, self.layer_limit())
            .map_err(device_error)?;
        match depth {
            Depth::Eight => store::<u8>(&mut layer, &pixels),
            Depth::Sixteen => store::<u16>(&mut layer, &pixels),
        }
        self.composite(&layer, paint.alpha, BlendMode::Normal);
        Ok(())
    }

    /// Draws a list inside this drawing, as one object with the given opacity.
    pub(crate) fn draw_list(
        &mut self,
        list: &DisplayList,
        matrix: Matrix,
        alpha: f32,
    ) -> Result<(), DeviceError> {
        let (hints, defaults) = (self.hints, self.defaults.clone());
        let is_translucent = alpha < 1.0;
        if is_translucent {
            self.draw(&Event::BeginGroup(Arc::new(Group {
                area: list.bounds(),
                transform: matrix,
                space: None,
                isolated: false,
                knockout: false,
                blend_mode: BlendMode::Normal,
                alpha,
            })))?;
        }
        self.replay(list, matrix, None)?;
        if is_translucent {
            self.draw(&Event::EndGroup)?;
        }
        self.hints = hints;
        self.defaults = defaults;
        Ok(())
    }
}

/// Whether a font has any of the tables with colored glyphs.
fn may_have_color(font: &Font) -> bool {
    const TABLES: [&[u8; 4]; 5] = [b"COLR", b"sbix", b"CBDT", b"EBDT", b"SVG "];
    TABLES.iter().any(|tag| font.table(tag).is_some())
}

fn bitmap_cost(bitmap: &GlyphBitmap) -> usize {
    match &bitmap.pixels {
        BitmapPixels::Png(data) | BitmapPixels::Rgba(data) => data.len(),
        // Kinds added later: assume four bytes per pixel.
        _ => (bitmap.width as usize).saturating_mul(bitmap.height as usize * 4),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_split_into_pixels_and_quarters() {
        let split = |e, f| split_position(Matrix::new(9.0, 0.0, 0.0, -9.0, e, f));
        let (near, phase, whole) = split(10.3, -0.3).expect("near");
        assert_eq!((phase, whole), ((1, 3), (10, -1)));
        assert_eq!((near.e, near.f), (0.25, 0.75));
        let (_, phase, whole) = split(2.9, 0.0).expect("near");
        assert_eq!((phase, whole), ((0, 0), (3, 0)));
        assert!(split(1e30, 0.0).is_none());
        assert!(split(f32::NAN, 0.0).is_none());
    }

    #[test]
    fn only_small_glyphs_are_kept() {
        let em = Rect::new(0.0, 0.0, 1.0, 1.0);
        assert!(cached_area(em, Matrix::scale(100.0, 100.0)).is_some());
        assert!(cached_area(em, Matrix::scale(300.0, 10.0)).is_none());
        assert!(cached_area(Rect::INFINITE, Matrix::IDENTITY).is_none());
    }
}
