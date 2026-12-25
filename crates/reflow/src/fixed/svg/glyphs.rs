//! Glyphs from the `SVG ` table of a font.

use std::fmt;
use std::sync::Arc;

use rupdf_codec::crypto;
use rupdf_core::xml::Document;
use rupdf_core::{Cache, Diagnostics, Limits, Matrix};
use rupdf_display::DisplayList;
use rupdf_font::{Font, GlyphId};

use super::{PIXEL, SvgOptions, drawing, parse};

/// Which document of which font, identified by its content hash so freshly allocated buffers
/// with the same bytes share one parsed tree and reused addresses never collide.
type DocumentKey = (u64, [u8; 32]);

/// Draws the glyphs of fonts whose glyphs are SVG drawings, and remembers them.
///
/// The method [`GlyphPainter::draw`] has the form that the drawing engine expects.
pub struct GlyphPainter {
    limits: Limits,
    documents: Cache<DocumentKey, Document>,
    /// Finished drawings; `None` for glyphs that their document does not have.
    glyphs: Cache<(u64, u32), Option<Arc<DisplayList>>>,
}

impl GlyphPainter {
    /// Creates a painter that keeps at most half of `limits.max_cache` bytes of drawings and as
    /// much of parsed documents.
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            documents: Cache::new(limits.max_cache / 2),
            glyphs: Cache::new(limits.max_cache / 2),
        }
    }

    /// Draws the element `glyphN` of an entry of the `SVG ` table, which may be compressed.
    ///
    /// The drawing is in em with y pointing up. `None` means that there is no such glyph.
    #[must_use]
    pub fn draw(&self, font: &Font, glyph: GlyphId, svg: &[u8]) -> Option<Arc<DisplayList>> {
        let key = (font.id(), glyph.0);
        if let Some(known) = self.glyphs.get(&key) {
            return (*known).clone();
        }
        let drawing = self.draw_new(font, glyph, svg).map(Arc::new);
        // An event with its shape takes a few hundred bytes.
        let cost = 64 + drawing.as_ref().map_or(0, |list| list.len() * 400);
        (*self.glyphs.insert(key, Arc::new(drawing), cost)).clone()
    }

    fn draw_new(&self, font: &Font, glyph: GlyphId, svg: &[u8]) -> Option<DisplayList> {
        let key = (font.id(), crypto::sha256(svg));
        let document = match self.documents.get(&key) {
            Some(document) => document,
            None => {
                let document = parse(svg, self.limits.max_decoded_stream).ok()?;
                // Parsed markup takes a few times the space of its text.
                self.documents
                    .insert(key, Arc::new(document), svg.len().saturating_mul(4))
            }
        };
        let units = font.units_per_em();
        if units <= 0.0 {
            return None;
        }
        let id = format!("glyph{}", glyph.0);
        document
            .document_node()
            .descendants()
            .find(|node| node.attr("id").or_else(|| node.attr("xml:id")) == Some(id.as_str()))?;
        let to_em = 1.0 / units;
        let options = SvgOptions {
            element: Some(id),
            // One unit of the drawing is one unit of the font, and drawings point down.
            transform: Matrix::scale(to_em / PIXEL, -to_em / PIXEL),
            limits: self.limits,
            diagnostics: Diagnostics::new(),
            ..SvgOptions::default()
        };
        Some(drawing::draw(&document, &options, (units, units)).list)
    }
}

impl fmt::Debug for GlyphPainter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlyphPainter")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use rupdf_display::Event;

    use super::*;
    use crate::fixed::testing::font_file;

    #[test]
    fn glyphs_are_found_by_id_and_measured_in_em() {
        let font = Font::from_bytes(font_file("A").into(), 0).expect("a valid font");
        let painter = GlyphPainter::new(Limits::default());
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><g transform='translate(0 -100)'>
            <rect id='glyph1' width='500' height='100' fill='var(--color0, #ff0000)'/>
            <rect id='glyph2' width='9' height='9'/></g></svg>";
        let list = painter.draw(&font, GlyphId(1), svg).expect("a glyph");
        let events: Vec<&Event> = list.events().collect();
        let [
            Event::FillPath {
                path,
                transform,
                paint,
                ..
            },
        ] = events.as_slice()
        else {
            panic!("expected one shape, got {events:?}");
        };
        let area = transform.transform_rect(path.bounds());
        assert!((area.x1 - 0.5).abs() < 1e-6 && (area.y1 - 0.1).abs() < 1e-6);
        assert!(area.y0.abs() < 1e-6);
        assert_eq!(*paint.components, [1.0, 0.0, 0.0]);
        assert!((list.bounds().x1 - 1.0).abs() < 1e-5 && (list.bounds().y0 + 1.0).abs() < 1e-5);
        assert!(painter.draw(&font, GlyphId(3), svg).is_none());
    }

    #[test]
    fn compressed_glyph_documents_are_unpacked_and_distinct() {
        let font = Font::from_bytes(font_file("AB").into(), 0).expect("a valid font");
        let painter = GlyphPainter::new(Limits::default());
        let plain = b"<svg xmlns='http://www.w3.org/2000/svg'><rect id='glyph1' width='100' height='100'/></svg>";
        let other = b"<svg xmlns='http://www.w3.org/2000/svg'><rect id='glyph2' width='200' height='100'/></svg>";
        // Wrap `plain` in a minimal gzip header + stored deflate block.
        let mut gzipped = b"\x1f\x8b\x08\0\0\0\0\0\0\x03\x01".to_vec();
        let len = plain.len() as u16;
        gzipped.extend(len.to_le_bytes());
        gzipped.extend((!len).to_le_bytes());
        gzipped.extend_from_slice(plain);
        gzipped.extend([0; 8]);
        assert!(painter.draw(&font, GlyphId(1), &gzipped).is_some());
        assert!(painter.draw(&font, GlyphId(2), other).is_some());
    }
}
