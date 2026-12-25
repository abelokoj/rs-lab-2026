//! Coding of code-blocks: bit-plane passes (T.800, Annex D) and the MQ coder (Annex C).

use super::wavelet::Kind;

/// A coded block.
#[derive(Debug, Default)]
pub(super) struct Block {
    /// Bit-planes that hold something. 0 when all samples are 0.
    pub(super) planes: u32,
    pub(super) data: Vec<u8>,
}

impl Block {
    /// Coding passes: three per plane, but one for the first.
    pub(super) fn passes(&self) -> u32 {
        (self.planes * 3).saturating_sub(2)
    }

    /// Codes `samples`, which hold rows of `width` numbers.
    pub(super) fn code(samples: &[i32], width: usize, kind: Kind) -> Self {
        let largest = samples.iter().map(|sample| sample.unsigned_abs()).max();
        let planes = 32 - largest.unwrap_or(0).leading_zeros();
        if planes == 0 {
            return Self::default();
        }
        let mut coder = Coder::new(samples, width, kind);
        for plane in (0..planes).rev() {
            if plane + 1 < planes {
                coder.significance_pass(plane);
                coder.refinement_pass(plane);
            }
            coder.cleanup_pass(plane);
        }
        Self {
            planes,
            data: coder.mq.finish(),
        }
    }
}

/// The sample is known not to be 0.
const SIGNIFICANT: u8 = 1;
const NEGATIVE: u8 = 2;
/// The sample was coded in the first pass of the current plane.
const VISITED: u8 = 4;
/// The sample was refined before.
const REFINED: u8 = 8;

const RUN_CONTEXT: usize = 17;
const UNIFORM_CONTEXT: usize = 18;
const STRIPE: usize = 4;

/// Magnitudes and states have a border of one sample, which stays insignificant. That keeps all
/// neighbors in bounds.
struct Coder {
    magnitudes: Vec<u32>,
    states: Vec<u8>,
    width: usize,
    height: usize,
    stride: usize,
    kind: Kind,
    mq: MqCoder,
}

impl Coder {
    fn new(samples: &[i32], width: usize, kind: Kind) -> Self {
        let height = samples.len() / width;
        let stride = width + 2;
        let mut magnitudes = vec![0; stride * (height + 2)];
        let mut states = vec![0; magnitudes.len()];
        for (y, row) in samples.chunks_exact(width).enumerate() {
            let start = (y + 1) * stride + 1;
            for (x, &sample) in row.iter().enumerate() {
                magnitudes[start + x] = sample.unsigned_abs();
                states[start + x] = if sample < 0 { NEGATIVE } else { 0 };
            }
        }
        Self {
            magnitudes,
            states,
            width,
            height,
            stride,
            kind,
            mq: MqCoder::new(),
        }
    }

    /// The columns of four samples or fewer, in the order of coding: top position and rows.
    fn columns(&self) -> impl Iterator<Item = (usize, usize)> + use<> {
        let Self {
            width,
            height,
            stride,
            ..
        } = *self;
        (0..height).step_by(STRIPE).flat_map(move |y| {
            let rows = STRIPE.min(height - y);
            (0..width).map(move |x| ((y + 1) * stride + 1 + x, rows))
        })
    }

    fn is(&self, at: usize, state: u8) -> bool {
        self.states[at] & state != 0
    }

    /// Significant neighbors to the sides, above and below, and at the corners.
    fn neighbors(&self, at: usize) -> (u8, u8, u8) {
        let count = |at: usize| self.states[at] & SIGNIFICANT;
        let (above, below) = (at - self.stride, at + self.stride);
        (
            count(at - 1) + count(at + 1),
            count(above) + count(below),
            count(above - 1) + count(above + 1) + count(below - 1) + count(below + 1),
        )
    }

    /// The context for whether a sample becomes significant (Table D.1).
    fn zero_context(&self, at: usize) -> usize {
        let (sides, ends, corners) = self.neighbors(at);
        let (along, across) = match self.kind {
            Kind::HighHigh => {
                return match (corners, sides + ends) {
                    (3.., _) => 8,
                    (2, 1..) => 7,
                    (2, 0) => 6,
                    (1, 2..) => 5,
                    (1, 1) => 4,
                    (1, 0) => 3,
                    (0, 2..) => 2,
                    (0, 1) => 1,
                    (0, 0) => 0,
                };
            }
            Kind::HighLow => (ends, sides),
            Kind::LowLow | Kind::LowHigh => (sides, ends),
        };
        match (along, across, corners) {
            (2.., _, _) => 8,
            (1, 1.., _) => 7,
            (1, 0, 1..) => 6,
            (1, 0, 0) => 5,
            (0, 2.., _) => 4,
            (0, 1, _) => 3,
            (0, 0, 2..) => 2,
            (0, 0, 1) => 1,
            (0, 0, 0) => 0,
        }
    }

    /// Codes a sign and marks the sample as significant (Tables D.2 and D.3).
    fn code_sign(&mut self, at: usize) {
        let sign = |at: usize| match self.states[at] & (SIGNIFICANT | NEGATIVE) {
            SIGNIFICANT => 1,
            0 | NEGATIVE => 0,
            _ => -1_i32,
        };
        let sides = (sign(at - 1) + sign(at + 1)).signum();
        let ends = (sign(at - self.stride) + sign(at + self.stride)).signum();
        let (context, expected) = match (sides, ends) {
            (1, 1) => (13, false),
            (1, 0) => (12, false),
            (1, _) => (11, false),
            (0, 1) => (10, false),
            (0, 0) => (9, false),
            (0, _) => (10, true),
            (_, 1) => (11, true),
            (_, 0) => (12, true),
            _ => (13, true),
        };
        let negative = self.is(at, NEGATIVE);
        self.mq.code(negative != expected, context);
        self.states[at] |= SIGNIFICANT;
    }

    fn bit(&self, at: usize, plane: u32) -> bool {
        self.magnitudes[at] >> plane & 1 != 0
    }

    /// Codes insignificant samples that have significant neighbors.
    fn significance_pass(&mut self, plane: u32) {
        let stride = self.stride;
        for (top, rows) in self.columns() {
            for at in (0..rows).map(|row| top + row * stride) {
                let context = self.zero_context(at);
                if self.is(at, SIGNIFICANT) || context == 0 {
                    continue;
                }
                let bit = self.bit(at, plane);
                self.mq.code(bit, context);
                if bit {
                    self.code_sign(at);
                }
                self.states[at] |= VISITED;
            }
        }
    }

    /// Codes the next bit of samples that became significant in earlier planes.
    fn refinement_pass(&mut self, plane: u32) {
        let stride = self.stride;
        for (top, rows) in self.columns() {
            for at in (0..rows).map(|row| top + row * stride) {
                if !self.is(at, SIGNIFICANT) || self.is(at, VISITED) {
                    continue;
                }
                let context = if self.is(at, REFINED) {
                    16
                } else if self.neighbors(at) == (0, 0, 0) {
                    14
                } else {
                    15
                };
                self.mq.code(self.bit(at, plane), context);
                self.states[at] |= REFINED;
            }
        }
    }

    /// Codes everything that the other passes left out.
    fn cleanup_pass(&mut self, plane: u32) {
        for (top, rows) in self.columns() {
            let stride = self.stride;
            let cell = |row: usize| top + row * stride;
            let is_quiet = |row| {
                !self.is(cell(row), SIGNIFICANT | VISITED) && self.zero_context(cell(row)) == 0
            };
            let mut start = 0;
            if rows == STRIPE && (0..rows).all(is_quiet) {
                // Most columns are empty, so they are coded as a whole.
                let first = (0..rows).find(|&row| self.bit(cell(row), plane));
                self.mq.code(first.is_some(), RUN_CONTEXT);
                let Some(first) = first else {
                    continue;
                };
                self.mq.code(first & 2 != 0, UNIFORM_CONTEXT);
                self.mq.code(first & 1 != 0, UNIFORM_CONTEXT);
                self.code_sign(cell(first));
                start = first + 1;
            }
            for at in (start..rows).map(cell) {
                if self.is(at, SIGNIFICANT | VISITED) {
                    continue;
                }
                let bit = self.bit(at, plane);
                self.mq.code(bit, self.zero_context(at));
                if bit {
                    self.code_sign(at);
                }
            }
        }
        for state in &mut self.states {
            *state &= !VISITED;
        }
    }
}

/// A state of the probability estimate: size of the less probable interval, next state after a
/// more and after a less probable symbol, and whether the latter swaps the two (Table C.2).
type Estimate = (u16, u8, u8, bool);

const ESTIMATES: [Estimate; 47] = [
    (0x5601, 1, 1, true),
    (0x3401, 2, 6, false),
    (0x1801, 3, 9, false),
    (0x0ac1, 4, 12, false),
    (0x0521, 5, 29, false),
    (0x0221, 38, 33, false),
    (0x5601, 7, 6, true),
    (0x5401, 8, 14, false),
    (0x4801, 9, 14, false),
    (0x3801, 10, 14, false),
    (0x3001, 11, 17, false),
    (0x2401, 12, 18, false),
    (0x1c01, 13, 20, false),
    (0x1601, 29, 21, false),
    (0x5601, 15, 14, true),
    (0x5401, 16, 14, false),
    (0x5101, 17, 15, false),
    (0x4801, 18, 16, false),
    (0x3801, 19, 17, false),
    (0x3401, 20, 18, false),
    (0x3001, 21, 19, false),
    (0x2801, 22, 19, false),
    (0x2401, 23, 20, false),
    (0x2201, 24, 21, false),
    (0x1c01, 25, 22, false),
    (0x1801, 26, 23, false),
    (0x1601, 27, 24, false),
    (0x1401, 28, 25, false),
    (0x1201, 29, 26, false),
    (0x1101, 30, 27, false),
    (0x0ac1, 31, 28, false),
    (0x09c1, 32, 29, false),
    (0x08a1, 33, 30, false),
    (0x0521, 34, 31, false),
    (0x0441, 35, 32, false),
    (0x02a1, 36, 33, false),
    (0x0221, 37, 34, false),
    (0x0141, 38, 35, false),
    (0x0111, 39, 36, false),
    (0x0085, 40, 37, false),
    (0x0049, 41, 38, false),
    (0x0025, 42, 39, false),
    (0x0015, 43, 40, false),
    (0x0009, 44, 41, false),
    (0x0005, 45, 42, false),
    (0x0001, 45, 43, false),
    (0x5601, 46, 46, false),
];

/// The MQ encoder. Names follow the flow charts of Annex C.
struct MqCoder {
    /// A: size of the current interval.
    interval: u32,
    /// C: lower end of the interval, with bits that are ready at the top.
    code: u32,
    /// CT: shifts until the next byte is ready.
    shifts: u32,
    /// Finished bytes. The first one stands for the byte before the data and is dropped.
    out: Vec<u8>,
    /// Estimate and more probable symbol of each context.
    contexts: [(u8, bool); 19],
}

impl MqCoder {
    fn new() -> Self {
        let mut contexts = [(0, false); 19];
        contexts[0].0 = 4;
        contexts[RUN_CONTEXT].0 = 3;
        contexts[UNIFORM_CONTEXT].0 = 46;
        Self {
            interval: 0x8000,
            code: 0,
            shifts: 12,
            out: vec![0],
            contexts,
        }
    }

    fn code(&mut self, bit: bool, context: usize) {
        let (index, likely) = self.contexts[context];
        let (size, after_likely, after_unlikely, swaps) = ESTIMATES[usize::from(index)];
        let size = u32::from(size);
        self.interval -= size;
        let is_likely = bit == likely;
        // The larger part goes to the more probable symbol, whichever part that is.
        if is_likely == (self.interval >= size) {
            self.code += size;
        } else {
            self.interval = size;
        }
        if is_likely {
            if self.interval & 0x8000 != 0 {
                return;
            }
            self.contexts[context].0 = after_likely;
        } else {
            self.contexts[context] = (after_unlikely, likely != swaps);
        }
        while self.interval & 0x8000 == 0 {
            self.interval <<= 1;
            self.code <<= 1;
            self.shifts -= 1;
            if self.shifts == 0 {
                self.byte_out();
            }
        }
    }

    fn byte_out(&mut self) {
        // `out` starts with one byte and only grows.
        let last = self.out.len() - 1;
        if self.out[last] != 0xff && self.code >= 0x800_0000 {
            // The carry goes to the byte before.
            self.out[last] += 1;
            self.code &= 0x7ff_ffff;
        }
        // After 0xff a bit is left free, so that no marker can appear.
        self.shifts = if self.out[last] == 0xff { 7 } else { 8 };
        let position = 27 - self.shifts;
        self.out.push((self.code >> position) as u8);
        self.code &= (1 << position) - 1;
    }

    fn finish(mut self) -> Vec<u8> {
        // Fills up with as many 1 bits as the interval allows.
        let end = self.code + self.interval;
        self.code |= 0xffff;
        if self.code >= end {
            self.code -= 0x8000;
        }
        for _ in 0..2 {
            self.code <<= self.shifts;
            self.byte_out();
        }
        if self.out.last() == Some(&0xff) {
            self.out.pop();
        }
        self.out.remove(0);
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_coder_gives_the_bytes_of_the_standard() {
        // The test sequence of T.88, H.2, which uses the same coder with one context.
        const INPUT: [u8; 32] = [
            0x00, 0x02, 0x00, 0x51, 0x00, 0x00, 0x00, 0xc0, 0x03, 0x52, 0x87, 0x2a, 0xaa, 0xaa,
            0xaa, 0xaa, 0x82, 0xc0, 0x20, 0x00, 0xfc, 0xd7, 0x9e, 0xf6, 0xbf, 0x7f, 0xed, 0x90,
            0x4f, 0x46, 0xa3, 0xbf,
        ];
        const OUTPUT: [u8; 28] = [
            0x84, 0xc7, 0x3b, 0xfc, 0xe1, 0xa1, 0x43, 0x04, 0x02, 0x20, 0x00, 0x00, 0x41, 0x0d,
            0xbb, 0x86, 0xf4, 0x31, 0x7f, 0xff, 0x88, 0xff, 0x37, 0x47, 0x1a, 0xdb, 0x6a, 0xdf,
        ];
        let mut coder = MqCoder::new();
        for byte in INPUT {
            for shift in (0..8).rev() {
                coder.code(byte >> shift & 1 != 0, 1);
            }
        }
        assert_eq!(coder.finish(), OUTPUT);
    }

    #[test]
    fn empty_blocks_take_no_data() {
        let block = Block::code(&[0; 12], 4, Kind::LowLow);
        assert_eq!((block.passes(), block.data.len()), (0, 0));
        let block = Block::code(&[0, -5, 0, 1], 2, Kind::HighHigh);
        assert_eq!((block.planes, block.passes()), (3, 7));
        assert!(!block.data.is_empty());
    }
}
