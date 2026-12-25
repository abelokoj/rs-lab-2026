//! Cross-crate hooks connecting `rupdf-render`, `rupdf-reflow`, and `rupdf-pdf`.

use std::sync::Arc;

use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, Diagnostics, IntRect, Limits, Matrix};
use rupdf_display::DisplayList;
use rupdf_font::{Font, GlyphId};
use rupdf_reflow::fixed::svg::{GlyphPainter, Rasterizer};
use rupdf_render::{
    AlphaChannel, Background, Depth, RenderOptions, Renderer, Samples, Splitting, SvgGlyphs,
};

/// Renders `OpenType` `SVG ` table color glyphs through `rupdf-reflow`'s SVG engine.
///
/// Pass an `Arc<SvgGlyphRenderer>` to [`RenderOptions::svg_glyphs`] or
/// [`rupdf_output::WriterOptions::svg_glyphs`] when calling lower-level crates directly; the
/// high-level [`Document`](crate::Document) and [`create_writer`](crate::create_writer) APIs wire
/// this automatically.
#[derive(Debug)]
pub struct SvgGlyphRenderer {
    painter: GlyphPainter,
}

impl SvgGlyphRenderer {
    /// Creates an SVG glyph renderer bounded by `limits`.
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            painter: GlyphPainter::new(limits),
        }
    }
}

impl Default for SvgGlyphRenderer {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl SvgGlyphs for SvgGlyphRenderer {
    fn draw(&self, font: &Font, glyph: GlyphId, svg: &[u8]) -> Option<Arc<DisplayList>> {
        self.painter.draw(font, glyph, svg)
    }
}

/// `rupdf-render`-backed implementation of [`Rasterizer`] for pixel-based SVG filters.
#[derive(Debug)]
pub(crate) struct SvgFilterRasterizer {
    limits: Limits,
    diagnostics: Diagnostics,
    svg_glyphs: Arc<dyn SvgGlyphs>,
}

impl SvgFilterRasterizer {
    pub(crate) fn new(
        limits: Limits,
        diagnostics: Diagnostics,
        svg_glyphs: Arc<dyn SvgGlyphs>,
    ) -> Self {
        Self {
            limits,
            diagnostics,
            svg_glyphs,
        }
    }
}

impl Rasterizer for SvgFilterRasterizer {
    fn rasterize(
        &self,
        list: &DisplayList,
        transform: Matrix,
        size: (u32, u32),
        cancel: &CancelToken,
    ) -> Option<Vec<u8>> {
        if size.0 == 0 || size.1 == 0 {
            return None;
        }
        let width = i32::try_from(size.0).ok()?;
        let height = i32::try_from(size.1).ok()?;
        let mut options = RenderOptions::default();
        options.transform = transform;
        options.area = Some(IntRect::new(0, 0, width, height));
        options.space = ColorSpace::device_rgb();
        options.depth = Depth::Eight;
        options.alpha = AlphaChannel::Premultiplied;
        options.background = Background::Transparent;
        // Single-piece rendering avoids nested rayon contention inside filter passes.
        options.splitting = Splitting::Whole;
        options.limits = self.limits;
        options.cancel = cancel.clone();
        options.diagnostics = self.diagnostics.clone();
        options.svg_glyphs = Some(Arc::clone(&self.svg_glyphs));

        let pixmap = Renderer::new(options).render(list).ok()?;
        if pixmap.width() != size.0 || pixmap.height() != size.1 || pixmap.channels() != 4 {
            return None;
        }
        let row_bytes = (size.0 as usize).checked_mul(4)?;
        let total_bytes = row_bytes.checked_mul(size.1 as usize)?;
        if pixmap.stride() == row_bytes {
            return match pixmap.into_samples() {
                Samples::Eight(bytes) if bytes.len() == total_bytes => Some(bytes),
                _ => None,
            };
        }
        let mut out = Vec::with_capacity(total_bytes);
        for y in 0..height {
            let row = pixmap.row_8(y)?;
            if row.len() != row_bytes {
                return None;
            }
            out.extend_from_slice(row);
        }
        Some(out)
    }
}
