//! Simple font encodings and glyph names.
//!
//! A simple PDF font maps each one-byte code to a glyph name, and the name to a glyph and to
//! Unicode text. [`BaseEncoding`] holds the predefined code tables, [`Encoding`] adds the
//! `/Differences` of one font, and the free functions translate names by the rules of the
//! [Adobe Glyph List Specification](https://github.com/adobe-type-tools/agl-specification).

mod tables;

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;
use std::{iter, str};

/// Adobe's own file, unchanged, with its license notice at the top.
const GLYPH_LIST: &str = include_str!("encoding/glyphlist.txt");
/// Adobe's own file, unchanged, with its license notice at the top.
const ZAPF_DINGBATS_LIST: &str = include_str!("encoding/zapfdingbats.txt");

type Table = [Option<&'static str>; 256];

/// A predefined table from one-byte codes to glyph names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BaseEncoding {
    /// Adobe `StandardEncoding`.
    Standard,
    /// `MacRomanEncoding` exactly as the PDF standard lists it.
    MacRoman,
    /// Mac OS Roman with the mathematical glyphs and euro that `TrueType` (1, 0) tables use.
    MacOsRoman,
    /// `MacExpertEncoding`: small capitals, old-style figures, and fractions.
    MacExpert,
    /// `WinAnsiEncoding`; unused codes show a bullet, as the PDF standard requires.
    WinAnsi,
    /// `PDFDocEncoding`, used for text outside content streams.
    PdfDoc,
    /// The built-in encoding of the Symbol font.
    Symbol,
    /// The built-in encoding of the `ZapfDingbats` font.
    ZapfDingbats,
    /// Windows code page 1250, Central European.
    Windows1250,
    /// Windows code page 1251, Cyrillic.
    Windows1251,
    /// Windows code page 1252, Western European, with unused codes left empty.
    Windows1252,
    /// ISO 8859-1, Western European.
    Iso8859_1,
    /// ISO 8859-7, Greek.
    Iso8859_7,
    /// KOI8-U, Ukrainian and Russian.
    Koi8U,
    /// DOS code page 437, including the pictures shown for control codes.
    Dos437,
}

static TABLES: LazyLock<HashMap<BaseEncoding, Box<Table>>> = LazyLock::new(|| {
    BaseEncoding::ALL
        .into_iter()
        .map(|encoding| (encoding, parse_table(encoding.source())))
        .collect()
});

impl BaseEncoding {
    /// Every predefined encoding.
    pub const ALL: [Self; 15] = [
        Self::Standard,
        Self::MacRoman,
        Self::MacOsRoman,
        Self::MacExpert,
        Self::WinAnsi,
        Self::PdfDoc,
        Self::Symbol,
        Self::ZapfDingbats,
        Self::Windows1250,
        Self::Windows1251,
        Self::Windows1252,
        Self::Iso8859_1,
        Self::Iso8859_7,
        Self::Koi8U,
        Self::Dos437,
    ];

    const fn source(self) -> &'static str {
        match self {
            Self::Standard => tables::STANDARD,
            Self::MacRoman => tables::MAC_ROMAN,
            Self::MacOsRoman => tables::MAC_OS_ROMAN,
            Self::MacExpert => tables::MAC_EXPERT,
            Self::WinAnsi => tables::WIN_ANSI,
            Self::PdfDoc => tables::PDF_DOC,
            Self::Symbol => tables::SYMBOL,
            Self::ZapfDingbats => tables::ZAPF_DINGBATS,
            Self::Windows1250 => tables::WINDOWS_1250,
            Self::Windows1251 => tables::WINDOWS_1251,
            Self::Windows1252 => tables::WINDOWS_1252,
            Self::Iso8859_1 => tables::ISO_8859_1,
            Self::Iso8859_7 => tables::ISO_8859_7,
            Self::Koi8U => tables::KOI8_U,
            Self::Dos437 => tables::DOS_437,
        }
    }

    /// Finds the encoding that a PDF name such as `WinAnsiEncoding` stands for.
    #[must_use]
    pub fn from_pdf_name(name: &str) -> Option<Self> {
        match name {
            "StandardEncoding" => Some(Self::Standard),
            "MacRomanEncoding" => Some(Self::MacRoman),
            "MacExpertEncoding" => Some(Self::MacExpert),
            "WinAnsiEncoding" => Some(Self::WinAnsi),
            "PDFDocEncoding" => Some(Self::PdfDoc),
            _ => None,
        }
    }

    /// Returns the glyph name for `code`, or `None` if the encoding leaves it empty.
    #[must_use]
    pub fn name(self, code: u8) -> Option<&'static str> {
        TABLES.get(&self).and_then(|table| table[usize::from(code)])
    }

    /// Returns the code that shows the glyph called `name`.
    #[must_use]
    pub fn code_for_name(self, name: &str) -> Option<u8> {
        // The unused codes also show a bullet, but this is the real one.
        if self == Self::WinAnsi && name == "bullet" {
            return Some(0x95);
        }
        (0..=u8::MAX).find(|&code| self.name(code) == Some(name))
    }

    /// Returns the Unicode text for `code`.
    #[must_use]
    pub fn unicode(self, code: u8) -> Option<String> {
        self.name_to_unicode(self.name(code)?)
    }

    fn name_to_unicode(self, name: &str) -> Option<String> {
        if self == Self::ZapfDingbats
            && let Some(text) = zapf_dingbats_name_to_unicode(name)
        {
            return Some(text);
        }
        glyph_name_to_unicode_lenient(name)
    }
}

/// The encoding of one simple font: a base table plus the font's own `/Differences`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Encoding {
    base: Option<BaseEncoding>,
    differences: BTreeMap<u8, Box<str>>,
}

impl Encoding {
    /// Creates an encoding. Use `None` when the base is the encoding built into the font program.
    #[must_use]
    pub const fn new(base: Option<BaseEncoding>) -> Self {
        Self {
            base,
            differences: BTreeMap::new(),
        }
    }

    /// Returns the base table, or `None` if codes fall back to the font program.
    #[must_use]
    pub const fn base(&self) -> Option<BaseEncoding> {
        self.base
    }

    /// Makes `code` show the glyph called `name`, replacing what it showed before.
    pub fn set_difference(&mut self, code: u8, name: &str) {
        self.differences.insert(code, name.into());
    }

    /// Returns the replaced codes and their glyph names, in code order.
    pub fn differences(&self) -> impl Iterator<Item = (u8, &str)> {
        self.differences.iter().map(|(code, name)| (*code, &**name))
    }

    /// Returns the glyph name for `code`, or `None` if only the font program can tell.
    #[must_use]
    pub fn name(&self, code: u8) -> Option<&str> {
        match self.differences.get(&code) {
            Some(name) => Some(name),
            None => self.base?.name(code),
        }
    }

    /// Returns the code that shows the glyph called `name`.
    #[must_use]
    pub fn code_for_name(&self, name: &str) -> Option<u8> {
        self.differences()
            .find(|(_, difference)| *difference == name)
            .map(|(code, _)| code)
            .or_else(|| {
                let code = self.base?.code_for_name(name)?;
                (!self.differences.contains_key(&code)).then_some(code)
            })
    }

    /// Returns the Unicode text for `code`, reading glyph names leniently.
    #[must_use]
    pub fn unicode(&self, code: u8) -> Option<String> {
        let name = self.name(code)?;
        match self.base {
            Some(base) => base.name_to_unicode(name),
            None => glyph_name_to_unicode_lenient(name),
        }
    }

    /// Returns the code that shows `character`, for writing text in this encoding.
    #[must_use]
    pub fn code_for_char(&self, character: char) -> Option<u8> {
        if let Some(code) = unicode_to_glyph_name(character).and_then(|n| self.code_for_name(n)) {
            return Some(code);
        }
        let mut buffer = [0; 4];
        let wanted: &str = character.encode_utf8(&mut buffer);
        (0..=u8::MAX).find(|&code| self.unicode(code).as_deref() == Some(wanted))
    }
}

fn parse_table(source: &'static str) -> Box<Table> {
    let mut table: Box<Table> = Box::new([None; 256]);
    for line in source.lines() {
        let mut words = line.split_ascii_whitespace();
        let Some(first) = words.next().and_then(|word| word.parse::<usize>().ok()) else {
            continue;
        };
        for (slot, name) in table.iter_mut().skip(first).zip(words) {
            *slot = Some(name);
        }
    }
    table
}

/// Reads the `name;code code ...` lines of Adobe's list files.
fn parse_list(source: &'static str) -> impl Iterator<Item = (&'static str, String)> {
    source.lines().filter_map(|line| {
        if line.starts_with('#') {
            return None;
        }
        let (name, codes) = line.split_once(';')?;
        let text = codes
            .split_ascii_whitespace()
            .map(|code| u32::from_str_radix(code, 16).ok().and_then(char::from_u32))
            .collect::<Option<String>>()?;
        Some((name, text))
    })
}

static NAME_TO_TEXT: LazyLock<HashMap<&'static str, String>> =
    LazyLock::new(|| parse_list(GLYPH_LIST).collect());

static DINGBAT_TO_TEXT: LazyLock<HashMap<&'static str, String>> =
    LazyLock::new(|| parse_list(ZAPF_DINGBATS_LIST).collect());

static CHAR_TO_DINGBAT: LazyLock<HashMap<char, &'static str>> = LazyLock::new(|| {
    let mut names = HashMap::new();
    for (name, text) in parse_list(ZAPF_DINGBATS_LIST) {
        let mut chars = text.chars();
        if let (Some(character), None) = (chars.next(), chars.next()) {
            names.entry(character).or_insert(name);
        }
    }
    names
});

/// Returns the `ZapfDingbats` glyph name of `character`, such as `a19` for `\u{2713}`.
pub(crate) fn zapf_dingbats_char_to_name(character: char) -> Option<&'static str> {
    CHAR_TO_DINGBAT.get(&character).copied()
}

/// Several names can share a character. Names used by the encodings win, since fonts use those.
static CHAR_TO_NAME: LazyLock<HashMap<char, &'static str>> = LazyLock::new(|| {
    let encoded = [
        BaseEncoding::Standard,
        BaseEncoding::WinAnsi,
        BaseEncoding::PdfDoc,
        BaseEncoding::MacOsRoman,
        BaseEncoding::Windows1250,
        BaseEncoding::Windows1251,
        BaseEncoding::Iso8859_7,
        BaseEncoding::Koi8U,
        BaseEncoding::Dos437,
        BaseEncoding::Symbol,
    ]
    .into_iter()
    .flat_map(|encoding| (0..=u8::MAX).filter_map(move |code| encoding.name(code)))
    .filter_map(|name| Some((name, NAME_TO_TEXT.get(name)?.clone())));

    let mut names = HashMap::new();
    let lists = parse_list(GLYPH_LIST).chain(parse_list(ZAPF_DINGBATS_LIST));
    for (name, text) in encoded.chain(lists) {
        let mut chars = text.chars();
        if let (Some(character), None) = (chars.next(), chars.next()) {
            names.entry(character).or_insert(name);
        }
    }
    names
});

/// Translates a glyph name to text by the exact rules of the Adobe Glyph List Specification.
///
/// Anything after the first period is ignored, underscores join the parts of a ligature, and
/// `uniXXXX` and `uXXXXXX` need uppercase digits. Parts without a meaning are left out; if
/// nothing remains the result is `None`. Names of the `ZapfDingbats` font such as `a65` are not
/// recognized, because other fonts use them for something else; see
/// [`zapf_dingbats_name_to_unicode`].
#[must_use]
pub fn glyph_name_to_unicode(name: &str) -> Option<String> {
    translate_name(name, strict_component)
}

/// Translates a glyph name to text, also accepting what real fonts get wrong.
///
/// Beyond [`glyph_name_to_unicode`] this reads lowercase hexadecimal digits, `U+XXXX`, and
/// surrogate pairs. It also replaces the private-use characters of the glyph list with ordinary
/// ones, so `Asmall` becomes `A` and text stays searchable.
#[must_use]
pub fn glyph_name_to_unicode_lenient(name: &str) -> Option<String> {
    translate_name(name, |part| {
        let strict = strict_component(part);
        match strict
            .as_deref()
            .map(|text| text.chars().any(is_private_use))
        {
            Some(false) => strict,
            Some(true) => public_equivalent(part).or(strict),
            None => lenient_hex(part),
        }
    })
}

/// Translates a glyph name of the `ZapfDingbats` font, such as `a100`, to text.
#[must_use]
pub fn zapf_dingbats_name_to_unicode(name: &str) -> Option<String> {
    DINGBAT_TO_TEXT.get(name).cloned()
}

/// Returns the usual glyph name of `character`.
///
/// Characters outside the Adobe Glyph List have no usual name; fonts call them `uniXXXX`.
#[must_use]
pub fn unicode_to_glyph_name(character: char) -> Option<&'static str> {
    CHAR_TO_NAME.get(&character).copied()
}

fn translate_name(name: &str, component: impl Fn(&str) -> Option<String>) -> Option<String> {
    let stem = name.split('.').next().unwrap_or_default();
    let text: String = stem.split('_').filter_map(component).collect();
    (!text.is_empty()).then_some(text)
}

fn strict_component(part: &str) -> Option<String> {
    if let Some(text) = NAME_TO_TEXT.get(part) {
        return Some(text.clone());
    }
    let is_hex = |digits: &str| {
        digits
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
    };
    if let Some(digits) = part.strip_prefix("uni")
        && !digits.is_empty()
        && digits.len() % 4 == 0
        && is_hex(digits)
    {
        // `from_u32` refuses surrogates, as the specification requires.
        return utf16_units(digits)
            .map(|unit| char::from_u32(unit?.into()))
            .collect();
    }
    let digits = part.strip_prefix('u')?;
    if (4..=6).contains(&digits.len()) && is_hex(digits) {
        let value = u32::from_str_radix(digits, 16).ok()?;
        return char::from_u32(value).map(String::from);
    }
    None
}

/// Splits hexadecimal digits into groups of four. The caller checks that they are ASCII.
fn utf16_units(digits: &str) -> impl Iterator<Item = Option<u16>> {
    digits.as_bytes().chunks(4).map(|group| {
        let group = str::from_utf8(group).ok()?;
        u16::from_str_radix(group, 16).ok()
    })
}

fn lenient_hex(part: &str) -> Option<String> {
    let has_prefix = |prefix: &str| {
        part.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    let digits = ["uni", "u+", "u"]
        .into_iter()
        .find(|prefix| has_prefix(prefix))
        .and_then(|prefix| part.get(prefix.len()..))?;
    if digits.len() < 4 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if digits.len() % 4 == 0 {
        let units: Vec<u16> = utf16_units(digits).collect::<Option<_>>()?;
        return String::from_utf16(&units).ok();
    }
    if digits.len() > 6 {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    char::from_u32(value).map(String::from)
}

fn is_private_use(character: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&character)
}

/// Finds an ordinary character for a name that the glyph list sends to the private use area.
fn public_equivalent(part: &str) -> Option<String> {
    /// Characters that Unicode added after the glyph list was made.
    const NEWER: [(&str, &str); 27] = [
        ("arrowhorizex", "\u{23AF}"),
        ("arrowvertex", "\u{23D0}"),
        ("braceex", "\u{23AA}"),
        ("braceleftbt", "\u{23A9}"),
        ("braceleftmid", "\u{23A8}"),
        ("bracelefttp", "\u{23A7}"),
        ("bracerightbt", "\u{23AD}"),
        ("bracerightmid", "\u{23AC}"),
        ("bracerighttp", "\u{23AB}"),
        ("bracketleftbt", "\u{23A3}"),
        ("bracketleftex", "\u{23A2}"),
        ("bracketlefttp", "\u{23A1}"),
        ("bracketrightbt", "\u{23A6}"),
        ("bracketrightex", "\u{23A5}"),
        ("bracketrighttp", "\u{23A4}"),
        ("commaaccent", "\u{326}"),
        ("dotlessj", "\u{237}"),
        ("integralex", "\u{23AE}"),
        ("parenleftbt", "\u{239D}"),
        ("parenleftex", "\u{239C}"),
        ("parenlefttp", "\u{239B}"),
        ("parenrightbt", "\u{23A0}"),
        ("parenrightex", "\u{239F}"),
        ("parenrighttp", "\u{239E}"),
        ("radicalex", "\u{203E}"),
        ("rupiah", "Rp"),
        ("threequartersemdash", "\u{2014}"),
    ];
    const STYLES: [&str; 7] = [
        "small", "oldstyle", "superior", "inferior", "serif", "sans", "fitted",
    ];
    if let Ok(index) = NEWER.binary_search_by_key(&part, |(name, _)| *name) {
        return NEWER.get(index).map(|(_, text)| (*text).to_owned());
    }
    let stem = STYLES.into_iter().find_map(|s| part.strip_suffix(s))?;
    // `Acutesmall` is a small `acute`: accents by themselves are listed in lowercase.
    iter::once(stem.to_owned())
        .chain(iter::once(stem.to_ascii_lowercase()))
        .find_map(|stem| {
            let text = NAME_TO_TEXT.get(stem.as_str())?;
            (!text.chars().any(is_private_use)).then(|| text.clone())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_have_the_number_of_codes_in_the_standard() {
        let count = |encoding: BaseEncoding| {
            (0..=u8::MAX)
                .filter(|&code| encoding.name(code).is_some())
                .count()
        };
        assert_eq!(count(BaseEncoding::Standard), 149);
        assert_eq!(count(BaseEncoding::MacRoman), 208);
        assert_eq!(count(BaseEncoding::MacExpert), 165);
        assert_eq!(count(BaseEncoding::WinAnsi), 224);
        assert_eq!(count(BaseEncoding::PdfDoc), 229);
        assert_eq!(count(BaseEncoding::Symbol), 189);
        assert_eq!(count(BaseEncoding::ZapfDingbats), 202);
    }

    #[test]
    fn every_name_in_every_table_has_a_meaning() {
        for encoding in BaseEncoding::ALL {
            for code in 0..=u8::MAX {
                if let Some(name) = encoding.name(code) {
                    assert!(
                        encoding.unicode(code).is_some(),
                        "{encoding:?} {code}: {name}"
                    );
                }
            }
        }
    }

    #[test]
    fn spot_checks_against_annex_d() {
        let cases = [
            (BaseEncoding::Standard, 0o047, Some("quoteright")),
            (BaseEncoding::Standard, 0o341, Some("AE")),
            (BaseEncoding::Standard, 0o200, None),
            (BaseEncoding::MacRoman, 0o312, Some("space")),
            (BaseEncoding::MacRoman, 0o333, Some("currency")),
            (BaseEncoding::MacRoman, 0o255, None),
            (BaseEncoding::MacOsRoman, 0o333, Some("Euro")),
            (BaseEncoding::MacOsRoman, 0o255, Some("notequal")),
            (BaseEncoding::MacExpert, 0o276, Some("AEsmall")),
            (BaseEncoding::MacExpert, 0o057, Some("fraction")),
            (BaseEncoding::WinAnsi, 0o200, Some("Euro")),
            (BaseEncoding::WinAnsi, 0o240, Some("space")),
            (BaseEncoding::WinAnsi, 0o255, Some("hyphen")),
            (BaseEncoding::WinAnsi, 0o201, Some("bullet")),
            (BaseEncoding::PdfDoc, 0o030, Some("breve")),
            (BaseEncoding::PdfDoc, 0o240, Some("Euro")),
            (BaseEncoding::PdfDoc, 0o255, None),
            (BaseEncoding::Symbol, 0o141, Some("alpha")),
            (BaseEncoding::Symbol, 0o360, None),
            (BaseEncoding::ZapfDingbats, 0o041, Some("a1")),
            (BaseEncoding::ZapfDingbats, 0o376, Some("a191")),
            (BaseEncoding::Windows1251, 0xC0, Some("afii10017")),
            (BaseEncoding::Iso8859_7, 0xE1, Some("alpha")),
            (BaseEncoding::Koi8U, 0xC1, Some("afii10065")),
            (BaseEncoding::Dos437, 0x01, Some("smileface")),
        ];
        for (encoding, code, name) in cases {
            assert_eq!(encoding.name(code), name, "{encoding:?} {code:#o}");
        }
    }

    #[test]
    fn differences_override_the_base() {
        let mut encoding = Encoding::new(Some(BaseEncoding::WinAnsi));
        encoding.set_difference(65, "B.alt");
        assert_eq!(encoding.name(65), Some("B.alt"));
        assert_eq!(encoding.name(66), Some("B"));
        assert_eq!(encoding.unicode(65).as_deref(), Some("B"));
        assert_eq!(encoding.code_for_name("A"), None);
        assert_eq!(encoding.code_for_char('B'), Some(66));
        assert_eq!(encoding.code_for_char('\u{2022}'), Some(0x95));
        assert_eq!(Encoding::default().name(65), None);
    }

    #[test]
    fn strict_names_follow_the_specification() {
        let cases = [
            ("A", Some("A")),
            ("Lcommaaccent", Some("\u{13B}")),
            ("uni20AC0308", Some("\u{20AC}\u{308}")),
            ("u1040C", Some("\u{1040C}")),
            ("uniD801DC0C", None),
            ("uni20ac", None),
            ("uni", None),
            ("uni004", None),
            ("u0000041", None),
            (
                "Lcommaaccent_uni20AC0308_u1040C.alternate",
                Some("\u{13B}\u{20AC}\u{308}\u{1040C}"),
            ),
            ("f_f_i.alt", Some("ffi")),
            ("Asmall", Some("\u{F761}")),
            ("a65", None),
            ("foo", None),
            (".notdef", None),
            ("", None),
            ("uni\u{20AC}\u{20AC}", None),
        ];
        for (name, text) in cases {
            assert_eq!(glyph_name_to_unicode(name).as_deref(), text, "{name}");
        }
    }

    #[test]
    fn lenient_names_repair_common_mistakes() {
        let cases = [
            ("uni20ac", Some("\u{20AC}")),
            ("U+20AC", Some("\u{20AC}")),
            ("uniD801DC0C", Some("\u{1040C}")),
            ("u1f600", Some("\u{1F600}")),
            ("Asmall", Some("A")),
            ("Acutesmall", Some("\u{B4}")),
            ("oneoldstyle", Some("1")),
            ("copyrightserif", Some("\u{A9}")),
            ("dotlessj", Some("\u{237}")),
            ("threequartersemdash", Some("\u{2014}")),
            ("a\u{E9}\u{E9}", None),
            ("uniD801", None),
            ("foo", None),
        ];
        for (name, text) in cases {
            assert_eq!(
                glyph_name_to_unicode_lenient(name).as_deref(),
                text,
                "{name}"
            );
        }
    }

    #[test]
    fn characters_have_the_names_fonts_use() {
        let cases = [
            ('A', "A"),
            (' ', "space"),
            ('\u{2019}', "quoteright"),
            ('\u{2206}', "Delta"),
            ('\u{410}', "afii10017"),
            ('\u{275E}', "a100"),
        ];
        for (character, name) in cases {
            assert_eq!(unicode_to_glyph_name(character), Some(name));
        }
        assert_eq!(unicode_to_glyph_name('\u{1F600}'), None);
    }
}
