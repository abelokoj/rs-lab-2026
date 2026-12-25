//! Positioned text.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use rupdf_core::{Matrix, Point, Rect};
use rupdf_font::{Font, GlyphId, WritingMode};

use crate::DisplayList;

/// Glyphs that are painted together.
#[derive(Debug, Clone, Default)]
pub struct Text {
    /// Runs in painting order.
    pub spans: Vec<TextSpan>,
}

impl Text {
    /// Returns the area covered by the glyphs, in text space.
    #[must_use]
    pub fn bounds(&self) -> Rect {
        self.spans
            .iter()
            .fold(Rect::INVALID, |area, span| area.enclose(span.bounds()))
    }

    /// Returns `true` when there are no glyphs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spans.iter().all(|span| span.glyphs.is_empty())
    }
}

/// Glyphs that share a font, a size, and a language.
#[derive(Debug, Clone)]
pub struct TextSpan {
    /// Font of every glyph.
    pub font: TextFont,
    /// Maps glyph space (1 unit = 1 em, y up) to text space. Its translation is not used.
    pub matrix: Matrix,
    /// Direction in which the glyphs advance.
    pub writing_mode: WritingMode,
    /// Bidirectional embedding level; odd levels read from right to left.
    pub bidi_level: u8,
    /// BCP 47 language tag, when known.
    pub language: Option<Arc<str>>,
    /// Glyphs in painting order.
    pub glyphs: Vec<TextGlyph>,
    /// Text of all glyphs; see [`TextSpan::glyph_text`].
    text: String,
}

/// One positioned glyph of a [`TextSpan`].
#[derive(Debug, Clone, PartialEq)]
pub struct TextGlyph {
    /// Glyph to paint, or `None` when only the text is known.
    pub id: Option<GlyphId>,
    /// Position of the glyph origin in text space.
    pub origin: Point,
    /// Distance to the next glyph in em, along the writing direction.
    pub advance: f32,
    /// Character code in the source document, or 0.
    pub code: u32,
    /// Bytes of the span's text that this glyph stands for.
    text: Range<u32>,
}

impl TextSpan {
    /// Creates a span with no glyphs.
    #[must_use]
    pub const fn new(font: TextFont, matrix: Matrix, writing_mode: WritingMode) -> Self {
        Self {
            font,
            matrix,
            writing_mode,
            bidi_level: 0,
            language: None,
            glyphs: Vec::new(),
            text: String::new(),
        }
    }

    /// Adds a glyph that stands for `text`, which is empty when the meaning is unknown.
    ///
    /// When several glyphs form one character, give its text to the first and an empty string to
    /// the others.
    pub fn push(
        &mut self,
        id: Option<GlyphId>,
        origin: Point,
        advance: f32,
        code: u32,
        text: &str,
    ) {
        let start = self.text.len();
        let range = match (u32::try_from(start), u32::try_from(start + text.len())) {
            (Ok(start), Ok(end)) => {
                self.text.push_str(text);
                start..end
            }
            // A span with over 4 GiB of text keeps its glyphs but not the rest of the text.
            _ => 0..0,
        };
        self.glyphs.push(TextGlyph {
            id,
            origin,
            advance,
            code,
            text: range,
        });
    }

    /// Returns the text of the whole span.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns the text that `glyph`, one of this span's glyphs, stands for.
    #[must_use]
    pub fn glyph_text(&self, glyph: &TextGlyph) -> &str {
        self.text
            .get(glyph.text.start as usize..glyph.text.end as usize)
            .unwrap_or("")
    }

    /// Returns the matrix that maps the space of `glyph` to text space.
    #[must_use]
    pub fn glyph_matrix(&self, glyph: &TextGlyph) -> Matrix {
        Matrix {
            e: glyph.origin.x,
            f: glyph.origin.y,
            ..self.matrix
        }
    }

    /// Returns the area covered by the glyphs, in text space.
    #[must_use]
    pub fn bounds(&self) -> Rect {
        self.glyphs.iter().fold(Rect::INVALID, |area, glyph| {
            let Some(id) = glyph.id else {
                return area;
            };
            let own = self.font.glyph_bounds(id);
            if own.is_valid() {
                area.enclose(self.glyph_matrix(glyph).transform_rect(own))
            } else {
                area
            }
        })
    }
}

/// Where glyph shapes come from.
#[derive(Clone)]
pub enum TextFont {
    /// A font file.
    Font(Font),
    /// Glyphs drawn by page content (PDF Type 3 fonts).
    Program(Arc<dyn GlyphProgram>),
}

impl TextFont {
    /// Returns the font name, or an empty string.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Font(font) => font.name(),
            Self::Program(program) => program.name(),
        }
    }

    /// Returns the area a glyph may cover, in em with y up.
    #[must_use]
    pub fn glyph_bounds(&self, glyph: GlyphId) -> Rect {
        match self {
            Self::Font(font) => font.glyph_bounds(glyph),
            Self::Program(program) => program.glyph_bounds(glyph),
        }
    }
}

impl fmt::Debug for TextFont {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Font(_) => "Font",
            Self::Program(_) => "Program",
        };
        f.debug_tuple(kind).field(&self.name()).finish()
    }
}

/// A font whose glyphs are drawings.
pub trait GlyphProgram: Send + Sync {
    /// Returns the font name, or an empty string.
    fn name(&self) -> &str;

    /// Returns the area a glyph may cover, in em with y up.
    fn glyph_bounds(&self, glyph: GlyphId) -> Rect;

    /// Returns the drawing of a glyph, or `None` when the font has no such glyph.
    fn glyph(&self, glyph: GlyphId) -> Option<GlyphDrawing>;
}

/// The drawing of one glyph, in em with y up.
#[derive(Debug, Clone)]
pub enum GlyphDrawing {
    /// Only the shape matters; it is painted with the text color (`d1` in PDF).
    Shape(Arc<DisplayList>),
    /// The drawing has its own colors (`d0` in PDF).
    Colored(Arc<DisplayList>),
}
