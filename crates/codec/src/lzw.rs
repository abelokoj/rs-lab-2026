//! `LZWDecode`: variable-length codes, most significant bit first, as in PDF and TIFF.

use crate::CodecError;
use crate::stream::{Engine, Status};

const CLEAR: usize = 256;
const END: usize = 257;
const FIRST_FREE: usize = 258;
const MIN_WIDTH: u32 = 9;
const MAX_WIDTH: u32 = 12;
const TABLE_SIZE: usize = 1 << MAX_WIDTH;

/// Strings by code. Each is another string plus one byte.
struct Table {
    prefix: [u16; TABLE_SIZE],
    last: [u8; TABLE_SIZE],
    first: [u8; TABLE_SIZE],
    length: [u16; TABLE_SIZE],
}

impl Table {
    fn new() -> Box<Self> {
        let mut table = Box::new(Self {
            prefix: [0; TABLE_SIZE],
            last: [0; TABLE_SIZE],
            first: [0; TABLE_SIZE],
            length: [0; TABLE_SIZE],
        });
        for byte in 0..=255 {
            let code = usize::from(byte);
            table.last[code] = byte;
            table.first[code] = byte;
            table.length[code] = 1;
        }
        table
    }

    /// Appends the string for `code`, writing it from its end.
    fn write(&self, code: usize, out: &mut Vec<u8>) {
        let start = out.len();
        out.resize(start + usize::from(self.length[code]), 0);
        let mut code = code;
        for byte in out[start..].iter_mut().rev() {
            *byte = self.last[code];
            code = usize::from(self.prefix[code]);
        }
    }
}

pub(crate) struct LzwDecoder {
    /// 1 if codes grow one code early, else 0.
    early: usize,
    table: Box<Table>,
    /// The next free code; never above `TABLE_SIZE`.
    next: usize,
    width: u32,
    previous: Option<usize>,
    bits: u32,
    bit_count: u32,
}

impl LzwDecoder {
    pub(crate) fn new(early_change: bool) -> Self {
        Self {
            early: usize::from(early_change),
            table: Table::new(),
            next: FIRST_FREE,
            width: MIN_WIDTH,
            previous: None,
            bits: 0,
            bit_count: 0,
        }
    }

    /// Writes the string for a code that is neither `CLEAR` nor `END`, and learns a new one.
    fn string(&mut self, code: usize, out: &mut Vec<u8>) -> Result<(), CodecError> {
        const BAD_CODE: CodecError = CodecError::Corrupt("LZW code is not in the table");
        let Some(previous) = self.previous else {
            out.push(u8::try_from(code).map_err(|_| BAD_CODE)?);
            self.previous = Some(code);
            return Ok(());
        };
        let first;
        if code < self.next {
            first = self.table.first[code];
            self.table.write(code, out);
        } else if code == self.next && self.next < TABLE_SIZE {
            // The string being defined right now: the previous one plus its own first byte.
            first = self.table.first[previous];
            self.table.write(previous, out);
            out.push(first);
        } else {
            return Err(BAD_CODE);
        }
        if self.next < TABLE_SIZE {
            // Each string is one byte longer than an earlier one, so lengths stay below 4096.
            self.table.prefix[self.next] = previous as u16;
            self.table.last[self.next] = first;
            self.table.first[self.next] = self.table.first[previous];
            self.table.length[self.next] = self.table.length[previous] + 1;
            self.next += 1;
            if self.width < MAX_WIDTH && self.next + self.early >= 1 << self.width {
                self.width += 1;
            }
        }
        self.previous = Some(code);
        Ok(())
    }
}

impl Engine for LzwDecoder {
    fn step(
        &mut self,
        input: &[u8],
        eof: bool,
        out: &mut Vec<u8>,
        target: usize,
    ) -> Result<(usize, Status), CodecError> {
        let mut used = 0;
        while out.len() < target {
            while self.bit_count < self.width {
                let Some(&byte) = input.get(used) else {
                    let status = if eof {
                        Status::Done(Some(CodecError::Corrupt("LZW data has no end marker")))
                    } else {
                        Status::NeedInput
                    };
                    return Ok((used, status));
                };
                self.bits = (self.bits << 8) | u32::from(byte);
                self.bit_count += 8;
                used += 1;
            }
            self.bit_count -= self.width;
            let code = (self.bits >> self.bit_count) as usize & ((1 << self.width) - 1);
            match code {
                CLEAR => {
                    self.next = FIRST_FREE;
                    self.width = MIN_WIDTH;
                    self.previous = None;
                }
                END => return Ok((used, Status::Done(None))),
                _ => self.string(code, out)?,
            }
        }
        Ok((used, Status::More))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decoded, Filter, Predictor, decode};

    fn lzw(data: &[u8], early_change: bool, limit: usize) -> Decoded {
        let predictor = Predictor::default();
        let filter = Filter::Lzw {
            early_change,
            predictor,
        };
        decode(data, &filter, limit)
    }

    /// Emits one code per input byte, which exercises every code width and table reset.
    fn encode_literals(data: &[u8], early: usize) -> Vec<u8> {
        let (mut out, mut bits, mut count) = (Vec::new(), 0_u64, 0);
        let mut put = |code: u64, width: u32| {
            bits = (bits << width) | code;
            count += width;
            while count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
            }
        };
        let (mut width, mut next) = (9, 257);
        put(256, 9);
        for &byte in data {
            put(byte.into(), width);
            next += 1;
            if next + early >= 1 << width && width < 12 {
                width += 1;
            }
            if next == 4090 {
                put(256, width);
                (width, next) = (9, 257);
            }
        }
        put(257, width);
        put(0, 7);
        out
    }

    #[test]
    fn known_answer_from_the_pdf_standard() {
        // ISO 32000-1, 7.4.4.2, example 2.
        let encoded = [0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];
        let decoded = lzw(&encoded, true, 100);
        assert_eq!(decoded.data, [45, 45, 45, 45, 45, 65, 45, 45, 45, 66]);
        assert_eq!(decoded.error, None);
    }

    #[test]
    fn both_early_change_values_decode_through_every_width() {
        let data: Vec<u8> = (0..10_000_u32).map(|i| (i * 7 + i / 255) as u8).collect();
        for early in [0, 1] {
            let decoded = lzw(&encode_literals(&data, early), early == 1, 1 << 20);
            assert_eq!(decoded.error, None, "early change {early}");
            assert!(decoded.data == data, "early change {early}");
        }
    }

    #[test]
    fn damage_keeps_the_bytes_before_it() {
        // CLEAR, 'A', then code 300, which does not exist yet.
        let bits = (256_u32 << 18) | (65 << 9) | 300;
        let data = (bits << 5).to_be_bytes();
        let decoded = lzw(&data, true, 100);
        assert_eq!(decoded.data, b"A");
        assert!(matches!(decoded.error, Some(CodecError::Corrupt(_))));
        assert!(lzw(&[], true, 10).error.is_some());
    }

    #[test]
    fn output_limit_is_enforced() {
        let data = [7; 5000];
        let decoded = lzw(&encode_literals(&data, 1), true, 1234);
        assert_eq!(decoded.data.len(), 1234);
        assert_eq!(decoded.error, Some(CodecError::LimitExceeded));
    }
}
