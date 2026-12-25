//! The compression of RAR 5.0.

use super::bits::Bits;
use super::filter::{CallFormat, Filter, FilterKind};
use super::huffman::{Huffman, RecentDistances, read_code_lengths, read_length};
use super::window::Window;
use super::{Failure, Unpacker};

const MAIN: usize = 306;
const DISTANCE: usize = 64;
const LOW: usize = 16;
const REPEAT: usize = 44;

const FLAG_HAS_CODES: u8 = 0x80;
const FLAG_LAST_BLOCK: u8 = 0x40;

/// Largest part of a file that one filter may change.
const MAX_FILTER_LENGTH: u32 = 0x40_0000;

/// Unpacks RAR 5.0 data.
pub(super) struct Rar50 {
    codes: Option<Codes>,
    recent: RecentDistances,
    last_length: u64,
}

struct Codes {
    main: Huffman,
    distance: Huffman,
    /// The lowest four bits of long distances.
    low: Huffman,
    repeat: Huffman,
}

impl Codes {
    fn read(bits: &mut Bits<'_>) -> Result<Self, Failure> {
        let mut lengths = [0; MAIN + DISTANCE + LOW + REPEAT];
        read_code_lengths(bits, &mut lengths)?;
        let (main, rest) = lengths.split_at(MAIN);
        let (distance, rest) = rest.split_at(DISTANCE);
        let (low, repeat) = rest.split_at(LOW);
        Ok(Self {
            main: Huffman::new(main),
            distance: Huffman::new(distance),
            low: Huffman::new(low),
            repeat: Huffman::new(repeat),
        })
    }

    fn read_distance(&self, bits: &mut Bits<'_>) -> Result<u64, Failure> {
        let slot = self.distance.decode(bits)?;
        if slot < 4 {
            return Ok(slot as u64 + 1);
        }
        // Slots stay below 64, so this is at most 30.
        let extra = slot as u32 / 2 - 1;
        let base = 1 + ((2 | (slot as u64 & 1)) << extra);
        if extra < 4 {
            return Ok(base + u64::from(bits.take(extra)));
        }
        let high = u64::from(bits.take(extra - 4)) << 4;
        Ok(base + high + self.low.decode(bits)? as u64)
    }
}

/// A run of compressed data with its own size.
struct Block<'data> {
    flags: u8,
    bits: Bits<'data>,
    /// Offset of the next block.
    end: usize,
}

impl<'data> Block<'data> {
    /// Reads the block that starts at `at`, or returns `None` if there is no valid one.
    fn read(packed: &'data [u8], at: usize) -> Option<Self> {
        let [flags, checksum] = *packed.get(at..)?.first_chunk()?;
        let size_length = usize::from((flags >> 3) & 3) + 1;
        if size_length == 4 {
            return None;
        }
        let start = at + 2 + size_length;
        let size_bytes = packed.get(at + 2..start)?;
        let expected = size_bytes.iter().fold(0x5A ^ flags, |sum, byte| sum ^ byte);
        if expected != checksum {
            return None;
        }
        let size = size_bytes
            .iter()
            .rev()
            .fold(0_usize, |size, &byte| (size << 8) | usize::from(byte));
        // The last byte is used only in part.
        let length = (size as u64 * 8 + u64::from(flags & 7) + 1).saturating_sub(8);
        Some(Self {
            flags,
            bits: Bits::with_length(packed.get(start..)?, length),
            end: start + size,
        })
    }
}

impl Rar50 {
    pub(super) fn new() -> Self {
        Self {
            codes: None,
            recent: RecentDistances::default(),
            last_length: 0,
        }
    }

    fn unpack_block(
        &mut self,
        bits: &mut Bits<'_>,
        size: u64,
        window: &mut Window,
        filters: &mut Vec<Filter>,
    ) -> Result<(), Failure> {
        let codes = self
            .codes
            .as_ref()
            .ok_or(Failure::Damaged("compressed data has no code table"))?;
        while bits.remaining() > 0 && window.written() < size {
            let symbol = codes.main.decode(bits)?;
            let (length, distance) = match symbol {
                0..=255 => {
                    window.push(symbol as u8);
                    continue;
                }
                256 => {
                    filters.push(read_filter(bits, window.written())?);
                    continue;
                }
                257 => (self.last_length, self.recent.get(0)),
                258..=261 => {
                    let distance = self.recent.reuse(symbol - 258);
                    let slot = codes.repeat.decode(bits)?;
                    (2 + read_length(slot, bits), distance)
                }
                _ => {
                    let length = 2 + read_length(symbol - 262, bits);
                    let distance = codes.read_distance(bits)?;
                    self.recent.add(distance);
                    // Far matches are never as short as near ones, so their length is stored
                    // smaller.
                    let bonus = u64::from(distance > 0x100)
                        + u64::from(distance > 0x2000)
                        + u64::from(distance > 0x40000);
                    (length + bonus, distance)
                }
            };
            bits.check()?;
            // The first match may repeat "the last one" although there is none.
            if length > 0 {
                self.last_length = length;
                window.copy(length.min(size - window.written()), distance)?;
            }
        }
        Ok(())
    }
}

impl Unpacker for Rar50 {
    fn unpack(
        &mut self,
        packed: &[u8],
        size: u64,
        window: &mut Window,
    ) -> Result<Vec<Filter>, Failure> {
        let mut filters = Vec::new();
        let mut at = 0;
        while window.written() < size {
            let mut block = Block::read(packed, at)
                .ok_or(Failure::Damaged("a block of compressed data is missing"))?;
            if block.flags & FLAG_HAS_CODES != 0 {
                self.codes = Some(Codes::read(&mut block.bits)?);
            }
            self.unpack_block(&mut block.bits, size, window, &mut filters)?;
            if block.flags & FLAG_LAST_BLOCK != 0 {
                break;
            }
            at = block.end;
        }
        Ok(filters)
    }
}

/// Reads a filter. `written` is how much of the file is done.
fn read_filter(bits: &mut Bits<'_>, written: u64) -> Result<Filter, Failure> {
    let start = read_number(bits);
    let length = read_number(bits);
    let kind = match bits.take(3) {
        0 => FilterKind::Delta {
            channels: bits.take(5) as usize + 1,
        },
        code @ (1 | 2) => FilterKind::X86 {
            jumps: code == 2,
            format: CallFormat::Rar5,
        },
        3 => FilterKind::Arm,
        _ => FilterKind::Unknown,
    };
    bits.check()?;
    if length > MAX_FILTER_LENGTH {
        return Err(Failure::Damaged("a filter is too large"));
    }
    Ok(Filter {
        start: written + u64::from(start),
        length: length as usize,
        kind,
    })
}

/// Reads a number of one to four bytes, the lowest first.
fn read_number(bits: &mut Bits<'_>) -> u32 {
    let count = bits.take(2) + 1;
    (0..count).fold(0, |number, index| number | (bits.take(8) << (8 * index)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_headers_are_checked() {
        // Two bytes of data, of which the last has three used bits.
        let mut packed = vec![0x42, 0x5A ^ 0x42 ^ 2, 2, 0xAB, 0xE0];
        let block = Block::read(&packed, 0).expect("header is valid");
        assert_eq!(block.bits.remaining(), 11);
        assert_eq!(block.end, 5);
        packed[1] ^= 1;
        assert!(Block::read(&packed, 0).is_none());
        assert!(Block::read(&packed, 9).is_none());
    }

    #[test]
    fn numbers_start_with_the_low_byte() {
        // The count 2, then 0x34, then 0x12.
        let mut bits = Bits::new(&[0b0100_1101, 0b0000_0100, 0b1000_0000]);
        assert_eq!(read_number(&mut bits), 0x1234);
    }

    #[test]
    fn data_without_codes_is_damaged() {
        let packed = [0x40, 0x5A ^ 0x40 ^ 1, 1, 0xFF];
        let result = Rar50::new().unpack(&packed, 9, &mut Window::default());
        assert!(matches!(result, Err(Failure::Damaged(_))));
    }
}
