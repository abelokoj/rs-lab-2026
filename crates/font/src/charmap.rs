//! Direct access to the character maps of an sfnt font.
//!
//! PDF maps codes to `TrueType` glyphs through particular `cmap` subtables (ISO 32000-2, 9.6.5.4), so
//! the best Unicode subtable, which [`Font::glyph_for_char`] uses, is not enough.

use crate::font::Face;
use crate::{Font, GlyphId};

/// A subtable of `cmap`, named by its platform and encoding numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CmapTable {
    /// Windows symbol, (3, 0). Codes live at 0xF000 and up, sometimes at 0xF100 or 0xF200.
    WindowsSymbol,
    /// Windows Unicode, basic plane only, (3, 1).
    WindowsUnicode,
    /// Windows Unicode, all planes, (3, 10).
    WindowsUnicodeFull,
    /// Macintosh Roman, (1, 0), with one-byte codes.
    MacRoman,
    /// The Unicode platform, (0, any).
    Unicode,
}

impl CmapTable {
    fn matches(self, (platform, encoding): (u16, u16)) -> bool {
        match self {
            Self::WindowsSymbol => (platform, encoding) == (3, 0),
            Self::WindowsUnicode => (platform, encoding) == (3, 1),
            Self::WindowsUnicodeFull => (platform, encoding) == (3, 10),
            Self::MacRoman => (platform, encoding) == (1, 0),
            Self::Unicode => platform == 0,
        }
    }
}

impl Font {
    /// Returns whether the font has this subtable in a format that can be read.
    #[must_use]
    pub fn has_cmap(&self, table: CmapTable) -> bool {
        let Face::Model(face) = self.face() else {
            return false;
        };
        let mut encodings = face.font.charmap().encodings();
        encodings.any(|encoding| encoding.sfnt_ids().is_some_and(|ids| table.matches(ids)))
    }

    /// Looks a code up in one subtable, without falling back to any other.
    ///
    /// In [`CmapTable::WindowsSymbol`] a one-byte code is tried as it is and then in the ranges at
    /// 0xF000, 0xF100, and 0xF200. Codes that lead to glyph 0 count as missing.
    #[must_use]
    pub fn cmap_glyph(&self, table: CmapTable, code: u32) -> Option<GlyphId> {
        let Face::Model(face) = self.face() else {
            return None;
        };
        let bases: &[u32] = if table == CmapTable::WindowsSymbol && code <= 0xFF {
            &[0, 0xF000, 0xF100, 0xF200]
        } else {
            &[0]
        };
        let charmap = face.font.charmap();
        charmap
            .encodings()
            .filter(|encoding| encoding.sfnt_ids().is_some_and(|ids| table.matches(ids)))
            .find_map(|encoding| {
                bases
                    .iter()
                    .find_map(|base| charmap.map_code(encoding, base + code))
            })
            .map(|glyph| GlyphId(glyph.to_u32()))
    }
}
