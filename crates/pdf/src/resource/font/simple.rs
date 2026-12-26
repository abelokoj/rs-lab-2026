//! Fonts with one-byte codes: Type 1, multiple master, TrueType, and Type 3
//! (ISO 32000-2, 9.6).

use std::collections::HashMap;

use rupdf_core::{Matrix, Point, Rect};
use rupdf_font::encoding::{
    BaseEncoding, Encoding, glyph_name_to_unicode_lenient, unicode_to_glyph_name,
    zapf_dingbats_name_to_unicode,
};
use rupdf_font::{CmapTable, Font, GlyphId, WritingMode, standard_font_name};

use super::super::loader::Scope;
use super::program::{Descriptor, Program};
use super::{
    CharCode, FontKind, PdfFont, Type3Font, base_font, best_text, fit, is_readable, to_unicode,
};
use crate::content::{Operation, OperationParser};
use crate::syntax::{Dict, Object, Stream};

/// The width in em of characters for which nothing states one.
const DEFAULT_WIDTH: f32 = 0.5;

/// The matrix of Type 3 fonts whose own one is unusable: 1000 units per em, as in Type 1 fonts.
const DEFAULT_MATRIX: Matrix = Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0);

/// Loads a Type 1, multiple master, or TrueType font, and returns what it costs to keep.
pub(super) fn load(scope: &Scope<'_>, dict: &Dict) -> (PdfFont, usize) {
    let name = base_font(scope, dict);
    let descriptor = Descriptor::read(scope, dict);
    let standard = standard_font_name(&name);
    let pictures = match standard {
        Some("Symbol") => Some(BaseEncoding::Symbol),
        Some("ZapfDingbats") => Some(BaseEncoding::ZapfDingbats),
        _ => None,
    };
    let is_embedded = descriptor.program.is_some();
    let base = if is_embedded {
        None
    } else {
        Some(pictures.unwrap_or(BaseEncoding::Standard))
    };
    let (encoding, has_encoding) = read_encoding(scope, dict, base);
    let to_unicode = to_unicode(scope, dict);
    let widths = Widths::read(scope, dict);

    let finder = match &descriptor.program {
        Some(program) if program.has_named_glyphs() => Finder::Named {
            font: &program.font,
            built_in: program.built_in_glyphs(),
        },
        Some(Program { font, .. }) => Finder::TrueType {
            font,
            is_symbolic: descriptor.is_symbolic(),
            has_encoding,
        },
        None => Finder::Substitute(descriptor.substitute(scope, &name, 'a', None)),
    };
    let font = finder.font();
    let missing_width = descriptor.missing_width.map(|width| width / 1000.0);
    let codes = (0..=u8::MAX).map(|code| {
        let glyph_name = encoding.name(code);
        let stated = to_unicode
            .as_ref()
            .and_then(|cmap| cmap.unicode(code.into()));
        let found = finder.glyph(code, glyph_name, stated.as_deref());
        let own_text = || {
            [
                encoding.unicode(code),
                found
                    .and_then(|glyph| font?.char_for_glyph(glyph))
                    .map(String::from),
                // Subset fonts without names mostly keep the codes of the original text.
                BaseEncoding::WinAnsi
                    .unicode(code)
                    .filter(|_| is_embedded && (0x20..0x7f).contains(&code)),
            ]
        };
        let text = match stated {
            Some(text) if is_readable(&text) => text.as_str().into(),
            stated => best_text([stated].into_iter().chain(own_text())),
        };
        let is_blank = glyph_name.is_none() && !is_embedded
            || glyph_name == Some(".notdef")
            || text.as_str().trim().is_empty();
        let glyph = found.or((!is_blank && font.is_some()).then_some(GlyphId::NOTDEF));
        let own_width = || {
            let advance = |glyph| font.map(|font| font.advance(glyph, WritingMode::Horizontal));
            glyph.and_then(advance)
        };
        let width = widths
            .get(code)
            .or(missing_width.filter(|_| widths.is_stated()))
            .or_else(own_width)
            .unwrap_or(DEFAULT_WIDTH);
        CharCode {
            code: code.into(),
            len: 1,
            glyph,
            width,
            vertical: None,
            scale_x: match font {
                Some(font) if !is_embedded => fit(font, glyph, width),
                _ => 1.0,
            },
            text,
            is_space: code == b' ',
        }
    });
    let codes: Vec<CharCode> = codes.collect();
    let cost = descriptor.cost() + codes.len() * size_of::<CharCode>();
    let kind = FontKind::Simple {
        font: font.cloned(),
        codes,
    };
    let font = PdfFont {
        name,
        writing_mode: WritingMode::Horizontal,
        kind,
    };
    (font, cost)
}

/// Loads a font whose glyphs are content streams, and returns what it costs to keep.
pub(super) fn load_type3(scope: &Scope<'_>, dict: &Dict) -> (PdfFont, usize) {
    let matrix = scope
        .matrix(dict, "FontMatrix")
        .filter(|matrix| matrix.invert().is_some())
        .unwrap_or_else(|| {
            scope.warn("a Type 3 font has no usable matrix");
            DEFAULT_MATRIX
        });
    let descriptor = Descriptor::read(scope, dict);
    let (encoding, _) = read_encoding(scope, dict, None);
    let to_unicode = to_unicode(scope, dict);
    let widths = Widths::read(scope, dict);
    let streams = scope.get(dict, "CharProcs");
    let mut procedures = HashMap::new();
    let mut codes = Vec::with_capacity(256);
    for code in 0..=u8::MAX {
        let name = encoding.name(code);
        let stream = name.and_then(|name| match scope.get(streams.as_dict()?, name) {
            Object::Stream(stream) => Some(stream),
            _ => None,
        });
        let key = GlyphId(code.into());
        let glyph = stream.as_ref().map(|stream| {
            procedures.insert(key, std::sync::Arc::clone(stream));
            key
        });
        // Widths are in glyph space here, unlike in other fonts; fall back to `d0`/`d1` or
        // `MissingWidth` when `code` lies outside `Widths`.
        let glyph_advance = widths
            .raw(code)
            .map(|wx| Point::new(wx, 0.0))
            .or_else(|| {
                stream
                    .as_deref()
                    .and_then(|proc_stream| type3_stream_width(scope, proc_stream))
            })
            .or_else(|| descriptor.missing_width.map(|wx| Point::new(wx, 0.0)))
            .unwrap_or_default();
        let stated = to_unicode
            .as_ref()
            .and_then(|cmap| cmap.unicode(code.into()));
        let text = match stated {
            Some(text) if is_readable(&text) => text.as_str().into(),
            stated => best_text([
                stated,
                encoding.unicode(code),
                BaseEncoding::WinAnsi
                    .unicode(code)
                    .filter(|_| (0x20..0x7f).contains(&code) && (code == b' ' || stream.is_some())),
            ]),
        };
        codes.push(CharCode {
            code: code.into(),
            len: 1,
            glyph,
            width: matrix.transform_vector(glyph_advance).x,
            vertical: None,
            scale_x: 1.0,
            text,
            is_space: code == b' ',
        });
    }
    let bounds = scope
        .array(dict, "FontBBox")
        .map(|[x0, y0, x1, y1]| Rect::new(x0, y0, x1, y1))
        .map(|bounds| matrix.transform_rect(bounds))
        .filter(|bounds| !bounds.is_empty());
    let cost = descriptor.cost() + codes.len() * size_of::<CharCode>();
    let font = Type3Font {
        matrix,
        resources: scope.get(dict, "Resources").as_dict().cloned(),
        bounds,
        procedures,
    };
    let name = base_font(scope, dict);
    let font = PdfFont {
        name,
        writing_mode: WritingMode::Horizontal,
        kind: FontKind::Type3 { font, codes },
    };
    (font, cost)
}

/// Reads the glyph-space advance declared by `d0` or `d1` at the start of a Type 3 glyph stream.
fn type3_stream_width(scope: &Scope<'_>, stream: &Stream) -> Option<Point> {
    let bytes = scope.stream_bytes(stream);
    for operation in OperationParser::new(&bytes, 8).take(8) {
        match operation {
            Operation::GlyphWidth(advance) | Operation::GlyphShape { advance, .. } => {
                return Some(advance);
            }
            _ => {}
        }
    }
    None
}

/// The `Widths` array, in em (or glyph space for Type 3).
struct Widths {
    first: i64,
    values: Option<Vec<f32>>,
}

impl Widths {
    fn read(scope: &Scope<'_>, dict: &Dict) -> Self {
        Self {
            first: scope.int(dict, "FirstChar").unwrap_or(0),
            values: scope.numbers(dict, "Widths"),
        }
    }

    const fn is_stated(&self) -> bool {
        self.values.is_some()
    }

    fn raw(&self, code: u8) -> Option<f32> {
        let index = i64::from(code).checked_sub(self.first)?;
        self.values
            .as_ref()?
            .get(usize::try_from(index).ok()?)
            .copied()
    }

    fn get(&self, code: u8) -> Option<f32> {
        self.raw(code).map(|width| width / 1000.0)
    }
}

/// Reads the encoding of a font, and whether the font has one of its own.
///
/// `base` is what applies where the font names no base encoding.
fn read_encoding(scope: &Scope<'_>, dict: &Dict, base: Option<BaseEncoding>) -> (Encoding, bool) {
    let named = |object: &Object| {
        let name = object.as_name()?;
        BaseEncoding::from_pdf_name(&name.to_text())
    };
    // The names in pictorial fonts belong to their own encodings only.
    let is_pictorial = matches!(
        base,
        Some(BaseEncoding::Symbol | BaseEncoding::ZapfDingbats)
    );
    let pick = |named: Option<BaseEncoding>| if is_pictorial { base } else { named.or(base) };
    let value = scope.get(dict, "Encoding");
    let Some(details) = value.as_dict() else {
        let named = named(&value);
        return (Encoding::new(pick(named)), named.is_some());
    };
    let named = named(&scope.get(details, "BaseEncoding"));
    let mut encoding = Encoding::new(pick(named));
    let differences = scope.get(details, "Differences");
    let mut code = 0_i64;
    for item in differences.as_array().unwrap_or_default() {
        match scope.resolve(item) {
            Object::Name(name) => {
                if let Ok(code) = u8::try_from(code) {
                    encoding.set_difference(code, &name.to_text());
                }
                code = code.saturating_add(1);
            }
            other => code = other.as_int().unwrap_or(code),
        }
    }
    (encoding, true)
}

/// Finds the glyph for a character code.
enum Finder<'a> {
    /// In fonts whose glyphs have names.
    Named {
        font: &'a Font,
        built_in: Vec<Option<GlyphId>>,
    },
    /// In an embedded TrueType font, by its character maps.
    TrueType {
        font: &'a Font,
        is_symbolic: bool,
        has_encoding: bool,
    },
    /// In a font that is not the real one, so that only the meaning of a character counts.
    Substitute(Option<Font>),
}

impl Finder<'_> {
    fn font(&self) -> Option<&Font> {
        match self {
            Self::Named { font, .. } | Self::TrueType { font, .. } => Some(font),
            Self::Substitute(font) => font.as_ref(),
        }
    }

    fn glyph(&self, code: u8, name: Option<&str>, stated_unicode: Option<&str>) -> Option<GlyphId> {
        if name == Some(".notdef") {
            return None;
        }
        match self {
            Self::Named { font, built_in } => name
                .and_then(|name| {
                    font.glyph_for_name(name)
                        .or_else(|| glyph_by_other_name(font, name))
                        .or_else(|| glyph_by_meaning(font, name))
                })
                .or_else(|| *built_in.get(usize::from(code))?),
            Self::TrueType {
                font,
                is_symbolic,
                has_encoding,
            } => truetype_glyph(
                font,
                code,
                name,
                stated_unicode,
                *is_symbolic,
                *has_encoding,
            ),
            Self::Substitute(font) => {
                let font = font.as_ref()?;
                name.and_then(|name| {
                    glyph_by_meaning(font, name).or_else(|| font.glyph_for_name(name))
                })
                .or_else(|| {
                    stated_unicode
                        .and_then(single_char)
                        .and_then(|c| font.glyph_for_char(c))
                })
            }
        }
    }
}

/// Finds a glyph by the usual name of its character, such as `space` for `uni0020`.
fn glyph_by_other_name(font: &Font, name: &str) -> Option<GlyphId> {
    let character = single_char(&glyph_name_to_unicode_lenient(name)?)?;
    let usual = unicode_to_glyph_name(character).filter(|usual| *usual != name);
    usual
        .and_then(|usual| font.glyph_for_name(usual))
        .or_else(|| font.glyph_for_name(&format!("uni{:04X}", u32::from(character))))
}

fn glyph_by_meaning(font: &Font, name: &str) -> Option<GlyphId> {
    let text = glyph_name_to_unicode_lenient(name);
    let glyph = |text: String| font.glyph_for_char(single_char(&text)?);
    text.and_then(glyph)
        .or_else(|| zapf_dingbats_name_to_unicode(name).and_then(glyph))
}

/// Returns the only character of a text.
fn single_char(text: &str) -> Option<char> {
    let mut characters = text.chars();
    characters.next().filter(|_| characters.next().is_none())
}

/// Applies the rules for TrueType fonts (ISO 32000-2, 9.6.5.4), extended for fonts whose flags,
/// encoding, and character maps do not fit together.
fn truetype_glyph(
    font: &Font,
    code: u8,
    name: Option<&str>,
    stated_unicode: Option<&str>,
    is_symbolic: bool,
    has_encoding: bool,
) -> Option<GlyphId> {
    const UNICODE: [CmapTable; 3] = [
        CmapTable::WindowsUnicodeFull,
        CmapTable::WindowsUnicode,
        CmapTable::Unicode,
    ];
    let non_notdef = |glyph: Option<GlyphId>| glyph.filter(|&g| g != GlyphId::NOTDEF);
    let in_unicode = |character: char| {
        let code_point = u32::from(character);
        UNICODE
            .into_iter()
            .find_map(|table| non_notdef(font.cmap_glyph(table, code_point)))
    };
    let by_stated = || {
        let character = stated_unicode
            .and_then(single_char)
            .filter(|&c| !c.is_control() && c != char::REPLACEMENT_CHARACTER)?;
        in_unicode(character)
    };
    let raw = u32::from(code);
    if is_symbolic && let Some(glyph) = non_notdef(font.cmap_glyph(CmapTable::WindowsSymbol, raw)) {
        return Some(glyph);
    }

    if has_encoding {
        let effective_name =
            name.or_else(|| BaseEncoding::Standard.name(code).filter(|_| !is_symbolic));
        let by_name = effective_name.and_then(|name| {
            let character = glyph_name_to_unicode_lenient(name).and_then(|text| single_char(&text));
            character
                .and_then(in_unicode)
                .or_else(|| non_notdef(font.glyph_for_name(name)))
                .or_else(|| non_notdef(glyph_by_other_name(font, name)))
                .or_else(|| {
                    let mac_code = BaseEncoding::MacOsRoman.code_for_name(name)?;
                    non_notdef(font.cmap_glyph(CmapTable::MacRoman, mac_code.into()))
                })
        });
        if let Some(glyph) = by_name.or_else(by_stated) {
            return Some(glyph);
        }
    } else {
        // Without `/Encoding`, symbolic and subset TrueType fonts (including Arabic/RTL subsets)
        // select glyphs via `(3,0)`/`(1,0)`, `/ToUnicode` Unicode codepoints, or direct subset GIDs
        // before falling back to synthesized `StandardEncoding` Latin names.
        if let Some(glyph) = non_notdef(font.cmap_glyph(CmapTable::WindowsSymbol, raw))
            .or_else(by_stated)
            .or_else(|| non_notdef(font.cmap_glyph(CmapTable::MacRoman, raw)))
            .or_else(|| {
                UNICODE
                    .into_iter()
                    .find_map(|table| non_notdef(font.cmap_glyph(table, raw)))
            })
        {
            return Some(glyph);
        }
        if !is_symbolic
            && stated_unicode.is_none()
            && let Some(std_name) = BaseEncoding::Standard.name(code)
            && let Some(glyph) = glyph_name_to_unicode_lenient(std_name)
                .and_then(|text| single_char(&text))
                .and_then(in_unicode)
                .or_else(|| non_notdef(font.glyph_for_name(std_name)))
        {
            return Some(glyph);
        }
        if raw > 0 && raw < font.glyph_count() {
            return Some(GlyphId(raw));
        }
    }

    let by_code = || {
        [CmapTable::WindowsSymbol, CmapTable::MacRoman]
            .into_iter()
            .chain(UNICODE)
            .find_map(|table| non_notdef(font.cmap_glyph(table, raw)))
    };
    let has_no_map = || {
        let mut tables = [CmapTable::WindowsSymbol, CmapTable::MacRoman]
            .into_iter()
            .chain(UNICODE);
        !tables.any(|table| font.has_cmap(table))
    };
    by_code().or_else(|| (raw < font.glyph_count() && has_no_map()).then_some(GlyphId(raw)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::NoCMaps;

    use super::super::super::loader::testing::{loader, loader_with, object, stream};
    use super::super::super::{Loader, LoaderOptions};
    use super::super::testing::truetype;
    use super::*;
    use crate::syntax::File;

    /// Loads a font with this TrueType program and these further entries.
    fn embedded(program: &[u8], flags: u32, entries: &str) -> Arc<PdfFont> {
        let file = Object::Stream(stream("<< >>", program));
        let (loader, [file]) = loader_with([file]);
        let font = object(&format!(
            "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Test {entries} \
             /FontDescriptor << /Flags {flags} /FontFile2 {file} /MissingWidth 250 >> >>"
        ));
        loader.font(&font).expect("a font")
    }

    fn glyphs(font: &PdfFont, text: &[u8]) -> Vec<Option<u32>> {
        let glyph = |character: CharCode| character.glyph.map(|glyph| glyph.0);
        font.decode(text).map(glyph).collect()
    }

    fn text(font: &PdfFont, codes: &[u8]) -> String {
        font.decode(codes)
            .map(|character| character.text.as_str().to_owned())
            .collect()
    }

    #[test]
    fn unicode_maps_go_by_glyph_names() {
        let program = truetype(4, &[(3, 1, &[(0x41, 1), (0x42, 2), (0x20ac, 3)])]);
        let entries = "/Encoding << /BaseEncoding /WinAnsiEncoding /Differences [1 /B] >> \
                       /FirstChar 65 /Widths [600]";
        let font = embedded(&program, 32, entries);
        assert_eq!(glyphs(&font, b"A\x01\x80"), [Some(1), Some(2), Some(3)]);
        assert_eq!(text(&font, b"A\x01\x80"), "AB\u{20ac}");
        let widths: Vec<f32> = font
            .decode(b"AB")
            .map(|character| character.width)
            .collect();
        assert_eq!(widths, [0.6, 0.25]);
        assert!(font.decode(b" ").all(|character| character.is_space));
        assert!(font.decode(b"A").all(|character| character.scale_x == 1.0));
    }

    #[test]
    fn symbolic_fonts_go_by_code() {
        let program = truetype(3, &[(3, 0, &[(0xf041, 2)])]);
        let font = embedded(&program, 4, "/Encoding /WinAnsiEncoding");
        assert_eq!(glyphs(&font, b"A"), [Some(2)]);
        let program = truetype(3, &[(1, 0, &[(1, 1), (2, 2)])]);
        let font = embedded(&program, 4, "");
        assert_eq!(glyphs(&font, &[1, 2]), [Some(1), Some(2)]);
    }

    #[test]
    fn mac_maps_go_by_name_too() {
        // The right single quote is 0x92 in Windows and 0xD5 on the Mac.
        let program = truetype(2, &[(1, 0, &[(0xd5, 1)])]);
        let font = embedded(&program, 32, "/Encoding /WinAnsiEncoding");
        assert_eq!(glyphs(&font, &[0x92]), [Some(1)]);
    }

    #[test]
    fn to_unicode_comes_first_unless_it_is_useless() {
        let program = truetype(3, &[(3, 1, &[(0x41, 1), (0x42, 2)])]);
        let cmap = b"1 begincodespacerange <00> <ff> endcodespacerange \
                     2 beginbfchar <41> <00660069> <42> <fffd> endbfchar";
        let file = Object::Stream(stream("<< >>", &program));
        let cmap = Object::Stream(stream("<< >>", cmap));
        let (loader, [file, cmap]) = loader_with([file, cmap]);
        let font = object(&format!(
            "<< /Subtype /TrueType /Encoding /WinAnsiEncoding /ToUnicode {cmap} \
             /FontDescriptor << /Flags 32 /FontFile2 {file} >> >>"
        ));
        let font = loader.font(&font).expect("a font");
        assert_eq!(text(&font, b"AB"), "fiB");
    }

    #[test]
    fn substitutes_are_fitted_to_the_declared_widths() {
        let program = truetype(4, &[(3, 1, &[(0x61, 2), (0x62, 3)])]);
        let fonts = FontLibrary::new();
        fonts.add(Font::from_bytes(program.into(), 0).expect("a font"));
        let options = LoaderOptions {
            fonts: Arc::new(fonts),
            cmaps: Arc::new(NoCMaps),
        };
        let loader = Loader::new(File::empty(), options);
        let font =
            object("<< /Subtype /Type1 /BaseFont /Unheard /FirstChar 97 /Widths [400 300] >>");
        let font = loader.font(&font).expect("a font");
        let fitted: Vec<_> = font
            .decode(b"ab")
            .map(|character| (character.glyph, character.scale_x))
            .collect();
        assert_eq!(fitted, [(Some(GlyphId(2)), 2.0), (Some(GlyphId(3)), 1.0)]);
    }

    #[test]
    fn standard_fonts_have_their_own_encodings() {
        let font = object("<< /Subtype /Type1 /BaseFont /Symbol /Encoding /WinAnsiEncoding >>");
        let font = loader().font(&font).expect("a font");
        assert_eq!(text(&font, b"a"), "\u{3b1}");
    }

    #[test]
    fn type3_fonts() {
        let glyph = Object::Stream(stream("<< >>", b"0 0 1 1 re f"));
        let (loader, [glyph]) = loader_with([glyph]);
        let font = object(&format!(
            "<< /Subtype /Type3 /FontMatrix [0.01 0 0 0.01 0 0] /FontBBox [0 0 50 100] \
             /CharProcs << /square {glyph} /A {glyph} >> /Resources << /Font << >> >> \
             /Encoding << /Differences [65 /A 97 /square /absent] >> \
             /FirstChar 97 /Widths [75] >>"
        ));
        let font = loader.font(&font).expect("a font");
        assert!(font.is_type3() && font.font().is_none());
        let characters: Vec<CharCode> = font.decode(b"abA").collect();
        assert!((characters[0].width - 0.75).abs() < 1e-6);
        assert_eq!(characters[1].glyph, None);
        assert_eq!(characters[2].text.as_str(), "A");
        let type3 = font.type3().expect("a Type 3 font");
        assert!(type3.resources.is_some());
        let bounds = type3.bounds.expect("bounds");
        assert!((bounds.x1 - 0.5).abs() < 1e-6 && (bounds.y1 - 1.0).abs() < 1e-6);
        let glyph = characters[0].glyph.expect("a glyph");
        assert!(type3.procedure(glyph).is_some());
        assert!(type3.procedure(GlyphId(98)).is_none());
    }

    #[test]
    fn type3_space_and_d0_d1_widths_follow_iso_word_spacing_rules() {
        let space_proc = Object::Stream(stream("<< >>", b"40 0 d0"));
        let letter_proc = Object::Stream(stream("<< >>", b"60 0 0 0 50 80 d1 0 0 50 80 re f"));
        let (loader, [space_proc, letter_proc]) = loader_with([space_proc, letter_proc]);
        let font = object(&format!(
            "<< /Subtype /Type3 /FontMatrix [0.01 0 0 0.01 0 0] \
             /CharProcs << /sp {space_proc} /A {letter_proc} /nbsp {space_proc} >> \
             /Encoding << /Differences [33 /nbsp 65 /A] >> \
             /FirstChar 65 /Widths [60] >>"
        ));
        let font = loader.font(&font).expect("Type 3 font");
        // Byte 0x20 is outside `/Differences` and `/Widths`, yet resolves to `" "` with `is_space`.
        // Byte 33 (`/nbsp`) maps to U+00A0, gets `d0` width `40 * 0.01 = 0.4`, and `is_space == false`.
        let chars: Vec<CharCode> = font.decode(b" !A").collect();
        assert_eq!(chars[0].text.as_str(), " ");
        assert!(chars[0].is_space);
        assert!((chars[0].width - 0.0).abs() < 1e-6);

        assert!(!chars[1].is_space);
        assert!((chars[1].width - 0.4).abs() < 1e-6);

        assert_eq!(chars[2].text.as_str(), "A");
        assert!(!chars[2].is_space);
        assert!((chars[2].width - 0.6).abs() < 1e-6);
    }

    #[test]
    fn arabic_truetype_without_encoding_uses_to_unicode_and_subset_gid() {
        // Glyph 1 = U+0627 (Arabic Alef), Glyph 2 = U+0644 (Arabic Lam), Glyph 3 = Lam-Alef ligature (no single-char cmap entry).
        let program = truetype(4, &[(3, 1, &[(0x0627, 1), (0x0644, 2)])]);
        let cmap = b"1 begincodespacerange <00> <ff> endcodespacerange \
                     3 beginbfchar <c7> <0627> <e1> <0644> <03> <06440627> endbfchar";
        let file = Object::Stream(stream("<< >>", &program));
        let cmap = Object::Stream(stream("<< >>", cmap));
        let (loader, [file, cmap]) = loader_with([file, cmap]);
        let font = object(&format!(
            "<< /Subtype /TrueType /ToUnicode {cmap} \
             /FontDescriptor << /Flags 32 /FontFile2 {file} >> >>"
        ));
        let font = loader.font(&font).expect("Arabic TrueType font");
        assert_eq!(
            glyphs(&font, &[0xc7, 0xe1, 0x03]),
            [Some(1), Some(2), Some(3)]
        );
        assert_eq!(
            text(&font, &[0xc7, 0xe1, 0x03]),
            "\u{0627}\u{0644}\u{0644}\u{0627}"
        );
    }
}
