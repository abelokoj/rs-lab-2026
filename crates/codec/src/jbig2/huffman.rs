//! Huffman tables of JBIG2 (T.88, annex B).

use crate::CodecError;
use crate::bits::Bits;

const TRUNCATED: CodecError = CodecError::Corrupt("JBIG2 data ends too soon");
const BAD_TABLE: CodecError = CodecError::Corrupt("JBIG2 Huffman table");

/// The longest prefix a table may use.
const MAX_PREFIX: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `low` plus the bits that follow.
    Normal,
    /// `low` minus the bits that follow.
    Below,
    /// The out-of-band value.
    OutOfBand,
}

/// One line of a table: a prefix and the values it introduces.
#[derive(Debug, Clone, Copy)]
struct Line {
    /// Prefix length; 0 if the line is not used.
    prefix: u8,
    /// Number of bits after the prefix.
    range: u8,
    low: i32,
    kind: Kind,
}

const fn normal(prefix: u8, range: u8, low: i32) -> Line {
    Line {
        prefix,
        range,
        low,
        kind: Kind::Normal,
    }
}

/// Every value from `low` down.
const fn below(prefix: u8, low: i32) -> Line {
    Line {
        prefix,
        range: 32,
        low,
        kind: Kind::Below,
    }
}

const fn out_of_band(prefix: u8) -> Line {
    Line {
        prefix,
        range: 0,
        low: 0,
        kind: Kind::OutOfBand,
    }
}

/// The standard tables B.1 to B.15.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standard {
    B1,
    B2,
    B3,
    B4,
    B5,
    B6,
    B7,
    B8,
    B9,
    B10,
    B11,
    B12,
    B13,
    B14,
    B15,
}

impl Standard {
    #[rustfmt::skip]
    fn lines(self) -> &'static [Line] {
        match self {
            Self::B1 => const { &[
                normal(1, 4, 0), normal(2, 8, 16), normal(3, 16, 272), normal(3, 32, 65808),
            ] },
            Self::B2 => const { &[
                normal(1, 0, 0), normal(2, 0, 1), normal(3, 0, 2), normal(4, 3, 3),
                normal(5, 6, 11), normal(6, 32, 75), out_of_band(6),
            ] },
            Self::B3 => const { &[
                normal(8, 8, -256), normal(1, 0, 0), normal(2, 0, 1), normal(3, 0, 2),
                normal(4, 3, 3), normal(5, 6, 11), below(8, -257), normal(7, 32, 75),
                out_of_band(6),
            ] },
            Self::B4 => const { &[
                normal(1, 0, 1), normal(2, 0, 2), normal(3, 0, 3), normal(4, 3, 4),
                normal(5, 6, 12), normal(5, 32, 76),
            ] },
            Self::B5 => const { &[
                normal(7, 8, -255), normal(1, 0, 1), normal(2, 0, 2), normal(3, 0, 3),
                normal(4, 3, 4), normal(5, 6, 12), below(7, -256), normal(6, 32, 76),
            ] },
            Self::B6 => const { &[
                normal(5, 10, -2048), normal(4, 9, -1024), normal(4, 8, -512),
                normal(4, 7, -256), normal(5, 6, -128), normal(5, 5, -64), normal(4, 5, -32),
                normal(2, 7, 0), normal(3, 7, 128), normal(3, 8, 256), normal(4, 9, 512),
                normal(4, 10, 1024), below(6, -2049), normal(6, 32, 2048),
            ] },
            Self::B7 => const { &[
                normal(4, 9, -1024), normal(3, 8, -512), normal(4, 7, -256), normal(5, 6, -128),
                normal(5, 5, -64), normal(4, 5, -32), normal(4, 5, 0), normal(5, 5, 32),
                normal(5, 6, 64), normal(4, 7, 128), normal(3, 8, 256), normal(3, 9, 512),
                normal(3, 10, 1024), below(5, -1025), normal(5, 32, 2048),
            ] },
            Self::B8 => const { &[
                normal(8, 3, -15), normal(9, 1, -7), normal(8, 1, -5), normal(9, 0, -3),
                normal(7, 0, -2), normal(4, 0, -1), normal(2, 1, 0), normal(5, 0, 2),
                normal(6, 0, 3), normal(3, 4, 4), normal(6, 1, 20), normal(4, 4, 22),
                normal(4, 5, 38), normal(5, 6, 70), normal(5, 7, 134), normal(6, 7, 262),
                normal(7, 8, 390), normal(6, 10, 646), below(9, -16), normal(9, 32, 1670),
                out_of_band(2),
            ] },
            Self::B9 => const { &[
                normal(8, 4, -31), normal(9, 2, -15), normal(8, 2, -11), normal(9, 1, -7),
                normal(7, 1, -5), normal(4, 1, -3), normal(3, 1, -1), normal(3, 1, 1),
                normal(5, 1, 3), normal(6, 1, 5), normal(3, 5, 7), normal(6, 2, 39),
                normal(4, 5, 43), normal(4, 6, 75), normal(5, 7, 139), normal(5, 8, 267),
                normal(6, 8, 523), normal(7, 9, 779), normal(6, 11, 1291), below(9, -32),
                normal(9, 32, 3339), out_of_band(2),
            ] },
            Self::B10 => const { &[
                normal(7, 4, -21), normal(8, 0, -5), normal(7, 0, -4), normal(5, 0, -3),
                normal(2, 2, -2), normal(5, 0, 2), normal(6, 0, 3), normal(7, 0, 4),
                normal(8, 0, 5), normal(2, 6, 6), normal(5, 5, 70), normal(6, 5, 102),
                normal(6, 6, 134), normal(6, 7, 198), normal(6, 8, 326), normal(6, 9, 582),
                normal(6, 10, 1094), normal(7, 11, 2118), below(8, -22), normal(8, 32, 4166),
                out_of_band(2),
            ] },
            Self::B11 => const { &[
                normal(1, 0, 1), normal(2, 1, 2), normal(4, 0, 4), normal(4, 1, 5),
                normal(5, 1, 7), normal(5, 2, 9), normal(6, 2, 13), normal(7, 2, 17),
                normal(7, 3, 21), normal(7, 4, 29), normal(7, 5, 45), normal(7, 6, 77),
                normal(7, 32, 141),
            ] },
            Self::B12 => const { &[
                normal(1, 0, 1), normal(2, 0, 2), normal(3, 1, 3), normal(5, 0, 5),
                normal(5, 1, 6), normal(6, 1, 8), normal(7, 0, 10), normal(7, 1, 11),
                normal(7, 2, 13), normal(7, 3, 17), normal(7, 4, 25), normal(8, 5, 41),
                normal(8, 32, 73),
            ] },
            Self::B13 => const { &[
                normal(1, 0, 1), normal(3, 0, 2), normal(4, 0, 3), normal(5, 0, 4),
                normal(4, 1, 5), normal(3, 3, 7), normal(6, 1, 15), normal(6, 2, 17),
                normal(6, 3, 21), normal(6, 4, 29), normal(6, 5, 45), normal(7, 6, 77),
                normal(7, 32, 141),
            ] },
            Self::B14 => const { &[
                normal(3, 0, -2), normal(3, 0, -1), normal(1, 0, 0), normal(3, 0, 1),
                normal(3, 0, 2),
            ] },
            Self::B15 => const { &[
                normal(7, 4, -24), normal(6, 2, -8), normal(5, 1, -4), normal(4, 0, -2),
                normal(3, 0, -1), normal(1, 0, 0), normal(3, 0, 1), normal(4, 0, 2),
                normal(5, 1, 3), normal(6, 2, 5), normal(7, 4, 9), below(7, -25),
                normal(7, 32, 25),
            ] },
        }
    }
}

/// Prefixes of one length. They are consecutive numbers.
#[derive(Debug, Clone, Copy, Default)]
struct Group {
    first_code: u64,
    /// Place of the first line in [`HuffmanTable::lines`].
    first_line: usize,
    count: usize,
}

/// A table ready for decoding.
#[derive(Debug, Clone)]
pub(super) struct HuffmanTable {
    /// The lines in use, by prefix length and then by code.
    lines: Vec<Line>,
    /// By prefix length less 1.
    groups: [Group; MAX_PREFIX],
}

impl HuffmanTable {
    pub(super) fn standard(table: Standard) -> Self {
        Self::new(table.lines().to_vec())
    }

    /// Makes a table that maps codes of the given lengths to 0, 1, 2 and so on.
    pub(super) fn from_lengths(lengths: &[u8]) -> Self {
        let lines = (0..).zip(lengths).map(|(i, &length)| normal(length, 0, i));
        Self::new(lines.collect())
    }

    /// Makes a table for plain binary numbers of `length` bits, from 1 to 32.
    pub(super) fn binary(length: u8) -> Self {
        // The first bit is the prefix, so two lines cover every number.
        let range = length.saturating_sub(1).min(30);
        Self::new(vec![normal(1, range, 0), normal(1, range, 1 << range)])
    }

    /// Assigns the prefixes (B.3). Lines longer than [`MAX_PREFIX`] can never be reached.
    fn new(mut lines: Vec<Line>) -> Self {
        lines.retain(|line| (1..=MAX_PREFIX).contains(&line.prefix.into()));
        lines.sort_by_key(|line| line.prefix);
        let mut groups = [Group::default(); MAX_PREFIX];
        let mut group = Group::default();
        for (prefix, slot) in (1_u8..).zip(&mut groups) {
            group = Group {
                first_code: (group.first_code + group.count as u64) << 1,
                first_line: group.first_line + group.count,
                count: 0,
            };
            let rest = lines.get(group.first_line..).unwrap_or_default();
            group.count = rest.partition_point(|line| line.prefix == prefix);
            *slot = group;
        }
        Self { lines, groups }
    }

    /// Reads a table segment (B.2).
    pub(super) fn parse(data: &[u8]) -> Result<Self, CodecError> {
        let mut bits = Bits::new(data);
        let mut read = |n| bits.read(n).ok_or(TRUNCATED);
        let flags = read(8)?;
        let prefix_bits = ((flags >> 1) & 7) + 1;
        let range_bits = ((flags >> 4) & 7) + 1;
        let lowest = read(32)? as i32;
        let highest = i64::from(read(32)? as i32);
        let mut lines = Vec::new();
        let mut low = i64::from(lowest);
        while low < highest {
            let prefix = read(prefix_bits)? as u8;
            let range = read(range_bits)? as u8;
            if range > 32 {
                return Err(BAD_TABLE);
            }
            lines.push(normal(prefix, range, low as i32));
            low += 1 << range;
        }
        lines.push(below(read(prefix_bits)? as u8, lowest.wrapping_sub(1)));
        let above = i32::try_from(low).unwrap_or(i32::MAX);
        lines.push(normal(read(prefix_bits)? as u8, 32, above));
        if flags & 1 != 0 {
            lines.push(out_of_band(read(prefix_bits)? as u8));
        }
        Ok(Self::new(lines))
    }

    /// Reads one value, or `None` for the out-of-band value.
    pub(super) fn decode(&self, bits: &mut Bits<'_>) -> Result<Option<i32>, CodecError> {
        let mut code = 0;
        for group in &self.groups {
            code = (code << 1) | u64::from(bits.read(1).ok_or(TRUNCATED)?);
            let place = code.checked_sub(group.first_code);
            let Some(place) = place.filter(|&place| place < group.count as u64) else {
                continue;
            };
            let line = self
                .lines
                .get(group.first_line + place as usize)
                .ok_or(BAD_TABLE)?;
            let offset = i64::from(bits.read(line.range.into()).ok_or(TRUNCATED)?);
            let value = match line.kind {
                Kind::Normal => i64::from(line.low) + offset,
                Kind::Below => i64::from(line.low) - offset,
                Kind::OutOfBand => return Ok(None),
            };
            return i32::try_from(value)
                .map(Some)
                .map_err(|_| CodecError::Corrupt("JBIG2 integer is out of range"));
        }
        Err(CodecError::Corrupt("invalid JBIG2 Huffman code"))
    }

    /// Reads a value where the out-of-band value is not allowed.
    pub(super) fn value(&self, bits: &mut Bits<'_>) -> Result<i32, CodecError> {
        self.decode(bits)?
            .ok_or(CodecError::Corrupt("JBIG2 integer is missing"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(table: &HuffmanTable, code: &str) -> Result<Option<i32>, CodecError> {
        let mut data = vec![0; code.len().div_ceil(8)];
        for (i, bit) in code.bytes().enumerate() {
            data[i / 8] |= (bit - b'0') << (7 - i % 8);
        }
        table.decode(&mut Bits::new(&data))
    }

    #[test]
    fn standard_tables_have_the_prefixes_the_standard_prints() {
        let cases = [
            (Standard::B1, "00101", Some(5)),
            (Standard::B1, "1000000001", Some(17)),
            (Standard::B2, "111111", None),
            (Standard::B3, "1111111011111111", Some(-1)),
            (Standard::B3, "111110", None),
            (Standard::B6, "000000011", Some(3)),
            (Standard::B8, "01", None),
            (Standard::B8, "000", Some(0)),
            (Standard::B14, "100", Some(-2)),
            (Standard::B15, "0", Some(0)),
        ];
        for (table, code, expected) in cases {
            let decoded = decode(&HuffmanTable::standard(table), code);
            assert_eq!(decoded, Ok(expected), "{table:?} {code}");
        }
        let zeros = "0".repeat(31);
        let low = decode(
            &HuffmanTable::standard(Standard::B6),
            &format!("111110{zeros}1"),
        );
        assert_eq!(low, Ok(Some(-2050)));
    }

    #[test]
    fn standard_tables_use_every_code() {
        use Standard::*;
        for table in [
            B1, B2, B3, B4, B5, B6, B7, B8, B9, B10, B11, B12, B13, B14, B15,
        ] {
            let space: u64 = table
                .lines()
                .iter()
                .map(|line| 1_u64 << (32 - line.prefix))
                .sum();
            assert_eq!(space, 1 << 32, "{table:?}");
        }
    }

    #[test]
    fn custom_table_matches_table_b1() {
        // B.1 written as a table segment: HTPS 3, HTRS 5, from 0 to 65808.
        let mut bits = String::from("01000100");
        bits += &format!("{:032b}{:032b}", 0, 65808);
        for (prefix, range) in [(1, 4), (2, 8), (3, 16)] {
            bits += &format!("{prefix:03b}{range:05b}");
        }
        bits += "000"; // no values below
        bits += "011"; // values above
        let data: Vec<u8> = bits
            .as_bytes()
            .chunks(8)
            .map(|byte| {
                let value = byte
                    .iter()
                    .fold(0, |value, bit| (value << 1) | (bit - b'0'));
                value << (8 - byte.len())
            })
            .collect();
        let table = HuffmanTable::parse(&data).unwrap();
        assert_eq!(decode(&table, "1000000001"), Ok(Some(17)));
        assert_eq!(decode(&table, &format!("111{:032b}", 2)), Ok(Some(65810)));
    }

    #[test]
    fn hostile_tables_and_codes_fail_cleanly() {
        assert!(HuffmanTable::parse(&[0xFF; 9]).is_err());
        assert!(HuffmanTable::parse(&[]).is_err());
        let overfull = HuffmanTable::from_lengths(&[1; 100]);
        assert_eq!(decode(&overfull, "1"), Ok(Some(1)));
        let empty = HuffmanTable::from_lengths(&[0, 0]);
        assert!(decode(&empty, &"1".repeat(40)).is_err());
    }
}
