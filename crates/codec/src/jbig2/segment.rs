//! Segment headers and the fields that several kinds of segment share (T.88, 7.2 and 7.4).

use super::bitmap::Operator;
use super::generic::Offset;
use crate::CodecError;
use crate::bits::Bits;

const TRUNCATED: CodecError = CodecError::Corrupt("JBIG2 data ends too soon");
const BAD_HEADER: CodecError = CodecError::Corrupt("JBIG2 segment header");

/// The kind of a generic region that is drawn at once. Only it may have an unknown length.
const IMMEDIATE_GENERIC_REGION: u32 = 38;

/// Reads a big-endian number of 1 to 4 bytes.
pub(super) fn number(bits: &mut Bits<'_>, bytes: u32) -> Result<u32, CodecError> {
    bits.read(bytes * 8).ok_or(TRUNCATED)
}

/// Reads the positions of `N` adaptive pixels.
pub(super) fn offsets<const N: usize>(bits: &mut Bits<'_>) -> Result<[Offset; N], CodecError> {
    let mut offsets = [(0, 0); N];
    for offset in &mut offsets {
        // Signed bytes.
        let [x, y] = [number(bits, 1)?, number(bits, 1)?].map(|byte| i16::from(byte as u8 as i8));
        *offset = (x, y);
    }
    Ok(offsets)
}

#[derive(Debug, Clone)]
pub(super) struct SegmentHeader {
    pub(super) number: u32,
    pub(super) kind: u32,
    /// 0 for segments that belong to no single page.
    pub(super) page: u32,
    /// Numbers of the segments this one uses.
    pub(super) referred: Vec<u32>,
    /// Length of the data, or `None` if only the data itself shows where it ends.
    pub(super) length: Option<usize>,
}

impl SegmentHeader {
    pub(super) fn parse(bits: &mut Bits<'_>) -> Result<Self, CodecError> {
        let own_number = number(bits, 4)?;
        let flags = number(bits, 1)?;
        let count = match bits.read(3).ok_or(TRUNCATED)? {
            // The long form has a bit for each segment, and one for this segment.
            7 => {
                let count = bits.read(29).ok_or(TRUNCATED)?;
                bits.take_bytes(count as usize / 8 + 1).ok_or(TRUNCATED)?;
                count
            }
            count @ 0..=4 => {
                bits.align();
                count
            }
            _ => return Err(BAD_HEADER),
        };
        let number_bytes = match own_number {
            0..=256 => 1,
            257..=65_536 => 2,
            _ => 4,
        };
        let referred = (0..count)
            .map(|_| number(bits, number_bytes))
            .collect::<Result<Vec<_>, _>>()?;
        let page = number(bits, if flags & 0x40 == 0 { 1 } else { 4 })?;
        let length = number(bits, 4)?;
        Ok(Self {
            number: own_number,
            kind: flags & 0x3F,
            page,
            referred,
            length: (length != u32::MAX).then_some(length as usize),
        })
    }

    /// Takes the data of this segment, or what there is of it.
    pub(super) fn take_data<'a>(&self, bits: &mut Bits<'a>) -> Result<&'a [u8], CodecError> {
        let rest = bits.rest();
        let length = match self.length {
            Some(length) => length,
            None if self.kind == IMMEDIATE_GENERIC_REGION => open_length(rest),
            None => return Err(BAD_HEADER),
        };
        Ok(bits.take_bytes(length.min(rest.len())).unwrap_or(rest))
    }
}

/// Finds the end of a generic region of unknown length: a marker, then the number of rows.
fn open_length(data: &[u8]) -> usize {
    /// Bytes before the coded data, up to and including the flags.
    const HEADER: usize = 18;
    let uses_mmr = data.get(HEADER - 1).is_some_and(|flags| flags & 1 != 0);
    let marker = if uses_mmr { [0x00, 0x00] } else { [0xFF, 0xAC] };
    let coded = data.get(HEADER..).unwrap_or_default();
    match coded.windows(2).position(|pair| pair == marker) {
        Some(position) => HEADER + position + 2 + 4,
        None => data.len(),
    }
}

/// Where a region goes on the page (7.4.1).
#[derive(Debug, Clone, Copy)]
pub(super) struct RegionInfo {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) operator: Operator,
}

impl RegionInfo {
    pub(super) fn parse(bits: &mut Bits<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            width: number(bits, 4)?,
            height: number(bits, 4)?,
            // Positions are unsigned, but no page is that large, and some encoders write
            // negative numbers.
            x: number(bits, 4)? as i32,
            y: number(bits, 4)? as i32,
            operator: Operator::from_bits(number(bits, 1)? & 7),
        })
    }
}
