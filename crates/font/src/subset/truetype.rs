//! Subsetting of fonts with `glyf` outlines, and the tables that OpenType CFF fonts share.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::sfnt::{self, Sfnt, Table};
use super::{CmapPolicy, put_u16, u16_at, u32_at};
use crate::FontError;

/// Where `head` says whether `loca` has short or long offsets.
const LOCA_FORMAT_OFFSET: usize = 50;

/// Where `maxp` has the number of glyphs.
const GLYPH_COUNT_OFFSET: usize = 4;

/// Where `hhea` has the number of entries with an advance width in `hmtx`.
const LONG_METRICS_OFFSET: usize = 34;

/// The size of the contour count and bounding box that start each glyph.
const GLYPH_HEADER_LEN: usize = 10;

/// How much larger than `glyf` the glyphs may be together. Only damaged fonts exceed 1, because
/// their glyphs overlap.
const MAX_OVERLAP: usize = 4;

/// The most segments whose size fits in the 16-bit length of a format 4 subtable.
const MAX_FORMAT_4_SEGMENTS: usize = 8000;

/// The first code of the private use range that symbol fonts map their one-byte codes to.
const SYMBOL_BASE: u32 = 0xF000;

pub(super) fn subset(
    font: &Sfnt<'_>,
    glyphs: &BTreeSet<u32>,
    cmap: &CmapPolicy,
) -> Result<Vec<u8>, FontError> {
    let outlines = Outlines::new(font)?;
    let kept = outlines.closure(&cmap.add_glyphs(glyphs))?;
    let count = match cmap {
        // The original map may name any glyph.
        CmapPolicy::Keep => outlines.count,
        _ => kept.last().map_or(1, |last| last + 1),
    };
    let (glyf, loca, format) = outlines.write(&kept, count)?;
    let mut head = font.required(*b"head")?.to_vec();
    put_u16(&mut head, LOCA_FORMAT_OFFSET, format);

    let mut tables: Vec<Table<'_>> = vec![
        (*b"glyf", glyf.into()),
        (*b"loca", loca.into()),
        (*b"head", head.into()),
    ];
    tables.extend(metrics(font, &kept, count)?);
    tables.extend(character_map(font, cmap)?);
    for tag in [*b"cvt ", *b"fpgm", *b"prep"] {
        if let Some(table) = font.table(tag) {
            tables.push((tag, table.into()));
        }
    }
    sfnt::write([0, 1, 0, 0], tables)
}

/// The glyphs of a `TrueType` font.
struct Outlines<'a> {
    glyf: &'a [u8],
    loca: &'a [u8],
    has_long_offsets: bool,
    count: u32,
}

impl<'a> Outlines<'a> {
    fn new(font: &Sfnt<'a>) -> Result<Self, FontError> {
        let format = u16_at(font.required(*b"head")?, LOCA_FORMAT_OFFSET)
            .ok_or(FontError::Corrupt("the head table is too short"))?;
        Ok(Self {
            glyf: font
                .table(*b"glyf")
                .ok_or(FontError::Unsupported("font without TrueType outlines"))?,
            loca: font.required(*b"loca")?,
            has_long_offsets: format != 0,
            count: glyph_count(font)?,
        })
    }

    fn offset(&self, index: usize) -> Option<usize> {
        if self.has_long_offsets {
            usize::try_from(u32_at(self.loca, index.checked_mul(4)?)?).ok()
        } else {
            Some(usize::from(u16_at(self.loca, index.checked_mul(2)?)?) * 2)
        }
    }

    /// Returns the data of a glyph. It is empty for spaces and for damaged entries.
    fn glyph(&self, glyph: u32) -> &'a [u8] {
        let data = || {
            let index = usize::try_from(glyph).ok()?;
            let start = self.offset(index)?;
            let end = self.offset(index.checked_add(1)?)?.min(self.glyf.len());
            self.glyf.get(start..end)
        };
        data()
            .filter(|data| data.len() > GLYPH_HEADER_LEN)
            .unwrap_or_default()
    }

    /// Adds glyph 0 and all components of composite glyphs. Leaves out glyphs that do not exist.
    fn closure(&self, glyphs: &BTreeSet<u32>) -> Result<BTreeSet<u32>, FontError> {
        let mut budget = self.glyf.len().saturating_mul(MAX_OVERLAP);
        let mut kept = BTreeSet::new();
        let mut waiting: Vec<u32> = glyphs.range(..self.count).copied().collect();
        waiting.push(0);
        while let Some(glyph) = waiting.pop() {
            if glyph >= self.count || !kept.insert(glyph) {
                continue;
            }
            let data = self.glyph(glyph);
            budget = budget
                .checked_sub(data.len())
                .ok_or(FontError::LimitExceeded)?;
            waiting.extend(components(data).filter(|component| !kept.contains(component)));
        }
        Ok(kept)
    }

    /// Writes `glyf` and `loca`. Also returns the format number of `loca`.
    fn write(
        &self,
        kept: &BTreeSet<u32>,
        count: u32,
    ) -> Result<(Vec<u8>, Vec<u8>, u16), FontError> {
        let mut glyf = Vec::new();
        let mut offsets = vec![0_u32];
        for glyph in 0..count {
            if kept.contains(&glyph) {
                glyf.extend_from_slice(self.glyph(glyph));
                // Short offsets count in units of two bytes.
                glyf.resize(glyf.len().next_multiple_of(2), 0);
            }
            offsets.push(u32::try_from(glyf.len()).map_err(|_| FontError::LimitExceeded)?);
        }
        let short: Result<Vec<u16>, _> = offsets.iter().map(|o| u16::try_from(o / 2)).collect();
        let (loca, format) = match short {
            Ok(short) => (short.into_iter().flat_map(u16::to_be_bytes).collect(), 0),
            Err(_) => (offsets.into_iter().flat_map(u32::to_be_bytes).collect(), 1),
        };
        Ok((glyf, loca, format))
    }
}

/// Lists the glyphs a composite glyph is made of. Simple glyphs have none.
fn components(glyph: &[u8]) -> impl Iterator<Item = u32> + '_ {
    const HAS_WORD_ARGUMENTS: u16 = 0x0001;
    const HAS_SCALE: u16 = 0x0008;
    const HAS_MORE: u16 = 0x0020;
    const HAS_TWO_SCALES: u16 = 0x0040;
    const HAS_MATRIX: u16 = 0x0080;

    // A negative number of contours marks a composite glyph.
    let is_composite = glyph.first().is_some_and(|byte| byte & 0x80 != 0);
    let mut next = is_composite.then_some(GLYPH_HEADER_LEN);
    std::iter::from_fn(move || {
        let offset = next.take()?;
        let flags = u16_at(glyph, offset)?;
        let component = u16_at(glyph, offset + 2)?;
        if flags & HAS_MORE != 0 {
            let arguments = if flags & HAS_WORD_ARGUMENTS != 0 {
                4
            } else {
                2
            };
            let transform = if flags & HAS_SCALE != 0 {
                2
            } else if flags & HAS_TWO_SCALES != 0 {
                4
            } else if flags & HAS_MATRIX != 0 {
                8
            } else {
                0
            };
            next = Some(offset + 4 + arguments + transform);
        }
        Some(u32::from(component))
    })
}

fn glyph_count(font: &Sfnt<'_>) -> Result<u32, FontError> {
    match u16_at(font.required(*b"maxp")?, GLYPH_COUNT_OFFSET) {
        Some(count @ 1..) => Ok(u32::from(count)),
        _ => Err(FontError::Corrupt("the font has no glyphs")),
    }
}

/// Makes `hhea`, `hmtx`, and `maxp` for the first `count` glyphs, without the widths of glyphs
/// that are not in `kept`.
pub(super) fn metrics(
    font: &Sfnt<'_>,
    kept: &BTreeSet<u32>,
    count: u32,
) -> Result<[Table<'static>; 3], FontError> {
    let count = u16::try_from(count).map_err(|_| FontError::LimitExceeded)?;
    let mut maxp = font.required(*b"maxp")?.to_vec();
    put_u16(&mut maxp, GLYPH_COUNT_OFFSET, count);

    let mut hhea = font.required(*b"hhea")?.to_vec();
    let old = font.required(*b"hmtx")?;
    let long = u16_at(&hhea, LONG_METRICS_OFFSET)
        .ok_or(FontError::Corrupt("the hhea table is too short"))?
        .min(count);
    put_u16(&mut hhea, LONG_METRICS_OFFSET, long);
    let mut hmtx = Vec::with_capacity(usize::from(count) * 4);
    for glyph in 0..count {
        let is_kept = kept.contains(&u32::from(glyph));
        let bearing_at = if glyph < long {
            // The last advance also applies to all glyphs after it.
            let is_needed = is_kept || glyph + 1 == long;
            let at = usize::from(glyph) * 4;
            let advance = u16_at(old, at).filter(|_| is_needed).unwrap_or(0);
            hmtx.extend(advance.to_be_bytes());
            at + 2
        } else {
            usize::from(long) * 4 + usize::from(glyph - long) * 2
        };
        let bearing = u16_at(old, bearing_at).filter(|_| is_kept).unwrap_or(0);
        hmtx.extend(bearing.to_be_bytes());
    }
    Ok([
        (*b"hhea", hhea.into()),
        (*b"hmtx", hmtx.into()),
        (*b"maxp", maxp.into()),
    ])
}

/// Makes the `cmap` table that `policy` asks for.
pub(super) fn character_map<'a>(
    font: &Sfnt<'a>,
    policy: &CmapPolicy,
) -> Result<Option<Table<'a>>, FontError> {
    let table = match policy {
        CmapPolicy::Drop => return Ok(None),
        CmapPolicy::Keep => return Ok(font.table(*b"cmap").map(|t| (*b"cmap", Cow::Borrowed(t)))),
        CmapPolicy::Unicode(map) => {
            let map: BTreeMap<u32, u16> = map
                .iter()
                .map(|(&character, &glyph)| Ok((u32::from(character), glyph_u16(glyph)?)))
                .collect::<Result<_, FontError>>()?;
            unicode_map(&map)?
        }
        CmapPolicy::Symbol(map) => {
            let map: BTreeMap<u8, u16> = map
                .iter()
                .map(|(&code, &glyph)| Ok((code, glyph_u16(glyph)?)))
                .collect::<Result<_, FontError>>()?;
            symbol_map(&map)?
        }
    };
    Ok(Some((*b"cmap", table.into())))
}

fn glyph_u16(glyph: u32) -> Result<u16, FontError> {
    u16::try_from(glyph).map_err(|_| FontError::LimitExceeded)
}

fn unicode_map(map: &BTreeMap<u32, u16>) -> Result<Vec<u8>, FontError> {
    // Format 4 ends with a segment for 0xFFFF, which is not a character anyway.
    let basic = segments(map.range(..0xFFFF_u32));
    let all = segments(map);
    let fits = basic.len() < MAX_FORMAT_4_SEGMENTS;
    let mut subtables = Vec::new();
    if fits {
        subtables.push((3, 1, format_4(&basic)?));
    }
    if !fits || map.range(0x1_0000_u32..).next().is_some() {
        subtables.push((3, 10, format_12(&all)?));
    }
    write_map(&subtables)
}

/// Maps the codes twice, because readers differ in which map they use for symbol fonts.
fn symbol_map(map: &BTreeMap<u8, u16>) -> Result<Vec<u8>, FontError> {
    let private: BTreeMap<u32, u16> = map
        .iter()
        .map(|(&code, &glyph)| (SYMBOL_BASE + u32::from(code), glyph))
        .collect();
    write_map(&[
        (1, 0, format_6(map)),
        (3, 0, format_4(&segments(&private))?),
    ])
}

/// A run of codes whose glyphs are consecutive too.
struct Segment {
    first: u32,
    last: u32,
    glyph: u16,
}

fn segments<'a>(map: impl IntoIterator<Item = (&'a u32, &'a u16)>) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    for (&code, &glyph) in map {
        match segments.last_mut() {
            Some(segment)
                if segment.last + 1 == code
                    && u32::from(segment.glyph) + (code - segment.first) == u32::from(glyph) =>
            {
                segment.last = code;
            }
            _ => segments.push(Segment {
                first: code,
                last: code,
                glyph,
            }),
        }
    }
    segments
}

/// Codes up to 0xFFFE, by segment.
fn format_4(segments: &[Segment]) -> Result<Vec<u8>, FontError> {
    let mut ends = Vec::new();
    let mut starts = Vec::new();
    let mut deltas = Vec::new();
    for segment in segments {
        let narrow = |code: u32| u16::try_from(code).map_err(|_| FontError::LimitExceeded);
        let first = narrow(segment.first)?;
        ends.push(narrow(segment.last)?);
        starts.push(first);
        deltas.push(segment.glyph.wrapping_sub(first));
    }
    ends.push(0xFFFF);
    starts.push(0xFFFF);
    deltas.push(1);

    let count = ends.len();
    let doubled = u16::try_from(count * 2).map_err(|_| FontError::LimitExceeded)?;
    let len = u16::try_from(16 + count * 8).map_err(|_| FontError::LimitExceeded)?;
    let entry_selector = count.ilog2() as u16;
    let search_range = 2_u16 << entry_selector;
    let mut words = vec![
        4,
        len,
        0,
        doubled,
        search_range,
        entry_selector,
        doubled - search_range,
    ];
    words.extend(ends);
    words.push(0);
    words.extend(starts);
    words.extend(deltas);
    // Without range offsets, the deltas alone give the glyphs.
    words.resize(words.len() + count, 0);
    Ok(words.into_iter().flat_map(u16::to_be_bytes).collect())
}

/// One run of one-byte codes.
fn format_6(map: &BTreeMap<u8, u16>) -> Vec<u8> {
    let first = map.keys().next().copied().unwrap_or(0);
    let last = map.keys().next_back().copied();
    let glyphs: Vec<u16> = last.map_or_else(Vec::new, |last| {
        (first..=last)
            .map(|code| map.get(&code).copied().unwrap_or(0))
            .collect()
    });
    // At most 256 codes, so the numbers are small.
    let count = glyphs.len() as u16;
    let mut words = vec![6, 10 + count * 2, 0, u16::from(first), count];
    words.extend(glyphs);
    words.into_iter().flat_map(u16::to_be_bytes).collect()
}

/// Codes of any size, by segment.
fn format_12(segments: &[Segment]) -> Result<Vec<u8>, FontError> {
    let count = u32::try_from(segments.len()).map_err(|_| FontError::LimitExceeded)?;
    let len = count
        .checked_mul(12)
        .and_then(|len| len.checked_add(16))
        .ok_or(FontError::LimitExceeded)?;
    let mut words = vec![12 << 16, len, 0, count];
    for segment in segments {
        words.extend([segment.first, segment.last, u32::from(segment.glyph)]);
    }
    Ok(words.into_iter().flat_map(u32::to_be_bytes).collect())
}

/// Joins subtables, given as platform, encoding, and data, into a `cmap` table.
fn write_map(subtables: &[(u16, u16, Vec<u8>)]) -> Result<Vec<u8>, FontError> {
    let count = u16::try_from(subtables.len()).map_err(|_| FontError::LimitExceeded)?;
    let mut table = [0_u16, count].map(u16::to_be_bytes).concat();
    let mut offset = 4 + 8 * subtables.len();
    for (platform, encoding, data) in subtables {
        table.extend(platform.to_be_bytes());
        table.extend(encoding.to_be_bytes());
        let start = u32::try_from(offset).map_err(|_| FontError::LimitExceeded)?;
        table.extend(start.to_be_bytes());
        offset += data.len();
    }
    for (_, _, data) in subtables {
        table.extend(data);
    }
    Ok(table)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::subset::subset_truetype_with;

    fn words(words: &[u16]) -> Vec<u8> {
        words.iter().copied().flat_map(u16::to_be_bytes).collect()
    }

    /// A simple glyph of 12 bytes that can be told apart by its last byte.
    fn simple(mark: u8) -> Vec<u8> {
        let mut glyph = words(&[1, 0, 0, 100, 100]);
        glyph.extend([0, mark]);
        glyph
    }

    /// Two components: the first has word arguments and a scale.
    fn composite(first: u16, second: u16) -> Vec<u8> {
        words(&[
            0xFFFF, 0, 0, 100, 100, 0x0029, first, 5, 5, 0x4000, 0x0000, second, 0,
        ])
    }

    /// Glyphs: 0 notdef, 1 simple, 2 composite of 1 and 3, 3 composite of 4 and 2 (a loop),
    /// 4 simple, 5 empty, 6 simple.
    pub(in crate::subset) fn test_font() -> Vec<u8> {
        let glyphs = [
            simple(10),
            simple(11),
            composite(1, 3),
            composite(4, 2),
            simple(14),
            Vec::new(),
            simple(16),
        ];
        let mut glyf = Vec::new();
        let mut loca = vec![0_u16];
        for glyph in glyphs {
            glyf.extend(glyph);
            loca.push(u16::try_from(glyf.len() / 2).unwrap());
        }
        let mut hhea = vec![0_u8; 36];
        hhea[35] = 5;
        let hmtx = words(&[500, 0, 501, 1, 502, 2, 503, 3, 504, 4, 5, 6]);
        let mut maxp = vec![0_u8; 32];
        maxp[5] = 7;
        sfnt::write(
            [0, 1, 0, 0],
            vec![
                (*b"head", vec![0_u8; 54].into()),
                (*b"hhea", hhea.into()),
                (*b"hmtx", hmtx.into()),
                (*b"maxp", maxp.into()),
                (*b"loca", words(&loca).into()),
                (*b"glyf", glyf.into()),
                (*b"fpgm", vec![1_u8, 2, 3].into()),
                (*b"DSIG", vec![9_u8; 9].into()),
                (*b"cmap", vec![7_u8; 7].into()),
            ],
        )
        .unwrap()
    }

    fn run(glyphs: &[u32], cmap: &CmapPolicy) -> Vec<u8> {
        let glyphs = glyphs.iter().copied().collect();
        subset_truetype_with(&test_font(), 0, &glyphs, cmap).unwrap()
    }

    #[test]
    fn keeps_components_and_glyph_ids() {
        let data = run(&[2, 999], &CmapPolicy::Drop);
        let font = Sfnt::parse(&data, 0).unwrap();
        let outlines = Outlines::new(&font).unwrap();
        // Glyphs 0 to 4 are all needed; 5 and 6 are cut off.
        assert_eq!(outlines.count, 5);
        assert_eq!(outlines.glyph(1), simple(11));
        assert_eq!(outlines.glyph(2), composite(1, 3));
        assert_eq!(outlines.glyph(4), simple(14));
        assert_eq!(font.table(*b"fpgm"), Some(&[1, 2, 3][..]));
        assert_eq!(font.table(*b"DSIG"), None);
        assert_eq!(font.table(*b"cmap"), None);
    }

    #[test]
    fn empties_other_glyphs_and_their_widths() {
        let data = run(&[1, 6], &CmapPolicy::Drop);
        let font = Sfnt::parse(&data, 0).unwrap();
        let outlines = Outlines::new(&font).unwrap();
        assert_eq!(outlines.count, 7);
        assert!(outlines.glyph(2).is_empty() && outlines.glyph(4).is_empty());
        assert_eq!(outlines.glyph(6), simple(16));
        // Glyph 4 has the last advance, which glyph 6 shares.
        assert_eq!(
            font.table(*b"hmtx").unwrap(),
            words(&[500, 0, 501, 1, 0, 0, 0, 0, 504, 0, 0, 6])
        );
    }

    #[test]
    fn original_map_keeps_the_glyph_count() {
        let data = run(&[1], &CmapPolicy::Keep);
        let font = Sfnt::parse(&data, 0).unwrap();
        assert_eq!(Outlines::new(&font).unwrap().count, 7);
        assert_eq!(font.table(*b"cmap"), Some(&[7; 7][..]));
    }

    #[test]
    fn new_unicode_map_reads_back() {
        let map = BTreeMap::from([('A', 1), ('B', 2), ('C', 6), ('\u{1F600}', 4)]);
        let data = run(&[], &CmapPolicy::Unicode(map));
        let font = Sfnt::parse(&data, 0).unwrap();
        let table = font.table(*b"cmap").unwrap();
        let ids = |record: usize| (u16_at(table, 4 + record * 8), u16_at(table, 6 + record * 8));
        assert_eq!(ids(0), (Some(3), Some(1)));
        assert_eq!(ids(1), (Some(3), Some(10)));
        assert_eq!(
            table[20..60],
            words(&[
                4, 40, 0, 6, 4, 1, 2, // header
                0x42, 0x43, 0xFFFF, 0, // ends
                0x41, 0x43, 0xFFFF, // starts
                0xFFC0, 0xFFC3, 1, // deltas
                0, 0, 0,
            ])
        );
        assert_eq!(
            table[60..],
            words(&[
                12, 0, 0, 52, 0, 0, 0, 3, // header
                0, 0x41, 0, 0x42, 0, 1, //
                0, 0x43, 0, 0x43, 0, 6, //
                1, 0xF600, 1, 0xF600, 0, 4,
            ])
        );
        // The glyphs of the map are kept.
        assert_eq!(Outlines::new(&font).unwrap().glyph(6), simple(16));
    }

    #[test]
    fn symbol_map_covers_both_platforms() {
        let map = BTreeMap::from([(0x21, 1), (0x23, 4)]);
        let data = run(&[], &CmapPolicy::Symbol(map));
        let font = Sfnt::parse(&data, 0).unwrap();
        let table = font.table(*b"cmap").unwrap();
        assert_eq!(table[20..36], words(&[6, 16, 0, 0x21, 3, 1, 0, 4]));
        assert_eq!(u16_at(table, 36), Some(4));
        assert!(CmapPolicy::Symbol(BTreeMap::new()) != CmapPolicy::Drop);
        run(&[], &CmapPolicy::Symbol(BTreeMap::new()));
        run(&[], &CmapPolicy::Unicode(BTreeMap::new()));
    }

    #[test]
    fn large_fonts_get_long_offsets() {
        let glyf = vec![1_u8; 200_000];
        let loca: Vec<u8> = [0_u32, 100_000, 200_000]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect();
        let outlines = Outlines {
            glyf: &glyf,
            loca: &loca,
            has_long_offsets: true,
            count: 2,
        };
        let kept = outlines.closure(&BTreeSet::from([1])).unwrap();
        let (new_glyf, new_loca, format) = outlines.write(&kept, 2).unwrap();
        assert_eq!(
            (new_glyf, new_loca, format),
            (glyf.clone(), loca.clone(), 1)
        );
    }

    #[test]
    fn overlapping_glyphs_cannot_blow_up_the_output() {
        let glyf = vec![0_u8; 1000];
        // Every even glyph covers the same half of the table.
        let loca: Vec<u8> = (0..=100_u32)
            .flat_map(|i| (i % 2 * 500).to_be_bytes())
            .collect();
        let outlines = Outlines {
            glyf: &glyf,
            loca: &loca,
            has_long_offsets: true,
            count: 100,
        };
        assert!(matches!(
            outlines.closure(&(0..100).collect()),
            Err(FontError::LimitExceeded)
        ));
    }

    #[test]
    fn damaged_fonts_do_not_panic() {
        let font = test_font();
        let glyphs = (0..7).collect();
        for cut in 0..font.len() {
            let _ = subset_truetype_with(&font[..cut], 0, &glyphs, &CmapPolicy::Drop);
        }
        for index in 0..font.len() {
            for value in [0, 0x7F, 0xFF] {
                let mut font = font.clone();
                font[index] = value;
                let _ = subset_truetype_with(&font, 0, &glyphs, &CmapPolicy::Keep);
            }
        }
    }
}
