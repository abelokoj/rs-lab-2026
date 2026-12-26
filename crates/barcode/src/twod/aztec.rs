//! Aztec Code (ISO/IEC 24778) Compact (1–4 layers) and Full-Range (1–32 layers) encoder and decoder.

use rupdf_core::Quad;

use crate::gf::Gf2m;
use crate::image::{
    BitMatrix, PerspectiveTransform, orientation_from_top_edge, trace_isolated_ring_quad,
};
use crate::rs::{gf2m_decode, gf2m_encode};
use crate::twod::qr::{push_bits, quad_from_homography};
use crate::{
    AztecStyle, BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode,
    EccLevel, EncodeOptions, Gs1Mode, RotationMode, SymbolGeometry, SymbolOrientation,
};

/// Codeword bit width for `layers` per ISO/IEC 24778 Table 1.
const fn word_size(layers: u8) -> usize {
    match layers {
        1..=2 => 6,
        3..=8 => 8,
        9..=22 => 10,
        _ => 12,
    }
}

/// Returns the matching `GF(2^m)` (`fcr = 1`) for codeword bit width `bits`.
fn field_for_word_size(bits: usize) -> Gf2m {
    match bits {
        6 => Gf2m::gf64(),
        8 => Gf2m::dm_256(),
        10 => Gf2m::aztec_1024(),
        _ => Gf2m::aztec_4096(),
    }
}

/// Total bit capacity of an Aztec symbol with `(compact, layers)`.
const fn total_bits_in_layer(compact: bool, layers: u8) -> usize {
    let l = layers as usize;
    let base = if compact { 88 } else { 112 };
    (base + 16 * l) * l
}

/// Physical matrix dimension for `(compact, layers)`.
const fn matrix_size(compact: bool, layers: u8) -> u32 {
    if compact {
        11 + 4 * (layers as u32)
    } else {
        let base = 14 + 4 * (layers as u32);
        base + 1 + 2 * (((base / 2) - 1) / 15)
    }
}

/// Maps logical data-grid indices `0..base` to physical coordinates `0..size` (skipping reference grid lines).
fn alignment_map(compact: bool, layers: u8) -> Vec<u32> {
    let base = if compact {
        11 + 4 * (layers as usize)
    } else {
        14 + 4 * (layers as usize)
    };
    if compact {
        return (0..base as u32).collect();
    }
    let size = matrix_size(false, layers);
    let center = size / 2;
    let half = base / 2;
    let mut map = vec![0_u32; base];
    let (left, right) = map.split_at_mut(half);
    for (i, slot) in left.iter_mut().enumerate() {
        let d = (half - i) as u32;
        let offset = d + (d - 1) / 15;
        *slot = center - offset;
    }
    for (i, slot) in right.iter_mut().enumerate() {
        let d = (i + 1) as u32;
        let offset = d + (d - 1) / 15;
        *slot = center + offset;
    }
    map
}

// ---------------------------------------------------------------------------
// Aztec High-Level Data Encoder & Decoder (5 Tables + Binary Shift)
// ---------------------------------------------------------------------------

const UPPER_TABLE: &[u8; 32] = b"\0 ABCDEFGHIJKLMNOPQRSTUVWXYZ\0\0\0\0";
const LOWER_TABLE: &[u8; 32] = b"\0 abcdefghijklmnopqrstuvwxyz\0\0\0\0";
const MIXED_TABLE: &[u8; 32] =
    b"\0 \x01\x02\x03\x04\x05\x06\x07\x08\x09\x0A\x0B\x0C\x0D\x1B\x1C\x1D\x1E\x1F@\\^_`|~\x7F\0\0\0\0";
const PUNCT_TABLE: &[u8; 32] = b"\0\r\0\0\0\0!\"#$%&'()*+,-./:;<=>?[]{}\0";
const DIGIT_TABLE: &[u8; 16] = b"\0 0123456789,.\0\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AztecMode {
    Upper,
    Lower,
    Mixed,
    Punct,
    Digit,
}

/// Appends `FLG(0)` (FNC1) from `mode` without changing `mode`.
fn emit_flg_zero(bits: &mut Vec<u8>, mode: AztecMode) {
    match mode {
        AztecMode::Punct => {
            push_bits(bits, 0, 5); // FLG(n)
            push_bits(bits, 0, 3); // n = 0
        }
        AztecMode::Digit => {
            push_bits(bits, 0, 4); // P/S from Digit
            push_bits(bits, 0, 5); // FLG(n)
            push_bits(bits, 0, 3); // n = 0
        }
        AztecMode::Upper | AztecMode::Lower | AztecMode::Mixed => {
            push_bits(bits, 0, 5); // P/S
            push_bits(bits, 0, 5); // FLG(n)
            push_bits(bits, 0, 3); // n = 0
        }
    }
}

/// Appends `FLG(1..=6)` for `eci_val` (`0..=999_999`) per ISO/IEC 24778 Clause 7.2.3.
fn emit_flg_eci(bits: &mut Vec<u8>, mode: AztecMode, eci_val: u32) {
    let digits = eci_val.to_string();
    let n = digits.len().clamp(1, 6);
    match mode {
        AztecMode::Punct => {
            push_bits(bits, 0, 5);
        }
        AztecMode::Digit => {
            push_bits(bits, 0, 4);
            push_bits(bits, 0, 5);
        }
        AztecMode::Upper | AztecMode::Lower | AztecMode::Mixed => {
            push_bits(bits, 0, 5);
            push_bits(bits, 0, 5);
        }
    }
    push_bits(bits, n as u32, 3);
    for d in digits.bytes().take(6) {
        // Aztec Digit table encodes '0'..'9' at indices 2..=11.
        push_bits(bits, u32::from((d - b'0') + 2), 4);
    }
}

/// Encodes `payload` into Aztec bits using Upper/Lower/Digit latches, `FLG(n)` for GS1/ECI,
/// and Binary Shift for arbitrary bytes, returning `(bits, final_latched_mode)`.
fn encode_aztec_bits(payload: &[u8], eci: Option<u32>, gs1: bool) -> (Vec<u8>, AztecMode) {
    let mut bits = Vec::with_capacity(payload.len() * 8 + 48);
    let mut mode = AztecMode::Upper;
    if gs1 {
        emit_flg_zero(&mut bits, mode);
    }
    if let Some(eci_val) = eci {
        emit_flg_eci(&mut bits, mode, eci_val);
    }
    let mut i = 0_usize;

    while i < payload.len() {
        let b = payload[i];
        if gs1 && b == 0x1D {
            emit_flg_zero(&mut bits, mode);
            i += 1;
            continue;
        }
        // Check if current byte fits directly in current mode.
        let direct = match mode {
            AztecMode::Upper => UPPER_TABLE[1..28]
                .iter()
                .position(|&c| c == b)
                .map(|p| (p + 1, 5)),
            AztecMode::Lower => LOWER_TABLE[1..28]
                .iter()
                .position(|&c| c == b)
                .map(|p| (p + 1, 5)),
            AztecMode::Digit => DIGIT_TABLE[1..14]
                .iter()
                .position(|&c| c == b)
                .map(|p| (p + 1, 4)),
            AztecMode::Mixed => MIXED_TABLE[1..28]
                .iter()
                .position(|&c| c == b)
                .map(|p| (p + 1, 5)),
            AztecMode::Punct => PUNCT_TABLE[6..31]
                .iter()
                .position(|&c| c == b)
                .map(|p| (p + 6, 5)),
        };
        if let Some((code, w)) = direct {
            push_bits(&mut bits, code as u32, w);
            i += 1;
            continue;
        }

        // Return to Upper first when switching from Digit or Punct.
        if mode == AztecMode::Digit {
            push_bits(&mut bits, 14, 4); // U/L from Digit
            mode = AztecMode::Upper;
            continue;
        }
        if mode == AztecMode::Punct {
            push_bits(&mut bits, 31, 5); // U/L from Punct
            mode = AztecMode::Upper;
            continue;
        }
        if mode == AztecMode::Mixed {
            push_bits(&mut bits, 29, 5); // U/L from Mixed
            mode = AztecMode::Upper;
            continue;
        }

        // Now in Upper or Lower: check if latching to Upper/Lower/Digit is worthwhile.
        if UPPER_TABLE[1..28].contains(&b) {
            if mode == AztecMode::Lower {
                // D/L(30) then U/L(14) latches Lower -> Upper, or U/S(28) shifts one Upper char.
                let run_upper = payload[i..]
                    .iter()
                    .take_while(|&&c| UPPER_TABLE[1..28].contains(&c))
                    .count();
                if run_upper == 1 {
                    push_bits(&mut bits, 28, 5); // U/S from Lower
                    let pos = UPPER_TABLE[1..28].iter().position(|&c| c == b).unwrap_or(0) + 1;
                    push_bits(&mut bits, pos as u32, 5);
                    i += 1;
                } else {
                    push_bits(&mut bits, 30, 5); // D/L
                    push_bits(&mut bits, 14, 4); // U/L
                    mode = AztecMode::Upper;
                }
            }
            continue;
        }
        if LOWER_TABLE[1..28].contains(&b) {
            push_bits(&mut bits, 28, 5); // L/L from Upper
            mode = AztecMode::Lower;
            continue;
        }
        if DIGIT_TABLE[1..14].contains(&b) {
            let run_dig = payload[i..]
                .iter()
                .take_while(|&&c| DIGIT_TABLE[1..14].contains(&c))
                .count();
            if run_dig >= 2 {
                push_bits(&mut bits, 30, 5); // D/L from Upper or Lower
                mode = AztecMode::Digit;
                continue;
            }
        }
        if PUNCT_TABLE[6..31].contains(&b) {
            push_bits(&mut bits, 0, 5); // P/S (Punct shift from Upper/Lower)
            let pos = PUNCT_TABLE[6..31].iter().position(|&c| c == b).unwrap_or(0) + 6;
            push_bits(&mut bits, pos as u32, 5);
            i += 1;
            continue;
        }

        // Otherwise emit Binary Shift (`31` from Upper/Lower) for a run of non-Upper/Lower bytes.
        let mut run = 1_usize;
        while i + run < payload.len() && run < 2047 {
            let nb = payload[i + run];
            if (gs1 && nb == 0x1D)
                || UPPER_TABLE[1..28].contains(&nb)
                || LOWER_TABLE[1..28].contains(&nb)
            {
                break;
            }
            run += 1;
        }
        push_bits(&mut bits, 31, 5); // B/S
        if run <= 31 {
            push_bits(&mut bits, run as u32, 5);
        } else {
            push_bits(&mut bits, 0, 5);
            push_bits(&mut bits, (run - 31) as u32, 11);
        }
        for &byte in &payload[i..i + run] {
            push_bits(&mut bits, u32::from(byte), 8);
        }
        i += run;
    }
    (bits, mode)
}

/// Decodes unstuffed Aztec data bits back into raw bytes, ECI-decoded UTF-8 text, and optional ECI.
fn decode_aztec_bits(bits: &[u8]) -> Option<(Vec<u8>, String, Option<u32>)> {
    let mut raw_out = Vec::new();
    let mut seg_buf = Vec::new();
    let mut text_out = String::new();
    let mut active_eci = None;
    let mut last_eci = None;
    let mut gs1_started = false;
    let mut latch_mode = AztecMode::Upper;
    let mut shift_mode = AztecMode::Upper;
    let mut pos = 0_usize;

    let flush_seg = |seg: &mut Vec<u8>, raw: &mut Vec<u8>, txt: &mut String, eci: Option<u32>| {
        if !seg.is_empty() {
            txt.push_str(&crate::eci::decode_bytes(seg, eci));
            raw.extend_from_slice(seg);
            seg.clear();
        }
    };

    let read = |pos: &mut usize, count: usize| -> Option<usize> {
        if *pos + count > bits.len() {
            return None;
        }
        let mut val = 0_usize;
        for _ in 0..count {
            val = (val << 1) | usize::from(bits[*pos]);
            *pos += 1;
        }
        Some(val)
    };

    while pos < bits.len() {
        let size = if shift_mode == AztecMode::Digit { 4 } else { 5 };
        if pos + size > bits.len() {
            break;
        }
        let code = read(&mut pos, size)?;
        let cur = shift_mode;
        shift_mode = latch_mode;
        match cur {
            AztecMode::Upper => match code {
                0 => shift_mode = AztecMode::Punct,
                1..=27 => seg_buf.push(UPPER_TABLE[code]),
                28 => {
                    latch_mode = AztecMode::Lower;
                    shift_mode = AztecMode::Lower;
                }
                29 => {
                    latch_mode = AztecMode::Mixed;
                    shift_mode = AztecMode::Mixed;
                }
                30 => {
                    latch_mode = AztecMode::Digit;
                    shift_mode = AztecMode::Digit;
                }
                31 => decode_binary_shift(bits, &mut pos, &mut seg_buf),
                _ => return None,
            },
            AztecMode::Lower => match code {
                0 => shift_mode = AztecMode::Punct,
                1..=27 => seg_buf.push(LOWER_TABLE[code]),
                28 => shift_mode = AztecMode::Upper,
                29 => {
                    latch_mode = AztecMode::Mixed;
                    shift_mode = AztecMode::Mixed;
                }
                30 => {
                    latch_mode = AztecMode::Digit;
                    shift_mode = AztecMode::Digit;
                }
                31 => decode_binary_shift(bits, &mut pos, &mut seg_buf),
                _ => return None,
            },
            AztecMode::Mixed => match code {
                0 => shift_mode = AztecMode::Punct,
                1..=27 => seg_buf.push(MIXED_TABLE[code]),
                28 => {
                    latch_mode = AztecMode::Lower;
                    shift_mode = AztecMode::Lower;
                }
                29 => {
                    latch_mode = AztecMode::Upper;
                    shift_mode = AztecMode::Upper;
                }
                30 => {
                    latch_mode = AztecMode::Punct;
                    shift_mode = AztecMode::Punct;
                }
                31 => decode_binary_shift(bits, &mut pos, &mut seg_buf),
                _ => return None,
            },
            AztecMode::Punct => match code {
                0 => {
                    // FLG(n) per ISO/IEC 24778 Clause 7.2.3.
                    if pos + 3 > bits.len() {
                        break;
                    }
                    let n = read(&mut pos, 3)?;
                    match n {
                        0 => {
                            if raw_out.is_empty() && seg_buf.is_empty() && !gs1_started {
                                gs1_started = true;
                            } else {
                                seg_buf.push(0x1D);
                            }
                        }
                        1..=6 => {
                            if pos + n * 4 > bits.len() {
                                return None;
                            }
                            flush_seg(&mut seg_buf, &mut raw_out, &mut text_out, active_eci);
                            let mut eci_val = 0_u32;
                            for _ in 0..n {
                                let d = read(&mut pos, 4)?;
                                if !(2..=11).contains(&d) {
                                    return None;
                                }
                                eci_val = eci_val * 10 + (d as u32 - 2);
                            }
                            active_eci = Some(eci_val);
                            last_eci = Some(eci_val);
                        }
                        _ => return None,
                    }
                }
                1 => seg_buf.push(b'\r'),
                2 => seg_buf.extend_from_slice(b"\r\n"),
                3 => seg_buf.extend_from_slice(b". "),
                4 => seg_buf.extend_from_slice(b", "),
                5 => seg_buf.extend_from_slice(b": "),
                6..=30 => seg_buf.push(PUNCT_TABLE[code]),
                31 => {
                    latch_mode = AztecMode::Upper;
                    shift_mode = AztecMode::Upper;
                }
                _ => return None,
            },
            AztecMode::Digit => match code {
                0 => shift_mode = AztecMode::Punct,
                1..=13 => seg_buf.push(DIGIT_TABLE[code]),
                14 => {
                    latch_mode = AztecMode::Upper;
                    shift_mode = AztecMode::Upper;
                }
                15 => shift_mode = AztecMode::Upper,
                _ => return None,
            },
        }
    }
    flush_seg(&mut seg_buf, &mut raw_out, &mut text_out, active_eci);
    Some((raw_out, text_out, last_eci))
}

/// Decodes a Binary Shift (`31`) segment. When trailing `1`-padding at the end of a symbol
/// accidentally forms code `31` without enough bits remaining for a length or shifted byte,
/// stops cleanly at the end of the bitstream per ISO/IEC 24778.
fn decode_binary_shift(bits: &[u8], pos: &mut usize, out: &mut Vec<u8>) {
    if *pos + 5 > bits.len() {
        *pos = bits.len();
        return;
    }
    let mut len = 0_usize;
    for _ in 0..5 {
        len = (len << 1) | usize::from(bits[*pos]);
        *pos += 1;
    }
    if len == 0 {
        if *pos + 11 > bits.len() {
            *pos = bits.len();
            return;
        }
        for _ in 0..11 {
            len = (len << 1) | usize::from(bits[*pos]);
            *pos += 1;
        }
        len += 31;
    }
    for _ in 0..len {
        if *pos + 8 > bits.len() {
            *pos = bits.len();
            return;
        }
        let mut b = 0_u8;
        for _ in 0..8 {
            b = (b << 1) | bits[*pos];
            *pos += 1;
        }
        out.push(b);
    }
}

/// ISO/IEC 24778 Clause 7.3.1.2 bit stuffing and safe final-codeword padding so that:
/// 1. No data codeword is all-0 or all-1.
/// 2. Padding the remaining bits of the final codeword never accidentally forms `11111` (`B/S`,
///    Binary Shift) in Upper, Lower, or Mixed modes.
fn stuff_bits(bits: &[u8], end_mode: AztecMode, w_size: usize) -> Vec<u16> {
    let mask = (1_u16 << w_size) - 1;
    let top_all_ones = (1_u16 << (w_size - 1)) - 1;
    let mut words = Vec::new();
    let mut pos = 0_usize;

    while pos + w_size <= bits.len() {
        let mut word = 0_u16;
        for j in 0..w_size {
            word = (word << 1) | u16::from(bits[pos + j]);
        }
        let top = word >> 1;
        if top == 0 {
            words.push(1);
            pos += w_size - 1;
        } else if top == top_all_ones {
            words.push(mask - 1);
            pos += w_size - 1;
        } else {
            words.push(word);
            pos += w_size;
        }
    }

    // Exact (w_size - 1) remaining bits that are all-0 or all-1 form one complete stuffed word.
    if bits.len() - pos == w_size - 1 {
        let rem_slice = &bits[pos..];
        if rem_slice.iter().all(|&b| b == 0) {
            words.push(1);
            return words;
        }
        if rem_slice.iter().all(|&b| b != 0) {
            words.push(mask - 1);
            return words;
        }
    }

    if pos < bits.len() {
        let used = bits.len() - pos;
        let rem = w_size - used;
        let mut tail = Vec::with_capacity(w_size);
        tail.extend_from_slice(&bits[pos..]);
        // Append pure non-character mode-latch code(s) containing a `0` bit whenever raw `1`
        // padding would span >= 5 bits and form `11111` (Binary Shift).
        match end_mode {
            AztecMode::Upper => {
                if rem >= 10 {
                    push_bits(&mut tail, 28, 5); // L/L -> Lower
                    push_bits(&mut tail, 29, 5); // M/L -> Mixed
                } else if rem >= 5 {
                    push_bits(&mut tail, 28, 5); // L/L -> Lower
                }
            }
            AztecMode::Lower => {
                if rem >= 10 {
                    push_bits(&mut tail, 29, 5); // M/L -> Mixed
                    push_bits(&mut tail, 29, 5); // U/L -> Upper
                } else if rem >= 5 {
                    push_bits(&mut tail, 29, 5); // M/L -> Mixed
                }
            }
            AztecMode::Mixed => {
                if rem >= 10 {
                    push_bits(&mut tail, 29, 5); // U/L -> Upper
                    push_bits(&mut tail, 28, 5); // L/L -> Lower
                } else if rem >= 5 {
                    push_bits(&mut tail, 29, 5); // U/L -> Upper
                }
            }
            AztecMode::Punct => {
                if rem >= 10 {
                    push_bits(&mut tail, 31, 5); // U/L -> Upper
                    push_bits(&mut tail, 28, 5); // L/L -> Lower
                } else if rem >= 5 {
                    push_bits(&mut tail, 31, 5); // U/L -> Upper
                }
            }
            AztecMode::Digit => {
                if rem >= 9 {
                    push_bits(&mut tail, 14, 4); // U/L -> Upper
                    push_bits(&mut tail, 28, 5); // L/L -> Lower
                } else if rem >= 5 {
                    push_bits(&mut tail, 14, 4); // U/L -> Upper
                }
            }
        }
        while tail.len() < w_size {
            tail.push(1);
        }
        let mut word = 0_u16;
        for &bit in &tail[..w_size] {
            word = (word << 1) | u16::from(bit);
        }
        let top = word >> 1;
        if top == 0 {
            words.push(1);
        } else if top == top_all_ones {
            words.push(mask - 1);
        } else {
            words.push(word);
        }
    }
    words
}

/// Reverses [`stuff_bits`] on corrected data codewords.
fn unstuff_bits(words: &[u16], w_size: usize) -> Vec<u8> {
    let mask = (1_u16 << w_size) - 1;
    let mut bits = Vec::with_capacity(words.len() * w_size);
    for &w in words {
        let top = w >> 1;
        let top_all_ones = (1_u16 << (w_size - 1)) - 1;
        if w == 0 || w == mask {
            continue;
        }
        if top == 0 || top == top_all_ones {
            for shift in (1..w_size).rev() {
                bits.push(((w >> shift) & 1) as u8);
            }
        } else {
            for shift in (0..w_size).rev() {
                bits.push(((w >> shift) & 1) as u8);
            }
        }
    }
    bits
}

/// Encodes Compact (28 bits) or Full-Range (40 bits) mode message with `GF(16)` RS protection.
fn encode_mode_message(compact: bool, layers: u8, data_words: usize) -> Vec<u8> {
    let gf16 = Gf2m::aztec_param();
    let (data_nibbles, ec_nibbles) = if compact {
        let raw = ((u16::from(layers - 1) & 0x03) << 6) | ((data_words as u16 - 1) & 0x3F);
        (vec![(raw >> 4) & 0x0F, raw & 0x0F], 5_usize)
    } else {
        let raw = ((u16::from(layers - 1) & 0x1F) << 11) | ((data_words as u16 - 1) & 0x07FF);
        (
            vec![
                (raw >> 12) & 0x0F,
                (raw >> 8) & 0x0F,
                (raw >> 4) & 0x0F,
                raw & 0x0F,
            ],
            6_usize,
        )
    };
    let ec = gf2m_encode(&gf16, &data_nibbles, ec_nibbles);
    let mut bits = Vec::with_capacity((data_nibbles.len() + ec_nibbles) * 4);
    for &nib in data_nibbles.iter().chain(ec.iter()) {
        push_bits(&mut bits, u32::from(nib), 4);
    }
    bits
}

fn decode_mode_message(compact: bool, bits: &[u8]) -> Option<(u8, usize)> {
    let gf16 = Gf2m::aztec_param();
    let expected = if compact { 28 } else { 40 };
    if bits.len() != expected {
        return None;
    }
    let mut nibbles = Vec::with_capacity(expected / 4);
    for chunk in bits.as_chunks::<4>().0 {
        let v = (u16::from(chunk[0]) << 3)
            | (u16::from(chunk[1]) << 2)
            | (u16::from(chunk[2]) << 1)
            | u16::from(chunk[3]);
        nibbles.push(v);
    }
    let ec_nibbles = if compact { 5 } else { 6 };
    gf2m_decode(&gf16, &mut nibbles, ec_nibbles).ok()?;
    if compact {
        let raw = (nibbles[0] << 4) | nibbles[1];
        let layers = ((raw >> 6) & 0x03) as u8 + 1;
        let data_words = usize::from(raw & 0x3F) + 1;
        Some((layers, data_words))
    } else {
        let raw = (nibbles[0] << 12) | (nibbles[1] << 8) | (nibbles[2] << 4) | nibbles[3];
        let layers = ((raw >> 11) & 0x1F) as u8 + 1;
        let data_words = usize::from(raw & 0x07FF) + 1;
        Some((layers, data_words))
    }
}

/// Coordinates of the spiral layer bit stream per ISO/IEC 24778 (counter-clockwise:
/// left top-to-bottom, bottom left-to-right, right bottom-to-top, top right-to-left, 2 bits wide per layer).
fn spiral_bit_coords(compact: bool, layers: u8) -> Vec<(u32, u32)> {
    let map = alignment_map(compact, layers);
    let base = map.len();
    let total = total_bits_in_layer(compact, layers);
    let mut coords = Vec::with_capacity(total);

    for i in 0..(layers as usize) {
        let row_size = (layers as usize - i) * 4 + if compact { 9 } else { 12 };
        let low = i * 2;
        let high = base - 1 - low;
        // 4 sides: left (0), bottom (1), right (2), top (3), each 2 modules thick.
        let mut side = vec![[(0_u32, 0_u32); 2]; row_size * 4];
        for j in 0..row_size {
            for k in 0..2 {
                // Left: top to bottom
                side[j][k] = (map[low + k], map[low + j]);
                // Bottom: left to right
                side[row_size + j][k] = (map[low + j], map[high - k]);
                // Right: bottom to top
                side[row_size * 2 + j][k] = (map[high - k], map[high - j]);
                // Top: right to left
                side[row_size * 3 + j][k] = (map[high - j], map[low + k]);
            }
        }
        // Emit in ISO/IEC 24778 order: pairs (outer, inner) along each side.
        for pair in side {
            coords.push(pair[0]);
            coords.push(pair[1]);
        }
    }
    coords
}

fn draw_bullseye_and_core(grid: &mut BitMatrix, compact: bool, mode_bits: &[u8]) {
    let size = grid.width;
    let center = (size / 2) as i32;
    let ring_r = if compact { 4_i32 } else { 6_i32 };

    // Concentric square rings around center (0=dark, 1=light, 2=dark, ...).
    for dy in -ring_r..=ring_r {
        for dx in -ring_r..=ring_r {
            let d = dx.abs().max(dy.abs());
            grid.set((center + dx) as u32, (center + dy) as u32, d % 2 == 0);
        }
    }

    // Reference grid lines for Full-Range (every 16 modules from center).
    if !compact {
        for i in 0..size {
            let di = (i as i32 - center).abs();
            if di % 16 == 0 {
                for j in 0..size {
                    let dj = (j as i32 - center).abs();
                    if di > ring_r || dj > ring_r {
                        let dark = (i + j) % 2 == 0;
                        grid.set(i, j, dark);
                        grid.set(j, i, dark);
                    }
                }
            }
        }
    }

    // Orientation marks at radius `or = ring_r + 1` (5 for Compact, 7 for Full-Range).
    let or = ring_r + 1;
    // TL: 3 dark
    grid.set((center - or) as u32, (center - or) as u32, true);
    grid.set((center - or + 1) as u32, (center - or) as u32, true);
    grid.set((center - or) as u32, (center - or + 1) as u32, true);
    // TR: 2 dark
    grid.set((center + or) as u32, (center - or) as u32, true);
    grid.set((center + or) as u32, (center - or + 1) as u32, true);
    grid.set((center + or - 1) as u32, (center - or) as u32, false);
    // BR: 1 dark
    grid.set((center + or) as u32, (center + or) as u32, false);
    grid.set((center + or - 1) as u32, (center + or) as u32, false);
    grid.set((center + or) as u32, (center + or - 1) as u32, true);
    // BL: 0 dark
    grid.set((center - or) as u32, (center + or) as u32, false);
    grid.set((center - or + 1) as u32, (center + or) as u32, false);
    grid.set((center - or) as u32, (center + or - 1) as u32, false);

    // Place mode message along the 4 core edges.
    for (idx, &(x, y)) in mode_message_coords(center, compact).iter().enumerate() {
        let dark = mode_bits.get(idx).copied().unwrap_or(0) != 0;
        grid.set(x, y, dark);
    }
}

fn mode_message_coords(center: i32, compact: bool) -> Vec<(u32, u32)> {
    let mut coords = Vec::with_capacity(if compact { 28 } else { 40 });
    if compact {
        // 7 bits per side at radius 5.
        for o in -3..=3_i32 {
            coords.push(((center + o) as u32, (center - 5) as u32));
        }
        for o in -3..=3_i32 {
            coords.push(((center + 5) as u32, (center + o) as u32));
        }
        for o in (-3..=3_i32).rev() {
            coords.push(((center + o) as u32, (center + 5) as u32));
        }
        for o in (-3..=3_i32).rev() {
            coords.push(((center - 5) as u32, (center + o) as u32));
        }
    } else {
        // 10 bits per side at radius 7, skipping offset 0 (reference grid).
        let offsets = [-5_i32, -4, -3, -2, -1, 1, 2, 3, 4, 5];
        for &o in &offsets {
            coords.push(((center + o) as u32, (center - 7) as u32));
        }
        for &o in &offsets {
            coords.push(((center + 7) as u32, (center + o) as u32));
        }
        for &o in offsets.iter().rev() {
            coords.push(((center + o) as u32, (center + 7) as u32));
        }
        for &o in offsets.iter().rev() {
            coords.push(((center - 7) as u32, (center + o) as u32));
        }
    }
    coords
}

/// Encodes `payload` into an Aztec Code symbol (Compact 1-4 or Full-Range 1-32).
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
    let gs1 = options.gs1 == Gs1Mode::Gs1;
    let effective = if gs1 {
        crate::gs1::prepare_gs1_bytes(BarcodeFormat::Aztec, payload)?
    } else {
        payload.to_vec()
    };

    let ec_percent: usize = match options.ecc {
        EccLevel::Auto => 23,
        EccLevel::Low => 10,
        EccLevel::Medium => 23,
        EccLevel::Quartile => 33,
        EccLevel::High => 45,
        EccLevel::Level(p) => usize::from(p.clamp(5, 95)),
    };

    let (raw_bits, end_mode) = encode_aztec_bits(&effective, options.eci, gs1);
    let try_range = |compact: bool, max_layers: u8| -> Option<(bool, u8, Vec<u16>, usize, usize)> {
        for layers in 1..=max_layers {
            let w_size = word_size(layers);
            let stuffed = stuff_bits(&raw_bits, end_mode, w_size);
            let total_bits = total_bits_in_layer(compact, layers);
            let total_words = total_bits / w_size;
            let min_ec = ((stuffed.len() * ec_percent) / 100) + 3;
            let max_data_words = if compact { 64 } else { 2048 };
            if stuffed.len() <= max_data_words && stuffed.len() + min_ec <= total_words {
                return Some((compact, layers, stuffed, total_words, w_size));
            }
        }
        None
    };

    let chosen = match options.aztec_style {
        AztecStyle::Auto => try_range(true, 4).or_else(|| try_range(false, 32)),
        AztecStyle::Compact => try_range(true, 4),
        AztecStyle::FullRange => try_range(false, 32),
    };

    let Some((compact, layers, data_words, total_words, w_size)) = chosen else {
        return Err(BarcodeError::capacity(
            BarcodeFormat::Aztec,
            "payload exceeds Aztec symbol capacity",
        ));
    };

    let ec_len = total_words - data_words.len();
    let field = field_for_word_size(w_size);
    let ec_words = gf2m_encode(&field, &data_words, ec_len);

    let total_bits = total_bits_in_layer(compact, layers);
    let leading_pad = total_bits - total_words * w_size;
    let mut sym_bits = Vec::with_capacity(total_bits);
    sym_bits.resize(leading_pad, 0);
    for &w in data_words.iter().chain(ec_words.iter()) {
        push_bits(&mut sym_bits, u32::from(w), w_size);
    }

    let size = matrix_size(compact, layers);
    let mut grid = BitMatrix::new(size, size);
    let coords = spiral_bit_coords(compact, layers);
    for (bit, &(x, y)) in sym_bits.iter().zip(coords.iter()) {
        grid.set(x, y, *bit != 0);
    }
    let mode_bits = encode_mode_message(compact, layers, data_words.len());
    draw_bullseye_and_core(&mut grid, compact, &mode_bits);

    let hri = String::from_utf8_lossy(payload).into_owned();
    let tag = if compact {
        format!("Compact-{layers}")
    } else {
        format!("Full-{layers}")
    };
    BarcodeSymbol::new(
        BarcodeFormat::Aztec,
        size,
        size,
        SymbolGeometry::SquareModules,
        grid.bits,
        hri,
        Some(EccLevel::Level(ec_percent as u8)),
        Some(tag),
        options,
    )
}

/// Decodes an already-oriented sampled Aztec grid.
fn decode_aztec_grid(
    grid: &BitMatrix,
    compact: bool,
    layers: u8,
    data_words: usize,
    quad: Quad,
    orientation: SymbolOrientation,
) -> Option<DecodedBarcode> {
    let size = matrix_size(compact, layers);
    if grid.width != size || grid.height != size {
        return None;
    }
    let w_size = word_size(layers);
    let total_bits = total_bits_in_layer(compact, layers);
    let total_words = total_bits / w_size;
    if data_words == 0 || data_words >= total_words {
        return None;
    }
    let coords = spiral_bit_coords(compact, layers);
    let leading_pad = total_bits - total_words * w_size;
    let mut words = Vec::with_capacity(total_words);
    for w_idx in 0..total_words {
        let mut word = 0_u16;
        let base = leading_pad + w_idx * w_size;
        for b in 0..w_size {
            let (x, y) = *coords.get(base + b)?;
            word = (word << 1) | u16::from(grid.get(x, y));
        }
        words.push(word);
    }

    let ec_len = total_words - data_words;
    let field = field_for_word_size(w_size);
    let errors_corrected = gf2m_decode(&field, &mut words, ec_len).ok()?;
    let data_bits = unstuff_bits(&words[..data_words], w_size);
    let (raw_bytes, text, eci) = decode_aztec_bits(&data_bits)?;
    let tag = if compact {
        format!("Compact-{layers}")
    } else {
        format!("Full-{layers}")
    };
    let ec_pct = ((ec_len * 100) / total_words.max(1)) as u8;
    Some(DecodedBarcode {
        format: BarcodeFormat::Aztec,
        text,
        raw_bytes,
        quad,
        orientation,
        ecc_level: Some(EccLevel::Level(ec_pct)),
        version: Some(tag),
        eci,
        addon: None,
        errors_corrected,
    })
}

/// Checks if a horizontal or vertical line centered at `(cx, cy)` exhibits an Aztec bullseye
/// alternating 1:1:1:1:1:1:1:1:1 (compact, 9 rings) or 13-ring (full) pattern.
fn check_bullseye(matrix: &BitMatrix, cx: i32, cy: i32) -> Option<(bool, f64)> {
    if !matrix.get_i32(cx, cy) {
        return None;
    }
    // Trace alternating runs left and right from center (cx, cy).
    let trace_dir = |dx: i32, dy: i32, max_rings: usize| -> Vec<u32> {
        let mut runs = Vec::with_capacity(max_rings);
        let mut x = cx;
        let mut y = cy;
        let mut cur = true;
        let mut count = 0_u32;
        while x >= 0
            && y >= 0
            && x < matrix.width as i32
            && y < matrix.height as i32
            && runs.len() < max_rings
        {
            if matrix.get_i32(x, y) == cur {
                count += 1;
            } else {
                runs.push(count);
                cur = !cur;
                count = 1;
            }
            x += dx;
            y += dy;
        }
        if count > 0 && runs.len() < max_rings {
            runs.push(count);
        }
        runs
    };

    let right = trace_dir(1, 0, 8);
    let left = trace_dir(-1, 0, 8);
    let down = trace_dir(0, 1, 8);
    let up = trace_dir(0, -1, 8);

    // Check Full-Range (7 rings from center: center + 6 alternating rings) then Compact (5 rings).
    for &(compact, rings) in &[(false, 7_usize), (true, 5_usize)] {
        if right.len() < rings || left.len() < rings || down.len() < rings || up.len() < rings {
            continue;
        }
        // Center module width along x and y is (left[0] + right[0] - 1) and (up[0] + down[0] - 1).
        let center_x = (f64::from(left[0] + right[0]) - 1.0).max(0.0);
        let center_y = (f64::from(up[0] + down[0]) - 1.0).max(0.0);
        let unit = (center_x + center_y) * 0.5;
        if unit < 0.8 || (center_x - center_y).abs() > unit * 0.5 {
            continue;
        }
        let mut sum = center_x + center_y;
        let mut cnt = 2.0_f64;
        let mut ok = true;
        // Inner rings (1..rings - 1) are bounded on both sides by bullseye rings and must be ~1u.
        // The outermost dark ring (rings - 1) can merge with dark mode-message modules outside it,
        // so only require a lower bound and exclude it from the unit-size average.
        for r in 1..rings {
            let is_outer = r + 1 == rings;
            for &len in &[right[r], left[r], down[r], up[r]] {
                let lf = f64::from(len);
                if is_outer {
                    if lf < unit * 0.45 {
                        ok = false;
                        break;
                    }
                } else {
                    if (lf - unit).abs() > unit * 0.55 {
                        ok = false;
                        break;
                    }
                    sum += lf;
                    cnt += 1.0;
                }
            }
            if !ok {
                break;
            }
        }
        if ok {
            return Some((compact, sum / cnt));
        }
    }
    None
}

/// Detects Aztec bullseye centers in `matrix`, reads orientation & mode message, and decodes.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    if matrix.width < 15 || matrix.height < 15 {
        return Ok(Vec::new());
    }
    let mut candidates: Vec<(f64, f64, bool, f64)> = Vec::new();
    let step = (matrix.height / 120).max(1);

    // Scan horizontal lines for alternating 9-element (compact) or 13-element (full) 1:1:...:1 patterns.
    let mut y = 4_u32;
    while y + 4 < matrix.height {
        if y.is_multiple_of(step * 16) {
            options.cancel.check()?;
        }
        let mut runs: Vec<(u32, u32, bool)> = Vec::new();
        let mut cur = matrix.get(0, y);
        let mut start = 0_u32;
        for x in 1..matrix.width {
            let d = matrix.get(x, y);
            if d != cur {
                runs.push((start, x - start, cur));
                start = x;
                cur = d;
            }
        }
        runs.push((start, matrix.width - start, cur));

        if runs.len() >= 9 {
            for idx in 4..runs.len().saturating_sub(4) {
                if !runs[idx].2 {
                    continue;
                }
                let unit = f64::from(runs[idx].1);
                if unit < 0.8 {
                    continue;
                }
                let ok_inner =
                    (idx - 3..=idx + 3).all(|k| (f64::from(runs[k].1) - unit).abs() <= unit * 0.55);
                let ok_outer = f64::from(runs[idx - 4].1) >= unit * 0.45
                    && f64::from(runs[idx + 4].1) >= unit * 0.45;
                if !ok_inner || !ok_outer {
                    continue;
                }
                let cx = runs[idx].0 as i32 + (runs[idx].1 as i32) / 2;
                if let Some((compact, est_u)) = check_bullseye(matrix, cx, y as i32) {
                    // Refine center y to exact vertical center of center dark pixel run.
                    let mut top = y as i32;
                    while top > 0 && matrix.get_i32(cx, top - 1) {
                        top -= 1;
                    }
                    let mut bot = y as i32;
                    while bot + 1 < matrix.height as i32 && matrix.get_i32(cx, bot + 1) {
                        bot += 1;
                    }
                    let cy_f = f64::from(top + bot + 1) * 0.5;
                    let cx_f = f64::from(runs[idx].0) + f64::from(runs[idx].1) * 0.5;
                    let dup = candidates.iter().any(|&(ox, oy, _, ou)| {
                        (ox - cx_f).abs() < ou * 4.0 && (oy - cy_f).abs() < ou * 4.0
                    });
                    if !dup && candidates.len() < 16 {
                        candidates.push((cx_f, cy_f, compact, est_u));
                    }
                }
            }
        }
        y = y.saturating_add(step);
    }

    let mut results = Vec::new();
    for (cx, cy, compact, u) in candidates {
        options.cancel.check()?;
        let core_size = if compact { 11_u32 } else { 15_u32 };
        let half_core = f64::from(core_size) * 0.5;

        // Build candidate bullseye ring reference quads: axis-aligned first, plus isolated-ring
        // quadrilateral fit in `RotationMode::Auto` for tilted or perspective-skewed symbols.
        let mut ring_refs: Vec<(f64, [(f64, f64); 4])> = vec![(
            half_core,
            [
                (cx - half_core * u, cy - half_core * u),
                (cx + half_core * u, cy - half_core * u),
                (cx + half_core * u, cy + half_core * u),
                (cx - half_core * u, cy + half_core * u),
            ],
        )];
        if options.rotation == RotationMode::Auto {
            for (ring_idx, ring_half) in find_bullseye_ring_seeds(matrix, cx, cy, compact) {
                let max_r = ((u * (ring_half * 2.5 + 6.0)).ceil() as i32).max(12);
                let max_px = ((max_r as usize) * (max_r as usize)).min(32_768);
                if let Some(corners) =
                    trace_isolated_ring_quad(matrix, ring_idx.0, ring_idx.1, cx, cy, max_r, max_px)
                {
                    ring_refs.push((ring_half, corners));
                }
            }
        }

        let allowed_rots: &[SymbolOrientation] = if options.rotation == RotationMode::UprightOnly {
            &[SymbolOrientation::Deg0]
        } else {
            &[
                SymbolOrientation::Deg0,
                SymbolOrientation::Deg90,
                SymbolOrientation::Deg180,
                SymbolOrientation::Deg270,
            ]
        };

        let mut decoded_here = false;
        for (ring_half, ring_corners) in ring_refs {
            let c0 = half_core - ring_half;
            let c1 = half_core + ring_half;
            let Some(core_h) = PerspectiveTransform::quad_to_quad(
                [(c0, c0), (c1, c0), (c1, c1), (c0, c1)],
                ring_corners,
            ) else {
                continue;
            };
            let Some(core_grid) = matrix.sample_grid(core_size, core_size, &core_h) else {
                continue;
            };
            let core_c = (core_size / 2) as i32;
            let or = if compact { 5_i32 } else { 7_i32 };

            for &rot in allowed_rots {
                let oriented_core = core_grid.rotated(rot);
                let tl_dark =
                    usize::from(oriented_core.get((core_c - or) as u32, (core_c - or) as u32))
                        + usize::from(
                            oriented_core.get((core_c - or + 1) as u32, (core_c - or) as u32),
                        )
                        + usize::from(
                            oriented_core.get((core_c - or) as u32, (core_c - or + 1) as u32),
                        );
                let bl_dark =
                    usize::from(oriented_core.get((core_c - or) as u32, (core_c + or) as u32))
                        + usize::from(
                            oriented_core.get((core_c - or + 1) as u32, (core_c + or) as u32),
                        )
                        + usize::from(
                            oriented_core.get((core_c - or) as u32, (core_c + or - 1) as u32),
                        );
                if tl_dark < 2 || bl_dark > 1 {
                    continue;
                }
                let mode_coords = mode_message_coords(core_c, compact);
                let mode_bits: Vec<u8> = mode_coords
                    .iter()
                    .map(|&(x, y)| u8::from(oriented_core.get(x, y)))
                    .collect();
                let Some((layers, data_words)) = decode_mode_message(compact, &mode_bits) else {
                    continue;
                };
                let max_layers = if compact { 4 } else { 32 };
                if layers == 0 || layers > max_layers {
                    continue;
                }
                let sym_size = matrix_size(compact, layers);
                let half_sym = f64::from(sym_size) * 0.5;
                let s0 = half_sym - ring_half;
                let s1 = half_sym + ring_half;
                let Some(sym_h) = PerspectiveTransform::quad_to_quad(
                    [(s0, s0), (s1, s0), (s1, s1), (s0, s1)],
                    ring_corners,
                ) else {
                    continue;
                };
                let Some(sampled) = matrix.sample_grid(sym_size, sym_size, &sym_h) else {
                    continue;
                };
                let oriented_sym = sampled.rotated(rot);
                let Some(quad) =
                    quad_from_homography(&sym_h, f64::from(sym_size), f64::from(sym_size))
                else {
                    continue;
                };
                let (top_a, top_b) = match rot {
                    SymbolOrientation::Deg0 => (
                        (f64::from(quad.ul.x), f64::from(quad.ul.y)),
                        (f64::from(quad.ur.x), f64::from(quad.ur.y)),
                    ),
                    SymbolOrientation::Deg90 => (
                        (f64::from(quad.ll.x), f64::from(quad.ll.y)),
                        (f64::from(quad.ul.x), f64::from(quad.ul.y)),
                    ),
                    SymbolOrientation::Deg180 => (
                        (f64::from(quad.lr.x), f64::from(quad.lr.y)),
                        (f64::from(quad.ll.x), f64::from(quad.ll.y)),
                    ),
                    SymbolOrientation::Deg270 => (
                        (f64::from(quad.ur.x), f64::from(quad.ur.y)),
                        (f64::from(quad.lr.x), f64::from(quad.lr.y)),
                    ),
                    _ => (
                        (f64::from(quad.ul.x), f64::from(quad.ul.y)),
                        (f64::from(quad.ur.x), f64::from(quad.ur.y)),
                    ),
                };
                let sym_ori = orientation_from_top_edge(top_a, top_b);
                if options.rotation == RotationMode::UprightOnly
                    && sym_ori != SymbolOrientation::Deg0
                {
                    continue;
                }
                if let Some(decoded) =
                    decode_aztec_grid(&oriented_sym, compact, layers, data_words, quad, sym_ori)
                {
                    results.push(decoded);
                    decoded_here = true;
                    break;
                }
            }
            if decoded_here {
                break;
            }
        }
        if results.len() >= options.max_results {
            break;
        }
    }
    Ok(results)
}

/// Finds seed dark pixels on the isolated inner square rings of an Aztec bullseye around `(cx, cy)`:
/// ring radius 4 (`[-4.5, +4.5]^2`, Full-Range only) and ring radius 2 (`[-2.5, +2.5]^2`, both).
fn find_bullseye_ring_seeds(
    matrix: &BitMatrix,
    cx: f64,
    cy: f64,
    compact: bool,
) -> Vec<((i32, i32), f64)> {
    let mut seeds = Vec::with_capacity(2);
    let y = cy.round() as i32;
    let mut x = cx.round() as i32;
    let w = matrix.width as i32;
    // Walk right out of center dark dot (r=0), across light ring (r=1), into dark ring (r=2).
    while x < w && matrix.get_i32(x, y) {
        x += 1;
    }
    while x < w && !matrix.get_i32(x, y) {
        x += 1;
    }
    if x < w && matrix.get_i32(x, y) {
        let r2_seed = (x, y);
        if !compact {
            // Walk across r=2 dark ring and r=3 light ring into isolated r=4 dark ring.
            while x < w && matrix.get_i32(x, y) {
                x += 1;
            }
            while x < w && !matrix.get_i32(x, y) {
                x += 1;
            }
            if x < w && matrix.get_i32(x, y) {
                seeds.push(((x, y), 4.5));
            }
        }
        seeds.push((r2_seed, 2.5));
    }
    seeds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::rotate_pixmap_for_test;
    use crate::{decode_pixmap, encode_bytes};

    #[test]
    fn bar12_bar13_external_aztec_flg_eci26_bitstream_vector() {
        // Published external reference bitstream for initial ECI 26 ("UTF-8") via FLG(2) '2' '6',
        // followed by Binary Shift len=2 [0xC3, 0x87] ('C' with cedilla) and L/L 'a':
        let pattern = "..... ..... .X. .X.. X... XXXXX ...X. XX....XX X....XXX XXX.. ...X.";
        let bits: Vec<u8> = pattern
            .chars()
            .filter(|&c| c == '.' || c == 'X')
            .map(|c| u8::from(c == 'X'))
            .collect();
        let (raw, text, eci) = decode_aztec_bits(&bits).expect("decode reference ECI 26 vector");
        assert_eq!(eci, Some(26));
        assert_eq!(raw, vec![0xC3, 0x87, b'a']);
        assert_eq!(text, "\u{00C7}a");
    }

    #[test]
    fn bar10_aztec_end_padding_never_forms_binary_shift_and_tolerates_raw_ones() {
        // 1. Test encoder + unstuff + decode across all 4 word sizes (6, 8, 10, 12 bits)
        //    for uppercase messages of length 1..=64 so every final-codeword remainder is hit.
        for &(layers, w_size) in &[(1_u8, 6_usize), (3, 8), (9, 10), (23, 12)] {
            assert_eq!(word_size(layers), w_size);
            for len in 1..=64_usize {
                let msg: Vec<u8> = (0..len).map(|k| b'A' + (k % 26) as u8).collect();
                let (raw_bits, end_mode) = encode_aztec_bits(&msg, None, false);
                let stuffed = stuff_bits(&raw_bits, end_mode, w_size);
                let unstuffed = unstuff_bits(&stuffed, w_size);
                let (decoded_raw, _, _) = decode_aztec_bits(&unstuffed)
                    .unwrap_or_else(|| panic!("decode failed at w_size={w_size}, len={len}"));
                assert_eq!(decoded_raw, msg, "w_size={w_size}, len={len}");

                // 2. Simulate external symbols that padded remaining bits directly with raw `1`s
                //    (forming 5..11 trailing `1`s = accidental `11111` Binary Shift).
                for extra_ones in 5..=11_usize {
                    let mut raw_one_padded = raw_bits.clone();
                    raw_one_padded.resize(raw_bits.len() + extra_ones, 1);
                    let (ext_raw, _, _) = decode_aztec_bits(&raw_one_padded).unwrap_or_else(|| {
                        panic!("external 1-padded Aztec failed for len={len}, ones={extra_ones}")
                    });
                    assert_eq!(ext_raw, msg);
                }
            }
        }
    }

    #[test]
    fn aztec_eci_gs1_and_tilted_boarding_pass_detection() {
        // BAR-13: Aztec ECI 20 (Shift-JIS) and unlabelled Latin-1 fallback round-trip.
        let eci_opts = EncodeOptions {
            eci: Some(20),
            ..Default::default()
        };
        let sjis_sym = encode_bytes(BarcodeFormat::Aztec, &[0x93, 0x5F, 0xE4, 0xAA], &eci_opts)
            .expect("encode Aztec ECI 20");
        let sjis_dec = decode_pixmap(
            &sjis_sym.to_pixmap(4).expect("pm"),
            &DecodeOptions::default(),
        )
        .expect("decode Aztec ECI 20");
        assert_eq!(sjis_dec[0].eci, Some(20));
        assert_eq!(sjis_dec[0].text, "\u{70B9}\u{8317}");

        let lat_sym = encode_bytes(
            BarcodeFormat::Aztec,
            b"Z\xfcrich",
            &EncodeOptions::default(),
        )
        .expect("encode Aztec Latin-1");
        let lat_dec = decode_pixmap(
            &lat_sym.to_pixmap(4).expect("pm"),
            &DecodeOptions::default(),
        )
        .expect("decode Aztec Latin-1");
        assert_eq!(lat_dec[0].text, "Z\u{00fc}rich");

        // BAR-16: GS1 Aztec via FLG(0).
        let gs1_opts = EncodeOptions {
            gs1: Gs1Mode::Gs1,
            ..Default::default()
        };
        let gs1_sym = crate::encode(
            BarcodeFormat::Aztec,
            "(01)09501101530003(10)AZ1(21)99",
            &gs1_opts,
        )
        .expect("encode GS1 Aztec");
        let gs1_dec = decode_pixmap(
            &gs1_sym.to_pixmap(4).expect("pm"),
            &DecodeOptions::default(),
        )
        .expect("decode GS1 Aztec");
        assert_eq!(gs1_dec[0].text, "010950110153000310AZ1\x1D2199");

        // BAR-15: Tilted (24 degree) Compact and Full-Range Aztec symbols decode in RotationMode::Auto.
        for (style, payload) in [
            (AztecStyle::Compact, "BOARDING-COMPACT-24"),
            (
                AztecStyle::FullRange,
                "BOARDING-PASS-FULL-RANGE-TILTED-24-DEGREES-OK",
            ),
        ] {
            let opts = EncodeOptions {
                aztec_style: style,
                ..Default::default()
            };
            let sym = crate::encode(BarcodeFormat::Aztec, payload, &opts).expect("encode Aztec");
            let rotated = rotate_pixmap_for_test(&sym.to_pixmap(6).expect("pm"), 24.0);
            let dec_opts = DecodeOptions {
                formats: vec![BarcodeFormat::Aztec],
                ..Default::default()
            };
            let found = decode_pixmap(&rotated, &dec_opts)
                .unwrap_or_else(|e| panic!("decode tilted {style:?} failed: {e}"));
            assert_eq!(found.len(), 1, "tilted {style:?}");
            assert_eq!(found[0].text, payload);
        }
    }
}
