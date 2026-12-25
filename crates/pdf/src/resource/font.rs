//! PDF fonts (ISO 32000-2, clause 9): from character codes to glyphs, widths, and text.

mod composite;
mod program;
mod simple;

use std::collections::HashMap;
use std::fmt;
use std::iter;
use std::sync::Arc;

use rupdf_core::{Matrix, Point, Rect};
use rupdf_font::cmap::CMap;
use rupdf_font::{Font, GlyphId, WritingMode};

use super::ResourceError;
use super::loader::{Cached, Kind, Loaded, Scope, WRONG_KIND};
use crate::syntax::{Dict, Object, Stream};
use composite::CompositeFont;

/// `CMaps` that build on each other through `/UseCMap`; more are left out.
const MAX_CMAP_BASES: usize = 8;

/// The bytes a predefined `CMap` takes, roughly.
const CMAP_COST: usize = 1 << 16;

/// A font of a PDF file.
#[derive(Debug)]
pub struct PdfFont {
    name: String,
    writing_mode: WritingMode,
    kind: FontKind,
}

#[derive(Debug)]
enum FontKind {
    /// A font with one-byte codes, listed in order.
    Simple {
        font: Option<Font>,
        codes: Vec<CharCode>,
    },
    Composite(CompositeFont),
    Type3 {
        font: Type3Font,
        codes: Vec<CharCode>,
    },
}

impl PdfFont {
    /// Returns the name the document gives the font, with any subset tag.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns whether text runs along the line or down the page.
    #[must_use]
    pub const fn writing_mode(&self) -> WritingMode {
        self.writing_mode
    }

    /// Returns the font program, embedded or a substitute.
    ///
    /// Type 3 fonts have none, and neither has a font for which no substitute was found.
    #[must_use]
    pub fn font(&self) -> Option<&Font> {
        match &self.kind {
            FontKind::Simple { font, .. } => font.as_ref(),
            FontKind::Composite(font) => font.font(),
            FontKind::Type3 { .. } => None,
        }
    }

    /// Returns whether content streams draw the glyphs.
    #[must_use]
    pub const fn is_type3(&self) -> bool {
        matches!(self.kind, FontKind::Type3 { .. })
    }

    /// Returns the glyph procedures of a Type 3 font.
    #[must_use]
    pub const fn type3(&self) -> Option<&Type3Font> {
        match &self.kind {
            FontKind::Type3 { font, .. } => Some(font),
            _ => None,
        }
    }

    /// Splits a string shown with this font into its characters.
    pub fn decode<'a>(&'a self, text: &'a [u8]) -> impl Iterator<Item = CharCode> + 'a {
        let mut rest = text;
        iter::from_fn(move || {
            let first = *rest.first()?;
            let character = match &self.kind {
                FontKind::Simple { codes, .. } | FontKind::Type3 { codes, .. } => {
                    codes.get(usize::from(first))?.clone()
                }
                FontKind::Composite(font) => font.next(rest),
            };
            rest = rest.get(character.len.max(1)..).unwrap_or_default();
            Some(character)
        })
    }
}

/// One character of a string: what to draw, how far to move, and what it says.
#[derive(Debug, Clone, PartialEq)]
pub struct CharCode {
    /// The character code.
    pub code: u32,
    /// The bytes the code takes in the string.
    pub len: usize,
    /// The glyph to draw, or `None` for nothing.
    ///
    /// For a Type 3 font it is the key of [`Type3Font::procedure`].
    pub glyph: Option<GlyphId>,
    /// The horizontal advance in em, that is, in units of the text size.
    pub width: f32,
    /// Where vertical text places the glyph; `None` in a horizontal font.
    pub vertical: Option<VerticalMetrics>,
    /// The horizontal scale for the glyph, which fits a substitute to the declared width.
    ///
    /// It is 1 for embedded fonts.
    pub scale_x: f32,
    /// What the character says, which may be nothing.
    pub text: CharText,
    /// Whether this is the one-byte code 32, to which word spacing applies.
    pub is_space: bool,
}

/// Measures of a glyph for vertical writing, in em.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VerticalMetrics {
    /// How far text moves along the y axis. Negative numbers go down the page.
    pub advance: f32,
    /// Where the vertical origin lies, seen from the horizontal origin. It goes on the text
    /// position, so the glyph is drawn at the text position minus this.
    pub origin: Point,
}

/// The longest text in bytes that [`CharText`] stores in place.
const INLINE_TEXT: usize = 14;

/// The text of one character. Cheap to clone.
#[derive(Clone, Default)]
pub struct CharText(TextStorage);

#[derive(Clone)]
enum TextStorage {
    /// Fonts are shared by threads, which would compete for the count of an [`Arc`].
    Inline {
        len: u8,
        bytes: [u8; INLINE_TEXT],
    },
    Shared(Arc<str>),
}

impl Default for TextStorage {
    fn default() -> Self {
        Self::Inline {
            len: 0,
            bytes: [0; INLINE_TEXT],
        }
    }
}

impl CharText {
    /// Returns the text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            TextStorage::Inline { len, bytes } => bytes
                .get(..usize::from(*len))
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .unwrap_or_default(),
            TextStorage::Shared(text) => text,
        }
    }
}

impl From<&str> for CharText {
    fn from(text: &str) -> Self {
        let mut bytes = [0; INLINE_TEXT];
        Self(
            match (bytes.get_mut(..text.len()), u8::try_from(text.len())) {
                (Some(target), Ok(len)) => {
                    target.copy_from_slice(text.as_bytes());
                    TextStorage::Inline { len, bytes }
                }
                _ => TextStorage::Shared(text.into()),
            },
        )
    }
}

impl AsRef<str> for CharText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for CharText {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for CharText {}

impl fmt::Debug for CharText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

/// The glyphs of a Type 3 font, which are content streams.
#[derive(Debug)]
pub struct Type3Font {
    /// Maps glyph space to text space, where the text size is 1.
    pub matrix: Matrix,
    /// The resources of the glyph procedures; without them, those of the page apply.
    pub resources: Option<Dict>,
    /// The area of all glyphs in text space, if the font states a usable one.
    pub bounds: Option<Rect>,
    procedures: HashMap<GlyphId, Arc<Stream>>,
}

impl Type3Font {
    /// Returns the content stream that draws a glyph of [`CharCode::glyph`].
    #[must_use]
    pub fn procedure(&self, glyph: GlyphId) -> Option<Arc<Stream>> {
        self.procedures.get(&glyph).cloned()
    }
}

/// Loads a font, or takes it from the cache.
pub(super) fn load(scope: &Scope<'_>, object: &Object) -> Result<Arc<PdfFont>, ResourceError> {
    match scope.cached(Kind::Font, object, build)? {
        Cached::Font(font) => Ok(font),
        _ => Err(WRONG_KIND),
    }
}

fn build(scope: &Scope<'_>, object: &Object) -> Result<Loaded, ResourceError> {
    let dict = object.as_dict().ok_or(ResourceError::Missing("font"))?;
    let subtype = scope.get(dict, "Subtype");
    let (font, cost) = match subtype.as_name().map(|name| name.as_bytes()) {
        Some(b"Type3") => simple::load_type3(scope, dict),
        Some(b"Type0" | b"CIDFontType0" | b"CIDFontType2") => composite::load(scope, dict)?,
        // Damaged fonts may have a wrong or no subtype.
        _ if dict.contains_key("DescendantFonts") => composite::load(scope, dict)?,
        _ if dict.contains_key("CharProcs") => simple::load_type3(scope, dict),
        _ => simple::load(scope, dict),
    };
    Ok((Cached::Font(Arc::new(font)), cost))
}

fn base_font(scope: &Scope<'_>, dict: &Dict) -> String {
    let name = scope.get(dict, "BaseFont");
    name.as_name()
        .map(|name| name.to_text().into_owned())
        .unwrap_or_default()
}

/// Loads the `ToUnicode` `CMap` of a font.
fn to_unicode(scope: &Scope<'_>, dict: &Dict) -> Option<Arc<CMap>> {
    let object = dict.get("ToUnicode")?;
    // A name there can only be Identity, which gives no text.
    scope.resolve(object).as_stream()?;
    match load_cmap(scope, object) {
        Ok(cmap) => Some(cmap),
        Err(error) => {
            scope.warn(format!("ToUnicode of a font: {error}"));
            None
        }
    }
}

/// Loads a `CMap` from a stream, or by the name of a predefined one.
fn load_cmap(scope: &Scope<'_>, object: &Object) -> Result<Arc<CMap>, ResourceError> {
    let resolved = scope.resolve(object);
    // The cache knows predefined CMaps by their names, wherever the names come from.
    let object = if resolved.as_name().is_some() {
        &resolved
    } else {
        object
    };
    match scope.cached(Kind::CMap, object, build_cmap)? {
        Cached::CMap(cmap) => Ok(cmap),
        _ => Err(WRONG_KIND),
    }
}

fn build_cmap(scope: &Scope<'_>, object: &Object) -> Result<Loaded, ResourceError> {
    let source = scope.loader().cmaps();
    let (cmap, cost) = match object {
        Object::Name(name) => {
            let cmap = CMap::predefined(&name.to_text(), source)
                .map_err(|_| ResourceError::Missing("predefined CMap"))?;
            (cmap, CMAP_COST)
        }
        Object::Stream(stream) => {
            let data = scope.stream_bytes(stream);
            let cmap = CMap::parse(&data, source).map_err(|_| ResourceError::Invalid("CMap"))?;
            let cmap = match read_base(scope, &stream.dict) {
                Some(base) => cmap.with_base(CMap::clone(&base)),
                None => cmap,
            };
            (cmap, data.len().saturating_mul(2))
        }
        _ => return Err(ResourceError::Missing("CMap")),
    };
    for warning in cmap.warnings() {
        scope.warn(format!("CMap: {warning}"));
    }
    Ok((Cached::CMap(Arc::new(cmap)), cost))
}

/// Loads the `CMap` that another one builds on.
fn read_base(scope: &Scope<'_>, dict: &Dict) -> Option<Arc<CMap>> {
    let base = dict.get("UseCMap")?;
    if scope.depth() > MAX_CMAP_BASES {
        return None;
    }
    match load_cmap(scope, base) {
        Ok(base) => Some(base),
        Err(error) => {
            scope.warn(format!("base of a CMap: {error}"));
            None
        }
    }
}

/// Picks the first text that says something to a reader, or else the first at all.
fn best_text(candidates: impl IntoIterator<Item = Option<String>>) -> CharText {
    let mut second_best = None;
    for text in candidates.into_iter().flatten() {
        if is_readable(&text) {
            return text.as_str().into();
        }
        if second_best.is_none() && !text.chars().all(|c| matches!(c, '\0' | '\u{fffd}')) {
            second_best = Some(text);
        }
    }
    second_best.as_deref().unwrap_or_default().into()
}

/// Whether text has more than control characters, private ones, and signs of a failed conversion.
fn is_readable(text: &str) -> bool {
    text.chars().any(|character| {
        !character.is_control()
            && !matches!(
                character,
                '\u{fffd}'
                    | '\u{e000}'..='\u{f8ff}'
                    | '\u{f0000}'..='\u{ffffd}'
                    | '\u{100000}'..='\u{10fffd}'
            )
    })
}

/// Returns how much to stretch the glyph of a substitute, so that it fills the declared width.
fn fit(font: &Font, glyph: Option<GlyphId>, width: f32) -> f32 {
    /// Beyond this factor, the declared width is more likely to be wrong than the glyph.
    const MAX_SCALE: f32 = 4.0;
    let own = glyph.map_or(0.0, |glyph| font.advance(glyph, WritingMode::Horizontal));
    if own > 0.0 && width > 0.0 {
        (width / own).clamp(1.0 / MAX_SCALE, MAX_SCALE)
    } else {
        1.0
    }
}

#[cfg(test)]
mod testing {
    //! A small TrueType font for the tests of this module.

    /// Platform ID, encoding ID, and `(code, glyph_id)` pairs for a test cmap subtable.
    pub(crate) type CmapSubtable<'a> = (u16, u16, &'a [(u16, u16)]);

    /// Builds a font whose glyphs are squares. Glyph `n` is `n * 100` units of 1000 wide.
    ///
    /// `cmaps` lists the subtables as platform, encoding, and pairs of code and glyph.
    pub(crate) fn truetype(glyphs: u16, cmaps: &[CmapSubtable<'_>]) -> Vec<u8> {
        let words = |values: &[i32]| -> Vec<u8> {
            values
                .iter()
                .flat_map(|value| (*value as u16).to_be_bytes())
                .collect()
        };
        let mut glyph = words(&[1, 0, 0, 500, 500, 3, 0]);
        glyph.extend([1; 4]);
        glyph.extend(words(&[0, 500, 0, -500, 0, 0, 500, 0]));
        let mut head = words(&[1, 0, 1, 0, 0, 0, 0x5f0f, 0x3cf5, 0, 1000]);
        head.extend([0; 16]);
        head.extend(words(&[0, 0, 500, 500, 0, 8, 2, 0, 0]));
        let count = i32::from(glyphs);
        let mut hhea = words(&[1, 0, 800, -200, 0, 1000, 0, 0, 500, 1, 0, 0, 0, 0, 0, 0, 0]);
        hhea.extend(words(&[count]));
        let maxp = words(&[1, 0, count, 4, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        let hmtx = (0..count).flat_map(|n| words(&[n * 100, 0])).collect();
        let glyf = glyph.repeat(usize::from(glyphs));
        let half = glyph.len() as i32 / 2;
        let loca = (0..=count).flat_map(|n| words(&[n * half])).collect();

        let mut directory = words(&[0, cmaps.len() as i32]);
        let mut tables = Vec::new();
        for (platform, encoding, pairs) in cmaps {
            let offset = (4 + cmaps.len() * 8 + tables.len()) as i32;
            directory.extend(words(&[
                i32::from(*platform),
                i32::from(*encoding),
                0,
                offset,
            ]));
            // Format 6 covers one range of codes, so the gaps lead to glyph 0.
            let first = pairs.iter().map(|(code, _)| *code).min().unwrap_or(0);
            let last = pairs.iter().map(|(code, _)| *code).max().unwrap_or(0);
            let entries = (first..=last).map(|code| {
                let pair = pairs.iter().find(|(other, _)| *other == code);
                i32::from(pair.map_or(0, |(_, glyph)| *glyph))
            });
            let entries: Vec<i32> = entries.collect();
            let len = entries.len() as i32;
            tables.extend(words(&[6, 10 + len * 2, 0, i32::from(first), len]));
            tables.extend(words(&entries));
        }
        directory.extend(tables);

        let parts: [(&[u8; 4], Vec<u8>); 7] = [
            (b"cmap", directory),
            (b"glyf", glyf),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", hmtx),
            (b"loca", loca),
            (b"maxp", maxp),
        ];
        let mut file = words(&[1, 0, 7, 64, 2, 48]);
        let mut offset = 12 + parts.len() * 16;
        for (tag, data) in &parts {
            file.extend(*tag);
            file.extend([0; 4]);
            file.extend((offset as u32).to_be_bytes());
            file.extend((data.len() as u32).to_be_bytes());
            offset += data.len().next_multiple_of(4);
        }
        for (_, data) in parts {
            file.extend(&data);
            file.resize(file.len().next_multiple_of(4), 0);
        }
        file
    }
}

#[cfg(test)]
mod tests {
    use super::super::loader::testing::{loader, object};
    use super::*;

    #[test]
    fn texts_of_any_length() {
        for text in ["", "a", "ffi", "exactly 14 byt", "more than fourteen bytes"] {
            let stored = CharText::from(text);
            assert_eq!(stored.as_ref(), text);
            assert_eq!(stored.clone(), stored);
        }
        assert_eq!(CharText::default().as_str(), "");
    }

    #[test]
    fn unreadable_text_is_the_second_choice() {
        let best = |texts: &[&str]| {
            let texts = texts.iter().map(|text| Some((*text).to_owned()));
            best_text(texts.chain([None])).as_str().to_owned()
        };
        assert_eq!(best(&["\u{f041}", "A"]), "A");
        assert_eq!(best(&["\0", "\u{f041}"]), "\u{f041}");
        assert_eq!(best(&["\u{fffd}", ""]), "");
        assert_eq!(best(&["B", "A"]), "B");
    }

    #[test]
    fn things_that_are_no_fonts() {
        let loader = loader();
        assert!(loader.font(&Object::Null).is_err());
        assert!(loader.font(&object("<< /Subtype /Type0 >>")).is_err());
        // Without any font to draw with, widths and text still work.
        let font = loader.font(&object("<< >>")).expect("a font");
        assert!(font.font().is_none());
        assert_eq!(font.decode(b"A").count(), 1);
    }
}
