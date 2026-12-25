//! Small types shared by every part of the crate.

/// The number of a glyph inside one font.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlyphId(pub u32);

impl GlyphId {
    /// The glyph shown for characters a font does not have.
    pub const NOTDEF: Self = Self(0);
}

/// The direction in which glyphs of a run follow each other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WritingMode {
    /// Glyphs advance along the x axis.
    #[default]
    Horizontal,
    /// Glyphs advance down the page.
    Vertical,
}
