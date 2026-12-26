//! Data Matrix ECC 200 (ISO/IEC 16022) encoder and decoder for all 24 square and 6 rectangular sizes.

use rupdf_core::Quad;

use crate::gf::Gf2m;
use crate::image::{
    BitMatrix, PerspectiveTransform, orientation_from_top_edge, region_outer_quad_corners,
};
use crate::rs::{gf256_decode, gf256_encode};
use crate::twod::qr::quad_from_homography;
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DataMatrixShape, DecodeOptions, DecodedBarcode,
    EncodeOptions, Gs1Mode, RotationMode, SymbolGeometry, SymbolOrientation,
};

/// ISO/IEC 16022 ECC 200 symbol geometry and block layout.
#[derive(Debug, Clone, Copy)]
struct DmSize {
    rows: u32,
    cols: u32,
    v_regions: u32,
    h_regions: u32,
    data_cw: usize,
    ec_cw: usize,
    blocks: usize,
}

impl DmSize {
    const fn data_rows(self) -> usize {
        (self.rows - 2 * self.v_regions) as usize
    }

    const fn data_cols(self) -> usize {
        (self.cols - 2 * self.h_regions) as usize
    }

    const fn is_rectangular(self) -> bool {
        self.rows != self.cols
    }

    /// Returns the number of data codewords assigned to interleaved Reed-Solomon block `block_idx`
    /// per ISO/IEC 16022 Clause 5.6.3 (for `144x144`, blocks `0..8` hold `156` data codewords and
    /// blocks `8..10` hold `155` data codewords; all other sizes divide evenly).
    const fn block_data_len(self, block_idx: usize) -> usize {
        if self.rows == 144 && self.cols == 144 {
            if block_idx < 8 { 156 } else { 155 }
        } else {
            self.data_cw / self.blocks
        }
    }
}

/// All 24 square + 6 rectangular ISO/IEC 16022 ECC 200 symbol sizes.
const DM_SIZES: [DmSize; 30] = [
    // Square sizes (24)
    DmSize {
        rows: 10,
        cols: 10,
        v_regions: 1,
        h_regions: 1,
        data_cw: 3,
        ec_cw: 5,
        blocks: 1,
    },
    DmSize {
        rows: 12,
        cols: 12,
        v_regions: 1,
        h_regions: 1,
        data_cw: 5,
        ec_cw: 7,
        blocks: 1,
    },
    DmSize {
        rows: 14,
        cols: 14,
        v_regions: 1,
        h_regions: 1,
        data_cw: 8,
        ec_cw: 10,
        blocks: 1,
    },
    DmSize {
        rows: 16,
        cols: 16,
        v_regions: 1,
        h_regions: 1,
        data_cw: 12,
        ec_cw: 12,
        blocks: 1,
    },
    DmSize {
        rows: 18,
        cols: 18,
        v_regions: 1,
        h_regions: 1,
        data_cw: 18,
        ec_cw: 14,
        blocks: 1,
    },
    DmSize {
        rows: 20,
        cols: 20,
        v_regions: 1,
        h_regions: 1,
        data_cw: 22,
        ec_cw: 18,
        blocks: 1,
    },
    DmSize {
        rows: 22,
        cols: 22,
        v_regions: 1,
        h_regions: 1,
        data_cw: 30,
        ec_cw: 20,
        blocks: 1,
    },
    DmSize {
        rows: 24,
        cols: 24,
        v_regions: 1,
        h_regions: 1,
        data_cw: 36,
        ec_cw: 24,
        blocks: 1,
    },
    DmSize {
        rows: 26,
        cols: 26,
        v_regions: 1,
        h_regions: 1,
        data_cw: 44,
        ec_cw: 28,
        blocks: 1,
    },
    DmSize {
        rows: 32,
        cols: 32,
        v_regions: 2,
        h_regions: 2,
        data_cw: 62,
        ec_cw: 36,
        blocks: 1,
    },
    DmSize {
        rows: 36,
        cols: 36,
        v_regions: 2,
        h_regions: 2,
        data_cw: 86,
        ec_cw: 42,
        blocks: 1,
    },
    DmSize {
        rows: 40,
        cols: 40,
        v_regions: 2,
        h_regions: 2,
        data_cw: 114,
        ec_cw: 48,
        blocks: 1,
    },
    DmSize {
        rows: 44,
        cols: 44,
        v_regions: 2,
        h_regions: 2,
        data_cw: 144,
        ec_cw: 56,
        blocks: 1,
    },
    DmSize {
        rows: 48,
        cols: 48,
        v_regions: 2,
        h_regions: 2,
        data_cw: 174,
        ec_cw: 68,
        blocks: 1,
    },
    DmSize {
        rows: 52,
        cols: 52,
        v_regions: 2,
        h_regions: 2,
        data_cw: 204,
        ec_cw: 84,
        blocks: 2,
    },
    DmSize {
        rows: 64,
        cols: 64,
        v_regions: 4,
        h_regions: 4,
        data_cw: 280,
        ec_cw: 112,
        blocks: 2,
    },
    DmSize {
        rows: 72,
        cols: 72,
        v_regions: 4,
        h_regions: 4,
        data_cw: 368,
        ec_cw: 144,
        blocks: 4,
    },
    DmSize {
        rows: 80,
        cols: 80,
        v_regions: 4,
        h_regions: 4,
        data_cw: 456,
        ec_cw: 192,
        blocks: 4,
    },
    DmSize {
        rows: 88,
        cols: 88,
        v_regions: 4,
        h_regions: 4,
        data_cw: 576,
        ec_cw: 224,
        blocks: 4,
    },
    DmSize {
        rows: 96,
        cols: 96,
        v_regions: 4,
        h_regions: 4,
        data_cw: 696,
        ec_cw: 272,
        blocks: 4,
    },
    DmSize {
        rows: 104,
        cols: 104,
        v_regions: 4,
        h_regions: 4,
        data_cw: 816,
        ec_cw: 336,
        blocks: 6,
    },
    DmSize {
        rows: 120,
        cols: 120,
        v_regions: 6,
        h_regions: 6,
        data_cw: 1050,
        ec_cw: 408,
        blocks: 6,
    },
    DmSize {
        rows: 132,
        cols: 132,
        v_regions: 6,
        h_regions: 6,
        data_cw: 1304,
        ec_cw: 496,
        blocks: 8,
    },
    DmSize {
        rows: 144,
        cols: 144,
        v_regions: 6,
        h_regions: 6,
        data_cw: 1558,
        ec_cw: 620,
        blocks: 10,
    },
    // Rectangular sizes (6)
    DmSize {
        rows: 8,
        cols: 18,
        v_regions: 1,
        h_regions: 1,
        data_cw: 5,
        ec_cw: 7,
        blocks: 1,
    },
    DmSize {
        rows: 8,
        cols: 32,
        v_regions: 1,
        h_regions: 2,
        data_cw: 10,
        ec_cw: 11,
        blocks: 1,
    },
    DmSize {
        rows: 12,
        cols: 26,
        v_regions: 1,
        h_regions: 1,
        data_cw: 16,
        ec_cw: 14,
        blocks: 1,
    },
    DmSize {
        rows: 12,
        cols: 36,
        v_regions: 1,
        h_regions: 2,
        data_cw: 22,
        ec_cw: 18,
        blocks: 1,
    },
    DmSize {
        rows: 16,
        cols: 36,
        v_regions: 1,
        h_regions: 2,
        data_cw: 32,
        ec_cw: 24,
        blocks: 1,
    },
    DmSize {
        rows: 16,
        cols: 48,
        v_regions: 1,
        h_regions: 2,
        data_cw: 49,
        ec_cw: 28,
        blocks: 1,
    },
];

// ---------------------------------------------------------------------------
// Data Matrix Encodation (ASCII, C40, Base256, ECI)
// ---------------------------------------------------------------------------

/// 255-state randomization for Base256 codewords (ISO/IEC 16022 Clause 5.2.9).
#[inline]
const fn randomize_255(value: u8, pos_1based: usize) -> u8 {
    let pseudo = ((149 * pos_1based) % 255) + 1;
    let sum = (value as usize) + pseudo;
    if sum <= 255 {
        sum as u8
    } else {
        (sum - 256) as u8
    }
}

#[inline]
const fn unrandomize_255(value: u8, pos_1based: usize) -> u8 {
    let pseudo = ((149 * pos_1based) % 255) + 1;
    let diff = (value as isize) - (pseudo as isize);
    if diff >= 0 {
        diff as u8
    } else {
        (diff + 256) as u8
    }
}

/// 253-state pad randomization (ISO/IEC 16022 Clause 5.2.3).
#[inline]
const fn randomize_pad_253(pos_1based: usize) -> u8 {
    let pseudo = ((149 * pos_1based) % 253) + 1;
    let sum = 129 + pseudo;
    if sum <= 254 {
        sum as u8
    } else {
        (sum - 254) as u8
    }
}

/// Encodes in ASCII mode (with double-digit pairs 130..=229, upper-shift 235, and optional GS1 FNC1 232).
fn encode_ascii(payload: &[u8], eci: Option<u32>, gs1: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    if gs1 {
        out.push(232); // Leading FNC1 in first codeword position (GS1 DataMatrix).
    }
    if let Some(val) = eci {
        out.push(241);
        if val <= 126 {
            out.push((val + 1) as u8);
        } else if val <= 16_382 {
            out.push(((val - 127) / 254 + 128) as u8);
            out.push(((val - 127) % 254 + 1) as u8);
        } else {
            out.push(((val - 16_383) / 64_516 + 192) as u8);
            out.push((((val - 16_383) / 254) % 254 + 1) as u8);
            out.push(((val - 16_383) % 254 + 1) as u8);
        }
    }
    let mut i = 0;
    while i < payload.len() {
        let b = payload[i];
        if gs1 && b == 0x1D {
            out.push(232); // GS1 field separator FNC1.
            i += 1;
        } else if i + 1 < payload.len() && b.is_ascii_digit() && payload[i + 1].is_ascii_digit() {
            let pair = (b - b'0') * 10 + (payload[i + 1] - b'0');
            out.push(pair + 130);
            i += 2;
        } else if b < 128 {
            out.push(b + 1);
            i += 1;
        } else {
            out.push(235); // Upper shift (+128)
            out.push((b - 128) + 1);
            i += 1;
        }
    }
    out
}

/// Encodes in C40 mode for uppercase alphanumeric payloads when shorter than ASCII.
fn encode_c40(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() < 3 {
        return None;
    }
    let mut vals = Vec::with_capacity(payload.len());
    for &b in payload {
        match b {
            b' ' => vals.push(3_u16),
            b'0'..=b'9' => vals.push(u16::from(b - b'0') + 4),
            b'A'..=b'Z' => vals.push(u16::from(b - b'A') + 14),
            _ => return None,
        }
    }
    let mut out = vec![230_u8]; // Latch to C40
    let mut i = 0;
    while i + 3 <= vals.len() {
        let v = 1600 * vals[i] + 40 * vals[i + 1] + vals[i + 2] + 1;
        out.push((v / 256) as u8);
        out.push((v % 256) as u8);
        i += 3;
    }
    out.push(254); // Unlatch to ASCII
    while i < payload.len() {
        out.push(payload[i] + 1);
        i += 1;
    }
    Some(out)
}

/// Encodes binary payloads in Base256 mode (`231` latch + length + randomized bytes).
fn encode_base256(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.push(231); // Latch Base256
    if payload.len() < 250 {
        let pos = out.len() + 1;
        out.push(randomize_255(payload.len() as u8, pos));
    } else {
        let len = payload.len();
        let hi = (len / 250) as u8 + 249;
        let lo = (len % 250) as u8;
        let p1 = out.len() + 1;
        out.push(randomize_255(hi, p1));
        let p2 = out.len() + 1;
        out.push(randomize_255(lo, p2));
    }
    for &b in payload {
        let pos = out.len() + 1;
        out.push(randomize_255(b, pos));
    }
    out
}

/// Decodes Data Matrix ECC 200 codewords (ASCII, C40, Text, X12, EDIFACT, Base256, ECI, FNC1, Macro).
fn decode_dm_codewords(cw: &[u8]) -> Option<(Vec<u8>, String, Option<u32>)> {
    let mut raw_out = Vec::new();
    let mut seg_buf = Vec::new();
    let mut text_out = String::new();
    let mut active_eci = None;
    let mut last_eci = None;
    let mut i = 0_usize;
    let mut upper_shift = false;
    let mut gs1_started = false;
    let mut macro_trailer = false;

    let flush_seg = |seg: &mut Vec<u8>, raw: &mut Vec<u8>, txt: &mut String, eci: Option<u32>| {
        if !seg.is_empty() {
            txt.push_str(&crate::eci::decode_bytes(seg, eci));
            raw.extend_from_slice(seg);
            seg.clear();
        }
    };

    while i < cw.len() {
        let code = cw[i];
        i += 1;
        if code == 129 {
            // Pad codeword ends data stream.
            if upper_shift {
                return None;
            }
            break;
        }
        if upper_shift && !(1..=128).contains(&code) {
            return None;
        }
        match code {
            1..=128 => {
                let mut val = code - 1;
                if upper_shift {
                    val = val.wrapping_add(128);
                    upper_shift = false;
                }
                seg_buf.push(val);
            }
            130..=229 => {
                let pair = code - 130;
                seg_buf.push(b'0' + pair / 10);
                seg_buf.push(b'0' + pair % 10);
            }
            230 => {
                // C40 mode
                decode_c40_or_text(cw, &mut i, &mut seg_buf, false)?;
            }
            231 => {
                // Base256 mode
                let first_pos = i + 1;
                let d1 = unrandomize_255(*cw.get(i)?, first_pos);
                i += 1;
                let len = if d1 == 0 {
                    cw.len() - i
                } else if d1 < 250 {
                    usize::from(d1)
                } else {
                    let second_pos = i + 1;
                    let d2 = unrandomize_255(*cw.get(i)?, second_pos);
                    i += 1;
                    250 * (usize::from(d1) - 249) + usize::from(d2)
                };
                for _ in 0..len {
                    let pos = i + 1;
                    let raw = *cw.get(i)?;
                    i += 1;
                    seg_buf.push(unrandomize_255(raw, pos));
                }
            }
            232 => {
                // FNC1: leading FNC1 signals GS1 format; subsequent FNC1 is ASCII 0x1D separator.
                if raw_out.is_empty() && seg_buf.is_empty() && !gs1_started {
                    gs1_started = true;
                } else {
                    seg_buf.push(0x1D);
                }
            }
            233 => {
                // Structured Append: 3 metadata codewords (symbol sequence + 2 file ID bytes).
                if i + 3 > cw.len() {
                    return None;
                }
                i += 3;
            }
            234 => {
                // Reader Programming flag.
            }
            235 => {
                upper_shift = true;
            }
            236 => {
                // 05 Macro
                seg_buf.extend_from_slice(b"[)>\x1E05\x1D");
                macro_trailer = true;
            }
            237 => {
                // 06 Macro
                seg_buf.extend_from_slice(b"[)>\x1E06\x1D");
                macro_trailer = true;
            }
            238 => {
                // ANSI X12 mode (ISO/IEC 16022 Clause 5.2.7)
                decode_x12(cw, &mut i, &mut seg_buf)?;
            }
            239 => {
                // Text mode
                decode_c40_or_text(cw, &mut i, &mut seg_buf, true)?;
            }
            240 => {
                // EDIFACT mode (ISO/IEC 16022 Clause 5.2.8)
                decode_edifact(cw, &mut i, &mut seg_buf)?;
            }
            241 => {
                // ECI (ISO/IEC 16022 Clause 5.2.4.8)
                flush_seg(&mut seg_buf, &mut raw_out, &mut text_out, active_eci);
                let b1 = u32::from(*cw.get(i)?);
                i += 1;
                if b1 == 0 {
                    return None;
                }
                let val = if b1 <= 127 {
                    b1 - 1
                } else if b1 <= 191 {
                    let b2 = u32::from(*cw.get(i)?);
                    if b2 == 0 || b2 > 254 {
                        return None;
                    }
                    i += 1;
                    (b1 - 128) * 254 + (b2 - 1) + 127
                } else if b1 <= 207 {
                    let b2 = u32::from(*cw.get(i)?);
                    let b3 = u32::from(*cw.get(i + 1)?);
                    if b2 == 0 || b2 > 254 || b3 == 0 || b3 > 254 {
                        return None;
                    }
                    i += 2;
                    let v = (b1 - 192) * 64_516 + (b2 - 1) * 254 + (b3 - 1) + 16_383;
                    if v > 999_999 {
                        return None;
                    }
                    v
                } else {
                    return None;
                };
                active_eci = Some(val);
                last_eci = Some(val);
            }
            254 => {}
            _ => return None,
        }
    }
    if upper_shift {
        return None;
    }
    if macro_trailer {
        seg_buf.extend_from_slice(b"\x1E\x04");
    }
    flush_seg(&mut seg_buf, &mut raw_out, &mut text_out, active_eci);
    Some((raw_out, text_out, last_eci))
}

fn decode_c40_or_text(cw: &[u8], i: &mut usize, out: &mut Vec<u8>, is_text: bool) -> Option<()> {
    const SHIFT2: &[u8; 27] = b"!\"#$%&'()*+,-./:;<=>?@[\\]^_";
    let mut shift = 0_u8;
    let mut upper = false;
    while *i < cw.len() {
        let b1 = cw[*i];
        if b1 == 254 {
            *i += 1;
            return Some(());
        }
        let Some(&b2) = cw.get(*i + 1) else {
            break;
        };
        *i += 2;
        let full = u16::from(b1) * 256 + u16::from(b2);
        if full == 0 || full > 64_000 {
            return None;
        }
        let v = full - 1;
        let c0 = (v / 1600) as u8;
        let c1 = ((v / 40) % 40) as u8;
        let c2 = (v % 40) as u8;
        for c in [c0, c1, c2] {
            let emitted = match shift {
                0 => match c {
                    0 => {
                        shift = 1;
                        None
                    }
                    1 => {
                        shift = 2;
                        None
                    }
                    2 => {
                        shift = 3;
                        None
                    }
                    3 => Some(b' '),
                    4..=13 => Some(b'0' + (c - 4)),
                    14..=39 => {
                        let base = if is_text { b'a' } else { b'A' };
                        Some(base + (c - 14))
                    }
                    _ => None,
                },
                1 => {
                    shift = 0;
                    Some(c)
                }
                2 => {
                    shift = 0;
                    if c == 30 {
                        upper = true;
                        None
                    } else {
                        SHIFT2.get(usize::from(c)).copied()
                    }
                }
                _ => {
                    shift = 0;
                    if is_text {
                        Some(match c {
                            0 => b'`',
                            1..=26 => b'A' + (c - 1),
                            27..=31 => b'{' + (c - 27),
                            _ => 127,
                        })
                    } else {
                        Some(c + 96)
                    }
                }
            };
            if let Some(mut byte) = emitted {
                if upper {
                    byte = byte.wrapping_add(128);
                    upper = false;
                }
                out.push(byte);
            }
        }
    }
    Some(())
}

/// Decodes an ANSI X12 segment (`238` latch) per ISO/IEC 16022 Clause 5.2.7.
fn decode_x12(cw: &[u8], i: &mut usize, out: &mut Vec<u8>) -> Option<()> {
    while *i < cw.len() {
        let b1 = cw[*i];
        if b1 == 254 {
            *i += 1;
            return Some(());
        }
        // Single remaining codeword at end of symbol implicitly unlatches to ASCII.
        let Some(&b2) = cw.get(*i + 1) else {
            break;
        };
        *i += 2;
        let full = u16::from(b1) * 256 + u16::from(b2);
        if full == 0 || full > 64_000 {
            return None;
        }
        let v = full - 1;
        let c0 = (v / 1600) as u8;
        let c1 = ((v / 40) % 40) as u8;
        let c2 = (v % 40) as u8;
        for c in [c0, c1, c2] {
            let byte = match c {
                0 => b'\r',
                1 => b'*',
                2 => b'>',
                3 => b' ',
                4..=13 => b'0' + (c - 4),
                14..=39 => b'A' + (c - 14),
                _ => return None,
            };
            out.push(byte);
        }
    }
    Some(())
}

/// Decodes an EDIFACT segment (`240` latch) per ISO/IEC 16022 Clause 5.2.8.
fn decode_edifact(cw: &[u8], i: &mut usize, out: &mut Vec<u8>) -> Option<()> {
    while *i < cw.len() {
        // Per ISO/IEC 16022 Clause 5.2.8.2, if 2 or fewer codewords remain at a triplet boundary,
        // they are encoded directly in ASCII mode without an unlatch character.
        if cw.len() - *i <= 2 {
            return Some(());
        }
        let b0 = u32::from(cw[*i]);
        let b1 = u32::from(cw[*i + 1]);
        let b2 = u32::from(cw[*i + 2]);
        let packed = (b0 << 16) | (b1 << 8) | b2;
        let vals = [
            ((packed >> 18) & 0x3F) as u8,
            ((packed >> 12) & 0x3F) as u8,
            ((packed >> 6) & 0x3F) as u8,
            (packed & 0x3F) as u8,
        ];
        for (k, &v) in vals.iter().enumerate() {
            if v == 31 {
                // Unlatch to ASCII, advancing past only the byte(s) consumed so far.
                let bytes_used = match k {
                    0 => 1,
                    1 => 2,
                    _ => 3,
                };
                *i += bytes_used;
                return Some(());
            }
            out.push(if v < 32 { v + 64 } else { v });
        }
        *i += 3;
    }
    Some(())
}

// ---------------------------------------------------------------------------
// ISO/IEC 16022 Annex F Utah Module Placement
// ---------------------------------------------------------------------------

/// Computes the exact `(row, col)` coordinates of each of the 8 bits (MSB to LSB) of every
/// codeword in a `nrows × ncols` data-region matrix per ISO/IEC 16022 Annex F, together with
/// a flag indicating whether the bottom-right 2×2 corner remained unvisited and must receive
/// the fixed corner pattern.
fn utah_placement_map(nrows: usize, ncols: usize) -> (Vec<[(usize, usize); 8]>, bool) {
    let mut visited = vec![false; nrows * ncols];
    let mut map = Vec::with_capacity((nrows * ncols) / 8);

    let wrap = |r: isize, c: isize| -> (usize, usize) {
        let mut rr = r;
        let mut cc = c;
        if rr < 0 {
            rr += nrows as isize;
            cc += 4 - ((nrows as isize + 4) % 8);
        }
        if cc < 0 {
            cc += ncols as isize;
            rr += 4 - ((ncols as isize + 4) % 8);
        }
        if rr >= nrows as isize {
            rr -= nrows as isize;
        }
        ((rr as usize) % nrows, (cc as usize) % ncols)
    };

    let record =
        |visited: &mut [bool], map: &mut Vec<[(usize, usize); 8]>, coords: [(isize, isize); 8]| {
            let mut out = [(0_usize, 0_usize); 8];
            for (k, &(r, c)) in coords.iter().enumerate() {
                let (wr, wc) = wrap(r, c);
                visited[wr * ncols + wc] = true;
                out[k] = (wr, wc);
            }
            map.push(out);
        };

    let mut row = 4_isize;
    let mut col = 0_isize;
    let nr = nrows as isize;
    let nc = ncols as isize;

    loop {
        if row == nr && col == 0 {
            record(
                &mut visited,
                &mut map,
                [
                    (nr - 1, 0),
                    (nr - 1, 1),
                    (nr - 1, 2),
                    (0, nc - 2),
                    (0, nc - 1),
                    (1, nc - 1),
                    (2, nc - 1),
                    (3, nc - 1),
                ],
            );
        } else if row == nr - 2 && col == 0 && nc % 4 != 0 {
            record(
                &mut visited,
                &mut map,
                [
                    (nr - 3, 0),
                    (nr - 2, 0),
                    (nr - 1, 0),
                    (0, nc - 4),
                    (0, nc - 3),
                    (0, nc - 2),
                    (0, nc - 1),
                    (1, nc - 1),
                ],
            );
        } else if row == nr - 2 && col == 0 && nc % 8 == 4 {
            record(
                &mut visited,
                &mut map,
                [
                    (nr - 3, 0),
                    (nr - 2, 0),
                    (nr - 1, 0),
                    (0, nc - 2),
                    (0, nc - 1),
                    (1, nc - 1),
                    (2, nc - 1),
                    (3, nc - 1),
                ],
            );
        } else if row == nr + 4 && col == 2 && nc % 8 == 0 {
            record(
                &mut visited,
                &mut map,
                [
                    (nr - 1, 0),
                    (nr - 1, nc - 1),
                    (0, nc - 3),
                    (0, nc - 2),
                    (0, nc - 1),
                    (1, nc - 3),
                    (1, nc - 2),
                    (1, nc - 1),
                ],
            );
        }

        // Sweep upward-right.
        while row >= 0 && col < nc {
            if row < nr && col >= 0 && !visited[(row as usize) * ncols + (col as usize)] {
                record(
                    &mut visited,
                    &mut map,
                    [
                        (row - 2, col - 2),
                        (row - 2, col - 1),
                        (row - 1, col - 2),
                        (row - 1, col - 1),
                        (row - 1, col),
                        (row, col - 2),
                        (row, col - 1),
                        (row, col),
                    ],
                );
            }
            row -= 2;
            col += 2;
        }
        row += 1;
        col += 3;

        // Sweep downward-left.
        while row < nr && col >= 0 {
            if row >= 0 && col < nc && !visited[(row as usize) * ncols + (col as usize)] {
                record(
                    &mut visited,
                    &mut map,
                    [
                        (row - 2, col - 2),
                        (row - 2, col - 1),
                        (row - 1, col - 2),
                        (row - 1, col - 1),
                        (row - 1, col),
                        (row, col - 2),
                        (row, col - 1),
                        (row, col),
                    ],
                );
            }
            row += 2;
            col -= 2;
        }
        row += 3;
        col += 1;

        if row >= nr && col >= nc {
            break;
        }
    }
    let corner_unvisited = !visited[nrows * ncols - 1];
    (map, corner_unvisited)
}

/// Encodes `payload` into a Data Matrix ECC 200 symbol (square or rectangular).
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
        crate::gs1::prepare_gs1_bytes(BarcodeFormat::DataMatrix, payload)?
    } else {
        payload.to_vec()
    };

    let ascii_cw = encode_ascii(&effective, options.eci, gs1);
    let mut best_cw = ascii_cw;
    if options.eci.is_none() && !gs1 {
        if let Some(c40_cw) = encode_c40(&effective)
            && c40_cw.len() < best_cw.len()
        {
            best_cw = c40_cw;
        }
        let b256_cw = encode_base256(&effective);
        if b256_cw.len() < best_cw.len() {
            best_cw = b256_cw;
        }
    }

    let size = DM_SIZES
        .iter()
        .copied()
        .filter(|s| match options.data_matrix_shape {
            DataMatrixShape::Auto | DataMatrixShape::Square => !s.is_rectangular(),
            DataMatrixShape::Rectangular => s.is_rectangular(),
        })
        .find(|s| s.data_cw >= best_cw.len())
        .or_else(|| {
            DM_SIZES
                .iter()
                .copied()
                .find(|s| s.data_cw >= best_cw.len())
        })
        .ok_or_else(|| {
            BarcodeError::capacity(
                BarcodeFormat::DataMatrix,
                "payload exceeds Data Matrix 144x144 capacity (1558 codewords)",
            )
        })?;

    // Pad remaining data codewords with 129 + 253-state randomized pads.
    let mut data_cw = best_cw;
    if data_cw.len() < size.data_cw {
        data_cw.push(129);
        while data_cw.len() < size.data_cw {
            let pos = data_cw.len() + 1;
            data_cw.push(randomize_pad_253(pos));
        }
    }

    // Interleaved Reed-Solomon over GF(256) poly 0x12D, fcr = 1.
    let field = Gf2m::dm_256();
    let blocks = size.blocks;
    let ec_per_block = size.ec_cw / blocks;
    let mut all_cw = vec![0_u8; size.data_cw + size.ec_cw];
    all_cw[..size.data_cw].copy_from_slice(&data_cw);

    for b in 0..blocks {
        // ISO/IEC 16022 Clause 5.6.3: for 144x144 (10 blocks), bytes 0..155 are interleaved across
        // all 10 blocks and byte 155 is placed into blocks 0..8 only (8*156 + 2*155 = 1,558).
        let expected_len = size.block_data_len(b);
        let mut blk_data = Vec::with_capacity(expected_len);
        for i in 0..expected_len {
            blk_data.push(data_cw[i * blocks + b]);
        }
        let ec = gf256_encode(&field, &blk_data, ec_per_block);
        for (j, &e) in ec.iter().enumerate() {
            all_cw[size.data_cw + j * blocks + b] = e;
        }
    }

    // Place codewords into data region via Utah algorithm.
    let dr = size.data_rows();
    let dc = size.data_cols();
    let mut data_mat = vec![0_u8; dr * dc];
    let (map, corner_unvisited) = utah_placement_map(dr, dc);
    for (cw_idx, coords) in map.iter().enumerate() {
        let byte = all_cw.get(cw_idx).copied().unwrap_or(0);
        for (bit_i, &(r, c)) in coords.iter().enumerate() {
            data_mat[r * dc + c] = (byte >> (7 - bit_i)) & 1;
        }
    }
    // ISO/IEC 16022 Annex F fixed corner pattern ONLY when bottom-right 2x2 is left uncovered.
    if corner_unvisited {
        data_mat[(dr - 1) * dc + (dc - 1)] = 1;
        data_mat[(dr - 2) * dc + (dc - 2)] = 1;
        data_mat[(dr - 1) * dc + (dc - 2)] = 0;
        data_mat[(dr - 2) * dc + (dc - 1)] = 0;
    }

    // Assemble full matrix with finder (solid left/bottom) and timing (alternating top/right) borders.
    let mut grid = BitMatrix::new(size.cols, size.rows);
    let reg_h = size.rows / size.v_regions;
    let reg_w = size.cols / size.h_regions;
    for vr in 0..size.v_regions {
        for hr in 0..size.h_regions {
            let y0 = vr * reg_h;
            let x0 = hr * reg_w;
            for x in 0..reg_w {
                grid.set(x0 + x, y0, x % 2 == 0); // top alternating timing
                grid.set(x0 + x, y0 + reg_h - 1, true); // bottom solid L-finder
            }
            for y in 0..reg_h {
                grid.set(x0, y0 + y, true); // left solid L-finder
                grid.set(x0 + reg_w - 1, y0 + y, (reg_h - 1 - y) % 2 == 0); // right alternating timing
            }
            // Copy interior data modules.
            let dr_off = (vr * (reg_h - 2)) as usize;
            let dc_off = (hr * (reg_w - 2)) as usize;
            for dy in 0..(reg_h - 2) {
                for dx in 0..(reg_w - 2) {
                    let dark = data_mat[(dr_off + dy as usize) * dc + (dc_off + dx as usize)] != 0;
                    grid.set(x0 + 1 + dx, y0 + 1 + dy, dark);
                }
            }
        }
    }

    let hri = String::from_utf8_lossy(payload).into_owned();
    BarcodeSymbol::new(
        BarcodeFormat::DataMatrix,
        size.cols,
        size.rows,
        SymbolGeometry::SquareModules,
        grid.bits,
        hri,
        None,
        Some(format!("{}x{}", size.rows, size.cols)),
        options,
    )
}

/// Decodes a sampled Data Matrix grid matching one of the 30 ISO/IEC 16022 ECC 200 sizes.
fn decode_dm_grid(
    grid: &BitMatrix,
    size: DmSize,
    quad: Quad,
    orientation: SymbolOrientation,
) -> Option<DecodedBarcode> {
    if grid.width != size.cols || grid.height != size.rows {
        return None;
    }
    // Verify solid L-finder (left col and bottom row) and top/right alternating timing tracks.
    let mut border_errors = 0_usize;
    let max_border_err = ((size.rows + size.cols) as usize / 8).max(2);
    for x in 0..size.cols {
        if !grid.get(x, size.rows - 1) {
            border_errors += 1;
        }
        if grid.get(x, 0) != (x % 2 == 0) {
            border_errors += 1;
        }
    }
    for y in 0..size.rows {
        if !grid.get(0, y) {
            border_errors += 1;
        }
        if grid.get(size.cols - 1, y) != ((size.rows - 1 - y) % 2 == 0) {
            border_errors += 1;
        }
    }
    if border_errors > max_border_err {
        return None;
    }

    // Extract interior data region modules.
    let reg_h = size.rows / size.v_regions;
    let reg_w = size.cols / size.h_regions;
    let dr = size.data_rows();
    let dc = size.data_cols();
    let mut data_mat = vec![0_u8; dr * dc];
    for vr in 0..size.v_regions {
        for hr in 0..size.h_regions {
            let y0 = vr * reg_h;
            let x0 = hr * reg_w;
            let dr_off = (vr * (reg_h - 2)) as usize;
            let dc_off = (hr * (reg_w - 2)) as usize;
            for dy in 0..(reg_h - 2) {
                for dx in 0..(reg_w - 2) {
                    data_mat[(dr_off + dy as usize) * dc + (dc_off + dx as usize)] =
                        u8::from(grid.get(x0 + 1 + dx, y0 + 1 + dy));
                }
            }
        }
    }

    // Reverse Utah placement into interleaved codewords.
    let (map, _) = utah_placement_map(dr, dc);
    let total_cw = size.data_cw + size.ec_cw;
    if map.len() < total_cw {
        return None;
    }
    let mut all_cw = vec![0_u8; total_cw];
    for (cw_idx, coords) in map.iter().take(total_cw).enumerate() {
        let mut byte = 0_u8;
        for (bit_i, &(r, c)) in coords.iter().enumerate() {
            byte |= data_mat[r * dc + c] << (7 - bit_i);
        }
        all_cw[cw_idx] = byte;
    }

    // De-interleave blocks and RS decode over GF(256) poly 0x12D, fcr = 1.
    // For 144x144 (10 blocks: 8 of 156 data cw + 2 of 155 data cw), try standard ISO/IEC 16022
    // EC interleave first, then fall back to the historical +2/+8 shifted 144x144 EC layout.
    let field = Gf2m::dm_256();
    let is_144 = size.rows == 144 && size.cols == 144;
    let (corrected_data, errors_corrected) = deinterleave_and_rs_decode(&field, &all_cw, size, 0)
        .or_else(|| {
        if is_144 {
            deinterleave_and_rs_decode(&field, &all_cw, size, 2)
        } else {
            None
        }
    })?;

    let (raw_bytes, text, eci) = decode_dm_codewords(&corrected_data)?;
    Some(DecodedBarcode {
        format: BarcodeFormat::DataMatrix,
        text,
        raw_bytes,
        quad,
        orientation,
        ecc_level: None,
        version: Some(format!("{}x{}", size.rows, size.cols)),
        eci,
        addon: None,
        errors_corrected,
    })
}

fn deinterleave_and_rs_decode(
    field: &Gf2m,
    all_cw: &[u8],
    size: DmSize,
    ec_block_shift: usize,
) -> Option<(Vec<u8>, usize)> {
    let blocks = size.blocks;
    let ec_per_block = size.ec_cw / blocks;
    let mut corrected_data = vec![0_u8; size.data_cw];
    let mut errors_corrected = 0_usize;

    for b in 0..blocks {
        let dlen = size.block_data_len(b);
        let mut blk = Vec::with_capacity(dlen + ec_per_block);
        for i in 0..dlen {
            blk.push(all_cw[i * blocks + b]);
        }
        let ec_slot = (b + ec_block_shift) % blocks;
        for j in 0..ec_per_block {
            blk.push(all_cw[size.data_cw + j * blocks + ec_slot]);
        }
        errors_corrected += gf256_decode(field, &mut blk, ec_per_block).ok()?;
        for (i, &byte) in blk[..dlen].iter().enumerate() {
            corrected_data[i * blocks + b] = byte;
        }
    }
    Some((corrected_data, errors_corrected))
}

/// Detects and decodes Data Matrix ECC 200 symbols by locating dark bounding regions with
/// solid L-finders (left + bottom) and alternating top/right timing borders.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    let mut results = Vec::new();
    let regions = matrix.candidate_regions(&options.cancel)?;
    let mut boxes: Vec<(u32, u32, u32, u32)> = Vec::new();

    // Always include tight dark bounding box of the whole image first.
    if let Some(bb) = tight_dark_bounds(matrix, 0, 0, matrix.width, matrix.height) {
        boxes.push(bb);
    }
    for r in regions {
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
        if bw < 8 || bh < 8 {
            continue;
        }
        // Estimate horizontal timing transitions along top row and vertical transitions along right col.
        let top_transitions = count_transitions_horiz(matrix, x0, x1, y0 + (bh / 40).min(1));
        let right_transitions = count_transitions_vert(matrix, y0, y1, x1 - 1 - (bw / 40).min(1));
        let aspect = (bw as f64) / (bh as f64);

        let mut tried = false;
        for &sz in &DM_SIZES {
            let sym_aspect = f64::from(sz.cols) / f64::from(sz.rows);
            if (aspect - sym_aspect).abs() > sym_aspect * 0.28 {
                continue;
            }
            // Quick transition count filter (timing border has ~cols-1 transitions across top).
            let exp_top = sz.cols.saturating_sub(1);
            let exp_right = sz.rows.saturating_sub(1);
            if top_transitions + 6 < exp_top / 2 || right_transitions + 6 < exp_right / 2 {
                continue;
            }
            let Some(h) = PerspectiveTransform::quad_to_quad(
                [
                    (0.0, 0.0),
                    (f64::from(sz.cols), 0.0),
                    (f64::from(sz.cols), f64::from(sz.rows)),
                    (0.0, f64::from(sz.rows)),
                ],
                [
                    (f64::from(x0), f64::from(y0)),
                    (f64::from(x1), f64::from(y0)),
                    (f64::from(x1), f64::from(y1)),
                    (f64::from(x0), f64::from(y1)),
                ],
            ) else {
                continue;
            };
            let Some(grid) = matrix.sample_grid(sz.cols, sz.rows, &h) else {
                continue;
            };
            let Some(quad) = quad_from_homography(&h, f64::from(sz.cols), f64::from(sz.rows))
            else {
                continue;
            };
            if let Some(decoded) = decode_dm_grid(&grid, sz, quad, SymbolOrientation::Deg0) {
                results.push(decoded);
                tried = true;
                break;
            }
        }
        // Fallback (RotationMode::Auto): fit convex-hull outer quadrilateral corners to handle
        // skewed, perspective-tilted, or non-cardinally rotated Data Matrix symbols.
        if !tried
            && options.rotation == RotationMode::Auto
            && let Some(corners) = region_outer_quad_corners(matrix, x0, y0, x1, y1)
        {
            'skew: for rot_idx in 0..4_usize {
                let c0 = corners[rot_idx];
                let c1 = corners[(rot_idx + 1) % 4];
                let c2 = corners[(rot_idx + 2) % 4];
                let c3 = corners[(rot_idx + 3) % 4];
                let top_len = (c1.0 - c0.0).hypot(c1.1 - c0.1);
                let left_len = (c3.0 - c0.0).hypot(c3.1 - c0.1);
                if top_len < 8.0 || left_len < 8.0 {
                    continue;
                }
                let skew_aspect = top_len / left_len;
                let ori = orientation_from_top_edge(c0, c1);
                for &sz in &DM_SIZES {
                    let sym_aspect = f64::from(sz.cols) / f64::from(sz.rows);
                    if (skew_aspect - sym_aspect).abs() > sym_aspect * 0.30 {
                        continue;
                    }
                    let Some(h) = PerspectiveTransform::quad_to_quad(
                        [
                            (0.0, 0.0),
                            (f64::from(sz.cols), 0.0),
                            (f64::from(sz.cols), f64::from(sz.rows)),
                            (0.0, f64::from(sz.rows)),
                        ],
                        [c0, c1, c2, c3],
                    ) else {
                        continue;
                    };
                    let Some(grid) = matrix.sample_grid(sz.cols, sz.rows, &h) else {
                        continue;
                    };
                    let Some(quad) =
                        quad_from_homography(&h, f64::from(sz.cols), f64::from(sz.rows))
                    else {
                        continue;
                    };
                    if let Some(decoded) = decode_dm_grid(&grid, sz, quad, ori) {
                        results.push(decoded);
                        break 'skew;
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

/// Computes the tight `[x0, y0, x1, y1)` bounding box of dark pixels within a window.
fn tight_dark_bounds(
    matrix: &BitMatrix,
    rx0: u32,
    ry0: u32,
    rx1: u32,
    ry1: u32,
) -> Option<(u32, u32, u32, u32)> {
    let x_end = rx1.min(matrix.width);
    let y_end = ry1.min(matrix.height);
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0_u32;
    let mut max_y = 0_u32;
    for y in ry0..y_end {
        for x in rx0..x_end {
            if matrix.get(x, y) {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x <= max_x && min_y <= max_y {
        Some((min_x, min_y, max_x + 1, max_y + 1))
    } else {
        None
    }
}

fn count_transitions_horiz(matrix: &BitMatrix, x0: u32, x1: u32, y: u32) -> u32 {
    if x1 <= x0 + 1 || y >= matrix.height {
        return 0;
    }
    let mut prev = matrix.get(x0, y);
    let mut cnt = 0_u32;
    for x in (x0 + 1)..x1 {
        let cur = matrix.get(x, y);
        if cur != prev {
            cnt += 1;
            prev = cur;
        }
    }
    cnt
}

fn count_transitions_vert(matrix: &BitMatrix, y0: u32, y1: u32, x: u32) -> u32 {
    if y1 <= y0 + 1 || x >= matrix.width {
        return 0;
    }
    let mut prev = matrix.get(x, y0);
    let mut cnt = 0_u32;
    for y in (y0 + 1)..y1 {
        let cur = matrix.get(x, y);
        if cur != prev {
            cnt += 1;
            prev = cur;
        }
    }
    cnt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::rotate_pixmap_for_test;
    use crate::{decode_pixmap, encode_bytes};

    /// Builds a complete Data Matrix grid from raw data codewords (padded to `size.data_cw`)
    /// using an optional `ec_block_shift` (0 = ISO/IEC 16022, 2 = historical 144x144 layout).
    fn grid_from_data_codewords(
        size: DmSize,
        mut data_cw: Vec<u8>,
        ec_block_shift: usize,
    ) -> BitMatrix {
        if data_cw.len() < size.data_cw {
            data_cw.push(129);
            while data_cw.len() < size.data_cw {
                let pos = data_cw.len() + 1;
                data_cw.push(randomize_pad_253(pos));
            }
        }
        let field = Gf2m::dm_256();
        let blocks = size.blocks;
        let ec_per_block = size.ec_cw / blocks;
        let mut all_cw = vec![0_u8; size.data_cw + size.ec_cw];
        all_cw[..size.data_cw].copy_from_slice(&data_cw);
        for b in 0..blocks {
            let mut blk_data = Vec::new();
            let mut idx = b;
            while idx < size.data_cw {
                blk_data.push(data_cw[idx]);
                idx += blocks;
            }
            let ec = gf256_encode(&field, &blk_data, ec_per_block);
            let slot = (b + ec_block_shift) % blocks;
            for (j, &e) in ec.iter().enumerate() {
                all_cw[size.data_cw + j * blocks + slot] = e;
            }
        }
        let dr = size.data_rows();
        let dc = size.data_cols();
        let mut data_mat = vec![0_u8; dr * dc];
        let (map, corner_unvisited) = utah_placement_map(dr, dc);
        for (cw_idx, coords) in map.iter().enumerate() {
            let byte = all_cw[cw_idx];
            for (bit_i, &(r, c)) in coords.iter().enumerate() {
                data_mat[r * dc + c] = (byte >> (7 - bit_i)) & 1;
            }
        }
        if corner_unvisited {
            data_mat[(dr - 1) * dc + (dc - 1)] = 1;
            data_mat[(dr - 2) * dc + (dc - 2)] = 1;
        }
        let mut grid = BitMatrix::new(size.cols, size.rows);
        let reg_h = size.rows / size.v_regions;
        let reg_w = size.cols / size.h_regions;
        for vr in 0..size.v_regions {
            for hr in 0..size.h_regions {
                let y0 = vr * reg_h;
                let x0 = hr * reg_w;
                for x in 0..reg_w {
                    grid.set(x0 + x, y0, x % 2 == 0);
                    grid.set(x0 + x, y0 + reg_h - 1, true);
                }
                for y in 0..reg_h {
                    grid.set(x0, y0 + y, true);
                    grid.set(x0 + reg_w - 1, y0 + y, (reg_h - 1 - y) % 2 == 0);
                }
                let dr_off = (vr * (reg_h - 2)) as usize;
                let dc_off = (hr * (reg_w - 2)) as usize;
                for dy in 0..(reg_h - 2) {
                    for dx in 0..(reg_w - 2) {
                        let dark =
                            data_mat[(dr_off + dy as usize) * dc + (dc_off + dx as usize)] != 0;
                        grid.set(x0 + 1 + dx, y0 + 1 + dy, dark);
                    }
                }
            }
        }
        grid
    }

    #[test]
    fn all_30_datamatrix_sizes_match_bit_capacities_and_utah_bijection() {
        // BAR-08: Verify ISO/IEC 16022 Annex F placement never collides on any of the 30 sizes
        // and leaves the 2x2 fixed corner unvisited ONLY on 12x12, 16x16, 20x20, and 24x24.
        for s in DM_SIZES {
            let dr = s.data_rows();
            let dc = s.data_cols();
            let bits = dr * dc;
            let total_cw = s.data_cw + s.ec_cw;
            assert_eq!(bits / 8, total_cw, "size {}x{}", s.rows, s.cols);
            assert_eq!(s.ec_cw % s.blocks, 0, "size {}x{}", s.rows, s.cols);

            let (map, corner_unvisited) = utah_placement_map(dr, dc);
            assert_eq!(map.len(), total_cw, "size {}x{}", s.rows, s.cols);
            let mut seen = vec![0_u32; dr * dc];
            for coords in &map {
                for &(r, c) in coords {
                    assert!(r < dr && c < dc);
                    seen[r * dc + c] += 1;
                    assert_eq!(
                        seen[r * dc + c],
                        1,
                        "collision at ({r}, {c}) in {}x{}",
                        s.rows,
                        s.cols
                    );
                }
            }
            let expected_corner =
                matches!((s.rows, s.cols), (12, 12) | (16, 16) | (20, 20) | (24, 24));
            assert_eq!(
                corner_unvisited, expected_corner,
                "fixed corner flag wrong for {}x{}",
                s.rows, s.cols
            );
            let unvisited: Vec<(usize, usize)> = (0..dr)
                .flat_map(|r| (0..dc).map(move |c| (r, c)))
                .filter(|&(r, c)| seen[r * dc + c] == 0)
                .collect();
            if expected_corner {
                assert_eq!(
                    unvisited,
                    vec![
                        (dr - 2, dc - 2),
                        (dr - 2, dc - 1),
                        (dr - 1, dc - 2),
                        (dr - 1, dc - 1)
                    ]
                );
            } else {
                assert!(unvisited.is_empty(), "size {}x{}", s.rows, s.cols);
            }
        }
    }

    #[test]
    fn iso_16022_10x10_123456_external_reference_vector_has_zero_damaged_modules() {
        // Published ISO/IEC 16022 10x10 worked example for "123456":
        // Data codewords = [142, 164, 186], RS(8,3) EC codewords = [114, 25, 5, 88, 102].
        let field = Gf2m::dm_256();
        let data = [142_u8, 164, 186];
        let ec = gf256_encode(&field, &data, 5);
        assert_eq!(ec, vec![114, 25, 5, 88, 102]);

        let sym = encode(b"123456", &EncodeOptions::default()).expect("encode 10x10");
        assert_eq!((sym.width(), sym.height()), (10, 10));
        // BAR-08 regression: previously 10x10 overwrote two data modules, forcing RS repair > 0.
        let pm = sym.to_pixmap(4).expect("pixmap");
        let found = decode_pixmap(&pm, &DecodeOptions::default()).expect("decode 10x10");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "123456");
        assert_eq!(
            found[0].errors_corrected, 0,
            "10x10 writer must not damage its own data modules"
        );

        // Also check 12x12 draws the ISO fixed corner pattern at interior (dr-1, dc-1) and (dr-2, dc-2).
        let sym12 = encode(b"12345678", &EncodeOptions::default()).expect("encode 12x12");
        assert_eq!((sym12.width(), sym12.height()), (12, 12));
        // Interior (9, 9) -> grid (10, 10); interior (8, 8) -> grid (9, 9).
        assert!(sym12.module(10, 10));
        assert!(sym12.module(9, 9));
        assert!(!sym12.module(9, 10));
        assert!(!sym12.module(10, 9));
        let pm12 = sym12.to_pixmap(4).expect("pixmap 12x12");
        let found12 = decode_pixmap(&pm12, &DecodeOptions::default()).expect("decode 12x12");
        assert_eq!(found12[0].text, "12345678");
        assert_eq!(found12[0].errors_corrected, 0);
    }

    #[test]
    fn bar09_iso_16022_x12_and_edifact_external_codewords_decode_accurately() {
        // 1. ANSI X12 (latch 238): pack "AB1" (14, 15, 5) and "\r*>": (0, 1, 2), then unlatch 254 + 'Z' (91).
        let pack_x12 = |c0: u16, c1: u16, c2: u16| -> [u8; 2] {
            let v = 1600 * c0 + 40 * c1 + c2 + 1;
            [(v >> 8) as u8, (v & 0xFF) as u8]
        };
        let p1 = pack_x12(14, 15, 5); // "AB1"
        let p2 = pack_x12(0, 1, 2); // "\r*>"
        let x12_cw = vec![238, p1[0], p1[1], p2[0], p2[1], 254, b'Z' + 1];
        let grid_x12 = grid_from_data_codewords(DM_SIZES[2], x12_cw, 0); // 14x14 (8 data cw)
        let decoded_x12 = decode_dm_grid(
            &grid_x12,
            DM_SIZES[2],
            Quad::default(),
            SymbolOrientation::Deg0,
        )
        .expect("decode X12 symbol");
        assert_eq!(decoded_x12.text, "AB1\r*>Z");

        // 2. EDIFACT (latch 240): pack "EDI1" ('E'=5, 'D'=4, 'I'=9, '1'=49) into 3 bytes,
        // then 'A'=1 + unlatch 31 in 2nd 6-bit slot (2 bytes used), followed by ASCII '!' (34).
        let pack4 = |a: u32, b: u32, c: u32, d: u32| -> [u8; 3] {
            let w = (a << 18) | (b << 12) | (c << 6) | d;
            [
                ((w >> 16) & 0xFF) as u8,
                ((w >> 8) & 0xFF) as u8,
                (w & 0xFF) as u8,
            ]
        };
        let g1 = pack4(5, 4, 9, 49); // "EDI1"
        let g2 = pack4(1, 31, 0, 0); // "A" + unlatch (consumes only 2 bytes!)
        let edi_cw = vec![240, g1[0], g1[1], g1[2], g2[0], g2[1], b'!' + 1];
        let grid_edi = grid_from_data_codewords(DM_SIZES[2], edi_cw, 0);
        let decoded_edi = decode_dm_grid(
            &grid_edi,
            DM_SIZES[2],
            Quad::default(),
            SymbolOrientation::Deg0,
        )
        .expect("decode EDIFACT symbol");
        assert_eq!(decoded_edi.text, "EDI1A!");

        // 3. EDIFACT implicit end-of-symbol unlatch when <= 2 codewords remain (10x10 = 3 data cw ->
        //    12x12 = 5 data cw: [240, g1[0], g1[1], g1[2], b'?' + 1] = 5 codewords, 1 trailing ASCII).
        let edi_eof_cw = vec![240, g1[0], g1[1], g1[2], b'?' + 1];
        let grid_eof = grid_from_data_codewords(DM_SIZES[1], edi_eof_cw, 0); // 12x12 (5 data cw)
        let decoded_eof = decode_dm_grid(
            &grid_eof,
            DM_SIZES[1],
            Quad::default(),
            SymbolOrientation::Deg0,
        )
        .expect("decode EDIFACT implicit unlatch");
        assert_eq!(decoded_eof.text, "EDI1?");
    }

    #[test]
    fn datamatrix_eci_gs1_144x144_and_skew_regressions() {
        // BAR-13: ECI 20 (Shift-JIS) and unlabelled Latin-1 fallback + 3-byte ECI roundtrip.
        let eci_opts = EncodeOptions {
            eci: Some(20),
            ..Default::default()
        };
        let sjis_sym = encode_bytes(
            BarcodeFormat::DataMatrix,
            &[0x93, 0x5F, 0xE4, 0xAA],
            &eci_opts,
        )
        .expect("encode DM ECI 20");
        let sjis_pm = sjis_sym.to_pixmap(4).expect("pixmap");
        let sjis_dec = decode_pixmap(&sjis_pm, &DecodeOptions::default()).expect("decode ECI 20");
        assert_eq!(sjis_dec[0].eci, Some(20));
        assert_eq!(sjis_dec[0].text, "\u{70B9}\u{8317}");

        // 3-byte ECI (>= 16383) regression for b3 offset bug.
        let eci3_opts = EncodeOptions {
            eci: Some(20_000),
            ..Default::default()
        };
        let sym_3b = encode_bytes(BarcodeFormat::DataMatrix, b"ECI3B", &eci3_opts)
            .expect("encode 3-byte ECI");
        let dec_3b = decode_pixmap(&sym_3b.to_pixmap(4).expect("pm"), &DecodeOptions::default())
            .expect("decode 3-byte ECI");
        assert_eq!(dec_3b[0].eci, Some(20_000));
        assert_eq!(dec_3b[0].text, "ECI3B");

        // Unlabelled Latin-1 fallback ("caf\xe9").
        let lat_sym = encode_bytes(
            BarcodeFormat::DataMatrix,
            b"caf\xe9",
            &EncodeOptions::default(),
        )
        .expect("encode Latin-1");
        let lat_dec = decode_pixmap(
            &lat_sym.to_pixmap(4).expect("pm"),
            &DecodeOptions::default(),
        )
        .expect("decode Latin-1");
        assert_eq!(lat_dec[0].text, "caf\u{00e9}");

        // BAR-16: GS1 Data Matrix bracketed AI encoding.
        let gs1_opts = EncodeOptions {
            gs1: Gs1Mode::Gs1,
            ..Default::default()
        };
        let gs1_sym = crate::encode(
            BarcodeFormat::DataMatrix,
            "(01)09501101530003(17)261231(10)LOT9(21)SN7",
            &gs1_opts,
        )
        .expect("encode GS1 DM");
        let gs1_dec = decode_pixmap(
            &gs1_sym.to_pixmap(4).expect("pm"),
            &DecodeOptions::default(),
        )
        .expect("decode GS1 DM");
        assert_eq!(gs1_dec[0].text, "01095011015300031726123110LOT9\x1D21SN7");

        // BAR-17: 144x144 Data Matrix decodes BOTH ISO/IEC 16022 and historical +2 EC block shift,
        // and full 144x144 (>1304 codeword) payload round-trips with 8x156 + 2x155 interleaving.
        let sz144 = DM_SIZES[23];
        assert_eq!((sz144.rows, sz144.cols), (144, 144));
        for b in 0..8 {
            assert_eq!(sz144.block_data_len(b), 156);
        }
        for b in 8..10 {
            assert_eq!(sz144.block_data_len(b), 155);
        }
        let payload_cw = encode_ascii(b"DM-144X144-DUAL-INTERLEAVE", None, false);
        for shift in [0_usize, 2_usize] {
            let g144 = grid_from_data_codewords(sz144, payload_cw.clone(), shift);
            let dec = decode_dm_grid(&g144, sz144, Quad::default(), SymbolOrientation::Deg0)
                .unwrap_or_else(|| panic!("144x144 failed for shift={shift}"));
            assert_eq!(dec.text, "DM-144X144-DUAL-INTERLEAVE");
        }
        let large_144: String = (0..1420).map(|i| (b'a' + (i % 26) as u8) as char).collect();
        let sym144 = crate::encode(
            BarcodeFormat::DataMatrix,
            &large_144,
            &EncodeOptions::default(),
        )
        .expect("encode 144x144 DataMatrix");
        assert_eq!(sym144.version(), Some("144x144"));
        let pm144 = sym144.to_pixmap(3).expect("144x144 pixmap");
        let dec144 = decode_pixmap(
            &pm144,
            &DecodeOptions {
                formats: vec![BarcodeFormat::DataMatrix],
                ..Default::default()
            },
        )
        .expect("decode 144x144 DataMatrix");
        assert_eq!(dec144.len(), 1);
        assert_eq!(dec144[0].text, large_144);

        // BAR-15: Skewed (23 degree) Data Matrix decodes in RotationMode::Auto.
        let skew_sym = crate::encode(
            BarcodeFormat::DataMatrix,
            "SKEW-DM-23",
            &EncodeOptions::default(),
        )
        .expect("encode skew DM");
        let rotated = rotate_pixmap_for_test(&skew_sym.to_pixmap(6).expect("pm"), 23.0);
        let auto_opts = DecodeOptions {
            formats: vec![BarcodeFormat::DataMatrix],
            ..Default::default()
        };
        let skew_dec = decode_pixmap(&rotated, &auto_opts).expect("decode skewed DM");
        assert_eq!(skew_dec.len(), 1);
        assert_eq!(skew_dec[0].text, "SKEW-DM-23");
    }
}
