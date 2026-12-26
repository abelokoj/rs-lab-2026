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
use std::sync::Arc;

use read_fonts::model::Font as ModelFont;
use read_fonts::model::glyph::outline::{DrawMemory, DrawOptions, PathSink};
use read_fonts::types::{GlyphId as RawGlyphId, NameId, Tag as RawTag};
use rupdf_core::{Path, Point};
use skrifa::ScalerFont;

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

/// Reduces a CFF or `CFF2` font to `glyphs` and the subroutines they call.
///
/// Glyph IDs, names, and CIDs stay the same. `data` is a bare CFF/`CFF2` font or an OpenType font
/// that contains one; `CFF2` outlines are evaluated at their default variation instance and
/// emitted as a standalone Version 1 CFF program.
///
/// # Errors
///
/// Returns [`FontError::Corrupt`] if the font is damaged.
pub fn subset_cff(data: &[u8], glyphs: &BTreeSet<u32>) -> Result<Vec<u8>, FontError> {
    subset_cff_variations(data, 0, glyphs, CffKeying::Preserve, &[])
}

/// Like [`subset_cff`], for one font of a collection and with a choice of glyph identifiers.
///
/// # Errors
///
/// Returns [`FontError::Corrupt`] if the font is damaged.
pub fn subset_cff_with(
    data: &[u8],
    index: u32,
    glyphs: &BTreeSet<u32>,
    keying: CffKeying,
) -> Result<Vec<u8>, FontError> {
    subset_cff_variations(data, index, glyphs, keying, &[])
}

/// Reduces a CFF or variable `CFF2` font to `glyphs` at the requested `variations` coordinates.
///
/// Each entry in `variations` pairs a 4-byte OpenType axis tag (such as `*b"wght"`) with its
/// design-space value. Variable `CFF2` outlines and `HVAR` widths are evaluated via `skrifa` and
/// converted into a standalone Version 1 CFF program.
///
/// # Errors
///
/// Returns [`FontError::Corrupt`] if the font is damaged or [`FontError::LimitExceeded`] if glyph
/// counts exceed format bounds.
pub fn subset_cff_variations(
    data: &[u8],
    index: u32,
    glyphs: &BTreeSet<u32>,
    keying: CffKeying,
    variations: &[([u8; 4], f32)],
) -> Result<Vec<u8>, FontError> {
    if is_bare_cff(data) {
        return cff::subset(data, glyphs, keying).map(|subset| subset.data);
    }
    let font = Sfnt::parse(data, index)?;
    if let Some(table) = font.table(*b"CFF ") {
        return cff::subset(table, glyphs, keying).map(|subset| subset.data);
    }
    if font.table(*b"CFF2").is_some() {
        return subset_opentype_cff2(data, index, glyphs, keying, variations)
            .map(|(subset, _)| subset.data);
    }
    Err(FontError::Corrupt("the font has no outlines"))
}

/// Turns a font into the smallest stream that lets a PDF file show `glyphs`.
///
/// `index` selects a font of a collection and is ignored for other files. Type 1 fonts are
/// embedded whole, and `CFF2` fonts are converted to Version 1 CFF at their default instance.
/// WOFF fonts must be unpacked first.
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
    font_file_with_variations(data, index, glyphs, options, &[])
}

/// Like [`font_file`], evaluating variable `CFF2` fonts at the requested `variations` coordinates.
///
/// # Errors
///
/// Returns [`FontError::Unsupported`] for formats that PDF cannot embed and
/// [`FontError::Corrupt`] if the font is damaged.
pub fn font_file_with_variations(
    data: &[u8],
    index: u32,
    glyphs: &BTreeSet<u32>,
    options: &EmbedOptions,
    variations: &[([u8; 4], f32)],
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
    if let Some(table) = font.table(*b"CFF ") {
        let subset = cff::subset(table, &glyphs, options.keying)?;
        return match options.container {
            CffContainer::Bare => Ok(bare_cff_file(subset)),
            CffContainer::OpenType => open_type_file(&font, subset, &options.cmap, None),
        };
    }
    if font.table(*b"CFF2").is_some() {
        let (subset, varied_metrics) =
            subset_opentype_cff2(data, index, &glyphs, options.keying, variations)?;
        return match options.container {
            CffContainer::Bare => Ok(bare_cff_file(subset)),
            CffContainer::OpenType => {
                open_type_file(&font, subset, &options.cmap, Some(&varied_metrics))
            }
        };
    }
    Err(FontError::Corrupt("the font has no outlines"))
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
    varied_metrics: Option<&BTreeMap<u32, (u16, i16)>>,
) -> Result<FontFile, FontError> {
    let head = font.required(*b"head")?;
    let mut tables: Vec<Table<'_>> = vec![(*b"head", head.into()), (*b"CFF ", subset.data.into())];
    if let Some(metrics_map) = varied_metrics {
        tables.extend(synthesized_metrics(font, subset.glyph_count, metrics_map)?);
    } else {
        tables.extend(truetype::metrics(font, &subset.kept, subset.glyph_count)?);
    }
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

fn synthesized_metrics(
    font: &Sfnt<'_>,
    glyph_count: u32,
    metrics_map: &BTreeMap<u32, (u16, i16)>,
) -> Result<[Table<'static>; 3], FontError> {
    let count = u16::try_from(glyph_count).map_err(|_| FontError::LimitExceeded)?;
    let mut maxp = font
        .table(*b"maxp")
        .map_or_else(|| vec![0, 0, 0x50, 0, 0, 0], <[u8]>::to_vec);
    if maxp.len() < 6 {
        maxp.resize(6, 0);
    }
    put_u16(&mut maxp, 4, count);

    let mut hhea = font
        .table(*b"hhea")
        .map_or_else(|| vec![0; 36], <[u8]>::to_vec);
    if hhea.len() < 36 {
        hhea.resize(36, 0);
        hhea[..4].copy_from_slice(&[0, 1, 0, 0]);
    }
    put_u16(&mut hhea, 34, count);

    let mut hmtx = Vec::with_capacity(usize::from(count) * 4);
    for gid in 0..glyph_count {
        let (advance, lsb) = metrics_map.get(&gid).copied().unwrap_or((0, 0));
        hmtx.extend(advance.to_be_bytes());
        hmtx.extend(lsb.to_be_bytes());
    }

    Ok([
        (*b"hhea", hhea.into()),
        (*b"hmtx", hmtx.into()),
        (*b"maxp", maxp.into()),
    ])
}

#[derive(Default)]
struct FontUnitSink {
    path: Path,
}

impl PathSink for FontUnitSink {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(Point::new(x, y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(Point::new(x, y));
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.path.quad_to(Point::new(cx0, cy0), Point::new(x, y));
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.path
            .curve_to(Point::new(cx0, cy0), Point::new(cx1, cy1), Point::new(x, y));
    }

    fn close(&mut self) {
        self.path.close();
    }
}

/// Evaluates an OpenType `CFF2` font via `skrifa` at `variations` and converts it to Version 1 CFF.
#[expect(
    clippy::type_complexity,
    reason = "returns synthesized CFF subset alongside per-glyph (advance, lsb) metrics"
)]
fn subset_opentype_cff2(
    data: &[u8],
    index: u32,
    glyphs: &BTreeSet<u32>,
    keying: CffKeying,
    variations: &[([u8; 4], f32)],
) -> Result<(cff::Subset, BTreeMap<u32, (u16, i16)>), FontError> {
    let shared: Arc<[u8]> = Arc::from(data);
    let repaired = Arc::new(crate::sfnt::Sfnt::read(&shared, index)?);
    let mut model = ModelFont::new(repaired.table_function(), 0)
        .ok_or(FontError::Corrupt("unreadable CFF2 font tables"))?;

    if !variations.is_empty() && !model.axes().is_empty() {
        let settings = variations
            .iter()
            .filter(|(_, value)| value.is_finite())
            .map(|&(tag, value)| (RawTag::from_be_bytes(tag), value));
        model = model.instance_builder().variations(settings).build();
    }

    let glyph_count = model.num_glyphs();
    if glyph_count == 0 {
        return Err(FontError::Corrupt("the CFF2 font has no glyphs"));
    }
    let units = model.units_per_em().max(1);
    let scaler = ScalerFont::unhinted(model.clone(), None);
    let outlines = model.outline_glyphs();
    let glyph_metrics = model.glyph_metrics();

    let ps_name = model
        .names()
        .get(NameId::POSTSCRIPT_NAME)
        .or_else(|| model.names().get(NameId::FAMILY_NAME))
        .and_then(|entry| entry.english_or_first())
        .map(|s| s.name().to_string())
        .unwrap_or_else(|| "CFF2Subset".to_owned());

    let mut kept_glyphs = BTreeMap::new();
    let mut metrics_map = BTreeMap::new();
    for gid in std::iter::once(0).chain(glyphs.range(..glyph_count).copied()) {
        if kept_glyphs.contains_key(&gid) {
            continue;
        }
        let raw = RawGlyphId::new(gid);
        let mut sink = FontUnitSink::default();
        let drew_via_scaler = scaler
            .outline(raw)
            .is_some_and(|outline| outline.draw(DrawMemory::Scratch, &mut sink).is_ok());
        if !drew_via_scaler {
            sink.path = Path::new();
            if let Some(outline) = outlines.get(raw) {
                outline
                    .draw(&DrawOptions::new(), DrawMemory::Scratch, &mut sink)
                    .map_err(|_| FontError::Corrupt("damaged CFF2 charstring"))?;
            }
        }
        let raw_adv = glyph_metrics.h_advance(raw).round();
        let adv_i16 = raw_adv.clamp(-32_000.0, 32_000.0) as i16;
        let adv_u16 = raw_adv.clamp(0.0, f32::from(u16::MAX)) as u16;
        let bounds = sink.path.bounds();
        let lsb = if !sink.path.is_empty() && bounds.is_valid() {
            bounds.x0.floor().clamp(-32_000.0, 32_000.0) as i16
        } else {
            0
        };
        kept_glyphs.insert(gid, (sink.path, Some(adv_i16)));
        metrics_map.insert(gid, (adv_u16, lsb));
    }

    let subset = cff::synthesize_v1(ps_name.as_bytes(), units, glyph_count, &kept_glyphs, keying)?;
    Ok((subset, metrics_map))
}

/// A CFF header has a size where the version of an sfnt file has a zero.
fn is_bare_cff(data: &[u8]) -> bool {
    matches!(data, [1 | 2, _, size, ..] if *size != 0)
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

    fn cff2_index(items: &[&[u8]]) -> Vec<u8> {
        let count = u32::try_from(items.len()).expect("small CFF2 index");
        let mut out = count.to_be_bytes().to_vec();
        if items.is_empty() {
            return out;
        }
        out.push(2);
        let mut offset = 1_u16;
        out.extend(offset.to_be_bytes());
        for item in items {
            offset += u16::try_from(item.len()).expect("item fits u16");
            out.extend(offset.to_be_bytes());
        }
        for item in items {
            out.extend_from_slice(item);
        }
        out
    }

    fn push_dict_i32(out: &mut Vec<u8>, op: &[u8], values: &[i32]) {
        for &v in values {
            out.push(29);
            out.extend(v.to_be_bytes());
        }
        out.extend_from_slice(op);
    }

    fn build_variable_cff2_table() -> Vec<u8> {
        // VariationStore: 2-byte length (30) + 30-byte ItemVariationStore with 1 axis, 1 region
        // [0.0, 1.0, 1.0].
        let mut vstore = Vec::with_capacity(32);
        vstore.extend(30_u16.to_be_bytes());
        vstore.extend(1_u16.to_be_bytes());
        vstore.extend(12_u32.to_be_bytes());
        vstore.extend(1_u16.to_be_bytes());
        vstore.extend(22_u32.to_be_bytes());
        vstore.extend(1_u16.to_be_bytes());
        vstore.extend(1_u16.to_be_bytes());
        vstore.extend(0_i16.to_be_bytes());
        vstore.extend(0x4000_i16.to_be_bytes());
        vstore.extend(0x4000_i16.to_be_bytes());
        vstore.extend(0_u16.to_be_bytes());
        vstore.extend(0_u16.to_be_bytes());
        vstore.extend(1_u16.to_be_bytes());
        vstore.extend(0_u16.to_be_bytes());
        assert_eq!(vstore.len(), 32);

        // Glyph 0: empty.
        let g0: &[u8] = &[];
        // Glyph 1: rectangle from (100, 0) with width (300 + 200 * wght) and height 400.
        let mut g1 = Vec::new();
        g1.extend([28, 0, 100, 139, 21]);
        g1.extend([28, 1, 44, 28, 0, 200, 140, 16, 6]);
        g1.extend([28, 1, 144, 7]);
        g1.extend([28, 0xFE, 0xD4, 28, 0xFF, 0x38, 140, 16, 6]);
        // Glyph 2: static 250x250 square at (50, 0).
        let g2: &[u8] = &[
            28, 0, 50, 139, 21, 28, 0, 250, 6, 28, 0, 250, 7, 28, 0xFF, 0x06, 6,
        ];
        let charstrings = cff2_index(&[g0, &g1, g2]);
        let private = [159_u8, 10]; // StdHW = 20

        let top_len = 6 + 6 + 7;
        let vstore_at = 5 + top_len + 4;
        let charstrings_at = vstore_at + vstore.len();
        let private_at = charstrings_at + charstrings.len();
        let fdarray_at = private_at + private.len();

        let mut fd0 = Vec::new();
        push_dict_i32(&mut fd0, &[18], &[private.len() as i32, private_at as i32]);
        let fdarray = cff2_index(&[&fd0]);

        let mut top = Vec::new();
        push_dict_i32(&mut top, &[24], &[vstore_at as i32]);
        push_dict_i32(&mut top, &[17], &[charstrings_at as i32]);
        push_dict_i32(&mut top, &[12, 36], &[fdarray_at as i32]);
        assert_eq!(top.len(), top_len);

        let mut table = vec![2, 0, 5];
        table.extend((top_len as u16).to_be_bytes());
        table.extend(top);
        table.extend(0_u32.to_be_bytes()); // Empty Global Subr INDEX
        table.extend(vstore);
        table.extend(charstrings);
        table.extend(private);
        table.extend(fdarray);
        table
    }

    fn build_variable_cff2_opentype() -> Vec<u8> {
        let mut fvar = Vec::new();
        for value in [1_u16, 0, 16, 2, 1, 20, 1, 8] {
            fvar.extend(value.to_be_bytes());
        }
        fvar.extend(b"wght");
        for value in [100_u16, 0, 400, 0, 900, 0, 0, 1] {
            fvar.extend(value.to_be_bytes());
        }
        for value in [1_u16, 0, 900, 0] {
            fvar.extend(value.to_be_bytes());
        }

        let mut base = crate::testing::TestFont::squares("VarCff2", "ab");
        base.omit = vec![*b"glyf", *b"loca"];
        base.extra = vec![
            (*b"CFF2", build_variable_cff2_table()),
            (*b"fvar", fvar),
            (*b"maxp", vec![0, 0, 0x50, 0, 0, 3]),
        ];
        let mut sfnt_bytes = base.build();
        sfnt_bytes[..4].copy_from_slice(b"OTTO");
        sfnt_bytes
    }

    #[test]
    fn variable_cff2_subsets_to_v1_cff_and_opentype_at_variation_coords() {
        let bare_cff2 = build_variable_cff2_table();
        let kept = BTreeSet::from([1]);
        let bare_v1 = subset_cff(&bare_cff2, &kept).expect("bare CFF2 subsets to v1 CFF");
        assert_eq!(bare_v1.first(), Some(&1));
        let parsed_bare = crate::Font::from_bytes(bare_v1.into(), 0).expect("valid v1 CFF");
        assert_eq!(parsed_bare.glyph_count(), 3);
        let b1 = parsed_bare.glyph_bounds(crate::GlyphId(1));
        assert!((b1.x0 - 0.1).abs() < 1e-3 && (b1.x1 - 0.4).abs() < 1e-3);
        assert!(
            parsed_bare
                .outline(crate::GlyphId(2))
                .is_some_and(|p| p.is_empty())
        );

        let otf_cff2 = build_variable_cff2_opentype();
        let default_file = font_file(
            &otf_cff2,
            0,
            &kept,
            &EmbedOptions {
                keying: CffKeying::Identity,
                container: CffContainer::Bare,
                ..EmbedOptions::default()
            },
        )
        .expect("OpenType CFF2 embeds as CidFontType0C");
        assert_eq!(default_file.kind, FontFileKind::CidFontType0C);
        let default_loaded =
            crate::Font::from_bytes(default_file.data.into(), 0).expect("valid CID CFF");
        assert!((default_loaded.glyph_bounds(crate::GlyphId(1)).x1 - 0.4).abs() < 1e-3);

        let bold_file = font_file_with_variations(
            &otf_cff2,
            0,
            &kept,
            &EmbedOptions {
                cmap: CmapPolicy::Keep,
                keying: CffKeying::Preserve,
                container: CffContainer::OpenType,
            },
            &[(*b"wght", 900.0)],
        )
        .expect("OpenType CFF2 subsets at wght=900 into OpenType v1 CFF");
        assert_eq!(bold_file.kind, FontFileKind::OpenType);
        let bold_sfnt = Sfnt::parse(&bold_file.data, 0).expect("valid OTTO sfnt");
        assert!(bold_sfnt.table(*b"CFF ").is_some());
        assert!(bold_sfnt.table(*b"CFF2").is_none());

        let bold_loaded =
            crate::Font::from_bytes(bold_file.data.into(), 0).expect("valid OpenType CFF");
        let bold_bounds = bold_loaded.glyph_bounds(crate::GlyphId(1));
        assert!(
            (bold_bounds.x0 - 0.1).abs() < 1e-3 && (bold_bounds.x1 - 0.6).abs() < 1e-3,
            "expected blended width 500 -> x1=0.6, got {bold_bounds:?}"
        );
        assert!(
            bold_loaded
                .outline(crate::GlyphId(2))
                .is_some_and(|p| p.is_empty())
        );
    }
}
