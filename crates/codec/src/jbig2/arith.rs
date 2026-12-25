//! The arithmetic decoder of JBIG2, and the integers built on it (T.88, annexes A and E).

use crate::CodecError;

/// Adaptive state for one context: an index into [`STATES`] times 2, plus the likelier bit.
pub(super) type Context = u8;

struct State {
    /// Estimated size of the less likely part of the interval.
    estimate: u16,
    after_likely: u8,
    after_unlikely: u8,
    /// 1 if the likelier bit changes after an unlikely one.
    switch: u8,
}

const fn state(estimate: u16, after_likely: u8, after_unlikely: u8, switch: u8) -> State {
    State {
        estimate,
        after_likely,
        after_unlikely,
        switch,
    }
}

/// T.88, table E.1.
const STATES: [State; 47] = [
    state(0x5601, 1, 1, 1),
    state(0x3401, 2, 6, 0),
    state(0x1801, 3, 9, 0),
    state(0x0AC1, 4, 12, 0),
    state(0x0521, 5, 29, 0),
    state(0x0221, 38, 33, 0),
    state(0x5601, 7, 6, 1),
    state(0x5401, 8, 14, 0),
    state(0x4801, 9, 14, 0),
    state(0x3801, 10, 14, 0),
    state(0x3001, 11, 17, 0),
    state(0x2401, 12, 18, 0),
    state(0x1C01, 13, 20, 0),
    state(0x1601, 29, 21, 0),
    state(0x5601, 15, 14, 1),
    state(0x5401, 16, 14, 0),
    state(0x5101, 17, 15, 0),
    state(0x4801, 18, 16, 0),
    state(0x3801, 19, 17, 0),
    state(0x3401, 20, 18, 0),
    state(0x3001, 21, 19, 0),
    state(0x2801, 22, 19, 0),
    state(0x2401, 23, 20, 0),
    state(0x2201, 24, 21, 0),
    state(0x1C01, 25, 22, 0),
    state(0x1801, 26, 23, 0),
    state(0x1601, 27, 24, 0),
    state(0x1401, 28, 25, 0),
    state(0x1201, 29, 26, 0),
    state(0x1101, 30, 27, 0),
    state(0x0AC1, 31, 28, 0),
    state(0x09C1, 32, 29, 0),
    state(0x08A1, 33, 30, 0),
    state(0x0521, 34, 31, 0),
    state(0x0441, 35, 32, 0),
    state(0x02A1, 36, 33, 0),
    state(0x0221, 37, 34, 0),
    state(0x0141, 38, 35, 0),
    state(0x0111, 39, 36, 0),
    state(0x0085, 40, 37, 0),
    state(0x0049, 41, 38, 0),
    state(0x0025, 42, 39, 0),
    state(0x0015, 43, 40, 0),
    state(0x0009, 44, 41, 0),
    state(0x0005, 45, 42, 0),
    state(0x0001, 45, 43, 0),
    state(0x5601, 46, 46, 0),
];

/// Times the decoder may ask for a byte past the end. Sound data needs only a few.
const MAX_OVERRUN: u32 = 1024;

pub(super) struct ArithmeticDecoder<'a> {
    data: &'a [u8],
    position: usize,
    /// The code register: the high half is compared with estimates.
    code: u32,
    interval: u32,
    /// Shifts left before the next byte is needed.
    shifts: u32,
    overrun: u32,
}

impl<'a> ArithmeticDecoder<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        let mut decoder = Self {
            data,
            position: 0,
            code: 0,
            interval: 0x8000,
            shifts: 0,
            overrun: 0,
        };
        decoder.code = decoder.byte(0) << 16;
        decoder.read_byte();
        decoder.code <<= 7;
        decoder.shifts -= 7;
        decoder
    }

    /// Past the end the data continues with ones, as the standard says.
    fn byte(&self, position: usize) -> u32 {
        self.data.get(position).copied().unwrap_or(0xFF).into()
    }

    fn read_byte(&mut self) {
        let next = self.byte(self.position + 1);
        if self.byte(self.position) != 0xFF {
            self.position += 1;
            self.code += next << 8;
            self.shifts = 8;
        } else if next <= 0x8F {
            // After 0xFF the encoder adds a zero bit, to absorb carries.
            self.position += 1;
            self.code += next << 9;
            self.shifts = 7;
        } else {
            // A marker: the end of the data.
            self.code += 0xFF00;
            self.shifts = 8;
            self.overrun = self.overrun.saturating_add(1);
        }
    }

    /// Fails once decoding has run far past the end of the data.
    pub(super) fn check(&self) -> Result<(), CodecError> {
        if self.overrun > MAX_OVERRUN {
            return Err(CodecError::Corrupt("JBIG2 data ends too soon"));
        }
        Ok(())
    }

    /// Decodes one bit and adapts `context`.
    pub(super) fn bit(&mut self, context: &mut Context) -> u32 {
        let state = &STATES[usize::from(*context >> 1)];
        let likely = *context & 1;
        let estimate = u32::from(state.estimate);
        self.interval -= estimate;
        let is_likely = if self.code >> 16 < estimate {
            // The part sizes can swap places; then the bits do too.
            let swapped = self.interval < estimate;
            self.interval = estimate;
            swapped
        } else {
            self.code -= estimate << 16;
            if self.interval & 0x8000 != 0 {
                return likely.into();
            }
            self.interval >= estimate
        };
        let bit = if is_likely {
            *context = (state.after_likely << 1) | likely;
            likely
        } else {
            *context = (state.after_unlikely << 1) | (likely ^ state.switch);
            1 - likely
        };
        while self.interval & 0x8000 == 0 {
            if self.shifts == 0 {
                self.read_byte();
            }
            self.interval <<= 1;
            self.code <<= 1;
            self.shifts -= 1;
        }
        bit.into()
    }
}

/// Decodes integers of one kind (annex A.2).
pub(super) struct IntegerDecoder {
    contexts: [Context; 512],
}

impl IntegerDecoder {
    pub(super) fn new() -> Self {
        Self { contexts: [0; 512] }
    }

    /// Returns `None` for the out-of-band value.
    pub(super) fn decode(
        &mut self,
        decoder: &mut ArithmeticDecoder<'_>,
    ) -> Result<Option<i32>, CodecError> {
        /// Bits in the value and what to add to it, by the number of one bits that come first.
        const RANGES: [(u32, i64); 6] = [(2, 0), (4, 4), (6, 20), (8, 84), (12, 340), (32, 4436)];
        decoder.check()?;
        let mut previous = 1_usize;
        let mut bit = || {
            let bit = decoder.bit(&mut self.contexts[previous]);
            let next = (previous << 1) | bit as usize;
            previous = if previous < 256 {
                next
            } else {
                (next & 511) | 256
            };
            bit
        };
        let is_negative = bit() == 1;
        let mut range = 0;
        while range < RANGES.len() - 1 && bit() == 1 {
            range += 1;
        }
        let (bits, offset) = RANGES[range];
        let value = (0..bits).fold(0_i64, |value, _| (value << 1) | i64::from(bit())) + offset;
        match (is_negative, value) {
            (true, 0) => Ok(None),
            (true, _) => to_i32(-value).map(Some),
            (false, _) => to_i32(value).map(Some),
        }
    }

    /// Decodes an integer where the out-of-band value is not allowed.
    pub(super) fn value(&mut self, decoder: &mut ArithmeticDecoder<'_>) -> Result<i32, CodecError> {
        self.decode(decoder)?
            .ok_or(CodecError::Corrupt("JBIG2 integer is missing"))
    }
}

fn to_i32(value: i64) -> Result<i32, CodecError> {
    i32::try_from(value).map_err(|_| CodecError::Corrupt("JBIG2 integer is out of range"))
}

/// Decodes symbol numbers of a fixed length (annex A.3).
pub(super) struct SymbolIdDecoder {
    contexts: Vec<Context>,
    length: u32,
}

impl SymbolIdDecoder {
    /// `length` is the code length for a symbol count, so it is at most 32 and the contexts take
    /// no more than two bytes for each symbol.
    pub(super) fn new(length: u32) -> Self {
        Self {
            contexts: vec![0; 1 << length],
            length,
        }
    }

    pub(super) fn decode(&mut self, decoder: &mut ArithmeticDecoder<'_>) -> usize {
        let mut previous = 1;
        for _ in 0..self.length {
            previous = (previous << 1) | decoder.bit(&mut self.contexts[previous]) as usize;
        }
        previous - (1 << self.length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sequence_from_the_standard() {
        // T.88, annex H.2: one context, 256 bits.
        let encoded = [
            0x84, 0xC7, 0x3B, 0xFC, 0xE1, 0xA1, 0x43, 0x04, 0x02, 0x20, 0x00, 0x00, 0x41, 0x0D,
            0xBB, 0x86, 0xF4, 0x31, 0x7F, 0xFF, 0x88, 0xFF, 0x37, 0x47, 0x1A, 0xDB, 0x6A, 0xDF,
            0xFF, 0xAC,
        ];
        let expected = [
            0x00, 0x02, 0x00, 0x51, 0x00, 0x00, 0x00, 0xC0, 0x03, 0x52, 0x87, 0x2A, 0xAA, 0xAA,
            0xAA, 0xAA, 0x82, 0xC0, 0x20, 0x00, 0xFC, 0xD7, 0x9E, 0xF6, 0xBF, 0x7F, 0xED, 0x90,
            0x4F, 0x46, 0xA3, 0xBF,
        ];
        let mut decoder = ArithmeticDecoder::new(&encoded);
        let mut context = 0;
        for (i, byte) in expected.into_iter().enumerate() {
            let decoded = (0..8).fold(0, |byte, _| (byte << 1) | decoder.bit(&mut context));
            assert_eq!(decoded, byte, "byte {i}");
        }
    }

    #[test]
    fn running_past_the_end_is_noticed() {
        let mut decoder = ArithmeticDecoder::new(&[]);
        assert_eq!(decoder.check(), Ok(()));
        // With a fresh context each bit takes up about one bit of data.
        for _ in 0..100_000 {
            decoder.bit(&mut 0);
        }
        assert!(decoder.check().is_err());
    }
}
