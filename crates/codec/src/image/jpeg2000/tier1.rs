//! JPEG 2000 Tier-1 decoding: MQ arithmetic decoder (T.800 Annex C), bit-stuffed header/bypass
//! reader, and bit-plane coding passes (T.800 Annex D).

/// Sub-band orientation (horizontal filter first, then vertical).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SubBandKind {
    LowLow,
    HighLow,
    LowHigh,
    HighHigh,
}

/// Per-code-block entropy coding style flags (`SPcod` / `SPcoc` Table A.19).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CodeBlockStyle {
    pub(super) bypass: bool,
    pub(super) reset_contexts: bool,
    pub(super) term_all: bool,
    pub(super) causal: bool,
    pub(super) seg_symbols: bool,
}

impl CodeBlockStyle {
    pub(super) const fn from_u8(raw: u8) -> Self {
        Self {
            bypass: (raw & 0x01) != 0,
            reset_contexts: (raw & 0x02) != 0,
            term_all: (raw & 0x04) != 0,
            causal: (raw & 0x08) != 0,
            seg_symbols: (raw & 0x20) != 0,
        }
    }
}

/// One codeword segment contributed to a code-block.
#[derive(Debug, Clone, Copy)]
pub(super) struct SegmentSlice<'a> {
    pub(super) seg_idx: u8,
    pub(super) passes: u8,
    pub(super) data: &'a [u8],
}

/// Bit reader with JPEG 2000 `0xFF` bit-unstuffing (used in packet headers and bypass passes).
#[derive(Debug, Clone)]
pub(super) struct StuffedBits<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u8,
    bits_left: u8,
    prev_ff: bool,
}

impl<'a> StuffedBits<'a> {
    pub(super) const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_buf: 0,
            bits_left: 0,
            prev_ff: false,
        }
    }

    pub(super) const fn at_end(&self) -> bool {
        self.pos >= self.data.len() && self.bits_left == 0
    }

    pub(super) const fn offset(&self) -> usize {
        self.pos
    }

    pub(super) fn peek_u16_aligned(&self) -> Option<u16> {
        let bytes = self.data.get(self.pos..self.pos + 2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    pub(super) fn skip_aligned_bytes(&mut self, count: usize) -> Option<()> {
        let end = self.pos.checked_add(count)?;
        if end > self.data.len() {
            return None;
        }
        self.pos = end;
        self.bits_left = 0;
        self.prev_ff = false;
        Some(())
    }

    pub(super) fn read_aligned_bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(count)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        self.bits_left = 0;
        self.prev_ff = false;
        Some(slice)
    }

    pub(super) fn read_bit(&mut self) -> Option<u32> {
        if self.bits_left == 0 {
            let byte = *self.data.get(self.pos)?;
            self.pos += 1;
            self.bit_buf = byte;
            self.bits_left = if self.prev_ff { 7 } else { 8 };
            self.prev_ff = byte == 0xff;
        }
        self.bits_left -= 1;
        Some(u32::from((self.bit_buf >> self.bits_left) & 1))
    }

    pub(super) fn read_bits(&mut self, count: u8) -> Option<u32> {
        let mut val = 0_u32;
        for _ in 0..count {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    pub(super) fn peek_bits(&self, count: u8) -> Option<u32> {
        let mut copy = self.clone();
        copy.read_bits(count)
    }

    pub(super) fn align(&mut self) {
        if self.bits_left == 0 && self.prev_ff && self.pos < self.data.len() {
            self.pos += 1;
        }
        self.bits_left = 0;
        self.prev_ff = false;
    }
}

/// Probability state entry `(Qe, NMPS, NLPS, SWITCH)` from T.800 Table C.2.
#[derive(Clone, Copy)]
struct QeEntry {
    qe: u32,
    nmps: u8,
    nlps: u8,
    switch: bool,
}

const QE_TABLE: [QeEntry; 47] = [
    QeEntry {
        qe: 0x5601,
        nmps: 1,
        nlps: 1,
        switch: true,
    },
    QeEntry {
        qe: 0x3401,
        nmps: 2,
        nlps: 6,
        switch: false,
    },
    QeEntry {
        qe: 0x1801,
        nmps: 3,
        nlps: 9,
        switch: false,
    },
    QeEntry {
        qe: 0x0AC1,
        nmps: 4,
        nlps: 12,
        switch: false,
    },
    QeEntry {
        qe: 0x0521,
        nmps: 5,
        nlps: 29,
        switch: false,
    },
    QeEntry {
        qe: 0x0221,
        nmps: 38,
        nlps: 33,
        switch: false,
    },
    QeEntry {
        qe: 0x5601,
        nmps: 7,
        nlps: 6,
        switch: true,
    },
    QeEntry {
        qe: 0x5401,
        nmps: 8,
        nlps: 14,
        switch: false,
    },
    QeEntry {
        qe: 0x4801,
        nmps: 9,
        nlps: 14,
        switch: false,
    },
    QeEntry {
        qe: 0x3801,
        nmps: 10,
        nlps: 14,
        switch: false,
    },
    QeEntry {
        qe: 0x3001,
        nmps: 11,
        nlps: 17,
        switch: false,
    },
    QeEntry {
        qe: 0x2401,
        nmps: 12,
        nlps: 18,
        switch: false,
    },
    QeEntry {
        qe: 0x1C01,
        nmps: 13,
        nlps: 20,
        switch: false,
    },
    QeEntry {
        qe: 0x1601,
        nmps: 29,
        nlps: 21,
        switch: false,
    },
    QeEntry {
        qe: 0x5601,
        nmps: 15,
        nlps: 14,
        switch: true,
    },
    QeEntry {
        qe: 0x5401,
        nmps: 16,
        nlps: 14,
        switch: false,
    },
    QeEntry {
        qe: 0x5101,
        nmps: 17,
        nlps: 15,
        switch: false,
    },
    QeEntry {
        qe: 0x4801,
        nmps: 18,
        nlps: 16,
        switch: false,
    },
    QeEntry {
        qe: 0x3801,
        nmps: 19,
        nlps: 17,
        switch: false,
    },
    QeEntry {
        qe: 0x3401,
        nmps: 20,
        nlps: 18,
        switch: false,
    },
    QeEntry {
        qe: 0x3001,
        nmps: 21,
        nlps: 19,
        switch: false,
    },
    QeEntry {
        qe: 0x2801,
        nmps: 22,
        nlps: 19,
        switch: false,
    },
    QeEntry {
        qe: 0x2401,
        nmps: 23,
        nlps: 20,
        switch: false,
    },
    QeEntry {
        qe: 0x2201,
        nmps: 24,
        nlps: 21,
        switch: false,
    },
    QeEntry {
        qe: 0x1C01,
        nmps: 25,
        nlps: 22,
        switch: false,
    },
    QeEntry {
        qe: 0x1801,
        nmps: 26,
        nlps: 23,
        switch: false,
    },
    QeEntry {
        qe: 0x1601,
        nmps: 27,
        nlps: 24,
        switch: false,
    },
    QeEntry {
        qe: 0x1401,
        nmps: 28,
        nlps: 25,
        switch: false,
    },
    QeEntry {
        qe: 0x1201,
        nmps: 29,
        nlps: 26,
        switch: false,
    },
    QeEntry {
        qe: 0x1101,
        nmps: 30,
        nlps: 27,
        switch: false,
    },
    QeEntry {
        qe: 0x0AC1,
        nmps: 31,
        nlps: 28,
        switch: false,
    },
    QeEntry {
        qe: 0x09C1,
        nmps: 32,
        nlps: 29,
        switch: false,
    },
    QeEntry {
        qe: 0x08A1,
        nmps: 33,
        nlps: 30,
        switch: false,
    },
    QeEntry {
        qe: 0x0521,
        nmps: 34,
        nlps: 31,
        switch: false,
    },
    QeEntry {
        qe: 0x0441,
        nmps: 35,
        nlps: 32,
        switch: false,
    },
    QeEntry {
        qe: 0x02A1,
        nmps: 36,
        nlps: 33,
        switch: false,
    },
    QeEntry {
        qe: 0x0221,
        nmps: 37,
        nlps: 34,
        switch: false,
    },
    QeEntry {
        qe: 0x0141,
        nmps: 38,
        nlps: 35,
        switch: false,
    },
    QeEntry {
        qe: 0x0111,
        nmps: 39,
        nlps: 36,
        switch: false,
    },
    QeEntry {
        qe: 0x0085,
        nmps: 40,
        nlps: 37,
        switch: false,
    },
    QeEntry {
        qe: 0x0049,
        nmps: 41,
        nlps: 38,
        switch: false,
    },
    QeEntry {
        qe: 0x0025,
        nmps: 42,
        nlps: 39,
        switch: false,
    },
    QeEntry {
        qe: 0x0015,
        nmps: 43,
        nlps: 40,
        switch: false,
    },
    QeEntry {
        qe: 0x0009,
        nmps: 44,
        nlps: 41,
        switch: false,
    },
    QeEntry {
        qe: 0x0005,
        nmps: 45,
        nlps: 42,
        switch: false,
    },
    QeEntry {
        qe: 0x0001,
        nmps: 45,
        nlps: 43,
        switch: false,
    },
    QeEntry {
        qe: 0x5601,
        nmps: 46,
        nlps: 46,
        switch: false,
    },
];

#[derive(Clone, Copy, Default)]
struct MqContext {
    index: u8,
    mps: u32,
}

struct MqDecoder<'a> {
    data: &'a [u8],
    bp: usize,
    c: u32,
    a: u32,
    ct: u32,
}

impl<'a> MqDecoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        let mut dec = Self {
            data,
            bp: 0,
            c: 0,
            a: 0x8000,
            ct: 0,
        };
        dec.c = (u32::from(dec.cur_byte()) ^ 0xff) << 16;
        dec.byte_in();
        dec.c <<= 7;
        dec.ct -= 7;
        dec.a = 0x8000;
        dec
    }

    fn cur_byte(&self) -> u8 {
        self.data.get(self.bp).copied().unwrap_or(0xff)
    }

    fn next_byte(&self) -> u8 {
        self.data.get(self.bp + 1).copied().unwrap_or(0xff)
    }

    fn byte_in(&mut self) {
        if self.cur_byte() == 0xff {
            if self.next_byte() > 0x8f {
                self.ct = 8;
            } else {
                self.bp += 1;
                self.c = self
                    .c
                    .wrapping_add(0xfe00)
                    .wrapping_sub(u32::from(self.cur_byte()) << 9);
                self.ct = 7;
            }
        } else {
            self.bp += 1;
            self.c = self
                .c
                .wrapping_add(0xff00)
                .wrapping_sub(u32::from(self.cur_byte()) << 8);
            self.ct = 8;
        }
    }

    fn renormalize(&mut self) {
        while self.a & 0x8000 == 0 {
            if self.ct == 0 {
                self.byte_in();
            }
            let needed = self.a.leading_zeros() - 16;
            let batch = needed.min(self.ct);
            self.a <<= batch;
            self.c <<= batch;
            self.ct -= batch;
        }
    }

    fn decode(&mut self, ctx: &mut MqContext) -> u32 {
        let entry = QE_TABLE[usize::from(ctx.index)];
        self.a -= entry.qe;
        if (self.c >> 16) < self.a {
            if self.a & 0x8000 != 0 {
                return ctx.mps;
            }
            let d = if self.a < entry.qe {
                let sym = 1 - ctx.mps;
                if entry.switch {
                    ctx.mps = 1 - ctx.mps;
                }
                ctx.index = entry.nlps;
                sym
            } else {
                let sym = ctx.mps;
                ctx.index = entry.nmps;
                sym
            };
            self.renormalize();
            d
        } else {
            self.c -= self.a << 16;
            let d = if self.a < entry.qe {
                self.a = entry.qe;
                let sym = ctx.mps;
                ctx.index = entry.nmps;
                sym
            } else {
                self.a = entry.qe;
                let sym = 1 - ctx.mps;
                if entry.switch {
                    ctx.mps = 1 - ctx.mps;
                }
                ctx.index = entry.nlps;
                sym
            };
            self.renormalize();
            d
        }
    }
}

trait PassDecoder {
    const IS_BYPASS: bool;
    fn bit(&mut self, ctx: &mut MqContext) -> u32;
}

impl PassDecoder for MqDecoder<'_> {
    const IS_BYPASS: bool = false;
    fn bit(&mut self, ctx: &mut MqContext) -> u32 {
        self.decode(ctx)
    }
}

struct BypassReader<'a>(StuffedBits<'a>);

impl PassDecoder for BypassReader<'_> {
    const IS_BYPASS: bool = true;
    fn bit(&mut self, _ctx: &mut MqContext) -> u32 {
        self.0.read_bit().unwrap_or(1)
    }
}

const SIGNIFICANT: u8 = 1;
const NEGATIVE: u8 = 2;
const VISITED: u8 = 4;
const REFINED: u8 = 8;

const RUN_CONTEXT: usize = 17;
const UNIFORM_CONTEXT: usize = 18;
const STRIPE: usize = 4;

struct BlockState {
    magnitudes: Vec<u32>,
    lowest_plane: Vec<u8>,
    states: Vec<u8>,
    width: usize,
    height: usize,
    stride: usize,
    kind: SubBandKind,
    style: CodeBlockStyle,
    contexts: [MqContext; 19],
}

impl BlockState {
    fn new(width: usize, height: usize, kind: SubBandKind, style: CodeBlockStyle) -> Self {
        let stride = width + 2;
        let len = stride * (height + 2);
        let mut s = Self {
            magnitudes: vec![0; len],
            lowest_plane: vec![0; len],
            states: vec![0; len],
            width,
            height,
            stride,
            kind,
            style,
            contexts: [MqContext::default(); 19],
        };
        s.reset_contexts();
        s
    }

    fn reset_contexts(&mut self) {
        self.contexts = [MqContext::default(); 19];
        self.contexts[0].index = 4;
        self.contexts[RUN_CONTEXT].index = 3;
        self.contexts[UNIFORM_CONTEXT].index = 46;
    }

    fn is(&self, at: usize, mask: u8) -> bool {
        self.states[at] & mask != 0
    }

    fn neighbors(&self, at: usize, allow_below: bool) -> (u8, u8, u8) {
        let sig = |idx: usize| self.states[idx] & SIGNIFICANT;
        let above = at - self.stride;
        let below = at + self.stride;
        let sides = sig(at - 1) + sig(at + 1);
        let ends = sig(above) + if allow_below { sig(below) } else { 0 };
        let corners = sig(above - 1)
            + sig(above + 1)
            + if allow_below {
                sig(below - 1) + sig(below + 1)
            } else {
                0
            };
        (sides, ends, corners)
    }

    fn zero_context(&self, at: usize, allow_below: bool) -> usize {
        let (sides, ends, corners) = self.neighbors(at, allow_below);
        let (along, across) = match self.kind {
            SubBandKind::HighHigh => {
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
            SubBandKind::HighLow => (ends, sides),
            SubBandKind::LowLow | SubBandKind::LowHigh => (sides, ends),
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

    fn decode_sign<D: PassDecoder>(&mut self, dec: &mut D, at: usize, allow_below: bool) {
        let negative = if D::IS_BYPASS {
            dec.bit(&mut self.contexts[UNIFORM_CONTEXT]) != 0
        } else {
            let sign_of = |idx: usize| match self.states[idx] & (SIGNIFICANT | NEGATIVE) {
                SIGNIFICANT => 1_i32,
                0 | NEGATIVE => 0,
                _ => -1,
            };
            let sides = (sign_of(at - 1) + sign_of(at + 1)).signum();
            let below_sign = if allow_below {
                sign_of(at + self.stride)
            } else {
                0
            };
            let ends = (sign_of(at - self.stride) + below_sign).signum();
            let (ctx, expected) = match (sides, ends) {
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
            let bit = dec.bit(&mut self.contexts[ctx]) != 0;
            bit != expected
        };
        if negative {
            self.states[at] |= SIGNIFICANT | NEGATIVE;
        } else {
            self.states[at] |= SIGNIFICANT;
        }
    }

    fn significance_pass<D: PassDecoder>(&mut self, dec: &mut D, plane: u8) {
        let stride = self.stride;
        for y in (0..self.height).step_by(STRIPE) {
            let rows = STRIPE.min(self.height - y);
            for x in 0..self.width {
                let top = (y + 1) * stride + 1 + x;
                for row in 0..rows {
                    let at = top + row * stride;
                    let allow_below =
                        !self.style.causal || (row + 1 < rows || y + rows >= self.height);
                    let ctx = self.zero_context(at, allow_below);
                    if self.is(at, SIGNIFICANT) || ctx == 0 {
                        continue;
                    }
                    let bit = dec.bit(&mut self.contexts[ctx]);
                    if bit != 0 {
                        self.magnitudes[at] |= 1_u32 << plane;
                        self.lowest_plane[at] = plane;
                        self.decode_sign(dec, at, allow_below);
                    }
                    self.states[at] |= VISITED;
                }
            }
        }
    }

    fn refinement_pass<D: PassDecoder>(&mut self, dec: &mut D, plane: u8) {
        let stride = self.stride;
        for y in (0..self.height).step_by(STRIPE) {
            let rows = STRIPE.min(self.height - y);
            for x in 0..self.width {
                let top = (y + 1) * stride + 1 + x;
                for row in 0..rows {
                    let at = top + row * stride;
                    if !self.is(at, SIGNIFICANT) || self.is(at, VISITED) {
                        continue;
                    }
                    let allow_below =
                        !self.style.causal || (row + 1 < rows || y + rows >= self.height);
                    let ctx = if self.is(at, REFINED) {
                        16
                    } else if self.neighbors(at, allow_below) == (0, 0, 0) {
                        14
                    } else {
                        15
                    };
                    let bit = dec.bit(&mut self.contexts[ctx]);
                    if bit != 0 {
                        self.magnitudes[at] |= 1_u32 << plane;
                    }
                    self.lowest_plane[at] = plane;
                    self.states[at] |= REFINED;
                }
            }
        }
    }

    fn cleanup_pass<D: PassDecoder>(&mut self, dec: &mut D, plane: u8) {
        let stride = self.stride;
        let causal = self.style.causal;
        let height = self.height;
        for y in (0..height).step_by(STRIPE) {
            let rows = STRIPE.min(height - y);
            for x in 0..self.width {
                let top = (y + 1) * stride + 1 + x;
                let allow_for = |row: usize| !causal || (row + 1 < rows || y + rows >= height);
                let mut start = 0;
                let quiet = rows == STRIPE
                    && (0..STRIPE).all(|row| {
                        let at = top + row * stride;
                        !self.is(at, SIGNIFICANT | VISITED)
                            && self.zero_context(at, allow_for(row)) == 0
                    });
                if quiet {
                    if dec.bit(&mut self.contexts[RUN_CONTEXT]) == 0 {
                        continue;
                    }
                    let b1 = dec.bit(&mut self.contexts[UNIFORM_CONTEXT]);
                    let b0 = dec.bit(&mut self.contexts[UNIFORM_CONTEXT]);
                    let first = ((b1 << 1) | b0) as usize;
                    let at = top + first * stride;
                    self.magnitudes[at] |= 1_u32 << plane;
                    self.lowest_plane[at] = plane;
                    self.decode_sign(dec, at, allow_for(first));
                    start = first + 1;
                }
                for row in start..rows {
                    let at = top + row * stride;
                    if self.is(at, SIGNIFICANT | VISITED) {
                        continue;
                    }
                    let allow_below = allow_for(row);
                    let ctx = self.zero_context(at, allow_below);
                    if dec.bit(&mut self.contexts[ctx]) != 0 {
                        self.magnitudes[at] |= 1_u32 << plane;
                        self.lowest_plane[at] = plane;
                        self.decode_sign(dec, at, allow_below);
                    }
                }
            }
        }
        if self.style.seg_symbols {
            for _ in 0..4 {
                let _ = dec.bit(&mut self.contexts[UNIFORM_CONTEXT]);
            }
        }
        for state in &mut self.states {
            *state &= !VISITED;
        }
    }

    fn run_passes<D: PassDecoder>(
        &mut self,
        dec: &mut D,
        start_pass: u8,
        end_pass: u8,
        planes: u8,
    ) {
        for pass in start_pass..end_pass {
            let bp_offset = pass.div_ceil(3);
            if bp_offset >= planes {
                break;
            }
            let plane = planes - 1 - bp_offset;
            match pass % 3 {
                0 => self.cleanup_pass(dec, plane),
                1 => self.significance_pass(dec, plane),
                _ => self.refinement_pass(dec, plane),
            }
            if self.style.reset_contexts {
                self.reset_contexts();
            }
        }
    }
}

/// Decodes all layers/segments of one code-block into signed magnitudes and lowest decoded bitplanes.
#[expect(
    clippy::too_many_arguments,
    reason = "code-block parameters and output slices"
)]
pub(super) fn decode_code_block(
    width: usize,
    height: usize,
    kind: SubBandKind,
    total_bitplanes: u8,
    missing_bitplanes: u8,
    style: CodeBlockStyle,
    segments: &[SegmentSlice<'_>],
    out_values: &mut [i32],
    out_lowest_plane: &mut [u8],
) {
    out_values.fill(0);
    out_lowest_plane.fill(0);
    if width == 0 || height == 0 || segments.is_empty() {
        return;
    }
    let planes = total_bitplanes.saturating_sub(missing_bitplanes);
    if planes == 0 || planes > 31 {
        return;
    }
    let max_passes = 1_u8.saturating_add((planes - 1).saturating_mul(3));
    let mut state = BlockState::new(width, height, kind, style);

    if !style.bypass && !style.term_all {
        let mut combined = Vec::new();
        let mut total_passes = 0_u8;
        for seg in segments {
            combined.extend_from_slice(seg.data);
            total_passes = total_passes.saturating_add(seg.passes);
        }
        let mut mq = MqDecoder::new(&combined);
        state.run_passes(&mut mq, 0, total_passes.min(max_passes), planes);
    } else {
        // Group consecutive contributions that belong to the same terminated segment index.
        let mut pos = 0;
        let mut pass_cursor = 0_u8;
        while pos < segments.len() {
            let idx = segments[pos].seg_idx;
            let mut buf = Vec::new();
            let mut seg_passes = 0_u8;
            while pos < segments.len() && segments[pos].seg_idx == idx {
                buf.extend_from_slice(segments[pos].data);
                seg_passes = seg_passes.saturating_add(segments[pos].passes);
                pos += 1;
            }
            let start = pass_cursor.min(max_passes);
            let end = pass_cursor.saturating_add(seg_passes).min(max_passes);
            pass_cursor = pass_cursor.saturating_add(seg_passes);
            if start >= end {
                continue;
            }
            let use_mq = !style.bypass || start <= 9 || start.is_multiple_of(3);
            if use_mq {
                let mut mq = MqDecoder::new(&buf);
                state.run_passes(&mut mq, start, end, planes);
            } else {
                let mut raw = BypassReader(StuffedBits::new(&buf));
                state.run_passes(&mut raw, start, end, planes);
            }
        }
    }

    for y in 0..height {
        let src_start = (y + 1) * state.stride + 1;
        let dst_start = y * width;
        for x in 0..width {
            let mag = state.magnitudes[src_start + x] as i32;
            let neg = state.is(src_start + x, NEGATIVE);
            out_values[dst_start + x] = if neg { -mag } else { mag };
            out_lowest_plane[dst_start + x] = state.lowest_plane[src_start + x];
        }
    }
}
