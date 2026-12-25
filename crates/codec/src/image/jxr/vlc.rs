//! Adaptive variable-length codes of JPEG XR (T.832 clauses 8.7 and 8.8).

use super::super::bytes::Bits;

/// Maps the next 8 bits to a value (upper half) and its code length (lower half).
pub(super) type Lookup = [u8; 256];

/// Builds a lookup table. Codes are given as bit strings in value order.
const fn lookup(codes: &[&str]) -> Lookup {
    let mut table = [0; 256];
    let mut value = 0;
    while value < codes.len() {
        let code = codes[value].as_bytes();
        let mut prefix = 0;
        let mut i = 0;
        while i < code.len() {
            prefix = prefix * 2 + (code[i] - b'0') as usize;
            i += 1;
        }
        let free = 8 - code.len();
        let mut rest = 0;
        while rest < 1 << free {
            table[(prefix << free) + rest] = (value as u8) << 4 | code.len() as u8;
            rest += 1;
        }
        value += 1;
    }
    table
}

/// Table 51.
pub(super) static VAL_DC_YUV: Lookup =
    lookup(&["10", "001", "00001", "0001", "11", "010", "00000", "011"]);
/// Table 55.
pub(super) static CBPLP_444: Lookup =
    lookup(&["0", "100", "1010", "1011", "1100", "1101", "1110", "1111"]);
/// Table 56.
pub(super) static CBPLP_SUBSAMPLED: Lookup = lookup(&["0", "10", "110", "111"]);
/// Table 62.
pub(super) static CHROMA_CBPHP: Lookup = lookup(&["1", "01", "00"]);
/// Table 63.
pub(super) static NUM_CHROMA_BLOCKS: Lookup = lookup(&["1", "01", "000", "001"]);
/// Table 64. The values are 3, 5, 6, 9, 10 and 12.
static REF_CBPHP: Lookup = lookup(&["00", "01", "100", "101", "110", "111"]);
/// Tables 76, 77 and 78: runs of at most 2, 3 and 4, less 1.
static SHORT_RUN: [Lookup; 3] = [
    lookup(&["1", "0"]),
    lookup(&["1", "01", "00"]),
    lookup(&["1", "01", "001", "000"]),
];
/// Table 79.
static RUN_INDEX: Lookup = lookup(&["1", "01", "001", "0000", "0001"]);
/// Table 81.
static INDEX_B: Lookup = lookup(&["0", "110", "10", "111"]);

/// An adaptive code: its tables, and how far each value leans toward the next table.
pub(super) struct Code {
    tables: &'static [Lookup],
    deltas: &'static [&'static [i8]],
}

/// Tables 52 and 86.
static ABS_LEVEL: Code = Code {
    tables: &[
        lookup(&["01", "10", "11", "001", "0001", "00000", "00001"]),
        lookup(&["1", "01", "001", "0001", "00001", "000000", "000001"]),
    ],
    deltas: &[&[1, 0, -1, -1, -1, -1, -1]],
};
/// Tables 59 and 89.
static NUM_CBPHP: Code = Code {
    tables: &[
        lookup(&["1", "01", "001", "0000", "0001"]),
        lookup(&["1", "000", "001", "010", "011"]),
    ],
    deltas: &[&[0, -1, 0, 1, 1]],
};
/// Tables 61 and 91.
static NUM_BLOCKS_YUV: Code = Code {
    tables: &[
        lookup(&[
            "010", "00000", "0010", "00001", "00010", "1", "011", "00011", "0011",
        ]),
        lookup(&[
            "1", "001", "010", "0001", "000001", "011", "00001", "0000000", "0000001",
        ]),
    ],
    deltas: &[&[2, 2, 1, 1, -1, -2, -2, -2, -3]],
};
/// Tables 80 and 88.
static INDEX_A: Code = Code {
    tables: &[
        lookup(&["1", "00000", "001", "00001", "01", "0001"]),
        lookup(&["01", "0000", "10", "0001", "11", "001"]),
        lookup(&["0000", "0001", "01", "10", "11", "001"]),
        lookup(&["00000", "00001", "01", "1", "0001", "001"]),
    ],
    deltas: &[
        &[-1, 1, 1, 1, 0, 1],
        &[-2, 0, 0, 2, 0, 0],
        &[-1, -1, 0, 1, -2, 0],
    ],
};
/// Tables 82 and 87.
static FIRST_INDEX: Code = Code {
    tables: &[
        lookup(&[
            "00001", "000001", "0000000", "0000001", "00100", "010", "00101", "1", "00110", "0001",
            "00111", "011",
        ]),
        lookup(&[
            "0010", "00010", "000000", "000001", "0011", "010", "00011", "11", "011", "100",
            "00001", "101",
        ]),
        lookup(&[
            "11", "001", "0000000", "0000001", "00001", "010", "0000010", "011", "100", "101",
            "0000011", "0001",
        ]),
        lookup(&[
            "001", "11", "0000000", "00001", "00010", "010", "0000001", "011", "00011", "100",
            "000001", "101",
        ]),
        lookup(&[
            "010", "1", "0000001", "0001", "0000010", "011", "00000000", "0010", "0000011", "0011",
            "00000001", "00001",
        ]),
    ],
    deltas: &[
        &[1, 1, 1, 1, 1, 0, 0, -1, 2, 1, 0, 0],
        &[2, 2, -1, -1, -1, 0, -2, -1, 0, 0, -2, -1],
        &[-1, 1, 0, 2, 0, 0, 0, 0, -2, 0, 1, 1],
        &[0, 1, 0, 1, -2, 0, -1, -1, -2, -1, -2, -2],
    ],
};

/// Reads one value of a fixed code.
pub(super) fn read(bits: &mut Bits<'_>, table: &Lookup) -> Option<usize> {
    let entry = table[bits.peek(8) as usize & 0xff];
    // Every table is complete, so the length is never 0.
    bits.skip(usize::from(entry & 0xf))?;
    Some(usize::from(entry >> 4))
}

/// `AdaptiveVLC`: a code that switches tables to follow the data.
#[derive(Clone)]
pub(super) struct Adaptive {
    code: &'static Code,
    table: usize,
    /// Leaning toward the table before and the table after.
    low: i32,
    high: i32,
}

impl Adaptive {
    pub(super) fn abs_level() -> Self {
        Self::new(&ABS_LEVEL)
    }

    pub(super) fn num_cbphp() -> Self {
        Self::new(&NUM_CBPHP)
    }

    /// `joint` is for formats that code luma and chroma together. The other formats use the
    /// same tables as `NUM_CBPHP`.
    pub(super) fn num_blocks(joint: bool) -> Self {
        Self::new(if joint { &NUM_BLOCKS_YUV } else { &NUM_CBPHP })
    }

    fn new(code: &'static Code) -> Self {
        Self {
            code,
            // Codes with only two tables start with the first, the others with the second.
            table: usize::from(code.tables.len() > 2),
            low: 0,
            high: 0,
        }
    }

    fn last_table(&self) -> usize {
        self.code.tables.len() - 1
    }

    /// Reads a value and notes which table would have suited it better.
    pub(super) fn read(&mut self, bits: &mut Bits<'_>) -> Option<usize> {
        let value = read(bits, &self.code.tables[self.table])?;
        let below = self.table.saturating_sub(1);
        let above = self.table.min(self.last_table() - 1);
        self.low += i32::from(self.code.deltas[below][value]);
        self.high += i32::from(self.code.deltas[above][value]);
        Some(value)
    }

    /// `AdaptVLCTable1` and `AdaptVLCTable2`: moves to a neighboring table if it fits better.
    pub(super) fn adapt(&mut self) {
        if self.low < -8 && self.table > 0 {
            self.table -= 1;
        } else if self.high > 8 && self.table < self.last_table() {
            self.table += 1;
        } else {
            self.low = self.low.clamp(-64, 64);
            self.high = self.high.clamp(-64, 64);
            return;
        }
        self.low = 0;
        self.high = 0;
    }
}

/// `DECODE_ABS_LEVEL`.
pub(super) fn abs_level(bits: &mut Bits<'_>, code: &mut Adaptive) -> Option<i32> {
    const FIRST: [u32; 6] = [2, 3, 4, 6, 10, 14];
    const EXTRA: [u32; 6] = [0, 0, 1, 2, 2, 2];
    let index = code.read(bits)?;
    let level = if let Some(&first) = FIRST.get(index) {
        first + bits.read(EXTRA[index])?
    } else {
        let mut extra = bits.read(4)? + 4;
        if extra == 19 {
            extra += bits.read(2)?;
            if extra == 22 {
                extra += bits.read(3)?;
            }
        }
        // `extra` is at most 29, so the sum stays below 2^31.
        2 + (1 << extra) + bits.read(extra)?
    };
    Some(level as i32)
}

/// Reads a sign and applies it.
pub(super) fn signed(bits: &mut Bits<'_>, value: i32) -> Option<i32> {
    Some(if bits.flag()? {
        value.wrapping_neg()
    } else {
        value
    })
}

/// `REFINE_CBPHP`: which 2 x 2 groups are coded, when `count` of them are.
pub(super) fn refine_cbphp(bits: &mut Bits<'_>, count: usize) -> Option<u32> {
    const PAIRS: [u32; 6] = [3, 5, 6, 9, 10, 12];
    Some(match count {
        1 => 1 << bits.read(2)?,
        2 => PAIRS[read(bits, &REF_CBPHP)?],
        3 => 0xf ^ 1 << bits.read(2)?,
        4 => 0xf,
        _ => 0,
    })
}

/// `DECODE_RUN`: a run of 1 to `max` zeros.
fn run(bits: &mut Bits<'_>, max: usize) -> Option<usize> {
    const RUN: [usize; 15] = [1, 2, 3, 5, 7, 1, 2, 3, 5, 7, 1, 2, 3, 4, 5];
    const EXTRA: [u32; 15] = [0, 0, 1, 1, 3, 0, 0, 1, 1, 2, 0, 0, 0, 0, 1];
    match max {
        0 => None,
        1 => Some(1),
        2..=4 => Some(read(bits, &SHORT_RUN[max - 2])? + 1),
        _ => {
            let bin = match max {
                5 | 6 => 2,
                7..=10 => 1,
                _ => 0,
            };
            let index = read(bits, &RUN_INDEX)? + 5 * bin;
            Some(RUN[index] + bits.read(EXTRA[index])? as usize)
        }
    }
}

/// The codes for runs and levels in one band.
#[derive(Clone)]
pub(super) struct BlockCoder {
    /// By luma or chroma.
    first: [Adaptive; 2],
    /// By luma or chroma, then by context.
    index: [[Adaptive; 2]; 2],
    /// By context.
    level: [Adaptive; 2],
}

/// The coefficients of a block: scan position and value.
pub(super) type Levels = [(u8, i32); 16];

impl BlockCoder {
    pub(super) fn new() -> Self {
        let index = || [Adaptive::new(&INDEX_A), Adaptive::new(&INDEX_A)];
        Self {
            first: [Adaptive::new(&FIRST_INDEX), Adaptive::new(&FIRST_INDEX)],
            index: [index(), index()],
            level: [Adaptive::abs_level(), Adaptive::abs_level()],
        }
    }

    pub(super) fn adapt(&mut self) {
        self.first
            .iter_mut()
            .chain(self.index.iter_mut().flatten())
            .chain(&mut self.level)
            .for_each(Adaptive::adapt);
    }

    /// `DECODE_BLOCK`: reads the coefficients of a block and returns how many there are.
    ///
    /// `class` is 0 for luma and 1 for chroma. The first scan position is `at`. All positions
    /// written are below 16.
    pub(super) fn read(
        &mut self,
        bits: &mut Bits<'_>,
        class: usize,
        mut at: usize,
        levels: &mut Levels,
    ) -> Option<usize> {
        let first = self.first[class].read(bits)?;
        let mut large = first & 2 != 0;
        // What follows: 0 for nothing, 1 for a coefficient, 2 for zeros and a coefficient.
        let mut next = first >> 2;
        let mut context = first & next & 1;
        let mut zeros = first & 1 == 0;
        let mut count = 0;
        loop {
            let negative = bits.flag()?;
            let level = if large {
                abs_level(bits, &mut self.level[context])?
            } else {
                1
            };
            if zeros {
                at += run(bits, 15_usize.checked_sub(at)?)?;
            }
            if at > 15 {
                return None;
            }
            *levels.get_mut(count)? = (at as u8, if negative { -level } else { level });
            count += 1;
            at += 1;
            if next == 0 {
                return Some(count);
            }
            // The run of the next coefficient comes before its index.
            if next == 2 {
                at += run(bits, 15_usize.checked_sub(at)?)?;
            }
            zeros = false;
            let index = match at + 1 {
                ..15 => self.index[class][context].read(bits)?,
                15 => read(bits, &INDEX_B)?,
                16 => bits.read(1)? as usize,
                _ => return None,
            };
            next = index >> 1;
            context &= next;
            large = index & 1 != 0;
        }
    }
}

/// An adaptive scan order (T.832 clause 8.11).
#[derive(Clone)]
pub(super) struct Scan {
    order: [u8; 16],
    totals: [u32; 16],
}

const SCAN_TOTALS: [u32; 16] = [0, 32, 30, 28, 26, 24, 22, 20, 18, 16, 14, 12, 10, 8, 6, 4];

impl Scan {
    /// `ScanOrder0`.
    pub(super) fn horizontal() -> Self {
        Self::new([0, 4, 1, 5, 8, 2, 9, 6, 12, 3, 10, 13, 7, 14, 11, 15])
    }

    /// `ScanOrder1`.
    pub(super) fn vertical() -> Self {
        Self::new([0, 1, 2, 5, 4, 3, 6, 9, 8, 7, 12, 15, 13, 10, 11, 14])
    }

    fn new(order: [u8; 16]) -> Self {
        Self {
            order,
            totals: SCAN_TOTALS,
        }
    }

    pub(super) fn reset_totals(&mut self) {
        self.totals = SCAN_TOTALS;
    }

    /// The place in the block of scan position `at`, which must be below 16.
    pub(super) fn place(&mut self, at: u8) -> usize {
        let at = usize::from(at);
        let place = self.order[at];
        self.totals[at] += 1;
        if at > 1 && self.totals[at] > self.totals[at - 1] {
            self.totals.swap(at, at - 1);
            self.order.swap(at, at - 1);
        }
        usize::from(place)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_is_complete() {
        let fixed = [
            &VAL_DC_YUV,
            &CBPLP_444,
            &CBPLP_SUBSAMPLED,
            &CHROMA_CBPHP,
            &NUM_CHROMA_BLOCKS,
            &REF_CBPHP,
            &RUN_INDEX,
            &INDEX_B,
        ];
        let adaptive = [
            &ABS_LEVEL,
            &NUM_CBPHP,
            &NUM_BLOCKS_YUV,
            &INDEX_A,
            &FIRST_INDEX,
        ];
        let tables = fixed
            .into_iter()
            .chain(&SHORT_RUN)
            .chain(adaptive.into_iter().flat_map(|code| code.tables));
        for (i, table) in tables.enumerate() {
            assert!(table.iter().all(|&entry| entry != 0), "table {i} has a gap");
        }
        for code in adaptive {
            assert_eq!(code.deltas.len() + 1, code.tables.len());
        }
    }

    #[test]
    fn a_lone_coefficient_is_read() {
        // FIRST_INDEX table 1 value 1 (no run, magnitude 1, last), then a minus sign.
        let data = [0b0001_0100];
        let mut levels = [(0, 0); 16];
        let count = BlockCoder::new().read(&mut Bits::new(&data), 0, 1, &mut levels);
        assert_eq!(count, Some(1));
        assert_eq!(levels[0], (1, -1));
    }

    #[test]
    fn a_common_position_moves_forward_in_the_scan() {
        let mut scan = Scan::horizontal();
        let first = scan.place(2);
        scan.place(2);
        scan.place(2);
        assert_eq!(first, 1);
        assert_eq!(scan.order[1], 1);
    }

    #[test]
    fn a_code_changes_tables_when_values_do_not_fit() {
        let mut code = Adaptive::abs_level();
        let data = [0b0101_0101; 4];
        let mut bits = Bits::new(&data);
        for _ in 0..9 {
            assert_eq!(code.read(&mut bits), Some(0));
        }
        code.adapt();
        assert_eq!(code.table, 1);
    }
}
