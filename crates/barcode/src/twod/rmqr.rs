//! Rectangular Micro QR Code (`rMQR`, ISO/IEC 23941) encoder and decoder for all 32 versions
//! (`R7x43` through `R17x139`, Levels `M` and `H`).

use rupdf_core::{Point, Quad};

use crate::eci::decode_bytes;
use crate::gf::Gf2m;
use crate::image::{BitMatrix, PerspectiveTransform, region_outer_quad_corners};
use crate::rs::{gf256_decode, gf256_encode};
use crate::twod::qr::{ALNUM_TABLE, find_qr_finders, push_bits, quad_from_homography};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EccLevel,
    EncodeOptions, Gs1Mode, RotationMode, SymbolGeometry, SymbolOrientation,
};

/// 18-bit BCH `(18, 6)` generator polynomial `x^12 + x^11 + x^10 + x^9 + x^8 + x^5 + x^2 + 1`.
const RMQR_BCH_POLY: u32 = 0x1F25;
/// Finder-side 18-bit format information XOR mask (ISO/IEC 23941 Annex C).
const RMQR_MASK_LEFT: u32 = 0x1FAB2;
/// Finder-sub-pattern-side 18-bit format information XOR mask (ISO/IEC 23941 Annex C).
const RMQR_MASK_RIGHT: u32 = 0x20A7B;

/// Block layout for one `(version, ecc_level)` entry in ISO/IEC 23941 Table 7.
#[derive(Debug, Clone, Copy)]
struct RmqrBlocks {
    ec_per_block: u8,
    b1: u8,
    d1: u8,
    b2: u8,
    d2: u8,
}

impl RmqrBlocks {
    const fn num_blocks(self) -> usize {
        (self.b1 as usize) + (self.b2 as usize)
    }

    const fn data_codewords(self) -> usize {
        (self.b1 as usize) * (self.d1 as usize) + (self.b2 as usize) * (self.d2 as usize)
    }

    const fn total_codewords(self) -> usize {
        self.data_codewords() + self.num_blocks() * (self.ec_per_block as usize)
    }
}

/// Exact ISO/IEC 23941 Table 3 & Table 7 parameters for one of the 32 `rMQR` versions.
#[derive(Debug, Clone, Copy)]
struct RmqrSpec {
    rows: u8,
    cols: u8,
    m: RmqrBlocks,
    h: RmqrBlocks,
    num_bits: u8,
    alnum_bits: u8,
    byte_bits: u8,
    kanji_bits: u8,
}

impl RmqrSpec {
    const fn blocks(self, high_ecc: bool) -> RmqrBlocks {
        if high_ecc { self.h } else { self.m }
    }

    fn name(self) -> String {
        format!("R{}x{}", self.rows, self.cols)
    }
}

const fn blk(ec_per_block: u8, b1: u8, d1: u8, b2: u8, d2: u8) -> RmqrBlocks {
    RmqrBlocks {
        ec_per_block,
        b1,
        d1,
        b2,
        d2,
    }
}

/// All 32 ISO/IEC 23941 `rMQR` versions (`0..32` -> `R7x43`..`R17x139`).
const RMQR_SPECS: [RmqrSpec; 32] = [
    // 1..=5: R7x43..R7x139
    RmqrSpec {
        rows: 7,
        cols: 43,
        m: blk(7, 1, 6, 0, 0),
        h: blk(10, 1, 3, 0, 0),
        num_bits: 4,
        alnum_bits: 3,
        byte_bits: 3,
        kanji_bits: 2,
    },
    RmqrSpec {
        rows: 7,
        cols: 59,
        m: blk(9, 1, 12, 0, 0),
        h: blk(14, 1, 7, 0, 0),
        num_bits: 5,
        alnum_bits: 5,
        byte_bits: 4,
        kanji_bits: 3,
    },
    RmqrSpec {
        rows: 7,
        cols: 77,
        m: blk(12, 1, 20, 0, 0),
        h: blk(22, 1, 10, 0, 0),
        num_bits: 6,
        alnum_bits: 5,
        byte_bits: 5,
        kanji_bits: 4,
    },
    RmqrSpec {
        rows: 7,
        cols: 99,
        m: blk(16, 1, 28, 0, 0),
        h: blk(30, 1, 14, 0, 0),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 5,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 7,
        cols: 139,
        m: blk(24, 1, 44, 0, 0),
        h: blk(22, 2, 12, 0, 0),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 6,
        kanji_bits: 5,
    },
    // 6..=10: R9x43..R9x139
    RmqrSpec {
        rows: 9,
        cols: 43,
        m: blk(9, 1, 12, 0, 0),
        h: blk(14, 1, 7, 0, 0),
        num_bits: 5,
        alnum_bits: 5,
        byte_bits: 4,
        kanji_bits: 3,
    },
    RmqrSpec {
        rows: 9,
        cols: 59,
        m: blk(12, 1, 21, 0, 0),
        h: blk(22, 1, 11, 0, 0),
        num_bits: 6,
        alnum_bits: 5,
        byte_bits: 5,
        kanji_bits: 4,
    },
    RmqrSpec {
        rows: 9,
        cols: 77,
        m: blk(18, 1, 31, 0, 0),
        h: blk(16, 1, 8, 1, 9),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 5,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 9,
        cols: 99,
        m: blk(24, 1, 42, 0, 0),
        h: blk(22, 2, 11, 0, 0),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 6,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 9,
        cols: 139,
        m: blk(18, 1, 31, 1, 32),
        h: blk(22, 3, 11, 0, 0),
        num_bits: 8,
        alnum_bits: 7,
        byte_bits: 6,
        kanji_bits: 6,
    },
    // 11..=16: R11x27..R11x139
    RmqrSpec {
        rows: 11,
        cols: 27,
        m: blk(8, 1, 7, 0, 0),
        h: blk(10, 1, 5, 0, 0),
        num_bits: 4,
        alnum_bits: 4,
        byte_bits: 3,
        kanji_bits: 2,
    },
    RmqrSpec {
        rows: 11,
        cols: 43,
        m: blk(12, 1, 19, 0, 0),
        h: blk(20, 1, 11, 0, 0),
        num_bits: 6,
        alnum_bits: 5,
        byte_bits: 5,
        kanji_bits: 4,
    },
    RmqrSpec {
        rows: 11,
        cols: 59,
        m: blk(16, 1, 31, 0, 0),
        h: blk(16, 1, 7, 1, 8),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 5,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 11,
        cols: 77,
        m: blk(24, 1, 43, 0, 0),
        h: blk(22, 1, 11, 1, 12),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 6,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 11,
        cols: 99,
        m: blk(16, 1, 28, 1, 29),
        h: blk(30, 1, 14, 1, 15),
        num_bits: 8,
        alnum_bits: 7,
        byte_bits: 6,
        kanji_bits: 6,
    },
    RmqrSpec {
        rows: 11,
        cols: 139,
        m: blk(24, 2, 42, 0, 0),
        h: blk(30, 3, 14, 0, 0),
        num_bits: 8,
        alnum_bits: 7,
        byte_bits: 7,
        kanji_bits: 6,
    },
    // 17..=22: R13x27..R13x139
    RmqrSpec {
        rows: 13,
        cols: 27,
        m: blk(9, 1, 12, 0, 0),
        h: blk(14, 1, 7, 0, 0),
        num_bits: 5,
        alnum_bits: 5,
        byte_bits: 4,
        kanji_bits: 3,
    },
    RmqrSpec {
        rows: 13,
        cols: 43,
        m: blk(14, 1, 27, 0, 0),
        h: blk(28, 1, 13, 0, 0),
        num_bits: 6,
        alnum_bits: 6,
        byte_bits: 5,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 13,
        cols: 59,
        m: blk(22, 1, 38, 0, 0),
        h: blk(20, 2, 10, 0, 0),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 6,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 13,
        cols: 77,
        m: blk(16, 1, 26, 1, 27),
        h: blk(28, 1, 14, 1, 15),
        num_bits: 7,
        alnum_bits: 7,
        byte_bits: 6,
        kanji_bits: 6,
    },
    RmqrSpec {
        rows: 13,
        cols: 99,
        m: blk(20, 1, 36, 1, 37),
        h: blk(26, 1, 11, 2, 12),
        num_bits: 8,
        alnum_bits: 7,
        byte_bits: 7,
        kanji_bits: 6,
    },
    RmqrSpec {
        rows: 13,
        cols: 139,
        m: blk(20, 2, 35, 1, 36),
        h: blk(28, 2, 13, 2, 14),
        num_bits: 8,
        alnum_bits: 8,
        byte_bits: 7,
        kanji_bits: 7,
    },
    // 23..=27: R15x43..R15x139
    RmqrSpec {
        rows: 15,
        cols: 43,
        m: blk(18, 1, 33, 0, 0),
        h: blk(18, 1, 7, 1, 8),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 6,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 15,
        cols: 59,
        m: blk(26, 1, 48, 0, 0),
        h: blk(24, 2, 13, 0, 0),
        num_bits: 7,
        alnum_bits: 7,
        byte_bits: 6,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 15,
        cols: 77,
        m: blk(18, 1, 33, 1, 34),
        h: blk(24, 2, 10, 1, 11),
        num_bits: 8,
        alnum_bits: 7,
        byte_bits: 7,
        kanji_bits: 6,
    },
    RmqrSpec {
        rows: 15,
        cols: 99,
        m: blk(24, 2, 44, 0, 0),
        h: blk(22, 4, 12, 0, 0),
        num_bits: 8,
        alnum_bits: 7,
        byte_bits: 7,
        kanji_bits: 6,
    },
    RmqrSpec {
        rows: 15,
        cols: 139,
        m: blk(24, 2, 42, 1, 43),
        h: blk(26, 1, 13, 4, 14),
        num_bits: 9,
        alnum_bits: 8,
        byte_bits: 7,
        kanji_bits: 7,
    },
    // 28..=32: R17x43..R17x139
    RmqrSpec {
        rows: 17,
        cols: 43,
        m: blk(22, 1, 39, 0, 0),
        h: blk(20, 1, 10, 1, 11),
        num_bits: 7,
        alnum_bits: 6,
        byte_bits: 6,
        kanji_bits: 5,
    },
    RmqrSpec {
        rows: 17,
        cols: 59,
        m: blk(16, 2, 28, 0, 0),
        h: blk(30, 2, 14, 0, 0),
        num_bits: 8,
        alnum_bits: 7,
        byte_bits: 6,
        kanji_bits: 6,
    },
    RmqrSpec {
        rows: 17,
        cols: 77,
        m: blk(22, 2, 39, 0, 0),
        h: blk(28, 1, 12, 2, 13),
        num_bits: 8,
        alnum_bits: 7,
        byte_bits: 7,
        kanji_bits: 6,
    },
    RmqrSpec {
        rows: 17,
        cols: 99,
        m: blk(20, 2, 33, 1, 34),
        h: blk(26, 4, 14, 0, 0),
        num_bits: 8,
        alnum_bits: 8,
        byte_bits: 7,
        kanji_bits: 6,
    },
    RmqrSpec {
        rows: 17,
        cols: 139,
        m: blk(20, 4, 38, 0, 0),
        h: blk(26, 2, 12, 4, 13),
        num_bits: 9,
        alnum_bits: 8,
        byte_bits: 8,
        kanji_bits: 7,
    },
];

const fn alignment_columns(cols: u8) -> &'static [u32] {
    match cols {
        27 => &[],
        43 => &[21],
        59 => &[19, 39],
        77 => &[25, 51],
        99 => &[23, 49, 75],
        139 => &[27, 55, 83, 111],
        _ => &[],
    }
}

/// ISO/IEC 23941 single data mask pattern: `((y / 2) + (x / 3)) % 2 == 0`.
#[inline]
const fn rmqr_mask(x: u32, y: u32) -> bool {
    ((y / 2) + (x / 3)).is_multiple_of(2)
}

/// Computes the unmasked 18-bit BCH `(18, 6)` format codeword for `(v_idx, high_ecc)`.
const fn bch18_6(v_idx: usize, high_ecc: bool) -> u32 {
    let data = ((high_ecc as u32) << 5) | ((v_idx as u32) & 0x1F);
    let mut rem = data << 12;
    let mut bit = 17_i32;
    while bit >= 12 {
        if ((rem >> (bit as u32)) & 1) != 0 {
            rem ^= RMQR_BCH_POLY << ((bit - 12) as u32);
        }
        bit -= 1;
    }
    (data << 12) | rem
}

fn decode_rmqr_format(left_raw: u32, right_raw: u32) -> Option<(usize, bool)> {
    let mut best_dist = 5_u32;
    let mut best = None;
    for v_idx in 0..32_usize {
        for high_ecc in [false, true] {
            let unmasked = bch18_6(v_idx, high_ecc);
            let d_left = (left_raw ^ (unmasked ^ RMQR_MASK_LEFT)).count_ones();
            let d_right = (right_raw ^ (unmasked ^ RMQR_MASK_RIGHT)).count_ones();
            let dist = d_left.min(d_right);
            if dist < best_dist {
                best_dist = dist;
                best = Some((v_idx, high_ecc));
                if dist == 0 {
                    return best;
                }
            }
        }
    }
    best
}

/// Builds `(visual_grid, is_function_mask)` for an `rMQR` version per ISO/IEC 23941 Clause 6.3.
fn build_function_pattern(spec: RmqrSpec) -> (BitMatrix, BitMatrix) {
    let cols = u32::from(spec.cols);
    let rows = u32::from(spec.rows);
    let mut vis = BitMatrix::new(cols, rows);
    let mut func = BitMatrix::new(cols, rows);

    let mut set_fn = |x: u32, y: u32, dark: bool| {
        func.set(x, y, true);
        vis.set(x, y, dark);
    };

    // 1. Perimeter timing patterns on all 4 borders.
    for x in 0..cols {
        set_fn(x, 0, x % 2 == 0);
        set_fn(x, rows - 1, x % 2 == 0);
    }
    for y in 1..(rows - 1) {
        set_fn(0, y, y % 2 == 0);
        set_fn(cols - 1, y, y % 2 == 0);
    }

    // 2. Vertical alignment and timing columns.
    for &cx in alignment_columns(spec.cols) {
        for dy in 0..3_u32 {
            for dx in (cx - 1)..=(cx + 1) {
                let dark_top = !(dx == cx && dy == 1);
                set_fn(dx, dy, dark_top);
                let by = rows - 3 + dy;
                let dark_bot = !(dx == cx && by == rows - 2);
                set_fn(dx, by, dark_bot);
            }
        }
        for y in 3..(rows - 3) {
            set_fn(cx, y, y % 2 == 0);
        }
    }

    // 3. Top-left 7x7 finder pattern + white separator.
    for y in 0..7_u32 {
        for x in 0..7_u32 {
            let border = x == 0 || x == 6 || y == 0 || y == 6;
            let core = (2..=4).contains(&x) && (2..=4).contains(&y);
            set_fn(x, y, border || core);
        }
    }
    let sep_y_end = if rows == 7 { 6 } else { 8 };
    for y in 1..sep_y_end {
        set_fn(7, y, false);
    }
    if rows >= 9 {
        for x in 1..=7 {
            set_fn(x, 7, false);
        }
    }

    // 4. Bottom-right 5x5 finder sub-pattern.
    for dy in 0..5_u32 {
        for dx in 0..5_u32 {
            let x = cols - 5 + dx;
            let y = rows - 5 + dy;
            let border = dx == 0 || dx == 4 || dy == 0 || dy == 4;
            let center = dx == 2 && dy == 2;
            set_fn(x, y, border || center);
        }
    }

    // 5. Top-right and bottom-left corner finder triangles.
    set_fn(cols - 3, 0, true);
    set_fn(cols - 2, 0, true);
    set_fn(cols - 1, 0, true);
    set_fn(cols - 1, 1, true);
    set_fn(cols - 1, 2, true);
    set_fn(cols - 2, 1, false);

    if rows >= 9 {
        set_fn(0, rows - 1, true);
        set_fn(1, rows - 1, true);
        set_fn(2, rows - 1, true);
    }
    if rows >= 11 {
        set_fn(0, rows - 2, true);
        set_fn(1, rows - 2, false);
    }

    // 6. Reserve the 18 left + 18 right format information modules.
    for (x, y) in left_format_coords() {
        func.set(x, y, true);
    }
    for (x, y) in right_format_coords(cols, rows) {
        func.set(x, y, true);
    }

    (vis, func)
}

/// Returns the 18 finder-side format info coordinates in MSB-to-LSB order (bit 17 down to 0).
fn left_format_coords() -> [(u32, u32); 18] {
    let mut coords = [(0_u32, 0_u32); 18];
    let mut idx = 0_usize;
    for y in (1..=3).rev() {
        coords[idx] = (11, y);
        idx += 1;
    }
    for x in (8..=10).rev() {
        for y in (1..=5).rev() {
            coords[idx] = (x, y);
            idx += 1;
        }
    }
    coords
}

/// Returns the 18 sub-finder-side format info coordinates in MSB-to-LSB order (bit 17 down to 0).
fn right_format_coords(cols: u32, rows: u32) -> [(u32, u32); 18] {
    let mut coords = [(0_u32, 0_u32); 18];
    let mut idx = 0_usize;
    for dx in 3..=5 {
        coords[idx] = (cols - dx, rows - 6);
        idx += 1;
    }
    for dx in 6..=8 {
        for dy in 2..=6 {
            coords[idx] = (cols - dx, rows - dy);
            idx += 1;
        }
    }
    coords
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RmqrMode {
    Numeric,
    Alnum,
    Byte,
}

fn select_mode(payload: &[u8]) -> RmqrMode {
    if payload.iter().all(u8::is_ascii_digit) {
        RmqrMode::Numeric
    } else if payload.iter().all(|b| ALNUM_TABLE.contains(b)) {
        RmqrMode::Alnum
    } else {
        RmqrMode::Byte
    }
}

fn build_data_bitstream(
    payload: &[u8],
    spec: RmqrSpec,
    high_ecc: bool,
    eci: Option<u32>,
    gs1: bool,
) -> Option<Vec<u8>> {
    let data_cw = spec.blocks(high_ecc).data_codewords();
    let cap_bits = data_cw * 8;
    let mut bits = Vec::with_capacity(cap_bits);

    if gs1 {
        push_bits(&mut bits, 0b101, 3); // FNC1 in first position
    }
    if let Some(val) = eci {
        push_bits(&mut bits, 0b111, 3); // ECI mode indicator
        if val <= 127 {
            push_bits(&mut bits, val, 8);
        } else if val <= 16_383 {
            push_bits(&mut bits, 0x8000 | val, 16);
        } else {
            push_bits(&mut bits, 0xC0_0000 | val, 24);
        }
    }

    if !payload.is_empty() {
        let mode = if gs1 {
            // In GS1 Alphanumeric mode, literal '%' must be doubled and 0x1D becomes '%';
            // using Byte or Numeric/Alnum cleanly preserves exact bytes.
            select_mode(payload)
        } else {
            select_mode(payload)
        };
        match mode {
            RmqrMode::Numeric => {
                let count_bits = usize::from(spec.num_bits);
                if payload.len() >= (1_usize << count_bits) {
                    return None;
                }
                push_bits(&mut bits, 0b001, 3);
                push_bits(&mut bits, payload.len() as u32, count_bits);
                for chunk in payload.chunks(3) {
                    let mut v = 0_u32;
                    for &d in chunk {
                        v = v * 10 + u32::from(d - b'0');
                    }
                    let w = match chunk.len() {
                        3 => 10,
                        2 => 7,
                        _ => 4,
                    };
                    push_bits(&mut bits, v, w);
                }
            }
            RmqrMode::Alnum if !gs1 => {
                let count_bits = usize::from(spec.alnum_bits);
                if payload.len() >= (1_usize << count_bits) {
                    return None;
                }
                push_bits(&mut bits, 0b010, 3);
                push_bits(&mut bits, payload.len() as u32, count_bits);
                for chunk in payload.chunks(2) {
                    let i0 = ALNUM_TABLE.iter().position(|&c| c == chunk[0])? as u32;
                    if chunk.len() == 2 {
                        let i1 = ALNUM_TABLE.iter().position(|&c| c == chunk[1])? as u32;
                        push_bits(&mut bits, i0 * 45 + i1, 11);
                    } else {
                        push_bits(&mut bits, i0, 6);
                    }
                }
            }
            RmqrMode::Alnum | RmqrMode::Byte => {
                let count_bits = usize::from(spec.byte_bits);
                if payload.len() >= (1_usize << count_bits) {
                    return None;
                }
                push_bits(&mut bits, 0b011, 3);
                push_bits(&mut bits, payload.len() as u32, count_bits);
                for &b in payload {
                    push_bits(&mut bits, u32::from(b), 8);
                }
            }
        }
    }

    if bits.len() > cap_bits {
        return None;
    }

    // 3-bit terminator `000` (truncated if fewer than 3 bits remain).
    let term = (cap_bits - bits.len()).min(3);
    push_bits(&mut bits, 0, term);
    while !bits.len().is_multiple_of(8) {
        bits.push(0);
    }

    let mut codewords = Vec::with_capacity(data_cw);
    for byte_bits in bits.as_chunks::<8>().0 {
        let mut v = 0_u8;
        for &b in byte_bits {
            v = (v << 1) | b;
        }
        codewords.push(v);
    }
    const PAD_BYTES: [u8; 2] = [0xEC, 0x11];
    let mut pad_idx = 0_usize;
    while codewords.len() < data_cw {
        codewords.push(PAD_BYTES[pad_idx & 1]);
        pad_idx += 1;
    }
    Some(codewords)
}

fn interleave_rmqr_rs(data: &[u8], blocks: RmqrBlocks) -> Vec<u8> {
    let field = Gf2m::qr_256();
    let total_blocks = blocks.num_blocks();
    let mut data_slices: Vec<&[u8]> = Vec::with_capacity(total_blocks);
    let mut ecs: Vec<Vec<u8>> = Vec::with_capacity(total_blocks);
    let mut pos = 0_usize;

    for _ in 0..blocks.b1 {
        let len = usize::from(blocks.d1);
        let slice = &data[pos..pos + len];
        pos += len;
        ecs.push(gf256_encode(
            &field,
            slice,
            usize::from(blocks.ec_per_block),
        ));
        data_slices.push(slice);
    }
    for _ in 0..blocks.b2 {
        let len = usize::from(blocks.d2);
        let slice = &data[pos..pos + len];
        pos += len;
        ecs.push(gf256_encode(
            &field,
            slice,
            usize::from(blocks.ec_per_block),
        ));
        data_slices.push(slice);
    }

    let max_d = usize::from(blocks.d1).max(usize::from(blocks.d2));
    let mut out = Vec::with_capacity(blocks.total_codewords());
    for col in 0..max_d {
        for blk_slice in &data_slices {
            if let Some(&b) = blk_slice.get(col) {
                out.push(b);
            }
        }
    }
    for col in 0..usize::from(blocks.ec_per_block) {
        for ec_slice in &ecs {
            out.push(ec_slice[col]);
        }
    }
    out
}

fn deinterleave_rmqr_rs(raw: &[u8], blocks: RmqrBlocks) -> Option<(Vec<u8>, usize)> {
    if raw.len() != blocks.total_codewords() {
        return None;
    }
    let total_blocks = blocks.num_blocks();
    let mut lengths = Vec::with_capacity(total_blocks);
    lengths.extend(std::iter::repeat_n(
        usize::from(blocks.d1),
        usize::from(blocks.b1),
    ));
    lengths.extend(std::iter::repeat_n(
        usize::from(blocks.d2),
        usize::from(blocks.b2),
    ));

    let ec_len = usize::from(blocks.ec_per_block);
    let mut block_bufs: Vec<Vec<u8>> = lengths.iter().map(|&d| vec![0_u8; d + ec_len]).collect();
    let max_d = lengths.iter().copied().max().unwrap_or(0);
    let mut offset = 0_usize;
    for col in 0..max_d {
        for (block_buf, &dlen) in block_bufs.iter_mut().zip(&lengths) {
            if col < dlen
                && let Some(slot) = block_buf.get_mut(col)
            {
                *slot = *raw.get(offset)?;
                offset += 1;
            }
        }
    }
    for col in 0..ec_len {
        for (block_buf, &dlen) in block_bufs.iter_mut().zip(&lengths) {
            if let Some(slot) = block_buf.get_mut(dlen + col) {
                *slot = *raw.get(offset)?;
                offset += 1;
            }
        }
    }

    let field = Gf2m::qr_256();
    let mut out_data = Vec::with_capacity(blocks.data_codewords());
    let mut total_fixed = 0_usize;
    for (mut buf, dlen) in block_bufs.into_iter().zip(lengths) {
        total_fixed += gf256_decode(&field, &mut buf, ec_len).ok()?;
        out_data.extend_from_slice(&buf[..dlen]);
    }
    Some((out_data, total_fixed))
}

/// Encodes `payload` into an ISO/IEC 23941 `rMQR` [`BarcodeSymbol`].
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    if let Some(eci) = options.eci
        && eci > 999_999
    {
        return Err(BarcodeError::InvalidOptions(format!(
            "ECI designator {eci} exceeds maximum 999999"
        )));
    }
    let high_ecc = matches!(options.ecc, EccLevel::High | EccLevel::Quartile);
    let gs1 = options.gs1 == Gs1Mode::Gs1;
    let effective = if gs1 {
        crate::gs1::prepare_gs1_bytes(BarcodeFormat::RmQrCode, payload)?
    } else {
        payload.to_vec()
    };

    // Select the version with fewest total modules `(rows * cols)` that fits `effective`.
    let mut order: Vec<usize> = (0..32).collect();
    order.sort_by_key(|&i| {
        let s = RMQR_SPECS[i];
        (u32::from(s.rows) * u32::from(s.cols), s.rows, s.cols)
    });

    let mut chosen: Option<(usize, RmqrSpec, Vec<u8>)> = None;
    for v_idx in order {
        let spec = RMQR_SPECS[v_idx];
        if let Some(data_cw) = build_data_bitstream(&effective, spec, high_ecc, options.eci, gs1) {
            chosen = Some((v_idx, spec, data_cw));
            break;
        }
    }
    let (v_idx, spec, data_cw) = chosen.ok_or_else(|| {
        BarcodeError::capacity(
            BarcodeFormat::RmQrCode,
            "payload exceeds rMQR R17x139 capacity",
        )
    })?;

    let all_cw = interleave_rmqr_rs(&data_cw, spec.blocks(high_ecc));
    let (mut grid, func) = build_function_pattern(spec);
    let cols = u32::from(spec.cols);
    let rows = u32::from(spec.rows);

    // Place 18-bit BCH(18, 6) format info on finder and sub-finder sides (MSB first).
    let unmasked_fmt = bch18_6(v_idx, high_ecc);
    let left_fmt = unmasked_fmt ^ RMQR_MASK_LEFT;
    let right_fmt = unmasked_fmt ^ RMQR_MASK_RIGHT;
    for (i, (x, y)) in left_format_coords().into_iter().enumerate() {
        grid.set(x, y, ((left_fmt >> (17 - i)) & 1) != 0);
    }
    for (i, (x, y)) in right_format_coords(cols, rows).into_iter().enumerate() {
        grid.set(x, y, ((right_fmt >> (17 - i)) & 1) != 0);
    }

    // Place interleaved data + EC bits in 2-column vertical serpentine sweep from right to left.
    let mut bit_idx = 0_usize;
    let total_bits = all_cw.len() * 8;
    let mut reading_up = true;
    let mut x = (cols as i32) - 2;
    while x > 0 {
        for step in 0..rows {
            let y = if reading_up { rows - 1 - step } else { step };
            for col_off in 0..2_i32 {
                let xx = (x - col_off) as u32;
                if !func.get(xx, y) {
                    let data_bit = if bit_idx < total_bits {
                        ((all_cw[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                    } else {
                        false
                    };
                    bit_idx += 1;
                    grid.set(xx, y, data_bit ^ rmqr_mask(xx, y));
                }
            }
        }
        reading_up = !reading_up;
        x -= 2;
    }

    let hri = String::from_utf8_lossy(payload).into_owned();
    let ecc_out = if high_ecc {
        EccLevel::High
    } else {
        EccLevel::Medium
    };
    BarcodeSymbol::new(
        BarcodeFormat::RmQrCode,
        cols,
        rows,
        SymbolGeometry::SquareModules,
        grid.bits,
        hri,
        Some(ecc_out),
        Some(spec.name()),
        options,
    )
}

/// Decodes an ISO/IEC 23941 `rMQR` data bit stream into `(raw_bytes, text, eci)`.
fn decode_rmqr_bitstream(data: &[u8], spec: RmqrSpec) -> Option<(Vec<u8>, String, Option<u32>)> {
    let total_bits = data.len() * 8;
    let mut pos = 0_usize;
    let read_bits = |pos: &mut usize, count: usize| -> Option<u32> {
        if *pos + count > total_bits {
            return None;
        }
        let mut v = 0_u32;
        for _ in 0..count {
            let bit = (data[*pos / 8] >> (7 - (*pos % 8))) & 1;
            v = (v << 1) | u32::from(bit);
            *pos += 1;
        }
        Some(v)
    };

    let mut raw_out = Vec::new();
    let mut text_out = String::new();
    let mut seg_bytes = Vec::new();
    let mut active_eci: Option<u32> = None;
    let mut first_eci: Option<u32> = None;
    let mut gs1_mode = false;

    let flush_seg = |seg: &mut Vec<u8>, eci: Option<u32>, raw: &mut Vec<u8>, txt: &mut String| {
        if !seg.is_empty() {
            txt.push_str(&decode_bytes(seg, eci));
            raw.extend_from_slice(seg);
            seg.clear();
        }
    };

    while pos + 3 <= total_bits {
        let mode = read_bits(&mut pos, 3)?;
        match mode {
            0b000 => break, // Terminator
            0b001 => {
                // Numeric
                let count = read_bits(&mut pos, usize::from(spec.num_bits))? as usize;
                let mut rem = count;
                while rem > 0 {
                    let take = rem.min(3);
                    let w = 1 + 3 * take;
                    let val = read_bits(&mut pos, w)?;
                    let max_val = match take {
                        3 => 1000,
                        2 => 100,
                        _ => 10,
                    };
                    if val >= max_val {
                        return None;
                    }
                    match take {
                        3 => {
                            seg_bytes.push(b'0' + (val / 100) as u8);
                            seg_bytes.push(b'0' + ((val / 10) % 10) as u8);
                            seg_bytes.push(b'0' + (val % 10) as u8);
                        }
                        2 => {
                            seg_bytes.push(b'0' + (val / 10) as u8);
                            seg_bytes.push(b'0' + (val % 10) as u8);
                        }
                        _ => seg_bytes.push(b'0' + val as u8),
                    }
                    rem -= take;
                }
            }
            0b010 => {
                // Alphanumeric
                let count = read_bits(&mut pos, usize::from(spec.alnum_bits))? as usize;
                let mut buf = Vec::with_capacity(count);
                let mut rem = count;
                while rem >= 2 {
                    let v = read_bits(&mut pos, 11)?;
                    if v >= 45 * 45 {
                        return None;
                    }
                    buf.push(ALNUM_TABLE[(v / 45) as usize]);
                    buf.push(ALNUM_TABLE[(v % 45) as usize]);
                    rem -= 2;
                }
                if rem == 1 {
                    let v = read_bits(&mut pos, 6)?;
                    if v >= 45 {
                        return None;
                    }
                    buf.push(ALNUM_TABLE[v as usize]);
                }
                if gs1_mode {
                    let mut idx = 0_usize;
                    while idx < buf.len() {
                        if buf[idx] == b'%' {
                            if idx + 1 < buf.len() && buf[idx + 1] == b'%' {
                                seg_bytes.push(b'%');
                                idx += 2;
                            } else {
                                seg_bytes.push(0x1D);
                                idx += 1;
                            }
                        } else {
                            seg_bytes.push(buf[idx]);
                            idx += 1;
                        }
                    }
                } else {
                    seg_bytes.extend_from_slice(&buf);
                }
            }
            0b011 => {
                // Byte
                let count = read_bits(&mut pos, usize::from(spec.byte_bits))? as usize;
                for _ in 0..count {
                    seg_bytes.push(read_bits(&mut pos, 8)? as u8);
                }
            }
            0b100 => {
                // Kanji (13-bit Shift-JIS pairs -> ECI 20 Shift_JIS)
                flush_seg(&mut seg_bytes, active_eci, &mut raw_out, &mut text_out);
                let count = read_bits(&mut pos, usize::from(spec.kanji_bits))? as usize;
                let mut sjis = Vec::with_capacity(count * 2);
                for _ in 0..count {
                    let v = read_bits(&mut pos, 13)?;
                    let mut pair = ((v / 0xC0) << 8) | (v % 0xC0);
                    if pair < 0x1F00 {
                        pair += 0x8140;
                    } else {
                        pair += 0xC140;
                    }
                    sjis.push(((pair >> 8) & 0xFF) as u8);
                    sjis.push((pair & 0xFF) as u8);
                }
                text_out.push_str(&decode_bytes(&sjis, Some(20)));
                raw_out.extend_from_slice(&sjis);
            }
            0b101 => {
                // FNC1 in first position (GS1)
                gs1_mode = true;
            }
            0b110 => {
                // FNC1 in second position (8-bit AIM Application Indicator)
                let app = read_bits(&mut pos, 8)?;
                if app < 100 {
                    seg_bytes.push(b'0' + (app / 10) as u8);
                    seg_bytes.push(b'0' + (app % 10) as u8);
                } else if (165..=190).contains(&app) || (197..=222).contains(&app) {
                    seg_bytes.push((app - 100) as u8);
                } else {
                    return None;
                }
                gs1_mode = true;
            }
            0b111 => {
                // ECI
                flush_seg(&mut seg_bytes, active_eci, &mut raw_out, &mut text_out);
                let b1 = read_bits(&mut pos, 8)?;
                let val = if (b1 & 0x80) == 0 {
                    b1 & 0x7F
                } else if (b1 & 0xC0) == 0x80 {
                    let b2 = read_bits(&mut pos, 8)?;
                    ((b1 & 0x3F) << 8) | b2
                } else if (b1 & 0xE0) == 0xC0 {
                    let b23 = read_bits(&mut pos, 16)?;
                    ((b1 & 0x1F) << 16) | b23
                } else {
                    return None;
                };
                active_eci = Some(val);
                if first_eci.is_none() {
                    first_eci = Some(val);
                }
            }
            _ => return None,
        }
    }

    flush_seg(&mut seg_bytes, active_eci, &mut raw_out, &mut text_out);
    Some((raw_out, text_out, first_eci))
}

/// Decodes a sampled `cols x rows` `rMQR` grid.
pub(crate) fn decode_rmqr_grid(
    grid: &BitMatrix,
    quad: Quad,
    orientation: SymbolOrientation,
) -> Option<DecodedBarcode> {
    let cols = grid.width;
    let rows = grid.height;
    if !matches!(rows, 7 | 9 | 11 | 13 | 15 | 17) || !matches!(cols, 27 | 43 | 59 | 77 | 99 | 139) {
        return None;
    }

    // Verify 7x7 top-left finder core and 5x5 bottom-right sub-finder core.
    let mut finder_err = 0_u32;
    for y in 0..7_u32 {
        for x in 0..7_u32 {
            let exp = x == 0
                || x == 6
                || y == 0
                || y == 6
                || ((2..=4).contains(&x) && (2..=4).contains(&y));
            if grid.get(x, y) != exp {
                finder_err += 1;
            }
        }
    }
    if finder_err > 5 {
        return None;
    }
    let mut sub_err = 0_u32;
    for dy in 0..5_u32 {
        for dx in 0..5_u32 {
            let exp = dx == 0 || dx == 4 || dy == 0 || dy == 4 || (dx == 2 && dy == 2);
            if grid.get(cols - 5 + dx, rows - 5 + dy) != exp {
                sub_err += 1;
            }
        }
    }
    if sub_err > 4 {
        return None;
    }

    // Read both 18-bit format codewords.
    let mut left_raw = 0_u32;
    for (x, y) in left_format_coords() {
        left_raw = (left_raw << 1) | u32::from(grid.get(x, y));
    }
    let mut right_raw = 0_u32;
    for (x, y) in right_format_coords(cols, rows) {
        right_raw = (right_raw << 1) | u32::from(grid.get(x, y));
    }

    let (v_idx, high_ecc) = decode_rmqr_format(left_raw, right_raw)?;
    let spec = RMQR_SPECS[v_idx];
    if u32::from(spec.cols) != cols || u32::from(spec.rows) != rows {
        return None;
    }

    let (_, func) = build_function_pattern(spec);
    let blocks = spec.blocks(high_ecc);
    let total_cw = blocks.total_codewords();
    let mut raw_cw = Vec::with_capacity(total_cw);
    let mut cur_byte = 0_u8;
    let mut bits_read = 0_usize;
    let mut reading_up = true;
    let mut x = (cols as i32) - 2;
    while x > 0 {
        for step in 0..rows {
            let y = if reading_up { rows - 1 - step } else { step };
            for col_off in 0..2_i32 {
                let xx = (x - col_off) as u32;
                if !func.get(xx, y) {
                    let bit = grid.get(xx, y) ^ rmqr_mask(xx, y);
                    cur_byte = (cur_byte << 1) | u8::from(bit);
                    bits_read += 1;
                    if bits_read.is_multiple_of(8) {
                        raw_cw.push(cur_byte);
                        cur_byte = 0;
                    }
                }
            }
        }
        reading_up = !reading_up;
        x -= 2;
    }
    if raw_cw.len() != total_cw {
        return None;
    }

    let (data_cw, errors_corrected) = deinterleave_rmqr_rs(&raw_cw, blocks)?;
    let (raw_bytes, text, eci) = decode_rmqr_bitstream(&data_cw, spec)?;
    let ecc_level = Some(if high_ecc {
        EccLevel::High
    } else {
        EccLevel::Medium
    });

    Some(DecodedBarcode {
        format: BarcodeFormat::RmQrCode,
        text,
        raw_bytes,
        quad,
        orientation,
        ecc_level,
        version: Some(spec.name()),
        eci,
        addon: None,
        errors_corrected,
    })
}

fn tight_dark_bounds(
    matrix: &BitMatrix,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> Option<(u32, u32, u32, u32)> {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0_u32;
    let mut max_y = 0_u32;
    let mut any = false;
    for y in y0..y1.min(matrix.height) {
        for x in x0..x1.min(matrix.width) {
            if matrix.get(x, y) {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x + 1);
                max_y = max_y.max(y + 1);
                any = true;
            }
        }
    }
    any.then_some((min_x, min_y, max_x, max_y))
}

/// Detects and decodes ISO/IEC 23941 `rMQR` symbols in `matrix`.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    if matrix.width < 27 || matrix.height < 7 {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();

    // 1. Candidate dark bounding boxes (whole image + connected regions).
    let mut boxes: Vec<(u32, u32, u32, u32)> = Vec::new();
    if let Some(bb) = tight_dark_bounds(matrix, 0, 0, matrix.width, matrix.height) {
        boxes.push(bb);
    }
    for r in matrix.candidate_regions(&options.cancel)? {
        if let Some(bb) = tight_dark_bounds(
            matrix,
            r.x0.floor().max(0.0) as u32,
            r.y0.floor().max(0.0) as u32,
            r.x1.ceil().min(matrix.width as f32) as u32,
            r.y1.ceil().min(matrix.height as f32) as u32,
        ) && !boxes.contains(&bb)
        {
            boxes.push(bb);
        }
    }

    for (x0, y0, x1, y1) in boxes {
        options.cancel.check()?;
        let bw = x1.saturating_sub(x0);
        let bh = y1.saturating_sub(y0);
        if bw < 20 || bh < 7 {
            continue;
        }
        let aspect = (bw as f64) / (bh as f64);
        let mut hit_box = false;

        for spec in RMQR_SPECS {
            let sym_aspect = f64::from(spec.cols) / f64::from(spec.rows);
            if (aspect - sym_aspect).abs() > sym_aspect * 0.25 {
                continue;
            }
            for orient in [SymbolOrientation::Deg0, SymbolOrientation::Deg180] {
                let dst = match orient {
                    SymbolOrientation::Deg0 => [
                        (f64::from(x0), f64::from(y0)),
                        (f64::from(x1), f64::from(y0)),
                        (f64::from(x1), f64::from(y1)),
                        (f64::from(x0), f64::from(y1)),
                    ],
                    _ => [
                        (f64::from(x1), f64::from(y1)),
                        (f64::from(x0), f64::from(y1)),
                        (f64::from(x0), f64::from(y0)),
                        (f64::from(x1), f64::from(y0)),
                    ],
                };
                let Some(h) = PerspectiveTransform::quad_to_quad(
                    [
                        (0.0, 0.0),
                        (f64::from(spec.cols), 0.0),
                        (f64::from(spec.cols), f64::from(spec.rows)),
                        (0.0, f64::from(spec.rows)),
                    ],
                    dst,
                ) else {
                    continue;
                };
                let Some(grid) = matrix.sample_grid(u32::from(spec.cols), u32::from(spec.rows), &h)
                else {
                    continue;
                };
                let Some(quad) =
                    quad_from_homography(&h, f64::from(spec.cols), f64::from(spec.rows))
                else {
                    continue;
                };
                if let Some(decoded) = decode_rmqr_grid(&grid, quad, orient) {
                    results.push(decoded);
                    hit_box = true;
                    break;
                }
            }
            if hit_box {
                break;
            }
        }

        if !hit_box
            && options.rotation == RotationMode::Auto
            && let Some(corners) = region_outer_quad_corners(matrix, x0, y0, x1, y1)
        {
            'skew: for rot_idx in 0..4_usize {
                let dst = [
                    corners[rot_idx],
                    corners[(rot_idx + 1) % 4],
                    corners[(rot_idx + 2) % 4],
                    corners[(rot_idx + 3) % 4],
                ];
                let top_len = (dst[1].0 - dst[0].0).hypot(dst[1].1 - dst[0].1);
                let side_len = (dst[3].0 - dst[0].0).hypot(dst[3].1 - dst[0].1);
                if side_len < 5.0 {
                    continue;
                }
                let q_aspect = top_len / side_len;
                for spec in RMQR_SPECS {
                    let sym_aspect = f64::from(spec.cols) / f64::from(spec.rows);
                    if (q_aspect - sym_aspect).abs() > sym_aspect * 0.28 {
                        continue;
                    }
                    let Some(h) = PerspectiveTransform::quad_to_quad(
                        [
                            (0.0, 0.0),
                            (f64::from(spec.cols), 0.0),
                            (f64::from(spec.cols), f64::from(spec.rows)),
                            (0.0, f64::from(spec.rows)),
                        ],
                        dst,
                    ) else {
                        continue;
                    };
                    let Some(grid) =
                        matrix.sample_grid(u32::from(spec.cols), u32::from(spec.rows), &h)
                    else {
                        continue;
                    };
                    let Some(quad) =
                        quad_from_homography(&h, f64::from(spec.cols), f64::from(spec.rows))
                    else {
                        continue;
                    };
                    if let Some(decoded) = decode_rmqr_grid(&grid, quad, SymbolOrientation::Deg0) {
                        results.push(decoded);
                        break 'skew;
                    }
                }
            }
        }

        if results.len() >= options.max_results {
            return Ok(results);
        }
    }

    // 2. Finder-anchored fallback for multi-element pages where global dark bounds span other objects.
    if results.is_empty() {
        for finder in find_qr_finders(matrix) {
            options.cancel.check()?;
            let m = finder.module_size;
            if m < 0.8 {
                continue;
            }
            let ul_x = finder.x - 3.5 * m;
            let ul_y = finder.y - 3.5 * m;
            if ul_x < -m || ul_y < -m {
                continue;
            }
            for spec in RMQR_SPECS {
                let w_px = f64::from(spec.cols) * m;
                let h_px = f64::from(spec.rows) * m;
                if ul_x + w_px > f64::from(matrix.width) + m
                    || ul_y + h_px > f64::from(matrix.height) + m
                {
                    continue;
                }
                let dst = [
                    (ul_x, ul_y),
                    (ul_x + w_px, ul_y),
                    (ul_x + w_px, ul_y + h_px),
                    (ul_x, ul_y + h_px),
                ];
                let Some(h) = PerspectiveTransform::quad_to_quad(
                    [
                        (0.0, 0.0),
                        (f64::from(spec.cols), 0.0),
                        (f64::from(spec.cols), f64::from(spec.rows)),
                        (0.0, f64::from(spec.rows)),
                    ],
                    dst,
                ) else {
                    continue;
                };
                let Some(grid) = matrix.sample_grid(u32::from(spec.cols), u32::from(spec.rows), &h)
                else {
                    continue;
                };
                let quad = Quad {
                    ul: Point::new(ul_x as f32, ul_y as f32),
                    ur: Point::new((ul_x + w_px) as f32, ul_y as f32),
                    ll: Point::new(ul_x as f32, (ul_y + h_px) as f32),
                    lr: Point::new((ul_x + w_px) as f32, (ul_y + h_px) as f32),
                };
                if let Some(decoded) = decode_rmqr_grid(&grid, quad, SymbolOrientation::Deg0) {
                    results.push(decoded);
                    break;
                }
            }
            if results.len() >= options.max_results {
                break;
            }
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_pixmap, encode as encode_barcode};

    fn parse_ascii_matrix(art: &str) -> BitMatrix {
        let lines: Vec<&str> = art.lines().filter(|l| !l.is_empty()).collect();
        let rows = lines.len() as u32;
        let cols = lines[0].len() as u32;
        let mut bm = BitMatrix::new(cols, rows);
        for (y, line) in lines.iter().enumerate() {
            for (x, ch) in line.chars().enumerate() {
                bm.set(x as u32, y as u32, ch == 'X');
            }
        }
        bm
    }

    #[test]
    fn rmqr_decodes_iso_23941_reference_vectors() {
        let r7x43m = parse_ascii_matrix(
            "XXXXXXX X X X X X X XXX X X X X X X X X XXX\n\
             X     X  X XXX  XXXXX XXX      X X XX   X X\n\
             X XXX X X XXX X X X XXXX XXXX X  X XXXXXXXX\n\
             X XXX X  XX    XXXXX   XXXXXX   X X   X   X\n\
             X XXX X   XX  XXX   XXXXXXX  X X  XX  X X X\n\
             X     X XXXXX XXX XXX XXXXX    XXXXXX X   X\n\
             XXXXXXX X X X X X X XXX X X X X X X X XXXXX",
        );
        let d1 = decode_rmqr_grid(&r7x43m, Quad::default(), SymbolOrientation::Deg0)
            .expect("R7x43M must decode");
        assert_eq!(d1.text, "ABCDEFG");
        assert_eq!(d1.version.as_deref(), Some("R7x43"));
        assert_eq!(d1.ecc_level, Some(EccLevel::Medium));

        let r9x59h = parse_ascii_matrix(
            "XXXXXXX X X X X X XXX X X X X X X X X XXX X X X X X X X XXX\n\
             X     X    X  XXXXX XXX X  X XXXXXXXX X X  X    X XXXX  X X\n\
             X XXX X XX XXX  X XXX XXXX  X         XXXXXXX  X XXXXX X  X\n\
             X XXX X XXXX X XX X   XX   XXXX XX  XX   X  X  X XXX     X \n\
             X XXX X    X    X XX XXXXXX X X XX   X XX   X X XXXX  XXXXX\n\
             X     X X  X  X  X  XXX X X   X   XX  X XXXX XX  X X  X   X\n\
             XXXXXXX  XXXXX  XXXXXX X XX XXX X    XXXX  X    X  X XX X X\n\
                       XXX  XXXX XX XXX    X XXXXXXX X XX XXX  XX XX   X\n\
             XXX X X X X X X X XXX X X X X X X X X XXX X X X X X X XXXXX",
        );
        let d2 = decode_rmqr_grid(&r9x59h, Quad::default(), SymbolOrientation::Deg0)
            .expect("R9x59H must decode");
        assert_eq!(d2.text, "ABCDEFGHIJKLMN");
        assert_eq!(d2.version.as_deref(), Some("R9x59"));
        assert_eq!(d2.ecc_level, Some(EccLevel::High));

        let r11x27h = parse_ascii_matrix(
            "XXXXXXX X X X X X X X X XXX\n\
             X     X  XX        X  X X X\n\
             X XXX X    X  XX X   X   XX\n\
             X XXX X XXXX XX X  XXXXXX  \n\
             X XXX X  X X XX  XX   XXX X\n\
             X     X XXX  X XX  XXXX  X \n\
             XXXXXXX     X   XX  X XXXXX\n\
                        X   X   X  X   X\n\
             XXXX  X   X X XX XXXXXX X X\n\
             X XX XXXXXX XXX  XXXX X   X\n\
             XXX X X X X X X X X X XXXXX",
        );
        let d3 = decode_rmqr_grid(&r11x27h, Quad::default(), SymbolOrientation::Deg0)
            .expect("R11x27H must decode");
        assert_eq!(d3.text, "ABCDEF");
        assert_eq!(d3.version.as_deref(), Some("R11x27"));
        assert_eq!(d3.ecc_level, Some(EccLevel::High));
    }

    #[test]
    fn rmqr_roundtrips_numeric_alphanumeric_byte_and_high_ecc() {
        for (payload, ecc) in [
            ("0123456789012345", EccLevel::Medium),
            ("RMQR-ISO-23941-OK", EccLevel::High),
            (
                "https://rupdf.example/rmqr?id=23941&mode=byte",
                EccLevel::Medium,
            ),
        ] {
            let enc = EncodeOptions {
                ecc,
                ..EncodeOptions::default()
            };
            let sym = encode_barcode(BarcodeFormat::RmQrCode, payload, &enc).expect("encode rmqr");
            let pm = sym.to_pixmap(4).expect("pixmap");
            let dec = DecodeOptions {
                formats: vec![BarcodeFormat::RmQrCode],
                ..DecodeOptions::default()
            };
            let found = decode_pixmap(&pm, &dec).expect("decode rmqr");
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].text, payload);
            assert_eq!(found[0].ecc_level, Some(ecc));
        }
    }
}
