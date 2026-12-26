//! CCITT fax coding: Group 3 in one and two dimensions, and Group 4 (ITU-T T.4 and T.6).
//!
//! A row is held as the list of its *changes*: the positions where the color differs from the
//! pixel to the left, starting from an imaginary white pixel. So entries at even places start
//! black runs and entries at odd places start white ones.

use std::sync::LazyLock;

use crate::bits::Bits;
use crate::{CcittParams, CodecError, Decoded};

/// Codes for white runs of 0 to 63 pixels, then of 64 to 1728 in steps of 64.
#[rustfmt::skip]
const WHITE: [&str; 91] = [
    "00110101", "000111", "0111", "1000", "1011", "1100", "1110", "1111", "10011", "10100",
    "00111", "01000", "001000", "000011", "110100", "110101", "101010", "101011", "0100111",
    "0001100", "0001000", "0010111", "0000011", "0000100", "0101000", "0101011", "0010011",
    "0100100", "0011000", "00000010", "00000011", "00011010", "00011011", "00010010", "00010011",
    "00010100", "00010101", "00010110", "00010111", "00101000", "00101001", "00101010",
    "00101011", "00101100", "00101101", "00000100", "00000101", "00001010", "00001011",
    "01010010", "01010011", "01010100", "01010101", "00100100", "00100101", "01011000",
    "01011001", "01011010", "01011011", "01001010", "01001011", "00110010", "00110011",
    "00110100", "11011", "10010", "010111", "0110111", "00110110", "00110111", "01100100",
    "01100101", "01101000", "01100111", "011001100", "011001101", "011010010", "011010011",
    "011010100", "011010101", "011010110", "011010111", "011011000", "011011001", "011011010",
    "011011011", "010011000", "010011001", "010011010", "011000", "010011011",
];

/// Codes for black runs, in the same order as [`WHITE`].
#[rustfmt::skip]
const BLACK: [&str; 91] = [
    "0000110111", "010", "11", "10", "011", "0011", "0010", "00011", "000101", "000100",
    "0000100", "0000101", "0000111", "00000100", "00000111", "000011000", "0000010111",
    "0000011000", "0000001000", "00001100111", "00001101000", "00001101100", "00000110111",
    "00000101000", "00000010111", "00000011000", "000011001010", "000011001011", "000011001100",
    "000011001101", "000001101000", "000001101001", "000001101010", "000001101011",
    "000011010010", "000011010011", "000011010100", "000011010101", "000011010110",
    "000011010111", "000001101100", "000001101101", "000011011010", "000011011011",
    "000001010100", "000001010101", "000001010110", "000001010111", "000001100100",
    "000001100101", "000001010010", "000001010011", "000000100100", "000000110111",
    "000000111000", "000000100111", "000000101000", "000001011000", "000001011001",
    "000000101011", "000000101100", "000001011010", "000001100110", "000001100111", "0000001111",
    "000011001000", "000011001001", "000001011011", "000000110011", "000000110100",
    "000000110101", "0000001101100", "0000001101101", "0000001001010", "0000001001011",
    "0000001001100", "0000001001101", "0000001110010", "0000001110011", "0000001110100",
    "0000001110101", "0000001110110", "0000001110111", "0000001010010", "0000001010011",
    "0000001010100", "0000001010101", "0000001011010", "0000001011011", "0000001100100",
    "0000001100101",
];

/// Codes for runs of 1792 to 2560 pixels of either color, in steps of 64.
#[rustfmt::skip]
const LONG: [&str; 13] = [
    "00000001000", "00000001100", "00000001101", "000000010010", "000000010011", "000000010100",
    "000000010101", "000000010110", "000000010111", "000000011100", "000000011101",
    "000000011110", "000000011111",
];

/// The longest run code, in bits.
const LONGEST_CODE: u32 = 13;
/// The longest run one code stands for.
const LONGEST_RUN: u32 = 2560;

/// A bit pattern and its length.
#[derive(Debug, Clone, Copy)]
struct Code {
    bits: u32,
    length: u32,
}

/// The end-of-line code. Two in a row end a Group 4 image.
const END_OF_LINE: Code = Code {
    bits: 1,
    length: 12,
};
const PASS: Code = Code { bits: 1, length: 4 };
const HORIZONTAL: Code = Code { bits: 1, length: 3 };
/// Vertical modes, for offsets of -3 to 3.
const VERTICAL: [Code; 7] = [
    Code {
        bits: 0b10,
        length: 7,
    },
    Code {
        bits: 0b10,
        length: 6,
    },
    Code {
        bits: 0b10,
        length: 3,
    },
    Code { bits: 1, length: 1 },
    Code {
        bits: 0b11,
        length: 3,
    },
    Code {
        bits: 0b11,
        length: 6,
    },
    Code {
        bits: 0b11,
        length: 7,
    },
];

/// Run codes of both colors: index 0 is white, 1 is black.
struct RunCodes {
    /// By place in the tables above, with [`LONG`] after the 91 others.
    encode: [Vec<Code>; 2],
    /// Run length and code length by the next [`LONGEST_CODE`] bits. Length 0 marks no code.
    decode: [Vec<(u16, u8)>; 2],
}

static RUN_CODES: LazyLock<RunCodes> = LazyLock::new(|| {
    let encode = [&WHITE, &BLACK].map(|table| {
        let codes = table.iter().chain(&LONG);
        codes
            .map(|text| Code {
                bits: text
                    .bytes()
                    .fold(0, |bits, b| (bits << 1) | u32::from(b == b'1')),
                length: text.len() as u32,
            })
            .collect::<Vec<_>>()
    });
    let decode = [&encode[0], &encode[1]].map(|codes| {
        let mut lookup = vec![(0, 0); 1 << LONGEST_CODE];
        for (place, code) in codes.iter().enumerate() {
            let run = if place < 64 { place } else { (place - 63) * 64 };
            let spare = LONGEST_CODE - code.length;
            let first = (code.bits << spare) as usize;
            lookup[first..first + (1 << spare)].fill((run as u16, code.length as u8));
        }
        lookup
    });
    RunCodes { encode, decode }
});

/// Why a row could not be read to its end.
struct BadCode;

/// The two-dimensional coding modes.
enum Mode {
    Pass,
    Horizontal,
    /// The offset of the change from the one above it.
    Vertical(i32),
}

/// How a row is coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dimensions {
    /// On its own.
    One,
    /// Relative to the row above.
    Two,
}

/// Whether a row's codes fit its width exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    Exact,
    TooLong,
}

/// What stands at the start of a row.
enum RowStart {
    EndOfLine,
    /// Nothing but zeros up to the end of the data.
    OnlyPadding,
    Row,
}

/// Reads rows of codes.
struct RowDecoder<'a> {
    bits: Bits<'a>,
    columns: u32,
    /// Changes of the row above, all below `columns`.
    reference: Vec<u32>,
    /// Changes of the row being read.
    current: Vec<u32>,
}

impl<'a> RowDecoder<'a> {
    fn new(data: &'a [u8], columns: u32) -> Self {
        Self {
            bits: Bits::new(data),
            columns,
            reference: Vec::new(),
            current: Vec::new(),
        }
    }

    /// Consumes `code` if it comes next.
    fn accept(&mut self, code: Code) -> bool {
        let found = self.bits.remaining() >= code.length as usize
            && self.bits.peek(code.length) == code.bits;
        if found {
            self.bits.skip(code.length as usize);
        }
        found
    }

    /// Consumes an end-of-line code, with any number of zeros before it, if one comes next.
    fn row_start(&mut self) -> RowStart {
        const ZEROS: usize = END_OF_LINE.length as usize - 1;
        let mut ahead = self.bits.clone();
        let mut zeros = 0;
        while ahead.remaining() > 0 {
            let run = ahead.peek(32).leading_zeros() as usize;
            zeros += run.min(ahead.remaining());
            ahead.skip(run);
            if run < 32 && ahead.remaining() > 0 {
                if zeros < ZEROS {
                    return RowStart::Row;
                }
                ahead.skip(1);
                self.bits = ahead;
                return RowStart::EndOfLine;
            }
        }
        RowStart::OnlyPadding
    }

    /// Reads the bit that says how a row of mixed Group 3 is coded.
    fn tag(&mut self) -> Option<Dimensions> {
        Some(match self.bits.read(1)? {
            1 => Dimensions::One,
            _ => Dimensions::Two,
        })
    }

    /// Moves to the next end-of-line code, or to the end of the data.
    fn skip_to_end_of_line(&mut self) {
        while self.bits.remaining() > 0 && self.bits.peek(END_OF_LINE.length) != END_OF_LINE.bits {
            // The code starts with 11 zeros, so it starts after the last one bit among these.
            let next = self.bits.peek(11);
            self.bits.skip(match next {
                0 => 1,
                _ => 11 - next.trailing_zeros() as usize,
            });
        }
    }

    fn mode(&mut self) -> Result<Mode, BadCode> {
        let (mode, length) = match self.bits.peek(7) {
            0b100_0000.. => (Mode::Vertical(0), 1),
            0b011_0000.. => (Mode::Vertical(1), 3),
            0b010_0000.. => (Mode::Vertical(-1), 3),
            0b001_0000.. => (Mode::Horizontal, 3),
            0b000_1000.. => (Mode::Pass, 4),
            0b000_0110.. => (Mode::Vertical(2), 6),
            0b000_0100.. => (Mode::Vertical(-2), 6),
            0b000_0011 => (Mode::Vertical(3), 7),
            0b000_0010 => (Mode::Vertical(-3), 7),
            _ => return Err(BadCode),
        };
        if self.bits.remaining() < length {
            return Err(BadCode);
        }
        self.bits.skip(length);
        Ok(mode)
    }

    /// Reads one run length: any number of make-up codes, then a terminating code.
    fn run(&mut self) -> Result<u32, BadCode> {
        let table = &RUN_CODES.decode[self.current.len() % 2];
        let mut total = 0_u32;
        loop {
            let next = self.bits.peek(LONGEST_CODE) as usize;
            let (run, length) = table.get(next).copied().unwrap_or_default();
            if length == 0 || self.bits.remaining() < usize::from(length) {
                return Err(BadCode);
            }
            self.bits.skip(length.into());
            total = total.saturating_add(run.into());
            if run < 64 {
                return Ok(total);
            }
        }
    }

    /// Changes color at `position`. Two changes at one place cancel out.
    fn change(&mut self, position: u32) {
        if self.current.last() == Some(&position) {
            self.current.pop();
        } else {
            self.current.push(position);
        }
    }

    /// Reads a run and changes color after it. Returns the new position.
    fn run_from(&mut self, start: u32) -> Result<u32, BadCode> {
        let end = start.saturating_add(self.run()?);
        self.change(end);
        Ok(end)
    }

    fn read_1d(&mut self) -> Result<Fit, BadCode> {
        self.current.clear();
        let mut position = 0;
        while position < self.columns {
            position = self.run_from(position)?;
        }
        Ok(self.fit(position))
    }

    fn read_2d(&mut self) -> Result<Fit, BadCode> {
        self.current.clear();
        // The position reached, or `None` for the imaginary pixel before the row.
        let mut position: Option<u32> = None;
        let mut place = 0;
        while position.is_none_or(|p| p < self.columns) {
            let start = position.unwrap_or(0);
            place = next_opposite(&self.reference, place, position, self.current.len() % 2);
            let b1 = self.reference.get(place).copied().unwrap_or(self.columns);
            position = Some(match self.mode()? {
                Mode::Vertical(offset) => {
                    let a1 = b1.checked_add_signed(offset).ok_or(BadCode)?;
                    if a1 < start {
                        return Err(BadCode);
                    }
                    self.change(a1);
                    a1
                }
                Mode::Horizontal => {
                    let middle = self.run_from(start)?;
                    self.run_from(middle)?
                }
                Mode::Pass => {
                    let b2 = self.reference.get(place + 1).copied();
                    b2.unwrap_or(self.columns)
                }
            });
        }
        Ok(self.fit(position.unwrap_or(0)))
    }

    fn fit(&self, end: u32) -> Fit {
        if end == self.columns {
            Fit::Exact
        } else {
            Fit::TooLong
        }
    }

    /// Reads a row and appends it to `out` with black as 1. It is then the reference row.
    ///
    /// A damaged row keeps the runs that were read and is white after them.
    fn read_row(&mut self, dimensions: Dimensions, out: &mut Vec<u8>) -> Result<Fit, BadCode> {
        let result = match dimensions {
            Dimensions::One => self.read_1d(),
            Dimensions::Two => self.read_2d(),
        };
        if result.is_err() && self.current.len() % 2 == 1 {
            self.current.pop();
        }
        while self.current.last().is_some_and(|&p| p >= self.columns) {
            self.current.pop();
        }
        std::mem::swap(&mut self.reference, &mut self.current);
        self.repeat_row(out);
        result
    }

    /// Appends the reference row to `out`.
    fn repeat_row(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.resize(start + self.columns.div_ceil(8) as usize, 0);
        let row = &mut out[start..];
        for run in self.reference.chunks(2) {
            fill_black(row, run[0], run.get(1).copied().unwrap_or(self.columns));
        }
    }
}

/// The first place at or after `place - 1` in `changes` that lies beyond `position` and starts a
/// run of the color opposite to `color`: 0 for white, 1 for black.
fn next_opposite(changes: &[u32], place: usize, position: Option<u32>, color: usize) -> usize {
    // A vertical mode can move back by up to 3 pixels, but by no more than one change.
    let mut place = place.saturating_sub(1);
    while let Some(&change) = changes.get(place) {
        if place % 2 == color && position.is_none_or(|p| change > p) {
            break;
        }
        place += 1;
    }
    place
}

/// Sets the bits from `start` to `end` in a row. `end` is at most the width of the row.
fn fill_black(row: &mut [u8], start: u32, end: u32) {
    if start >= end {
        return;
    }
    let (first, last) = ((start / 8) as usize, ((end - 1) / 8) as usize);
    let head = 0xFF_u8 >> (start % 8);
    let tail = 0xFF_u8 << (7 - (end - 1) % 8);
    if first == last {
        row[first] |= head & tail;
    } else {
        row[first] |= head;
        row[first + 1..last].fill(0xFF);
        row[last] |= tail;
    }
}

/// Decodes `CCITTFaxDecode` data, producing at most `limit` bytes.
pub(crate) fn decode(data: &[u8], params: &CcittParams, limit: usize) -> Decoded {
    if params.columns == 0 {
        return Decoded::failed(CodecError::Corrupt("fax image has no columns"));
    }
    let row_bytes = params.columns.div_ceil(8) as usize;
    let mut rows = RowDecoder::new(data, params.columns);
    let mut out = Vec::new();
    let mut damaged_rows = 0_u64;
    // In mixed Group 3, two-dimensional rows are useless after damage, until a 1-D row.
    let mut lost_reference = false;
    let mut row_count = 0_u64;
    let mut error = None;
    loop {
        if params.rows > 0 && row_count == u64::from(params.rows) {
            break;
        }
        let Some(dimensions) = begin_row(&mut rows, params, row_count == 0) else {
            if params.rows > 0 {
                error = Some(CodecError::Corrupt("fax image has too few rows"));
            }
            break;
        };
        if out.len() + row_bytes > limit {
            error = Some(CodecError::LimitExceeded);
            break;
        }
        row_count += 1;
        if lost_reference && dimensions == Dimensions::Two {
            rows.repeat_row(&mut out);
            rows.skip_to_end_of_line();
            continue;
        }
        let result = rows.read_row(dimensions, &mut out);
        lost_reference = result.is_err();
        if matches!(result, Ok(Fit::Exact)) {
            continue;
        }
        damaged_rows += 1;
        if result.is_err() {
            if params.k < 0 {
                // Every row depends on the one above, and nothing marks where rows start.
                error = Some(CodecError::Corrupt("invalid fax code"));
                break;
            }
            rows.skip_to_end_of_line();
        }
    }
    if damaged_rows > u64::from(params.damaged_rows_before_error) {
        error.get_or_insert(CodecError::Corrupt("damaged fax rows"));
    }
    if !params.black_is_1 {
        for byte in &mut out {
            *byte = !*byte;
        }
    }
    Decoded { data: out, error }
}

/// Reads what comes before a row. Returns how the row is coded, or `None` at the end of the image.
fn begin_row(
    rows: &mut RowDecoder<'_>,
    params: &CcittParams,
    is_first: bool,
) -> Option<Dimensions> {
    if params.encoded_byte_align && !params.end_of_line {
        rows.bits.align();
    }
    let mut ends_of_line = 0;
    let mut dimensions = if params.k == 0 {
        Dimensions::One
    } else {
        Dimensions::Two
    };
    loop {
        match rows.row_start() {
            RowStart::OnlyPadding => return None,
            RowStart::Row => break,
            RowStart::EndOfLine if params.k < 0 => return None,
            RowStart::EndOfLine => {
                ends_of_line += 1;
                if params.k > 0 {
                    dimensions = rows.tag()?;
                }
                // Two in a row have no row between them, so they start the end-of-block code.
                if ends_of_line > 1 && !is_first && params.end_of_block {
                    return None;
                }
            }
        }
    }
    if ends_of_line == 0 {
        if params.encoded_byte_align {
            rows.bits.align();
        }
        if params.k > 0 {
            dimensions = rows.tag()?;
        }
    }
    Some(dimensions)
}

/// Decodes one Group 4 bitmap inside a JBIG2 stream, with black as 1 and `width` at least 1.
///
/// Returns the rows, the number of bytes read including any end-of-block code, and an error if
/// the bitmap is incomplete; the missing rows are white then.
pub(crate) fn decode_mmr(
    data: &[u8],
    width: u32,
    height: u32,
) -> (Vec<u8>, usize, Option<CodecError>) {
    let mut rows = RowDecoder::new(data, width);
    let mut out = Vec::new();
    let mut error = None;
    for _ in 0..height {
        let result = rows.read_row(Dimensions::Two, &mut out);
        if !matches!(result, Ok(Fit::Exact)) {
            error = Some(CodecError::Corrupt("JBIG2 bitmap in fax coding"));
            break;
        }
    }
    out.resize(width.div_ceil(8) as usize * height as usize, 0);
    if rows.accept(END_OF_LINE) {
        rows.accept(END_OF_LINE);
    }
    (out, rows.bits.byte_position(), error)
}

/// Collects codes into bytes.
#[derive(Default)]
struct CodeWriter {
    out: Vec<u8>,
    bits: u64,
    count: u32,
}

impl CodeWriter {
    fn put(&mut self, code: Code) {
        self.bits = (self.bits << code.length) | u64::from(code.bits);
        self.count += code.length;
        while self.count >= 8 {
            self.count -= 8;
            self.out.push((self.bits >> self.count) as u8);
        }
    }

    fn run(&mut self, mut length: u32, color: usize) {
        let codes = &RUN_CODES.encode[color];
        while length >= LONGEST_RUN + 64 {
            self.put(codes[codes.len() - 1]);
            length -= LONGEST_RUN;
        }
        if length >= 64 {
            self.put(codes[63 + length as usize / 64]);
        }
        self.put(codes[length as usize % 64]);
    }

    fn align_byte(&mut self) {
        let rem = self.count % 8;
        if rem > 0 {
            self.put(Code {
                bits: 0,
                length: 8 - rem,
            });
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.align_byte();
        self.out
    }
}

/// Finds the changes in a row of `width` pixels with black as 1.
fn find_changes(row: &[u8], width: u32, changes: &mut Vec<u32>) {
    changes.clear();
    let mut color = 0;
    for (start, &byte) in (0..width).step_by(8).zip(row) {
        // A one bit marks each pixel that differs from the one before it.
        let mut edges = byte ^ ((byte >> 1) | (color << 7));
        color = byte & 1;
        while edges != 0 {
            let offset = edges.leading_zeros();
            edges &= !(0x80 >> offset);
            if start + offset < width {
                changes.push(start + offset);
            }
        }
    }
}

/// Encodes a bitmap in Group 3 one-dimensional Modified Huffman coding (`CCITTFaxDecode` `K = 0`).
///
/// `bitmap` holds one bit per pixel (`1` for black, `0` for white, matching [`encode_ccitt_g4`]),
/// packed MSB-first with each scanline padded to `width.div_ceil(8)` bytes. When `eol` is `true`,
/// each scanline is preceded by the 12-bit end-of-line code (`000000000001`). When `byte_align` is
/// `true`, zero fill bits are inserted before each scanline (ahead of `EOL` when `eol` is `true`)
/// so that the encoded run-length data of every scanline begins on a byte boundary. Six consecutive
/// `EOL` codes (`RTC`) close the stream.
#[must_use]
pub fn encode_ccitt_g3_1d(
    bitmap: &[u8],
    width: usize,
    height: usize,
    eol: bool,
    byte_align: bool,
) -> Vec<u8> {
    let Ok(width_u32) = u32::try_from(width) else {
        return Vec::new();
    };
    if width_u32 == 0 || height == 0 {
        return Vec::new();
    }
    let row_bytes = width.div_ceil(8);
    let mut writer = CodeWriter::default();
    let mut current = Vec::new();
    let blank_row = vec![0_u8; row_bytes];

    for row_idx in 0..height {
        if eol {
            if byte_align {
                let rem = (writer.count + END_OF_LINE.length) % 8;
                if rem > 0 {
                    writer.put(Code {
                        bits: 0,
                        length: 8 - rem,
                    });
                }
            }
            writer.put(END_OF_LINE);
        } else if byte_align {
            writer.align_byte();
        }

        let start = row_idx.saturating_mul(row_bytes);
        let row = bitmap
            .get(start..start.saturating_add(row_bytes))
            .unwrap_or(&blank_row);
        find_changes(row, width_u32, &mut current);
        let mut pos = 0_u32;
        let mut color = 0_usize;
        for &change in &current {
            writer.run(change - pos, color);
            pos = change;
            color = 1 - color;
        }
        writer.run(width_u32 - pos, color);
    }

    if byte_align {
        if eol {
            let rem = (writer.count + END_OF_LINE.length) % 8;
            if rem > 0 {
                writer.put(Code {
                    bits: 0,
                    length: 8 - rem,
                });
            }
        } else {
            writer.align_byte();
        }
    }
    for _ in 0..6 {
        writer.put(END_OF_LINE);
    }
    writer.finish()
}

/// Encodes a bitmap in Group 4 coding, for `CCITTFaxDecode` with `K` below 0.
///
/// `bits` holds one bit per pixel, 1 for black, and each row starts on a new byte. Because 1 is
/// black, the PDF stream needs `BlackIs1` set to true, or an image that is inverted first. An
/// end-of-block code closes the data.
///
/// # Errors
///
/// Fails if a dimension is 0 or `bits` is shorter than the dimensions need.
pub fn encode_ccitt_g4(bits: &[u8], width: u32, height: u32) -> Result<Vec<u8>, CodecError> {
    if width == 0 || height == 0 {
        return Err(CodecError::Unsupported("fax image without pixels"));
    }
    let row_bytes = width.div_ceil(8) as usize;
    let needed = row_bytes.checked_mul(height as usize);
    if needed.is_none_or(|needed| bits.len() < needed) {
        return Err(CodecError::Corrupt("bitmap is shorter than its dimensions"));
    }
    let mut writer = CodeWriter::default();
    let mut reference = Vec::new();
    let mut current = Vec::new();
    for row in bits.chunks_exact(row_bytes).take(height as usize) {
        find_changes(row, width, &mut current);
        encode_row_2d(&reference, &current, width, &mut writer);
        std::mem::swap(&mut reference, &mut current);
    }
    writer.put(END_OF_LINE);
    writer.put(END_OF_LINE);
    Ok(writer.finish())
}

fn encode_row_2d(reference: &[u32], current: &[u32], width: u32, writer: &mut CodeWriter) {
    let at = |changes: &[u32], place: usize| changes.get(place).copied().unwrap_or(width);
    let mut position: Option<u32> = None;
    // Places of the next change in each row.
    let (mut above, mut here) = (0, 0);
    while position.is_none_or(|p| p < width) {
        let color = here % 2;
        above = next_opposite(reference, above, position, color);
        let (b1, b2) = (at(reference, above), at(reference, above + 1));
        let a1 = at(current, here);
        if b2 < a1 {
            writer.put(PASS);
            position = Some(b2);
        } else if a1.abs_diff(b1) <= 3 {
            writer.put(VERTICAL[a1.wrapping_add(3).wrapping_sub(b1) as usize]);
            position = Some(a1);
            here += 1;
        } else {
            let a2 = at(current, here + 1);
            writer.put(HORIZONTAL);
            writer.run(a1 - position.unwrap_or(0), color);
            writer.run(a2 - a1, 1 - color);
            position = Some(a2);
            here += 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_ROWS: [u8; 12] = [
        0x00, 0x00, 0x0F, 0xF0, 0x1F, 0xE0, 0xFF, 0xFF, 0x00, 0x00, 0x55, 0x55,
    ];

    fn hex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn params(k: i32, columns: u32, rows: u32) -> CcittParams {
        CcittParams {
            k,
            columns,
            rows,
            black_is_1: true,
            ..CcittParams::default()
        }
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut state = 7_u32;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Sparse bytes make long runs, dense ones short runs.
                let byte = (state >> 24) as u8;
                if state & 0x7000 == 0 { byte } else { 0 }
            })
            .collect()
    }

    #[test]
    fn group_4_known_answer() {
        // libtiff decodes these bytes to the same rows.
        let encoded = hex("9b16941105cd4d41b91d11d11d11d11d11d02094004004");
        assert_eq!(encode_ccitt_g4(&TEST_ROWS, 16, 6).unwrap(), encoded);
        for rows in [0, 6] {
            let decoded = decode(&encoded, &params(-1, 16, rows), 100);
            assert_eq!((&decoded.data[..], decoded.error), (&TEST_ROWS[..], None));
        }
    }

    #[test]
    fn group_3_known_answers() {
        // Written by libtiff from the inverse of the test rows.
        let inverse = TEST_ROWS.map(|byte| !byte);
        let one = hex("0013505c004d5cd8009ad33001a8004d4170013543a1d0e8743a1d0e87");
        let mixed = hex("0019a82e002973800cd69980084861b800cd4170014a1ca1ca1ca1ca1ca1c104a0");
        for (k, encoded) in [(0, one), (4, mixed)] {
            let decoded = decode(&encoded, &params(k, 16, 6), 100);
            assert_eq!((&decoded.data[..], decoded.error), (&inverse[..], None));
            let white_is_1 = CcittParams {
                black_is_1: false,
                ..params(k, 16, 0)
            };
            assert_eq!(decode(&encoded, &white_is_1, 100).data, TEST_ROWS);
        }
    }

    #[test]
    fn group_4_round_trips() {
        for (width, height) in [
            (1_usize, 9_usize),
            (7, 5),
            (8, 8),
            (65, 40),
            (1728, 30),
            (9001, 7),
        ] {
            let mut bits = noise(width.div_ceil(8) * height);
            bits[0] = 0xFF;
            let padding = 0xFF_u8 << (width.next_multiple_of(8) - width);
            for last in bits
                .iter_mut()
                .skip(width.div_ceil(8) - 1)
                .step_by(width.div_ceil(8))
            {
                *last &= padding;
            }
            let encoded = encode_ccitt_g4(&bits, width as u32, height as u32).unwrap();
            let decoded = decode(&encoded, &params(-1, width as u32, 0), usize::MAX);
            assert_eq!(decoded.error, None, "{width} x {height}");
            assert!(decoded.data == bits, "{width} x {height}");
            let (mmr, used, error) = decode_mmr(&encoded, width as u32, height as u32);
            assert!(mmr == bits && error.is_none(), "{width} x {height}");
            assert_eq!(used, encoded.len());
        }
    }

    #[test]
    fn byte_aligned_rows_without_end_of_line_codes() {
        // Two rows of 8 pixels: 8 white; 3 white, 5 black. Each is padded to a whole byte.
        let encoded = [0b1001_1000, 0b1000_0011];
        let params = CcittParams {
            encoded_byte_align: true,
            ..params(0, 8, 2)
        };
        let decoded = decode(&encoded, &params, 100);
        assert_eq!((decoded.data, decoded.error), (vec![0x00, 0x1F], None));
    }

    #[test]
    fn group_3_resumes_after_a_damaged_row() {
        let row = "000000000001" // end of line
            .to_owned()
            + "1000" // 3 white
            + "0011"; // 5 black
        let damaged = "000000000001".to_owned() + "1000" + "000000001";
        let text = [&row[..], &damaged, &row].concat() + "0000000";
        let encoded: Vec<u8> = text
            .as_bytes()
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bits| bits.iter().fold(0, |byte, b| (byte << 1) | (b - b'0')))
            .collect();
        let strict = decode(&encoded, &params(0, 8, 3), 100);
        assert_eq!(strict.data, [0x1F, 0x00, 0x1F]);
        assert!(strict.error.is_some());
        let lenient = CcittParams {
            damaged_rows_before_error: 1,
            ..params(0, 8, 3)
        };
        assert_eq!(decode(&encoded, &lenient, 100).error, None);
    }

    #[test]
    fn hostile_input_is_bounded() {
        // Each one bit is a whole blank row.
        let bomb = decode(&[0xFF; 1000], &params(-1, 1 << 20, 0), 1 << 20);
        assert_eq!(bomb.error, Some(CodecError::LimitExceeded));
        assert_eq!(bomb.data.len(), 1 << 20);
        let wide = decode(&[0xFF; 9], &params(-1, u32::MAX, 0), 1000);
        assert_eq!(
            (wide.data.len(), wide.error),
            (0, Some(CodecError::LimitExceeded))
        );
        assert!(decode(&[1], &params(0, 0, 0), 10).error.is_some());
        for k in [-1, 0, 1] {
            for seed in 0..50 {
                let mut data = noise(300);
                data.rotate_left(seed);
                assert!(decode(&data, &params(k, 100, 0), 5000).data.len() <= 5000);
            }
        }
        let short = decode(&hex("9b1694"), &params(-1, 16, 6), 100);
        assert!(short.error.is_some() && short.data.starts_with(&TEST_ROWS[..2]));
    }

    #[test]
    fn encoder_refuses_bad_dimensions() {
        assert!(encode_ccitt_g4(&[0; 3], 16, 2).is_err());
        assert!(encode_ccitt_g4(&[], 0, 1).is_err());
        assert!(encode_ccitt_g4(&[], u32::MAX, u32::MAX).is_err());
    }

    #[test]
    fn group_3_1d_round_trips_all_framing_modes() {
        let inverse = TEST_ROWS.map(|byte| !byte);
        let known = hex("0013505c004d5cd8009ad33001a8004d4170013543a1d0e8743a1d0e87");
        let rtc = [0x00_u8, 0x10, 0x01, 0x00, 0x10, 0x01, 0x00, 0x10, 0x01];
        let got = encode_ccitt_g3_1d(&inverse, 16, 6, true, false);
        assert_eq!(&got[..known.len()], &known[..]);
        assert_eq!(&got[known.len()..], &rtc[..]);

        for (eol, byte_align) in [(false, false), (true, false), (false, true), (true, true)] {
            for (width, height) in [(1_usize, 7_usize), (7, 5), (16, 6), (65, 19), (3000, 5)] {
                let row_bytes = width.div_ceil(8);
                let mut bits = noise(row_bytes * height);
                bits[0] = 0xFF;
                let padding = 0xFF_u8 << (width.next_multiple_of(8) - width);
                for last in bits.iter_mut().skip(row_bytes - 1).step_by(row_bytes) {
                    *last &= padding;
                }
                let encoded = encode_ccitt_g3_1d(&bits, width, height, eol, byte_align);
                for rows in [0_u32, height as u32] {
                    let p = CcittParams {
                        k: 0,
                        end_of_line: eol,
                        encoded_byte_align: byte_align,
                        columns: width as u32,
                        rows,
                        end_of_block: true,
                        black_is_1: true,
                        damaged_rows_before_error: 0,
                    };
                    let decoded = decode(&encoded, &p, usize::MAX);
                    assert_eq!(
                        decoded.error, None,
                        "mode ({eol}, {byte_align}) size {width}x{height} rows={rows}"
                    );
                    assert_eq!(
                        decoded.data, bits,
                        "mode ({eol}, {byte_align}) size {width}x{height} rows={rows}"
                    );
                }
            }
        }
        assert!(encode_ccitt_g3_1d(&[], 0, 4, true, false).is_empty());
        assert!(encode_ccitt_g3_1d(&[], 8, 0, true, false).is_empty());
    }
}
