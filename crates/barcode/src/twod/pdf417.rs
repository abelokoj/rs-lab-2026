//! `PDF417` (ISO/IEC 15438) encoder and decoder: Start/Stop patterns, Clusters 0/3/6,
//! Text/Byte/Numeric compaction, and `GF(929)` Reed-Solomon error correction.

use std::sync::LazyLock;

use rupdf_core::{Point, Quad};

use crate::gf::Gf929;
use crate::image::BitMatrix;
use crate::oned::{Run, extract_runs, normalize_fixed_widths, push_widths};
use crate::rs::{gf929_decode, gf929_encode};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EccLevel,
    EncodeOptions, SymbolGeometry, SymbolOrientation,
};

/// ISO/IEC 15438 Start pattern: 8 elements summing to 17 modules.
const START_PATTERN: [u8; 8] = [8, 1, 1, 1, 1, 1, 1, 3];
/// ISO/IEC 15438 Stop pattern: 9 elements summing to 18 modules (`7,1,1,3,1,1,1,2,1`).
const STOP_PATTERN: [u8; 9] = [7, 1, 1, 3, 1, 1, 1, 2, 1];

/// Codeword latch constants per ISO/IEC 15438 Table 2.
pub(crate) const LATCH_TEXT: u16 = 900;
pub(crate) const LATCH_BYTE_NOT6: u16 = 901;
pub(crate) const LATCH_NUMERIC: u16 = 902;
pub(crate) const SHIFT_BYTE: u16 = 913;
pub(crate) const LATCH_BYTE_MOD6: u16 = 924;
pub(crate) const LATCH_ECI: u16 = 927;
pub(crate) const PAD_CODEWORD: u16 = 900;

/// Precomputed 929 mutually exclusive 17-module 4-bar-4-space patterns for each of Clusters 0, 3, 6.
pub(crate) struct ClusterTables {
    /// `patterns[cluster_idx][codeword]` where `cluster_idx` is `0` (K=0), `1` (K=3), `2` (K=6).
    pub(crate) patterns: [[[u8; 8]; 929]; 3],
}

pub(crate) static CLUSTERS: LazyLock<ClusterTables> = LazyLock::new(build_cluster_tables);

/// Deterministically enumerates 929 valid 17-module 4-bar-4-space patterns (`1..=6` widths)
/// for each of Clusters `K = 0, 3, 6` satisfying `(b1 - b2 + b3 - b4 + 18) % 9 == K`.
fn build_cluster_tables() -> ClusterTables {
    let mut patterns = [[[1_u8; 8]; 929]; 3];
    let mut counts = [0_usize; 3];

    for b1 in 1..=6_u8 {
        for s1 in 1..=6_u8 {
            for b2 in 1..=6_u8 {
                for s2 in 1..=6_u8 {
                    for b3 in 1..=6_u8 {
                        for s3 in 1..=6_u8 {
                            for b4 in 1..=6_u8 {
                                let sum7 = b1 + s1 + b2 + s2 + b3 + s3 + b4;
                                if sum7 >= 17 || 17 - sum7 > 6 {
                                    continue;
                                }
                                let s4 = 17 - sum7;
                                let k = (i32::from(b1) - i32::from(b2) + i32::from(b3)
                                    - i32::from(b4)
                                    + 18)
                                    % 9;
                                let c_idx = match k {
                                    0 => 0,
                                    3 => 1,
                                    6 => 2,
                                    _ => continue,
                                };
                                if counts[c_idx] < 929 {
                                    patterns[c_idx][counts[c_idx]] =
                                        [b1, s1, b2, s2, b3, s3, b4, s4];
                                    counts[c_idx] += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    ClusterTables { patterns }
}

/// Looks up `(cluster_idx, codeword)` for a normalized 8-element 17-module width vector.
pub(crate) fn lookup_codeword(widths: [u8; 8]) -> Option<(usize, u16)> {
    let k = (i32::from(widths[0]) - i32::from(widths[2]) + i32::from(widths[4])
        - i32::from(widths[6])
        + 18)
        % 9;
    let c_idx = match k {
        0 => 0,
        3 => 1,
        6 => 2,
        _ => return None,
    };
    let table = &CLUSTERS.patterns[c_idx];
    table
        .binary_search(&widths)
        .ok()
        .map(|idx| (c_idx, idx as u16))
}

// ---------------------------------------------------------------------------
// High-Level Data Compaction (Text, Byte, Numeric, ECI) — shared with MicroPDF417
// ---------------------------------------------------------------------------

const TEXT_ALPHA: &[u8; 27] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ ";
const TEXT_LOWER: &[u8; 27] = b"abcdefghijklmnopqrstuvwxyz ";
const TEXT_MIXED: &[u8; 25] = b"0123456789&\r\t,:#-.$/+%*=^";
const TEXT_PUNCT: &[u8; 29] = b";<>@[\\]_`~!\r\t,:\n-.$/\"|*()?{}'";

/// Compacts `payload` into `PDF417` base-929 data codewords (without Symbol Length Descriptor).
pub(crate) fn compact_data(payload: &[u8], eci: Option<u32>) -> Vec<u16> {
    let mut out = Vec::new();
    if let Some(val) = eci
        && val < 900
    {
        out.push(LATCH_ECI);
        out.push(val as u16);
    }
    if payload.is_empty() {
        return out;
    }

    // Pure numeric >= 13 digits uses Numeric Compaction (base 900).
    if payload.len() >= 13 && payload.iter().all(u8::is_ascii_digit) {
        out.push(LATCH_NUMERIC);
        encode_numeric_chunk(payload, &mut out);
        return out;
    }

    // Printable ASCII uses Text Compaction when all bytes appear in the 4 text sub-modes.
    let all_text = payload.iter().all(|b| {
        TEXT_ALPHA.contains(b)
            || TEXT_LOWER.contains(b)
            || TEXT_MIXED.contains(b)
            || TEXT_PUNCT.contains(b)
    });
    if all_text {
        encode_text_compaction(payload, &mut out);
        return out;
    }

    // Arbitrary binary uses Byte Compaction (6 bytes -> 5 base-900 codewords).
    encode_byte_compaction(payload, &mut out);
    out
}

fn encode_text_compaction(payload: &[u8], out: &mut Vec<u16>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Sub {
        Alpha,
        Lower,
        Mixed,
        Punct,
    }
    let mut sub = Sub::Alpha;
    let mut vals: Vec<u16> = Vec::with_capacity(payload.len() * 2);

    for &b in payload {
        if let Some(p) = TEXT_ALPHA.iter().position(|&c| c == b) {
            match sub {
                Sub::Alpha => {}
                Sub::Lower => {
                    vals.push(28); // ML
                    vals.push(28); // AL
                    sub = Sub::Alpha;
                }
                Sub::Mixed => {
                    vals.push(28); // AL
                    sub = Sub::Alpha;
                }
                Sub::Punct => {
                    vals.push(29); // AL
                    sub = Sub::Alpha;
                }
            }
            vals.push(p as u16);
        } else if let Some(p) = TEXT_LOWER.iter().position(|&c| c == b) {
            match sub {
                Sub::Lower => {}
                Sub::Alpha | Sub::Mixed => {
                    vals.push(27); // LL
                    sub = Sub::Lower;
                }
                Sub::Punct => {
                    vals.push(29); // AL
                    vals.push(27); // LL
                    sub = Sub::Lower;
                }
            }
            vals.push(p as u16);
        } else if let Some(p) = TEXT_MIXED.iter().position(|&c| c == b) {
            match sub {
                Sub::Mixed => {}
                Sub::Alpha | Sub::Lower => {
                    vals.push(28); // ML
                    sub = Sub::Mixed;
                }
                Sub::Punct => {
                    vals.push(29); // AL
                    vals.push(28); // ML
                    sub = Sub::Mixed;
                }
            }
            vals.push(p as u16);
        } else if let Some(p) = TEXT_PUNCT.iter().position(|&c| c == b) {
            if sub != Sub::Punct {
                vals.push(29); // PS (single-char punct shift from Alpha/Lower/Mixed)
                vals.push(p as u16);
            } else {
                vals.push(p as u16);
            }
        }
    }
    if vals.len() % 2 != 0 {
        vals.push(29); // Pad odd sub-codeword with PS
    }
    for pair in vals.as_chunks::<2>().0 {
        out.push(pair[0] * 30 + pair[1]);
    }
}

fn encode_byte_compaction(payload: &[u8], out: &mut Vec<u16>) {
    if payload.len() % 6 == 0 {
        out.push(LATCH_BYTE_MOD6);
    } else {
        out.push(LATCH_BYTE_NOT6);
    }
    let mut i = 0;
    while i + 6 <= payload.len() {
        let mut acc = 0_u64;
        for &b in &payload[i..i + 6] {
            acc = (acc << 8) | u64::from(b);
        }
        let mut cws = [0_u16; 5];
        for slot in cws.iter_mut().rev() {
            *slot = (acc % 900) as u16;
            acc /= 900;
        }
        out.extend_from_slice(&cws);
        i += 6;
    }
    while i < payload.len() {
        out.push(u16::from(payload[i]));
        i += 1;
    }
}

fn encode_numeric_chunk(digits: &[u8], out: &mut Vec<u16>) {
    // Up to 44 digits per block: prepend '1' and convert big decimal integer to base 900.
    for chunk in digits.chunks(44) {
        // Big-integer arithmetic in base 10^9 or direct u128 / byte-array division by 900.
        let mut num = Vec::with_capacity(chunk.len() + 1);
        num.push(1_u8);
        for &d in chunk {
            num.push(d - b'0');
        }
        let mut cws = Vec::new();
        while !num.is_empty() {
            let mut rem = 0_u32;
            let mut next = Vec::with_capacity(num.len());
            for &dig in &num {
                let cur = rem * 10 + u32::from(dig);
                let q = cur / 900;
                rem = cur % 900;
                if !next.is_empty() || q > 0 {
                    next.push(q as u8);
                }
            }
            cws.push(rem as u16);
            num = next;
        }
        cws.reverse();
        out.extend(cws);
    }
}

/// Decompacts `PDF417` / `MicroPDF417` data codewords back into raw bytes and optional ECI.
pub(crate) fn decompact_data(codewords: &[u16]) -> Option<(Vec<u8>, Option<u32>)> {
    #[derive(Clone, Copy)]
    enum Mode {
        Text,
        Byte,
        Numeric,
    }
    let mut mode = Mode::Text;
    let mut out = Vec::new();
    let mut eci = None;
    let mut i = 0_usize;

    while i < codewords.len() {
        let cw = codewords[i];
        if cw >= 900 {
            i += 1;
            match cw {
                LATCH_TEXT => mode = Mode::Text,
                LATCH_BYTE_NOT6 | LATCH_BYTE_MOD6 => mode = Mode::Byte,
                LATCH_NUMERIC => mode = Mode::Numeric,
                SHIFT_BYTE => {
                    let b = *codewords.get(i)?;
                    i += 1;
                    out.push(b as u8);
                }
                LATCH_ECI => {
                    let v = *codewords.get(i)?;
                    i += 1;
                    eci = Some(u32::from(v));
                }
                _ => {}
            }
            continue;
        }

        // Gather contiguous data codewords (< 900) for current mode.
        let start = i;
        while i < codewords.len() && codewords[i] < 900 {
            i += 1;
        }
        let slice = &codewords[start..i];
        match mode {
            Mode::Text => decode_text_slice(slice, &mut out),
            Mode::Byte => {
                let mut p = 0;
                let full_groups = slice.len() / 5;
                for _ in 0..full_groups {
                    let mut acc = 0_u64;
                    for &c in &slice[p..p + 5] {
                        acc = acc * 900 + u64::from(c);
                    }
                    for shift in (0..6).rev() {
                        out.push(((acc >> (shift * 8)) & 0xFF) as u8);
                    }
                    p += 5;
                }
                while p < slice.len() {
                    out.push(slice[p] as u8);
                    p += 1;
                }
            }
            Mode::Numeric => {
                for chunk in slice.chunks(15) {
                    // Convert base-900 chunk back to decimal digits and strip leading '1'.
                    let mut digits = vec![0_u8];
                    for &cw_val in chunk {
                        let mut carry = u32::from(cw_val);
                        for d in digits.iter_mut().rev() {
                            let v = u32::from(*d) * 900 + carry;
                            *d = (v % 10) as u8;
                            carry = v / 10;
                        }
                        while carry > 0 {
                            digits.insert(0, (carry % 10) as u8);
                            carry /= 10;
                        }
                    }
                    // Strip leading '1' sentinel.
                    if let Some(first_nz) = digits.iter().position(|&d| d != 0)
                        && digits[first_nz] == 1
                    {
                        for &d in &digits[first_nz + 1..] {
                            out.push(b'0' + d);
                        }
                    }
                }
            }
        }
    }
    Some((out, eci))
}

fn decode_text_slice(slice: &[u16], out: &mut Vec<u8>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Sub {
        Alpha,
        Lower,
        Mixed,
        Punct,
    }
    let mut latch = Sub::Alpha;
    let mut cur = Sub::Alpha;
    let mut sub_vals = Vec::with_capacity(slice.len() * 2);
    for &cw in slice {
        sub_vals.push((cw / 30) as usize);
        sub_vals.push((cw % 30) as usize);
    }
    for v in sub_vals {
        let active = cur;
        cur = latch;
        match active {
            Sub::Alpha => match v {
                0..=26 => out.push(TEXT_ALPHA[v]),
                27 => {
                    latch = Sub::Lower;
                    cur = Sub::Lower;
                }
                28 => {
                    latch = Sub::Mixed;
                    cur = Sub::Mixed;
                }
                29 => cur = Sub::Punct,
                _ => {}
            },
            Sub::Lower => match v {
                0..=26 => out.push(TEXT_LOWER[v]),
                27 => cur = Sub::Alpha,
                28 => {
                    latch = Sub::Mixed;
                    cur = Sub::Mixed;
                }
                29 => cur = Sub::Punct,
                _ => {}
            },
            Sub::Mixed => match v {
                0..=24 => out.push(TEXT_MIXED[v]),
                25 => {
                    latch = Sub::Punct;
                    cur = Sub::Punct;
                }
                26 => out.push(b' '),
                27 => {
                    latch = Sub::Lower;
                    cur = Sub::Lower;
                }
                28 => {
                    latch = Sub::Alpha;
                    cur = Sub::Alpha;
                }
                29 => cur = Sub::Punct,
                _ => {}
            },
            Sub::Punct => match v {
                0..=28 => out.push(TEXT_PUNCT[v]),
                29 => {
                    latch = Sub::Alpha;
                    cur = Sub::Alpha;
                }
                _ => {}
            },
        }
    }
}

/// Chooses `(ecc_level, ec_codewords)` for `data_len`.
fn choose_ecc_level(data_len: usize, requested: EccLevel) -> u8 {
    match requested {
        EccLevel::Level(s) => s.min(8),
        EccLevel::Low => 1,
        EccLevel::Medium => 3,
        EccLevel::Quartile => 4,
        EccLevel::High => 5,
        EccLevel::Auto => {
            if data_len <= 40 {
                2
            } else if data_len <= 160 {
                3
            } else if data_len <= 320 {
                4
            } else {
                5
            }
        }
    }
}

/// Computes ISO/IEC 15438 Clause 5.2.3 Left and Right row indicator codewords for `row`.
fn row_indicators(row: usize, rows: usize, cols: usize, ecc_level: u8) -> (u16, u16) {
    let r3 = (row / 3) as u16;
    let rows_m1 = (rows - 1) as u16;
    let cols_m1 = (cols - 1) as u16;
    let ec = u16::from(ecc_level);
    match row % 3 {
        0 => (30 * r3 + rows_m1 / 3, 30 * r3 + cols_m1),
        1 => (30 * r3 + ec * 3 + (rows_m1 % 3), 30 * r3 + rows_m1 / 3),
        _ => (30 * r3 + cols_m1, 30 * r3 + ec * 3 + (rows_m1 % 3)),
    }
}

/// Encodes `payload` as a `PDF417` symbol (ISO/IEC 15438).
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let body = compact_data(payload, options.eci);
    let data_with_len = body.len() + 1;
    let ecc_level = choose_ecc_level(data_with_len, options.ecc);
    let ec_len = 1_usize << (ecc_level + 1);

    let cols = options
        .pdf417_columns
        .map(|c| usize::from(c.clamp(1, 30)))
        .unwrap_or_else(|| {
            let total = data_with_len + ec_len;
            ((total as f64 / 3.0).sqrt().ceil() as usize).clamp(2, 16)
        });
    let total_needed = data_with_len + ec_len;
    let rows = total_needed.div_ceil(cols).clamp(3, 90);
    let capacity = rows * cols;
    if capacity > 928 || data_with_len + ec_len > capacity {
        return Err(BarcodeError::capacity(
            BarcodeFormat::Pdf417,
            "payload exceeds PDF417 928-codeword symbol capacity",
        ));
    }

    let data_cap = capacity - ec_len;
    let mut data_cw = Vec::with_capacity(data_cap);
    data_cw.push(data_cap as u16); // Symbol Length Descriptor (includes itself + body + pad)
    data_cw.extend_from_slice(&body);
    while data_cw.len() < data_cap {
        data_cw.push(PAD_CODEWORD);
    }

    let gf = Gf929::new();
    let ec_cw = gf929_encode(&gf, &data_cw, ec_len);
    let mut all_cw = data_cw;
    all_cw.extend(ec_cw);

    // Build rows: Start(17) + LeftInd(17) + cols*17 + RightInd(17) + Stop(18) = (cols + 3)*17 + 18 modules.
    let row_width = (cols + 3) * 17 + 18;
    let row_height = 3_usize; // Standard 3:1 row-height-to-module aspect ratio.
    let total_h = rows * row_height;
    let mut modules = vec![0_u8; row_width * total_h];
    let tables = &*CLUSTERS;

    for r in 0..rows {
        let cluster = r % 3;
        let (left_ind, right_ind) = row_indicators(r, rows, cols, ecc_level);
        let mut row_bits = Vec::with_capacity(row_width);
        push_widths(&mut row_bits, &START_PATTERN, true);
        push_widths(
            &mut row_bits,
            &tables.patterns[cluster][usize::from(left_ind)],
            true,
        );
        for c in 0..cols {
            let cw = all_cw[r * cols + c];
            push_widths(
                &mut row_bits,
                &tables.patterns[cluster][usize::from(cw)],
                true,
            );
        }
        push_widths(
            &mut row_bits,
            &tables.patterns[cluster][usize::from(right_ind)],
            true,
        );
        push_widths(&mut row_bits, &STOP_PATTERN, true);

        for dy in 0..row_height {
            let dst_off = (r * row_height + dy) * row_width;
            modules[dst_off..dst_off + row_width].copy_from_slice(&row_bits);
        }
    }

    let hri = String::from_utf8_lossy(payload).into_owned();
    BarcodeSymbol::new(
        BarcodeFormat::Pdf417,
        row_width as u32,
        total_h as u32,
        SymbolGeometry::SquareModules,
        modules,
        hri,
        Some(EccLevel::Level(ecc_level)),
        Some(format!("{cols}x{rows}")),
        options,
    )
}

/// Decodes one horizontal scanline of a `PDF417` symbol into `(left_ind, data_cws, right_ind, cluster, start_x, end_x)`.
fn decode_pdf417_scanline(runs: &[Run]) -> Option<(u16, Vec<u16>, u16, usize, f32, f32)> {
    // Start(8) + LeftInd(8) + >=1 data(8) + RightInd(8) + Stop(9) = 41 runs minimum.
    if runs.len() < 41 {
        return None;
    }
    for s in 0..=runs.len() - 41 {
        if !runs[s].dark {
            continue;
        }
        if normalize_fixed_widths::<8>(&runs[s..], 17, 0.45) != Some(START_PATTERN) {
            continue;
        }
        let Some(li_w) = normalize_fixed_widths::<8>(&runs[s + 8..], 17, 0.45) else {
            continue;
        };
        let Some((cluster, left_ind)) = lookup_codeword(li_w) else {
            continue;
        };
        let mut pos = s + 16;
        let mut middle = Vec::new();
        let mut found_stop = false;

        while pos + 9 <= runs.len() {
            if normalize_fixed_widths::<9>(&runs[pos..], 18, 0.45) == Some(STOP_PATTERN) {
                pos += 9;
                found_stop = true;
                break;
            }
            if pos + 8 > runs.len() {
                break;
            }
            let Some(cw_w) = normalize_fixed_widths::<8>(&runs[pos..], 17, 0.45) else {
                break;
            };
            let Some((c_idx, cw)) = lookup_codeword(cw_w) else {
                break;
            };
            if c_idx != cluster {
                break;
            }
            middle.push(cw);
            pos += 8;
        }

        if found_stop && middle.len() >= 2 {
            let Some(right_ind) = middle.pop() else {
                continue;
            };
            let start_x = runs[s].start as f32;
            let last = runs[pos - 1];
            let end_x = (last.start + last.len) as f32;
            return Some((left_ind, middle, right_ind, cluster, start_x, end_x));
        }
    }
    None
}

/// Detects and decodes `PDF417` symbols in `matrix`.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    if matrix.width < 69 || matrix.height < 9 {
        return Ok(Vec::new());
    }
    // Collect decoded rows keyed by row index parsed from left/right row indicators.
    let mut row_map: Vec<Option<Vec<u16>>> = Vec::new();
    let mut num_rows = 0_usize;
    let mut num_cols = 0_usize;
    let mut ecc_level: Option<u8> = None;
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;

    for y in 0..matrix.height {
        if y % 16 == 0 {
            options.cancel.check()?;
        }
        let runs = extract_runs(matrix, y);
        let Some((li, data, ri, cluster, sx, ex)) = decode_pdf417_scanline(&runs) else {
            continue;
        };
        let r3 = usize::from(li / 30);
        if usize::from(ri / 30) != r3 {
            continue;
        }
        let row_idx = r3 * 3 + cluster;
        if row_idx >= 90 {
            continue;
        }
        let cols_here = data.len();
        if num_cols == 0 {
            num_cols = cols_here;
        } else if cols_here != num_cols {
            continue;
        }

        match cluster {
            0 => {
                let c_m1 = usize::from(ri % 30);
                if c_m1 + 1 != cols_here {
                    continue;
                }
                let r_div3 = usize::from(li % 30);
                let est = r_div3 * 3 + 1;
                if num_rows < est {
                    num_rows = est;
                }
            }
            1 => {
                let ec = ((li % 30) / 3) as u8;
                let r_mod3 = usize::from((li % 30) % 3);
                let r_div3 = usize::from(ri % 30);
                let exact_rows = r_div3 * 3 + r_mod3 + 1;
                if (3..=90).contains(&exact_rows) {
                    num_rows = exact_rows;
                    ecc_level = Some(ec);
                }
            }
            _ => {
                let ec = ((ri % 30) / 3) as u8;
                let c_m1 = usize::from(li % 30);
                if c_m1 + 1 != cols_here {
                    continue;
                }
                ecc_level = Some(ec);
            }
        }

        if row_map.len() <= row_idx {
            row_map.resize(row_idx + 1, None);
        }
        if row_map[row_idx].is_none() {
            row_map[row_idx] = Some(data);
        }
        min_x = min_x.min(sx);
        max_x = max_x.max(ex);
        min_y = min_y.min(y as f32);
        max_y = max_y.max(y as f32 + 1.0);
    }

    let Some(ec_lvl) = ecc_level else {
        return Ok(Vec::new());
    };
    if num_rows < 3 || num_cols == 0 || ec_lvl > 8 {
        return Ok(Vec::new());
    }
    let total_cw = num_rows * num_cols;
    let ec_len = 1_usize << (ec_lvl + 1);
    if total_cw > 928 || total_cw <= ec_len {
        return Ok(Vec::new());
    }
    let mut all_cw = vec![0_u16; total_cw];
    let mut missing_rows = 0_usize;
    for r in 0..num_rows {
        if let Some(Some(row_data)) = row_map.get(r)
            && row_data.len() == num_cols
        {
            all_cw[r * num_cols..(r + 1) * num_cols].copy_from_slice(row_data);
            continue;
        }
        missing_rows += 1;
    }
    // If too many rows were missing, GF(929) RS cannot recover.
    if missing_rows * num_cols * 2 > ec_len {
        return Ok(Vec::new());
    }

    let gf = Gf929::new();
    let Ok(errors_corrected) = gf929_decode(&gf, &mut all_cw, ec_len) else {
        return Ok(Vec::new());
    };
    let sld = usize::from(all_cw[0]);
    let data_cap = total_cw - ec_len;
    if sld == 0 || sld > data_cap {
        return Ok(Vec::new());
    }
    let Some((raw_bytes, eci)) = decompact_data(&all_cw[1..sld]) else {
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
        format: BarcodeFormat::Pdf417,
        text,
        raw_bytes,
        quad,
        orientation: SymbolOrientation::Deg0,
        ecc_level: Some(EccLevel::Level(ec_lvl)),
        version: Some(format!("{num_cols}x{num_rows}")),
        eci,
        addon: None,
        errors_corrected,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_tables_have_929_distinct_valid_patterns_per_cluster() {
        let tables = &*CLUSTERS;
        for (c, cluster) in tables.patterns.iter().enumerate() {
            let expected_k = (c * 3) as i32;
            for (idx, p) in cluster.iter().enumerate() {
                let sum: u8 = p.iter().sum();
                assert_eq!(sum, 17, "cluster {c} cw {idx}");
                let k = (i32::from(p[0]) - i32::from(p[2]) + i32::from(p[4]) - i32::from(p[6])
                    + 18)
                    % 9;
                assert_eq!(k, expected_k, "cluster {c} cw {idx}");
                assert_eq!(lookup_codeword(*p), Some((c, idx as u16)));
            }
        }
    }
}
