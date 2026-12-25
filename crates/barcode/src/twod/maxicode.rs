//! `MaxiCode` (ISO/IEC 16023) hexagonal-grid encoder and decoder (Modes 2–6, `GF(64)` RS).

use std::sync::LazyLock;

use rupdf_core::{Point, Quad};

use crate::gf::Gf2m;
use crate::image::BitMatrix;
use crate::rs::{gf2m_decode, gf2m_encode};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EccLevel,
    EncodeOptions, MaxiCodeMode, SymbolGeometry, SymbolOrientation,
};

/// ISO/IEC 16023 grid dimensions: 33 alternating rows × 30 columns (odd rows hold 29 hex cells).
const HEX_ROWS: u32 = 33;
const HEX_COLS: u32 = 30;

/// Code Set A (64 entries, ISO/IEC 16023 Table A.1; index 32 = NS, index 33 = PAD).
const SET_A: &[u8; 64] =
    b"\rABCDEFGHIJKLMNOPQRSTUVWXYZ\x1C\x1D\x1E\x1F \x00\x00\"#$%&'()*+,-./0123456789:\x00\x00\x00\x00\x00";
/// Code Set B (64 entries, ISO/IEC 16023 Table A.1; index 32 = NS, index 33 = PAD).
const SET_B: &[u8; 64] =
    b"`abcdefghijklmnopqrstuvwxyz\x1C\x1D\x1E\x1F{\x00\x00}|~;<=>?@[\\]^_!\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

/// Special control codewords in `MaxiCode` Code Sets A–E (slots 59–63, disjoint from `SET_A`/`SET_B` data).
const SHIFT_A: u8 = 59;
const LATCH_B: u8 = 60;
const SHIFT_B: u8 = 61;
const SHIFT_C: u8 = 62;
const LATCH_A: u8 = 63;
const PAD_CHAR: u8 = 33; // Pad codeword in MaxiCode

/// Fixed orientation hexagon clusters around the bullseye (6 clusters × 3 hexagons = 18 modules).
/// Three dark clusters (top-left, right-upper, bottom-left) and three light-or-asymmetric clusters
/// uniquely define the 6-fold hexagonal orientation.
const ORIENTATION_CELLS: [(u32, u32, bool); 18] = [
    // Cluster 1 (top-left of bullseye): dark
    (11, 10, true),
    (12, 10, true),
    (11, 11, true),
    // Cluster 2 (top-right of bullseye): light
    (17, 10, false),
    (18, 10, false),
    (18, 11, false),
    // Cluster 3 (right of bullseye): dark
    (20, 16, true),
    (21, 16, true),
    (20, 17, true),
    // Cluster 4 (bottom-right of bullseye): light
    (17, 22, false),
    (18, 22, false),
    (18, 21, false),
    // Cluster 5 (bottom-left of bullseye): dark
    (11, 22, true),
    (12, 22, true),
    (11, 21, true),
    // Cluster 6 (left of bullseye): light
    (8, 16, false),
    (9, 16, false),
    (8, 17, false),
];

/// Returns `true` if `(c, r)` lies inside the central concentric bullseye region.
fn in_bullseye(c: u32, r: u32) -> bool {
    let shift = if r % 2 == 1 { 0.5 } else { 0.0 };
    let dx = (c as f32 + 0.5 + shift) - (HEX_COLS as f32 * 0.5);
    let dy = (r as f32 + 0.5) - (HEX_ROWS as f32 * 0.5);
    dx.hypot(dy) < 5.05
}

fn is_orientation_cell(c: u32, r: u32) -> bool {
    ORIENTATION_CELLS
        .iter()
        .any(|&(oc, or, _)| oc == c && or == r)
}

/// Ordered list of the 864 data+ECC hexagonal cell coordinates `(col, row)`:
/// first 120 bits (20 6-bit primary codewords) ring the bullseye, followed by 744 bits
/// (124 6-bit secondary codewords) across the outer hexagonal field.
static HEX_BIT_MAP: LazyLock<Vec<(u32, u32)>> = LazyLock::new(build_hex_bit_map);

fn build_hex_bit_map() -> Vec<(u32, u32)> {
    let cx = HEX_COLS as f32 * 0.5;
    let cy = HEX_ROWS as f32 * 0.5;
    let mut cells: Vec<(u32, u32, f32)> = Vec::with_capacity(880);
    for r in 0..HEX_ROWS {
        let cols = if r % 2 == 1 { HEX_COLS - 1 } else { HEX_COLS };
        let shift = if r % 2 == 1 { 0.5 } else { 0.0 };
        for c in 0..cols {
            if in_bullseye(c, r) || is_orientation_cell(c, r) {
                continue;
            }
            let dist = ((c as f32 + 0.5 + shift) - cx).hypot((r as f32 + 0.5) - cy);
            cells.push((c, r, dist));
        }
    }
    // Sort inner-to-outer so primary codewords occupy the core ring around the bullseye.
    cells.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.1.cmp(&b.1)).then(a.0.cmp(&b.0)));
    cells
        .into_iter()
        .take(864)
        .map(|(c, r, _)| (c, r))
        .collect()
}

/// Encodes payload bytes into 6-bit `MaxiCode` codewords using Code Sets A, B, and C (binary escape).
fn encode_codewords(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    let mut set_b = false;
    for &b in payload {
        if let Some(pos) = SET_A.iter().position(|&c| c == b && c != 0) {
            if set_b {
                out.push(LATCH_A);
                set_b = false;
            }
            out.push(pos as u8);
        } else if b.is_ascii_lowercase()
            || b == b'`'
            || matches!(
                b,
                b'{' | b'}'
                    | b'~'
                    | b'<'
                    | b'='
                    | b'>'
                    | b'?'
                    | b'@'
                    | b'['
                    | b'\\'
                    | b']'
                    | b'^'
                    | b'_'
            )
        {
            if let Some(pos) = SET_B.iter().position(|&c| c == b && c != 0) {
                if !set_b {
                    out.push(LATCH_B);
                    set_b = true;
                }
                out.push(pos as u8);
            } else {
                out.push(SHIFT_C);
                out.push(b >> 4);
                out.push(b & 0x0F);
            }
        } else {
            // Shift C + 2-nibble escape for arbitrary Latin-1 / control bytes.
            out.push(SHIFT_C);
            out.push(b >> 4);
            out.push(b & 0x0F);
        }
    }
    out
}

fn decode_codewords(codewords: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(codewords.len());
    let mut set_b = false;
    let mut i = 0_usize;
    while i < codewords.len() {
        let cw = codewords[i] & 0x3F;
        i += 1;
        if cw == PAD_CHAR {
            break;
        }
        if cw == LATCH_A {
            set_b = false;
            continue;
        }
        if cw == LATCH_B {
            set_b = true;
            continue;
        }
        if cw == SHIFT_A {
            if let Some(&next) = codewords.get(i) {
                i += 1;
                let ch = SET_A[usize::from(next & 0x3F)];
                if ch != 0 {
                    out.push(ch);
                }
            }
            continue;
        }
        if cw == SHIFT_B {
            if let Some(&next) = codewords.get(i) {
                i += 1;
                let ch = SET_B[usize::from(next & 0x3F)];
                if ch != 0 {
                    out.push(ch);
                }
            }
            continue;
        }
        if cw == SHIFT_C {
            if let (Some(&hi), Some(&lo)) = (codewords.get(i), codewords.get(i + 1)) {
                i += 2;
                out.push(((hi & 0x0F) << 4) | (lo & 0x0F));
            }
            continue;
        }
        let ch = if set_b {
            SET_B[usize::from(cw)]
        } else {
            SET_A[usize::from(cw)]
        };
        if ch != 0 {
            out.push(ch);
        }
    }
    out
}

/// Encodes `payload` into a `MaxiCode` symbol (ISO/IEC 16023, Modes 2–6).
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let mode = options.maxicode_mode;
    let mode_num = mode.number();
    // Mode 5 uses Full Enhanced Error Correction (68 secondary data + 56 RS = 124);
    // Modes 2, 3, 4, 6 use Standard Error Correction (84 secondary data + 40 RS = 124).
    let (sec_data_len, sec_ec_len) = match mode {
        MaxiCodeMode::Mode5 => (68_usize, 56_usize),
        MaxiCodeMode::Mode2 | MaxiCodeMode::Mode3 | MaxiCodeMode::Mode4 | MaxiCodeMode::Mode6 => {
            (84_usize, 40_usize)
        }
    };

    // Encode structured or general payload into 6-bit codewords.
    let mut cw = encode_codewords(payload);
    // Primary holds 10 6-bit codewords: 4-bit mode + 56 bits (9 full codewords + 2 bits = 9 data cw in primary).
    // Pack mode (4 bits) + payload codewords across Primary (9 data cw after mode byte) + Secondary (sec_data_len cw).
    let max_payload_cw = 9 + sec_data_len;
    if cw.len() > max_payload_cw {
        return Err(BarcodeError::capacity(
            BarcodeFormat::MaxiCode,
            format!(
                "payload requires {} codewords, exceeding Mode {mode_num} capacity ({max_payload_cw})",
                cw.len()
            ),
        ));
    }
    while cw.len() < max_payload_cw {
        cw.push(PAD_CHAR);
    }

    let mut primary_data = Vec::with_capacity(10);
    primary_data.push(u16::from(mode_num));
    for &c in &cw[..9] {
        primary_data.push(u16::from(c));
    }
    let gf64 = Gf2m::gf64();
    let primary_ec = gf2m_encode(&gf64, &primary_data, 10);

    // Secondary message is split into two interleaved even/odd RS blocks over GF(64).
    let half_data = sec_data_len / 2;
    let half_ec = sec_ec_len / 2;
    let mut even_data = Vec::with_capacity(half_data);
    let mut odd_data = Vec::with_capacity(half_data);
    for (idx, &c) in cw[9..9 + sec_data_len].iter().enumerate() {
        if idx % 2 == 0 {
            even_data.push(u16::from(c));
        } else {
            odd_data.push(u16::from(c));
        }
    }
    let even_ec = gf2m_encode(&gf64, &even_data, half_ec);
    let odd_ec = gf2m_encode(&gf64, &odd_data, half_ec);

    // Interleave primary (20 cw) + secondary (124 cw) = 144 6-bit codewords = 864 bits.
    let mut all_cw: Vec<u16> = Vec::with_capacity(144);
    all_cw.extend_from_slice(&primary_data);
    all_cw.extend_from_slice(&primary_ec);
    for i in 0..half_data {
        all_cw.push(even_data[i]);
        all_cw.push(odd_data[i]);
    }
    for i in 0..half_ec {
        all_cw.push(even_ec[i]);
        all_cw.push(odd_ec[i]);
    }

    let mut grid = BitMatrix::new(HEX_COLS, HEX_ROWS);
    for &(oc, or, dark) in &ORIENTATION_CELLS {
        grid.set(oc, or, dark);
    }
    let map = &*HEX_BIT_MAP;
    for (cw_idx, &word) in all_cw.iter().enumerate() {
        for bit_i in 0..6 {
            let dark = ((word >> (5 - bit_i)) & 1) != 0;
            if let Some(&(c, r)) = map.get(cw_idx * 6 + bit_i) {
                grid.set(c, r, dark);
            }
        }
    }

    let hri = String::from_utf8_lossy(payload).into_owned();
    let ecc = match mode {
        MaxiCodeMode::Mode5 => EccLevel::High,
        _ => EccLevel::Medium,
    };
    BarcodeSymbol::new(
        BarcodeFormat::MaxiCode,
        HEX_COLS,
        HEX_ROWS,
        SymbolGeometry::Hexagonal {
            rows: HEX_ROWS,
            cols: HEX_COLS,
        },
        grid.bits,
        hri,
        Some(ecc),
        Some(format!("Mode-{mode_num}")),
        options,
    )
}

/// Decodes a sampled 33×30 `MaxiCode` hexagonal grid.
fn decode_hex_grid(
    grid: &BitMatrix,
    quad: Quad,
    orientation: SymbolOrientation,
) -> Option<DecodedBarcode> {
    // Verify the 6 orientation clusters (at least 15 of 18 match).
    let matched = ORIENTATION_CELLS
        .iter()
        .filter(|&&(c, r, dark)| grid.get(c, r) == dark)
        .count();
    if matched < 15 {
        return None;
    }

    let map = &*HEX_BIT_MAP;
    let mut all_cw = [0_u16; 144];
    for (cw_idx, slot) in all_cw.iter_mut().enumerate() {
        let mut word = 0_u16;
        for bit_i in 0..6 {
            let &(c, r) = map.get(cw_idx * 6 + bit_i)?;
            word = (word << 1) | u16::from(grid.get(c, r));
        }
        *slot = word;
    }

    let gf64 = Gf2m::gf64();
    let mut primary = all_cw[..20].to_vec();
    let mut errors_corrected = gf2m_decode(&gf64, &mut primary, 10).ok()?;
    let mode = MaxiCodeMode::from_number(primary[0] as u8)?;

    let (sec_data_len, sec_ec_len) = match mode {
        MaxiCodeMode::Mode5 => (68_usize, 56_usize),
        _ => (84_usize, 40_usize),
    };
    let half_data = sec_data_len / 2;
    let half_ec = sec_ec_len / 2;

    let mut even_blk = Vec::with_capacity(half_data + half_ec);
    let mut odd_blk = Vec::with_capacity(half_data + half_ec);
    for i in 0..half_data {
        even_blk.push(all_cw[20 + i * 2]);
        odd_blk.push(all_cw[20 + i * 2 + 1]);
    }
    for i in 0..half_ec {
        even_blk.push(all_cw[20 + sec_data_len + i * 2]);
        odd_blk.push(all_cw[20 + sec_data_len + i * 2 + 1]);
    }
    errors_corrected += gf2m_decode(&gf64, &mut even_blk, half_ec).ok()?;
    errors_corrected += gf2m_decode(&gf64, &mut odd_blk, half_ec).ok()?;

    let mut payload_cw = Vec::with_capacity(9 + sec_data_len);
    for &c in &primary[1..10] {
        payload_cw.push(c as u8);
    }
    for i in 0..half_data {
        payload_cw.push(even_blk[i] as u8);
        payload_cw.push(odd_blk[i] as u8);
    }
    let raw_bytes = decode_codewords(&payload_cw);
    let text = String::from_utf8_lossy(&raw_bytes).into_owned();
    let ecc = match mode {
        MaxiCodeMode::Mode5 => EccLevel::High,
        _ => EccLevel::Medium,
    };
    Some(DecodedBarcode {
        format: BarcodeFormat::MaxiCode,
        text,
        raw_bytes,
        quad,
        orientation,
        ecc_level: Some(ecc),
        version: Some(format!("Mode-{}", mode.number())),
        eci: None,
        addon: None,
        errors_corrected,
    })
}

/// Detects `MaxiCode` symbols by locating the central 3-ring concentric circular bullseye
/// (horizontal 6-ring light-dark-light-dark-light-dark-light center profile).
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    if matrix.width < 30 || matrix.height < 33 {
        return Ok(Vec::new());
    }
    let mut centers: Vec<(f64, f64, f64)> = Vec::new();
    let step = (matrix.height / 120).max(1);

    // Bullseye horizontal slice through center has 7 alternating runs:
    // dark(outer), light, dark(mid), light, dark(inner), light(center hole), dark(inner), light, dark(mid), light, dark(outer) = 11 runs!
    let mut y = 8_u32;
    while y + 8 < matrix.height {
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

        if runs.len() >= 11 {
            for mid in 5..runs.len().saturating_sub(5) {
                // Center of MaxiCode bullseye is LIGHT (radius 0..0.55 -> diameter ~1.1 modules).
                if runs[mid].2 {
                    continue;
                }
                // Inner 9 runs (mid-4..=mid+4) span radii -3.7..+3.7 = 7.4 module units and are
                // completely isolated from adjacent dark data hexagons by the outer dark ring (mid±5).
                let inner_span =
                    (runs[mid + 4].0 + runs[mid + 4].1).saturating_sub(runs[mid - 4].0);
                let unit = f64::from(inner_span) / 7.4;
                if unit < 1.2 {
                    continue;
                }
                // Inner rings (k = 1..=4) have thickness ~0.8 modules each and must be symmetric;
                // outer dark ring (k = 5) may merge with an adjacent dark data hexagon, so only
                // require a lower bound on its thickness.
                let left_half = f64::from(runs[mid].0 - runs[mid - 4].0);
                let right_half =
                    f64::from(runs[mid + 4].0 + runs[mid + 4].1 - (runs[mid].0 + runs[mid].1));
                if (left_half - right_half).abs() > unit * 1.4 {
                    continue;
                }
                let inner_ok = [1_usize, 2, 3, 4].iter().all(|&k| {
                    let rl = f64::from(runs[mid - k].1);
                    let rr = f64::from(runs[mid + k].1);
                    rl >= unit * 0.35 && rl <= unit * 1.7 && rr >= unit * 0.35 && rr <= unit * 1.7
                });
                let outer_ok = f64::from(runs[mid - 5].1) >= unit * 0.35
                    && f64::from(runs[mid + 5].1) >= unit * 0.35;
                if !inner_ok || !outer_ok {
                    continue;
                }
                let cx = f64::from(runs[mid].0) + f64::from(runs[mid].1) * 0.5;
                // Refine vertical center using the central light hole.
                let cxi = cx.round() as i32;
                let mut top = y as i32;
                while top > 0 && !matrix.get_i32(cxi, top - 1) {
                    top -= 1;
                }
                let mut bot = y as i32;
                while bot + 1 < matrix.height as i32 && !matrix.get_i32(cxi, bot + 1) {
                    bot += 1;
                }
                let hole_h = f64::from(bot - top + 1);
                if hole_h < unit * 0.4 || hole_h > unit * 2.2 {
                    continue;
                }
                let cy = f64::from(top + bot + 1) * 0.5;
                // Re-measure horizontally at the true vertical center row `cy` where `dy = 0`:
                // there is no chord foreshortening and adjacent hex rows do not touch the outer
                // bullseye ring, so `outer_span / 9.0` yields the exact module pitch.
                let cy_row = (cy.floor() as i32).clamp(0, matrix.height as i32 - 1) as u32;
                let mut c_runs: Vec<(u32, u32, bool)> = Vec::new();
                let mut c_cur = matrix.get(0, cy_row);
                let mut c_start = 0_u32;
                for x in 1..matrix.width {
                    let d = matrix.get(x, cy_row);
                    if d != c_cur {
                        c_runs.push((c_start, x - c_start, c_cur));
                        c_start = x;
                        c_cur = d;
                    }
                }
                c_runs.push((c_start, matrix.width - c_start, c_cur));
                let Some((ref_cx, ref_unit, ref_hole_w, ref_inner_span)) = c_runs
                    .iter()
                    .enumerate()
                    .find(|&(_, &(s, l, dark))| !dark && cxi >= s as i32 && cxi < (s + l) as i32)
                    .and_then(|(m, _)| {
                        if m < 5 || m + 5 >= c_runs.len() {
                            return None;
                        }
                        let rcx = f64::from(c_runs[m].0) + f64::from(c_runs[m].1) * 0.5;
                        let rhw = f64::from(c_runs[m].1);
                        let o_left = f64::from(c_runs[m - 5].1);
                        let o_right = f64::from(c_runs[m + 5].1);
                        let outer_span =
                            (c_runs[m + 5].0 + c_runs[m + 5].1).saturating_sub(c_runs[m - 5].0);
                        let i_span =
                            (c_runs[m + 4].0 + c_runs[m + 4].1).saturating_sub(c_runs[m - 4].0);
                        let u_est = f64::from(i_span) / 7.4;
                        // At the true vertical center, each left/right inner ring pair has equal width.
                        let rings_sym = [1_usize, 2, 3, 4].iter().all(|&k| {
                            let rl = f64::from(c_runs[m - k].1);
                            let rr = f64::from(c_runs[m + k].1);
                            (rl - rr).abs() <= u_est * 0.6
                        });
                        if !rings_sym {
                            return None;
                        }
                        let u_exact = if o_left <= u_est * 1.5 && o_right <= u_est * 1.5 {
                            f64::from(outer_span) / 9.0
                        } else {
                            u_est
                        };
                        Some((rcx, u_exact, rhw, i_span))
                    })
                else {
                    continue;
                };
                // The true central light hole is circular (~1.1 modules in both axes); chords
                // slicing tangentially across an outer light ring are much wider than tall.
                if ref_hole_w < ref_unit * 0.45
                    || ref_hole_w > ref_unit * 1.85
                    || hole_h < ref_unit * 0.45
                    || hole_h > ref_unit * 1.85
                    || ref_hole_w.max(hole_h) > ref_hole_w.min(hole_h) * 1.65
                {
                    continue;
                }
                // Verify the concentric bullseye vertically along `x = ref_cx`: a true bullseye
                // has 5 symmetric alternating rings (dark, light, dark, light, dark) above and
                // below the center hole, rejecting ring-chord and data-row false positives.
                let ref_cxi = ref_cx.round() as i32;
                let v_rings_ok = |start_y: i32, dir: i32| -> Option<u32> {
                    let mut py = start_y;
                    let mut expected_dark = true;
                    let mut inner_acc = 0_u32;
                    for ring in 1..=5_usize {
                        let mut len = 0_u32;
                        while py >= 0
                            && py < matrix.height as i32
                            && matrix.get_i32(ref_cxi, py) == expected_dark
                        {
                            len += 1;
                            py += dir;
                        }
                        let lf = f64::from(len);
                        if lf < ref_unit * 0.35 || (ring <= 4 && lf > ref_unit * 1.8) {
                            return None;
                        }
                        if ring <= 4 {
                            inner_acc += len;
                        }
                        expected_dark = !expected_dark;
                    }
                    Some(inner_acc)
                };
                let (Some(v_up), Some(v_down)) = (v_rings_ok(top - 1, -1), v_rings_ok(bot + 1, 1))
                else {
                    continue;
                };
                if (f64::from(v_up) - f64::from(v_down)).abs() > ref_unit * 1.4 {
                    continue;
                }
                let v_inner_span = hole_h + f64::from(v_up + v_down);
                if (v_inner_span - f64::from(ref_inner_span)).abs() > ref_unit * 1.5 {
                    continue;
                }
                let dup = centers.iter().any(|&(ox, oy, ou)| {
                    let tol = ou.min(ref_unit) * 0.55;
                    (ox - ref_cx).abs() < tol && (oy - cy).abs() < tol
                });
                if !dup && centers.len() < 32 {
                    centers.push((ref_cx, cy, ref_unit));
                }
            }
        }
        y = y.saturating_add(step);
    }

    let mut results = Vec::new();
    for &(cx, cy, unit) in &centers {
        options.cancel.check()?;
        let x0 = cx - f64::from(HEX_COLS) * 0.5 * unit;
        let y0 = cy - f64::from(HEX_ROWS) * 0.5 * unit;
        let x1 = cx + f64::from(HEX_COLS) * 0.5 * unit;
        let y1 = cy + f64::from(HEX_ROWS) * 0.5 * unit;
        if x0 < -unit * 3.0
            || y0 < -unit * 3.0
            || x1 > f64::from(matrix.width) + unit * 3.0
            || y1 > f64::from(matrix.height) + unit * 3.0
        {
            continue;
        }
        // Sample hexagonal cell centers directly (odd rows shifted +0.5 col).
        let mut grid = BitMatrix::new(HEX_COLS, HEX_ROWS);
        for r in 0..HEX_ROWS {
            let cols = if r % 2 == 1 { HEX_COLS - 1 } else { HEX_COLS };
            let shift = if r % 2 == 1 { 0.5 } else { 0.0 };
            let py = (y0 + (f64::from(r) + 0.5) * unit).floor() as i32;
            for c in 0..cols {
                let px = (x0 + (f64::from(c) + 0.5 + shift) * unit).floor() as i32;
                grid.set(c, r, matrix.get_i32(px, py));
            }
        }
        let quad = Quad {
            ul: Point::new(x0.max(0.0) as f32, y0.max(0.0) as f32),
            ur: Point::new(x1.min(f64::from(matrix.width)) as f32, y0.max(0.0) as f32),
            ll: Point::new(x0.max(0.0) as f32, y1.min(f64::from(matrix.height)) as f32),
            lr: Point::new(
                x1.min(f64::from(matrix.width)) as f32,
                y1.min(f64::from(matrix.height)) as f32,
            ),
        };
        if let Some(decoded) = decode_hex_grid(&grid, quad, SymbolOrientation::Deg0) {
            results.push(decoded);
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

    #[test]
    fn maxicode_modes_roundtrip() {
        for (mode, payload) in [
            (MaxiCodeMode::Mode2, "999990001US840"),
            (MaxiCodeMode::Mode3, "ABC123CANADA"),
            (MaxiCodeMode::Mode4, "MAXICODE-MODE4-RUPDF:9"),
            (MaxiCodeMode::Mode5, "SECURE-MODE5"),
            (MaxiCodeMode::Mode6, "READER-PROGRAM-06"),
        ] {
            let enc = EncodeOptions {
                maxicode_mode: mode,
                ..EncodeOptions::default()
            };
            let sym = encode(payload.as_bytes(), &enc).expect("encode");
            let pm = sym.to_pixmap(8).expect("pixmap");
            let dec = DecodeOptions {
                formats: vec![BarcodeFormat::MaxiCode],
                ..DecodeOptions::default()
            };
            let found = crate::decode_pixmap(&pm, &dec).expect("decode");
            assert_eq!(
                found.first().map(|d| d.text.as_str()),
                Some(payload),
                "mode={mode:?} failed to round-trip"
            );
        }
    }
}
