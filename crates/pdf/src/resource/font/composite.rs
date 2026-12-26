//! Composite fonts, whose codes of one to four bytes select glyphs by number
//! (ISO 32000-2, 9.7).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use rupdf_core::Point;
use rupdf_core::text::{self, Encoding};
use rupdf_font::cmap::CMap;
use rupdf_font::{Font, FontFormat, GlyphId, WritingMode};

use super::super::ResourceError;
use super::super::loader::{Scope, number};
use super::program::Descriptor;
use super::{
    CharCode, CharText, FontKind, PdfFont, VerticalMetrics, base_font, best_text, fit, is_readable,
    load_cmap, to_unicode,
};
use crate::syntax::{Dict, Object};

/// CIDs have 16 bits.
const MAX_CIDS: usize = 1 << 16;

/// Metrics written while reading the `W` and `W2` arrays. More would only repeat CIDs.
const MAX_METRICS: usize = 1 << 20;

/// Characters remembered for one font, more than real fonts use.
const MAX_REMEMBERED: usize = 1 << 16;

/// The width of characters without one, in thousandths of an em.
const DEFAULT_WIDTH: f32 = 1000.0;

/// The height of the vertical origin and the vertical advance of characters without their own.
const DEFAULT_VERTICAL: [f32; 2] = [880.0, -1000.0];

/// A font with codes of several bytes.
pub(super) struct CompositeFont {
    font: Option<Font>,
    is_embedded: bool,
    is_truetype: bool,
    ordering: String,
    codes: Codes,
    /// Glyph numbers by CID, two bytes each.
    cid_to_glyph: Option<Vec<u8>>,
    to_unicode: Option<Arc<CMap>>,
    collection: Option<Collection>,
    widths: Metrics<1>,
    default_width: f32,
    has_explicit_dw: bool,
    /// Advance, then the origin, for vertical writing.
    vertical: Option<(Metrics<3>, [f32; 2])>,
    /// Finding the text of a character can be slow, so each is only looked up once.
    remembered: RwLock<HashMap<(u32, usize), CharCode>>,
}

impl std::fmt::Debug for CompositeFont {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeFont")
            .field("font", &self.font)
            .field("is_embedded", &self.is_embedded)
            .field("is_vertical", &self.vertical.is_some())
            .finish_non_exhaustive()
    }
}

/// Unicode representation used directly by `Uni*` predefined `CMap` encodings.
#[derive(Clone, Copy)]
enum UnicodeCodes {
    Utf16Be,
    Utf8,
}

/// How strings split into codes, and what the codes select.
enum Codes {
    CMap {
        cmap: Arc<CMap>,
        /// Direct Unicode decoding for `Uni*` `CMap`s (`UTF-16BE` or `UTF-8`).
        unicode: Option<UnicodeCodes>,
        /// Legacy CJK byte encoding behind a predefined `CMap`, used as a secondary text fallback.
        fallback_encoding: Option<(Encoding, u8)>,
        /// Whether this `CMap` is `Identity-H` or `Identity-V`.
        is_identity: bool,
    },
    /// The encoding behind a predefined `CMap` whose file is not available. It gives the character
    /// but not the CID.
    Text {
        encoding: Encoding,
        /// Set in every byte before decoding. JIS codes are EUC codes without their high bits.
        high_bit: u8,
        /// Character collection implied by the missing predefined `CMap` name.
        ordering: Option<&'static str>,
    },
}

/// One code split off a string.
struct Code {
    code: u32,
    len: usize,
    cid: Option<u32>,
    character: Option<char>,
    fallback_char: Option<char>,
}

/// Translates the CIDs of a character collection such as `Adobe-Japan1` to text.
enum Collection {
    /// The codes of this `CMap` are CIDs.
    Direct(Arc<CMap>),
    /// The codes of this `CMap` are UTF-16, and it gives their CIDs.
    Reverse(Arc<CMap>),
}

impl Collection {
    /// Finds a `CMap` for a collection of characters.
    fn load(scope: &Scope<'_>, ordering: &str) -> Option<Self> {
        let encoding = match ordering {
            "Japan1" => "UniJIS-UTF16-H",
            "GB1" => "UniGB-UTF16-H",
            "CNS1" => "UniCNS-UTF16-H",
            "Korea1" => "UniKS-UTF16-H",
            "KR" => "UniAKR-UTF16-H",
            _ => return None,
        };
        let load = |name: &str| load_cmap(scope, &Object::name(name)).ok();
        load(&format!("Adobe-{ordering}-UCS2"))
            .map(Self::Direct)
            .or_else(|| load(encoding).map(Self::Reverse))
    }

    fn text(&self, cid: u32) -> Option<String> {
        match self {
            Self::Direct(cmap) => cmap.unicode(cid),
            Self::Reverse(cmap) => {
                let (code, _) = cmap.code_for_cid(cid)?;
                utf16_char(code).map(String::from)
            }
        }
    }
}

/// Returns the language that a character collection is for, and a character it surely has.
fn typical(ordering: &str) -> (Option<&'static str>, char) {
    match ordering {
        "Japan1" => (Some("ja"), '\u{3042}'),
        "GB1" => (Some("zh-CN"), '\u{7684}'),
        "CNS1" => (Some("zh-TW"), '\u{7684}'),
        "Korea1" | "KR" => (Some("ko"), '\u{ac00}'),
        _ => (None, 'a'),
    }
}

/// Reads a UTF-16 code of one or two units.
fn utf16_char(code: u32) -> Option<char> {
    let units = [(code >> 16) as u16, code as u16];
    let units = if units[0] == 0 { &units[1..] } else { &units };
    char::decode_utf16(units.iter().copied()).next()?.ok()
}

/// Loads a composite font, and returns what it costs to keep.
pub(super) fn load(scope: &Scope<'_>, dict: &Dict) -> Result<(PdfFont, usize), ResourceError> {
    let descendants = scope.get(dict, "DescendantFonts");
    let descendant = match descendants.as_array() {
        Some(fonts) => fonts.first().map(|font| scope.resolve(font)),
        None => Some(descendants),
    };
    // Some files use the descendant itself as the font.
    let inner = match descendant.as_ref().and_then(Object::as_dict) {
        Some(inner) => inner,
        None if dict.contains_key("CIDSystemInfo") => dict,
        None => return Err(ResourceError::Missing("descendant of a composite font")),
    };

    let (codes, mode) = read_codes(scope, dict);
    let ordering = resolve_ordering(scope, inner, dict, &codes);
    let (language, sample) = typical(&ordering);

    let mut name = base_font(scope, inner);
    if name.is_empty() {
        name = base_font(scope, dict);
    }
    let descriptor = Descriptor::read(scope, inner);
    let cost = descriptor.cost();
    let is_embedded = descriptor.program.is_some();
    let is_truetype = descriptor
        .program
        .as_ref()
        .is_some_and(|program| program.font.format() == FontFormat::TrueType);
    let font = match &descriptor.program {
        Some(program) => Some(program.font.clone()),
        None => descriptor.substitute(scope, &name, sample, language),
    };
    let cid_to_glyph = match scope.get(inner, "CIDToGIDMap") {
        Object::Stream(stream) if is_embedded => Some(scope.stream_bytes(&stream)),
        _ => None,
    };
    let vertical = (mode == WritingMode::Vertical).then(|| {
        let default = scope.array(inner, "DW2").unwrap_or(DEFAULT_VERTICAL);
        (Metrics::read(scope, inner, "W2"), default)
    });
    let explicit_dw = scope.number(inner, "DW");
    let composite = CompositeFont {
        font,
        is_embedded,
        is_truetype,
        codes,
        to_unicode: to_unicode(scope, dict),
        collection: Collection::load(scope, &ordering),
        ordering,
        widths: Metrics::read(scope, inner, "W"),
        default_width: explicit_dw.unwrap_or(DEFAULT_WIDTH),
        has_explicit_dw: explicit_dw.is_some(),
        vertical,
        cid_to_glyph,
        remembered: RwLock::default(),
    };
    let cost = cost
        + composite.widths.cost()
        + composite.vertical.as_ref().map_or(0, |(own, _)| own.cost())
        + composite.cid_to_glyph.as_ref().map_or(0, Vec::len)
        // What the remembered characters of a typical font may take.
        + 512 * size_of::<CharCode>();
    let font = PdfFont {
        name,
        writing_mode: mode,
        kind: FontKind::Composite(composite),
    };
    Ok((font, cost))
}

/// Resolves the Adobe character collection `/Ordering` from `CIDSystemInfo` or the active `CMap`.
fn resolve_ordering(scope: &Scope<'_>, inner: &Dict, outer: &Dict, codes: &Codes) -> String {
    let from_info = |dict: &Dict| -> Option<String> {
        let raw = scope.get(dict, "CIDSystemInfo");
        let first_entry = raw
            .as_array()
            .and_then(|arr| arr.first())
            .map(|o| scope.resolve(o));
        let info = raw
            .as_dict()
            .or_else(|| first_entry.as_ref().and_then(Object::as_dict))?;
        match scope.get(info, "Ordering") {
            Object::String(name) => Some(String::from_utf8_lossy(name.as_bytes()).into_owned()),
            Object::Name(name) => Some(name.to_text().into_owned()),
            _ => None,
        }
    };
    let stated = from_info(inner)
        .or_else(|| from_info(outer))
        .unwrap_or_default();
    if !stated.is_empty() && stated != "Identity" {
        return stated;
    }
    codes.system_ordering().unwrap_or(stated)
}

/// Reads the encoding of a composite font.
fn read_codes(scope: &Scope<'_>, dict: &Dict) -> (Codes, WritingMode) {
    let object = dict.get("Encoding").unwrap_or(&Object::Null);
    let resolved = scope.resolve(object);
    let name = resolved.as_name().map(|name| name.to_text().into_owned());
    let name = name.unwrap_or_default();
    let high_bit = if matches!(&*name, "H" | "V") { 0x80 } else { 0 };
    let error = match load_cmap(scope, object) {
        Ok(cmap) => {
            // The stream dictionary may say what the CMap itself leaves out.
            let is_vertical = resolved
                .as_stream()
                .and_then(|stream| scope.int(&stream.dict, "WMode"))
                .map_or(cmap.writing_mode() == WritingMode::Vertical, |mode| {
                    mode == 1
                });
            let cmap_name = if name.is_empty() {
                cmap.name().unwrap_or_default()
            } else {
                name.as_str()
            };
            let unicode = if cmap_name.starts_with("Uni") && is_utf16(cmap_name) {
                Some(UnicodeCodes::Utf16Be)
            } else if cmap_name.starts_with("Uni") && cmap_name.contains("UTF8") {
                Some(UnicodeCodes::Utf8)
            } else {
                None
            };
            let is_identity = matches!(cmap_name, "Identity-H" | "Identity-V")
                || cmap
                    .system_info()
                    .is_some_and(|info| info.ordering == "Identity");
            let fallback_encoding = encoding_of(cmap_name).map(|enc| {
                let hb = if matches!(cmap_name, "H" | "V") {
                    0x80
                } else {
                    0
                };
                (enc, hb)
            });
            let codes = Codes::CMap {
                cmap,
                unicode,
                fallback_encoding,
                is_identity,
            };
            return (codes, mode_for(is_vertical));
        }
        Err(error) => error,
    };
    let mode = mode_for(name == "V" || name.ends_with("-V"));
    if let Some(encoding) = encoding_of(&name) {
        scope.warn(format!(
            "predefined CMap {name} is missing ({error}); falling back to character encoding without CIDs"
        ));
        let codes = Codes::Text {
            encoding,
            high_bit,
            ordering: ordering_of_cmap_name(&name),
        };
        return (codes, mode);
    }
    scope.warn(format!("encoding of a composite font: {error}"));
    let codes = Codes::CMap {
        cmap: Arc::new(CMap::identity(mode)),
        unicode: None,
        fallback_encoding: None,
        is_identity: true,
    };
    (codes, mode)
}

const fn mode_for(is_vertical: bool) -> WritingMode {
    if is_vertical {
        WritingMode::Vertical
    } else {
        WritingMode::Horizontal
    }
}

fn is_utf16(name: &str) -> bool {
    name.contains("UCS2") || name.contains("UTF16")
}

/// Infers the Adobe character collection ordering from a predefined `CMap` name.
fn ordering_of_cmap_name(name: &str) -> Option<&'static str> {
    let family = name
        .strip_suffix("-H")
        .or_else(|| name.strip_suffix("-V"))
        .unwrap_or(name);
    if family.starts_with("UniJIS")
        || matches!(
            family,
            "83pv-RKSJ"
                | "90ms-RKSJ"
                | "90msp-RKSJ"
                | "90pv-RKSJ"
                | "Add-RKSJ"
                | "Ext-RKSJ"
                | "EUC"
                | "H"
                | "V"
                | "78-EUC"
                | "78-H"
                | "78-RKSJ"
                | "78ms-RKSJ"
                | "NWP"
                | "RKSJ"
                | "Roman"
                | "WP-Symbol"
        )
    {
        return Some("Japan1");
    }
    if family.starts_with("UniGB") || family.starts_with("GB") {
        return Some("GB1");
    }
    if family.starts_with("UniCNS")
        || family.starts_with("CNS")
        || matches!(family, "B5pc" | "HKscs-B5" | "ETen-B5" | "ETenms-B5" | "B5")
    {
        return Some("CNS1");
    }
    if family.starts_with("UniAKR") {
        return Some("KR");
    }
    if family.starts_with("UniKS") || family.starts_with("KSC") {
        return Some("Korea1");
    }
    None
}

/// Returns the encoding of the codes of a predefined `CMap` (ISO 32000-2, table 116).
fn encoding_of(name: &str) -> Option<Encoding> {
    if name.starts_with("Uni") {
        return is_utf16(name).then_some(Encoding::Utf16Be);
    }
    let family = name
        .strip_suffix("-H")
        .or_else(|| name.strip_suffix("-V"))
        .unwrap_or(name);
    Some(match family {
        "83pv-RKSJ" | "90ms-RKSJ" | "90msp-RKSJ" | "90pv-RKSJ" | "Add-RKSJ" | "Ext-RKSJ" => {
            Encoding::ShiftJis
        }
        "EUC" | "H" | "V" => Encoding::EucJp,
        "GB-EUC" | "GBpc-EUC" | "GBK-EUC" | "GBKp-EUC" | "GBK2K" => Encoding::Gb18030,
        "B5pc" | "HKscs-B5" | "ETen-B5" | "ETenms-B5" => Encoding::Big5,
        "KSC-EUC" | "KSCms-UHC" | "KSCms-UHC-HW" | "KSCpc-EUC" => Encoding::EucKr,
        _ => return None,
    })
}

/// Returns how many bytes the first character takes in one of the encodings of [`encoding_of`].
fn char_len(bytes: &[u8], encoding: Encoding) -> usize {
    let first = bytes.first().copied().unwrap_or(0);
    let second = bytes.get(1).copied().unwrap_or(0);
    let len = match encoding {
        Encoding::Utf16Be if (0xd8..0xdc).contains(&first) => 4,
        Encoding::Utf16Be => 2,
        Encoding::ShiftJis if matches!(first, 0x81..=0x9f | 0xe0..=0xfc) => 2,
        Encoding::EucJp if first == 0x8f => 3,
        Encoding::EucJp if first == 0x8e || first >= 0xa1 => 2,
        Encoding::Gb18030 if first >= 0x81 && second.is_ascii_digit() => 4,
        Encoding::Gb18030 | Encoding::Big5 | Encoding::EucKr if first >= 0x81 => 2,
        _ => 1,
    };
    len.min(bytes.len())
}

impl Codes {
    const fn is_identity(&self) -> bool {
        matches!(
            self,
            Self::CMap {
                is_identity: true,
                ..
            }
        )
    }

    fn system_ordering(&self) -> Option<String> {
        match self {
            Self::CMap { cmap, .. } => cmap
                .system_info()
                .map(|info| info.ordering.as_str())
                .filter(|ord| !ord.is_empty() && *ord != "Identity")
                .map(str::to_owned)
                .or_else(|| {
                    cmap.name()
                        .and_then(ordering_of_cmap_name)
                        .map(str::to_owned)
                }),
            Self::Text { ordering, .. } => ordering.map(str::to_owned),
        }
    }

    fn next(&self, bytes: &[u8]) -> Code {
        match self {
            Self::CMap {
                cmap,
                unicode,
                fallback_encoding,
                ..
            } => {
                let (code, len) = cmap.next_code(bytes);
                let slice = bytes.get(..len).unwrap_or_default();
                let character = match unicode {
                    Some(UnicodeCodes::Utf16Be) => utf16_char(code),
                    Some(UnicodeCodes::Utf8) => std::str::from_utf8(slice)
                        .ok()
                        .and_then(|s| s.chars().next()),
                    None => None,
                };
                let fallback_char = fallback_encoding.and_then(|(encoding, high_bit)| {
                    let raised: Vec<u8> = slice.iter().map(|byte| byte | high_bit).collect();
                    text::decode(&raised, encoding)
                        .chars()
                        .next()
                        .filter(|c| *c != '\u{fffd}')
                });
                Code {
                    code,
                    len,
                    // Codes without a character select CID 0.
                    cid: Some(cmap.cid_with_len(code, len).unwrap_or(0)),
                    character,
                    fallback_char,
                }
            }
            Self::Text {
                encoding, high_bit, ..
            } => {
                // No code is longer than four bytes.
                let raised: Vec<u8> = bytes.iter().take(4).map(|byte| byte | high_bit).collect();
                let len = char_len(&raised, *encoding);
                let bytes = bytes.get(..len).unwrap_or_default();
                let raised = raised.get(..len).unwrap_or_default();
                let character = text::decode(raised, *encoding)
                    .chars()
                    .next()
                    .filter(|character| *character != '\u{fffd}');
                Code {
                    code: bytes
                        .iter()
                        .fold(0, |code, byte| (code << 8) | u32::from(*byte)),
                    len,
                    cid: None,
                    character,
                    fallback_char: character,
                }
            }
        }
    }
}

impl CompositeFont {
    pub(super) const fn font(&self) -> Option<&Font> {
        self.font.as_ref()
    }

    /// Reads the first character of a string that is not empty.
    pub(super) fn next(&self, bytes: &[u8]) -> CharCode {
        let code = self.codes.next(bytes);
        let key = (code.code, code.len);
        let known = self.remembered.read().expect("lock poisoned");
        if let Some(character) = known.get(&key) {
            return character.clone();
        }
        drop(known);
        let character = self.character(&code);
        let mut known = self.remembered.write().expect("lock poisoned");
        if known.len() < MAX_REMEMBERED {
            known.insert(key, character.clone());
        }
        character
    }

    fn character(&self, code: &Code) -> CharCode {
        let font = self.font.as_ref();
        let stated = self
            .to_unicode
            .as_ref()
            .and_then(|cmap| cmap.unicode(code.code));
        // When an embedded TrueType `CIDFontType2` uses a non-Identity predefined CJK `CMap`
        // (such as `GBK-EUC-H` or `90ms-RKSJ-H`) without a `/CIDToGIDMap` stream, `code.cid` is an
        // Adobe character-collection CID rather than a TrueType GID; look up the resolved Unicode
        // character in the TrueType `cmap` first before falling back to treating `cid` as a GID.
        let prefer_unicode_cmap = self.is_embedded
            && self.is_truetype
            && self.cid_to_glyph.is_none()
            && !self.codes.is_identity();
        let raw_of_font = code
            .cid
            .filter(|_| self.is_embedded)
            .and_then(|cid| self.embedded_glyph(cid));
        let non_notdef_font = raw_of_font.filter(|&g| g != GlyphId::NOTDEF);
        let text: CharText = match stated {
            Some(text) if is_readable(&text) => text.as_str().into(),
            stated => best_text([
                stated,
                code.character.map(String::from),
                code.cid.and_then(|cid| self.collection.as_ref()?.text(cid)),
                code.fallback_char.map(String::from),
                (!prefer_unicode_cmap)
                    .then(|| {
                        non_notdef_font
                            .and_then(|glyph| font?.char_for_glyph(glyph))
                            .map(String::from)
                    })
                    .flatten(),
            ]),
        };
        let is_blank = text.as_str().trim().is_empty();
        let by_meaning = || {
            let character = code
                .character
                .or_else(|| text.as_str().chars().next())
                .or(code.fallback_char)?;
            font?
                .glyph_for_char(character)
                .filter(|&g| g != GlyphId::NOTDEF)
        };
        let glyph = if prefer_unicode_cmap {
            by_meaning()
                .or(non_notdef_font)
                .or(raw_of_font)
                .or((font.is_some() && !is_blank).then_some(GlyphId::NOTDEF))
        } else {
            non_notdef_font
                .or_else(by_meaning)
                .or(raw_of_font)
                .or((font.is_some() && !is_blank).then_some(GlyphId::NOTDEF))
        };
        let width = code
            .cid
            .and_then(|cid| self.widths.get(cid))
            .map(|[width]| width / 1000.0)
            .or_else(|| {
                // Without a CID, the substitute knows best which characters are narrow.
                let glyph = glyph.filter(|_| code.cid.is_none())?;
                Some(font?.advance(glyph, WritingMode::Horizontal))
            })
            .or_else(|| {
                // Unstated half-width Latin and half-width Katakana CIDs in predefined CJK CMaps
                // default to 500 units (0.5 em) when `/DW` was not explicitly overridden.
                (!self.has_explicit_dw && self.is_unstated_halfwidth_cid(code)).then_some(0.5)
            })
            .unwrap_or(self.default_width / 1000.0);
        let vertical = self.vertical.as_ref().map(|(own, [height, advance])| {
            let [advance, x, y] =
                code.cid
                    .and_then(|cid| own.get(cid))
                    .unwrap_or([*advance, width * 500.0, *height]);
            VerticalMetrics {
                advance: advance / 1000.0,
                origin: Point::new(x / 1000.0, y / 1000.0),
            }
        });
        CharCode {
            code: code.code,
            len: code.len,
            glyph,
            width,
            vertical,
            scale_x: match font {
                Some(font) if !self.is_embedded => fit(font, glyph, width),
                _ => 1.0,
            },
            text,
            is_space: code.len == 1 && code.code == 32,
        }
    }

    fn is_unstated_halfwidth_cid(&self, code: &Code) -> bool {
        if !self.codes.is_identity() && code.len == 1 {
            return true;
        }
        if self.ordering == "Japan1"
            && let Some(cid) = code.cid
        {
            return matches!(cid, 231..=389 | 631..=632);
        }
        false
    }

    fn embedded_glyph(&self, cid: u32) -> Option<GlyphId> {
        let font = self.font.as_ref()?;
        if let Some(map) = &self.cid_to_glyph {
            let start = usize::try_from(cid).ok()?.checked_mul(2)?;
            let glyph = map.get(start..)?.first_chunk::<2>()?;
            let glyph = u32::from(u16::from_be_bytes(*glyph));
            return (glyph < font.glyph_count()).then_some(GlyphId(glyph));
        }
        font.glyph_for_cid(u16::try_from(cid).ok()?)
    }
}

/// Numbers for some of the CIDs, as in the `W` and `W2` arrays.
struct Metrics<const N: usize>(Vec<Option<[f32; N]>>);

impl<const N: usize> Metrics<N> {
    /// Reads `cid [n n n]` and `first last n` groups, with `N` numbers for each CID.
    fn read(scope: &Scope<'_>, dict: &Dict, key: &str) -> Self {
        let mut metrics = Self(Vec::new());
        let array = scope.get(dict, key);
        let mut items = array.as_array().unwrap_or_default().iter();
        let mut next = || items.next().map(|item| scope.resolve(item));
        let mut left = MAX_METRICS;
        while let (Some(first), Some(second)) = (next(), next()) {
            let Some(first) = first.as_int().and_then(|cid| usize::try_from(cid).ok()) else {
                scope.warn(format!("the {key} array of a font is damaged"));
                break;
            };
            if let Some(list) = second.as_array() {
                let numbers = scope.numbers_of(list);
                let (groups, _) = numbers.as_chunks::<N>();
                for (offset, group) in groups.iter().enumerate().take(MAX_CIDS) {
                    metrics.set(first.saturating_add(offset), *group);
                }
                left = left.saturating_sub(groups.len());
            } else {
                let last = second.as_int().and_then(|cid| usize::try_from(cid).ok());
                let mut group = [0.0; N];
                for value in &mut group {
                    *value = next().as_ref().and_then(number).unwrap_or(0.0);
                }
                let last = last.unwrap_or(first).min(MAX_CIDS - 1);
                for cid in first..=last {
                    metrics.set(cid, group);
                }
                left = left.saturating_sub(last.saturating_sub(first));
            }
            if left == 0 {
                scope.warn(format!("the {key} array of a font is too long"));
                break;
            }
        }
        metrics
    }

    fn set(&mut self, cid: usize, group: [f32; N]) {
        if cid >= MAX_CIDS {
            return;
        }
        if cid >= self.0.len() {
            self.0.resize(cid + 1, None);
        }
        self.0[cid] = Some(group);
    }

    fn get(&self, cid: u32) -> Option<[f32; N]> {
        *self.0.get(usize::try_from(cid).ok()?)?
    }

    fn cost(&self) -> usize {
        size_of_val(self.0.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::CMapSource;

    use super::super::super::loader::testing::{loader, loader_with, object, stream};
    use super::super::super::{Loader, LoaderOptions};
    use super::super::testing::truetype;
    use super::*;
    use crate::syntax::File;

    fn embedded(encoding: &str, inner: &str, map: &[u8]) -> Arc<PdfFont> {
        let program = truetype(5, &[(3, 1, &[(0x41, 1), (0x42, 2)])]);
        let file = Object::Stream(stream("<< >>", &program));
        let map = Object::Stream(stream("<< >>", map));
        let (loader, [file, map]) = loader_with([file, map]);
        let font = object(&format!(
            "<< /Subtype /Type0 /BaseFont /Outer /Encoding {encoding} /DescendantFonts [<< \
             /Subtype /CIDFontType2 /BaseFont /Test /CIDToGIDMap {map} \
             /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
             /FontDescriptor << /Flags 4 /FontFile2 {file} >> {inner} >>] >>"
        ));
        loader.font(&font).expect("a font")
    }

    #[test]
    fn cids_select_glyphs_and_widths() {
        let font = embedded(
            "/Identity-H",
            "/DW 900 /W [1 [250 300] 3 4 777]",
            &[0, 0, 0, 2, 0, 1],
        );
        assert_eq!(font.name(), "Test");
        assert_eq!(font.writing_mode(), WritingMode::Horizontal);
        let characters: Vec<CharCode> = font.decode(&[0, 1, 0, 2, 0, 3, 0, 9]).collect();
        let glyphs: Vec<_> = characters.iter().map(|c| c.glyph).collect();
        assert_eq!(glyphs[..2], [Some(GlyphId(2)), Some(GlyphId(1))]);
        let widths: Vec<_> = characters.iter().map(|c| c.width).collect();
        assert_eq!(widths, [0.25, 0.3, 0.777, 0.9]);
        assert_eq!(characters[0].text.as_str(), "B");
        assert!(
            characters
                .iter()
                .all(|c| c.len == 2 && c.vertical.is_none())
        );
        // The second time, the character comes from memory.
        assert_eq!(font.decode(&[0, 1]).next().as_ref(), Some(&characters[0]));
    }

    #[test]
    fn vertical_metrics() {
        let font = embedded(
            "/Identity-V",
            "/DW 600 /DW2 [800 -900] /W2 [2 [-500 100 200]]",
            &[0; 20],
        );
        assert_eq!(font.writing_mode(), WritingMode::Vertical);
        let vertical: Vec<_> = font.decode(&[0, 1, 0, 2]).map(|c| c.vertical).collect();
        let metrics = |advance, x, y| {
            Some(VerticalMetrics {
                advance,
                origin: Point::new(x, y),
            })
        };
        assert_eq!(vertical, [metrics(-0.9, 0.3, 0.8), metrics(-0.5, 0.1, 0.2)]);
    }

    #[test]
    fn a_string_that_ends_inside_a_code() {
        let font = embedded("/Identity-H", "", &[]);
        assert_eq!(font.decode(&[0, 1, 0]).count(), 2);
    }

    #[test]
    fn encodings_without_their_cmap_files() {
        let decode = |encoding: &str, bytes: &[u8]| -> Vec<(usize, String)> {
            let font = object(&format!(
                "<< /Subtype /Type0 /Encoding /{encoding} /DescendantFonts [<< >>] >>"
            ));
            let font = loader().font(&font).expect("a font");
            font.decode(bytes)
                .map(|c| (c.len, c.text.as_str().to_owned()))
                .collect()
        };
        let want = [(1, "A".to_owned()), (2, "\u{3042}".to_owned())];
        assert_eq!(decode("90ms-RKSJ-H", b"A\x82\xa0"), want);
        assert_eq!(decode("EUC-H", b"A\xa4\xa2"), want);
        assert_eq!(decode("H", &[0x24, 0x22]), want[1..]);
        let want = [(2, "A".to_owned()), (2, "\u{3042}".to_owned())];
        assert_eq!(decode("UniJIS-UCS2-H", &[0, 0x41, 0x30, 0x42]), want);
        assert_eq!(
            decode("UniJIS-UTF16-H", &[0xd8, 0x40, 0xdc, 0x0b]),
            [(4, "\u{2000b}".to_owned())]
        );
    }

    /// Has one `CMap`, which gives CID 843 to the letter U+3042.
    struct OneCMap;

    impl CMapSource for OneCMap {
        fn cmap(&self, name: &str) -> Option<Cow<'_, [u8]>> {
            let file: &[u8] = b"1 begincodespacerange <0000> <ffff> endcodespacerange \
                                1 begincidchar <3042> 843 endcidchar";
            (name == "UniJIS-UTF16-H").then_some(Cow::Borrowed(file))
        }
    }

    #[test]
    fn collections_give_text_and_glyphs_of_substitutes() {
        let fonts = FontLibrary::new();
        let program = truetype(5, &[(3, 1, &[(0x3042, 4)])]);
        fonts.add(Font::from_bytes(program.into(), 0).expect("a font"));
        let options = LoaderOptions {
            fonts: Arc::new(fonts),
            cmaps: Arc::new(OneCMap),
        };
        let loader = Loader::new(File::empty(), options);
        let font = object(
            "<< /Subtype /Type0 /Encoding /Identity-H /DescendantFonts [<< /BaseFont /Ryumin \
             /CIDSystemInfo << /Ordering (Japan1) >> >>] >>",
        );
        let font = loader.font(&font).expect("a font");
        let character = font.decode(&[0x03, 0x4b]).next().expect("a character");
        assert_eq!(character.text.as_str(), "\u{3042}");
        assert_eq!(character.glyph, Some(GlyphId(4)));
        assert_eq!((character.width, character.scale_x), (1.0, 2.5));
    }

    #[test]
    fn hostile_metrics_are_cut_short() {
        let ranges = "0 65535 1 ".repeat(100);
        let font = embedded("/Identity-H", &format!("/W [{ranges}]"), &[]);
        assert_eq!(font.decode(&[1, 1]).next().map(|c| c.width), Some(0.001));
        let far = embedded("/Identity-H", "/W [9000000000 [1 2] 7 [500]]", &[]);
        assert_eq!(far.decode(&[0, 7]).next().map(|c| c.width), Some(0.5));
    }

    #[test]
    fn missing_predefined_cmap_emits_diagnostic_warning() {
        let loader = loader();
        let font = object(
            "<< /Subtype /Type0 /Encoding /90ms-RKSJ-H /DescendantFonts [<< /BaseFont /Gothic >>] >>",
        );
        let _ = loader.font(&font).expect("loads fallback composite font");
        let warnings = loader.diagnostics().take();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("90ms-RKSJ-H") && w.contains("without CIDs")),
            "expected missing CMap diagnostic warning, got {warnings:?}"
        );

        // Identity-H is built in and must not emit a missing CMap warning.
        let id_font = object(
            "<< /Subtype /Type0 /Encoding /Identity-H /DescendantFonts [<< /BaseFont /Gothic >>] >>",
        );
        let _ = loader.font(&id_font).expect("loads Identity-H font");
        assert!(loader.diagnostics().take().is_empty());
    }

    #[test]
    fn bundled_cjk_cmaps_resolve_gbk_truetype_glyphs_and_90ms_rksj_ucs2_text() {
        use rupdf_font::cmap::BundledCMaps;

        // Subset TrueType font with only 4 glyphs whose `cmap` maps U+4E2D ('中') -> GID 2
        // and U+3042 ('あ') -> GID 3, while Adobe-GB1 / Adobe-Japan1 CIDs are > 800.
        let program = truetype(4, &[(3, 1, &[(0x0041, 1), (0x4e2d, 2), (0x3042, 3)])]);
        let font_stream = Object::Stream(stream("<< >>", &program));
        let mut base = File::empty();
        let font_id = crate::syntax::ObjRef::new(10, 0);
        base.change(font_id, Some(font_stream));
        let loader = Loader::new(
            base,
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(BundledCMaps),
            },
        );

        // 1. `GBK-EUC-H` with `/CIDSystemInfo /Ordering (Identity)` and no `/ToUnicode` or
        // `/CIDToGIDMap` stream (`xiaobiaosong` pattern): GBK `0xD6D0` -> Adobe-GB1 CID ->
        // `Adobe-GB1-UCS2` U+4E2D -> TrueType `cmap` GID 2.
        let gbk_font = object(
            "<< /Subtype /Type0 /BaseFont /FZXiaoBiaoSong /Encoding /GBK-EUC-H \
             /DescendantFonts [<< /Subtype /CIDFontType2 /BaseFont /FZXiaoBiaoSong \
             /CIDToGIDMap /Identity \
             /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
             /FontDescriptor << /Flags 4 /FontFile2 10 0 R >> >>] >>",
        );
        let gbk_loaded = loader.font(&gbk_font).expect("GBK-EUC-H font");
        let gbk_chars: Vec<CharCode> = gbk_loaded.decode(b"A\xd6\xd0").collect();
        assert_eq!(gbk_chars.len(), 2);
        assert_eq!(gbk_chars[0].text.as_str(), "A");
        assert_eq!(gbk_chars[0].glyph, Some(GlyphId(1)));
        assert!((gbk_chars[0].width - 0.5).abs() < 1e-6);
        assert_eq!(gbk_chars[1].text.as_str(), "\u{4e2d}");
        assert_eq!(gbk_chars[1].glyph, Some(GlyphId(2)));
        assert!((gbk_chars[1].width - 1.0).abs() < 1e-6);

        // 2. `90ms-RKSJ-H` without `/ToUnicode`: Shift-JIS `0x41` ('A', half-width) + `0x82A0` ('あ', full-width)
        // resolves exact Unicode via `Adobe-Japan1-UCS2` and selects TrueType GIDs 1 and 3.
        let sjis_font = object(
            "<< /Subtype /Type0 /BaseFont /MSGothic /Encoding /90ms-RKSJ-H \
             /DescendantFonts [<< /Subtype /CIDFontType2 /BaseFont /MSGothic \
             /FontDescriptor << /Flags 4 /FontFile2 10 0 R >> >>] >>",
        );
        let sjis_loaded = loader.font(&sjis_font).expect("90ms-RKSJ-H font");
        let sjis_chars: Vec<CharCode> = sjis_loaded.decode(b"A\x82\xa0").collect();
        assert_eq!(sjis_chars.len(), 2);
        assert_eq!(sjis_chars[0].text.as_str(), "A");
        assert_eq!(sjis_chars[0].glyph, Some(GlyphId(1)));
        assert!((sjis_chars[0].width - 0.5).abs() < 1e-6);
        assert_eq!(sjis_chars[1].text.as_str(), "\u{3042}");
        assert_eq!(sjis_chars[1].glyph, Some(GlyphId(3)));
        assert!((sjis_chars[1].width - 1.0).abs() < 1e-6);
    }
}
