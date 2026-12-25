//! Micro QR Code (ISO/IEC 18004, Versions M1–M4) encoder and decoder.

use rupdf_core::Quad;

use crate::gf::Gf2m;
use crate::image::{
    BitMatrix, PerspectiveTransform, orientation_from_top_edge, trace_isolated_ring_quad,
};
use crate::rs::{gf256_decode, gf256_encode};
use crate::twod::qr::{ALNUM_TABLE, find_qr_finders, push_bits, quad_from_homography};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EccLevel,
    EncodeOptions, RotationMode, SymbolGeometry, SymbolOrientation,
};

/// Micro QR format information XOR mask (`100010001000101`).
const MICRO_FORMAT_MASK: u16 = 0x4445;

/// Descriptor for each of the 8 valid `(version, ecc)` Micro QR symbol numbers `0..=7`.
#[derive(Debug, Clone, Copy)]
struct MicroSpec {
    symbol_number: u8,
    version: u8, // 1..=4
    size: u32,   // 11, 13, 15, 17
    ecc: EccLevel,
    data_bits: usize,
    data_codewords: usize,
    ec_codewords: usize,
    has_half_cw: bool, // M1 and M3 end their data region with a 4-bit codeword
}

const SPECS: [MicroSpec; 8] = [
    MicroSpec {
        symbol_number: 0,
        version: 1,
        size: 11,
        ecc: EccLevel::Low, // M1: error detection only (2 EC codewords)
        data_bits: 20,
        data_codewords: 3,
        ec_codewords: 2,
        has_half_cw: true,
    },
    MicroSpec {
        symbol_number: 1,
        version: 2,
        size: 13,
        ecc: EccLevel::Low,
        data_bits: 40,
        data_codewords: 5,
        ec_codewords: 5,
        has_half_cw: false,
    },
    MicroSpec {
        symbol_number: 2,
        version: 2,
        size: 13,
        ecc: EccLevel::Medium,
        data_bits: 32,
        data_codewords: 4,
        ec_codewords: 6,
        has_half_cw: false,
    },
    MicroSpec {
        symbol_number: 3,
        version: 3,
        size: 15,
        ecc: EccLevel::Low,
        data_bits: 84,
        data_codewords: 11,
        ec_codewords: 6,
        has_half_cw: true,
    },
    MicroSpec {
        symbol_number: 4,
        version: 3,
        size: 15,
        ecc: EccLevel::Medium,
        data_bits: 68,
        data_codewords: 9,
        ec_codewords: 8,
        has_half_cw: true,
    },
    MicroSpec {
        symbol_number: 5,
        version: 4,
        size: 17,
        ecc: EccLevel::Low,
        data_bits: 128,
        data_codewords: 16,
        ec_codewords: 8,
        has_half_cw: false,
    },
    MicroSpec {
        symbol_number: 6,
        version: 4,
        size: 17,
        ecc: EccLevel::Medium,
        data_bits: 112,
        data_codewords: 14,
        ec_codewords: 10,
        has_half_cw: false,
    },
    MicroSpec {
        symbol_number: 7,
        version: 4,
        size: 17,
        ecc: EccLevel::Quartile,
        data_bits: 80,
        data_codewords: 10,
        ec_codewords: 14,
        has_half_cw: false,
    },
];

/// ISO/IEC 18004 Table 10 Micro QR mask patterns (`0..=3`).
fn micro_mask(mask: u8, r: u32, c: u32) -> bool {
    match mask & 3 {
        0 => r % 2 == 0,
        1 => ((r / 2) + (c / 3)) % 2 == 0,
        2 => (((r * c) % 2) + ((r * c) % 3)) % 2 == 0,
        _ => (((r + c) % 2) + ((r * c) % 3)) % 2 == 0,
    }
}

fn encode_micro_format(symbol_number: u8, mask: u8) -> u16 {
    let data = (u16::from(symbol_number & 7) << 2) | u16::from(mask & 3);
    let mut rem = data << 10;
    for bit in (10..=14).rev() {
        if ((rem >> bit) & 1) != 0 {
            rem ^= 0x537 << (bit - 10);
        }
    }
    ((data << 10) | rem) ^ MICRO_FORMAT_MASK
}

fn decode_micro_format(raw: u16) -> Option<(MicroSpec, u8)> {
    let mut best_dist = 4_u32;
    let mut best = None;
    for spec in SPECS {
        for mask in 0..4_u8 {
            let code = encode_micro_format(spec.symbol_number, mask);
            let d = (code ^ raw).count_ones();
            if d < best_dist {
                best_dist = d;
                best = Some((spec, mask));
            }
        }
    }
    best
}

fn mode_bits_len(version: u8) -> usize {
    usize::from(version - 1)
}

fn count_bits_len(version: u8, mode: u8) -> Option<usize> {
    match (version, mode) {
        (1, 0) => Some(3),
        (2, 0) => Some(4),
        (2, 1) => Some(3),
        (3, 0) => Some(5),
        (3, 1) => Some(4),
        (3, 2) => Some(4),
        (3, 3) => Some(3),
        (4, 0) => Some(6),
        (4, 1) => Some(5),
        (4, 2) => Some(5),
        (4, 3) => Some(4),
        _ => None,
    }
}

fn encode_micro_bits(payload: &[u8], version: u8, eci: Option<u32>) -> Option<Vec<u8>> {
    let is_num = !payload.is_empty() && payload.iter().all(u8::is_ascii_digit);
    let is_alnum =
        !payload.is_empty() && !is_num && payload.iter().all(|b| ALNUM_TABLE.contains(b));
    let kanji_codes = if !is_num
        && !is_alnum
        && version >= 3
        && (eci == Some(20) || std::str::from_utf8(payload).is_err())
    {
        crate::eci::try_encode_kanji_stream(payload)
    } else {
        None
    };

    let (mode, item_count): (u8, usize) = if is_num {
        (0, payload.len())
    } else if is_alnum {
        (1, payload.len())
    } else if let Some(ref codes) = kanji_codes {
        (3, codes.len())
    } else {
        (2, payload.len())
    };
    let cbits = count_bits_len(version, mode)?;
    if item_count >= (1_usize << cbits) {
        return None;
    }

    let mut bits = Vec::new();
    let mbits = mode_bits_len(version);
    if mbits > 0 {
        push_bits(&mut bits, u32::from(mode), mbits);
    }
    push_bits(&mut bits, item_count as u32, cbits);

    match mode {
        0 => {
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
        }
        1 => {
            for chunk in payload.chunks(2) {
                let v0 = ALNUM_TABLE.iter().position(|&c| c == chunk[0]).unwrap_or(0) as u32;
                if chunk.len() == 2 {
                    let v1 = ALNUM_TABLE.iter().position(|&c| c == chunk[1]).unwrap_or(0) as u32;
                    push_bits(&mut bits, v0 * 45 + v1, 11);
                } else {
                    push_bits(&mut bits, v0, 6);
                }
            }
        }
        3 => {
            if let Some(codes) = kanji_codes {
                for code in codes {
                    push_bits(&mut bits, u32::from(code), 13);
                }
            }
        }
        _ => {
            for &b in payload {
                push_bits(&mut bits, u32::from(b), 8);
            }
        }
    }
    Some(bits)
}

fn build_micro_function_grid(size: u32) -> (BitMatrix, BitMatrix) {
    let mut grid = BitMatrix::new(size, size);
    let mut is_func = BitMatrix::new(size, size);

    // Single 7×7 finder + 1-module separator at top-left (0..8 × 0..8).
    for y in 0..8_u32 {
        for x in 0..8_u32 {
            let dark = x < 7
                && y < 7
                && (x == 0
                    || x == 6
                    || y == 0
                    || y == 6
                    || ((2..=4).contains(&x) && (2..=4).contains(&y)));
            grid.set(x, y, dark);
            is_func.set(x, y, true);
        }
    }
    // Timing patterns along row 0 and col 0 from 8..size.
    for i in 8..size {
        let dark = i % 2 == 0;
        grid.set(i, 0, dark);
        is_func.set(i, 0, true);
        grid.set(0, i, dark);
        is_func.set(0, i, true);
    }
    // Format information modules: (8, 1..=8) and (1..=7, 8).
    for i in 1..=8_u32 {
        is_func.set(8, i, true);
        is_func.set(i, 8, true);
    }
    (grid, is_func)
}

fn write_micro_format(grid: &mut BitMatrix, symbol_number: u8, mask: u8) {
    let bits = encode_micro_format(symbol_number, mask);
    let bit = |i: u32| ((bits >> i) & 1) != 0;
    // ISO/IEC 18004 Figure 25: bit 14 at (1, 8) .. bit 7 at (8, 8) .. bit 0 at (8, 1).
    for i in 0..8_u32 {
        grid.set(i + 1, 8, bit(14 - i));
    }
    for i in 0..7_u32 {
        grid.set(8, 7 - i, bit(6 - i));
    }
}

fn read_micro_format(grid: &BitMatrix) -> u16 {
    let mut raw = 0_u16;
    for i in 0..8_u32 {
        raw |= u16::from(grid.get(i + 1, 8)) << (14 - i);
    }
    for i in 0..7_u32 {
        raw |= u16::from(grid.get(8, 7 - i)) << (6 - i);
    }
    raw
}

/// Evaluates ISO/IEC 18004 Clause 7.8.3.2 Micro QR border-darkness score (higher is better).
fn micro_mask_score(grid: &BitMatrix) -> u32 {
    let n = grid.width;
    let sum1: u32 = (1..n).filter(|&y| grid.get(n - 1, y)).count() as u32;
    let sum2: u32 = (1..n).filter(|&x| grid.get(x, n - 1)).count() as u32;
    if sum1 <= sum2 {
        sum1 * 16 + sum2
    } else {
        sum2 * 16 + sum1
    }
}

/// Places raw bit stream into the Micro QR zigzag columns (excluding row 0 and col 0).
fn place_micro_bits(base: &BitMatrix, is_func: &BitMatrix, bits: &[u8], mask: u8) -> BitMatrix {
    let mut grid = base.clone();
    let size = grid.width;
    let mut idx = 0_usize;
    let mut up = true;
    let mut right = (size as i32) - 1;
    while right >= 1 {
        for step in 0..size {
            let y = if up { size - 1 - step } else { step };
            for dx in 0..2_i32 {
                let x = (right - dx) as u32;
                if is_func.get(x, y) {
                    continue;
                }
                let bit = bits.get(idx).copied().unwrap_or(0) != 0;
                idx += 1;
                grid.set(x, y, bit ^ micro_mask(mask, y, x));
            }
        }
        up = !up;
        right -= 2;
    }
    grid
}

/// Encodes `payload` as a Micro QR Code (M1–M4).
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let want_ecc = match options.ecc {
        EccLevel::Low => Some(EccLevel::Low),
        EccLevel::Medium => Some(EccLevel::Medium),
        EccLevel::Quartile | EccLevel::High => Some(EccLevel::Quartile),
        EccLevel::Auto | EccLevel::Level(_) => None,
    };

    let mut chosen = None;
    for spec in SPECS {
        if let Some(we) = want_ecc
            && spec.ecc != we
        {
            continue;
        }
        if let Some(bits) = encode_micro_bits(payload, spec.version, options.eci)
            && bits.len() <= spec.data_bits
        {
            chosen = Some((spec, bits));
            break;
        }
    }
    // Fallback ignoring ECC filter if requested ECC doesn't exist for smaller/fitting version.
    if chosen.is_none() && want_ecc.is_some() {
        for spec in SPECS {
            if let Some(bits) = encode_micro_bits(payload, spec.version, options.eci)
                && bits.len() <= spec.data_bits
            {
                chosen = Some((spec, bits));
                break;
            }
        }
    }

    let Some((spec, mut bits)) = chosen else {
        return Err(BarcodeError::capacity(
            BarcodeFormat::MicroQrCode,
            "payload exceeds Micro QR M4 capacity",
        ));
    };

    // Terminator bits (3, 5, 7, or 9 zero bits for M1..M4).
    let term_max = usize::from(spec.version) * 2 + 1;
    let term = (spec.data_bits - bits.len()).min(term_max);
    bits.resize(bits.len() + term, 0);

    // Pad remaining data bits into full 8-bit codewords (plus final 4-bit codeword for M1/M3).
    let full_bytes = if spec.has_half_cw {
        spec.data_codewords - 1
    } else {
        spec.data_codewords
    };
    while bits.len() < full_bytes * 8 && bits.len() % 8 != 0 {
        bits.push(0);
    }
    let mut data_cw = Vec::with_capacity(spec.data_codewords);
    let mut p = 0;
    while p + 8 <= bits.len() && data_cw.len() < full_bytes {
        let mut b = 0_u8;
        for i in 0..8 {
            b = (b << 1) | bits[p + i];
        }
        data_cw.push(b);
        p += 8;
    }
    let pad = [0xEC_u8, 0x11_u8];
    let mut pi = 0;
    while data_cw.len() < full_bytes {
        data_cw.push(pad[pi % 2]);
        pi += 1;
    }
    if spec.has_half_cw {
        // ISO/IEC 18004 Clause 7.5.2: M1 and M3 final 4-bit data codeword has 4 zero bits
        // appended in the lower nibble (`half << 4`) for GF(256) Reed-Solomon calculation.
        let mut half = 0_u8;
        for i in 0..4 {
            let b = bits.get(p + i).copied().unwrap_or(0);
            half = (half << 1) | b;
        }
        data_cw.push(half << 4);
    }

    let field = Gf2m::qr_256();
    let ec_cw = gf256_encode(&field, &data_cw, spec.ec_codewords);

    // Flatten into exact symbol bit stream (last data codeword is upper 4 bits for M1/M3).
    let mut sym_bits = Vec::with_capacity(spec.data_bits + spec.ec_codewords * 8);
    for (idx, &cw) in data_cw.iter().enumerate() {
        if spec.has_half_cw && idx == data_cw.len() - 1 {
            push_bits(&mut sym_bits, u32::from(cw >> 4), 4);
        } else {
            push_bits(&mut sym_bits, u32::from(cw), 8);
        }
    }
    for &cw in &ec_cw {
        push_bits(&mut sym_bits, u32::from(cw), 8);
    }

    let (base, is_func) = build_micro_function_grid(spec.size);
    let mut best_score = 0_u32;
    let mut best_grid = None;
    for mask in 0..4_u8 {
        let mut candidate = place_micro_bits(&base, &is_func, &sym_bits, mask);
        write_micro_format(&mut candidate, spec.symbol_number, mask);
        let score = micro_mask_score(&candidate);
        if best_grid.is_none() || score > best_score {
            best_score = score;
            best_grid = Some(candidate);
        }
    }
    let grid = best_grid.ok_or_else(|| {
        BarcodeError::InvalidOptions(String::from("failed to generate Micro QR grid"))
    })?;
    let hri = String::from_utf8_lossy(payload).into_owned();
    BarcodeSymbol::new(
        BarcodeFormat::MicroQrCode,
        grid.width,
        grid.height,
        SymbolGeometry::SquareModules,
        grid.bits,
        hri,
        Some(spec.ecc),
        Some(format!("M{}", spec.version)),
        options,
    )
}

fn decode_micro_bitstream(bits: &[u8], version: u8) -> Option<(Vec<u8>, String)> {
    let mut pos = 0_usize;
    let read = |pos: &mut usize, count: usize| -> Option<u32> {
        if *pos + count > bits.len() {
            return None;
        }
        let mut val = 0_u32;
        for _ in 0..count {
            val = (val << 1) | u32::from(bits[*pos]);
            *pos += 1;
        }
        Some(val)
    };
    let mbits = mode_bits_len(version);
    let term_len = usize::from(version) * 2 + 1;
    let mut raw_out = Vec::new();
    let mut byte_seg = Vec::new();
    let mut text_out = String::new();
    let flush_bytes = |seg: &mut Vec<u8>, raw: &mut Vec<u8>, txt: &mut String| {
        if !seg.is_empty() {
            txt.push_str(&crate::eci::decode_bytes(seg, None));
            raw.extend_from_slice(seg);
            seg.clear();
        }
    };

    while pos < bits.len() {
        let remaining = bits.len() - pos;
        if remaining >= term_len {
            if bits[pos..pos + term_len].iter().all(|&b| b == 0) {
                break;
            }
        } else if bits[pos..].iter().all(|&b| b == 0) || remaining < mbits + 3 {
            break;
        }
        let mode = if mbits == 0 {
            0_u8
        } else {
            read(&mut pos, mbits)? as u8
        };
        let cbits = count_bits_len(version, mode)?;
        let count = read(&mut pos, cbits)? as usize;
        if count == 0 {
            break;
        }
        match mode {
            0 => {
                let mut rem = count;
                while rem >= 3 {
                    let v = read(&mut pos, 10)?;
                    if v >= 1000 {
                        return None;
                    }
                    byte_seg.push(b'0' + (v / 100) as u8);
                    byte_seg.push(b'0' + ((v / 10) % 10) as u8);
                    byte_seg.push(b'0' + (v % 10) as u8);
                    rem -= 3;
                }
                if rem == 2 {
                    let v = read(&mut pos, 7)?;
                    if v >= 100 {
                        return None;
                    }
                    byte_seg.push(b'0' + (v / 10) as u8);
                    byte_seg.push(b'0' + (v % 10) as u8);
                } else if rem == 1 {
                    let v = read(&mut pos, 4)?;
                    if v >= 10 {
                        return None;
                    }
                    byte_seg.push(b'0' + v as u8);
                }
            }
            1 => {
                let mut rem = count;
                while rem >= 2 {
                    let v = read(&mut pos, 11)? as usize;
                    byte_seg.push(*ALNUM_TABLE.get(v / 45)?);
                    byte_seg.push(*ALNUM_TABLE.get(v % 45)?);
                    rem -= 2;
                }
                if rem == 1 {
                    let v = read(&mut pos, 6)? as usize;
                    byte_seg.push(*ALNUM_TABLE.get(v)?);
                }
            }
            2 => {
                for _ in 0..count {
                    byte_seg.push(read(&mut pos, 8)? as u8);
                }
            }
            3 => {
                // Micro QR Kanji mode (M3 mode 11, M4 mode 011): 13-bit Shift-JIS characters.
                flush_bytes(&mut byte_seg, &mut raw_out, &mut text_out);
                let mut sjis_bytes = Vec::with_capacity(count * 2);
                for _ in 0..count {
                    let code13 = read(&mut pos, 13)? as u16;
                    let pair = crate::eci::decode_kanji_13bit(code13)?;
                    sjis_bytes.extend_from_slice(&pair);
                }
                text_out.push_str(&crate::eci::decode_shift_jis(&sjis_bytes));
                raw_out.extend_from_slice(&sjis_bytes);
            }
            _ => return None,
        }
    }
    flush_bytes(&mut byte_seg, &mut raw_out, &mut text_out);
    if raw_out.is_empty() {
        None
    } else {
        Some((raw_out, text_out))
    }
}

/// Decodes a sampled Micro QR grid of size 11, 13, 15, or 17.
fn decode_micro_grid(
    grid: &BitMatrix,
    quad: Quad,
    orientation: SymbolOrientation,
) -> Option<DecodedBarcode> {
    let raw_fmt = read_micro_format(grid);
    let (spec, mask) = decode_micro_format(raw_fmt)?;
    if grid.width != spec.size || grid.height != spec.size {
        return None;
    }
    // Verify timing tracks along row 0 and col 0.
    for i in 8..spec.size {
        let expected = i % 2 == 0;
        if grid.get(i, 0) != expected || grid.get(0, i) != expected {
            return None;
        }
    }

    let (_, is_func) = build_micro_function_grid(spec.size);
    let total_bits = spec.data_bits + spec.ec_codewords * 8;
    let mut sym_bits = Vec::with_capacity(total_bits);
    let mut up = true;
    let mut right = (spec.size as i32) - 1;
    while right >= 1 {
        for step in 0..spec.size {
            let y = if up { spec.size - 1 - step } else { step };
            for dx in 0..2_i32 {
                let x = (right - dx) as u32;
                if is_func.get(x, y) {
                    continue;
                }
                if sym_bits.len() < total_bits {
                    let b = grid.get(x, y) ^ micro_mask(mask, y, x);
                    sym_bits.push(u8::from(b));
                }
            }
        }
        up = !up;
        right -= 2;
    }

    let mut codewords = Vec::with_capacity(spec.data_codewords + spec.ec_codewords);
    let mut p = 0;
    let full_bytes = if spec.has_half_cw {
        spec.data_codewords - 1
    } else {
        spec.data_codewords
    };
    for _ in 0..full_bytes {
        let mut b = 0_u8;
        for i in 0..8 {
            b = (b << 1) | sym_bits[p + i];
        }
        codewords.push(b);
        p += 8;
    }
    if spec.has_half_cw {
        let mut h = 0_u8;
        for i in 0..4 {
            h = (h << 1) | sym_bits[p + i];
        }
        codewords.push(h << 4);
        p += 4;
    }
    for _ in 0..spec.ec_codewords {
        let mut b = 0_u8;
        for i in 0..8 {
            b = (b << 1) | sym_bits[p + i];
        }
        codewords.push(b);
        p += 8;
    }

    let field = Gf2m::qr_256();
    let errors_corrected = gf256_decode(&field, &mut codewords, spec.ec_codewords).ok()?;
    // ISO/IEC 18004 Table 7: M1 has 2 error-detection codewords and 0 error-correction capacity.
    if spec.version == 1 && errors_corrected > 0 {
        return None;
    }
    if spec.has_half_cw && (codewords[spec.data_codewords - 1] & 0x0F) != 0 {
        return None;
    }
    // Reconstruct corrected data bits.
    let mut data_bits = Vec::with_capacity(spec.data_bits);
    for (idx, &cw) in codewords[..spec.data_codewords].iter().enumerate() {
        if spec.has_half_cw && idx == spec.data_codewords - 1 {
            push_bits(&mut data_bits, u32::from(cw >> 4), 4);
        } else {
            push_bits(&mut data_bits, u32::from(cw), 8);
        }
    }
    let (raw_bytes, text) = decode_micro_bitstream(&data_bits, spec.version)?;
    Some(DecodedBarcode {
        format: BarcodeFormat::MicroQrCode,
        text,
        raw_bytes,
        quad,
        orientation,
        ecc_level: Some(spec.ecc),
        version: Some(format!("M{}", spec.version)),
        eci: None,
        addon: None,
        errors_corrected,
    })
}

/// Detects and decodes Micro QR symbols from single-finder regions in `matrix`.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    let finders = find_qr_finders(matrix);
    let mut results = Vec::new();
    for f in finders.into_iter().take(16) {
        options.cancel.check()?;
        let u = f.module_size;
        if u < 0.8 {
            continue;
        }
        // Top-left finder center is at module (3.5, 3.5); symbol spans (0..size, 0..size).
        let x0 = f.x - 3.5 * u;
        let y0 = f.y - 3.5 * u;
        let mut matched = false;
        for &size in &[11_u32, 13, 15, 17] {
            let s_f = f64::from(size);
            let x1 = x0 + s_f * u;
            let y1 = y0 + s_f * u;
            if x0 < -u * 2.0
                || y0 < -u * 2.0
                || x1 > f64::from(matrix.width) + u * 2.0
                || y1 > f64::from(matrix.height) + u * 2.0
            {
                continue;
            }
            let Some(h) = PerspectiveTransform::quad_to_quad(
                [(0.0, 0.0), (s_f, 0.0), (s_f, s_f), (0.0, s_f)],
                [(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
            ) else {
                continue;
            };
            let Some(grid) = matrix.sample_grid(size, size, &h) else {
                continue;
            };
            let Some(quad) = quad_from_homography(&h, s_f, s_f) else {
                continue;
            };
            if let Some(decoded) = decode_micro_grid(&grid, quad, SymbolOrientation::Deg0) {
                results.push(decoded);
                matched = true;
                break;
            }
        }
        // Perspective / non-cardinal skew fallback using the isolated 7x7 finder outer ring.
        if !matched
            && options.rotation == RotationMode::Auto
            && let Some(seed) = find_finder_outer_ring_seed(matrix, f.x, f.y)
        {
            let max_r = ((u * 8.0).ceil() as i32).max(12);
            let max_px = ((max_r as usize) * (max_r as usize)).min(32_768);
            if let Some(finder_quad) =
                trace_isolated_ring_quad(matrix, seed.0, seed.1, f.x, f.y, max_r, max_px)
            {
                'skew: for rot_idx in 0..4_usize {
                    let c0 = finder_quad[rot_idx];
                    let c1 = finder_quad[(rot_idx + 1) % 4];
                    let c2 = finder_quad[(rot_idx + 2) % 4];
                    let c3 = finder_quad[(rot_idx + 3) % 4];
                    let Some(h) = PerspectiveTransform::quad_to_quad(
                        [(0.0, 0.0), (7.0, 0.0), (7.0, 7.0), (0.0, 7.0)],
                        [c0, c1, c2, c3],
                    ) else {
                        continue;
                    };
                    let ori = orientation_from_top_edge(c0, c1);
                    for &size in &[11_u32, 13, 15, 17] {
                        let Some(grid) = matrix.sample_grid(size, size, &h) else {
                            continue;
                        };
                        let s_f = f64::from(size);
                        let Some(quad) = quad_from_homography(&h, s_f, s_f) else {
                            continue;
                        };
                        if let Some(decoded) = decode_micro_grid(&grid, quad, ori) {
                            results.push(decoded);
                            break 'skew;
                        }
                    }
                }
            }
        }
        if results.len() >= options.max_results {
            break;
        }
    }
    Ok(results)
}

/// Walks right from a 7x7 QR/MicroQR finder center `(cx, cy)` across the 3x3 center dot and
/// 5x5 light ring to return a seed dark pixel on the 7x7 outer ring.
fn find_finder_outer_ring_seed(matrix: &BitMatrix, cx: f64, cy: f64) -> Option<(i32, i32)> {
    let y = cy.round() as i32;
    let mut x = cx.round() as i32;
    let w = matrix.width as i32;
    if !matrix.get_i32(x, y) {
        return None;
    }
    while x < w && matrix.get_i32(x, y) {
        x += 1;
    }
    while x < w && !matrix.get_i32(x, y) {
        x += 1;
    }
    (x < w && matrix.get_i32(x, y)).then_some((x, y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::rotate_pixmap_for_test;
    use crate::{decode_pixmap, encode_bytes};

    #[test]
    fn iso_18004_micro_qr_m2l_01234567_and_m1_m3_half_codeword_vectors() {
        // 1. Published ISO/IEC 18004 Micro QR M2-L worked example for "01234567":
        //    5 data codewords must be [0x40, 0x18, 0xAC, 0xC3, 0x00].
        let mut bits = encode_micro_bits(b"01234567", 2, None).expect("M2 numeric bits");
        assert_eq!(bits.len(), 32); // 1(mode) + 4(count=8) + 10 + 10 + 7 = 32 bits
        let term = (40 - bits.len()).min(5);
        bits.resize(bits.len() + term, 0);
        while bits.len() < 40 {
            bits.push(0);
        }
        let mut data_cw = Vec::new();
        for chunk in bits.as_chunks::<8>().0 {
            let mut b = 0_u8;
            for &bit in chunk {
                b = (b << 1) | bit;
            }
            data_cw.push(b);
        }
        assert_eq!(data_cw, vec![0x40, 0x18, 0xAC, 0xC3, 0x00]);

        // 2. ISO/IEC 18004 Clause 7.5.2 M1 4-bit final data codeword upper-nibble RS alignment:
        //    "12345" in M1 uses 3(count=5) + 10("123") + 7("45") = 20 bits (non-zero final 4 bits!).
        //    3(101) || 123(0001111011) || 45(0101101) = 10100011 11011010 1101 -> [0xA3, 0xDA, 0xD0].
        let m1_bits = encode_micro_bits(b"12345", 1, None).expect("M1 12345");
        assert_eq!(m1_bits.len(), 20);
        let expected_m1_ec = gf256_encode(&Gf2m::qr_256(), &[0xA3, 0xDA, 0xD0], 2);
        let wrong_low_nibble_ec = gf256_encode(&Gf2m::qr_256(), &[0xA3, 0xDA, 0x0D], 2);
        assert_ne!(expected_m1_ec, wrong_low_nibble_ec);

        let m1_sym = crate::encode(
            BarcodeFormat::MicroQrCode,
            "12345",
            &EncodeOptions::default(),
        )
        .expect("encode M1 12345");
        assert_eq!(m1_sym.version(), Some("M1"));
        let m1_dec = decode_pixmap(&m1_sym.to_pixmap(5).expect("pm"), &DecodeOptions::default())
            .expect("decode M1 12345");
        assert_eq!(m1_dec[0].text, "12345");

        // Build an external M1 symbol directly from [0xA3, 0xDA, 0xD0] + expected_m1_ec and decode it.
        let mut sym_bits = Vec::new();
        push_bits(&mut sym_bits, 0xA3, 8);
        push_bits(&mut sym_bits, 0xDA, 8);
        push_bits(&mut sym_bits, 0x0D, 4); // 4-bit codeword 1101 on grid
        for &e in &expected_m1_ec {
            push_bits(&mut sym_bits, u32::from(e), 8);
        }
        let (base, is_func) = build_micro_function_grid(11);
        let mut ext_grid = place_micro_bits(&base, &is_func, &sym_bits, 0);
        write_micro_format(&mut ext_grid, 0, 0);
        let ext_dec = decode_micro_grid(&ext_grid, Quad::default(), SymbolOrientation::Deg0)
            .expect("external ISO M1 grid must decode");
        assert_eq!(ext_dec.text, "12345");
    }

    #[test]
    fn bar11_bar15_micro_qr_kanji_and_tilted_detection() {
        // BAR-11: Micro QR Kanji mode (Shift-JIS '点茗' = [0x93, 0x5F, 0xE4, 0xAA]).
        let sym = encode_bytes(
            BarcodeFormat::MicroQrCode,
            &[0x93, 0x5F, 0xE4, 0xAA],
            &EncodeOptions::default(),
        )
        .expect("encode Micro QR Kanji");
        assert_eq!(sym.version(), Some("M3"));
        let found = decode_pixmap(&sym.to_pixmap(5).expect("pm"), &DecodeOptions::default())
            .expect("decode Micro QR Kanji");
        assert_eq!(found[0].raw_bytes, vec![0x93, 0x5F, 0xE4, 0xAA]);
        assert_eq!(found[0].text, "\u{70B9}\u{8317}");

        // BAR-15: Tilted (22 degree) Micro QR decodes in RotationMode::Auto.
        let mqr = crate::encode(
            BarcodeFormat::MicroQrCode,
            "MQR42",
            &EncodeOptions::default(),
        )
        .expect("encode MQR");
        let tilted = rotate_pixmap_for_test(&mqr.to_pixmap(7).expect("pm"), 22.0);
        let opts = DecodeOptions {
            formats: vec![BarcodeFormat::MicroQrCode],
            ..Default::default()
        };
        let dec = decode_pixmap(&tilted, &opts).expect("decode tilted Micro QR");
        assert_eq!(dec.len(), 1);
        assert_eq!(dec[0].text, "MQR42");
    }
}
