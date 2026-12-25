use super::Failure;
use super::bits::Bits;

const MAX_LENGTH: usize = 15;
/// Codes up to this length are found with one lookup.
const QUICK_LENGTH: usize = 10;

/// A canonical Huffman code with code lengths up to 15 bits.
pub(super) struct Huffman {
    /// For each length, the first 15-bit value past the codes of that length.
    limits: [u32; MAX_LENGTH + 1],
    /// For each length, the first code, and the position of its symbol in `symbols`.
    firsts: [(u32, usize); MAX_LENGTH + 1],
    /// Symbols by code length, then by number.
    symbols: Vec<u16>,
    /// The length and symbol for each value of the next bits; length 0 if the code is longer.
    quick: Vec<(u8, u16)>,
}

impl Huffman {
    /// Builds the code from the code length of each symbol; 0 means that a symbol is not used.
    pub(super) fn new(lengths: &[u8]) -> Self {
        let mut counts = [0_u32; MAX_LENGTH + 1];
        for &length in lengths {
            counts[usize::from(length).min(MAX_LENGTH)] += 1;
        }
        counts[0] = 0;
        let mut limits = [0; MAX_LENGTH + 1];
        let mut firsts = [(0, 0); MAX_LENGTH + 1];
        let mut code = 0_u32;
        let mut position = 0;
        for length in 1..=MAX_LENGTH {
            code <<= 1;
            firsts[length] = (code, position);
            code += counts[length];
            position += counts[length] as usize;
            limits[length] = code << (MAX_LENGTH - length);
        }
        let symbols = (1..=MAX_LENGTH)
            .flat_map(|wanted| {
                lengths
                    .iter()
                    .enumerate()
                    .filter(move |(_, length)| usize::from(**length) == wanted)
                    .map(|(symbol, _)| symbol as u16)
            })
            .collect();

        let mut code = Self {
            limits,
            firsts,
            symbols,
            quick: Vec::new(),
        };
        code.quick = (0..1_u32 << QUICK_LENGTH)
            .map(|prefix| {
                code.search(prefix << (MAX_LENGTH - QUICK_LENGTH), 1..=QUICK_LENGTH)
                    .unwrap_or_default()
            })
            .collect();
        code
    }

    /// Finds the code at the start of 15 bits, trying some code lengths.
    fn search(&self, bits: u32, mut lengths: std::ops::RangeInclusive<usize>) -> Option<(u8, u16)> {
        let length = lengths.find(|&length| bits < self.limits[length])?;
        let (first, position) = self.firsts[length];
        let offset = (bits >> (MAX_LENGTH - length)).checked_sub(first)?;
        let symbol = self.symbols.get(position + offset as usize)?;
        Some((length as u8, *symbol))
    }

    /// Reads one symbol.
    pub(super) fn decode(&self, bits: &mut Bits<'_>) -> Result<usize, Failure> {
        let next = bits.peek(MAX_LENGTH as u32);
        let quick = self.quick[(next >> (MAX_LENGTH - QUICK_LENGTH)) as usize];
        let found = if quick.0 > 0 {
            Some(quick)
        } else {
            self.search(next, QUICK_LENGTH + 1..=MAX_LENGTH)
        };
        let (length, symbol) = found.ok_or(Failure::Damaged("compressed data has a wrong code"))?;
        bits.skip(u32::from(length));
        Ok(usize::from(symbol))
    }
}

/// Reads the code lengths of RAR 2.9 to 5.0 into `lengths`, which holds those of the block before,
/// or zeros. A length is stored as the difference from the earlier one.
pub(super) fn read_code_lengths(bits: &mut Bits<'_>, lengths: &mut [u8]) -> Result<(), Failure> {
    // The lengths are themselves packed with a small code of 20 symbols.
    let mut levels = [0_u8; 20];
    let mut at = 0;
    while at < levels.len() {
        let length = bits.take(4) as u8;
        let zeros = if length == 15 { bits.take(4) } else { 0 };
        if zeros > 0 {
            at += zeros as usize + 2;
        } else {
            levels[at] = length;
            at += 1;
        }
    }
    let code = Huffman::new(&levels);

    let mut at = 0;
    while at < lengths.len() {
        bits.check()?;
        let symbol = code.decode(bits)?;
        if symbol < 16 {
            lengths[at] = (lengths[at] + symbol as u8) & 15;
            at += 1;
            continue;
        }
        // 16 and 17 repeat the length before; 18 and 19 write zeros.
        let count = if symbol % 2 == 0 {
            3 + bits.take(3)
        } else {
            11 + bits.take(7)
        };
        let value = if symbol >= 18 {
            0
        } else {
            at.checked_sub(1)
                .map(|before| lengths[before])
                .ok_or(Failure::Damaged("compressed data repeats nothing"))?
        };
        let end = lengths.len().min(at + count as usize);
        lengths[at..end].fill(value);
        at = end;
    }
    bits.check()
}

/// Reads the extra bits of a match length and returns the length, counting from 0.
pub(super) fn read_length(slot: usize, bits: &mut Bits<'_>) -> u64 {
    if slot < 8 {
        return slot as u64;
    }
    // Slots stay below 44, so this is at most 9.
    let extra = slot as u32 / 4 - 1;
    ((4 | (slot as u64 & 3)) << extra) + u64::from(bits.take(extra))
}

/// The last four match distances, the newest first.
#[derive(Debug, Default)]
pub(super) struct RecentDistances([u64; 4]);

impl RecentDistances {
    pub(super) fn add(&mut self, distance: u64) {
        self.0.rotate_right(1);
        self.0[0] = distance;
    }

    /// Returns a distance by its age, 0 to 3.
    pub(super) fn get(&self, age: usize) -> u64 {
        self.0[age]
    }

    /// Returns a distance by its age, 0 to 3, and makes it the newest.
    pub(super) fn reuse(&mut self, age: usize) -> u64 {
        self.0[..=age].rotate_right(1);
        self.0[0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_short_and_long_codes() {
        // Lengths 1, 2, ... 14, 15, 15 make a complete code: 0, 10, 110, ...
        let mut lengths: Vec<u8> = (1..=15).collect();
        lengths.push(15);
        let code = Huffman::new(&lengths);
        let mut bits = Bits::new(&[0b0101_1011, 0xFF, 0xFF, 0b1111_0000]);
        assert_eq!(code.decode(&mut bits).ok(), Some(0));
        assert_eq!(code.decode(&mut bits).ok(), Some(1));
        assert_eq!(code.decode(&mut bits).ok(), Some(2));
        assert_eq!(code.decode(&mut bits).ok(), Some(15));
        assert_eq!(code.decode(&mut bits).ok(), Some(7));
    }

    #[test]
    fn length_slots_follow_the_table() {
        let mut zeros = Bits::new(&[0; 64]);
        let bases: Vec<u64> = [7, 8, 11, 12, 27]
            .into_iter()
            .map(|slot| read_length(slot, &mut zeros))
            .collect();
        assert_eq!(bases, [7, 8, 14, 16, 224]);
    }

    #[test]
    fn reused_distances_move_to_the_front() {
        let mut recent = RecentDistances::default();
        for distance in [1, 2, 3, 4] {
            recent.add(distance);
        }
        assert_eq!(recent.reuse(2), 2);
        assert_eq!(recent.0, [2, 4, 3, 1]);
        assert_eq!(recent.get(3), 1);
    }

    #[test]
    fn broken_codes_do_not_panic() {
        for lengths in [&[0_u8; 20][..], &[1; 300], &[15; 300], &[3], &[]] {
            let code = Huffman::new(lengths);
            let mut bits = Bits::new(&[0xFF, 0x00, 0xA5, 0xFF, 0xFF, 0xFF]);
            for _ in 0..20 {
                let _ = code.decode(&mut bits);
            }
        }
    }
}
