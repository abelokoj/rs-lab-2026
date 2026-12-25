//! Font programs: those embedded in the file, and substitutes for those that are not.

use rupdf_font::type1::Type1Font;
use rupdf_font::{FallbackQuery, Font, FontFormat, GlyphId, SyntheticStyle};

use super::super::loader::Scope;
use crate::syntax::Dict;

/// Flags of a font descriptor (ISO 32000-2, table 121).
mod flags {
    pub(super) const FIXED_PITCH: i64 = 1;
    pub(super) const SERIF: i64 = 1 << 1;
    pub(super) const SYMBOLIC: i64 = 1 << 2;
    pub(super) const NONSYMBOLIC: i64 = 1 << 5;
    pub(super) const ITALIC: i64 = 1 << 6;
    pub(super) const FORCE_BOLD: i64 = 1 << 18;
}

/// Vertical stems from this many thousandths of an em on look bold.
const BOLD_STEMS: f32 = 120.0;

/// A font descriptor with the program it embeds.
#[derive(Default)]
pub(super) struct Descriptor {
    pub(super) program: Option<Program>,
    /// The width of characters without one, in thousandths of an em.
    pub(super) missing_width: Option<f32>,
    flags: i64,
    weight: Option<f32>,
    stem: Option<f32>,
    angle: f32,
}

/// An embedded font program.
pub(super) struct Program {
    pub(super) font: Font,
    /// The bytes of the font file.
    size: usize,
    /// A Type 1 font once more, for the encoding it has built in.
    type1: Option<Type1Font>,
}

impl Descriptor {
    /// Reads the descriptor of a font dictionary. A missing one says nothing.
    pub(super) fn read(scope: &Scope<'_>, font: &Dict) -> Self {
        let descriptor = scope.get(font, "FontDescriptor");
        let Some(dict) = descriptor.as_dict() else {
            return Self::default();
        };
        Self {
            program: read_program(scope, dict),
            missing_width: scope.number(dict, "MissingWidth"),
            flags: scope.int(dict, "Flags").unwrap_or(0),
            weight: scope.number(dict, "FontWeight"),
            stem: scope.number(dict, "StemV"),
            angle: scope.number(dict, "ItalicAngle").unwrap_or(0.0),
        }
    }

    /// Whether the font has characters outside the standard Latin set.
    pub(super) const fn is_symbolic(&self) -> bool {
        self.flags & flags::SYMBOLIC != 0 && self.flags & flags::NONSYMBOLIC == 0
    }

    /// The memory the program takes.
    pub(super) fn cost(&self) -> usize {
        self.program.as_ref().map_or(0, |program| program.size)
    }

    /// Finds a font to use in place of one that is not embedded.
    ///
    /// `sample` is a character that the text is likely to have, and `language` tells apart the
    /// regional forms of Chinese characters.
    pub(super) fn substitute(
        &self,
        scope: &Scope<'_>,
        name: &str,
        sample: char,
        language: Option<&str>,
    ) -> Option<Font> {
        let fonts = scope.loader().fonts();
        // Multiple master instances have their design coordinates in the name: Myriad_400_600.
        let name = match name.split_once('_') {
            Some((family, rest)) if rest.starts_with(|c: char| c.is_ascii_digit()) => family,
            _ => name,
        };
        let words = name.to_ascii_lowercase();
        let is_bold = self.flags & flags::FORCE_BOLD != 0
            || words.contains("bold")
            || words.contains("black")
            || words.contains("heavy")
            || self.stem.is_some_and(|stem| stem >= BOLD_STEMS);
        let is_italic = self.flags & flags::ITALIC != 0
            || self.angle != 0.0
            || words.contains("italic")
            || words.contains("oblique");
        let query = FallbackQuery {
            script: None,
            language: language.map(str::to_owned),
            weight: match self.weight {
                Some(weight) if (1.0..=1000.0).contains(&weight) => weight as u16,
                _ if is_bold => 700,
                _ => 400,
            },
            italic: is_italic,
            serif: self.flags & flags::SERIF != 0 || words.contains("times"),
            monospace: self.flags & flags::FIXED_PITCH != 0 || words.contains("courier"),
        };
        let family = match (query.monospace, query.serif) {
            (true, _) => "Courier",
            (false, true) => "Times",
            (false, false) => "Helvetica",
        };
        let style = match (query.weight >= 600, is_italic) {
            (true, true) => ",BoldItalic",
            (true, false) => ",Bold",
            (false, true) => ",Italic",
            (false, false) => "",
        };
        let has_sample = |font: &Font| language.is_none() || font.glyph_for_char(sample).is_some();
        let named = (!name.is_empty())
            .then(|| fonts.find(name, &query))
            .flatten();
        let font = named
            .filter(has_sample)
            .or_else(|| {
                fonts
                    .standard14(&format!("{family}{style}"))
                    .filter(has_sample)
            })
            .or_else(|| fonts.fallback(sample, &query))?;
        let style = SyntheticStyle {
            embolden: if query.weight >= 600 && !font.is_bold() {
                SyntheticStyle::BOLD_STRENGTH
            } else {
                0.0
            },
            slant: if is_italic && !font.is_italic() {
                SyntheticStyle::ITALIC_SLANT
            } else {
                0.0
            },
        };
        Some(if style == SyntheticStyle::default() {
            font
        } else {
            font.with_synthetic(style)
        })
    }
}

/// Reads an embedded font. Its format is found from the data, because the key and the subtype
/// are often wrong.
fn read_program(scope: &Scope<'_>, descriptor: &Dict) -> Option<Program> {
    for key in ["FontFile", "FontFile2", "FontFile3"] {
        let object = scope.get(descriptor, key);
        let Some(stream) = object.as_stream() else {
            continue;
        };
        let data = scope.stream_bytes(stream);
        match Font::from_bytes(data.as_slice().into(), 0) {
            Ok(font) => {
                let type1 = (font.format() == FontFormat::Type1)
                    .then(|| Type1Font::parse(&data).ok())
                    .flatten();
                return Some(Program {
                    font,
                    size: data.len(),
                    type1,
                });
            }
            Err(error) => scope.warn(format!("embedded font: {error}")),
        }
    }
    None
}

impl Program {
    /// Whether glyphs are found by name, as in Type 1 fonts and their compact form.
    pub(super) fn has_named_glyphs(&self) -> bool {
        matches!(
            self.font.format(),
            FontFormat::Type1 | FontFormat::Cff | FontFormat::OpenTypeCff
        )
    }

    /// Returns the glyph of every code in the encoding that is built into the font.
    pub(super) fn built_in_glyphs(&self) -> Vec<Option<GlyphId>> {
        let codes = 0..=u8::MAX;
        match self.font.format() {
            FontFormat::Type1 => {
                let Some(program) = &self.type1 else {
                    return Vec::new();
                };
                codes
                    .map(|code| self.font.glyph_for_name(program.encoding(code)?))
                    .collect()
            }
            FontFormat::Cff | FontFormat::OpenTypeCff => {
                let table = match self.font.table(b"CFF ") {
                    Some(table) => Some(table.to_vec()),
                    None => self.font.to_bytes(),
                };
                let table = table.unwrap_or_default();
                let encoding = read_fonts::ps::cff::CffFontRef::new_cff(&table, 0, None)
                    .ok()
                    .and_then(|font| font.encoding());
                let Some(encoding) = encoding else {
                    return Vec::new();
                };
                codes
                    .map(|code| encoding.map(code).map(|glyph| GlyphId(glyph.to_u32())))
                    .map(|glyph| glyph.filter(|glyph| *glyph != GlyphId::NOTDEF))
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}
