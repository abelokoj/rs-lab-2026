//! `TrueType` and CFF subsetting, and the font files that PDF embeds.
//!
//! A subset keeps the outlines of the glyphs a document uses and empties the others, so that
//! glyph IDs stay the same and no text has to be rewritten. [`font_file`] goes one step further
//! and turns any supported font into the stream that a PDF font descriptor needs.

mod cff;
mod sfnt;
mod truetype;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::FontError;
use crate::type1::EmbeddedType1;
use sfnt::{Sfnt, Table};

/// Which character map a `TrueType` or OpenType subset gets.
///
/// Glyphs that a new map names are kept in the subset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CmapPolicy {
    /// None. Composite PDF fonts select glyphs by ID and need no map.
    #[default]
    Drop,
    /// The map of the original font, unchanged.
    Keep,
    /// A new Unicode map from these characters to glyph IDs.
    Unicode(BTreeMap<char, u32>),
    /// A new symbol map from these one-byte codes to glyph IDs, for simple PDF fonts.
    Symbol(BTreeMap<u8, u32>),
}

impl CmapPolicy {
    fn add_glyphs(&self, glyphs: &BTreeSet<u32>) -> BTreeSet<u32> {
        let mut glyphs = glyphs.clone();
        match self {
            Self::Drop | Self::Keep => {}
            Self::Unicode(map) => glyphs.extend(map.values()),
            Self::Symbol(map) => glyphs.extend(map.values()),
        }
        glyphs
    }
}

/// How a CFF subset identifies its glyphs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CffKeying {
    /// By name or by CID, whichever the original font uses.
    #[default]
    Preserve,
    /// By CIDs that equal the glyph IDs, as composite PDF fonts with an `Identity` encoding need.
    Identity,
}

/// What surrounds the outlines of an embedded CFF font.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CffContainer {
    /// Nothing. This is the smallest form, and every PDF version since 1.3 reads it.
    #[default]
    Bare,
    /// An OpenType font, which needs PDF 1.6. The original must be an OpenType font too.
    OpenType,
}

/// Choices for [`font_file`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EmbedOptions {
    /// The character map. It does not apply to bare CFF and Type 1 fonts.
    pub cmap: CmapPolicy,
    /// How CFF glyphs are identified.
    pub keying: CffKeying,
    /// What surrounds CFF outlines.
    pub container: CffContainer,
}

/// The format of an embedded font file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FontFileKind {
    /// A Type 1 font program.
    Type1,
    /// A `TrueType` font.
    TrueType,
    /// A bare CFF font with glyph names, for simple fonts.
    Type1C,
    /// A bare CFF font with CIDs, for composite fonts.
    CidFontType0C,
    /// An OpenType font with CFF outlines.
    OpenType,
}

impl FontFileKind {
    /// Returns the key of the font descriptor that refers to the stream.
    #[must_use]
    pub const fn descriptor_key(self) -> &'static str {
        match self {
            Self::Type1 => "FontFile",
            Self::TrueType => "FontFile2",
            Self::Type1C | Self::CidFontType0C | Self::OpenType => "FontFile3",
        }
    }

    /// Returns the `/Subtype` of the stream, which only `FontFile3` streams have.
    #[must_use]
    pub const fn stream_subtype(self) -> Option<&'static str> {
        match self {
            Self::Type1 | Self::TrueType => None,
            Self::Type1C => Some("Type1C"),
            Self::CidFontType0C => Some("CIDFontType0C"),
            Self::OpenType => Some("OpenType"),
        }
    }
}

/// A font ready to be embedded in a PDF file.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FontFile {
    /// The format of `data`.
    pub kind: FontFileKind,
    /// The contents of the stream, before compression.
    pub data: Vec<u8>,
    /// The values of `/Length1`, `/Length2`, and `/Length3`, as far as the format needs them.
    pub lengths: Vec<usize>,
}

/// Reduces a `TrueType` font to `glyphs` and the glyphs they are composed of.
///
/// Glyph IDs stay the same. The result has the tables that PDF needs and no character map. In a
/// font collection, the first font is used. A variable font is fixed at its default instance.
///
/// # Errors
///
/// Returns an error if the font has no `glyf` outlines or a required table is damaged.
pub fn subset_truetype(data: &[u8], glyphs: &BTreeSet<u32>) -> Result<Vec<u8>, FontError> {
    subset_truetype_with(data, 0, glyphs, &CmapPolicy::Drop)
}

/// Like [`subset_truetype`], for one font of a collection and with a choice of character map.
///
/// # Errors
///
/// Returns an error if the font has no `glyf` outlines or a required table is damaged.
pub fn subset_truetype_with(
    data: &[u8],
    index: u32,
    glyphs: &BTreeSet<u32>,
    cmap: &CmapPolicy,
) -> Result<Vec<u8>, FontError> {
    truetype::subset(&Sfnt::parse(data, index)?, glyphs, cmap)
}

/// Reduces a CFF font to `glyphs` and the subroutines they call.
///
/// Glyph IDs, names, and CIDs stay the same. `data` is a bare CFF font or an OpenType font that
/// contains one; the result is bare.
///
/// # Errors
///
/// Returns [`FontError::Corrupt`] if the font is damaged and [`FontError::Unsupported`] for CFF2.
pub fn subset_cff(data: &[u8], glyphs: &BTreeSet<u32>) -> Result<Vec<u8>, FontError> {
    subset_cff_with(data, 0, glyphs, CffKeying::Preserve)
}

/// Like [`subset_cff`], for one font of a collection and with a choice of glyph identifiers.
///
/// # Errors
///
/// Returns [`FontError::Corrupt`] if the font is damaged and [`FontError::Unsupported`] for CFF2.
pub fn subset_cff_with(
    data: &[u8],
    index: u32,
    glyphs: &BTreeSet<u32>,
    keying: CffKeying,
) -> Result<Vec<u8>, FontError> {
    let table = if is_bare_cff(data) {
        data
    } else {
        cff_table(&Sfnt::parse(data, index)?)?
    };
    cff::subset(table, glyphs, keying).map(|subset| subset.data)
}

/// Turns a font into the smallest stream that lets a PDF file show `glyphs`.
///
/// `index` selects a font of a collection and is ignored for other files. Type 1 fonts are
/// embedded whole. WOFF fonts must be unpacked first.
///
/// # Errors
///
/// Returns [`FontError::Unsupported`] for formats that PDF cannot embed and
/// [`FontError::Corrupt`] if the font is damaged.
pub fn font_file(
    data: &[u8],
    index: u32,
    glyphs: &BTreeSet<u32>,
    options: &EmbedOptions,
) -> Result<FontFile, FontError> {
    if data.starts_with(b"%!") || data.starts_with(&[0x80, 1]) {
        let font = EmbeddedType1::from_font(data)?;
        return Ok(FontFile {
            kind: FontFileKind::Type1,
            data: font.data,
            lengths: font.lengths.to_vec(),
        });
    }
    if is_bare_cff(data) {
        if options.container == CffContainer::OpenType {
            return Err(FontError::Unsupported(
                "bare CFF font in an OpenType stream",
            ));
        }
        return Ok(bare_cff_file(cff::subset(data, glyphs, options.keying)?));
    }
    let font = Sfnt::parse(data, index)?;
    if font.table(*b"glyf").is_some() {
        let data = truetype::subset(&font, glyphs, &options.cmap)?;
        return Ok(FontFile {
            kind: FontFileKind::TrueType,
            lengths: vec![data.len()],
            data,
        });
    }
    let glyphs = match options.container {
        CffContainer::Bare => Cow::Borrowed(glyphs),
        CffContainer::OpenType => Cow::Owned(options.cmap.add_glyphs(glyphs)),
    };
    let subset = cff::subset(cff_table(&font)?, &glyphs, options.keying)?;
    match options.container {
        CffContainer::Bare => Ok(bare_cff_file(subset)),
        CffContainer::OpenType => open_type_file(&font, subset, &options.cmap),
    }
}

fn bare_cff_file(subset: cff::Subset) -> FontFile {
    FontFile {
        kind: if subset.is_cid_keyed {
            FontFileKind::CidFontType0C
        } else {
            FontFileKind::Type1C
        },
        data: subset.data,
        lengths: Vec::new(),
    }
}

fn open_type_file(
    font: &Sfnt<'_>,
    subset: cff::Subset,
    cmap: &CmapPolicy,
) -> Result<FontFile, FontError> {
    let head = font.required(*b"head")?;
    let mut tables: Vec<Table<'_>> = vec![(*b"head", head.into()), (*b"CFF ", subset.data.into())];
    tables.extend(truetype::metrics(font, &subset.kept, subset.glyph_count)?);
    tables.extend(truetype::character_map(font, cmap)?);
    for tag in [*b"OS/2", *b"name"] {
        if let Some(table) = font.table(tag) {
            tables.push((tag, table.into()));
        }
    }
    Ok(FontFile {
        kind: FontFileKind::OpenType,
        data: sfnt::write(*b"OTTO", tables)?,
        lengths: Vec::new(),
    })
}

/// A CFF header has a size where the version of an sfnt file has a zero.
fn is_bare_cff(data: &[u8]) -> bool {
    matches!(data, [1 | 2, _, size, ..] if *size != 0)
}

fn cff_table<'a>(font: &Sfnt<'a>) -> Result<&'a [u8], FontError> {
    match font.table(*b"CFF ") {
        Some(table) => Ok(table),
        None if font.table(*b"CFF2").is_some() => {
            Err(FontError::Unsupported("CFF2 outlines in a PDF file"))
        }
        None => Err(FontError::Corrupt("the font has no outlines")),
    }
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..)?.first_chunk()?;
    Some(u16::from_be_bytes(*bytes))
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..)?.first_chunk()?;
    Some(u32::from_be_bytes(*bytes))
}

/// Replaces two bytes. Does nothing if they lie outside of `data`.
fn put_u16(data: &mut [u8], offset: usize, value: u16) {
    if let Some(bytes) = data.get_mut(offset..).and_then(<[u8]>::first_chunk_mut) {
        *bytes = value.to_be_bytes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_told_apart() {
        let glyphs = BTreeSet::from([0]);
        let options = EmbedOptions::default();
        for data in [
            &b""[..],
            b"wOFF",
            b"wOF2....",
            b"\x02\x00\x05",
            b"true\xFF\xFF",
            b"%!",
        ] {
            assert!(font_file(data, 0, &glyphs, &options).is_err(), "{data:?}");
        }
        assert!(is_bare_cff(&[1, 0, 4, 1]));
        assert!(!is_bare_cff(&[0, 1, 0, 0]));
    }

    #[test]
    fn kinds_name_their_dictionary_keys() {
        assert_eq!(FontFileKind::TrueType.descriptor_key(), "FontFile2");
        assert_eq!(FontFileKind::Type1C.descriptor_key(), "FontFile3");
        assert_eq!(
            FontFileKind::CidFontType0C.stream_subtype(),
            Some("CIDFontType0C")
        );
        assert_eq!(FontFileKind::Type1.stream_subtype(), None);
    }

    /// An OpenType font around the CFF test font, which has 5 glyphs.
    fn open_type_font() -> Vec<u8> {
        let true_type = truetype::tests::test_font();
        let true_type = Sfnt::parse(&true_type, 0).unwrap();
        let mut tables: Vec<Table<'_>> = vec![
            (*b"CFF ", cff::tests::name_keyed_font().into()),
            (*b"maxp", vec![0_u8, 0, 0x50, 0, 0, 5].into()),
        ];
        for tag in [*b"head", *b"hhea", *b"hmtx", *b"cmap"] {
            tables.push((tag, true_type.table(tag).unwrap().into()));
        }
        sfnt::write(*b"OTTO", tables).unwrap()
    }

    #[test]
    fn every_kind_of_font_becomes_a_font_file() {
        let glyphs = BTreeSet::from([1]);
        let file =
            |data: &[u8], options: &EmbedOptions| font_file(data, 0, &glyphs, options).unwrap();
        let plain = EmbedOptions::default();
        let identity = EmbedOptions {
            keying: CffKeying::Identity,
            ..EmbedOptions::default()
        };
        let open_type = EmbedOptions {
            container: CffContainer::OpenType,
            cmap: CmapPolicy::Unicode(BTreeMap::from([('A', 1), ('B', 3)])),
            ..EmbedOptions::default()
        };

        let true_type = file(&truetype::tests::test_font(), &plain);
        assert_eq!(true_type.kind, FontFileKind::TrueType);
        assert_eq!(true_type.lengths, [true_type.data.len()]);

        let bare = cff::tests::name_keyed_font();
        assert_eq!(file(&bare, &plain).kind, FontFileKind::Type1C);
        assert_eq!(file(&bare, &identity).kind, FontFileKind::CidFontType0C);
        assert!(font_file(&bare, 0, &glyphs, &open_type).is_err());

        let font = open_type_font();
        assert_eq!(file(&font, &plain), file(&bare, &plain));
        assert_eq!(
            subset_cff(&font, &glyphs).unwrap(),
            file(&bare, &plain).data
        );
        let wrapped = file(&font, &open_type);
        assert_eq!(wrapped.kind, FontFileKind::OpenType);
        let wrapped = Sfnt::parse(&wrapped.data, 0).unwrap();
        assert!(wrapped.table(*b"cmap").is_some());
        // The glyphs of the new character map are kept too.
        assert_eq!(
            wrapped.table(*b"CFF ").unwrap(),
            subset_cff(&font, &BTreeSet::from([1, 3])).unwrap()
        );
        assert!(subset_truetype(&font, &glyphs).is_err());
    }
}
