//! The two ways in which the text of a Mobipocket book is compressed.

use super::records::{Records, u16_at, u32_at};
use crate::ReflowError;

/// Unpacks a record of `PalmDOC` data.
///
/// References that lead to before the start of the record are left out.
pub(super) fn palmdoc(data: &[u8], out: &mut Vec<u8>) {
    let base = out.len();
    let mut at = 0;
    while let Some(&byte) = data.get(at) {
        at += 1;
        match byte {
            1..=8 => {
                let end = (at + usize::from(byte)).min(data.len());
                out.extend_from_slice(&data[at..end]);
                at = end;
            }
            0 | 9..=0x7F => out.push(byte),
            0x80..=0xBF => {
                let Some(&low) = data.get(at) else {
                    break;
                };
                at += 1;
                let pair = usize::from(byte & 0x3F) << 8 | usize::from(low);
                let (distance, length) = (pair >> 3, (pair & 7) + 3);
                if distance == 0 || distance > out.len() - base {
                    continue;
                }
                for _ in 0..length {
                    out.push(out[out.len() - distance]);
                }
            }
            0xC0.. => {
                out.push(b' ');
                out.push(byte ^ 0x80);
            }
        }
    }
}

/// Bytes that the phrases of one book may take together.
const MAX_PHRASES: usize = 64 << 20;
/// Phrases made of phrases nest at most this deep.
const MAX_NESTING: usize = 32;

/// What the first eight bits of a code say.
#[derive(Debug, Clone, Copy, Default)]
struct Prefix {
    length: u32,
    /// Whether the code is no longer than eight bits.
    is_whole: bool,
    /// Largest code of this length, with ones after it.
    largest: u64,
}

#[derive(Debug, Clone)]
struct Phrase {
    text: Vec<u8>,
    /// Whether the text still has to be unpacked.
    is_packed: bool,
}

/// The tables of Huffman-coded text, from the `HUFF` and `CDIC` records.
#[derive(Debug)]
pub(super) struct Huffman {
    prefixes: Vec<Prefix>,
    /// Smallest and largest code of each length from 1 on.
    ranges: Vec<(u64, u64)>,
    phrases: Vec<Phrase>,
    /// Bytes of the phrases unpacked so far.
    unpacked: usize,
}

const DAMAGED: ReflowError = ReflowError::Corrupt("huffman tables of the text");

impl Huffman {
    /// Reads the tables from `count` records starting at `first`.
    pub(super) fn new(records: &Records, first: usize, count: usize) -> Result<Self, ReflowError> {
        let table = records.get(first).ok_or(DAMAGED)?;
        if !table.starts_with(b"HUFF") {
            return Err(DAMAGED);
        }
        let offset = |at| {
            u32_at(table, at)
                .and_then(|offset| usize::try_from(offset).ok())
                .ok_or(DAMAGED)
        };
        let (prefix_at, range_at) = (offset(8)?, offset(12)?);
        // Fills the code up to 32 bits with ones.
        let largest = |code: u32, length: u32| ((u64::from(code) + 1) << (32 - length)) - 1;
        let mut prefixes = Vec::with_capacity(256);
        for index in 0..256 {
            let value = u32_at(table, prefix_at.saturating_add(index * 4)).ok_or(DAMAGED)?;
            let length = value & 0x1F;
            if length == 0 {
                return Err(DAMAGED);
            }
            prefixes.push(Prefix {
                length,
                is_whole: value & 0x80 != 0,
                largest: largest(value >> 8, length),
            });
        }
        let mut ranges = Vec::with_capacity(32);
        for index in 0..32 {
            let at = range_at.saturating_add(index * 8);
            let length = index as u32 + 1;
            let least = u32_at(table, at).ok_or(DAMAGED)?;
            let most = u32_at(table, at.saturating_add(4)).ok_or(DAMAGED)?;
            ranges.push((u64::from(least) << (32 - length), largest(most, length)));
        }
        let mut huffman = Self {
            prefixes,
            ranges,
            phrases: Vec::new(),
            unpacked: 0,
        };
        for index in 1..count {
            let record = first
                .checked_add(index)
                .and_then(|index| records.get(index))
                .ok_or(DAMAGED)?;
            huffman.add_phrases(record).ok_or(DAMAGED)?;
        }
        Ok(huffman)
    }

    fn add_phrases(&mut self, record: &[u8]) -> Option<()> {
        if !record.starts_with(b"CDIC") {
            return None;
        }
        let total = usize::try_from(u32_at(record, 8)?).ok()?;
        let bits = u32_at(record, 12)?;
        let count = 1_usize
            .checked_shl(bits)?
            .min(total.saturating_sub(self.phrases.len()));
        let body = record.get(16..)?;
        for index in 0..count {
            let at = usize::from(u16_at(body, index.checked_mul(2)?)?);
            let head = u16_at(body, at)?;
            let end = at + 2 + usize::from(head & 0x7FFF);
            self.phrases.push(Phrase {
                text: body.get(at + 2..end)?.to_vec(),
                is_packed: head & 0x8000 == 0,
            });
        }
        Some(())
    }

    /// Unpacks a record.
    pub(super) fn unpack(
        &mut self,
        data: &[u8],
        out: &mut Vec<u8>,
        limit: usize,
    ) -> Result<(), ReflowError> {
        self.decode(data, out, limit, 0)
    }

    fn decode(
        &mut self,
        data: &[u8],
        out: &mut Vec<u8>,
        limit: usize,
        depth: usize,
    ) -> Result<(), ReflowError> {
        if depth > MAX_NESTING {
            return Err(ReflowError::LimitExceeded("nested phrases of the text"));
        }
        let bits = data.len() * 8;
        let mut at = 0;
        while at < bits {
            // The next 32 bits, with zeros after the end.
            let window = (0..5).fold(0_u64, |window, index| {
                let byte = data.get(at / 8 + index).copied().unwrap_or(0);
                window << 8 | u64::from(byte)
            });
            let code = window >> (8 - at % 8) & 0xFFFF_FFFF;
            let prefix = self.prefixes[(code >> 24) as usize];
            let (length, largest) = if prefix.is_whole {
                (prefix.length, prefix.largest)
            } else {
                let start = prefix.length as usize - 1;
                let found = self.ranges[start..]
                    .iter()
                    .position(|(least, _)| code >= *least)
                    .ok_or(DAMAGED)?;
                (prefix.length + found as u32, self.ranges[start + found].1)
            };
            at += length as usize;
            if at > bits {
                break;
            }
            let index = largest.checked_sub(code).ok_or(DAMAGED)? >> (32 - length);
            let index = usize::try_from(index).map_err(|_| DAMAGED)?;
            self.settle(index, limit, depth)?;
            let phrase = self.phrases.get(index).ok_or(DAMAGED)?;
            if out.len() + phrase.text.len() > limit {
                return Err(ReflowError::LimitExceeded("text of the book"));
            }
            out.extend_from_slice(&phrase.text);
        }
        Ok(())
    }

    /// Unpacks a phrase the first time it is used.
    fn settle(&mut self, index: usize, limit: usize, depth: usize) -> Result<(), ReflowError> {
        let phrase = self.phrases.get_mut(index).ok_or(DAMAGED)?;
        if !phrase.is_packed {
            return Ok(());
        }
        // A phrase that contains itself finds an empty one.
        phrase.is_packed = false;
        let packed = std::mem::take(&mut phrase.text);
        let mut text = Vec::new();
        self.decode(&packed, &mut text, limit.min(MAX_PHRASES), depth + 1)?;
        self.unpacked += text.len();
        if self.unpacked > MAX_PHRASES {
            return Err(ReflowError::LimitExceeded("phrases of the text"));
        }
        if let Some(phrase) = self.phrases.get_mut(index) {
            phrase.text = text;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palmdoc_data_is_unpacked() {
        let mut out = Vec::new();
        // Text, a space with a letter, a reference 3 back with length 4, and a literal byte.
        palmdoc(
            &[b'a', b'b', 0xC0 | b'c', 0x80, 3 << 3 | 1, 1, 0xE9],
            &mut out,
        );
        assert_eq!(out, b"ab cb cb\xE9");
        out.clear();
        palmdoc(&[b'a', 0xBF, 0xFF, b'b', 0x80], &mut out);
        assert_eq!(out, b"ab");
    }

    /// One phrase, for which every single bit stands.
    fn tables() -> Huffman {
        let prefix = |is_high: bool| Prefix {
            length: 1,
            is_whole: true,
            largest: if is_high { 0xFFFF_FFFF } else { 0x7FFF_FFFF },
        };
        Huffman {
            prefixes: (0..256).map(|index| prefix(index >= 128)).collect(),
            ranges: vec![(0, 0); 32],
            phrases: vec![Phrase {
                text: b"x".to_vec(),
                is_packed: false,
            }],
            unpacked: 0,
        }
    }

    #[test]
    fn huffman_codes_become_phrases() {
        let mut out = Vec::new();
        tables().unpack(&[0xFF], &mut out, 100).expect("valid data");
        assert_eq!(out, b"xxxxxxxx");
        assert!(tables().unpack(&[0xFF], &mut Vec::new(), 7).is_err());
    }

    #[test]
    fn packed_phrases_are_unpacked_once_and_never_loop() {
        let mut huffman = tables();
        // The phrase consists of itself.
        huffman.phrases[0] = Phrase {
            text: vec![0xFF],
            is_packed: true,
        };
        let mut out = Vec::new();
        huffman.unpack(&[0xFF], &mut out, 100).expect("valid data");
        assert!(out.is_empty());
    }
}
