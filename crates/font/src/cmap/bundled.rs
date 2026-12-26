//! Bundled predefined CJK `CMap` and `ToUnicode` resources, unpacked lazily on first use.
//!
//! Derived from `cmap-resources` (`BSD-3-Clause`); see `assets/LICENSE-CMAP`.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

use miniz_oxide::inflate::decompress_to_vec;

use super::{CMapSource, MAX_BLOCK};

const COMPRESSED_CMAPS: &[u8] = include_bytes!("../../assets/cmaps.deflate");

type CidRange = (u8, u32, u32, u32);
type BfRange = (u8, u32, u32, Vec<u8>);

struct Archive {
    blob: Box<[u8]>,
    body_start: usize,
    entries: Box<[(Box<str>, usize)]>,
}

static ARCHIVE: LazyLock<Option<Archive>> = LazyLock::new(|| {
    let blob = decompress_to_vec(COMPRESSED_CMAPS).ok()?.into_boxed_slice();
    let dir_bytes: [u8; 4] = blob.get(0..4)?.try_into().ok()?;
    let dir_len = usize::try_from(u32::from_le_bytes(dir_bytes)).ok()?;
    let body_start = 4_usize.checked_add(dir_len)?;
    if body_start > blob.len() {
        return None;
    }
    let mut reader = ByteReader::new(&blob, 4);
    let count = usize::from(reader.u16_le()?);
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let name_len = usize::from(reader.u8()?);
        let name = std::str::from_utf8(reader.bytes(name_len)?).ok()?;
        let off_bytes: [u8; 4] = reader.bytes(4)?.try_into().ok()?;
        let rel_offset = usize::try_from(u32::from_le_bytes(off_bytes)).ok()?;
        let abs_offset = body_start.checked_add(rel_offset)?;
        entries.push((Box::<str>::from(name), abs_offset));
    }
    Some(Archive {
        blob,
        body_start,
        entries: entries.into_boxed_slice(),
    })
});

/// A [`CMapSource`] containing all predefined PDF CJK `CMap` files and `Adobe-*-UCS2` maps.
///
/// The compressed archive is unpacked at most once per process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BundledCMaps;

impl CMapSource for BundledCMaps {
    fn cmap(&self, name: &str) -> Option<Cow<'_, [u8]>> {
        let archive = ARCHIVE.as_ref()?;
        let _ = archive.body_start;
        let idx = archive
            .entries
            .binary_search_by(|(entry_name, _)| (**entry_name).cmp(name))
            .ok()?;
        let (_, offset) = archive.entries.get(idx)?;
        decode_cmap(archive, name, *offset).map(Cow::Owned)
    }
}

struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    const fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    fn u8(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(byte)
    }

    fn u16_le(&mut self) -> Option<u16> {
        let bytes = self.bytes(2)?;
        Some(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn uvar(&mut self) -> Option<u64> {
        let mut out = 0_u64;
        let mut shift = 0;
        loop {
            let byte = self.u8()?;
            out |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }

    fn svar(&mut self) -> Option<i64> {
        let zz = self.uvar()?;
        Some(((zz >> 1) as i64) ^ -((zz & 1) as i64))
    }

    fn str(&mut self) -> Option<&'a str> {
        let len = usize::try_from(self.uvar()?).ok()?;
        std::str::from_utf8(self.bytes(len)?).ok()
    }
}

fn read_cid_ranges(reader: &mut ByteReader<'_>) -> Option<Vec<CidRange>> {
    let count = usize::try_from(reader.uvar()?).ok()?;
    let mut cids = Vec::with_capacity(count);
    let mut prev_code = 0_i64;
    let mut prev_cid = 0_i64;
    let mut prev_len = 0_u8;
    for _ in 0..count {
        let len = reader.u8()?;
        if len != prev_len {
            prev_code = 0;
            prev_len = len;
        }
        let low = u32::try_from(prev_code.checked_add(reader.svar()?)?).ok()?;
        let span = u32::try_from(reader.uvar()?).ok()?;
        let high = low.checked_add(span)?;
        let cid = u32::try_from(prev_cid.checked_add(reader.svar()?)?).ok()?;
        cids.push((len, low, high, cid));
        prev_code = i64::from(high);
        prev_cid = i64::from(cid) + i64::from(span);
    }
    Some(cids)
}

fn decode_base_cids(archive: &Archive, base_idx: u16) -> Option<Vec<CidRange>> {
    let (_, offset) = *archive.entries.get(usize::from(base_idx))?;
    let mut reader = ByteReader::new(&archive.blob, offset);
    let _ = (
        reader.str()?,
        reader.str()?,
        reader.svar()?,
        reader.u8()?,
        reader.str()?,
    );
    let cs_count = reader.uvar()?;
    for _ in 0..cs_count {
        let _ = (reader.u8()?, reader.uvar()?, reader.uvar()?);
    }
    let nd_count = reader.uvar()?;
    for _ in 0..nd_count {
        let _ = (reader.u8()?, reader.uvar()?, reader.uvar()?, reader.uvar()?);
    }
    if reader.u8()? != 0 {
        return None;
    }
    read_cid_ranges(&mut reader)
}

fn decode_cmap(archive: &Archive, name: &str, offset: usize) -> Option<Vec<u8>> {
    let mut reader = ByteReader::new(&archive.blob, offset);
    let registry = reader.str()?;
    let ordering = reader.str()?;
    let supplement = i32::try_from(reader.svar()?).ok()?;
    let wmode_raw = reader.u8()?;
    let wmode = (wmode_raw != 255).then_some(wmode_raw);
    let usecmap_raw = reader.str()?;
    let usecmap = (!usecmap_raw.is_empty()).then_some(usecmap_raw);

    let cs_count = usize::try_from(reader.uvar()?).ok()?;
    let mut codespaces = Vec::with_capacity(cs_count);
    for _ in 0..cs_count {
        let len = reader.u8()?;
        let low = u32::try_from(reader.uvar()?).ok()?;
        let span = u32::try_from(reader.uvar()?).ok()?;
        codespaces.push((len, low, low.checked_add(span)?));
    }

    let nd_count = usize::try_from(reader.uvar()?).ok()?;
    let mut notdefs = Vec::with_capacity(nd_count);
    for _ in 0..nd_count {
        let len = reader.u8()?;
        let low = u32::try_from(reader.uvar()?).ok()?;
        let span = u32::try_from(reader.uvar()?).ok()?;
        let cid = u32::try_from(reader.uvar()?).ok()?;
        notdefs.push((len, low, low.checked_add(span)?, cid));
    }

    let proj_mode = reader.u8()?;
    let mut proj_base = 0_u16;
    let mut proj_removed = Vec::new();
    if proj_mode != 0 {
        proj_base = reader.u16_le()?;
        let rem_count = usize::try_from(reader.uvar()?).ok()?;
        proj_removed.reserve(rem_count);
        let mut prev_code = 0_i64;
        let mut prev_len = 0_u8;
        for _ in 0..rem_count {
            let len = reader.u8()?;
            if len != prev_len {
                prev_code = 0;
                prev_len = len;
            }
            let low = u32::try_from(prev_code.checked_add(reader.svar()?)?).ok()?;
            let span = u32::try_from(reader.uvar()?).ok()?;
            let high = low.checked_add(span)?;
            proj_removed.push((len, low, high));
            prev_code = i64::from(high);
        }
    }

    let cids = read_cid_ranges(&mut reader)?;

    let bf_count = usize::try_from(reader.uvar()?).ok()?;
    let mut bfs = Vec::with_capacity(bf_count);
    let mut prev_bf_code = 0_i64;
    let mut prev_bf_unit = 0_i64;
    for _ in 0..bf_count {
        let len = reader.u8()?;
        let low = u32::try_from(prev_bf_code.checked_add(reader.svar()?)?).ok()?;
        let span = u32::try_from(reader.uvar()?).ok()?;
        let high = low.checked_add(span)?;
        let dst_len = usize::from(reader.u8()?);
        let dst = if dst_len == 2 {
            let unit = u16::try_from(prev_bf_unit.checked_add(reader.svar()?)?).ok()?;
            prev_bf_unit = i64::from(unit) + i64::from(span);
            unit.to_be_bytes().to_vec()
        } else {
            reader.bytes(dst_len)?.to_vec()
        };
        bfs.push((len, low, high, dst));
        prev_bf_code = i64::from(high);
    }

    let (final_cids, final_bfs) = if proj_mode == 0 {
        (cids, bfs)
    } else if proj_mode != 4 {
        let base_cids = decode_base_cids(archive, proj_base)?;
        let mut map = project_utf32_cids(&base_cids, proj_mode)?;
        for (len, low, high) in proj_removed {
            for code in low..=high {
                map.remove(&(len, code));
            }
        }
        for (len, low, high, cid) in cids {
            for step in 0..=(high - low) {
                map.insert((len, low + step), cid + step);
            }
        }
        (coalesce_cids(&map), bfs)
    } else {
        let base_cids = decode_base_cids(archive, proj_base)?;
        let mut map = project_utf32_to_unicode(&base_cids);
        for (len, low, high) in proj_removed {
            for code in low..=high {
                map.remove(&(len, code));
            }
        }
        for (len, low, high, dst) in bfs {
            for step in 0..=(high - low) {
                let mut cur = dst.clone();
                if cur.len() == 2 {
                    let unit = u16::from_be_bytes([cur[0], cur[1]]).wrapping_add(step as u16);
                    cur = unit.to_be_bytes().to_vec();
                } else if cur.len() == 4 {
                    let unit =
                        u32::from_be_bytes([cur[0], cur[1], cur[2], cur[3]]).wrapping_add(step);
                    cur = unit.to_be_bytes().to_vec();
                }
                map.insert((len, low + step), cur);
            }
        }
        (cids, coalesce_bfs(&map))
    };

    Some(render_postscript_cmap(
        name,
        registry,
        ordering,
        supplement,
        wmode,
        usecmap,
        &codespaces,
        &notdefs,
        &final_cids,
        &final_bfs,
    ))
}

fn project_utf32_cids(base_cids: &[CidRange], mode: u8) -> Option<BTreeMap<(u8, u32), u32>> {
    let mut out = BTreeMap::new();
    if mode == 5 {
        for &(len, low, high, cid) in base_cids {
            for step in 0..=(high - low) {
                out.insert((len, low + step), cid + step);
            }
        }
        return Some(out);
    }
    for &(_, low, high, cid) in base_cids {
        for step in 0..=(high - low) {
            let cp = low + step;
            let target_cid = cid + step;
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            match mode {
                1 => {
                    let mut buf = [0_u16; 2];
                    let units = ch.encode_utf16(&mut buf);
                    if let [u0] = *units {
                        out.insert((2, u32::from(u0)), target_cid);
                    } else if let [u0, u1] = *units {
                        let code = (u32::from(u0) << 16) | u32::from(u1);
                        out.insert((4, code), target_cid);
                    }
                }
                2 => {
                    let mut buf = [0_u8; 4];
                    let bytes = ch.encode_utf8(&mut buf).as_bytes();
                    let code = bytes
                        .iter()
                        .fold(0_u32, |acc, &byte| (acc << 8) | u32::from(byte));
                    let len = u8::try_from(bytes.len()).ok()?;
                    out.insert((len, code), target_cid);
                }
                3 => {
                    if cp <= 0xFFFF {
                        out.insert((2, cp), target_cid);
                    }
                }
                _ => return None,
            }
        }
    }
    Some(out)
}

fn project_utf32_to_unicode(base_cids: &[CidRange]) -> BTreeMap<(u8, u32), Vec<u8>> {
    let mut best_char: BTreeMap<u32, char> = BTreeMap::new();
    for &(_, low, high, cid) in base_cids {
        for step in 0..=(high - low) {
            let cp = low + step;
            let target_cid = cid + step;
            if target_cid > 0xFFFF {
                continue;
            }
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            let is_pua = ('\u{E000}'..='\u{F8FF}').contains(&ch);
            best_char
                .entry(target_cid)
                .and_modify(|prev| {
                    let prev_pua = ('\u{E000}'..='\u{F8FF}').contains(prev);
                    if (prev_pua && !is_pua) || (prev_pua == is_pua && ch < *prev) {
                        *prev = ch;
                    }
                })
                .or_insert(ch);
        }
    }
    let mut out = BTreeMap::new();
    for (cid, ch) in best_char {
        let mut buf = [0_u16; 2];
        let units = ch.encode_utf16(&mut buf);
        let mut bytes = Vec::with_capacity(units.len() * 2);
        for unit in units {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }
        out.insert((2, cid), bytes);
    }
    out
}

fn coalesce_cids(map: &BTreeMap<(u8, u32), u32>) -> Vec<CidRange> {
    let mut out: Vec<CidRange> = Vec::new();
    for (&(len, code), &cid) in map {
        if let Some(last) = out.last_mut()
            && last.0 == len
            && code == last.2 + 1
            && (code >> 8) == (last.1 >> 8)
            && cid == last.3 + (code - last.1)
        {
            last.2 = code;
        } else {
            out.push((len, code, code, cid));
        }
    }
    out
}

fn coalesce_bfs(map: &BTreeMap<(u8, u32), Vec<u8>>) -> Vec<BfRange> {
    let mut out: Vec<BfRange> = Vec::new();
    for (&(len, code), dst) in map {
        if let Some(last) = out.last_mut()
            && last.0 == len
            && code == last.2 + 1
            && (code >> 8) == (last.1 >> 8)
            && let ([a0, a1], [b0, b1]) = (last.3.as_slice(), dst.as_slice())
        {
            let start_unit = u16::from_be_bytes([*a0, *a1]);
            let cur_unit = u16::from_be_bytes([*b0, *b1]);
            let steps = code - last.1;
            if u32::from(start_unit) + steps == u32::from(cur_unit)
                && u32::from(start_unit & 0xFF) + steps <= 0xFF
            {
                last.2 = code;
                continue;
            }
        }
        out.push((len, code, code, dst.clone()));
    }
    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal serializer joining all parsed sections of a single CMap record"
)]
fn render_postscript_cmap(
    name: &str,
    registry: &str,
    ordering: &str,
    supplement: i32,
    wmode: Option<u8>,
    usecmap: Option<&str>,
    codespaces: &[(u8, u32, u32)],
    notdefs: &[CidRange],
    cids: &[CidRange],
    bfs: &[BfRange],
) -> Vec<u8> {
    let mut out = String::new();
    out.push_str("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n");
    if let Some(base) = usecmap {
        let _ = writeln!(out, "/{base} usecmap");
    }
    if !ordering.is_empty() {
        let _ = writeln!(
            out,
            "/CIDSystemInfo << /Registry ({registry}) /Ordering ({ordering}) /Supplement {supplement} >> def"
        );
    }
    let _ = writeln!(out, "/CMapName /{name} def");
    if let Some(mode) = wmode {
        let _ = writeln!(out, "/WMode {mode} def");
    }
    if !codespaces.is_empty() {
        let _ = writeln!(out, "{} begincodespacerange", codespaces.len());
        for &(len, low, high) in codespaces {
            let width = usize::from(len) * 2;
            let _ = writeln!(out, "<{low:0width$X}> <{high:0width$X}>");
        }
        out.push_str("endcodespacerange\n");
    }
    if !notdefs.is_empty() {
        let _ = writeln!(out, "{} beginnotdefrange", notdefs.len());
        for &(len, low, high, cid) in notdefs {
            let width = usize::from(len) * 2;
            let _ = writeln!(out, "<{low:0width$X}> <{high:0width$X}> {cid}");
        }
        out.push_str("endnotdefrange\n");
    }
    let (chars, ranges): (Vec<_>, Vec<_>) =
        cids.iter().copied().partition(|range| range.1 == range.2);
    for chunk in chars.chunks(MAX_BLOCK) {
        let _ = writeln!(out, "{} begincidchar", chunk.len());
        for &(len, code, _, cid) in chunk {
            let width = usize::from(len) * 2;
            let _ = writeln!(out, "<{code:0width$X}> {cid}");
        }
        out.push_str("endcidchar\n");
    }
    for chunk in ranges.chunks(MAX_BLOCK) {
        let _ = writeln!(out, "{} begincidrange", chunk.len());
        for &(len, low, high, cid) in chunk {
            let width = usize::from(len) * 2;
            let _ = writeln!(out, "<{low:0width$X}> <{high:0width$X}> {cid}");
        }
        out.push_str("endcidrange\n");
    }
    let (bf_chars, bf_ranges): (Vec<_>, Vec<_>) = bfs.iter().partition(|range| range.1 == range.2);
    for chunk in bf_chars.chunks(MAX_BLOCK) {
        let _ = writeln!(out, "{} beginbfchar", chunk.len());
        for (len, code, _, dst) in chunk {
            let width = usize::from(*len) * 2;
            let hex: String = dst.iter().map(|byte| format!("{byte:02X}")).collect();
            let _ = writeln!(out, "<{code:0width$X}> <{hex}>");
        }
        out.push_str("endbfchar\n");
    }
    for chunk in bf_ranges.chunks(MAX_BLOCK) {
        let _ = writeln!(out, "{} beginbfrange", chunk.len());
        for (len, low, high, dst) in chunk {
            let width = usize::from(*len) * 2;
            let hex: String = dst.iter().map(|byte| format!("{byte:02X}")).collect();
            let _ = writeln!(out, "<{low:0width$X}> <{high:0width$X}> <{hex}>");
        }
        out.push_str("endbfrange\n");
    }
    out.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    out.into_bytes()
}
