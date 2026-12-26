//! Reads sfnt font files, damaged ones included, and rebuilds the tables outlines depend on.
//!
//! Fonts inside PDF files often lack tables, or carry tables that are cut short or contradict each
//! other. The reader keeps every table it can locate and repairs only `head`, `maxp`, `loca`,
//! `hhea`, `hmtx`, and `cmap`, which decide whether glyphs can be drawn, measured, and found.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use read_fonts::model::{Blob, TableFunction};
use read_fonts::ps::cff::CffFontRef;
use read_fonts::types::Tag;

use crate::FontError;

/// The most bytes a WOFF file may unpack to; the largest CJK fonts stay far below it.
const MAX_UNPACKED: u64 = 128 << 20;
/// The glyph count of an sfnt font is a 16-bit number.
const MAX_GLYPHS: usize = 0xFFFF;
/// How far into the data to look for a CFF header behind stray bytes.
const CFF_SEARCH: usize = 1024;
/// The most zero bytes added behind a `cmap` whose subtables claim more data than there is.
const MAX_CMAP_PADDING: usize = 1 << 20;
/// Cap on DP states when aligning scanned `glyf` outlines to glyph IDs (500 KiB bitset).
const MAX_ALIGN_STATES: usize = 4_000_000;

const HEAD_LEN: usize = 54;
const HHEA_LEN: usize = 36;

const HEAD_UNITS_PER_EM: usize = 18;
const HEAD_LOCA_FORMAT: usize = 50;
const HHEA_LONG_METRICS: usize = 34;
const MAXP_GLYPHS: usize = 4;

pub(crate) fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes(bytes.try_into().ok()?))
}

pub(crate) fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn i16_at(data: &[u8], at: usize) -> Option<i16> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(i16::from_be_bytes(bytes.try_into().ok()?))
}

/// Overwrites the bytes at `at`; does nothing where they would not fit.
fn put(data: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(target) = at
        .checked_add(bytes.len())
        .and_then(|end| data.get_mut(at..end))
    {
        target.copy_from_slice(bytes);
    }
}

/// A run of bytes inside a shared buffer.
#[derive(Clone)]
pub(crate) struct SharedSlice {
    data: Arc<[u8]>,
    range: Range<usize>,
}

impl SharedSlice {
    pub(crate) fn new(data: Arc<[u8]>, range: Range<usize>) -> Self {
        Self { data, range }
    }
}

impl AsRef<[u8]> for SharedSlice {
    fn as_ref(&self) -> &[u8] {
        self.data.get(self.range.clone()).unwrap_or_default()
    }
}

impl From<Vec<u8>> for SharedSlice {
    fn from(bytes: Vec<u8>) -> Self {
        let range = 0..bytes.len();
        Self::new(bytes.into(), range)
    }
}

impl From<SharedSlice> for Blob {
    fn from(slice: SharedSlice) -> Self {
        Self::Shared(Arc::new(slice))
    }
}

/// Unpacks WOFF and WOFF2 data; returns `None` for any other format.
pub(crate) fn unpack_woff(data: &[u8]) -> Result<Option<Vec<u8>>, FontError> {
    let is_woff2 = data.starts_with(b"wOF2");
    if !is_woff2 && !data.starts_with(b"wOFF") {
        return Ok(None);
    }
    let mut unpacked = u64::from(u32_at(data, 16).unwrap_or(0));
    if !is_woff2 {
        // The decoder reserves the length each directory entry claims, so add those up as well.
        let tables = usize::from(u16_at(data, 12).unwrap_or(0));
        let claimed: u64 = (0..tables)
            .filter_map(|index| u32_at(data, 44 + index * 20 + 12))
            .map(u64::from)
            .sum();
        unpacked = unpacked.max(claimed);
    }
    if unpacked > MAX_UNPACKED {
        return Err(FontError::LimitExceeded);
    }
    let result = if is_woff2 {
        wuff::decompress_woff2(data)
    } else {
        wuff::decompress_woff1(data)
    };
    result
        .map(Some)
        .map_err(|_| FontError::Corrupt("unreadable WOFF data"))
}

/// Returns where a bare CFF font begins; some files put stray bytes in front of the header.
pub(crate) fn find_cff(data: &[u8]) -> Option<usize> {
    (0..data.len().min(CFF_SEARCH)).find(|&at| {
        let tail = data.get(at..).unwrap_or_default();
        matches!(tail, [1, _, 4..=32, 1..=4, ..]) && CffFontRef::new_cff(tail, 0, None).is_ok()
    })
}

/// Returns whether `data` holds an sfnt font or a collection of them, even under an unknown tag.
pub(crate) fn is_sfnt(data: &[u8]) -> bool {
    const TAGS: [[u8; 4]; 6] = [
        [0, 1, 0, 0],
        [0, 2, 0, 0],
        *b"OTTO",
        *b"true",
        *b"typ1",
        *b"ttcf",
    ];
    if TAGS.iter().any(|tag| data.starts_with(tag)) {
        return true;
    }
    let tables = usize::from(u16_at(data, 4).unwrap_or(0));
    (0..tables.min(64)).any(|index| {
        let at = 12 + index * 16;
        matches!(
            data.get(at..at + 4),
            Some(b"glyf" | b"CFF " | b"CFF2" | b"head")
        )
    })
}

/// The tables of one sfnt font, repaired where glyphs depend on it.
pub(crate) struct Sfnt {
    tables: BTreeMap<[u8; 4], SharedSlice>,
}

impl Sfnt {
    /// Reads font `index` of `data`, which must not be WOFF.
    pub(crate) fn read(data: &Arc<[u8]>, index: u32) -> Result<Self, FontError> {
        let mut start = 0;
        if data.starts_with(b"ttcf") {
            if index >= u32_at(data, 8).unwrap_or(0) {
                return Err(FontError::Corrupt("no font with this index"));
            }
            start = usize::try_from(index)
                .ok()
                .and_then(|index| index.checked_mul(4)?.checked_add(12))
                .and_then(|at| u32_at(data, at))
                .and_then(|offset| usize::try_from(offset).ok())
                .ok_or(FontError::Corrupt("truncated font collection"))?;
        } else if index != 0 {
            return Err(FontError::Corrupt("no font with this index"));
        }
        let mut tables = BTreeMap::new();
        for entry in 0..usize::from(u16_at(data, start.saturating_add(4)).unwrap_or(0)) {
            let at = start.saturating_add(12 + entry * 16);
            let Some(record) = data.get(at..at.saturating_add(16)) else {
                break;
            };
            let [a, b, c, d, ..] = *record else { break };
            let offset = u32_at(record, 8).and_then(|offset| usize::try_from(offset).ok());
            let length = u32_at(record, 12).and_then(|length| usize::try_from(length).ok());
            let (Some(offset), Some(length)) = (offset, length) else {
                continue;
            };
            if offset > data.len() {
                continue;
            }
            // A table that runs past the end of the file still has a usable beginning.
            let range = offset..offset.saturating_add(length).min(data.len());
            tables
                .entry([a, b, c, d])
                .or_insert_with(|| SharedSlice::new(Arc::clone(data), range));
        }
        let mut font = Self { tables };
        let drawable: [&[u8; 4]; 7] = [
            b"glyf", b"CFF ", b"CFF2", b"sbix", b"CBDT", b"EBDT", b"SVG ",
        ];
        if !drawable.into_iter().any(|tag| font.has(tag)) {
            return Err(FontError::Corrupt("font has no glyph data"));
        }
        font.repair_head();
        font.repair_glyph_count();
        font.repair_metrics();
        font.repair_cmap();
        Ok(font)
    }

    pub(crate) fn has(&self, tag: &[u8; 4]) -> bool {
        self.tables.contains_key(tag)
    }

    /// Returns the bytes of a table, empty if the font does not have it.
    pub(crate) fn table(&self, tag: &[u8; 4]) -> &[u8] {
        self.tables.get(tag).map(AsRef::as_ref).unwrap_or_default()
    }

    /// Hands the tables to `read-fonts`.
    pub(crate) fn table_function(self: &Arc<Self>) -> TableFunction {
        let font = Arc::clone(self);
        TableFunction::new(Arc::new(move |tag: Tag| {
            font.tables.get(&tag.to_be_bytes()).cloned().map(Blob::from)
        }))
    }

    /// Writes the tables as a font file of their own.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        // The signature covered the original file.
        let tables: Vec<(&[u8; 4], &[u8])> = self
            .tables
            .iter()
            .filter(|(tag, _)| *tag != b"DSIG")
            .map(|(tag, table)| (tag, table.as_ref()))
            .collect();
        let count = u16::try_from(tables.len()).unwrap_or(u16::MAX);
        let tables = &tables[..usize::from(count)];
        let log2 = count.checked_ilog2().unwrap_or(0) as u16;
        let search_range = 16_u16.wrapping_shl(u32::from(log2));
        let mut out = Vec::new();
        out.extend(if self.has(b"glyf") {
            [0, 1, 0, 0]
        } else {
            *b"OTTO"
        });
        for value in [
            count,
            search_range,
            log2,
            count.wrapping_mul(16).wrapping_sub(search_range),
        ] {
            out.extend(value.to_be_bytes());
        }
        let mut offset = 12 + tables.len() * 16;
        let mut body = Vec::new();
        let mut adjustment_at = None;
        for (tag, table) in tables {
            let mut table = table.to_vec();
            let length = table.len();
            if *tag == b"head" {
                put(&mut table, 8, &[0; 4]);
                adjustment_at = Some(offset + 8);
            }
            table.resize(length.next_multiple_of(4), 0);
            out.extend(*tag);
            out.extend(checksum(&table).to_be_bytes());
            out.extend(u32::try_from(offset).unwrap_or(u32::MAX).to_be_bytes());
            out.extend(u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes());
            offset += table.len();
            body.extend(table);
        }
        out.extend(body);
        if let Some(at) = adjustment_at {
            // The constant is defined by the description of `head.checksumAdjustment`.
            let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(checksum(&out));
            put(&mut out, at, &adjustment.to_be_bytes());
        }
        out
    }

    fn set(&mut self, tag: &[u8; 4], bytes: Vec<u8>) {
        self.tables.insert(*tag, bytes.into());
    }

    fn glyph_count(&self) -> usize {
        usize::from(u16_at(self.table(b"maxp"), MAXP_GLYPHS).unwrap_or(0))
    }

    fn has_long_offsets(&self) -> bool {
        u16_at(self.table(b"head"), HEAD_LOCA_FORMAT).unwrap_or(0) != 0
    }

    fn repair_head(&mut self) {
        let old = self.table(b"head");
        let units = u16_at(old, HEAD_UNITS_PER_EM).unwrap_or(0);
        if old.len() >= HEAD_LEN && units != 0 {
            return;
        }
        let mut head = old.to_vec();
        head.resize(head.len().max(HEAD_LEN), 0);
        if old.is_empty() {
            put(&mut head, 0, &[0, 1, 0, 0]);
            put(&mut head, 12, &0x5F0F_3CF5_u32.to_be_bytes());
        }
        if units == 0 {
            let usual: u16 = if self.has(b"glyf") { 2048 } else { 1000 };
            put(&mut head, HEAD_UNITS_PER_EM, &usual.to_be_bytes());
        }
        self.set(b"head", head);
    }

    /// Makes `maxp`, `loca`, and the offset format in `head` agree with the glyph data.
    fn repair_glyph_count(&mut self) {
        let declared = self.glyph_count();
        let count = if self.has(b"glyf") {
            self.repair_loca(declared)
        } else if declared == 0 {
            let cff = CffFontRef::new_cff(self.table(b"CFF "), 0, None)
                .or_else(|_| CffFontRef::new_cff2(self.table(b"CFF2"), None));
            cff.map_or(0, |cff| usize::try_from(cff.num_glyphs()).unwrap_or(0))
        } else {
            declared
        };
        if count == declared {
            return;
        }
        let mut maxp = self.table(b"maxp").to_vec();
        if maxp.len() < 6 {
            maxp = vec![0, 0, 0x50, 0, 0, 0];
        }
        let count = u16::try_from(count).unwrap_or(u16::MAX);
        put(&mut maxp, MAXP_GLYPHS, &count.to_be_bytes());
        self.set(b"maxp", maxp);
    }

    /// Picks the offset format that fits `loca`, or rebuilds the table; returns the glyph count.
    fn repair_loca(&mut self, declared: usize) -> usize {
        /// Below this share of ascending offsets, the table is noise.
        const USABLE: f32 = 0.75;
        let stated = self.has_long_offsets();
        let fit =
            |is_long| LocaFit::new(self.table(b"loca"), is_long, declared, self.table(b"glyf"));
        let (stated_fit, other_fit) = (fit(stated), fit(!stated));
        let (is_long, best) = if other_fit.coverage > stated_fit.coverage {
            (!stated, other_fit)
        } else {
            (stated, stated_fit)
        };
        let mut offsets = Vec::new();
        if best.ascending < USABLE {
            offsets = scan_glyphs(self.table(b"glyf"));
        }
        // A lone offset is the end of the data: no glyph was found, so leave things alone.
        if offsets.len() < 2 {
            if is_long != stated {
                self.set_long_offsets(is_long);
            }
            return if declared > 0 {
                declared
            } else {
                best.glyphs.min(MAX_GLYPHS)
            };
        }
        let hmtx_count = if declared == 0 {
            let hmtx = self.table(b"hmtx");
            u16_at(self.table(b"hhea"), HHEA_LONG_METRICS)
                .map(usize::from)
                .filter(|&long| long > 0 && hmtx.len() >= long * 4)
                .map_or(0, |long| long + (hmtx.len() - long * 4) / 2)
        } else {
            0
        };
        let count = declared
            .max(hmtx_count)
            .max(offsets.len() - 1)
            .min(MAX_GLYPHS);
        let aligned = self.align_glyphs(&offsets, count);
        let loca = aligned
            .into_iter()
            .flat_map(|offset| u32::try_from(offset).unwrap_or(u32::MAX).to_be_bytes())
            .collect();
        self.set(b"loca", loca);
        self.set_long_offsets(true);
        count
    }

    /// Places `offsets` (the non-empty outlines found in `glyf`) onto `count` glyph IDs, inserting
    /// zero-length entries where `hmtx` and `cmap` indicate empty glyphs.
    fn align_glyphs(&self, offsets: &[usize], count: usize) -> Vec<usize> {
        let present = offsets.len().saturating_sub(1);
        let count = count.max(present);
        let empties = count - present;
        if empties == 0 {
            return offsets.to_vec();
        }
        let metrics = self.hmtx_metrics(count);
        let hints = self.cmap_hints(count);
        let has_hmtx = metrics.iter().any(Option::is_some);
        let has_cmap = hints.iter().any(|&hint| hint != CmapHint::None);
        if !has_hmtx && !has_cmap {
            let end = offsets.last().copied().unwrap_or(0);
            return (0..=count)
                .map(|glyph| offsets.get(glyph).copied().unwrap_or(end))
                .collect();
        }
        let glyf = self.table(b"glyf");
        let x_mins: Vec<i16> = offsets[..present]
            .iter()
            .map(|&start| i16_at(glyf, start.saturating_add(2)).unwrap_or(0))
            .collect();
        let empty_score = |glyph: usize| -> i64 {
            let mut score = 0_i64;
            if let Some((advance, lsb)) = metrics[glyph] {
                if lsb == 0 {
                    score += 20;
                    if advance == Some(0) {
                        score += 10;
                    }
                } else {
                    score -= 100;
                }
            }
            match hints[glyph] {
                CmapHint::Blank => score += 50,
                CmapHint::Visible => score -= 40,
                CmapHint::None => {}
            }
            if glyph == 0 {
                score += 5;
            }
            score
        };
        let present_score = |glyph: usize, x_min: i16| -> i64 {
            let mut score = 0_i64;
            if let Some((_, lsb)) = metrics[glyph] {
                if lsb == x_min {
                    score += if x_min != 0 { 100 } else { 20 };
                } else {
                    score -= 80;
                }
            }
            match hints[glyph] {
                CmapHint::Visible => score += 30,
                CmapHint::Blank => score -= 50,
                CmapHint::None => {}
            }
            score
        };
        let is_present = if (present + 1)
            .checked_mul(empties + 1)
            .is_some_and(|states| states <= MAX_ALIGN_STATES)
        {
            align_dp(present, empties, &x_mins, &empty_score, &present_score)
        } else {
            align_greedy(present, empties, &x_mins, &empty_score, &present_score)
        };
        place_offsets(offsets, &is_present)
    }

    /// Reads `(advance, lsb)` per glyph from the raw `hhea` and `hmtx` tables.
    fn hmtx_metrics(&self, count: usize) -> Vec<Option<(Option<u16>, i16)>> {
        let hmtx = self.table(b"hmtx");
        let full = hmtx.len() / 4;
        if full == 0 {
            return vec![None; count];
        }
        let long = u16_at(self.table(b"hhea"), HHEA_LONG_METRICS)
            .map(usize::from)
            .filter(|&long| long > 0)
            .unwrap_or(full)
            .min(full)
            .min(count);
        let last_advance = long.checked_sub(1).and_then(|last| u16_at(hmtx, last * 4));
        (0..count)
            .map(|glyph| {
                if glyph < long {
                    let advance = u16_at(hmtx, glyph * 4);
                    let lsb = i16_at(hmtx, glyph * 4 + 2)?;
                    Some((advance, lsb))
                } else {
                    let lsb = i16_at(hmtx, long * 4 + (glyph - long) * 2)?;
                    Some((last_advance, lsb))
                }
            })
            .collect()
    }

    /// Reads Unicode `cmap` subtables to see which glyph IDs belong to blank or visible characters.
    fn cmap_hints(&self, count: usize) -> Vec<CmapHint> {
        let mut hints = vec![CmapHint::None; count];
        let cmap = self.table(b"cmap");
        let Some(records) = u16_at(cmap, 2).map(usize::from) else {
            return hints;
        };
        let records = records.min(cmap.len().saturating_sub(4) / 8).min(64);
        for record in 0..records {
            let at = 4 + record * 8;
            let (Some(platform), Some(encoding), Some(offset)) = (
                u16_at(cmap, at),
                u16_at(cmap, at + 2),
                u32_at(cmap, at + 4).and_then(|offset| usize::try_from(offset).ok()),
            ) else {
                continue;
            };
            let is_unicode = platform == 0 || (platform == 3 && matches!(encoding, 1 | 10));
            if !is_unicode {
                continue;
            }
            let Some(subtable) = cmap.get(offset..) else {
                continue;
            };
            match u16_at(subtable, 0) {
                Some(4) => read_cmap_format4(subtable, &mut hints),
                Some(12) => read_cmap_format12(subtable, &mut hints),
                _ => {}
            }
        }
        hints
    }

    fn set_long_offsets(&mut self, is_long: bool) {
        let mut head = self.table(b"head").to_vec();
        put(
            &mut head,
            HEAD_LOCA_FORMAT,
            &u16::from(is_long).to_be_bytes(),
        );
        self.set(b"head", head);
    }

    /// Makes `hhea` and `hmtx` cover every glyph.
    ///
    /// `TrueType` outlines are placed by their side bearing, so a bearing that is missing has to be
    /// the left edge of the glyph, or the glyph would move.
    fn repair_metrics(&mut self) {
        let glyphs = self.glyph_count();
        let hhea = self.table(b"hhea");
        let hmtx = self.table(b"hmtx");
        let full = hmtx.len() / 4;
        let stated = u16_at(hhea, HHEA_LONG_METRICS)
            .map(usize::from)
            .filter(|&long| long > 0);
        let long = stated.unwrap_or(full).min(glyphs);
        if stated.is_some() && hmtx.len() >= long * 4 + (glyphs - long) * 2 {
            return;
        }
        let outlines = self.has(b"glyf");
        if glyphs == 0 || (full == 0 && !outlines) {
            // Charstrings state their own widths.
            self.tables.remove(b"hmtx");
            return;
        }
        let long = long.min(full);
        let mut count = long;
        if outlines {
            let units = u16_at(self.table(b"head"), HEAD_UNITS_PER_EM).unwrap_or(0);
            let last = long.checked_sub(1).and_then(|last| u16_at(hmtx, last * 4));
            let mut rebuilt = Vec::with_capacity(glyphs * 4);
            for glyph in 0..glyphs {
                let edges = self.glyph_edges(glyph);
                let advance = if glyph < long {
                    u16_at(hmtx, glyph * 4)
                } else {
                    last
                };
                let bearing = if glyph < long {
                    i16_at(hmtx, glyph * 4 + 2)
                } else {
                    i16_at(hmtx, long * 4 + (glyph - long) * 2)
                };
                // With no width at all, leave the same space on both sides.
                let advance = advance.unwrap_or_else(|| match edges {
                    Some((left, right)) => {
                        u16::try_from(i32::from(left) + i32::from(right)).unwrap_or(0)
                    }
                    None => units / 4,
                });
                let bearing = bearing.or(edges.map(|edges| edges.0)).unwrap_or(0);
                rebuilt.extend(advance.to_be_bytes());
                rebuilt.extend(bearing.to_be_bytes());
            }
            count = glyphs;
            self.set(b"hmtx", rebuilt);
        }
        // Ascender and descender stay zero when unknown, so that readers look elsewhere for them.
        let mut hhea = self.table(b"hhea").to_vec();
        if hhea.is_empty() {
            hhea.extend([0, 1, 0, 0]);
        }
        hhea.resize(hhea.len().max(HHEA_LEN), 0);
        let count = u16::try_from(count).unwrap_or(u16::MAX);
        put(&mut hhea, HHEA_LONG_METRICS, &count.to_be_bytes());
        self.set(b"hhea", hhea);
    }

    /// Returns the left and right edge of a `TrueType` glyph from its header.
    fn glyph_edges(&self, glyph: usize) -> Option<(i16, i16)> {
        let loca = self.table(b"loca");
        let is_long = self.has_long_offsets();
        let start = loca_offset(loca, is_long, glyph)?;
        let end = loca_offset(loca, is_long, glyph + 1)?;
        let header = self.table(b"glyf").get(start..end)?;
        Some((i16_at(header, 2)?, i16_at(header, 6)?))
    }

    /// Lets readers get at subtables that claim more data than the table has.
    fn repair_cmap(&mut self) {
        let cmap = self.table(b"cmap");
        let Some(claimed) = u16_at(cmap, 2).map(usize::from) else {
            return;
        };
        let records = claimed.min((cmap.len() - 4) / 8);
        let needed = (0..records)
            .filter_map(|record| usize::try_from(u32_at(cmap, 4 + record * 8 + 4)?).ok())
            .filter_map(|offset| Some(offset + subtable_len(cmap.get(offset..)?)?))
            .max()
            .unwrap_or(0);
        if records == claimed && needed <= cmap.len() {
            return;
        }
        let mut repaired = cmap.to_vec();
        repaired.resize(needed.clamp(cmap.len(), cmap.len() + MAX_CMAP_PADDING), 0);
        put(
            &mut repaired,
            2,
            &u16::try_from(records).unwrap_or(u16::MAX).to_be_bytes(),
        );
        self.set(b"cmap", repaired);
    }
}

/// Returns the bytes a `cmap` subtable needs, without the glyph array of format 4.
fn subtable_len(subtable: &[u8]) -> Option<usize> {
    let groups = |at: usize, size: usize| {
        let count = usize::try_from(u32_at(subtable, at)?).ok()?;
        count.checked_mul(size)?.checked_add(at + 4)
    };
    let needed = match u16_at(subtable, 0)? {
        0 => Some(262),
        4 => Some(16 + usize::from(u16_at(subtable, 6)?) * 4),
        6 => Some(10 + usize::from(u16_at(subtable, 8)?) * 2),
        10 => groups(16, 2),
        12 | 13 => groups(12, 12),
        _ => None,
    };
    // Far more than the table could hold is a damaged count; padding would not help.
    needed.filter(|&needed| needed <= subtable.len().saturating_add(MAX_CMAP_PADDING))
}

fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0, |sum: u32, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

fn loca_offset(loca: &[u8], is_long: bool, index: usize) -> Option<usize> {
    if is_long {
        usize::try_from(u32_at(loca, index.checked_mul(4)?)?).ok()
    } else {
        Some(usize::from(u16_at(loca, index.checked_mul(2)?)?) * 2)
    }
}

/// How well a `loca` table reads in one of the two offset formats.
struct LocaFit {
    glyphs: usize,
    /// Ascending pairs as a share of all glyphs.
    coverage: f32,
    /// Ascending pairs as a share of the pairs present; zero if no glyph has data.
    ascending: f32,
}

impl LocaFit {
    fn new(loca: &[u8], is_long: bool, declared: usize, glyf: &[u8]) -> Self {
        let entries = loca.len() / if is_long { 4 } else { 2 };
        let present = entries.saturating_sub(1);
        let glyphs = if declared == 0 { present } else { declared };
        let pairs = glyphs.min(present);
        let mut ascending = 0_usize;
        let mut has_data = false;
        for glyph in 0..pairs {
            let (Some(start), Some(end)) = (
                loca_offset(loca, is_long, glyph),
                loca_offset(loca, is_long, glyph + 1),
            ) else {
                break;
            };
            if start <= end {
                ascending += 1;
                has_data |= start < end && end <= glyf.len();
            }
        }
        let share = |of: usize| {
            if has_data && of > 0 {
                ascending as f32 / of as f32
            } else {
                0.0
            }
        };
        Self {
            glyphs,
            coverage: share(glyphs),
            ascending: share(pairs),
        }
    }
}

/// Finds glyphs by reading `glyf` from its start; the last offset is where the glyphs end.
///
/// Glyphs without data leave no trace in `glyf`; [`Sfnt::repair_loca`] places them back onto their
/// glyph IDs using `hmtx` and `cmap`.
fn scan_glyphs(glyf: &[u8]) -> Vec<usize> {
    let mut offsets = Vec::new();
    let mut at = 0;
    while offsets.len() < MAX_GLYPHS {
        let Some(length) = glyf.get(at..).and_then(glyph_len) else {
            break;
        };
        offsets.push(at);
        at = (at + length).next_multiple_of(2);
        // Glyphs start at even offsets, most often at multiples of four after zero bytes.
        if at % 4 != 0 && u16_at(glyf, at) == Some(0) {
            at += 2;
        }
    }
    offsets.push(at.min(glyf.len()));
    offsets
}

/// Returns the length of the `TrueType` glyph at the start of `data`.
fn glyph_len(data: &[u8]) -> Option<usize> {
    let contours = i16_at(data, 0)?;
    let length = match usize::try_from(contours) {
        Ok(0) => 10,
        Ok(contours) => {
            let points = usize::from(u16_at(data, 10 + (contours - 1) * 2)?) + 1;
            let instructions_at = 10 + contours * 2;
            let mut at = instructions_at + 2 + usize::from(u16_at(data, instructions_at)?);
            let mut coordinates = 0;
            let mut remaining = points;
            while remaining > 0 {
                let flags = *data.get(at)?;
                at += 1;
                let mut run = 1;
                if flags & 0x08 != 0 {
                    run += usize::from(*data.get(at)?);
                    at += 1;
                }
                let run = run.min(remaining);
                remaining -= run;
                // A coordinate takes one byte, none if it repeats, or else two.
                for (short, same) in [(0x02, 0x10), (0x04, 0x20)] {
                    coordinates += run
                        * match (flags & short != 0, flags & same != 0) {
                            (true, _) => 1,
                            (false, true) => 0,
                            (false, false) => 2,
                        };
                }
            }
            at + coordinates
        }
        Err(_) => composite_len(data)?,
    };
    (length <= data.len()).then_some(length)
}

fn composite_len(data: &[u8]) -> Option<usize> {
    let mut at = 10;
    loop {
        let flags = u16_at(data, at)?;
        at += 4;
        at += if flags & 0x0001 != 0 { 4 } else { 2 };
        at += if flags & 0x0008 != 0 {
            2
        } else if flags & 0x0040 != 0 {
            4
        } else if flags & 0x0080 != 0 {
            8
        } else {
            0
        };
        if flags & 0x0020 == 0 {
            if flags & 0x0100 != 0 {
                at += 2 + usize::from(u16_at(data, at)?);
            }
            return Some(at);
        }
    }
}

/// Whether Unicode `cmap` subtables map a glyph ID to blank or visible characters.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CmapHint {
    None,
    Blank,
    Visible,
}

fn mark_cmap_hint(hints: &mut [CmapHint], code: u32, glyph: usize) {
    if glyph == 0 || glyph >= hints.len() {
        return;
    }
    let is_blank = char::from_u32(code).is_some_and(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '\u{00AD}' | '\u{200B}'..='\u{200F}' | '\u{FEFF}')
    });
    if is_blank {
        if hints[glyph] == CmapHint::None {
            hints[glyph] = CmapHint::Blank;
        }
    } else {
        hints[glyph] = CmapHint::Visible;
    }
}

fn read_cmap_format4(subtable: &[u8], hints: &mut [CmapHint]) {
    let Some(seg_count) = u16_at(subtable, 6).map(|count| usize::from(count) / 2) else {
        return;
    };
    let end_base = 14_usize;
    let Some(start_base) = end_base.checked_add(seg_count * 2 + 2) else {
        return;
    };
    let Some(delta_base) = start_base.checked_add(seg_count * 2) else {
        return;
    };
    let Some(range_base) = delta_base.checked_add(seg_count * 2) else {
        return;
    };
    let mut budget = MAX_GLYPHS;
    for seg in 0..seg_count {
        let (Some(end), Some(start), Some(delta), Some(range_offset)) = (
            u16_at(subtable, end_base + seg * 2),
            u16_at(subtable, start_base + seg * 2),
            u16_at(subtable, delta_base + seg * 2),
            u16_at(subtable, range_base + seg * 2),
        ) else {
            break;
        };
        if start > end || start == 0xFFFF {
            continue;
        }
        let range_pos = range_base + seg * 2;
        for code in start..=end {
            if budget == 0 {
                return;
            }
            budget -= 1;
            let glyph = if range_offset == 0 {
                usize::from(code.wrapping_add(delta))
            } else {
                let offset = range_pos
                    .saturating_add(usize::from(range_offset))
                    .saturating_add(usize::from(code - start) * 2);
                let raw = u16_at(subtable, offset).unwrap_or(0);
                if raw == 0 {
                    0
                } else {
                    usize::from(raw.wrapping_add(delta))
                }
            };
            mark_cmap_hint(hints, u32::from(code), glyph);
        }
    }
}

fn read_cmap_format12(subtable: &[u8], hints: &mut [CmapHint]) {
    let Some(groups) = u32_at(subtable, 12).and_then(|count| usize::try_from(count).ok()) else {
        return;
    };
    let mut budget = MAX_GLYPHS;
    for group in 0..groups.min(MAX_GLYPHS) {
        let at = 16 + group * 12;
        let (Some(start), Some(end), Some(start_glyph)) = (
            u32_at(subtable, at),
            u32_at(subtable, at + 4),
            u32_at(subtable, at + 8),
        ) else {
            break;
        };
        if start > end {
            continue;
        }
        let Ok(start_glyph) = usize::try_from(start_glyph) else {
            continue;
        };
        if start_glyph >= hints.len() {
            continue;
        }
        let max_steps =
            (hints.len() - start_glyph - 1).min(usize::try_from(end - start).unwrap_or(usize::MAX));
        for step in 0..=max_steps {
            if budget == 0 {
                return;
            }
            budget -= 1;
            mark_cmap_hint(hints, start + step as u32, start_glyph + step);
        }
    }
}

/// Optimal alignment of `present` non-empty glyphs into `present + empties` glyph IDs.
fn align_dp(
    present: usize,
    empties: usize,
    x_mins: &[i16],
    empty_score: &impl Fn(usize) -> i64,
    present_score: &impl Fn(usize, i16) -> i64,
) -> Vec<bool> {
    let count = present + empties;
    let stride = empties + 1;
    let mut chose_empty = vec![0_u8; ((present + 1) * stride).div_ceil(8)];
    let mut prev = vec![0_i64; stride];
    let mut curr = vec![0_i64; stride];
    for e in 1..=empties {
        curr[e] = curr[e - 1] + empty_score(e - 1);
        chose_empty[e / 8] |= 1 << (e % 8);
    }
    for j in 1..=present {
        std::mem::swap(&mut prev, &mut curr);
        curr[0] = prev[0] + present_score(j - 1, x_mins[j - 1]);
        let row_base = j * stride;
        for e in 1..=empties {
            let glyph = j + e - 1;
            let from_present = prev[e] + present_score(glyph, x_mins[j - 1]);
            let from_empty = curr[e - 1] + empty_score(glyph);
            if from_empty >= from_present {
                curr[e] = from_empty;
                let bit = row_base + e;
                chose_empty[bit / 8] |= 1 << (bit % 8);
            } else {
                curr[e] = from_present;
            }
        }
    }
    let mut is_present = vec![false; count];
    let (mut j, mut e) = (present, empties);
    while j > 0 || e > 0 {
        let glyph = j + e - 1;
        let bit = j * stride + e;
        if (chose_empty[bit / 8] & (1 << (bit % 8))) != 0 {
            e -= 1;
        } else {
            is_present[glyph] = true;
            j -= 1;
        }
    }
    is_present
}

/// Linear-time fallback alignment when the DP table would exceed [`MAX_ALIGN_STATES`].
fn align_greedy(
    present: usize,
    empties: usize,
    x_mins: &[i16],
    empty_score: &impl Fn(usize) -> i64,
    present_score: &impl Fn(usize, i16) -> i64,
) -> Vec<bool> {
    let count = present + empties;
    let mut is_present = vec![false; count];
    let (mut j, mut e) = (0_usize, 0_usize);
    for (glyph, slot) in is_present.iter_mut().enumerate() {
        if j == present {
            e += 1;
        } else if e == empties {
            *slot = true;
            j += 1;
        } else if empty_score(glyph) > present_score(glyph, x_mins[j]) {
            e += 1;
        } else {
            *slot = true;
            j += 1;
        }
    }
    is_present
}

/// Expands scanned non-empty `offsets` into `loca` offsets with zero-length ranges for empty slots.
fn place_offsets(offsets: &[usize], is_present: &[bool]) -> Vec<usize> {
    let mut placed = Vec::with_capacity(is_present.len() + 1);
    let mut scanned = 0_usize;
    for &present in is_present {
        placed.push(offsets[scanned]);
        if present {
            scanned += 1;
        }
    }
    placed.push(offsets[scanned]);
    placed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestFont;

    fn pack_woff1(sfnt: &[u8]) -> Vec<u8> {
        let num_tables = usize::from(u16_at(sfnt, 4).expect("sfnt numTables"));
        let mut entries = Vec::with_capacity(num_tables);
        let mut total_sfnt_size = 12 + num_tables * 16;

        for idx in 0..num_tables {
            let rec = 12 + idx * 16;
            let tag: [u8; 4] = sfnt[rec..rec + 4].try_into().expect("4-byte tag");
            let orig_checksum = u32_at(sfnt, rec + 4).expect("table checksum");
            let offset = u32_at(sfnt, rec + 8).expect("table offset") as usize;
            let orig_len = u32_at(sfnt, rec + 12).expect("table length") as usize;
            let raw = &sfnt[offset..offset + orig_len];
            let compressed = miniz_oxide::deflate::compress_to_vec_zlib(raw, 6);
            let payload = if compressed.len() < raw.len() {
                compressed
            } else {
                raw.to_vec()
            };
            total_sfnt_size += orig_len.next_multiple_of(4);
            entries.push((tag, orig_checksum, orig_len, payload));
        }

        let dir_end = 44 + num_tables * 20;
        let mut body = Vec::new();
        let mut dir = Vec::with_capacity(num_tables * 20);
        for (tag, orig_checksum, orig_len, payload) in entries {
            let woff_offset = dir_end + body.len();
            let comp_len = payload.len();
            body.extend_from_slice(&payload);
            body.resize(body.len().next_multiple_of(4), 0);

            dir.extend_from_slice(&tag);
            dir.extend_from_slice(&(woff_offset as u32).to_be_bytes());
            dir.extend_from_slice(&(comp_len as u32).to_be_bytes());
            dir.extend_from_slice(&(orig_len as u32).to_be_bytes());
            dir.extend_from_slice(&orig_checksum.to_be_bytes());
        }

        let total_woff_len = dir_end + body.len();
        let mut woff = Vec::with_capacity(total_woff_len);
        woff.extend_from_slice(b"wOFF");
        woff.extend_from_slice(&sfnt[..4]);
        woff.extend_from_slice(&(total_woff_len as u32).to_be_bytes());
        woff.extend_from_slice(&(num_tables as u16).to_be_bytes());
        woff.extend_from_slice(&0_u16.to_be_bytes());
        woff.extend_from_slice(&(total_sfnt_size as u32).to_be_bytes());
        woff.extend_from_slice(&1_u16.to_be_bytes());
        woff.extend_from_slice(&0_u16.to_be_bytes());
        woff.extend_from_slice(&[0_u8; 20]);
        assert_eq!(woff.len(), 44);
        woff.extend_from_slice(&dir);
        woff.extend_from_slice(&body);
        woff
    }

    #[test]
    fn woff1_unpacks_compressed_and_stored_tables_and_enforces_size_limit() {
        let orig = TestFont::squares("WoffOne", "AB").build();
        assert_eq!(unpack_woff(&orig).expect("non-WOFF returns None"), None);

        let woff = pack_woff1(&orig);
        let unpacked = unpack_woff(&woff)
            .expect("valid WOFF1 unpacks")
            .expect("WOFF1 header recognized");
        let font = crate::Font::from_bytes(woff.clone().into(), 0).expect("Font loads WOFF1");
        let from_unpacked =
            crate::Font::from_bytes(unpacked.into(), 0).expect("unpacked sfnt loads");
        assert_eq!(font.name(), "WoffOne");
        assert_eq!(font.glyph_count(), 3);
        assert_eq!(
            font.outline(crate::GlyphId(2)),
            from_unpacked.outline(crate::GlyphId(2))
        );

        let mut oversized = woff;
        let huge = u32::try_from(MAX_UNPACKED + 4).expect("fits u32");
        oversized[16..20].copy_from_slice(&huge.to_be_bytes());
        assert!(matches!(
            unpack_woff(&oversized),
            Err(FontError::LimitExceeded)
        ));
    }
}
