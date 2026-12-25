//! Data Matrix ECC 200 (ISO/IEC 16022) encoder and decoder for all 24 square and 6 rectangular sizes.

use rupdf_core::{Point, Quad};

use crate::gf::Gf2m;
use crate::image::{BitMatrix, PerspectiveTransform};
use crate::rs::{gf256_decode, gf256_encode};
use crate::twod::qr::quad_from_homography;
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DataMatrixShape, DecodeOptions, DecodedBarcode,
    EncodeOptions, SymbolGeometry, SymbolOrientation,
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

/// Encodes in ASCII mode (with double-digit pairs 130..=229 and upper-shift 235).
fn encode_ascii(payload: &[u8], eci: Option<u32>) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 6);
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
        if i + 1 < payload.len() && b.is_ascii_digit() && payload[i + 1].is_ascii_digit() {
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

/// Decodes Data Matrix ECC 200 codewords (ASCII, C40, Text, X12, Base256, ECI).
fn decode_dm_codewords(cw: &[u8]) -> Option<(Vec<u8>, Option<u32>)> {
    let mut out = Vec::new();
    let mut eci = None;
    let mut i = 0_usize;
    let mut upper_shift = false;

    while i < cw.len() {
        let code = cw[i];
        i += 1;
        if code == 129 {
            // Pad codeword ends data stream.
            break;
        }
        match code {
            1..=128 => {
                let mut val = code - 1;
                if upper_shift {
                    val = val.wrapping_add(128);
                    upper_shift = false;
                }
                out.push(val);
            }
            130..=229 => {
                let pair = code - 130;
                out.push(b'0' + pair / 10);
                out.push(b'0' + pair % 10);
            }
            230 => {
                // C40 mode
                decode_c40_or_text(cw, &mut i, &mut out, false)?;
            }
            239 => {
                // Text mode
                decode_c40_or_text(cw, &mut i, &mut out, true)?;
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
                    out.push(unrandomize_255(raw, pos));
                }
            }
            235 => {
                upper_shift = true;
            }
            232 => {
                // FNC1
                out.push(0x1D);
            }
            236 => {
                // 05 Macro
                out.extend_from_slice(b"[)>\x1E05\x1D");
            }
            237 => {
                // 06 Macro
                out.extend_from_slice(b"[)>\x1E06\x1D");
            }
            241 => {
                // ECI
                let b1 = u32::from(*cw.get(i)?);
                i += 1;
                let val = if b1 <= 127 {
                    b1.saturating_sub(1)
                } else if b1 <= 191 {
                    let b2 = u32::from(*cw.get(i)?);
                    i += 1;
                    (b1 - 128) * 254 + b2.saturating_sub(1) + 127
                } else {
                    let b2 = u32::from(*cw.get(i)?);
                    let b3 = u32::from(*cw.get(i)?);
                    i += 2;
                    (b1 - 192) * 64_516 + b2.saturating_sub(1) * 254 + b3.saturating_sub(1) + 16_383
                };
                eci = Some(val);
            }
            254 => {}
            _ => {}
        }
    }
    Some((out, eci))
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
        if full == 0 {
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

// ---------------------------------------------------------------------------
// ISO/IEC 16022 Annex F Utah Module Placement
// ---------------------------------------------------------------------------

/// Computes the exact `(row, col)` coordinates of each of the 8 bits (MSB to LSB) of every
/// codeword in a `nrows × ncols` data-region matrix per ISO/IEC 16022 Annex F.
fn utah_placement_map(nrows: usize, ncols: usize) -> Vec<[(usize, usize); 8]> {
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
    map
}

/// Encodes `payload` into a Data Matrix ECC 200 symbol (square or rectangular).
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let ascii_cw = encode_ascii(payload, options.eci);
    let mut best_cw = ascii_cw;
    if options.eci.is_none() {
        if let Some(c40_cw) = encode_c40(payload)
            && c40_cw.len() < best_cw.len()
        {
            best_cw = c40_cw;
        }
        let b256_cw = encode_base256(payload);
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
        // Note: 144×144 has 8 blocks of 156 data cw and 2 blocks of 155 data cw.
        let mut blk_data = Vec::new();
        let mut idx = b;
        while idx < size.data_cw {
            blk_data.push(data_cw[idx]);
            idx += blocks;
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
    let map = utah_placement_map(dr, dc);
    for (cw_idx, coords) in map.iter().enumerate() {
        let byte = all_cw.get(cw_idx).copied().unwrap_or(0);
        for (bit_i, &(r, c)) in coords.iter().enumerate() {
            data_mat[r * dc + c] = (byte >> (7 - bit_i)) & 1;
        }
    }
    // ISO/IEC 16022 Annex F fixed corner pattern when bottom-right 2×2 is left uncovered.
    if dr % 4 == 0 && dc % 4 == 0 {
        data_mat[(dr - 1) * dc + (dc - 1)] = 1;
        data_mat[(dr - 2) * dc + (dc - 2)] = 1;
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
    let map = utah_placement_map(dr, dc);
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
    let field = Gf2m::dm_256();
    let blocks = size.blocks;
    let ec_per_block = size.ec_cw / blocks;
    let mut corrected_data = vec![0_u8; size.data_cw];
    let mut errors_corrected = 0_usize;

    for b in 0..blocks {
        let mut blk = Vec::new();
        let mut idx = b;
        while idx < size.data_cw {
            blk.push(all_cw[idx]);
            idx += blocks;
        }
        let dlen = blk.len();
        for j in 0..ec_per_block {
            blk.push(all_cw[size.data_cw + j * blocks + b]);
        }
        errors_corrected += gf256_decode(&field, &mut blk, ec_per_block).ok()?;
        let mut dst = b;
        for &byte in &blk[..dlen] {
            corrected_data[dst] = byte;
            dst += blocks;
        }
    }

    let (raw_bytes, eci) = decode_dm_codewords(&corrected_data)?;
    let text = String::from_utf8_lossy(&raw_bytes).into_owned();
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
        // Fallback: try skewed quadrilateral corners (extreme TL/TR/BR/BL dark points) if axis-aligned missed.
        if !tried && let Some(corners) = extreme_quad_corners(matrix, x0, y0, x1, y1) {
            let top_len = (corners[1].x - corners[0].x).hypot(corners[1].y - corners[0].y);
            let left_len = (corners[3].x - corners[0].x).hypot(corners[3].y - corners[0].y);
            if top_len >= 8.0 && left_len >= 8.0 {
                let skew_aspect = f64::from(top_len / left_len);
                for &sz in &DM_SIZES {
                    let sym_aspect = f64::from(sz.cols) / f64::from(sz.rows);
                    if (skew_aspect - sym_aspect).abs() > sym_aspect * 0.25 {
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
                            (f64::from(corners[0].x), f64::from(corners[0].y)),
                            (f64::from(corners[1].x), f64::from(corners[1].y)),
                            (f64::from(corners[2].x), f64::from(corners[2].y)),
                            (f64::from(corners[3].x), f64::from(corners[3].y)),
                        ],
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
                    if let Some(decoded) = decode_dm_grid(&grid, sz, quad, SymbolOrientation::Deg0)
                    {
                        results.push(decoded);
                        break;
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

/// Finds the four extreme-diagonal dark pixels `(TL, TR, BR, BL)` for skewed matrix symbols.
fn extreme_quad_corners(
    matrix: &BitMatrix,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> Option<[Point; 4]> {
    let mut min_sum = i64::MAX;
    let mut max_sum = i64::MIN;
    let mut min_diff = i64::MAX; // y - x -> TR
    let mut max_diff = i64::MIN; // y - x -> BL
    let mut tl = Point::default();
    let mut tr = Point::default();
    let mut br = Point::default();
    let mut bl = Point::default();
    let mut any = false;
    for y in y0..y1 {
        for x in x0..x1 {
            if !matrix.get(x, y) {
                continue;
            }
            any = true;
            let xi = i64::from(x);
            let yi = i64::from(y);
            let s = xi + yi;
            let d = yi - xi;
            if s < min_sum {
                min_sum = s;
                tl = Point::new(x as f32, y as f32);
            }
            if s > max_sum {
                max_sum = s;
                br = Point::new(x as f32 + 1.0, y as f32 + 1.0);
            }
            if d < min_diff {
                min_diff = d;
                tr = Point::new(x as f32 + 1.0, y as f32);
            }
            if d > max_diff {
                max_diff = d;
                bl = Point::new(x as f32, y as f32 + 1.0);
            }
        }
    }
    any.then_some([tl, tr, br, bl])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_30_datamatrix_sizes_match_bit_capacities() {
        for s in DM_SIZES {
            let bits = s.data_rows() * s.data_cols();
            assert_eq!(bits / 8, s.data_cw + s.ec_cw, "size {}x{}", s.rows, s.cols);
            assert_eq!(s.ec_cw % s.blocks, 0, "size {}x{}", s.rows, s.cols);
        }
    }
}
