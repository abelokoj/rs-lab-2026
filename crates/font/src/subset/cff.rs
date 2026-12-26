//! Subsetting of CFF fonts, from Adobe Technical Notes 5176 (the format) and 5177 (charstrings).

use std::collections::{BTreeMap, BTreeSet};

use read_fonts::ps::cff::CffFontRef;
use read_fonts::ps::charstring::CommandSink;
use read_fonts::types::{Fixed, GlyphId as RawGlyphId};
use rupdf_core::{Path, PathSegment, Point};

use super::{CffKeying, u16_at, u32_at};
use crate::FontError;
use crate::encoding::BaseEncoding;

/// How many strings the standard defines. Custom strings are numbered after them.
const STANDARD_STRINGS: usize = 391;

/// The most dictionary bytes that are read. Real dictionaries have a few hundred.
const MAX_DICT_LEN: usize = 1 << 16;

/// The most entries that are read from one dictionary. The standard defines fewer than 70.
const MAX_DICT_ENTRIES: usize = 256;

/// The most font dictionaries, because the glyphs select them with one byte.
const MAX_FONT_DICTS: usize = 256;

/// The most local subroutines of all font dictionaries together.
const MAX_SUBROUTINES: usize = 1 << 20;

/// How many times the size of the original the local subroutines may have, in fonts whose font
/// dictionaries share them.
const MAX_GROWTH: usize = 16;

/// The most operators and operands followed to find the subroutines in use.
const MAX_STEPS: u32 = 1 << 26;

/// How deep subroutines may call each other, from Technical Note 5177.
const MAX_CALL_DEPTH: usize = 10;

/// The most operands on the stack of a charstring, from the limits of CFF2.
const MAX_STACK: usize = 513;

/// Dictionary operators. Those of two bytes start with 12.
mod op {
    pub(super) const VERSION: u16 = 0;
    pub(super) const NOTICE: u16 = 1;
    pub(super) const FULL_NAME: u16 = 2;
    pub(super) const FAMILY_NAME: u16 = 3;
    pub(super) const WEIGHT: u16 = 4;
    pub(super) const UNIQUE_ID: u16 = 13;
    pub(super) const XUID: u16 = 14;
    pub(super) const CHARSET: u16 = 15;
    pub(super) const ENCODING: u16 = 16;
    pub(super) const CHAR_STRINGS: u16 = 17;
    pub(super) const PRIVATE: u16 = 18;
    pub(super) const SUBRS: u16 = 19;
    pub(super) const COPYRIGHT: u16 = 0x0C00;
    pub(super) const CHARSTRING_TYPE: u16 = 0x0C06;
    pub(super) const POST_SCRIPT: u16 = 0x0C15;
    pub(super) const BASE_FONT_NAME: u16 = 0x0C16;
    pub(super) const ROS: u16 = 0x0C1E;
    pub(super) const CID_COUNT: u16 = 0x0C22;
    pub(super) const FD_ARRAY: u16 = 0x0C24;
    pub(super) const FD_SELECT: u16 = 0x0C25;
    pub(super) const FONT_NAME: u16 = 0x0C26;

    /// Operators whose operands are string numbers.
    pub(super) const STRINGS: [u16; 10] = [
        VERSION,
        NOTICE,
        FULL_NAME,
        FAMILY_NAME,
        WEIGHT,
        COPYRIGHT,
        POST_SCRIPT,
        BASE_FONT_NAME,
        ROS,
        FONT_NAME,
    ];

    /// Operators of the top dictionary that are written anew or that identify the original font.
    pub(super) const REPLACED: [u16; 9] = [
        ROS,
        UNIQUE_ID,
        XUID,
        CHARSET,
        ENCODING,
        CHAR_STRINGS,
        PRIVATE,
        FD_ARRAY,
        FD_SELECT,
    ];
}

/// Charstring operators of one byte.
mod charstring {
    pub(super) const HSTEM: u8 = 1;
    pub(super) const VSTEM: u8 = 3;
    pub(super) const CALL_LOCAL: u8 = 10;
    pub(super) const RETURN: u8 = 11;
    pub(super) const ESCAPE: u8 = 12;
    pub(super) const END_CHAR: u8 = 14;
    pub(super) const HSTEM_HINT_MASK: u8 = 18;
    pub(super) const HINT_MASK: u8 = 19;
    pub(super) const COUNTER_MASK: u8 = 20;
    pub(super) const VSTEM_HINT_MASK: u8 = 23;
    pub(super) const CALL_GLOBAL: u8 = 29;
    /// After [`ESCAPE`].
    pub(super) const DIV: u8 = 12;
}

/// A finished subset.
pub(super) struct Subset {
    /// The bare CFF font.
    pub(super) data: Vec<u8>,
    /// Whether glyphs have CIDs in place of names.
    pub(super) is_cid_keyed: bool,
    /// The glyphs that still have outlines.
    pub(super) kept: BTreeSet<u32>,
    /// The number of glyphs, which is that of the original font.
    pub(super) glyph_count: u32,
}

pub(super) fn subset(
    data: &[u8],
    glyphs: &BTreeSet<u32>,
    keying: CffKeying,
) -> Result<Subset, FontError> {
    if data.first() == Some(&2) {
        return subset_bare_cff2(data, glyphs, keying);
    }
    let font = Font::parse(data)?;
    let usage = Usage::find(&font, glyphs);
    let has_new_cids = keying == CffKeying::Identity;
    Ok(Subset {
        data: font.write(&usage, has_new_cids)?,
        is_cid_keyed: font.is_cid_keyed || has_new_cids,
        kept: usage.glyphs,
        glyph_count: font.glyph_count(),
    })
}

/// A parsed CFF font.
struct Font<'a> {
    /// The size of the original.
    len: usize,
    name: &'a [u8],
    top: Dict<'a>,
    strings: Vec<&'a [u8]>,
    global_subrs: Vec<&'a [u8]>,
    charstrings: Vec<&'a [u8]>,
    charset: Charset,
    encoding: Encoding<'a>,
    is_cid_keyed: bool,
    /// A name-keyed font has exactly one, whose own dictionary is empty.
    font_dicts: Vec<FontDict<'a>>,
    /// The font dictionary of each glyph.
    selected: Vec<u8>,
}

struct FontDict<'a> {
    dict: Dict<'a>,
    private: Dict<'a>,
    subrs: Vec<&'a [u8]>,
}

enum Charset {
    Predefined(u8),
    /// The string number or CID of each glyph.
    Custom(Vec<u16>),
}

enum Encoding<'a> {
    Predefined(u8),
    Custom {
        data: &'a [u8],
        /// Records of a code and a string number at the end of `data`.
        supplements: &'a [u8],
    },
}

impl<'a> Font<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, FontError> {
        match data.first() {
            Some(1) => Self::read(data).ok_or(FontError::Corrupt("damaged CFF font")),
            _ => Err(FontError::Corrupt("not a CFF font")),
        }
    }

    fn read(data: &'a [u8]) -> Option<Self> {
        let (names, at) = read_index(data, usize::from(*data.get(2)?))?;
        let (tops, at) = read_index(data, at)?;
        let (strings, at) = read_index(data, at)?;
        let (global_subrs, _) = read_index(data, at)?;
        let top = Dict::parse(tops.first()?);
        let (charstrings, _) = read_index(data, top.offset(op::CHAR_STRINGS)?)?;
        let count = charstrings.len();
        if count == 0 {
            return None;
        }

        let is_cid_keyed = top.get(op::ROS).is_some();
        let charset = match (top.offset(op::CHARSET).unwrap_or(0), is_cid_keyed) {
            // The predefined charsets have names only, so CIDs can only be the glyph numbers.
            (0..=2, true) => Charset::Custom((0..=u16::MAX).take(count).collect()),
            (id @ 0..=2, false) => Charset::Predefined(id as u8),
            (offset, _) => {
                Charset::Custom(read_charset(data.get(offset..).unwrap_or_default(), count))
            }
        };
        let encoding = match top.offset(op::ENCODING).unwrap_or(0) {
            id @ 0..=1 => Encoding::Predefined(id as u8),
            offset => read_encoding(data, offset).unwrap_or(Encoding::Predefined(0)),
        };
        let mut subroutines_left = MAX_SUBROUTINES;
        let (font_dicts, selected) = if is_cid_keyed {
            let (dicts, _) = read_index(data, top.offset(op::FD_ARRAY)?)?;
            let dicts = dicts
                .into_iter()
                .take(MAX_FONT_DICTS)
                .map(|dict| FontDict::read(data, Dict::parse(dict), &mut subroutines_left))
                .collect::<Option<Vec<_>>>()?;
            let select = data.get(top.offset(op::FD_SELECT)?..)?;
            (dicts, read_fd_select(select, count)?)
        } else {
            let mut only = FontDict::read(data, top.clone(), &mut subroutines_left)?;
            only.dict = Dict::default();
            (vec![only], vec![0; count])
        };
        Some(Self {
            len: data.len(),
            name: names.first().copied().unwrap_or(b"Font"),
            top,
            strings,
            global_subrs,
            charstrings,
            charset,
            encoding,
            is_cid_keyed,
            font_dicts,
            selected,
        })
    }

    fn glyph_count(&self) -> u32 {
        // An index has at most 65535 items.
        self.charstrings.len() as u32
    }

    /// Finds the glyphs that `StandardEncoding` names, by their string numbers.
    fn standard_glyphs(&self) -> BTreeMap<u16, u32> {
        // The standard numbers its first strings in the order of the encoding.
        const LAST_STRING: u16 = 149;
        match &self.charset {
            Charset::Predefined(0) => (0..=LAST_STRING).map(|id| (id, u32::from(id))).collect(),
            // The expert sets lack the letters that accented characters are made of.
            Charset::Predefined(_) => BTreeMap::new(),
            Charset::Custom(ids) => ids
                .iter()
                .copied()
                .zip(0..)
                .filter(|(id, _)| *id <= LAST_STRING)
                .collect(),
        }
    }

    fn write(&self, usage: &Usage, has_new_cids: bool) -> Result<Vec<u8>, FontError> {
        let is_cid_keyed = self.is_cid_keyed || has_new_cids;
        let mut strings = self.used_strings(usage, is_cid_keyed);
        let new_ros = if has_new_cids {
            let registry = to_i32(STANDARD_STRINGS + strings.len())?;
            strings.extend([&b"Adobe"[..], b"Identity"]);
            Some([registry, registry + 1, 0])
        } else {
            None
        };

        // All offsets take five bytes, so the top dictionary has its final length from the start.
        let write_top =
            |places: &Places| write_index(&[self.top_dict(new_ros, is_cid_keyed, places)]);
        let mut file = vec![1, 0, 4, 4];
        file.extend(write_index(&[self.name])?);
        let mut places = Places::default();
        let mut body = Body {
            start: file.len() + write_top(&places)?.len(),
            data: Vec::new(),
        };

        body.add(&write_index(&strings)?)?;
        body.add(&write_index(
            &usage.trim(&self.global_subrs, &usage.global),
        )?)?;
        places.charset = match &self.charset {
            _ if has_new_cids => {
                let ids: Vec<u16> = (0..=u16::MAX).take(self.charstrings.len()).collect();
                body.add(&write_charset(&ids))?
            }
            Charset::Predefined(id) => i32::from(*id),
            Charset::Custom(ids) => body.add(&write_charset(ids))?,
        };
        places.encoding = match self.encoding {
            Encoding::Predefined(id) => i32::from(id),
            Encoding::Custom { data, .. } if !is_cid_keyed => body.add(data)?,
            Encoding::Custom { .. } => 0,
        };
        let charstrings: Vec<&[u8]> = self
            .charstrings
            .iter()
            .zip(0..)
            .map(|(code, glyph)| {
                if usage.glyphs.contains(&glyph) {
                    *code
                } else {
                    &[charstring::END_CHAR]
                }
            })
            .collect();
        places.charstrings = body.add(&write_index(&charstrings)?)?;

        let mut dicts = Vec::with_capacity(self.font_dicts.len());
        let mut bytes_left = self.len.saturating_mul(MAX_GROWTH);
        for (font_dict, used) in self.font_dicts.iter().zip(&usage.local) {
            let subrs = usage.trim(&font_dict.subrs, used);
            let mut private = font_dict.private.write_without(&[op::SUBRS]);
            if !subrs.is_empty() {
                // The subroutines follow the dictionary, which this entry makes 6 bytes longer.
                let len = to_i32(private.len() + 6)?;
                push_entry(&mut private, op::SUBRS, &[len]);
            }
            places.private = [to_i32(private.len())?, body.add(&private)?];
            if !subrs.is_empty() {
                let subrs = write_index(&subrs)?;
                bytes_left = bytes_left
                    .checked_sub(subrs.len())
                    .ok_or(FontError::LimitExceeded)?;
                body.add(&subrs)?;
            }
            let mut dict = font_dict.dict.write_without(&[op::PRIVATE]);
            push_entry(&mut dict, op::PRIVATE, &places.private);
            dicts.push(dict);
        }
        if is_cid_keyed {
            places.fd_array = body.add(&write_index(&dicts)?)?;
            places.fd_select = body.add(&write_fd_select(&self.selected)?)?;
        }

        file.extend(write_top(&places)?);
        file.append(&mut body.data);
        Ok(file)
    }

    fn top_dict(&self, new_ros: Option<[i32; 3]>, is_cid_keyed: bool, places: &Places) -> Vec<u8> {
        let mut out = Vec::new();
        let mut replaced = op::REPLACED.to_vec();
        // This entry has to come first.
        if let Some(ros) = new_ros {
            push_entry(&mut out, op::ROS, &ros);
            push_entry(&mut out, op::CID_COUNT, &[self.charstrings.len() as i32]);
            replaced.push(op::CID_COUNT);
        } else if let Some(ros) = self.top.get(op::ROS) {
            out.extend_from_slice(ros);
            push_entry(&mut out, op::ROS, &[]);
        }
        out.extend(self.top.write_without(&replaced));
        push_entry(&mut out, op::CHARSET, &[places.charset]);
        push_entry(&mut out, op::CHAR_STRINGS, &[places.charstrings]);
        if is_cid_keyed {
            push_entry(&mut out, op::FD_ARRAY, &[places.fd_array]);
            push_entry(&mut out, op::FD_SELECT, &[places.fd_select]);
        } else {
            push_entry(&mut out, op::ENCODING, &[places.encoding]);
            push_entry(&mut out, op::PRIVATE, &places.private);
        }
        out
    }

    /// Returns the custom strings, with those that no longer have a use emptied.
    fn used_strings(&self, usage: &Usage, is_cid_keyed: bool) -> Vec<&'a [u8]> {
        let mut used = vec![false; self.strings.len()];
        let mut mark = |id: usize| {
            let index = id.checked_sub(STANDARD_STRINGS);
            if let Some(used) = index.and_then(|index| used.get_mut(index)) {
                *used = true;
            }
        };
        let dicts = self.font_dicts.iter().map(|font_dict| &font_dict.dict);
        for dict in std::iter::once(&self.top).chain(dicts) {
            for op in op::STRINGS {
                dict.numbers(op)
                    .into_iter()
                    .filter_map(|id| usize::try_from(id).ok())
                    .for_each(&mut mark);
            }
        }
        if !is_cid_keyed {
            if let Charset::Custom(ids) = &self.charset {
                for (id, glyph) in ids.iter().zip(0..) {
                    if usage.glyphs.contains(&glyph) {
                        mark(usize::from(*id));
                    }
                }
            }
            if let Encoding::Custom { supplements, .. } = self.encoding {
                for record in supplements.as_chunks::<3>().0 {
                    mark(u16_at(record, 1).map_or(0, usize::from));
                }
            }
        }
        self.strings
            .iter()
            .zip(used)
            .map(|(string, is_used)| if is_used { *string } else { &[] })
            .collect()
    }
}

impl<'a> FontDict<'a> {
    /// Reads the private dictionary and subroutines that `dict` refers to.
    fn read(data: &'a [u8], dict: Dict<'a>, subroutines_left: &mut usize) -> Option<Self> {
        let mut private = Dict::default();
        let mut subrs = Vec::new();
        if let [len, start] = dict.numbers(op::PRIVATE)[..] {
            let len = usize::try_from(len).ok()?;
            let start = usize::try_from(start).ok()?;
            let rest = data.get(start..).unwrap_or_default();
            private = Dict::parse(rest.get(..len).unwrap_or(rest));
            // The offset counts from the start of the private dictionary.
            if let Some(offset @ 1..) = private.offset(op::SUBRS) {
                (subrs, _) = read_index(data, start.checked_add(offset)?).unwrap_or_default();
            }
        }
        *subroutines_left = subroutines_left.checked_sub(subrs.len())?;
        Some(Self {
            dict,
            private,
            subrs,
        })
    }
}

/// The sections of a file after the top dictionary.
struct Body {
    /// Where the sections start in the file.
    start: usize,
    data: Vec<u8>,
}

impl Body {
    /// Adds a section and returns its offset in the file.
    fn add(&mut self, section: &[u8]) -> Result<i32, FontError> {
        let offset = to_i32(self.start + self.data.len())?;
        self.data.extend_from_slice(section);
        Ok(offset)
    }
}

/// What the top dictionary says about the sections: offsets, and numbers of predefined tables.
#[derive(Default)]
struct Places {
    charset: i32,
    encoding: i32,
    charstrings: i32,
    fd_array: i32,
    fd_select: i32,
    /// The size and offset.
    private: [i32; 2],
}

/// The entries of a dictionary: operators and their operands, still encoded.
#[derive(Clone, Default)]
struct Dict<'a> {
    entries: Vec<(u16, &'a [u8])>,
}

impl<'a> Dict<'a> {
    /// Reads entries up to the first damaged one.
    fn parse(data: &'a [u8]) -> Self {
        let data = data.get(..MAX_DICT_LEN).unwrap_or(data);
        let mut entries = Vec::new();
        let mut start = 0;
        let mut at = 0;
        while let Some(&byte) = data.get(at) {
            if byte > 21 {
                let Some((_, next)) = read_operand(data, at) else {
                    break;
                };
                at = next;
                continue;
            }
            let operands = data.get(start..at).unwrap_or_default();
            at += 1;
            let mut operator = u16::from(byte);
            if byte == 12 {
                let Some(&second) = data.get(at) else { break };
                at += 1;
                operator = 0x0C00 | u16::from(second);
            }
            entries.push((operator, operands));
            if entries.len() == MAX_DICT_ENTRIES {
                break;
            }
            start = at;
        }
        Self { entries }
    }

    fn get(&self, operator: u16) -> Option<&'a [u8]> {
        self.entries
            .iter()
            .find(|(op, _)| *op == operator)
            .map(|(_, operands)| *operands)
    }

    /// Returns the operands of an entry. Real numbers, which no caller expects, become 0.
    fn numbers(&self, operator: u16) -> Vec<i32> {
        let operands = self.get(operator).unwrap_or_default();
        let mut at = 0;
        std::iter::from_fn(|| {
            let (number, next) = read_operand(operands, at)?;
            at = next;
            Some(number.unwrap_or(0))
        })
        .collect()
    }

    fn offset(&self, operator: u16) -> Option<usize> {
        usize::try_from(*self.numbers(operator).last()?).ok()
    }

    /// Writes all entries whose operators are not in `left_out`.
    fn write_without(&self, left_out: &[u16]) -> Vec<u8> {
        let mut out = Vec::new();
        for (operator, operands) in &self.entries {
            if !left_out.contains(operator) {
                out.extend_from_slice(operands);
                push_entry(&mut out, *operator, &[]);
            }
        }
        out
    }
}

/// Reads one operand. Returns its value, unless it is a real number, and where the next one is.
fn read_operand(data: &[u8], at: usize) -> Option<(Option<i32>, usize)> {
    let byte = *data.get(at)?;
    let at = at + 1;
    let second = || data.get(at).copied().map(i32::from);
    Some(match byte {
        28 => (Some(i32::from(u16_at(data, at)? as i16)), at + 2),
        29 => (Some(u32_at(data, at)? as i32), at + 4),
        // Decimal digits, two per byte, up to a digit 15.
        30 => {
            let is_end = |b: &u8| b & 0x0F == 0x0F || b >> 4 == 0x0F;
            (None, at + data.get(at..)?.iter().position(is_end)? + 1)
        }
        32..=246 => (Some(i32::from(byte) - 139), at),
        247..=250 => (
            Some((i32::from(byte) - 247) * 256 + second()? + 108),
            at + 1,
        ),
        251..=254 => (
            Some((251 - i32::from(byte)) * 256 - second()? - 108),
            at + 1,
        ),
        _ => return None,
    })
}

/// Writes operands, always in five bytes each, and an operator.
fn push_entry(out: &mut Vec<u8>, operator: u16, operands: &[i32]) {
    for operand in operands {
        out.push(29);
        out.extend(operand.to_be_bytes());
    }
    let [first, second] = operator.to_be_bytes();
    if first != 0 {
        out.push(first);
    }
    out.push(second);
}

fn to_i32(number: usize) -> Result<i32, FontError> {
    i32::try_from(number).map_err(|_| FontError::LimitExceeded)
}

/// Reads a list of byte strings. Returns the position after it too.
///
/// The items never overlap, whatever the offsets say, so that they stay smaller than the file.
fn read_index(data: &[u8], at: usize) -> Option<(Vec<&[u8]>, usize)> {
    let count = usize::from(u16_at(data, at)?);
    if count == 0 {
        return Some((Vec::new(), at + 2));
    }
    let offset_size = match *data.get(at + 2)? {
        size @ 1..=4 => usize::from(size),
        _ => return None,
    };
    let offsets_at = at + 3;
    let items_at = offsets_at + (count + 1) * offset_size;
    let mut ends = data
        .get(offsets_at..items_at)?
        .chunks_exact(offset_size)
        .map(|bytes| {
            let offset = bytes
                .iter()
                .fold(0_usize, |offset, &byte| offset << 8 | usize::from(byte));
            // Offsets start at 1.
            items_at.saturating_add(offset) - 1
        });
    let mut start = ends.next()?.clamp(items_at, data.len());
    let mut items = Vec::with_capacity(count);
    for end in ends {
        let end = end.clamp(start, data.len());
        items.push(data.get(start..end)?);
        start = end;
    }
    Some((items, start))
}

fn write_index<T: AsRef<[u8]>>(items: &[T]) -> Result<Vec<u8>, FontError> {
    let count = u16::try_from(items.len()).map_err(|_| FontError::LimitExceeded)?;
    let mut out = count.to_be_bytes().to_vec();
    if items.is_empty() {
        return Ok(out);
    }
    let len: usize = items.iter().map(|item| item.as_ref().len()).sum();
    let last = u32::try_from(len + 1).map_err(|_| FontError::LimitExceeded)?;
    let unused = last.leading_zeros() / 8;
    out.push((4 - unused) as u8);
    let mut offset = 1_u32;
    let push_offset = |out: &mut Vec<u8>, offset: u32| {
        out.extend(offset.to_be_bytes().iter().skip(unused as usize));
    };
    push_offset(&mut out, offset);
    for item in items {
        // The sum of all lengths fits, as `last` shows.
        offset += item.as_ref().len() as u32;
        push_offset(&mut out, offset);
    }
    for item in items {
        out.extend_from_slice(item.as_ref());
    }
    Ok(out)
}

/// Reads the string numbers or CIDs of `count` glyphs. Missing ones become 0.
fn read_charset(data: &[u8], count: usize) -> Vec<u16> {
    let format = data.first().copied().unwrap_or(0);
    let mut ids = Vec::with_capacity(count);
    // Glyph 0 is not listed.
    ids.push(0);
    let mut at = 1;
    while ids.len() < count {
        let Some(first) = u16_at(data, at) else { break };
        at += 2;
        let left = match format {
            1 => data.get(at).copied().map(u16::from),
            2 => u16_at(data, at),
            _ => Some(0),
        };
        let Some(left) = left else { break };
        at += match format {
            1 => 1,
            2 => 2,
            _ => 0,
        };
        ids.extend((first..=first.saturating_add(left)).take(count - ids.len()));
    }
    ids.resize(count, 0);
    ids
}

fn write_charset(ids: &[u16]) -> Vec<u8> {
    let mut ranges: Vec<(u16, u16)> = Vec::new();
    for &id in ids.iter().skip(1) {
        match ranges.last_mut() {
            Some((first, left)) if u32::from(*first) + u32::from(*left) + 1 == u32::from(id) => {
                *left += 1;
            }
            _ => ranges.push((id, 0)),
        }
    }
    let mut out = vec![2];
    for (first, left) in ranges {
        out.extend(first.to_be_bytes());
        out.extend(left.to_be_bytes());
    }
    out
}

fn read_encoding(data: &[u8], offset: usize) -> Option<Encoding<'_>> {
    let data = data.get(offset..)?;
    let (format, count) = (*data.first()?, usize::from(*data.get(1)?));
    let len = match format & 0x7F {
        0 => 2 + count,
        1 => 2 + count * 2,
        _ => return None,
    };
    if format & 0x80 == 0 {
        return Some(Encoding::Custom {
            data: data.get(..len)?,
            supplements: &[],
        });
    }
    let end = len + 1 + usize::from(*data.get(len)?) * 3;
    Some(Encoding::Custom {
        data: data.get(..end)?,
        supplements: data.get(len + 1..end)?,
    })
}

/// Reads which font dictionary each of `count` glyphs uses.
fn read_fd_select(data: &[u8], count: usize) -> Option<Vec<u8>> {
    let mut selected = Vec::with_capacity(count);
    match data.first()? {
        0 => selected.extend(data.iter().skip(1).take(count)),
        3 => {
            let ranges = usize::from(u16_at(data, 1)?);
            for range in 0..ranges {
                // Each range ends where the next one, or the number after the last one, starts.
                let at = 3 + range * 3;
                let dict = *data.get(at + 2)?;
                let end = u16_at(data, at + 3).map_or(count, usize::from).min(count);
                selected.resize(end.max(selected.len()), dict);
            }
        }
        _ => return None,
    }
    selected.resize(count, 0);
    Some(selected)
}

fn write_fd_select(selected: &[u8]) -> Result<Vec<u8>, FontError> {
    let to_u16 = |number: usize| u16::try_from(number).map_err(|_| FontError::LimitExceeded);
    let mut ranges = Vec::new();
    let mut previous = None;
    let mut range_count = 0;
    for (glyph, &dict) in selected.iter().enumerate() {
        if previous != Some(dict) {
            ranges.extend(to_u16(glyph)?.to_be_bytes());
            ranges.push(dict);
            range_count += 1;
            previous = Some(dict);
        }
    }
    let mut out = vec![3];
    out.extend(to_u16(range_count)?.to_be_bytes());
    out.extend(ranges);
    out.extend(to_u16(selected.len())?.to_be_bytes());
    Ok(out)
}

/// What a subset has to keep.
struct Usage {
    glyphs: BTreeSet<u32>,
    global: Vec<bool>,
    /// The subroutines of each font dictionary. Empty if no glyph selects the dictionary.
    local: Vec<Vec<bool>>,
    /// Set if some charstring could not be followed.
    keeps_all_subroutines: bool,
    steps_left: u32,
}

impl Usage {
    /// Follows the charstrings of `glyphs`, of glyph 0, and of the parts of accented characters.
    fn find(font: &Font<'_>, glyphs: &BTreeSet<u32>) -> Self {
        // Type 1 charstrings are allowed in CFF but unknown in practice.
        let can_follow = !matches!(font.top.numbers(op::CHARSTRING_TYPE)[..], [1]);
        let mut usage = Self {
            glyphs: BTreeSet::new(),
            global: vec![false; font.global_subrs.len()],
            local: vec![Vec::new(); font.font_dicts.len()],
            keeps_all_subroutines: !can_follow,
            steps_left: MAX_STEPS,
        };
        let standard_glyphs = font.standard_glyphs();
        let mut waiting: Vec<u32> = glyphs.range(..font.glyph_count()).copied().collect();
        waiting.push(0);
        while let Some(glyph) = waiting.pop() {
            let index = glyph as usize;
            let (Some(code), Some(&dict)) = (font.charstrings.get(index), font.selected.get(index))
            else {
                continue;
            };
            if !usage.glyphs.insert(glyph) {
                continue;
            }
            let dict = usize::from(dict);
            if let (Some(used), Some(font_dict)) =
                (usage.local.get_mut(dict), font.font_dicts.get(dict))
            {
                used.resize(font_dict.subrs.len(), false);
            }
            if !can_follow {
                continue;
            }
            let mut state = State {
                dict,
                stack: Vec::new(),
                stems: 0,
                accented: None,
            };
            if usage.follow(font, code, &mut state, 0).is_none() {
                usage.keeps_all_subroutines = true;
            }
            if !font.is_cid_keyed {
                let parts = state.accented.into_iter().flatten();
                waiting.extend(parts.filter_map(|code| {
                    let string = standard_string(u8::try_from(code).ok()?)?;
                    standard_glyphs.get(&string).copied()
                }));
            }
        }
        usage
    }

    /// Runs a charstring as far as needed to see which subroutines it calls.
    ///
    /// Returns `None` if it is damaged or computes numbers in a way that is not followed.
    fn follow(
        &mut self,
        font: &Font<'_>,
        code: &[u8],
        state: &mut State,
        depth: usize,
    ) -> Option<Flow> {
        let mut at = 0;
        while let Some(&byte) = code.get(at) {
            self.steps_left = self.steps_left.checked_sub(1)?;
            if state.stack.len() > MAX_STACK {
                return None;
            }
            match byte {
                255 => {
                    let number = u32_at(code, at + 1)? as i32;
                    let is_whole = number & 0xFFFF == 0;
                    state.stack.push(is_whole.then_some(number >> 16));
                    at += 5;
                    continue;
                }
                28 | 32..=254 => {
                    let (number, next) = read_operand(code, at)?;
                    state.stack.push(number);
                    at = next;
                    continue;
                }
                _ => at += 1,
            }
            match byte {
                charstring::HSTEM
                | charstring::VSTEM
                | charstring::HSTEM_HINT_MASK
                | charstring::VSTEM_HINT_MASK => state.count_stems(),
                charstring::HINT_MASK | charstring::COUNTER_MASK => {
                    state.count_stems();
                    // One bit for each stem follows.
                    at += state.stems.div_ceil(8);
                }
                charstring::CALL_LOCAL | charstring::CALL_GLOBAL => {
                    let (subrs, used) = if byte == charstring::CALL_LOCAL {
                        let font_dict = font.font_dicts.get(state.dict)?;
                        (&font_dict.subrs, self.local.get_mut(state.dict)?)
                    } else {
                        (&font.global_subrs, &mut self.global)
                    };
                    let index = state.stack.pop()?? + bias(subrs.len());
                    let index = usize::try_from(index).ok()?;
                    *used.get_mut(index)? = true;
                    if depth == MAX_CALL_DEPTH {
                        return None;
                    }
                    if let Flow::End = self.follow(font, subrs.get(index)?, state, depth + 1)? {
                        return Some(Flow::End);
                    }
                }
                charstring::RETURN => return Some(Flow::Continue),
                charstring::END_CHAR => {
                    // Four operands, after an optional width, make an accented character.
                    if let [.., _, _, base, accent] = state.stack[..] {
                        state.accented = Some([base?, accent?]);
                    }
                    return Some(Flow::End);
                }
                charstring::ESCAPE => {
                    match *code.get(at)? {
                        charstring::DIV => {
                            state.stack.pop()?;
                            *state.stack.last_mut()? = None;
                        }
                        // The four flex operators.
                        34..=37 => state.stack.clear(),
                        // shortcut: arithmetic is not followed, so such fonts keep all their
                        // subroutines; run it if fonts that use it turn up.
                        _ => return None,
                    }
                    at += 1;
                }
                // Moves, lines, and curves.
                4..=8 | 21 | 22 | 24..=27 | 30 | 31 => state.stack.clear(),
                _ => return None,
            }
        }
        Some(Flow::Continue)
    }

    /// Empties unused subroutines. The numbers of the others stay the same.
    fn trim<'a>(&self, subrs: &[&'a [u8]], used: &[bool]) -> Vec<&'a [u8]> {
        subrs
            .iter()
            .zip(used)
            .map(|(code, is_used)| {
                if *is_used || self.keeps_all_subroutines {
                    *code
                } else {
                    &[charstring::RETURN]
                }
            })
            .collect()
    }
}

/// Whether the caller of a subroutine goes on.
enum Flow {
    Continue,
    End,
}

/// The state of a running charstring.
struct State {
    /// The font dictionary of the glyph.
    dict: usize,
    /// The operands. Those with a fraction, which never select a subroutine, are `None`.
    stack: Vec<Option<i32>>,
    stems: usize,
    /// The codes of the two glyphs that make up an accented character.
    accented: Option<[i32; 2]>,
}

impl State {
    /// Each stem has two operands. An odd one in front is the width of the glyph.
    fn count_stems(&mut self) {
        self.stems += self.stack.len() / 2;
        self.stack.clear();
    }
}

/// What charstrings subtract from the number of a subroutine.
fn bias(count: usize) -> i32 {
    match count {
        0..=1239 => 107,
        1240..=33899 => 1131,
        _ => 32768,
    }
}

/// Returns the number of the string that names a code of `StandardEncoding`.
fn standard_string(code: u8) -> Option<u16> {
    BaseEncoding::Standard.name(code)?;
    // The standard numbers its strings in the order of the encoding, from 1.
    let codes = (0..=code).filter(|&code| BaseEncoding::Standard.name(code).is_some());
    u16::try_from(codes.count()).ok()
}

/// Collects `CFF2` charstring commands into a font-unit [`Path`].
#[derive(Default)]
struct Cff2PathSink {
    path: Path,
}

impl CommandSink for Cff2PathSink {
    fn move_to(&mut self, x: Fixed, y: Fixed) {
        self.path.move_to(Point::new(x.to_f32(), y.to_f32()));
    }

    fn line_to(&mut self, x: Fixed, y: Fixed) {
        self.path.line_to(Point::new(x.to_f32(), y.to_f32()));
    }

    fn curve_to(&mut self, x0: Fixed, y0: Fixed, x1: Fixed, y1: Fixed, x: Fixed, y: Fixed) {
        self.path.curve_to(
            Point::new(x0.to_f32(), y0.to_f32()),
            Point::new(x1.to_f32(), y1.to_f32()),
            Point::new(x.to_f32(), y.to_f32()),
        );
    }

    fn close(&mut self) {
        self.path.close();
    }
}

/// Converts a bare `CFF2` table at its default instance into a standalone Version 1 `CFF` subset.
fn subset_bare_cff2(
    data: &[u8],
    glyphs: &BTreeSet<u32>,
    keying: CffKeying,
) -> Result<Subset, FontError> {
    let cff =
        CffFontRef::new_cff2(data, None).map_err(|_| FontError::Corrupt("damaged CFF2 font"))?;
    let glyph_count = cff.num_glyphs();
    if glyph_count == 0 {
        return Err(FontError::Corrupt("the CFF2 font has no glyphs"));
    }
    if glyph_count > u32::from(u16::MAX) {
        return Err(FontError::LimitExceeded);
    }

    let mut kept_glyphs = BTreeMap::new();
    for gid in std::iter::once(0).chain(glyphs.range(..glyph_count).copied()) {
        if kept_glyphs.contains_key(&gid) {
            continue;
        }
        let raw = RawGlyphId::new(gid);
        let subfont_idx = cff
            .subfont_index(raw)
            .map_err(|_| FontError::Corrupt("damaged CFF2 FDSelect"))?;
        let subfont = cff
            .subfont(subfont_idx, &[])
            .map_err(|_| FontError::Corrupt("damaged CFF2 subfont"))?;
        let mut sink = Cff2PathSink::default();
        cff.evaluate_charstring(&subfont, raw, &[], &mut sink)
            .map_err(|_| FontError::Corrupt("damaged CFF2 charstring"))?;
        kept_glyphs.insert(gid, (sink.path, None));
    }

    synthesize_v1(b"CFF2Subset", 1000, glyph_count, &kept_glyphs, keying)
}

/// Synthesizes a standalone Version 1 `CFF` font from extracted font-unit outlines and optional
/// horizontal advance widths.
pub(super) fn synthesize_v1(
    name: &[u8],
    units: u16,
    glyph_count: u32,
    kept_glyphs: &BTreeMap<u32, (Path, Option<i16>)>,
    keying: CffKeying,
) -> Result<Subset, FontError> {
    let count = usize::try_from(glyph_count).map_err(|_| FontError::LimitExceeded)?;
    if count == 0 {
        return Err(FontError::Corrupt("the font has no glyphs"));
    }
    let _ = u16::try_from(count).map_err(|_| FontError::LimitExceeded)?;

    let is_cid_keyed = keying == CffKeying::Identity;
    let clean_name = sanitize_cff_name(name);

    let mut encoded_kept: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut font_bounds = [0_i16; 4];
    let mut has_bounds = false;
    let mut kept = BTreeSet::new();

    for (&gid, (outline, advance)) in kept_glyphs {
        if gid >= glyph_count {
            continue;
        }
        kept.insert(gid);
        let (code, bounds) = encode_type2_outline(outline, *advance);
        if let Some(b) = bounds {
            if has_bounds {
                font_bounds[0] = font_bounds[0].min(b[0]);
                font_bounds[1] = font_bounds[1].min(b[1]);
                font_bounds[2] = font_bounds[2].max(b[2]);
                font_bounds[3] = font_bounds[3].max(b[3]);
            } else {
                font_bounds = b;
                has_bounds = true;
            }
        }
        encoded_kept.insert(gid, code);
    }
    if !kept.contains(&0) {
        kept.insert(0);
        encoded_kept.insert(0, vec![charstring::END_CHAR]);
    }

    let empty_charstring = [charstring::END_CHAR];
    let charstrings: Vec<&[u8]> = (0..glyph_count)
        .map(|gid| {
            encoded_kept
                .get(&gid)
                .map_or(&empty_charstring[..], Vec::as_slice)
        })
        .collect();

    let owned_strings: Vec<Vec<u8>> = if is_cid_keyed {
        vec![b"Adobe".to_vec(), b"Identity".to_vec()]
    } else {
        (STANDARD_STRINGS..count)
            .map(|gid| {
                let gid_u32 = gid as u32;
                if kept.contains(&gid_u32) {
                    format!("g{gid}").into_bytes()
                } else {
                    Vec::new()
                }
            })
            .collect()
    };
    let string_slices: Vec<&[u8]> = owned_strings.iter().map(Vec::as_slice).collect();

    let charset_ids: Vec<u16> = (0..count).map(|gid| gid as u16).collect();
    let charset_bytes = write_charset(&charset_ids);
    let private_bytes = [139_u8, 20, 139, 21];

    let build_top = |places: &Places| -> Result<Vec<u8>, FontError> {
        let mut top = Vec::new();
        if is_cid_keyed {
            push_entry(
                &mut top,
                op::ROS,
                &[to_i32(STANDARD_STRINGS)?, to_i32(STANDARD_STRINGS + 1)?, 0],
            );
            push_entry(&mut top, op::CID_COUNT, &[to_i32(count)?]);
        }
        if units != 1000 && units > 0 {
            let scale = 1.0 / f64::from(units);
            for value in [scale, 0.0, 0.0, scale, 0.0, 0.0] {
                push_real_operand(&mut top, value);
            }
            top.extend([12, 7]);
        }
        let bbox_i32 = font_bounds.map(i32::from);
        push_entry(&mut top, 5, &bbox_i32);
        push_entry(&mut top, op::CHARSET, &[places.charset]);
        push_entry(&mut top, op::CHAR_STRINGS, &[places.charstrings]);
        if is_cid_keyed {
            push_entry(&mut top, op::FD_ARRAY, &[places.fd_array]);
            push_entry(&mut top, op::FD_SELECT, &[places.fd_select]);
        } else {
            push_entry(&mut top, op::ENCODING, &[0]);
            push_entry(&mut top, op::PRIVATE, &places.private);
        }
        write_index(&[top])
    };

    let mut file = vec![1, 0, 4, 4];
    file.extend(write_index(&[clean_name.as_slice()])?);

    let mut places = Places::default();
    let mut body = Body {
        start: file.len() + build_top(&places)?.len(),
        data: Vec::new(),
    };

    body.add(&write_index(&string_slices)?)?;
    body.add(&write_index::<&[u8]>(&[])?)?;
    places.charset = body.add(&charset_bytes)?;
    places.charstrings = body.add(&write_index(&charstrings)?)?;
    places.private = [to_i32(private_bytes.len())?, body.add(&private_bytes)?];

    if is_cid_keyed {
        let mut fd = Vec::new();
        push_entry(&mut fd, op::PRIVATE, &places.private);
        places.fd_array = body.add(&write_index(&[fd])?)?;
        let selected = vec![0_u8; count];
        places.fd_select = body.add(&write_fd_select(&selected)?)?;
    }

    file.extend(build_top(&places)?);
    file.append(&mut body.data);

    Ok(Subset {
        data: file,
        is_cid_keyed,
        kept,
        glyph_count,
    })
}

fn sanitize_cff_name(raw: &[u8]) -> Vec<u8> {
    let filtered: Vec<u8> = raw
        .iter()
        .copied()
        .filter(|&b| {
            (33..=126).contains(&b)
                && !matches!(
                    b,
                    b'[' | b']' | b'(' | b')' | b'{' | b'}' | b'<' | b'>' | b'/' | b'%'
                )
        })
        .take(63)
        .collect();
    if filtered.is_empty() {
        b"CFF2Subset".to_vec()
    } else {
        filtered
    }
}

/// Encodes a font-unit [`Path`] and optional advance width into a Type 2 charstring.
fn encode_type2_outline(outline: &Path, advance: Option<i16>) -> (Vec<u8>, Option<[i16; 4]>) {
    const LINE_OP: u8 = 5;
    const CURVE_OP: u8 = 8;
    const MOVE_OP: u8 = 21;
    const ARG_LIMIT: usize = 48;

    struct Pen {
        code: Vec<u8>,
        at: (i32, i32),
        operator: u8,
        operands: Vec<i32>,
    }

    impl Pen {
        fn flush(&mut self) {
            if self.operands.is_empty() {
                return;
            }
            for operand in self.operands.drain(..) {
                push_charstring_int(&mut self.code, operand);
            }
            self.code.push(self.operator);
        }

        fn add(&mut self, operator: u8, points: &[(i32, i32)]) {
            let is_full = self.operands.len() + points.len() * 2 > ARG_LIMIT;
            if self.operator != operator || operator == MOVE_OP || is_full {
                self.flush();
            }
            self.operator = operator;
            for &point in points {
                self.operands.push(point.0 - self.at.0);
                self.operands.push(point.1 - self.at.1);
                self.at = point;
            }
        }
    }

    let place = |point: Point| {
        (
            point.x.round().clamp(-16_000.0, 16_000.0) as i32,
            point.y.round().clamp(-16_000.0, 16_000.0) as i32,
        )
    };

    let mut pen = Pen {
        code: Vec::new(),
        at: (0, 0),
        operator: 0,
        operands: Vec::new(),
    };
    if let Some(adv) = advance {
        push_charstring_int(&mut pen.code, i32::from(adv));
    }

    let mut start = (0, 0);
    let mut is_closed = false;
    for segment in outline.segments() {
        let was_closed = std::mem::replace(&mut is_closed, *segment == PathSegment::Close);
        if was_closed && !matches!(segment, PathSegment::MoveTo(_) | PathSegment::Close) {
            pen.add(MOVE_OP, &[start]);
        }
        match *segment {
            PathSegment::MoveTo(point) => {
                start = place(point);
                pen.add(MOVE_OP, &[start]);
            }
            PathSegment::LineTo(point) => pen.add(LINE_OP, &[place(point)]),
            PathSegment::CurveTo(a, b, end) => {
                pen.add(CURVE_OP, &[place(a), place(b), place(end)]);
            }
            PathSegment::Close => {}
        }
    }
    pen.flush();
    pen.code.push(charstring::END_CHAR);

    let area = outline.bounds();
    let bounds = (!outline.is_empty() && area.is_valid()).then(|| {
        [
            area.x0.floor().clamp(-16_000.0, 16_000.0) as i16,
            area.y0.floor().clamp(-16_000.0, 16_000.0) as i16,
            area.x1.ceil().clamp(-16_000.0, 16_000.0) as i16,
            area.y1.ceil().clamp(-16_000.0, 16_000.0) as i16,
        ]
    });

    (pen.code, bounds)
}

fn push_charstring_int(code: &mut Vec<u8>, value: i32) {
    match value {
        -107..=107 => code.push((value + 139) as u8),
        108..=1131 => {
            let rest = value - 108;
            code.extend([(rest / 256 + 247) as u8, (rest % 256) as u8]);
        }
        -1131..=-108 => {
            let rest = -value - 108;
            code.extend([(rest / 256 + 251) as u8, (rest % 256) as u8]);
        }
        _ => {
            let clamped = value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            code.push(28);
            code.extend(clamped.to_be_bytes());
        }
    }
}

fn push_real_operand(dict: &mut Vec<u8>, value: f64) {
    let text = format!("{value:.10}");
    let trimmed = if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text.as_str()
    };
    let text = if trimmed.is_empty() || trimmed == "-" {
        "0"
    } else {
        trimmed
    };
    let mut nibbles = Vec::with_capacity(text.len() + 2);
    let bytes = text.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        let nibble = match bytes[idx] {
            b'.' => 0x0A,
            b'e' | b'E' => {
                if bytes.get(idx + 1) == Some(&b'-') {
                    idx += 1;
                    0x0C
                } else {
                    if bytes.get(idx + 1) == Some(&b'+') {
                        idx += 1;
                    }
                    0x0B
                }
            }
            b'-' => 0x0E,
            digit => digit.wrapping_sub(b'0') & 0x0F,
        };
        nibbles.push(nibble);
        idx += 1;
    }
    nibbles.push(0x0F);
    if nibbles.len() % 2 == 1 {
        nibbles.push(0x0F);
    }
    dict.push(30);
    dict.extend(
        nibbles
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| (pair[0] << 4) | pair[1]),
    );
}

#[cfg(test)]
pub(super) mod tests {
    use read_fonts::ps::cff::CffFontRef;
    use read_fonts::ps::charstring::CommandSink;
    use read_fonts::types::{Fixed, GlyphId};

    use super::*;

    /// A subroutine without a use.
    const EMPTY: &[u8] = &[charstring::RETURN];

    #[derive(Debug, Default, PartialEq)]
    struct Drawing(Vec<Vec<Fixed>>);

    impl CommandSink for Drawing {
        fn move_to(&mut self, x: Fixed, y: Fixed) {
            self.0.push(vec![x, y]);
        }

        fn line_to(&mut self, x: Fixed, y: Fixed) {
            self.0.push(vec![x, y]);
        }

        fn curve_to(&mut self, x0: Fixed, y0: Fixed, x1: Fixed, y1: Fixed, x: Fixed, y: Fixed) {
            self.0.push(vec![x0, y0, x1, y1, x, y]);
        }

        fn close(&mut self) {
            self.0.push(Vec::new());
        }
    }

    /// Draws a glyph with a parser and interpreter that are not ours.
    fn draw(data: &[u8], glyph: u32) -> (Drawing, Option<Fixed>) {
        let glyph = GlyphId::new(glyph);
        let font = CffFontRef::new(data, 0, None).unwrap();
        let subfont = font.subfont_index(glyph).unwrap();
        let subfont = font.subfont(subfont, &[]).unwrap();
        let mut drawing = Drawing::default();
        let width = font
            .evaluate_charstring(&subfont, glyph, &[], &mut drawing)
            .unwrap();
        (drawing, width)
    }

    fn string_id(data: &[u8], glyph: u32) -> u16 {
        let font = CffFontRef::new(data, 0, None).unwrap();
        let charset = font.charset().unwrap();
        charset.string_id(GlyphId::new(glyph)).unwrap().to_u16()
    }

    enum Keys {
        Names,
        Cids,
    }

    /// Glyphs: 0 notdef; 1 "A" calls local 0; 2 "acute" calls global 1; 3 "one" has a hint mask
    /// that looks like a call, and calls local 2; 4 "two" is made of 1 and 2.
    fn test_font(keys: &Keys) -> Vec<u8> {
        let charstrings: [&[u8]; 5] = [
            &[14],
            &[239, 139, 21, 32, 10, 14],
            &[33, 29, 14],
            &[149, 159, 18, 149, 159, 19, 10, 140, 140, 21, 34, 10, 14],
            &[139, 139, 65 + 139, 247, 194 - 108, 14],
        ];
        let globals: [&[u8]; 2] = [&[140, 140, 21, 11], &[150, 150, 21, 160, 160, 5, 11]];
        let locals: [&[u8]; 3] = [&[189, 139, 5, 11], &[139, 139, 5, 11], &[139, 189, 5, 11]];
        let mut private = vec![248, 136, 20]; // the default width, 500
        push_entry(&mut private, 19, &[9]);
        assert_eq!(private.len(), 9);

        let mut at = [0; 6];
        let mut file = Vec::new();
        // The first pass finds the offsets that the second one writes.
        for _ in 0..2 {
            let mut top = Vec::new();
            let strings: [&[u8]; 3];
            match keys {
                Keys::Names => {
                    strings = [b"Full", b"one", b"two"];
                    push_entry(&mut top, 2, &[391]);
                    push_entry(&mut top, 13, &[4711]);
                    push_entry(&mut top, 18, &[9, at[2]]);
                }
                Keys::Cids => {
                    strings = [b"Adobe", b"Japan1", b"unused"];
                    push_entry(&mut top, 0x0C1E, &[391, 392, 6]);
                    push_entry(&mut top, 0x0C24, &[at[4]]);
                    push_entry(&mut top, 0x0C25, &[at[5]]);
                }
            }
            push_entry(&mut top, 15, &[at[0]]);
            push_entry(&mut top, 17, &[at[1]]);

            file = vec![1, 0, 4, 1];
            file.extend(write_index(&[b"Test"]).unwrap());
            file.extend(write_index(&[top]).unwrap());
            file.extend(write_index(&strings).unwrap());
            file.extend(write_index(&globals).unwrap());
            let mut add = |index: usize, section: &[u8]| {
                at[index] = i32::try_from(file.len()).unwrap();
                file.extend(section);
            };
            match keys {
                Keys::Names => add(0, &[0, 0, 34, 0, 125, 1, 136, 1, 137]),
                Keys::Cids => add(0, &[1, 0, 10, 1, 0, 20, 1]),
            }
            add(1, &write_index(&charstrings).unwrap());
            let locals = write_index(&locals).unwrap();
            add(2, &[&private[..], &locals].concat());
            add(3, &[&private[..], &locals].concat());
            let mut dicts = [Vec::new(), Vec::new()];
            push_entry(&mut dicts[0], 18, &[9, at[2]]);
            push_entry(&mut dicts[1], 18, &[9, at[3]]);
            let mut add = |index: usize, section: &[u8]| {
                at[index] = i32::try_from(file.len()).unwrap();
                file.extend(section);
            };
            add(4, &write_index(&dicts).unwrap());
            add(5, &[3, 0, 2, 0, 0, 0, 0, 3, 1, 0, 5]);
        }
        file
    }

    pub(in crate::subset) fn name_keyed_font() -> Vec<u8> {
        test_font(&Keys::Names)
    }

    fn run(data: &[u8], glyphs: &[u32], keying: CffKeying) -> Subset {
        subset(data, &glyphs.iter().copied().collect(), keying).unwrap()
    }

    #[test]
    fn kept_glyphs_look_the_same_and_others_are_empty() {
        for keys in [Keys::Names, Keys::Cids] {
            let data = test_font(&keys);
            for keying in [CffKeying::Preserve, CffKeying::Identity] {
                let subset = run(&data, &[3, 77], keying);
                assert_eq!(subset.kept, BTreeSet::from([0, 3]));
                assert_eq!(subset.glyph_count, 5);
                assert_eq!(draw(&subset.data, 3), draw(&data, 3));
                assert!(!draw(&subset.data, 3).0.0.is_empty());
                assert_eq!(draw(&subset.data, 1).0, Drawing::default());

                let font = Font::parse(&subset.data).unwrap();
                assert_eq!(font.global_subrs, [EMPTY; 2]);
                let subrs = &font.font_dicts.last().unwrap().subrs;
                assert_eq!(subrs[..2], [EMPTY; 2]);
                assert_eq!(subrs[2], [139, 189, 5, 11]);
            }
        }
    }

    #[test]
    fn unused_font_dictionaries_lose_their_subroutines() {
        let subset = run(&test_font(&Keys::Cids), &[3], CffKeying::Preserve);
        let font = Font::parse(&subset.data).unwrap();
        // Glyph 0 uses the first dictionary but calls nothing.
        assert_eq!(font.font_dicts[0].subrs, [EMPTY; 3]);
        let subset = run(&test_font(&Keys::Cids), &[1], CffKeying::Preserve);
        let font = Font::parse(&subset.data).unwrap();
        assert!(font.font_dicts[1].subrs.is_empty());
        assert_eq!(font.selected, [0, 0, 0, 1, 1]);
    }

    #[test]
    fn accented_characters_keep_their_parts() {
        let data = name_keyed_font();
        let subset = run(&data, &[4], CffKeying::Preserve);
        assert_eq!(subset.kept, BTreeSet::from([0, 1, 2, 4]));
        assert_eq!(draw(&subset.data, 4), draw(&data, 4));
        assert!(!draw(&subset.data, 4).0.0.is_empty());
    }

    #[test]
    fn names_and_cids_are_preserved() {
        let subset = run(&name_keyed_font(), &[4], CffKeying::Preserve);
        assert!(!subset.is_cid_keyed);
        assert_eq!(string_id(&subset.data, 1), 34);
        assert_eq!(string_id(&subset.data, 4), 393);
        let font = Font::parse(&subset.data).unwrap();
        assert_eq!(font.strings, [&b"Full"[..], b"", b"two"]);
        assert_eq!(font.name, b"Test");
        assert_eq!(font.top.get(op::UNIQUE_ID), None);

        let subset = run(&test_font(&Keys::Cids), &[4], CffKeying::Preserve);
        assert!(subset.is_cid_keyed);
        let ids: Vec<u16> = (0..5).map(|glyph| string_id(&subset.data, glyph)).collect();
        assert_eq!(ids, [0, 10, 11, 20, 21]);
        let font = Font::parse(&subset.data).unwrap();
        assert_eq!(font.strings, [&b"Adobe"[..], b"Japan1", b""]);
    }

    #[test]
    fn identity_keying_gives_cids_that_equal_glyph_ids() {
        for keys in [Keys::Names, Keys::Cids] {
            let subset = run(&test_font(&keys), &[1], CffKeying::Identity);
            assert!(subset.is_cid_keyed);
            assert!(CffFontRef::new(&subset.data, 0, None).unwrap().is_cid());
            assert_eq!(string_id(&subset.data, 4), 4);
            let font = Font::parse(&subset.data).unwrap();
            assert_eq!(font.top.numbers(op::ROS), [394, 395, 0]);
            assert_eq!(font.strings[3..], [&b"Adobe"[..], b"Identity"]);
            assert_eq!(font.top.numbers(op::CID_COUNT), [5]);
        }
    }

    #[test]
    fn standard_strings_follow_the_encoding() {
        assert_eq!(standard_string(b' '), Some(1));
        assert_eq!(standard_string(b'A'), Some(34));
        assert_eq!(standard_string(0xC2), Some(125));
        assert_eq!(standard_string(0xFB), Some(149));
        assert_eq!(standard_string(0), None);
    }

    #[test]
    fn dictionaries_keep_real_numbers_and_stop_at_damage() {
        // -2.25 as in Technical Note 5176, then 1000, then a reserved byte.
        let data = [30, 0xE2, 0xA2, 0x5F, 12, 7, 250, 124, 1, 31, 5];
        let dict = Dict::parse(&data);
        assert_eq!(dict.write_without(&[]), data[..9]);
        assert_eq!(dict.numbers(0x0C07), [0]);
        assert_eq!(dict.numbers(1), [1000]);
        assert!(Dict::parse(&[28, 1]).entries.is_empty());
        assert_eq!(read_operand(&[254, 124], 0), Some((Some(-1000), 2)));
        assert_eq!(read_operand(&[28, 0xD8, 0xF0], 0), Some((Some(-10000), 3)));
    }

    #[test]
    fn charsets_and_selections_round_trip() {
        let ids = [0, 5, 6, 7, 3, u16::MAX, 0];
        assert_eq!(read_charset(&write_charset(&ids), ids.len()), ids);
        assert_eq!(read_charset(&[], 3), [0, 0, 0]);
        let selected = [1, 1, 0, 2, 2, 2];
        let data = write_fd_select(&selected).unwrap();
        assert_eq!(read_fd_select(&data, 6).unwrap(), selected);
        assert_eq!(read_fd_select(&[0, 4, 5], 3).unwrap(), [4, 5, 0]);
    }

    #[test]
    fn index_items_never_overlap() {
        // Offsets 1, 200, 2, 3 over two bytes of data.
        let data = [0, 3, 1, 1, 200, 2, 3, 7, 8];
        let (items, end) = read_index(&data, 0).unwrap();
        assert_eq!(items, [&[7, 8][..], &[], &[]]);
        assert_eq!(end, 9);
        assert!(read_index(&[0, 3, 5, 1], 0).is_none());
        assert!(read_index(&[0xFF, 0xFF, 4], 0).is_none());
        assert!(read_index(&[], usize::MAX).is_none());
    }

    #[test]
    fn subroutines_that_call_themselves_end() {
        let mut data = name_keyed_font();
        // Local subroutine 0 becomes a call of itself.
        let at = data
            .windows(4)
            .position(|bytes| bytes == [189, 139, 5, 11])
            .unwrap();
        data[at..at + 4].copy_from_slice(&[32, 10, 32, 10]);
        let subset = run(&data, &[1], CffKeying::Preserve);
        // All subroutines are kept, because the glyph could not be followed.
        let font = Font::parse(&subset.data).unwrap();
        assert_eq!(font.global_subrs[0], [140, 140, 21, 11]);
    }

    #[test]
    fn damaged_fonts_do_not_panic() {
        let glyphs = (0..5).collect();
        for keys in [Keys::Names, Keys::Cids] {
            let data = test_font(&keys);
            for keying in [CffKeying::Preserve, CffKeying::Identity] {
                for cut in 0..data.len() {
                    let _ = subset(&data[..cut], &glyphs, keying);
                }
                for index in 0..data.len() {
                    for value in [0, 1, 0x7F, 0xFF] {
                        let mut data = data.clone();
                        data[index] = value;
                        let _ = subset(&data, &glyphs, keying);
                    }
                }
            }
        }
    }
}
