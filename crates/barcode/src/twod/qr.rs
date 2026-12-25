//! QR Code (ISO/IEC 18004) Versions 1–40 encoder, finder/perspective detector, and decoder.

use std::cmp::Reverse;

use rupdf_core::{Point, Quad};

use crate::gf::Gf2m;
use crate::image::{BitMatrix, PerspectiveTransform};
use crate::rs::{gf256_decode, gf256_encode};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EccLevel,
    EncodeOptions, SymbolGeometry, SymbolOrientation,
};

/// QR Code error correction levels in canonical index order `[L, M, Q, H]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QrEcc {
    Low = 0,
    Medium = 1,
    Quartile = 2,
    High = 3,
}

impl QrEcc {
    pub(crate) const fn from_option(ecc: EccLevel) -> Self {
        match ecc {
            EccLevel::Low => Self::Low,
            EccLevel::Auto | EccLevel::Medium => Self::Medium,
            EccLevel::Quartile => Self::Quartile,
            EccLevel::High => Self::High,
            EccLevel::Level(0) => Self::Low,
            EccLevel::Level(1) => Self::Medium,
            EccLevel::Level(2) => Self::Quartile,
            EccLevel::Level(_) => Self::High,
        }
    }

    pub(crate) const fn to_ecc_level(self) -> EccLevel {
        match self {
            Self::Low => EccLevel::Low,
            Self::Medium => EccLevel::Medium,
            Self::Quartile => EccLevel::Quartile,
            Self::High => EccLevel::High,
        }
    }

    /// 2-bit format indicator per ISO/IEC 18004 Table 12 (`L=01, M=00, Q=11, H=10`).
    const fn format_bits(self) -> u16 {
        match self {
            Self::Low => 1,
            Self::Medium => 0,
            Self::Quartile => 3,
            Self::High => 2,
        }
    }
}

/// ISO/IEC 18004 Table 9: EC codewords per block for `[L, M, Q, H]` across Versions 1..=40.
const EC_PER_BLOCK: [[u8; 40]; 4] = [
    [
        7, 10, 15, 20, 26, 18, 20, 24, 30, 18, 20, 24, 26, 30, 22, 24, 28, 30, 28, 28, 28, 28, 30,
        30, 26, 28, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30,
    ],
    [
        10, 16, 26, 18, 24, 16, 18, 22, 22, 26, 30, 22, 22, 24, 24, 28, 28, 26, 26, 26, 26, 28, 28,
        28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    ],
    [
        13, 22, 18, 26, 18, 24, 18, 22, 20, 24, 28, 26, 24, 20, 30, 24, 28, 28, 26, 30, 28, 30, 30,
        30, 30, 28, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30,
    ],
    [
        17, 28, 22, 16, 22, 28, 26, 26, 24, 28, 24, 28, 22, 24, 24, 30, 28, 28, 26, 28, 30, 24, 30,
        30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30,
    ],
];

/// ISO/IEC 18004 Table 9: Number of RS blocks for `[L, M, Q, H]` across Versions 1..=40.
const NUM_BLOCKS: [[u8; 40]; 4] = [
    [
        1, 1, 1, 1, 1, 2, 2, 2, 2, 4, 4, 4, 4, 4, 6, 6, 6, 6, 7, 8, 8, 9, 9, 10, 12, 12, 12, 13,
        14, 15, 16, 17, 18, 19, 19, 20, 21, 22, 24, 25,
    ],
    [
        1, 1, 1, 2, 2, 4, 4, 4, 5, 5, 5, 8, 9, 9, 10, 10, 11, 13, 14, 16, 17, 17, 18, 20, 21, 23,
        25, 26, 28, 29, 31, 33, 35, 37, 38, 40, 43, 45, 47, 49,
    ],
    [
        1, 1, 2, 2, 4, 4, 6, 6, 8, 8, 8, 10, 12, 16, 12, 17, 16, 18, 21, 20, 23, 23, 25, 27, 29,
        34, 34, 35, 38, 40, 43, 45, 48, 51, 53, 56, 59, 62, 65, 68,
    ],
    [
        1, 1, 2, 4, 4, 4, 5, 6, 8, 8, 11, 11, 16, 16, 18, 16, 19, 21, 25, 25, 25, 34, 30, 32, 35,
        37, 40, 42, 45, 48, 51, 54, 57, 60, 63, 66, 70, 74, 77, 81,
    ],
];

/// Alphanumeric mode character table (45 characters, ISO/IEC 18004 Table 5).
pub(crate) const ALNUM_TABLE: &[u8; 45] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";

/// Format information XOR mask (`101010000010010`).
const FORMAT_MASK: u16 = 0x5412;

/// Total raw data+EC codewords for QR Version `version` (`1..=40`).
fn total_codewords(version: u8) -> usize {
    let v = usize::from(version);
    let n = 17 + 4 * v;
    let align_mods = if v == 1 {
        0
    } else {
        let k = v / 7 + 2;
        25 * (k * k - 3) - 10 * (k - 2)
    };
    let version_mods = if v >= 7 { 36 } else { 0 };
    let data_bits = n * n - 192 - 2 * (n - 16) - 31 - align_mods - version_mods;
    data_bits / 8
}

/// Total data codewords available for `(version, ecc)`.
fn data_codewords(version: u8, ecc: QrEcc) -> usize {
    let idx = usize::from(version - 1);
    let ec_per = usize::from(EC_PER_BLOCK[ecc as usize][idx]);
    let blocks = usize::from(NUM_BLOCKS[ecc as usize][idx]);
    total_codewords(version) - ec_per * blocks
}

/// Returns alignment pattern center coordinates for QR Version `version` (empty for V1).
fn alignment_positions(version: u8) -> Vec<u32> {
    if version <= 1 {
        return Vec::new();
    }
    let v = u32::from(version);
    let num = v / 7 + 2;
    let step = if version == 32 {
        26
    } else {
        ((v * 4 + num * 2 + 1) / (num * 2 - 2)) * 2
    };
    let mut pos = vec![6_u32];
    let last = 17 + 4 * v - 7;
    let mut cur = last;
    let mut tail = Vec::with_capacity((num - 1) as usize);
    for _ in 0..(num - 1) {
        tail.push(cur);
        cur = cur.saturating_sub(step);
    }
    tail.reverse();
    pos.extend(tail);
    pos
}

/// Computes the 15-bit masked BCH(15,5) format word for `(ecc, mask)`.
fn encode_format_info(ecc: QrEcc, mask: u8) -> u16 {
    let data = (ecc.format_bits() << 3) | u16::from(mask & 7);
    let mut rem = data << 10;
    for bit in (10..=14).rev() {
        if ((rem >> bit) & 1) != 0 {
            rem ^= 0x537 << (bit - 10);
        }
    }
    ((data << 10) | rem) ^ FORMAT_MASK
}

/// Decodes a 15-bit format word by minimum Hamming distance (`<= 3`).
fn decode_format_info(raw1: u16, raw2: u16) -> Option<(QrEcc, u8)> {
    let mut best_dist = 4_u32;
    let mut best = None;
    for ecc in [QrEcc::Low, QrEcc::Medium, QrEcc::Quartile, QrEcc::High] {
        for mask in 0..8_u8 {
            let code = encode_format_info(ecc, mask);
            let d = (code ^ raw1).count_ones().min((code ^ raw2).count_ones());
            if d < best_dist {
                best_dist = d;
                best = Some((ecc, mask));
            }
        }
    }
    best
}

/// Computes the 18-bit BCH(18,6) version information word for `version` (`7..=40`).
fn encode_version_info(version: u8) -> u32 {
    let data = u32::from(version);
    let mut rem = data << 12;
    for bit in (12..=17).rev() {
        if ((rem >> bit) & 1) != 0 {
            rem ^= 0x1F25 << (bit - 12);
        }
    }
    (data << 12) | rem
}

/// Decodes an 18-bit version word by minimum Hamming distance (`<= 3`).
fn decode_version_info(raw: u32) -> Option<u8> {
    let mut best_dist = 4_u32;
    let mut best = None;
    for v in 7..=40_u8 {
        let d = (encode_version_info(v) ^ raw).count_ones();
        if d < best_dist {
            best_dist = d;
            best = Some(v);
        }
    }
    best
}

/// Evaluates QR mask condition `mask` (`0..=7`) at `(row, col)`.
fn mask_bit(mask: u8, r: u32, c: u32) -> bool {
    match mask {
        0 => (r + c) % 2 == 0,
        1 => r % 2 == 0,
        2 => c % 3 == 0,
        3 => (r + c) % 3 == 0,
        4 => ((r / 2) + (c / 3)) % 2 == 0,
        5 => ((r * c) % 2 + (r * c) % 3) == 0,
        6 => (((r * c) % 2) + ((r * c) % 3)) % 2 == 0,
        _ => (((r + c) % 2) + ((r * c) % 3)) % 2 == 0,
    }
}

pub(crate) fn push_bits(out: &mut Vec<u8>, value: u32, count: usize) {
    for shift in (0..count).rev() {
        out.push(((value >> shift) & 1) as u8);
    }
}

/// Character count indicator bit width for `(version, mode)`.
fn char_count_bits(version: u8, mode: u8) -> usize {
    match (version, mode) {
        (1..=9, 1) => 10,
        (1..=9, 2) => 9,
        (1..=9, 4) => 8,
        (10..=26, 1) => 12,
        (10..=26, 2) => 11,
        (10..=26, 4) => 16,
        (_, 1) => 14,
        (_, 2) => 13,
        _ => 16,
    }
}

/// Selects the optimal single-segment mode (Numeric, Alphanumeric, or Byte) and builds bits for `version`.
fn encode_payload_bits(payload: &[u8], version: u8, eci: Option<u32>) -> Vec<u8> {
    let mut bits = Vec::with_capacity(payload.len() * 8 + 32);
    if let Some(eci_val) = eci {
        push_bits(&mut bits, 0b0111, 4);
        if eci_val < 128 {
            push_bits(&mut bits, eci_val, 8);
        } else if eci_val < 16_384 {
            push_bits(&mut bits, 0x8000 | eci_val, 16);
        } else {
            push_bits(&mut bits, 0xC0_0000 | (eci_val & 0x1F_FFFF), 24);
        }
    }

    let is_num = !payload.is_empty() && payload.iter().all(u8::is_ascii_digit);
    let is_alnum =
        !payload.is_empty() && !is_num && payload.iter().all(|b| ALNUM_TABLE.contains(b));

    if is_num {
        push_bits(&mut bits, 0b0001, 4);
        push_bits(&mut bits, payload.len() as u32, char_count_bits(version, 1));
        for chunk in payload.chunks(3) {
            let mut val = 0_u32;
            for &b in chunk {
                val = val * 10 + u32::from(b - b'0');
            }
            let w = match chunk.len() {
                3 => 10,
                2 => 7,
                _ => 4,
            };
            push_bits(&mut bits, val, w);
        }
    } else if is_alnum {
        push_bits(&mut bits, 0b0010, 4);
        push_bits(&mut bits, payload.len() as u32, char_count_bits(version, 2));
        for chunk in payload.chunks(2) {
            let v0 = ALNUM_TABLE.iter().position(|&c| c == chunk[0]).unwrap_or(0) as u32;
            if chunk.len() == 2 {
                let v1 = ALNUM_TABLE.iter().position(|&c| c == chunk[1]).unwrap_or(0) as u32;
                push_bits(&mut bits, v0 * 45 + v1, 11);
            } else {
                push_bits(&mut bits, v0, 6);
            }
        }
    } else {
        push_bits(&mut bits, 0b0100, 4);
        push_bits(&mut bits, payload.len() as u32, char_count_bits(version, 4));
        for &b in payload {
            push_bits(&mut bits, u32::from(b), 8);
        }
    }
    bits
}

/// Builds function-pattern mask and places fixed patterns for QR Version `version`.
fn build_function_grid(version: u8) -> (BitMatrix, BitMatrix) {
    let size = 17 + 4 * u32::from(version);
    let mut modules = BitMatrix::new(size, size);
    let mut is_func = BitMatrix::new(size, size);

    let set_fn = |modules: &mut BitMatrix, is_func: &mut BitMatrix, x: u32, y: u32, dark: bool| {
        if x < size && y < size {
            modules.set(x, y, dark);
            is_func.set(x, y, true);
        }
    };

    // 3 Finder patterns + 1-module separators.
    for &(fx, fy) in &[(0_i32, 0_i32), (size as i32 - 7, 0), (0, size as i32 - 7)] {
        for dy in -1..=7_i32 {
            for dx in -1..=7_i32 {
                let x = fx + dx;
                let y = fy + dy;
                if x < 0 || y < 0 || x >= size as i32 || y >= size as i32 {
                    continue;
                }
                let in_finder = (0..7).contains(&dx) && (0..7).contains(&dy);
                let dark = in_finder
                    && (dx == 0
                        || dx == 6
                        || dy == 0
                        || dy == 6
                        || ((2..=4).contains(&dx) && (2..=4).contains(&dy)));
                set_fn(&mut modules, &mut is_func, x as u32, y as u32, dark);
            }
        }
    }

    // Timing patterns at row 6 and col 6.
    for i in 8..(size - 8) {
        let dark = i % 2 == 0;
        set_fn(&mut modules, &mut is_func, i, 6, dark);
        set_fn(&mut modules, &mut is_func, 6, i, dark);
    }

    // Alignment patterns.
    let align = alignment_positions(version);
    let last = align.len();
    for (iy, &ay) in align.iter().enumerate() {
        for (ix, &ax) in align.iter().enumerate() {
            // Skip corners occupied by the three finder patterns.
            if (ix == 0 && iy == 0) || (ix == last - 1 && iy == 0) || (ix == 0 && iy == last - 1) {
                continue;
            }
            for dy in -2..=2_i32 {
                for dx in -2..=2_i32 {
                    let dark = dx.abs().max(dy.abs()) != 1;
                    set_fn(
                        &mut modules,
                        &mut is_func,
                        (ax as i32 + dx) as u32,
                        (ay as i32 + dy) as u32,
                        dark,
                    );
                }
            }
        }
    }

    // Reserve format information areas and fixed dark module (8, size - 8).
    for i in 0..9 {
        if i != 6 {
            is_func.set(8, i, true);
            is_func.set(i, 8, true);
        }
    }
    for i in 0..8 {
        is_func.set(size - 1 - i, 8, true);
        is_func.set(8, size - 1 - i, true);
    }
    set_fn(&mut modules, &mut is_func, 8, size - 8, true);

    // Version information blocks for V7..=V40.
    if version >= 7 {
        let v_bits = encode_version_info(version);
        for i in 0..18_u32 {
            let dark = ((v_bits >> i) & 1) != 0;
            let a = size - 11 + (i % 3);
            let b = i / 3;
            set_fn(&mut modules, &mut is_func, a, b, dark);
            set_fn(&mut modules, &mut is_func, b, a, dark);
        }
    }

    (modules, is_func)
}

/// Writes the 15-bit format info into both standard positions of `modules`.
fn write_format_info(modules: &mut BitMatrix, ecc: QrEcc, mask: u8) {
    let size = modules.width;
    let bits = encode_format_info(ecc, mask);
    let bit = |i: u32| ((bits >> i) & 1) != 0;
    // Copy 1: around top-left finder.
    for i in 0..6 {
        modules.set(8, i, bit(i));
    }
    modules.set(8, 7, bit(6));
    modules.set(8, 8, bit(7));
    modules.set(7, 8, bit(8));
    for i in 9..15 {
        modules.set(14 - i, 8, bit(i));
    }
    // Copy 2: top-right and bottom-left.
    for i in 0..8 {
        modules.set(size - 1 - i, 8, bit(i));
    }
    for i in 8..15 {
        modules.set(8, size - 15 + i, bit(i));
    }
}

/// Reads both copies of the 15-bit format info from a sampled QR grid.
fn read_format_info(grid: &BitMatrix) -> (u16, u16) {
    let size = grid.width;
    let mut f1 = 0_u16;
    for i in 0..6 {
        f1 |= u16::from(grid.get(8, i)) << i;
    }
    f1 |= u16::from(grid.get(8, 7)) << 6;
    f1 |= u16::from(grid.get(8, 8)) << 7;
    f1 |= u16::from(grid.get(7, 8)) << 8;
    for i in 9..15 {
        f1 |= u16::from(grid.get(14 - i, 8)) << i;
    }

    let mut f2 = 0_u16;
    for i in 0..8 {
        f2 |= u16::from(grid.get(size - 1 - i, 8)) << i;
    }
    for i in 8..15 {
        f2 |= u16::from(grid.get(8, size - 15 + i)) << i;
    }
    (f1, f2)
}

/// Interleaves data and Reed-Solomon EC codewords across all blocks per ISO/IEC 18004 Clause 7.6.
fn interleave_blocks(data: &[u8], version: u8, ecc: QrEcc) -> Vec<u8> {
    let field = Gf2m::qr_256();
    let idx = usize::from(version - 1);
    let ec_len = usize::from(EC_PER_BLOCK[ecc as usize][idx]);
    let blocks = usize::from(NUM_BLOCKS[ecc as usize][idx]);
    let total_data = data.len();
    let short_len = total_data / blocks;
    let num_long = total_data % blocks;
    let num_short = blocks - num_long;

    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(blocks);
    let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(blocks);
    let mut pos = 0;
    for b in 0..blocks {
        let len = if b < num_short {
            short_len
        } else {
            short_len + 1
        };
        let slice = &data[pos..pos + len];
        pos += len;
        data_blocks.push(slice);
        ec_blocks.push(gf256_encode(&field, slice, ec_len));
    }

    let mut out = Vec::with_capacity(total_data + blocks * ec_len);
    let max_data = short_len + usize::from(num_long > 0);
    for col in 0..max_data {
        for block in &data_blocks {
            if let Some(&byte) = block.get(col) {
                out.push(byte);
            }
        }
    }
    for col in 0..ec_len {
        for block in &ec_blocks {
            out.push(block[col]);
        }
    }
    out
}

/// Computes ISO/IEC 18004 Clause 7.8.3.1 mask evaluation penalty score.
fn penalty_score(grid: &BitMatrix) -> u32 {
    let n = grid.width;
    let mut score = 0_u32;

    // N1: 5+ consecutive same-color modules in rows and columns.
    for y in 0..n {
        let mut run_color = grid.get(0, y);
        let mut run_len = 1_u32;
        for x in 1..n {
            let c = grid.get(x, y);
            if c == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    score += run_len - 2;
                }
                run_color = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            score += run_len - 2;
        }
    }
    for x in 0..n {
        let mut run_color = grid.get(x, 0);
        let mut run_len = 1_u32;
        for y in 1..n {
            let c = grid.get(x, y);
            if c == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    score += run_len - 2;
                }
                run_color = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            score += run_len - 2;
        }
    }

    // N2: 2×2 same-color blocks.
    for y in 0..n.saturating_sub(1) {
        for x in 0..n.saturating_sub(1) {
            let c = grid.get(x, y);
            if c == grid.get(x + 1, y) && c == grid.get(x, y + 1) && c == grid.get(x + 1, y + 1) {
                score += 3;
            }
        }
    }

    // N3: finder-like 1:1:3:1:1:4 patterns (40 pts each).
    for y in 0..n {
        for x in 0..n.saturating_sub(10) {
            let mut pat = 0_u16;
            for k in 0..11 {
                pat = (pat << 1) | u16::from(grid.get(x + k, y));
            }
            if pat == 0b10111010000 || pat == 0b00001011101 {
                score += 40;
            }
        }
    }
    for x in 0..n {
        for y in 0..n.saturating_sub(10) {
            let mut pat = 0_u16;
            for k in 0..11 {
                pat = (pat << 1) | u16::from(grid.get(x, y + k));
            }
            if pat == 0b10111010000 || pat == 0b00001011101 {
                score += 40;
            }
        }
    }

    // N4: dark/light balance deviation from 50%.
    let dark = grid.bits.iter().filter(|&&b| b != 0).count() as i64;
    let total = (n as i64) * (n as i64);
    let dev = ((dark * 20 - total * 10).abs() + total - 1) / total;
    score += (dev.saturating_sub(1) as u32) * 10;
    score
}

/// Places interleaved codewords in the standard QR upward/downward zigzag columns.
fn place_codewords(base: &BitMatrix, is_func: &BitMatrix, codewords: &[u8], mask: u8) -> BitMatrix {
    let mut grid = base.clone();
    let size = grid.width;
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0_usize;
    let mut up = true;
    let mut right = (size as i32) - 1;
    while right >= 1 {
        if right == 6 {
            right -= 1;
        }
        for step in 0..size {
            let y = if up { size - 1 - step } else { step };
            for dx in 0..2_i32 {
                let x = (right - dx) as u32;
                if is_func.get(x, y) {
                    continue;
                }
                let raw_bit = if bit_idx < total_bits {
                    ((codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                } else {
                    false
                };
                bit_idx += 1;
                grid.set(x, y, raw_bit ^ mask_bit(mask, y, x));
            }
        }
        up = !up;
        right -= 2;
    }
    grid
}

/// Encodes `payload` into a QR Code (ISO/IEC 18004, Versions 1–40).
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let ecc = QrEcc::from_option(options.ecc);
    // Find smallest version 1..=40 that fits.
    let mut chosen = None;
    for version in 1..=40_u8 {
        let bits = encode_payload_bits(payload, version, options.eci);
        let cap_bits = data_codewords(version, ecc) * 8;
        if bits.len() <= cap_bits {
            chosen = Some((version, bits, cap_bits));
            break;
        }
    }
    let Some((version, mut bits, cap_bits)) = chosen else {
        return Err(BarcodeError::capacity(
            BarcodeFormat::QrCode,
            "payload exceeds QR Code Version 40 capacity",
        ));
    };

    // Terminator (up to 4 zero bits) and byte alignment.
    let term = (cap_bits - bits.len()).min(4);
    bits.resize(bits.len() + term, 0);
    while bits.len() % 8 != 0 {
        bits.push(0);
    }
    let mut data_bytes = Vec::with_capacity(cap_bits / 8);
    for chunk in bits.as_chunks::<8>().0 {
        let mut b = 0_u8;
        for &bit in chunk {
            b = (b << 1) | bit;
        }
        data_bytes.push(b);
    }
    let pad_bytes = [0xEC_u8, 0x11_u8];
    let mut pad_i = 0;
    while data_bytes.len() < cap_bits / 8 {
        data_bytes.push(pad_bytes[pad_i % 2]);
        pad_i += 1;
    }

    let codewords = interleave_blocks(&data_bytes, version, ecc);
    let (base, is_func) = build_function_grid(version);

    let mut best_score = u32::MAX;
    let mut best_grid = None;
    for mask in 0..8_u8 {
        let mut candidate = place_codewords(&base, &is_func, &codewords, mask);
        write_format_info(&mut candidate, ecc, mask);
        let score = penalty_score(&candidate);
        if score < best_score {
            best_score = score;
            best_grid = Some(candidate);
        }
    }
    let grid = best_grid.ok_or_else(|| {
        BarcodeError::InvalidOptions(String::from("failed to evaluate QR mask patterns"))
    })?;
    let hri = String::from_utf8_lossy(payload).into_owned();
    BarcodeSymbol::new(
        BarcodeFormat::QrCode,
        grid.width,
        grid.height,
        SymbolGeometry::SquareModules,
        grid.bits,
        hri,
        Some(ecc.to_ecc_level()),
        Some(format!("V{version}")),
        options,
    )
}

// ---------------------------------------------------------------------------
// QR Code Bitstream & Matrix Decoding
// ---------------------------------------------------------------------------

/// Decodes a QR Code data bitstream (Numeric, Alphanumeric, Byte, ECI, FNC1).
pub(crate) fn decode_qr_bitstream(data: &[u8], version: u8) -> Option<(Vec<u8>, Option<u32>)> {
    let total_bits = data.len() * 8;
    let mut pos = 0_usize;
    let read = |pos: &mut usize, count: usize| -> Option<u32> {
        if *pos + count > total_bits {
            return None;
        }
        let mut val = 0_u32;
        for _ in 0..count {
            let b = (data[*pos / 8] >> (7 - (*pos % 8))) & 1;
            val = (val << 1) | u32::from(b);
            *pos += 1;
        }
        Some(val)
    };

    let mut out = Vec::new();
    let mut eci = None;
    while pos + 4 <= total_bits {
        let mode = read(&mut pos, 4)?;
        match mode {
            0b0000 => break, // Terminator
            0b0001 => {
                // Numeric
                let count = read(&mut pos, char_count_bits(version, 1))? as usize;
                let mut rem = count;
                while rem >= 3 {
                    let v = read(&mut pos, 10)?;
                    if v >= 1000 {
                        return None;
                    }
                    out.push(b'0' + (v / 100) as u8);
                    out.push(b'0' + ((v / 10) % 10) as u8);
                    out.push(b'0' + (v % 10) as u8);
                    rem -= 3;
                }
                if rem == 2 {
                    let v = read(&mut pos, 7)?;
                    if v >= 100 {
                        return None;
                    }
                    out.push(b'0' + (v / 10) as u8);
                    out.push(b'0' + (v % 10) as u8);
                } else if rem == 1 {
                    let v = read(&mut pos, 4)?;
                    if v >= 10 {
                        return None;
                    }
                    out.push(b'0' + v as u8);
                }
            }
            0b0010 => {
                // Alphanumeric
                let count = read(&mut pos, char_count_bits(version, 2))? as usize;
                let mut rem = count;
                while rem >= 2 {
                    let v = read(&mut pos, 11)? as usize;
                    let c0 = *ALNUM_TABLE.get(v / 45)?;
                    let c1 = *ALNUM_TABLE.get(v % 45)?;
                    out.push(c0);
                    out.push(c1);
                    rem -= 2;
                }
                if rem == 1 {
                    let v = read(&mut pos, 6)? as usize;
                    out.push(*ALNUM_TABLE.get(v)?);
                }
            }
            0b0100 => {
                // Byte
                let count = read(&mut pos, char_count_bits(version, 4))? as usize;
                for _ in 0..count {
                    out.push(read(&mut pos, 8)? as u8);
                }
            }
            0b0111 => {
                // ECI
                let first = read(&mut pos, 8)?;
                let val = if (first & 0x80) == 0 {
                    first
                } else if (first & 0xC0) == 0x80 {
                    ((first & 0x3F) << 8) | read(&mut pos, 8)?
                } else if (first & 0xE0) == 0xC0 {
                    ((first & 0x1F) << 16) | read(&mut pos, 16)?
                } else {
                    return None;
                };
                eci = Some(val);
            }
            0b0101 | 0b1001 => {
                // FNC1 first / second position (metadata indicator).
                if mode == 0b1001 {
                    let _ = read(&mut pos, 8)?;
                }
            }
            _ => return None,
        }
    }
    Some((out, eci))
}

/// Decodes a sampled `N × N` QR Code module matrix (handling format info, unmasking,
/// de-interleaving, Reed-Solomon correction, and bitstream parsing).
pub(crate) fn decode_grid(
    grid: &BitMatrix,
    quad: Quad,
    orientation: SymbolOrientation,
) -> Option<DecodedBarcode> {
    let size = grid.width;
    if size != grid.height || size < 21 || (size - 17) % 4 != 0 {
        return None;
    }
    let version = ((size - 17) / 4) as u8;
    if !(1..=40).contains(&version) {
        return None;
    }

    // Verify version info for V7..=V40 if readable.
    if version >= 7 {
        let mut v1 = 0_u32;
        let mut v2 = 0_u32;
        for i in 0..18_u32 {
            let a = size - 11 + (i % 3);
            let b = i / 3;
            v1 |= u32::from(grid.get(a, b)) << i;
            v2 |= u32::from(grid.get(b, a)) << i;
        }
        let decoded_v = decode_version_info(v1).or_else(|| decode_version_info(v2));
        if let Some(dv) = decoded_v
            && dv != version
        {
            return None;
        }
    }

    let (f1, f2) = read_format_info(grid);
    let (ecc, mask) = decode_format_info(f1, f2)?;
    let (_, is_func) = build_function_grid(version);

    let total_cw = total_codewords(version);
    let mut raw_cw = vec![0_u8; total_cw];
    let mut bit_idx = 0_usize;
    let total_bits = total_cw * 8;
    let mut up = true;
    let mut right = (size as i32) - 1;
    while right >= 1 {
        if right == 6 {
            right -= 1;
        }
        for step in 0..size {
            let y = if up { size - 1 - step } else { step };
            for dx in 0..2_i32 {
                let x = (right - dx) as u32;
                if is_func.get(x, y) {
                    continue;
                }
                if bit_idx < total_bits {
                    let bit = grid.get(x, y) ^ mask_bit(mask, y, x);
                    if bit {
                        raw_cw[bit_idx / 8] |= 1 << (7 - (bit_idx % 8));
                    }
                    bit_idx += 1;
                }
            }
        }
        up = !up;
        right -= 2;
    }

    // De-interleave blocks and RS decode.
    let field = Gf2m::qr_256();
    let v_idx = usize::from(version - 1);
    let ec_len = usize::from(EC_PER_BLOCK[ecc as usize][v_idx]);
    let blocks = usize::from(NUM_BLOCKS[ecc as usize][v_idx]);
    let total_data = total_cw.checked_sub(ec_len * blocks)?;
    let short_len = total_data / blocks;
    let num_long = total_data % blocks;
    let num_short = blocks - num_long;

    let mut block_bufs: Vec<Vec<u8>> = (0..blocks)
        .map(|b| {
            let dlen = if b < num_short {
                short_len
            } else {
                short_len + 1
            };
            vec![0_u8; dlen + ec_len]
        })
        .collect();

    let mut pos = 0_usize;
    let max_data = short_len + usize::from(num_long > 0);
    for col in 0..max_data {
        for (b, buf) in block_bufs.iter_mut().enumerate() {
            let dlen = if b < num_short {
                short_len
            } else {
                short_len + 1
            };
            if let Some(slot) = buf[..dlen].get_mut(col) {
                *slot = *raw_cw.get(pos)?;
                pos += 1;
            }
        }
    }
    for col in 0..ec_len {
        for (b, buf) in block_bufs.iter_mut().enumerate() {
            let dlen = if b < num_short {
                short_len
            } else {
                short_len + 1
            };
            buf[dlen + col] = *raw_cw.get(pos)?;
            pos += 1;
        }
    }

    let mut data_stream = Vec::with_capacity(total_data);
    let mut errors_corrected = 0_usize;
    for (b, buf) in block_bufs.iter_mut().enumerate() {
        let fixed = gf256_decode(&field, buf, ec_len).ok()?;
        errors_corrected += fixed;
        let dlen = if b < num_short {
            short_len
        } else {
            short_len + 1
        };
        data_stream.extend_from_slice(&buf[..dlen]);
    }

    let (raw_bytes, eci) = decode_qr_bitstream(&data_stream, version)?;
    let text = String::from_utf8_lossy(&raw_bytes).into_owned();
    Some(DecodedBarcode {
        format: BarcodeFormat::QrCode,
        text,
        raw_bytes,
        quad,
        orientation,
        ecc_level: Some(ecc.to_ecc_level()),
        version: Some(format!("V{version}")),
        eci,
        addon: None,
        errors_corrected,
    })
}

// ---------------------------------------------------------------------------
// QR Code Finder Pattern Detector & Perspective Sampler
// ---------------------------------------------------------------------------

/// A detected 1:1:3:1:1 QR finder pattern center.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FinderCenter {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) module_size: f64,
    pub(crate) count: u32,
}

/// Checks whether 5 consecutive run lengths match the 1:1:3:1:1 QR finder ratio.
pub(crate) fn is_finder_ratio(counts: [u32; 5]) -> Option<f64> {
    let total: u32 = counts.iter().sum();
    if total < 7 {
        return None;
    }
    let unit = f64::from(total) / 7.0;
    let tol = unit * 0.52;
    let ok = (f64::from(counts[0]) - unit).abs() <= tol
        && (f64::from(counts[1]) - unit).abs() <= tol
        && (f64::from(counts[2]) - 3.0 * unit).abs() <= 3.0 * tol
        && (f64::from(counts[3]) - unit).abs() <= tol
        && (f64::from(counts[4]) - unit).abs() <= tol;
    ok.then_some(unit)
}

/// Scans `matrix` for all 7×7 1:1:3:1:1 finder patterns (shared by QR, Micro QR, and `rMQR`).
pub(crate) fn find_qr_finders(matrix: &BitMatrix) -> Vec<FinderCenter> {
    let w = matrix.width as i32;
    let h = matrix.height as i32;
    let step = ((h / 160).max(1)) as u32;
    let mut centers: Vec<FinderCenter> = Vec::new();

    let mut y = 0_u32;
    while y < matrix.height {
        let mut counts = [0_u32; 5];
        let mut state = 0_usize;
        for x in 0..matrix.width {
            let dark = matrix.get(x, y);
            if dark {
                if state % 2 == 1 {
                    state += 1;
                }
                counts[state] += 1;
            } else if state % 2 == 0 {
                if state == 4 {
                    if let Some(unit) = is_finder_ratio(counts) {
                        let cx = f64::from(x)
                            - f64::from(counts[4] + counts[3])
                            - f64::from(counts[2]) * 0.5;
                        if let Some((cy, v_unit)) = cross_check_vertical(
                            matrix,
                            cx.round() as i32,
                            y as i32,
                            counts[2],
                            unit,
                        ) && let Some((rx, h_unit)) = cross_check_horizontal(
                            matrix,
                            cx.round() as i32,
                            cy.round() as i32,
                            counts[2],
                            v_unit,
                        ) {
                            let est = (unit + v_unit + h_unit) / 3.0;
                            merge_finder(&mut centers, rx, cy, est);
                        }
                    }
                    counts[0] = counts[2];
                    counts[1] = counts[3];
                    counts[2] = counts[4];
                    counts[3] = 1;
                    counts[4] = 0;
                    state = 3;
                } else {
                    state += 1;
                    counts[state] += 1;
                }
            } else {
                counts[state] += 1;
            }
        }
        // Check end of row.
        if state == 4
            && let Some(unit) = is_finder_ratio(counts)
        {
            let cx = f64::from(w) - f64::from(counts[4] + counts[3]) - f64::from(counts[2]) * 0.5;
            if let Some((cy, v_unit)) =
                cross_check_vertical(matrix, cx.round() as i32, y as i32, counts[2], unit)
            {
                let est = (unit + v_unit) * 0.5;
                merge_finder(&mut centers, cx, cy, est);
            }
        }
        y = y.saturating_add(step);
    }
    centers.sort_by_key(|center| Reverse(center.count));
    centers
}

fn cross_check_vertical(
    matrix: &BitMatrix,
    x: i32,
    start_y: i32,
    max_center: u32,
    unit: f64,
) -> Option<(f64, f64)> {
    let h = matrix.height as i32;
    let mut counts = [0_u32; 5];
    let mut y = start_y;
    while y >= 0 && matrix.get_i32(x, y) {
        counts[2] += 1;
        y -= 1;
    }
    if y < 0 {
        return None;
    }
    while y >= 0 && !matrix.get_i32(x, y) && counts[1] <= max_center {
        counts[1] += 1;
        y -= 1;
    }
    if y < 0 || counts[1] > max_center {
        return None;
    }
    while y >= 0 && matrix.get_i32(x, y) && counts[0] <= max_center {
        counts[0] += 1;
        y -= 1;
    }
    if counts[0] > max_center {
        return None;
    }
    y = start_y + 1;
    while y < h && matrix.get_i32(x, y) {
        counts[2] += 1;
        y += 1;
    }
    if y >= h {
        return None;
    }
    while y < h && !matrix.get_i32(x, y) && counts[3] < max_center {
        counts[3] += 1;
        y += 1;
    }
    if y >= h || counts[3] >= max_center {
        return None;
    }
    while y < h && matrix.get_i32(x, y) && counts[4] < max_center {
        counts[4] += 1;
        y += 1;
    }
    if counts[4] >= max_center {
        return None;
    }
    let v_unit = is_finder_ratio(counts)?;
    if (v_unit - unit).abs() > unit * 0.5 {
        return None;
    }
    let cy = f64::from(y) - f64::from(counts[4] + counts[3]) - f64::from(counts[2]) * 0.5;
    Some((cy, v_unit))
}

fn cross_check_horizontal(
    matrix: &BitMatrix,
    start_x: i32,
    y: i32,
    max_center: u32,
    unit: f64,
) -> Option<(f64, f64)> {
    let w = matrix.width as i32;
    let mut counts = [0_u32; 5];
    let mut x = start_x;
    while x >= 0 && matrix.get_i32(x, y) {
        counts[2] += 1;
        x -= 1;
    }
    if x < 0 {
        return None;
    }
    while x >= 0 && !matrix.get_i32(x, y) && counts[1] <= max_center {
        counts[1] += 1;
        x -= 1;
    }
    if x < 0 || counts[1] > max_center {
        return None;
    }
    while x >= 0 && matrix.get_i32(x, y) && counts[0] <= max_center {
        counts[0] += 1;
        x -= 1;
    }
    if counts[0] > max_center {
        return None;
    }
    x = start_x + 1;
    while x < w && matrix.get_i32(x, y) {
        counts[2] += 1;
        x += 1;
    }
    if x >= w {
        return None;
    }
    while x < w && !matrix.get_i32(x, y) && counts[3] < max_center {
        counts[3] += 1;
        x += 1;
    }
    if x >= w || counts[3] >= max_center {
        return None;
    }
    while x < w && matrix.get_i32(x, y) && counts[4] < max_center {
        counts[4] += 1;
        x += 1;
    }
    if counts[4] >= max_center {
        return None;
    }
    let h_unit = is_finder_ratio(counts)?;
    if (h_unit - unit).abs() > unit * 0.5 {
        return None;
    }
    let cx = f64::from(x) - f64::from(counts[4] + counts[3]) - f64::from(counts[2]) * 0.5;
    Some((cx, h_unit))
}

fn merge_finder(centers: &mut Vec<FinderCenter>, x: f64, y: f64, module_size: f64) {
    for c in centers.iter_mut() {
        let tol = module_size.max(c.module_size) * 2.5;
        if (c.x - x).abs() <= tol && (c.y - y).abs() <= tol {
            let n = f64::from(c.count);
            c.x = (c.x * n + x) / (n + 1.0);
            c.y = (c.y * n + y) / (n + 1.0);
            c.module_size = (c.module_size * n + module_size) / (n + 1.0);
            c.count += 1;
            return;
        }
    }
    if centers.len() < 64 {
        centers.push(FinderCenter {
            x,
            y,
            module_size,
            count: 1,
        });
    }
}

/// Locates the bottom-right alignment pattern near `(est_x, est_y)` for perspective correction.
fn find_alignment_near(
    matrix: &BitMatrix,
    est_x: f64,
    est_y: f64,
    module_size: f64,
) -> Option<(f64, f64)> {
    let radius = (module_size * 6.0).ceil() as i32;
    let cx = est_x.round() as i32;
    let cy = est_y.round() as i32;
    // Look for a 1:1:1 dark-light-dark horizontal + vertical cross (the 5×5 alignment pattern).
    let mut best: Option<(f64, f64, f64)> = None;
    for y in (cy - radius).max(2)..=(cy + radius).min(matrix.height as i32 - 3) {
        let mut counts = [0_u32; 3];
        let mut state = 0_usize;
        for x in (cx - radius).max(0)..=(cx + radius).min(matrix.width as i32 - 1) {
            let dark = matrix.get_i32(x, y);
            if dark {
                if state == 1 {
                    state = 2;
                }
                counts[state] += 1;
            } else if state == 0 {
                if counts[0] > 0 {
                    state = 1;
                    counts[1] = 1;
                }
            } else if state == 1 {
                counts[1] += 1;
            } else {
                // Evaluate 1:1:1 center dark dot surrounded by light ring and outer dark ring?
                // Wait: 5x5 alignment pattern along center row is 1 dark, 1 light, 1 dark, 1 light, 1 dark!
                let tot = counts[0] + counts[1] + counts[2];
                let u = f64::from(tot) / 3.0;
                if (u - module_size).abs() <= module_size * 0.55
                    && (f64::from(counts[0]) - u).abs() <= u * 0.6
                    && (f64::from(counts[1]) - u).abs() <= u * 0.6
                    && (f64::from(counts[2]) - u).abs() <= u * 0.6
                {
                    let ax = f64::from(x) - f64::from(counts[2]) * 0.5;
                    let ay = f64::from(y) + 0.5;
                    let dist = (ax - est_x).hypot(ay - est_y);
                    if best.is_none_or(|b| dist < b.2) && matrix.get_i32(ax.round() as i32, y) {
                        best = Some((ax, ay, dist));
                    }
                }
                counts[0] = counts[2];
                counts[1] = 1;
                counts[2] = 0;
                state = 1;
            }
        }
    }
    best.map(|(x, y, _)| (x, y))
}

/// Detects and decodes all QR Code symbols in `matrix`.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    let centers = find_qr_finders(matrix);
    if centers.len() < 3 {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    let max_c = centers.len().min(18);
    'triples: for i in 0..max_c {
        for j in (i + 1)..max_c {
            for k in (j + 1)..max_c {
                options.cancel.check()?;
                let triple = [centers[i], centers[j], centers[k]];
                if let Some(decoded) = try_decode_triple(matrix, triple) {
                    results.push(decoded);
                    if results.len() >= options.max_results {
                        break 'triples;
                    }
                }
            }
        }
    }
    Ok(results)
}

fn try_decode_triple(matrix: &BitMatrix, pts: [FinderCenter; 3]) -> Option<DecodedBarcode> {
    // Module sizes must be roughly compatible.
    let min_u = pts[0]
        .module_size
        .min(pts[1].module_size)
        .min(pts[2].module_size);
    let max_u = pts[0]
        .module_size
        .max(pts[1].module_size)
        .max(pts[2].module_size);
    if min_u < 0.8 || max_u > min_u * 2.4 {
        return None;
    }

    // Identify the top-left corner as the vertex opposite the longest side (hypotenuse).
    let d01 = (pts[0].x - pts[1].x).hypot(pts[0].y - pts[1].y);
    let d12 = (pts[1].x - pts[2].x).hypot(pts[1].y - pts[2].y);
    let d02 = (pts[0].x - pts[2].x).hypot(pts[0].y - pts[2].y);
    let (tl, a, b) = if d12 >= d01 && d12 >= d02 {
        (pts[0], pts[1], pts[2])
    } else if d02 >= d01 && d02 >= d12 {
        (pts[1], pts[0], pts[2])
    } else {
        (pts[2], pts[0], pts[1])
    };

    // Order TR and BL using 2D cross product in screen coords (y down):
    // cross(TL->TR, TL->BL) > 0 means TR is clockwise-first (right), BL is below.
    let cross = (a.x - tl.x) * (b.y - tl.y) - (a.y - tl.y) * (b.x - tl.x);
    let (tr, bl) = if cross > 0.0 { (a, b) } else { (b, a) };

    let dist_top = (tr.x - tl.x).hypot(tr.y - tl.y);
    let dist_left = (bl.x - tl.x).hypot(bl.y - tl.y);
    if dist_top < min_u * 10.0 || dist_left < min_u * 10.0 {
        return None;
    }
    let ratio = dist_top.max(dist_left) / dist_top.min(dist_left);
    if ratio > 1.8 {
        return None;
    }

    let unit = (tl.module_size + tr.module_size + bl.module_size) / 3.0;
    let est_dim = ((dist_top + dist_left) * 0.5 / unit).round() as i32 + 7;
    // Try closest valid QR dimension `17 + 4*v` and adjacent +/-4 versions in case of perspective stretch.
    let base_v = ((est_dim - 17 + 2) / 4).clamp(1, 40);
    let mut candidate_versions = vec![base_v];
    if base_v > 1 {
        candidate_versions.push(base_v - 1);
    }
    if base_v < 40 {
        candidate_versions.push(base_v + 1);
    }

    let angle_deg = (tr.y - tl.y)
        .atan2(tr.x - tl.x)
        .to_degrees()
        .rem_euclid(360.0);
    let orientation = match (angle_deg / 90.0).round() as i32 % 4 {
        0 => SymbolOrientation::Deg0,
        1 => SymbolOrientation::Deg90,
        2 => SymbolOrientation::Deg180,
        _ => SymbolOrientation::Deg270,
    };

    for v in candidate_versions {
        let dim = (17 + 4 * v) as u32;
        let dim_f = f64::from(dim);
        // Compute 4th reference point: alignment center for V >= 2, or parallelogram BR for V == 1.
        let br_est_x = tr.x + bl.x - tl.x;
        let br_est_y = tr.y + bl.y - tl.y;

        let (src_pts, dst_pts) = if v >= 2 {
            let align_coord = dim_f - 6.5;
            let frac = (dim_f - 10.0) / (dim_f - 7.0);
            let ax_est = tl.x + (br_est_x - tl.x) * frac;
            let ay_est = tl.y + (br_est_y - tl.y) * frac;
            if let Some((ax, ay)) = find_alignment_near(matrix, ax_est, ay_est, unit) {
                (
                    [
                        (3.5, 3.5),
                        (dim_f - 3.5, 3.5),
                        (align_coord, align_coord),
                        (3.5, dim_f - 3.5),
                    ],
                    [(tl.x, tl.y), (tr.x, tr.y), (ax, ay), (bl.x, bl.y)],
                )
            } else {
                (
                    [
                        (3.5, 3.5),
                        (dim_f - 3.5, 3.5),
                        (dim_f - 3.5, dim_f - 3.5),
                        (3.5, dim_f - 3.5),
                    ],
                    [
                        (tl.x, tl.y),
                        (tr.x, tr.y),
                        (br_est_x, br_est_y),
                        (bl.x, bl.y),
                    ],
                )
            }
        } else {
            (
                [
                    (3.5, 3.5),
                    (dim_f - 3.5, 3.5),
                    (dim_f - 3.5, dim_f - 3.5),
                    (3.5, dim_f - 3.5),
                ],
                [
                    (tl.x, tl.y),
                    (tr.x, tr.y),
                    (br_est_x, br_est_y),
                    (bl.x, bl.y),
                ],
            )
        };

        let Some(h) = PerspectiveTransform::quad_to_quad(src_pts, dst_pts) else {
            continue;
        };
        let Some(sampled) = matrix.sample_grid(dim, dim, &h) else {
            continue;
        };
        let quad = quad_from_homography(&h, dim_f, dim_f)?;
        if let Some(decoded) = decode_grid(&sampled, quad, orientation) {
            return Some(decoded);
        }
    }
    None
}

/// Projects the four corners `(0,0)`, `(w,0)`, `(0,h)`, `(w,h)` through `h` into a [`Quad`].
pub(crate) fn quad_from_homography(h: &PerspectiveTransform, w: f64, h_dim: f64) -> Option<Quad> {
    let (ulx, uly) = h.transform(0.0, 0.0)?;
    let (urx, ury) = h.transform(w, 0.0)?;
    let (llx, lly) = h.transform(0.0, h_dim)?;
    let (lrx, lry) = h.transform(w, h_dim)?;
    Some(Quad {
        ul: Point::new(ulx as f32, uly as f32),
        ur: Point::new(urx as f32, ury as f32),
        ll: Point::new(llx as f32, lly as f32),
        lr: Point::new(lrx as f32, lry as f32),
    })
}
