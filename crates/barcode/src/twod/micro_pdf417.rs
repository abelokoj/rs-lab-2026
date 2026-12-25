//! `MicroPDF417` (ISO/IEC 24728) encoder and decoder for all 34 standard versions with
//! 10-module Row Address Patterns (RAP) and `GF(929)` Reed-Solomon error correction.

use std::sync::LazyLock;

use rupdf_core::{Point, Quad};

use crate::gf::Gf929;
use crate::image::BitMatrix;
use crate::oned::{Run, extract_runs, normalize_fixed_widths, push_widths};
use crate::rs::{gf929_decode, gf929_encode};
use crate::twod::pdf417::{CLUSTERS, PAD_CODEWORD, compact_data, decompact_data, lookup_codeword};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EccLevel,
    EncodeOptions, SymbolGeometry, SymbolOrientation,
};

/// ISO/IEC 24728 Table 1: all 34 valid `(cols, rows, ec_codewords)` symbol versions.
#[derive(Debug, Clone, Copy)]
struct MicroPdfVersion {
    cols: usize,
    rows: usize,
    ec_cw: usize,
}

impl MicroPdfVersion {
    const fn data_cw(self) -> usize {
        self.cols * self.rows - self.ec_cw
    }
}

const VERSIONS: [MicroPdfVersion; 34] = [
    // 1 column (6 versions)
    MicroPdfVersion {
        cols: 1,
        rows: 11,
        ec_cw: 7,
    },
    MicroPdfVersion {
        cols: 1,
        rows: 14,
        ec_cw: 7,
    },
    MicroPdfVersion {
        cols: 1,
        rows: 17,
        ec_cw: 7,
    },
    MicroPdfVersion {
        cols: 1,
        rows: 20,
        ec_cw: 8,
    },
    MicroPdfVersion {
        cols: 1,
        rows: 24,
        ec_cw: 8,
    },
    MicroPdfVersion {
        cols: 1,
        rows: 28,
        ec_cw: 8,
    },
    // 2 columns (7 versions)
    MicroPdfVersion {
        cols: 2,
        rows: 8,
        ec_cw: 8,
    },
    MicroPdfVersion {
        cols: 2,
        rows: 11,
        ec_cw: 9,
    },
    MicroPdfVersion {
        cols: 2,
        rows: 14,
        ec_cw: 9,
    },
    MicroPdfVersion {
        cols: 2,
        rows: 17,
        ec_cw: 10,
    },
    MicroPdfVersion {
        cols: 2,
        rows: 20,
        ec_cw: 11,
    },
    MicroPdfVersion {
        cols: 2,
        rows: 23,
        ec_cw: 13,
    },
    MicroPdfVersion {
        cols: 2,
        rows: 26,
        ec_cw: 15,
    },
    // 3 columns (10 versions)
    MicroPdfVersion {
        cols: 3,
        rows: 6,
        ec_cw: 12,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 8,
        ec_cw: 14,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 10,
        ec_cw: 16,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 12,
        ec_cw: 18,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 15,
        ec_cw: 21,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 20,
        ec_cw: 26,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 26,
        ec_cw: 32,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 32,
        ec_cw: 38,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 38,
        ec_cw: 44,
    },
    MicroPdfVersion {
        cols: 3,
        rows: 44,
        ec_cw: 50,
    },
    // 4 columns (11 versions)
    MicroPdfVersion {
        cols: 4,
        rows: 4,
        ec_cw: 8,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 6,
        ec_cw: 12,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 8,
        ec_cw: 14,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 10,
        ec_cw: 16,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 12,
        ec_cw: 18,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 15,
        ec_cw: 21,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 20,
        ec_cw: 26,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 26,
        ec_cw: 32,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 32,
        ec_cw: 38,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 38,
        ec_cw: 44,
    },
    MicroPdfVersion {
        cols: 4,
        rows: 44,
        ec_cw: 50,
    },
];

/// 52 distinct 10-module Row Address Patterns (3 bars + 3 spaces, element widths `1..=5`).
static RAP_PATTERNS: LazyLock<[[u8; 6]; 52]> = LazyLock::new(build_rap_patterns);

fn build_rap_patterns() -> [[u8; 6]; 52] {
    let mut table = [[1_u8; 6]; 52];
    let mut count = 0_usize;
    'outer: for b1 in 1..=5_u8 {
        for s1 in 1..=5_u8 {
            for b2 in 1..=5_u8 {
                for s2 in 1..=5_u8 {
                    for b3 in 1..=5_u8 {
                        let sum5 = b1 + s1 + b2 + s2 + b3;
                        if sum5 >= 10 || 10 - sum5 > 5 {
                            continue;
                        }
                        let s3 = 10 - sum5;
                        // Prefer balanced patterns with bar sum in 4..=6 for strong contrast.
                        let bar_sum = b1 + b2 + b3;
                        if !(4..=6).contains(&bar_sum) {
                            continue;
                        }
                        table[count] = [b1, s1, b2, s2, b3, s3];
                        count += 1;
                        if count == 52 {
                            break 'outer;
                        }
                    }
                }
            }
        }
    }
    table
}

fn lookup_rap(widths: [u8; 6]) -> Option<usize> {
    RAP_PATTERNS.iter().position(|&p| p == widths)
}

/// Computes `(left_rap, center_rap, right_rap)` indices (`0..52`) for `(version_idx, row)`.
///
/// The offset `(right_rap - left_rap) mod 52` uniquely identifies `version_idx` (`0..34`),
/// and `left_rap` directly identifies the row index (`0..rows`), while `center_rap` (for 3–4 cols)
/// cross-checks both version and row.
const fn rap_triplet(version_idx: usize, row: usize) -> (usize, usize, usize) {
    let left = row % 52;
    let right = (row + 1 + version_idx) % 52;
    let center = (row + 18 + (version_idx % 17)) % 52;
    (left, center, right)
}

/// Encodes `payload` into a `MicroPDF417` symbol (ISO/IEC 24728).
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let body = compact_data(payload, options.eci);
    let needed = body.len() + 1; // Include length codeword at index 0.

    let chosen = VERSIONS
        .iter()
        .enumerate()
        .filter(|(_, v)| {
            options
                .pdf417_columns
                .is_none_or(|c| usize::from(c) == v.cols)
        })
        .filter(|(_, v)| v.data_cw() >= needed)
        .min_by_key(|(_, v)| v.cols * v.rows)
        .or_else(|| {
            VERSIONS
                .iter()
                .enumerate()
                .filter(|(_, v)| v.data_cw() >= needed)
                .min_by_key(|(_, v)| v.cols * v.rows)
        });

    let Some((ver_idx, ver)) = chosen else {
        return Err(BarcodeError::capacity(
            BarcodeFormat::MicroPdf417,
            "payload exceeds MicroPDF417 4x44 capacity",
        ));
    };

    let data_cap = ver.data_cw();
    let mut data_cw = Vec::with_capacity(data_cap);
    data_cw.push(needed as u16); // Exact used length including index 0
    data_cw.extend_from_slice(&body);
    while data_cw.len() < data_cap {
        data_cw.push(PAD_CODEWORD);
    }

    let gf = Gf929::new();
    let ec_cw = gf929_encode(&gf, &data_cw, ver.ec_cw);
    let mut all_cw = data_cw;
    all_cw.extend(ec_cw);

    let has_center = ver.cols >= 3;
    let row_width = 10 + ver.cols * 17 + usize::from(has_center) * 10 + 11;
    let row_height = 2_usize;
    let total_h = ver.rows * row_height;
    let mut modules = vec![0_u8; row_width * total_h];
    let tables = &*CLUSTERS;
    let raps = &*RAP_PATTERNS;

    for r in 0..ver.rows {
        let cluster = (ver_idx + r) % 3;
        let (l_rap, c_rap, r_rap) = rap_triplet(ver_idx, r);
        let mut row_bits = Vec::with_capacity(row_width);
        push_widths(&mut row_bits, &raps[l_rap], true);
        if has_center {
            // 3 cols -> 2 left + center + 1 right; 4 cols -> 2 left + center + 2 right.
            for c in 0..2 {
                let cw = all_cw[r * ver.cols + c];
                push_widths(
                    &mut row_bits,
                    &tables.patterns[cluster][usize::from(cw)],
                    true,
                );
            }
            push_widths(&mut row_bits, &raps[c_rap], true);
            for c in 2..ver.cols {
                let cw = all_cw[r * ver.cols + c];
                push_widths(
                    &mut row_bits,
                    &tables.patterns[cluster][usize::from(cw)],
                    true,
                );
            }
        } else {
            for c in 0..ver.cols {
                let cw = all_cw[r * ver.cols + c];
                push_widths(
                    &mut row_bits,
                    &tables.patterns[cluster][usize::from(cw)],
                    true,
                );
            }
        }
        push_widths(&mut row_bits, &raps[r_rap], true);
        row_bits.push(1); // Right RAP 1-module terminating bar.

        for dy in 0..row_height {
            let off = (r * row_height + dy) * row_width;
            modules[off..off + row_width].copy_from_slice(&row_bits);
        }
    }

    let hri = String::from_utf8_lossy(payload).into_owned();
    BarcodeSymbol::new(
        BarcodeFormat::MicroPdf417,
        row_width as u32,
        total_h as u32,
        SymbolGeometry::SquareModules,
        modules,
        hri,
        Some(EccLevel::Level(ver.ec_cw as u8)),
        Some(format!("{}x{}", ver.cols, ver.rows)),
        options,
    )
}

/// Attempts to decode one horizontal scanline as a `MicroPDF417` row for 1..=4 columns.
fn decode_micropdf_scanline(runs: &[Run]) -> Option<(usize, usize, Vec<u16>, f32, f32)> {
    // Try column counts from 4 down to 1 so longer rows take precedence.
    for cols in [4_usize, 3, 2, 1] {
        let has_center = cols >= 3;
        let needed = 6 + cols * 8 + usize::from(has_center) * 6 + 6 + 1;
        if runs.len() < needed {
            continue;
        }
        for s in 0..=runs.len() - needed {
            if !runs[s].dark {
                continue;
            }
            let Some(l_w) = normalize_fixed_widths::<6>(&runs[s..], 10, 0.45) else {
                continue;
            };
            let Some(l_rap) = lookup_rap(l_w) else {
                continue;
            };
            let mut pos = s + 6;
            let mut row_cws = Vec::with_capacity(cols);
            let mut cluster_seen: Option<usize> = None;
            let mut c_rap_opt = None;
            let mut ok = true;

            for c in 0..cols {
                if has_center && c == 2 {
                    let Some(cw_rap) = normalize_fixed_widths::<6>(&runs[pos..], 10, 0.45) else {
                        ok = false;
                        break;
                    };
                    let Some(cr) = lookup_rap(cw_rap) else {
                        ok = false;
                        break;
                    };
                    c_rap_opt = Some(cr);
                    pos += 6;
                }
                let Some(cw_w) = normalize_fixed_widths::<8>(&runs[pos..], 17, 0.45) else {
                    ok = false;
                    break;
                };
                let Some((cl, cw)) = lookup_codeword(cw_w) else {
                    ok = false;
                    break;
                };
                if let Some(prev_cl) = cluster_seen {
                    if prev_cl != cl {
                        ok = false;
                        break;
                    }
                } else {
                    cluster_seen = Some(cl);
                }
                row_cws.push(cw);
                pos += 8;
            }
            if !ok {
                continue;
            }
            let Some(r_w) = normalize_fixed_widths::<6>(&runs[pos..], 10, 0.45) else {
                continue;
            };
            let Some(r_rap) = lookup_rap(r_w) else {
                continue;
            };
            pos += 6;
            let Some(term) = runs.get(pos) else {
                continue;
            };
            if !term.dark {
                continue;
            }
            pos += 1;

            let diff = (r_rap + 52 - l_rap) % 52;
            if diff == 0 || diff > VERSIONS.len() {
                continue;
            }
            let ver_idx = diff - 1;
            let ver = VERSIONS[ver_idx];
            if ver.cols != cols || l_rap >= ver.rows {
                continue;
            }
            let (exp_l, exp_c, exp_r) = rap_triplet(ver_idx, l_rap);
            if exp_l != l_rap || exp_r != r_rap {
                continue;
            }
            if has_center && c_rap_opt != Some(exp_c) {
                continue;
            }
            if cluster_seen != Some((ver_idx + l_rap) % 3) {
                continue;
            }
            let sx = runs[s].start as f32;
            let last = runs[pos - 1];
            let ex = (last.start + last.len) as f32;
            return Some((ver_idx, l_rap, row_cws, sx, ex));
        }
    }
    None
}

/// Detects and decodes `MicroPDF417` symbols in `matrix`.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    if matrix.width < 38 || matrix.height < 8 {
        return Ok(Vec::new());
    }
    let mut version_seen: Option<usize> = None;
    let mut rows_decoded: Vec<Option<Vec<u16>>> = Vec::new();
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    for y in 0..matrix.height {
        if y % 16 == 0 {
            options.cancel.check()?;
        }
        let runs = extract_runs(matrix, y);
        let Some((ver_idx, row_idx, cws, sx, ex)) = decode_micropdf_scanline(&runs) else {
            continue;
        };
        if let Some(prev_v) = version_seen {
            if prev_v != ver_idx {
                continue;
            }
        } else {
            version_seen = Some(ver_idx);
            rows_decoded = vec![None; VERSIONS[ver_idx].rows];
        }
        if row_idx < rows_decoded.len() && rows_decoded[row_idx].is_none() {
            rows_decoded[row_idx] = Some(cws);
        }
        min_x = min_x.min(sx);
        max_x = max_x.max(ex);
        min_y = min_y.min(y as f32);
        max_y = max_y.max(y as f32 + 1.0);
    }

    let Some(ver_idx) = version_seen else {
        return Ok(Vec::new());
    };
    let ver = VERSIONS[ver_idx];
    let total_cw = ver.cols * ver.rows;
    let mut all_cw = vec![0_u16; total_cw];
    let mut missing = 0_usize;
    for r in 0..ver.rows {
        if let Some(Some(row_cws)) = rows_decoded.get(r)
            && row_cws.len() == ver.cols
        {
            all_cw[r * ver.cols..(r + 1) * ver.cols].copy_from_slice(row_cws);
            continue;
        }
        missing += 1;
    }
    if missing * ver.cols * 2 > ver.ec_cw {
        return Ok(Vec::new());
    }

    let gf = Gf929::new();
    let Ok(errors_corrected) = gf929_decode(&gf, &mut all_cw, ver.ec_cw) else {
        return Ok(Vec::new());
    };
    let data_cap = ver.data_cw();
    let len = usize::from(all_cw[0]);
    if len == 0 || len > data_cap {
        return Ok(Vec::new());
    }
    let Some((raw_bytes, eci)) = decompact_data(&all_cw[1..len]) else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8_lossy(&raw_bytes).into_owned();
    let quad = Quad {
        ul: Point::new(min_x, min_y),
        ur: Point::new(max_x, min_y),
        ll: Point::new(min_x, max_y),
        lr: Point::new(max_x, max_y),
    };
    Ok(vec![DecodedBarcode {
        format: BarcodeFormat::MicroPdf417,
        text,
        raw_bytes,
        quad,
        orientation: SymbolOrientation::Deg0,
        ecc_level: Some(EccLevel::Level(ver.ec_cw as u8)),
        version: Some(format!("{}x{}", ver.cols, ver.rows)),
        eci,
        addon: None,
        errors_corrected,
    }])
}
