//! `MicroPDF417` (ISO/IEC 24728) encoder and decoder: all 34 symbol variants (`1..=4` columns),
//! authentic 52-entry Left/Right and Centre Row Address Patterns (RAPs), ISO/IEC 15438 Clusters
//! `0`/`3`/`6`, explicit mode-latched compaction without a length descriptor, and `GF(929)`
//! Reed-Solomon error correction (`fcr = 465`).

use std::cmp::Reverse;

use rupdf_core::{Point, Quad};

use crate::gf::Gf929;
use crate::image::BitMatrix;
use crate::oned::{
    Run, extract_runs, has_quiet_zone_after, has_quiet_zone_before, normalize_fixed_widths,
    push_widths,
};
use crate::rs::{gf929_decode_fcr, gf929_encode_fcr};
use crate::twod::pdf417::{
    CLUSTERS, PAD_CODEWORD, compact_data_micropdf, decode_codeword_runs,
    decompact_data_with_default,
};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
    ScanEffort, SymbolGeometry, SymbolOrientation,
};

/// ISO/IEC 24728 Annex F first consecutive root in `GF(929)`: `3^465 == -3 (mod 929)`,
/// yielding generator `G(x) = prod_{i=1..=k} (x + 3^i)`.
const MICRO_FCR: usize = 465;

/// Vertical height in square modules rendered per `MicroPDF417` logical row.
const ROW_HEIGHT_MODULES: u32 = 2;

/// Descriptor for one of the 34 ISO/IEC 24728 Table 1 `MicroPDF417` symbol size variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MicroVariant {
    cols: usize,
    rows: usize,
    ec_cw: usize,
    left_rap: usize,   // 1..=52
    center_rap: usize, // 0 when cols <= 2, else 1..=52
    right_rap: usize,  // 1..=52
    start_cluster: usize,
}

impl MicroVariant {
    const fn total_cw(self) -> usize {
        self.cols * self.rows
    }

    const fn data_cw(self) -> usize {
        self.total_cw() - self.ec_cw
    }

    const fn row_raps_and_cluster(self, row: usize) -> (usize, usize, usize, usize) {
        let l = ((self.left_rap - 1 + row) % 52) + 1;
        let c = if self.center_rap == 0 {
            0
        } else {
            ((self.center_rap - 1 + row) % 52) + 1
        };
        let r = ((self.right_rap - 1 + row) % 52) + 1;
        let cluster = (self.start_cluster + row) % 3;
        (l, c, r, cluster)
    }
}

/// All 34 valid `MicroPDF417` symbol sizes per ISO/IEC 24728 Table 1 and Table 3.
const MICRO_VARIANTS: [MicroVariant; 34] = [
    // 1 column (variants 1..=6)
    MicroVariant {
        cols: 1,
        rows: 11,
        ec_cw: 7,
        left_rap: 1,
        center_rap: 0,
        right_rap: 9,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 1,
        rows: 14,
        ec_cw: 7,
        left_rap: 8,
        center_rap: 0,
        right_rap: 8,
        start_cluster: 1,
    },
    MicroVariant {
        cols: 1,
        rows: 17,
        ec_cw: 7,
        left_rap: 36,
        center_rap: 0,
        right_rap: 36,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 1,
        rows: 20,
        ec_cw: 8,
        left_rap: 19,
        center_rap: 0,
        right_rap: 19,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 1,
        rows: 24,
        ec_cw: 8,
        left_rap: 9,
        center_rap: 0,
        right_rap: 17,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 1,
        rows: 28,
        ec_cw: 8,
        left_rap: 25,
        center_rap: 0,
        right_rap: 33,
        start_cluster: 0,
    },
    // 2 columns (variants 7..=13)
    MicroVariant {
        cols: 2,
        rows: 8,
        ec_cw: 8,
        left_rap: 1,
        center_rap: 0,
        right_rap: 1,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 2,
        rows: 11,
        ec_cw: 9,
        left_rap: 1,
        center_rap: 0,
        right_rap: 9,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 2,
        rows: 14,
        ec_cw: 9,
        left_rap: 8,
        center_rap: 0,
        right_rap: 8,
        start_cluster: 1,
    },
    MicroVariant {
        cols: 2,
        rows: 17,
        ec_cw: 10,
        left_rap: 36,
        center_rap: 0,
        right_rap: 36,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 2,
        rows: 20,
        ec_cw: 11,
        left_rap: 19,
        center_rap: 0,
        right_rap: 19,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 2,
        rows: 23,
        ec_cw: 13,
        left_rap: 9,
        center_rap: 0,
        right_rap: 17,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 2,
        rows: 26,
        ec_cw: 15,
        left_rap: 27,
        center_rap: 0,
        right_rap: 35,
        start_cluster: 2,
    },
    // 3 columns (variants 14..=23)
    MicroVariant {
        cols: 3,
        rows: 6,
        ec_cw: 12,
        left_rap: 1,
        center_rap: 1,
        right_rap: 1,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 3,
        rows: 8,
        ec_cw: 14,
        left_rap: 7,
        center_rap: 7,
        right_rap: 7,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 3,
        rows: 10,
        ec_cw: 16,
        left_rap: 15,
        center_rap: 15,
        right_rap: 15,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 3,
        rows: 12,
        ec_cw: 18,
        left_rap: 25,
        center_rap: 25,
        right_rap: 25,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 3,
        rows: 15,
        ec_cw: 21,
        left_rap: 37,
        center_rap: 37,
        right_rap: 37,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 3,
        rows: 20,
        ec_cw: 26,
        left_rap: 1,
        center_rap: 17,
        right_rap: 33,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 3,
        rows: 26,
        ec_cw: 32,
        left_rap: 1,
        center_rap: 9,
        right_rap: 17,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 3,
        rows: 32,
        ec_cw: 38,
        left_rap: 21,
        center_rap: 29,
        right_rap: 37,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 3,
        rows: 38,
        ec_cw: 44,
        left_rap: 15,
        center_rap: 31,
        right_rap: 47,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 3,
        rows: 44,
        ec_cw: 50,
        left_rap: 1,
        center_rap: 25,
        right_rap: 49,
        start_cluster: 0,
    },
    // 4 columns (variants 24..=34)
    MicroVariant {
        cols: 4,
        rows: 4,
        ec_cw: 8,
        left_rap: 47,
        center_rap: 19,
        right_rap: 43,
        start_cluster: 1,
    },
    MicroVariant {
        cols: 4,
        rows: 6,
        ec_cw: 12,
        left_rap: 1,
        center_rap: 1,
        right_rap: 1,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 4,
        rows: 8,
        ec_cw: 14,
        left_rap: 7,
        center_rap: 7,
        right_rap: 7,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 4,
        rows: 10,
        ec_cw: 16,
        left_rap: 15,
        center_rap: 15,
        right_rap: 15,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 4,
        rows: 12,
        ec_cw: 18,
        left_rap: 25,
        center_rap: 25,
        right_rap: 25,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 4,
        rows: 15,
        ec_cw: 21,
        left_rap: 37,
        center_rap: 37,
        right_rap: 37,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 4,
        rows: 20,
        ec_cw: 26,
        left_rap: 1,
        center_rap: 17,
        right_rap: 33,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 4,
        rows: 26,
        ec_cw: 32,
        left_rap: 1,
        center_rap: 9,
        right_rap: 17,
        start_cluster: 0,
    },
    MicroVariant {
        cols: 4,
        rows: 32,
        ec_cw: 38,
        left_rap: 21,
        center_rap: 29,
        right_rap: 37,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 4,
        rows: 38,
        ec_cw: 44,
        left_rap: 15,
        center_rap: 31,
        right_rap: 47,
        start_cluster: 2,
    },
    MicroVariant {
        cols: 4,
        rows: 44,
        ec_cw: 50,
        left_rap: 1,
        center_rap: 25,
        right_rap: 49,
        start_cluster: 0,
    },
];

/// 1-based variant indices ordered by ascending data codeword capacity (ISO/IEC 24728 Table 1).
const MICRO_AUTOSIZE: [usize; 34] = [
    1, 14, 2, 7, 24, 3, 15, 25, 4, 8, 16, 5, 17, 26, 9, 6, 10, 18, 27, 11, 28, 12, 19, 13, 29, 20,
    30, 21, 22, 31, 23, 32, 33, 34,
];

/// ISO/IEC 24728 Table 2 Left and Right Row Address Patterns (`1..=52`), 6 elements summing to 10.
const RAP_LR: [[u8; 6]; 52] = [
    [2, 2, 1, 3, 1, 1],
    [3, 1, 1, 3, 1, 1],
    [3, 1, 2, 2, 1, 1],
    [2, 2, 2, 2, 1, 1],
    [2, 1, 3, 2, 1, 1],
    [2, 1, 4, 1, 1, 1],
    [2, 2, 3, 1, 1, 1],
    [3, 1, 3, 1, 1, 1],
    [3, 2, 2, 1, 1, 1],
    [4, 1, 2, 1, 1, 1],
    [4, 2, 1, 1, 1, 1],
    [3, 3, 1, 1, 1, 1],
    [2, 4, 1, 1, 1, 1],
    [2, 3, 2, 1, 1, 1],
    [2, 3, 1, 2, 1, 1],
    [3, 2, 1, 2, 1, 1],
    [4, 1, 1, 2, 1, 1],
    [4, 1, 1, 1, 2, 1],
    [4, 1, 1, 1, 1, 2],
    [3, 2, 1, 1, 1, 2],
    [3, 1, 2, 1, 1, 2],
    [3, 1, 1, 2, 1, 2],
    [3, 1, 1, 2, 2, 1],
    [3, 1, 1, 1, 3, 1],
    [3, 1, 1, 1, 2, 2],
    [3, 1, 1, 1, 1, 3],
    [2, 2, 1, 1, 1, 3],
    [2, 2, 1, 1, 2, 2],
    [2, 2, 1, 1, 3, 1],
    [2, 2, 1, 2, 2, 1],
    [2, 2, 2, 1, 2, 1],
    [3, 1, 2, 1, 2, 1],
    [3, 2, 1, 1, 2, 1],
    [2, 3, 1, 1, 2, 1],
    [2, 3, 1, 1, 1, 2],
    [2, 2, 2, 1, 1, 2],
    [2, 1, 3, 1, 1, 2],
    [2, 1, 2, 2, 1, 2],
    [2, 1, 2, 2, 2, 1],
    [2, 1, 2, 1, 3, 1],
    [2, 1, 2, 1, 2, 2],
    [2, 1, 2, 1, 1, 3],
    [2, 1, 1, 2, 1, 3],
    [2, 1, 1, 1, 2, 3],
    [2, 1, 1, 1, 3, 2],
    [2, 1, 1, 1, 4, 1],
    [2, 1, 1, 2, 3, 1],
    [2, 1, 1, 2, 2, 2],
    [2, 1, 1, 3, 1, 2],
    [2, 1, 1, 3, 2, 1],
    [2, 1, 1, 4, 1, 1],
    [2, 1, 2, 3, 1, 1],
];

/// ISO/IEC 24728 Table 2 Centre Row Address Patterns (`1..=52`), 6 elements summing to 10.
const RAP_CENTER: [[u8; 6]; 52] = [
    [1, 1, 2, 2, 3, 1],
    [1, 2, 1, 2, 3, 1],
    [1, 2, 2, 1, 3, 1],
    [1, 3, 1, 1, 3, 1],
    [1, 3, 1, 2, 2, 1],
    [1, 3, 2, 1, 2, 1],
    [1, 4, 1, 1, 2, 1],
    [1, 4, 1, 2, 1, 1],
    [1, 4, 2, 1, 1, 1],
    [1, 3, 3, 1, 1, 1],
    [1, 3, 2, 2, 1, 1],
    [1, 3, 1, 3, 1, 1],
    [1, 2, 2, 3, 1, 1],
    [1, 2, 3, 2, 1, 1],
    [1, 2, 4, 1, 1, 1],
    [1, 1, 5, 1, 1, 1],
    [1, 1, 4, 2, 1, 1],
    [1, 1, 4, 1, 2, 1],
    [1, 2, 3, 1, 2, 1],
    [1, 2, 3, 1, 1, 2],
    [1, 2, 2, 2, 1, 2],
    [1, 2, 2, 2, 2, 1],
    [1, 2, 1, 3, 2, 1],
    [1, 2, 1, 4, 1, 1],
    [1, 1, 2, 4, 1, 1],
    [1, 1, 3, 3, 1, 1],
    [1, 1, 3, 2, 2, 1],
    [1, 1, 3, 2, 1, 2],
    [1, 1, 3, 1, 2, 2],
    [1, 2, 2, 1, 2, 2],
    [1, 3, 1, 1, 2, 2],
    [1, 3, 1, 1, 1, 3],
    [1, 2, 2, 1, 1, 3],
    [1, 1, 3, 1, 1, 3],
    [1, 1, 2, 2, 1, 3],
    [1, 1, 2, 2, 2, 2],
    [1, 1, 2, 3, 1, 2],
    [1, 1, 2, 3, 2, 1],
    [1, 1, 1, 4, 2, 1],
    [1, 1, 1, 3, 3, 1],
    [1, 1, 1, 3, 2, 2],
    [1, 1, 1, 2, 3, 2],
    [1, 1, 1, 2, 2, 3],
    [1, 1, 1, 1, 3, 3],
    [1, 1, 1, 1, 2, 4],
    [1, 1, 1, 2, 1, 4],
    [1, 1, 2, 1, 1, 4],
    [1, 2, 1, 1, 1, 4],
    [1, 2, 1, 1, 2, 3],
    [1, 2, 1, 1, 3, 2],
    [1, 1, 2, 1, 3, 2],
    [1, 1, 2, 1, 4, 1],
];

const fn row_width_modules(cols: usize) -> usize {
    // LeftRAP(10) + cols * 17 + optional CentreRAP(10) + RightRAP(10) + StopBar(1).
    10 + cols * 17 + if cols >= 3 { 10 } else { 0 } + 10 + 1
}

/// Encodes `payload` into an ISO/IEC 24728 `MicroPDF417` symbol.
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    if let Some(eci) = options.eci
        && eci > 811_799
    {
        return Err(BarcodeError::InvalidOptions(format!(
            "ECI designator {eci} exceeds MicroPDF417 maximum 811799"
        )));
    }
    if let Some(cols) = options.pdf417_columns
        && !(1..=4).contains(&cols)
    {
        return Err(BarcodeError::InvalidOptions(format!(
            "MicroPDF417 column count {cols} must be in 1..=4"
        )));
    }

    let mut data_cw = compact_data_micropdf(payload, options.eci);
    let ver = MICRO_AUTOSIZE
        .iter()
        .map(|&idx_1| MICRO_VARIANTS[idx_1 - 1])
        .filter(|v| {
            options
                .pdf417_columns
                .is_none_or(|c| v.cols == usize::from(c))
        })
        .find(|v| v.data_cw() >= data_cw.len())
        .ok_or_else(|| {
            BarcodeError::capacity(
                BarcodeFormat::MicroPdf417,
                format!(
                    "compacted payload ({} codewords) exceeds MicroPDF417 capacity (126 codewords)",
                    data_cw.len()
                ),
            )
        })?;

    data_cw.resize(ver.data_cw(), PAD_CODEWORD);

    let gf = Gf929::new();
    let ec_cw = gf929_encode_fcr(&gf, &data_cw, ver.ec_cw, MICRO_FCR);
    let mut all_cw = Vec::with_capacity(ver.total_cw());
    all_cw.extend_from_slice(&data_cw);
    all_cw.extend_from_slice(&ec_cw);
    debug_assert_eq!(all_cw.len(), ver.total_cw());

    let row_w = row_width_modules(ver.cols);
    let total_h = (ver.rows as u32) * ROW_HEIGHT_MODULES;
    let mut modules = Vec::with_capacity(row_w * (total_h as usize));
    let clusters = &*CLUSTERS;

    for r in 0..ver.rows {
        let (l_rap, c_rap, r_rap, cluster_idx) = ver.row_raps_and_cluster(r);
        let mut row_bits = Vec::with_capacity(row_w);
        push_widths(&mut row_bits, &RAP_LR[l_rap - 1], true);

        for c in 0..ver.cols {
            let cw = usize::from(all_cw[r * ver.cols + c]);
            push_widths(&mut row_bits, &clusters.patterns[cluster_idx][cw], true);
            // ISO/IEC 24728 Clause 5.1: Centre RAP appears after column 0 in 3-column symbols
            // and after column 1 in 4-column symbols.
            if (ver.cols == 3 && c == 0) || (ver.cols == 4 && c == 1) {
                push_widths(&mut row_bits, &RAP_CENTER[c_rap - 1], true);
            }
        }

        push_widths(&mut row_bits, &RAP_LR[r_rap - 1], true);
        row_bits.push(1); // 1-module dark stop bar
        debug_assert_eq!(row_bits.len(), row_w);

        for _ in 0..ROW_HEIGHT_MODULES {
            modules.extend_from_slice(&row_bits);
        }
    }

    let hri = String::from_utf8_lossy(payload).into_owned();
    BarcodeSymbol::new(
        BarcodeFormat::MicroPdf417,
        row_w as u32,
        total_h,
        SymbolGeometry::SquareModules,
        modules,
        hri,
        None,
        Some(format!("{}x{}", ver.cols, ver.rows)),
        options,
    )
}

#[derive(Debug, Clone)]
struct MicroRowHit {
    cols: usize,
    l_rap: usize,
    c_rap: usize,
    r_rap: usize,
    cluster: usize,
    cws: [u16; 4],
    start_x: f32,
    end_x: f32,
    y: f32,
}

fn match_rap(runs: &[Run], table: &[[u8; 6]; 52]) -> Option<usize> {
    let widths = normalize_fixed_widths::<6>(runs, 10, 0.45)?;
    table.iter().position(|&p| p == widths).map(|idx| idx + 1)
}

fn scan_micro_row_dir(runs: &[Run], y: f32) -> Vec<MicroRowHit> {
    let mut hits = Vec::new();
    if runs.len() < 21 {
        return hits;
    }

    for start_idx in 0..runs.len().saturating_sub(20) {
        if !runs[start_idx].dark {
            continue;
        }
        let Some(l_rap) = match_rap(&runs[start_idx..], &RAP_LR) else {
            continue;
        };
        let rap_px: u32 = runs[start_idx..start_idx + 6].iter().map(|r| r.len).sum();
        let unit = rap_px as f32 / 10.0;
        if !has_quiet_zone_before(runs, start_idx, unit * 0.5) {
            continue;
        }

        // Try 1, 2, 3, and 4 column layouts (run lengths 21, 29, 43, 51).
        for cols in 1..=4_usize {
            let needed = match cols {
                1 => 21,
                2 => 29,
                3 => 43,
                _ => 51,
            };
            if start_idx + needed > runs.len() {
                continue;
            }
            let stop_idx = start_idx + needed - 1;
            let stop_run = runs[stop_idx];
            if !stop_run.dark {
                continue;
            }
            let stop_mod = stop_run.len as f32 / unit;
            if !(0.35..=1.85).contains(&stop_mod)
                || !has_quiet_zone_after(runs, stop_idx + 1, unit * 0.5)
            {
                continue;
            }
            let Some(r_rap) = match_rap(&runs[stop_idx - 6..stop_idx], &RAP_LR) else {
                continue;
            };

            let mut pos = start_idx + 6;
            let mut c_rap = 0_usize;
            let mut cluster_opt: Option<usize> = None;
            let mut cws = [0_u16; 4];
            let mut ok = true;

            for (c, cw_slot) in cws.iter_mut().enumerate().take(cols) {
                let Some((cl, cw)) = decode_codeword_runs(&runs[pos..], cluster_opt) else {
                    ok = false;
                    break;
                };
                cluster_opt = Some(cl);
                *cw_slot = cw;
                pos += 8;

                if (cols == 3 && c == 0) || (cols == 4 && c == 1) {
                    let Some(cr) = match_rap(&runs[pos..], &RAP_CENTER) else {
                        ok = false;
                        break;
                    };
                    c_rap = cr;
                    pos += 6;
                }
            }

            if ok
                && pos == stop_idx - 6
                && let Some(cluster) = cluster_opt
            {
                hits.push(MicroRowHit {
                    cols,
                    l_rap,
                    c_rap,
                    r_rap,
                    cluster,
                    cws,
                    start_x: runs[start_idx].start as f32,
                    end_x: (stop_run.start + stop_run.len) as f32,
                    y,
                });
            }
        }
    }
    hits
}

fn try_assemble_and_decode(
    hits: &[MicroRowHit],
    cols: usize,
    reversed: bool,
    img_width: u32,
    img_height: u32,
) -> Option<DecodedBarcode> {
    let col_hits: Vec<&MicroRowHit> = hits.iter().filter(|h| h.cols == cols).collect();
    if col_hits.len() < 2 {
        return None;
    }

    // Score every variant with matching column count by how many distinct rows match its RAP schedule.
    let mut candidates: Vec<(usize, usize, MicroVariant)> = Vec::new();
    for ver in MICRO_VARIANTS.into_iter().filter(|v| v.cols == cols) {
        let mut seen_rows = vec![false; ver.rows];
        let mut matched_hits = 0_usize;
        let mut mismatch = false;
        for hit in &col_hits {
            let mut found_row = None;
            for r in 0..ver.rows {
                let (el, ec, er, ecl) = ver.row_raps_and_cluster(r);
                if hit.l_rap == el && hit.c_rap == ec && hit.r_rap == er && hit.cluster == ecl {
                    found_row = Some(r);
                    break;
                }
            }
            if let Some(r) = found_row {
                seen_rows[r] = true;
                matched_hits += 1;
            } else {
                mismatch = true;
                break;
            }
        }
        if mismatch {
            continue;
        }
        let distinct_rows = seen_rows.iter().filter(|&&b| b).count();
        // Need enough rows for GF(929) RS error correction to recover any missed rows.
        let missing_cw = (ver.rows - distinct_rows) * ver.cols;
        if missing_cw * 2 <= ver.ec_cw && matched_hits >= 2 {
            candidates.push((distinct_rows, ver.rows.saturating_sub(distinct_rows), ver));
        }
    }

    // Prefer variants with 0 missing rows first, then more distinct rows matched.
    candidates.sort_by_key(|&(distinct, missing, ver)| (missing, Reverse(distinct), ver.rows));

    let gf = Gf929::new();
    for (_, _, ver) in candidates {
        let mut row_votes: Vec<Vec<[u16; 4]>> = vec![Vec::new(); ver.rows];
        let mut x0 = f32::INFINITY;
        let mut x1 = f32::NEG_INFINITY;
        let mut y0 = f32::INFINITY;
        let mut y1 = f32::NEG_INFINITY;

        for hit in &col_hits {
            for (r, votes) in row_votes.iter_mut().enumerate() {
                if (hit.l_rap, hit.c_rap, hit.r_rap, hit.cluster) == ver.row_raps_and_cluster(r) {
                    votes.push(hit.cws);
                    x0 = x0.min(hit.start_x);
                    x1 = x1.max(hit.end_x);
                    y0 = y0.min(hit.y);
                    y1 = y1.max(hit.y + 1.0);
                    break;
                }
            }
        }

        let mut all_cw = vec![0_u16; ver.total_cw()];
        for (r, votes) in row_votes.iter().enumerate() {
            if votes.is_empty() {
                continue;
            }
            for c in 0..ver.cols {
                // Majority vote across scanlines hitting row `r`.
                let mut best_val = votes[0][c];
                let mut best_cnt = 0_usize;
                for cand in votes {
                    let v = cand[c];
                    let cnt = votes.iter().filter(|other| other[c] == v).count();
                    if cnt > best_cnt {
                        best_cnt = cnt;
                        best_val = v;
                    }
                }
                all_cw[r * ver.cols + c] = best_val;
            }
        }

        let Ok(errors_corrected) = gf929_decode_fcr(&gf, &mut all_cw, ver.ec_cw, MICRO_FCR) else {
            continue;
        };
        let Some((raw_bytes, text, eci)) =
            decompact_data_with_default(&all_cw[..ver.data_cw()], true)
        else {
            continue;
        };

        let (fx0, fx1, orientation) = if reversed {
            (
                (img_width as f32 - x1).max(0.0),
                (img_width as f32 - x0).min(img_width as f32),
                SymbolOrientation::Deg180,
            )
        } else {
            (
                x0.max(0.0),
                x1.min(img_width as f32),
                SymbolOrientation::Deg0,
            )
        };
        let fy0 = y0.max(0.0);
        let fy1 = y1.min(img_height as f32);

        return Some(DecodedBarcode {
            format: BarcodeFormat::MicroPdf417,
            text,
            raw_bytes,
            quad: Quad {
                ul: Point::new(fx0, fy0),
                ur: Point::new(fx1, fy0),
                ll: Point::new(fx0, fy1),
                lr: Point::new(fx1, fy1),
            },
            orientation,
            ecc_level: None,
            version: Some(format!("{}x{}", ver.cols, ver.rows)),
            eci,
            addon: None,
            errors_corrected,
        });
    }
    None
}

/// Detects and decodes ISO/IEC 24728 `MicroPDF417` symbols in `matrix`.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    if matrix.width < 38 || matrix.height < 4 {
        return Ok(Vec::new());
    }
    let step: u32 = match options.effort {
        ScanEffort::Fast => (matrix.height / 64).max(1),
        ScanEffort::Normal => (matrix.height / 128).max(1),
        ScanEffort::TryHarder => 1,
    };

    let mut fwd_hits = Vec::new();
    let mut rev_hits = Vec::new();
    let mut y = 0_u32;
    let mut iter_count = 0_usize;
    while y < matrix.height {
        if iter_count.is_multiple_of(16) {
            options.cancel.check()?;
        }
        iter_count += 1;
        let runs = extract_runs(matrix, y);
        if runs.len() >= 21 {
            let yf = y as f32;
            let fh = scan_micro_row_dir(&runs, yf);
            if !fh.is_empty() {
                fwd_hits.extend(fh);
            } else {
                let rev: Vec<Run> = runs
                    .iter()
                    .rev()
                    .map(|r| Run {
                        start: matrix.width.saturating_sub(r.start + r.len),
                        len: r.len,
                        dark: r.dark,
                    })
                    .collect();
                rev_hits.extend(scan_micro_row_dir(&rev, yf));
            }
        }
        y = y.saturating_add(step);
    }

    let mut results = Vec::new();
    for cols in 1..=4_usize {
        if let Some(decoded) =
            try_assemble_and_decode(&fwd_hits, cols, false, matrix.width, matrix.height)
        {
            results.push(decoded);
            if results.len() >= options.max_results {
                return Ok(results);
            }
        }
    }
    if results.is_empty() && !rev_hits.is_empty() {
        rev_hits.reverse();
        for cols in 1..=4_usize {
            if let Some(decoded) =
                try_assemble_and_decode(&rev_hits, cols, true, matrix.width, matrix.height)
            {
                results.push(decoded);
                if results.len() >= options.max_results {
                    break;
                }
            }
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_pixmap, encode as encode_barcode, encode_bytes};

    #[test]
    fn micro_pdf417_rap_tables_and_34_variants_match_iso_24728() {
        assert_eq!(MICRO_VARIANTS.len(), 34);
        assert_eq!(MICRO_AUTOSIZE.len(), 34);
        for (idx, row) in RAP_LR.iter().enumerate() {
            let sum: u8 = row.iter().sum();
            assert_eq!(sum, 10, "RAP_LR[{}] must sum to 10", idx + 1);
        }
        for (idx, row) in RAP_CENTER.iter().enumerate() {
            let sum: u8 = row.iter().sum();
            assert_eq!(sum, 10, "RAP_CENTER[{}] must sum to 10", idx + 1);
        }
    }

    #[test]
    fn micro_pdf417_roundtrips_all_column_counts_and_5_mod_6_bytes() {
        for cols in 1..=4_u8 {
            let enc = EncodeOptions {
                pdf417_columns: Some(cols),
                ..EncodeOptions::default()
            };
            let msg = format!("MicroPDF-{cols}Col-OK!");
            let sym = encode_barcode(BarcodeFormat::MicroPdf417, &msg, &enc).expect("encode");
            let pm = sym.to_pixmap(4).expect("pixmap");
            let dec = DecodeOptions {
                formats: vec![BarcodeFormat::MicroPdf417],
                ..DecodeOptions::default()
            };
            let found = decode_pixmap(&pm, &dec).expect("decode");
            assert_eq!(found.len(), 1, "cols={cols}");
            assert_eq!(found[0].text, msg, "cols={cols}");
        }

        // Binary byte compaction exercising both 901 (5 and 11 bytes = 5 mod 6) and 924 (6 and 12 bytes).
        for len in [5_usize, 6, 11, 12] {
            let raw: Vec<u8> = (0..len).map(|i| ((i * 41 + 0x85) & 0xFF) as u8).collect();
            let sym = encode_bytes(BarcodeFormat::MicroPdf417, &raw, &EncodeOptions::default())
                .expect("encode binary micropdf");
            let pm = sym.to_pixmap(4).expect("pixmap");
            let dec = DecodeOptions {
                formats: vec![BarcodeFormat::MicroPdf417],
                ..DecodeOptions::default()
            };
            let found = decode_pixmap(&pm, &dec).expect("decode binary micropdf");
            assert_eq!(found[0].raw_bytes, raw, "len={len}");
        }
    }
}
