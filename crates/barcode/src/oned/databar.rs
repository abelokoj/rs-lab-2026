//! GS1 `DataBar` Omnidirectional/Stacked, `DataBarLimited`, and `DataBarExpanded`/Stacked
//! (ISO/IEC 24724).

use std::ops::Range;

use rupdf_core::{Point, Quad};

use crate::gs1::prepare_gs1_bytes;
use crate::image::BitMatrix;
use crate::oned::itf::mod10_check_digit;
use crate::oned::{
    RowDecode, Run, extract_runs, has_quiet_zone_after, has_quiet_zone_before, linear_symbol,
    normalize_fixed_widths, push_widths,
};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
    StackedMode, SymbolGeometry, SymbolOrientation,
};

// ---------------------------------------------------------------------------
// Exact combinatorial ranking/unranking (ISO/IEC 24724 Annex B)
// ---------------------------------------------------------------------------

/// Counts compositions of `sum` into `elems` positive parts each `<= max_w`, optionally requiring
/// at least one element equal to `1` (`need_narrow`).
fn count_compositions(sum: usize, elems: usize, max_w: usize, need_narrow: bool) -> u32 {
    if elems == 0 {
        return u32::from(sum == 0 && !need_narrow);
    }
    if sum < elems || sum > elems * max_w {
        return 0;
    }
    let mut dp = [[[0_u32; 2]; 32]; 8];
    dp[0][0][0] = 1;
    for k in 1..=elems {
        for s in k..=sum.min(k * max_w) {
            let mut c0 = 0_u32;
            let mut c1 = 0_u32;
            for w in 1..=max_w.min(s) {
                if w == 1 {
                    c1 += dp[k - 1][s - 1][0] + dp[k - 1][s - 1][1];
                } else {
                    c0 += dp[k - 1][s - w][0];
                    c1 += dp[k - 1][s - w][1];
                }
            }
            dp[k][s][0] = c0;
            dp[k][s][1] = c1;
        }
    }
    if need_narrow {
        dp[elems][sum][1]
    } else {
        dp[elems][sum][0] + dp[elems][sum][1]
    }
}

/// Unranks `val` into `N` positive widths summing to `total`, each `<= max_w`, matching
/// ISO/IEC 24724 Annex B lexicographical order (`w = 1, 2, ...`).
fn rss_widths<const N: usize>(
    mut val: u32,
    total: usize,
    max_w: usize,
    need_narrow: bool,
) -> [u8; N] {
    let mut out = [1_u8; N];
    let mut rem_sum = total;
    let mut must_have_narrow = need_narrow;
    for (i, slot) in out[..N - 1].iter_mut().enumerate() {
        let rem_elems = N - 1 - i;
        let mut chosen = 1_usize;
        for w in 1..=max_w {
            if rem_sum < w + rem_elems {
                break;
            }
            let next_need = must_have_narrow && w != 1;
            let sub = count_compositions(rem_sum - w, rem_elems, max_w, next_need);
            if val < sub {
                chosen = w;
                must_have_narrow = next_need;
                break;
            }
            val -= sub;
        }
        *slot = chosen as u8;
        rem_sum -= chosen;
    }
    out[N - 1] = rem_sum as u8;
    out
}

/// Inverse of [`rss_widths`]: computes the combinatorial rank of `widths`.
fn rss_value<const N: usize>(widths: &[u8; N], max_w: usize, need_narrow: bool) -> Option<u32> {
    let total: usize = widths.iter().map(|&w| usize::from(w)).sum();
    if need_narrow && !widths.contains(&1) {
        return None;
    }
    for &w in widths {
        if w == 0 || usize::from(w) > max_w {
            return None;
        }
    }
    let mut val = 0_u32;
    let mut rem_sum = total;
    let mut must_have_narrow = need_narrow;
    for (i, &width) in widths[..N - 1].iter().enumerate() {
        let rem_elems = N - 1 - i;
        let target = usize::from(width);
        for w in 1..target {
            if rem_sum >= w + rem_elems {
                let next_need = must_have_narrow && w != 1;
                val += count_compositions(rem_sum - w, rem_elems, max_w, next_need);
            }
        }
        rem_sum -= target;
        if target == 1 {
            must_have_narrow = false;
        }
    }
    Some(val)
}

// ---------------------------------------------------------------------------
// 1. GS1 DataBar Omnidirectional / Stacked (ISO/IEC 24724 Clause 5)
// ---------------------------------------------------------------------------

/// ISO/IEC 24724 Table 1 (Outside 16-module character, `0..2841`).
const OUTSIDE_ODD_SUM: [usize; 5] = [12, 10, 8, 6, 4];
const OUTSIDE_ODD_MAX: [usize; 5] = [8, 6, 4, 3, 1];
const OUTSIDE_EVEN_MAX: [usize; 5] = [1, 3, 5, 6, 8];
const OUTSIDE_EVEN_TOTAL: [u32; 5] = [1, 10, 34, 70, 126];
const OUTSIDE_GSUM: [u32; 5] = [0, 161, 961, 2015, 2715];

/// ISO/IEC 24724 Table 2 (Inside 15-module character, `0..1597`).
const INSIDE_ODD_SUM: [usize; 4] = [5, 7, 9, 11];
const INSIDE_ODD_MAX: [usize; 4] = [2, 4, 6, 8];
const INSIDE_EVEN_MAX: [usize; 4] = [7, 5, 3, 1];
const INSIDE_ODD_TOTAL: [u32; 4] = [4, 20, 48, 81];
const INSIDE_GSUM: [u32; 4] = [0, 336, 1036, 1516];

/// ISO/IEC 24724 Table 4: 9 central 15-module finder patterns (5 elements).
const DATABAR_FINDERS: [[u8; 5]; 9] = [
    [3, 8, 2, 1, 1],
    [3, 5, 5, 1, 1],
    [3, 3, 7, 1, 1],
    [3, 1, 9, 1, 1],
    [2, 7, 4, 1, 1],
    [2, 5, 6, 1, 1],
    [2, 3, 8, 1, 1],
    [1, 5, 7, 1, 1],
    [1, 3, 9, 1, 1],
];

fn encode_databar_outside(val: u32) -> [u8; 8] {
    let mut grp = 0_usize;
    for i in (0..5).rev() {
        if val >= OUTSIDE_GSUM[i] {
            grp = i;
            break;
        }
    }
    let off = val - OUTSIDE_GSUM[grp];
    let t_even = OUTSIDE_EVEN_TOTAL[grp];
    let v_odd = off / t_even;
    let v_even = off % t_even;
    let odd_w = rss_widths::<4>(v_odd, OUTSIDE_ODD_SUM[grp], OUTSIDE_ODD_MAX[grp], false);
    let even_w = rss_widths::<4>(
        v_even,
        16 - OUTSIDE_ODD_SUM[grp],
        OUTSIDE_EVEN_MAX[grp],
        true,
    );
    let mut out = [0_u8; 8];
    for i in 0..4 {
        out[i * 2] = odd_w[i];
        out[i * 2 + 1] = even_w[i];
    }
    out
}

fn decode_databar_outside(w: [u8; 8]) -> Option<u32> {
    let odd = [w[0], w[2], w[4], w[6]];
    let even = [w[1], w[3], w[5], w[7]];
    let odd_sum: usize = odd.iter().map(|&x| usize::from(x)).sum();
    let grp = OUTSIDE_ODD_SUM.iter().position(|&s| s == odd_sum)?;
    let v_odd = rss_value(&odd, OUTSIDE_ODD_MAX[grp], false)?;
    let v_even = rss_value(&even, OUTSIDE_EVEN_MAX[grp], true)?;
    let val = OUTSIDE_GSUM[grp] + v_odd * OUTSIDE_EVEN_TOTAL[grp] + v_even;
    (val < 2841).then_some(val)
}

fn encode_databar_inside(val: u32) -> [u8; 8] {
    let mut grp = 0_usize;
    for i in (0..4).rev() {
        if val >= INSIDE_GSUM[i] {
            grp = i;
            break;
        }
    }
    let off = val - INSIDE_GSUM[grp];
    let t_odd = INSIDE_ODD_TOTAL[grp];
    let v_even = off / t_odd;
    let v_odd = off % t_odd;
    let odd_w = rss_widths::<4>(v_odd, INSIDE_ODD_SUM[grp], INSIDE_ODD_MAX[grp], true);
    let even_w = rss_widths::<4>(
        v_even,
        15 - INSIDE_ODD_SUM[grp],
        INSIDE_EVEN_MAX[grp],
        false,
    );
    let mut out = [0_u8; 8];
    for i in 0..4 {
        out[i * 2] = odd_w[i];
        out[i * 2 + 1] = even_w[i];
    }
    out
}

fn decode_databar_inside(w: [u8; 8]) -> Option<u32> {
    let odd = [w[0], w[2], w[4], w[6]];
    let even = [w[1], w[3], w[5], w[7]];
    let odd_sum: usize = odd.iter().map(|&x| usize::from(x)).sum();
    let grp = INSIDE_ODD_SUM.iter().position(|&s| s == odd_sum)?;
    let v_odd = rss_value(&odd, INSIDE_ODD_MAX[grp], true)?;
    let v_even = rss_value(&even, INSIDE_EVEN_MAX[grp], false)?;
    let val = INSIDE_GSUM[grp] + v_even * INSIDE_ODD_TOTAL[grp] + v_odd;
    (val < 1597).then_some(val)
}

fn databar_checksum_portion(widths: &[u8; 8]) -> u32 {
    let mut sum = 0_u32;
    let mut weight = 1_u32;
    for &w in widths {
        sum = (sum + u32::from(w) * weight) % 79;
        weight = (weight * 3) % 79;
    }
    sum
}

fn databar_total_checksum(w1: &[u8; 8], w2: &[u8; 8], w3: &[u8; 8], w4: &[u8; 8]) -> u32 {
    let left = (databar_checksum_portion(w1) + 4 * databar_checksum_portion(w2)) % 79;
    let right = (databar_checksum_portion(w3) + 4 * databar_checksum_portion(w4)) % 79;
    (left + 16 * right) % 79
}

fn databar_finder_pair(check_mod79: u32) -> (usize, usize) {
    let mut v = check_mod79;
    if v >= 8 {
        v += 1;
    }
    if v >= 72 {
        v += 1;
    }
    ((v / 9) as usize, (v % 9) as usize)
}

fn databar_check_from_finders(f1: usize, f2: usize) -> Option<u32> {
    let mut v = (f1 * 9 + f2) as u32;
    if v == 8 || v == 72 || v >= 81 {
        return None;
    }
    if v > 72 {
        v -= 1;
    }
    if v > 8 {
        v -= 1;
    }
    Some(v)
}

fn parse_gtin14(format: BarcodeFormat, text: &str) -> Result<([u8; 14], u64), BarcodeError> {
    let cleaned: String = text
        .strip_prefix("(01)")
        .unwrap_or(text)
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let mut digits = Vec::with_capacity(14);
    for ch in cleaned.chars() {
        let Some(d) = ch.to_digit(10) else {
            return Err(BarcodeError::invalid_input(
                format,
                format!("non-digit character {ch:?}"),
            ));
        };
        digits.push(d as u8);
    }
    if digits.len() == 13 {
        digits.push(mod10_check_digit(&digits));
    } else if digits.len() == 14 {
        if mod10_check_digit(&digits[..13]) != digits[13] {
            return Err(BarcodeError::invalid_input(
                format,
                "invalid GTIN-14 check digit",
            ));
        }
    } else {
        return Err(BarcodeError::invalid_input(
            format,
            "GTIN requires 13 or 14 digits",
        ));
    }
    let mut arr = [0_u8; 14];
    arr.copy_from_slice(&digits);
    let mut val = 0_u64;
    for &d in &arr[..13] {
        val = val * 10 + u64::from(d);
    }
    Ok((arr, val))
}

fn format_gtin14(val: u64) -> String {
    let mut digits = [0_u8; 14];
    let mut rem = val;
    for i in (0..13).rev() {
        digits[i] = (rem % 10) as u8;
        rem /= 10;
    }
    digits[13] = mod10_check_digit(&digits[..13]);
    digits.iter().map(|&d| (b'0' + d) as char).collect()
}

/// Encodes GS1 `DataBar` Omnidirectional (single-row, 96 modules) or Stacked (2 rows, 50 modules).
pub(crate) fn encode_databar(
    text: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let (digits, val) = parse_gtin14(BarcodeFormat::DataBar, text)?;
    let left_pair = val / 4_537_077;
    let right_pair = val % 4_537_077;
    let c1 = (left_pair / 1597) as u32;
    let c2 = (left_pair % 1597) as u32;
    let c3 = (right_pair / 1597) as u32;
    let c4 = (right_pair % 1597) as u32;

    let w1 = encode_databar_outside(c1);
    let w2 = encode_databar_inside(c2);
    let w3 = encode_databar_outside(c3);
    let w4 = encode_databar_inside(c4);

    let chk = databar_total_checksum(&w1, &w2, &w3, &w4);
    let (f1, f2) = databar_finder_pair(chk);

    let mut w2_rev = w2;
    w2_rev.reverse();
    let mut w3_rev = w3;
    w3_rev.reverse();
    let mut f2_rev = DATABAR_FINDERS[f2];
    f2_rev.reverse();

    let hri: String = digits.iter().map(|&d| (b'0' + d) as char).collect();

    if options.stacked == StackedMode::Stacked {
        // Top row (50 modules): [1,1](S,B) + w1(S..B) + f1(S,B,S,B,S) + w2_rev(B..S) + [1,1](B,S).
        let mut top = Vec::with_capacity(50);
        push_widths(&mut top, &[1, 1], false);
        push_widths(&mut top, &w1, false);
        push_widths(&mut top, &DATABAR_FINDERS[f1], false);
        push_widths(&mut top, &w2_rev, true);
        push_widths(&mut top, &[1, 1], true);

        // Bottom row (50 modules): [1,1](B,S) + w4(B..S) + f2_rev(B,S,B,S,B) + w3_rev(S..B) + [1,1](S,B).
        let mut bot = Vec::with_capacity(50);
        push_widths(&mut bot, &[1, 1], true);
        push_widths(&mut bot, &w4, true);
        push_widths(&mut bot, &f2_rev, true);
        push_widths(&mut bot, &w3_rev, false);
        push_widths(&mut bot, &[1, 1], false);

        let top_h = 5_u32;
        let sep_h = 1_u32;
        let bot_h = 7_u32;
        let total_h = top_h + sep_h + bot_h;
        let mut modules = vec![0_u8; 50 * total_h as usize];
        for y in 0..top_h {
            modules[(y as usize) * 50..(y as usize + 1) * 50].copy_from_slice(&top);
        }
        // ISO/IEC 24724 1-row separator pattern complementing adjacent bars inside guards.
        for x in 4..46 {
            modules[(top_h as usize) * 50 + x] = u8::from(top[x] == 0 && bot[x] == 0);
        }
        for y in 0..bot_h {
            let row_y = (top_h + sep_h + y) as usize;
            modules[row_y * 50..(row_y + 1) * 50].copy_from_slice(&bot);
        }
        return BarcodeSymbol::new(
            BarcodeFormat::DataBar,
            50,
            total_h,
            SymbolGeometry::SquareModules,
            modules,
            hri,
            None,
            Some(String::from("Stacked")),
            options,
        );
    }

    // ISO/IEC 24724 Clause 5.3.1 single-row 96-module layout:
    // Left guard [1,1](S,B) + w1(S..B) + f1(S,B,S,B,S) + w2_rev(B..S)
    // + w4(B..S) + f2_rev(B,S,B,S,B) + w3_rev(S..B) + Right guard [1,1](S,B).
    let mut modules = Vec::with_capacity(96);
    push_widths(&mut modules, &[1, 1], false);
    push_widths(&mut modules, &w1, false);
    push_widths(&mut modules, &DATABAR_FINDERS[f1], false);
    push_widths(&mut modules, &w2_rev, true);
    push_widths(&mut modules, &w4, true);
    push_widths(&mut modules, &f2_rev, true);
    push_widths(&mut modules, &w3_rev, false);
    push_widths(&mut modules, &[1, 1], false);
    debug_assert_eq!(modules.len(), 96);

    let mut adjusted = options.clone();
    adjusted.bar_height = options.bar_height.max(4);
    linear_symbol(BarcodeFormat::DataBar, modules, hri, &adjusted)
}

/// Scans a single scanline for a 96-module GS1 `DataBar` Omnidirectional symbol.
pub(crate) fn decode_databar_row(runs: &[Run]) -> Option<RowDecode> {
    // Runs from first dark guard bar (runs[start_idx]) to last dark guard bar (runs[start_idx + 44]):
    // guard_B(1) + w1(8) + f1(5) + w2_rev(8) + w4(8) + f2_rev(5) + w3_rev(8) + right_guard(2) = 45 runs.
    if runs.len() < 45 {
        return None;
    }
    for start_idx in 0..=runs.len() - 45 {
        if !runs[start_idx].dark {
            continue;
        }
        let Some(w1) = normalize_fixed_widths::<8>(&runs[start_idx + 1..], 16, 0.45) else {
            continue;
        };
        let w1_px: u32 = runs[start_idx + 1..start_idx + 9]
            .iter()
            .map(|r| r.len)
            .sum();
        let unit = w1_px as f32 / 16.0;
        let guard_b = runs[start_idx].len as f32 / unit;
        if !(0.45..=1.75).contains(&guard_b) || !has_quiet_zone_before(runs, start_idx, unit * 0.5)
        {
            continue;
        }
        let Some(f1_w) = normalize_fixed_widths::<5>(&runs[start_idx + 9..], 15, 0.45) else {
            continue;
        };
        let Some(f1) = DATABAR_FINDERS.iter().position(|&p| p == f1_w) else {
            continue;
        };
        let Some(mut w2) = normalize_fixed_widths::<8>(&runs[start_idx + 14..], 15, 0.45) else {
            continue;
        };
        let Some(w4) = normalize_fixed_widths::<8>(&runs[start_idx + 22..], 15, 0.45) else {
            continue;
        };
        let Some(mut f2_w) = normalize_fixed_widths::<5>(&runs[start_idx + 30..], 15, 0.45) else {
            continue;
        };
        f2_w.reverse();
        let Some(f2) = DATABAR_FINDERS.iter().position(|&p| p == f2_w) else {
            continue;
        };
        let Some(mut w3) = normalize_fixed_widths::<8>(&runs[start_idx + 35..], 16, 0.45) else {
            continue;
        };
        if normalize_fixed_widths::<2>(&runs[start_idx + 43..], 2, 0.45) != Some([1, 1]) {
            continue;
        }

        w2.reverse();
        w3.reverse();
        let Some(expected_chk) = databar_check_from_finders(f1, f2) else {
            continue;
        };
        if databar_total_checksum(&w1, &w2, &w3, &w4) != expected_chk {
            continue;
        }
        let (Some(c1), Some(c2), Some(c3), Some(c4)) = (
            decode_databar_outside(w1),
            decode_databar_inside(w2),
            decode_databar_outside(w3),
            decode_databar_inside(w4),
        ) else {
            continue;
        };
        let left_pair = u64::from(c1) * 1597 + u64::from(c2);
        let right_pair = u64::from(c3) * 1597 + u64::from(c4);
        let val = left_pair * 4_537_077 + right_pair;
        if val >= 10_000_000_000_000 {
            continue;
        }
        let text = format_gtin14(val);
        let start_x = (runs[start_idx].start as f32 - unit).max(0.0);
        let last_bar = runs[start_idx + 44];
        let end_x = (last_bar.start + last_bar.len) as f32;
        let raw_bytes = text.as_bytes().to_vec();
        return Some(RowDecode {
            format: BarcodeFormat::DataBar,
            text,
            raw_bytes,
            start_x,
            end_x,
            reversed: false,
            addon: None,
        });
    }
    None
}

type StackedHalf = (u32, u32, usize, [u8; 8], [u8; 8], f32, f32, f32);

/// Decodes a 2-row GS1 `DataBar` Stacked symbol from a binary image.
pub(crate) fn decode_stacked_databar(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Option<DecodedBarcode>, BarcodeError> {
    if matrix.width < 48 || matrix.height < 8 {
        return Ok(None);
    }
    let mut top_halves: Vec<StackedHalf> = Vec::new();
    let mut bot_halves: Vec<StackedHalf> = Vec::new();

    let step = (matrix.height / 36).max(1);
    let mut y = 0_u32;
    while y < matrix.height {
        if y.is_multiple_of(step * 8) {
            options.cancel.check()?;
        }
        let runs = extract_runs(matrix, y);
        // Top half: guard_B(1) + w1(8) + f1(5) + w2_rev(8) + guard_B(1) = 23 runs.
        if runs.len() >= 23 {
            for s in 0..=runs.len() - 23 {
                if !runs[s].dark {
                    continue;
                }
                if let Some(w1) = normalize_fixed_widths::<8>(&runs[s + 1..], 16, 0.45)
                    && let Some(f1_w) = normalize_fixed_widths::<5>(&runs[s + 9..], 15, 0.45)
                    && let Some(f1) = DATABAR_FINDERS.iter().position(|&p| p == f1_w)
                    && let Some(mut w2) = normalize_fixed_widths::<8>(&runs[s + 14..], 15, 0.45)
                {
                    let unit = runs[s + 1..s + 9].iter().map(|r| r.len).sum::<u32>() as f32 / 16.0;
                    let g0 = runs[s].len as f32 / unit;
                    let g1 = runs[s + 22].len as f32 / unit;
                    if (0.45..=1.75).contains(&g0) && (0.45..=1.75).contains(&g1) {
                        w2.reverse();
                        if let (Some(c1), Some(c2)) =
                            (decode_databar_outside(w1), decode_databar_inside(w2))
                        {
                            let sx = (runs[s].start as f32 - unit).max(0.0);
                            let ex = (runs[s + 22].start + runs[s + 22].len) as f32 + unit;
                            top_halves.push((c1, c2, f1, w1, w2, sx, ex, y as f32));
                        }
                    }
                }
            }
        }
        // Bottom half: guard(2: B,S) + w4(8) + f2_rev(5) + w3_rev(8) + guard(2: S,B) = 25 runs.
        if runs.len() >= 25 {
            for s in 0..=runs.len() - 25 {
                if !runs[s].dark
                    || normalize_fixed_widths::<2>(&runs[s..], 2, 0.45) != Some([1, 1])
                    || normalize_fixed_widths::<2>(&runs[s + 23..], 2, 0.45) != Some([1, 1])
                {
                    continue;
                }
                if let Some(w4) = normalize_fixed_widths::<8>(&runs[s + 2..], 15, 0.45)
                    && let Some(mut f2_w) = normalize_fixed_widths::<5>(&runs[s + 10..], 15, 0.45)
                {
                    f2_w.reverse();
                    if let Some(f2) = DATABAR_FINDERS.iter().position(|&p| p == f2_w)
                        && let Some(mut w3) = normalize_fixed_widths::<8>(&runs[s + 15..], 16, 0.45)
                    {
                        w3.reverse();
                        if let (Some(c3), Some(c4)) =
                            (decode_databar_outside(w3), decode_databar_inside(w4))
                        {
                            let sx = runs[s].start as f32;
                            let ex = (runs[s + 24].start + runs[s + 24].len) as f32;
                            bot_halves.push((c3, c4, f2, w3, w4, sx, ex, y as f32));
                        }
                    }
                }
            }
        }
        y = y.saturating_add(step);
    }

    for &(c1, c2, f1, w1, w2, sx1, ex1, y1) in &top_halves {
        for &(c3, c4, f2, w3, w4, sx2, ex2, y2) in &bot_halves {
            let Some(expected_chk) = databar_check_from_finders(f1, f2) else {
                continue;
            };
            if databar_total_checksum(&w1, &w2, &w3, &w4) == expected_chk {
                let left_pair = u64::from(c1) * 1597 + u64::from(c2);
                let right_pair = u64::from(c3) * 1597 + u64::from(c4);
                let val = left_pair * 4_537_077 + right_pair;
                if val < 10_000_000_000_000 {
                    let text = format_gtin14(val);
                    let raw_bytes = text.as_bytes().to_vec();
                    let x0 = sx1.min(sx2);
                    let x1 = ex1.max(ex2).min(matrix.width as f32);
                    let yy0 = y1.min(y2);
                    let yy1 = (y1.max(y2) + 1.0).min(matrix.height as f32);
                    return Ok(Some(DecodedBarcode {
                        format: BarcodeFormat::DataBar,
                        text,
                        raw_bytes,
                        quad: Quad {
                            ul: Point::new(x0, yy0),
                            ur: Point::new(x1, yy0),
                            ll: Point::new(x0, yy1),
                            lr: Point::new(x1, yy1),
                        },
                        orientation: SymbolOrientation::Deg0,
                        ecc_level: None,
                        version: Some(String::from("Stacked")),
                        eci: None,
                        addon: None,
                        errors_corrected: 0,
                    }));
                }
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// 2. GS1 DataBar Limited (ISO/IEC 24724 Clause 6)
// ---------------------------------------------------------------------------

/// ISO/IEC 24724 Clause 6.2 character radix (`2,013,571`).
const LIMITED_SPLIT: u64 = 2_013_571;

/// ISO/IEC 24724 Table 5 (26-module 7-odd + 7-even data character groups).
const LIMITED_ODD_SUM: [usize; 7] = [17, 13, 9, 15, 11, 19, 7];
const LIMITED_ODD_MAX: [usize; 7] = [6, 5, 3, 5, 4, 8, 1];
const LIMITED_EVEN_MAX: [usize; 7] = [3, 4, 6, 4, 5, 1, 8];
const LIMITED_T_EVEN: [u32; 7] = [28, 728, 6454, 203, 2408, 1, 16632];
const LIMITED_GSUM: [u32; 7] = [
    0, 183_064, 820_064, 1_000_776, 1_491_021, 1_979_845, 1_996_939,
];

/// ISO/IEC 24724 Table 6: 89 Mod-89 check character patterns (14 elements summing to 18 modules).
const LIMITED_CHECK_PATTERNS: [[u8; 14]; 89] = [
    [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 3, 3, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 3, 2, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 1, 1, 3, 3, 1, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 2, 1, 1, 3, 2, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 2, 1, 2, 3, 1, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 3, 1, 1, 3, 1, 1, 1],
    [1, 1, 1, 1, 1, 2, 1, 1, 1, 1, 3, 2, 1, 1],
    [1, 1, 1, 1, 1, 2, 1, 1, 1, 2, 3, 1, 1, 1],
    [1, 1, 1, 1, 1, 2, 1, 2, 1, 1, 3, 1, 1, 1],
    [1, 1, 1, 1, 1, 3, 1, 1, 1, 1, 3, 1, 1, 1],
    [1, 1, 1, 2, 1, 1, 1, 1, 1, 1, 3, 2, 1, 1],
    [1, 1, 1, 2, 1, 1, 1, 1, 1, 2, 3, 1, 1, 1],
    [1, 1, 1, 2, 1, 1, 1, 2, 1, 1, 3, 1, 1, 1],
    [1, 1, 1, 2, 1, 2, 1, 1, 1, 1, 3, 1, 1, 1],
    [1, 1, 1, 3, 1, 1, 1, 1, 1, 1, 3, 1, 1, 1],
    [1, 2, 1, 1, 1, 1, 1, 1, 1, 1, 3, 2, 1, 1],
    [1, 2, 1, 1, 1, 1, 1, 1, 1, 2, 3, 1, 1, 1],
    [1, 2, 1, 1, 1, 1, 1, 2, 1, 1, 3, 1, 1, 1],
    [1, 2, 1, 1, 1, 2, 1, 1, 1, 1, 3, 1, 1, 1],
    [1, 2, 1, 2, 1, 1, 1, 1, 1, 1, 3, 1, 1, 1],
    [1, 3, 1, 1, 1, 1, 1, 1, 1, 1, 3, 1, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 1, 2, 1, 2, 3, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 1, 2, 3, 2, 1, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 2, 2, 1, 2, 2, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 1, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 3, 2, 1, 2, 1, 1, 1],
    [1, 1, 1, 1, 1, 2, 1, 1, 2, 1, 2, 2, 1, 1],
    [1, 1, 1, 1, 1, 2, 1, 1, 2, 2, 2, 1, 1, 1],
    [1, 1, 1, 1, 1, 2, 1, 2, 2, 1, 2, 1, 1, 1],
    [1, 1, 1, 1, 1, 3, 1, 1, 2, 1, 2, 1, 1, 1],
    [1, 1, 1, 2, 1, 1, 1, 1, 2, 1, 2, 2, 1, 1],
    [1, 1, 1, 2, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1],
    [1, 1, 1, 2, 1, 1, 1, 2, 2, 1, 2, 1, 1, 1],
    [1, 1, 1, 2, 1, 2, 1, 1, 2, 1, 2, 1, 1, 1],
    [1, 1, 1, 3, 1, 1, 1, 1, 2, 1, 2, 1, 1, 1],
    [1, 2, 1, 1, 1, 1, 1, 1, 2, 1, 2, 2, 1, 1],
    [1, 2, 1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1],
    [1, 2, 1, 1, 1, 1, 1, 2, 2, 1, 2, 1, 1, 1],
    [1, 2, 1, 1, 1, 2, 1, 1, 2, 1, 2, 1, 1, 1],
    [1, 2, 1, 2, 1, 1, 1, 1, 2, 1, 2, 1, 1, 1],
    [1, 3, 1, 1, 1, 1, 1, 1, 2, 1, 2, 1, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 1, 3, 1, 1, 3, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 1, 3, 2, 1, 2, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 2, 3, 1, 1, 2, 1, 1],
    [1, 1, 1, 2, 1, 1, 1, 1, 3, 1, 1, 2, 1, 1],
    [1, 2, 1, 1, 1, 1, 1, 1, 3, 1, 1, 2, 1, 1],
    [1, 1, 1, 1, 1, 1, 2, 1, 1, 1, 2, 3, 1, 1],
    [1, 1, 1, 1, 1, 1, 2, 1, 1, 2, 2, 2, 1, 1],
    [1, 1, 1, 1, 1, 1, 2, 1, 1, 3, 2, 1, 1, 1],
    [1, 1, 1, 1, 1, 1, 2, 2, 1, 1, 2, 2, 1, 1],
    [1, 1, 1, 2, 1, 1, 2, 1, 1, 1, 2, 2, 1, 1],
    [1, 1, 1, 2, 1, 1, 2, 1, 1, 2, 2, 1, 1, 1],
    [1, 1, 1, 2, 1, 1, 2, 2, 1, 1, 2, 1, 1, 1],
    [1, 1, 1, 2, 1, 2, 2, 1, 1, 1, 2, 1, 1, 1],
    [1, 1, 1, 3, 1, 1, 2, 1, 1, 1, 2, 1, 1, 1],
    [1, 2, 1, 1, 1, 1, 2, 1, 1, 1, 2, 2, 1, 1],
    [1, 2, 1, 1, 1, 1, 2, 1, 1, 2, 2, 1, 1, 1],
    [1, 2, 1, 2, 1, 1, 2, 1, 1, 1, 2, 1, 1, 1],
    [1, 1, 1, 1, 2, 1, 1, 1, 1, 1, 2, 3, 1, 1],
    [1, 1, 1, 1, 2, 1, 1, 1, 1, 2, 2, 2, 1, 1],
    [1, 1, 1, 1, 2, 1, 1, 1, 1, 3, 2, 1, 1, 1],
    [1, 1, 1, 1, 2, 1, 1, 2, 1, 1, 2, 2, 1, 1],
    [1, 1, 1, 1, 2, 1, 1, 2, 1, 2, 2, 1, 1, 1],
    [1, 1, 1, 1, 2, 2, 1, 1, 1, 1, 2, 2, 1, 1],
    [1, 2, 1, 1, 2, 1, 1, 1, 1, 1, 2, 2, 1, 1],
    [1, 2, 1, 1, 2, 1, 1, 1, 1, 2, 2, 1, 1, 1],
    [1, 2, 1, 1, 2, 1, 1, 2, 1, 1, 2, 1, 1, 1],
    [1, 2, 1, 1, 2, 2, 1, 1, 1, 1, 2, 1, 1, 1],
    [1, 2, 1, 2, 2, 1, 1, 1, 1, 1, 2, 1, 1, 1],
    [1, 3, 1, 1, 2, 1, 1, 1, 1, 1, 2, 1, 1, 1],
    [1, 1, 2, 1, 1, 1, 1, 1, 1, 1, 2, 3, 1, 1],
    [1, 1, 2, 1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1],
    [1, 1, 2, 1, 1, 1, 1, 1, 1, 3, 2, 1, 1, 1],
    [1, 1, 2, 1, 1, 1, 1, 2, 1, 1, 2, 2, 1, 1],
    [1, 1, 2, 1, 1, 1, 1, 2, 1, 2, 2, 1, 1, 1],
    [1, 1, 2, 1, 1, 1, 1, 3, 1, 1, 2, 1, 1, 1],
    [1, 1, 2, 1, 1, 2, 1, 1, 1, 1, 2, 2, 1, 1],
    [1, 1, 2, 1, 1, 2, 1, 1, 1, 2, 2, 1, 1, 1],
    [1, 1, 2, 2, 1, 1, 1, 1, 1, 1, 2, 2, 1, 1],
    [2, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1],
    [2, 1, 1, 1, 1, 1, 1, 1, 1, 3, 2, 1, 1, 1],
    [2, 1, 1, 1, 1, 1, 1, 2, 1, 1, 2, 2, 1, 1],
    [2, 1, 1, 1, 1, 1, 1, 2, 1, 2, 2, 1, 1, 1],
    [2, 1, 1, 1, 1, 1, 1, 3, 1, 1, 2, 1, 1, 1],
    [2, 1, 1, 1, 1, 2, 1, 1, 1, 2, 2, 1, 1, 1],
    [2, 1, 1, 1, 1, 2, 1, 2, 1, 1, 2, 1, 1, 1],
    [2, 1, 1, 2, 1, 1, 1, 1, 1, 2, 2, 1, 1, 1],
    [2, 1, 1, 1, 1, 1, 1, 1, 2, 2, 1, 2, 1, 1],
];

fn encode_limited_char(val: u32) -> [u8; 14] {
    let mut grp = 0_usize;
    for i in (0..7).rev() {
        if val >= LIMITED_GSUM[i] {
            grp = i;
            break;
        }
    }
    let off = val - LIMITED_GSUM[grp];
    let t_even = LIMITED_T_EVEN[grp];
    let v_odd = off / t_even;
    let v_even = off % t_even;
    let odd_w = rss_widths::<7>(v_odd, LIMITED_ODD_SUM[grp], LIMITED_ODD_MAX[grp], false);
    let even_w = rss_widths::<7>(
        v_even,
        26 - LIMITED_ODD_SUM[grp],
        LIMITED_EVEN_MAX[grp],
        true,
    );
    let mut out = [0_u8; 14];
    for i in 0..7 {
        out[i * 2] = odd_w[i];
        out[i * 2 + 1] = even_w[i];
    }
    out
}

fn decode_limited_char(w: [u8; 14]) -> Option<u32> {
    let odd = [w[0], w[2], w[4], w[6], w[8], w[10], w[12]];
    let even = [w[1], w[3], w[5], w[7], w[9], w[11], w[13]];
    let odd_sum: usize = odd.iter().map(|&x| usize::from(x)).sum();
    let grp = LIMITED_ODD_SUM.iter().position(|&s| s == odd_sum)?;
    let v_odd = rss_value(&odd, LIMITED_ODD_MAX[grp], false)?;
    let v_even = rss_value(&even, LIMITED_EVEN_MAX[grp], true)?;
    let val = LIMITED_GSUM[grp] + v_odd * LIMITED_T_EVEN[grp] + v_even;
    (u64::from(val) < LIMITED_SPLIT).then_some(val)
}

fn limited_mod89_check(left: &[u8; 14], right: &[u8; 14]) -> usize {
    let mut sum = 0_u32;
    let mut weight = 1_u32;
    for &w in left.iter().chain(right.iter()) {
        sum = (sum + u32::from(w) * weight) % 89;
        weight = (weight * 3) % 89;
    }
    sum as usize
}

/// Encodes GS1 `DataBar` Limited (GTIN-14 starting with `0` or `1`, 79 modules including 5X right guard).
pub(crate) fn encode_databar_limited(
    text: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let (digits, val) = parse_gtin14(BarcodeFormat::DataBarLimited, text)?;
    if digits[0] > 1 {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::DataBarLimited,
            "GS1 DataBar Limited requires indicator digit 0 or 1",
        ));
    }
    let left_val = (val / LIMITED_SPLIT) as u32;
    let right_val = (val % LIMITED_SPLIT) as u32;
    let left_w = encode_limited_char(left_val);
    let right_w = encode_limited_char(right_val);
    let chk = limited_mod89_check(&left_w, &right_w);
    let chk_w = LIMITED_CHECK_PATTERNS[chk];

    // ISO/IEC 24724 Clause 6.1 (46 alternating elements + 5X trailing space = 79 modules):
    // Left guard [1,1](S,B) + left(26: S..B) + check(18: S..B) + right(26: S..B) + Right guard [1,1,5](S,B,5S).
    let mut modules = Vec::with_capacity(79);
    push_widths(&mut modules, &[1, 1], false);
    push_widths(&mut modules, &left_w, false);
    push_widths(&mut modules, &chk_w, false);
    push_widths(&mut modules, &right_w, false);
    push_widths(&mut modules, &[1, 1, 5], false);
    debug_assert_eq!(modules.len(), 79);

    let hri: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
    linear_symbol(BarcodeFormat::DataBarLimited, modules, hri, options)
}

/// Scans a horizontal run sequence for an ISO/IEC 24724 GS1 `DataBar` Limited symbol.
pub(crate) fn decode_databar_limited_row(runs: &[Run]) -> Option<RowDecode> {
    // Runs from first dark guard bar (runs[start_idx]) to last dark guard bar (runs[start_idx + 44]):
    // left_guard_B(1) + left(14) + check(14) + right(14) + right_guard(2: S,B) = 45 runs.
    if runs.len() < 45 {
        return None;
    }
    for start_idx in 0..=runs.len() - 45 {
        if !runs[start_idx].dark {
            continue;
        }
        let Some(left_w) = normalize_fixed_widths::<14>(&runs[start_idx + 1..], 26, 0.45) else {
            continue;
        };
        let left_px: u32 = runs[start_idx + 1..start_idx + 15]
            .iter()
            .map(|r| r.len)
            .sum();
        let unit = left_px as f32 / 26.0;
        let guard_b = runs[start_idx].len as f32 / unit;
        if !(0.45..=1.75).contains(&guard_b) || !has_quiet_zone_before(runs, start_idx, unit * 0.5)
        {
            continue;
        }
        let Some(chk_w) = normalize_fixed_widths::<14>(&runs[start_idx + 15..], 18, 0.45) else {
            continue;
        };
        let Some(right_w) = normalize_fixed_widths::<14>(&runs[start_idx + 29..], 26, 0.45) else {
            continue;
        };
        if normalize_fixed_widths::<2>(&runs[start_idx + 43..], 2, 0.45) != Some([1, 1]) {
            continue;
        }
        if !has_quiet_zone_after(runs, start_idx + 45, unit * 4.0) {
            continue;
        }
        let Some(chk_val) = LIMITED_CHECK_PATTERNS.iter().position(|&p| p == chk_w) else {
            continue;
        };
        if limited_mod89_check(&left_w, &right_w) != chk_val {
            continue;
        }
        let (Some(left_val), Some(right_val)) =
            (decode_limited_char(left_w), decode_limited_char(right_w))
        else {
            continue;
        };
        let val = u64::from(left_val) * LIMITED_SPLIT + u64::from(right_val);
        if val >= 2_000_000_000_000 {
            continue;
        }
        let text = format_gtin14(val);
        let start_x = (runs[start_idx].start as f32 - unit).max(0.0);
        let last_bar = runs[start_idx + 44];
        let end_x = (last_bar.start + last_bar.len) as f32;
        let raw_bytes = text.as_bytes().to_vec();
        return Some(RowDecode {
            format: BarcodeFormat::DataBarLimited,
            text,
            raw_bytes,
            start_x,
            end_x,
            reversed: false,
            addon: None,
        });
    }
    None
}

// ---------------------------------------------------------------------------
// 3. GS1 DataBar Expanded / Expanded Stacked (ISO/IEC 24724 Clause 7)
// ---------------------------------------------------------------------------

/// ISO/IEC 24724 Table 8: 17-module (4 odd + 4 even) expanded data characters (`0..4192`).
const EXP_ODD_SUM: [usize; 5] = [12, 10, 8, 6, 4];
const EXP_ODD_MAX: [usize; 5] = [7, 5, 4, 3, 1];
const EXP_EVEN_MAX: [usize; 5] = [2, 4, 5, 6, 8];
const EXP_EVEN_TOTAL: [u32; 5] = [4, 20, 52, 104, 204];
const EXP_GSUM: [u32; 5] = [0, 348, 1388, 2948, 3988];

/// ISO/IEC 24724 Table 9: 6 finder patterns `A..=F` (`0..6`, 15 modules, 5 elements).
const EXP_FINDERS: [[u8; 5]; 6] = [
    [1, 8, 4, 1, 1], // A (0)
    [3, 6, 4, 1, 1], // B (1)
    [3, 4, 6, 1, 1], // C (2)
    [3, 2, 8, 1, 1], // D (3)
    [2, 6, 5, 1, 1], // E (4)
    [2, 2, 9, 1, 1], // F (5)
];

/// ISO/IEC 24724 Table 10: Finder pattern sequences for `2..=11` pairs (`3..=22` symbol characters).
/// Odd-positioned pairs (`pair_idx % 2 == 1`, 0-based) mirror the finder pattern on the row.
const FINDER_SEQ: [&[usize]; 10] = [
    &[0, 0],
    &[0, 1, 1],
    &[0, 2, 1, 3],
    &[0, 4, 1, 3, 2],
    &[0, 4, 1, 3, 3, 5],
    &[0, 4, 1, 3, 4, 5, 5],
    &[0, 0, 1, 1, 2, 2, 3, 3],
    &[0, 0, 1, 1, 2, 2, 3, 4, 4],
    &[0, 0, 1, 1, 2, 2, 3, 4, 5, 5],
    &[0, 0, 1, 1, 2, 3, 3, 4, 4, 5, 5],
];

/// ISO/IEC 24724 Table 12: Mod-211 element weights indexed by `(4 * finder + (is_even_pair ? 2 : 0) + (is_right ? 1 : 0) - 1)`.
const EXP_WEIGHTS: [[u32; 8]; 23] = [
    [1, 3, 9, 27, 81, 32, 96, 77],
    [20, 60, 180, 118, 143, 7, 21, 63],
    [189, 145, 13, 39, 117, 140, 209, 205],
    [193, 157, 49, 147, 19, 57, 171, 91],
    [62, 186, 136, 197, 169, 85, 44, 132],
    [185, 133, 188, 142, 4, 12, 36, 108],
    [113, 128, 173, 97, 80, 29, 87, 50],
    [150, 28, 84, 41, 123, 158, 52, 156],
    [46, 138, 203, 187, 139, 206, 196, 166],
    [76, 17, 51, 153, 37, 111, 122, 155],
    [43, 129, 176, 106, 107, 110, 119, 146],
    [16, 48, 144, 10, 30, 90, 59, 177],
    [109, 116, 137, 200, 178, 112, 125, 164],
    [70, 210, 208, 202, 184, 130, 179, 115],
    [134, 191, 151, 31, 93, 68, 204, 190],
    [148, 22, 66, 198, 172, 94, 71, 2],
    [6, 18, 54, 162, 64, 192, 154, 40],
    [120, 149, 25, 75, 14, 42, 126, 167],
    [79, 26, 78, 23, 69, 207, 199, 175],
    [103, 98, 83, 38, 114, 131, 182, 124],
    [161, 61, 183, 127, 170, 88, 53, 159],
    [55, 165, 73, 8, 24, 72, 5, 15],
    [45, 135, 194, 160, 58, 174, 100, 89],
];

fn encode_exp_char(val: u32) -> [u8; 8] {
    let mut grp = 0_usize;
    for i in (0..5).rev() {
        if val >= EXP_GSUM[i] {
            grp = i;
            break;
        }
    }
    let off = val - EXP_GSUM[grp];
    let t_even = EXP_EVEN_TOTAL[grp];
    let v_odd = off / t_even;
    let v_even = off % t_even;
    let odd_w = rss_widths::<4>(v_odd, EXP_ODD_SUM[grp], EXP_ODD_MAX[grp], true);
    let even_w = rss_widths::<4>(v_even, 17 - EXP_ODD_SUM[grp], EXP_EVEN_MAX[grp], false);
    let mut out = [0_u8; 8];
    for i in 0..4 {
        out[i * 2] = odd_w[i];
        out[i * 2 + 1] = even_w[i];
    }
    out
}

fn decode_exp_char(w: [u8; 8]) -> Option<u32> {
    let odd = [w[0], w[2], w[4], w[6]];
    let even = [w[1], w[3], w[5], w[7]];
    let odd_sum: usize = odd.iter().map(|&x| usize::from(x)).sum();
    let grp = EXP_ODD_SUM.iter().position(|&s| s == odd_sum)?;
    let v_odd = rss_value(&odd, EXP_ODD_MAX[grp], true)?;
    let v_even = rss_value(&even, EXP_EVEN_MAX[grp], false)?;
    let val = EXP_GSUM[grp] + v_odd * EXP_EVEN_TOTAL[grp] + v_even;
    (val < 4192).then_some(val)
}

fn exp_weight_portion(
    widths: &[u8; 8],
    finder_val: usize,
    is_odd_pattern: bool,
    is_left: bool,
) -> u32 {
    if finder_val == 0 && is_odd_pattern && is_left {
        return 0;
    }
    let row = 4 * finder_val + if is_odd_pattern { 0 } else { 2 } + usize::from(!is_left) - 1;
    let mut sum = 0_u32;
    for (w, weight) in widths.iter().zip(&EXP_WEIGHTS[row]) {
        sum += u32::from(*w) * *weight;
    }
    sum % 211
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpMode {
    Numeric,
    Alnum,
    Iso646,
}

fn push_msb(out: &mut Vec<u8>, val: u32, count: usize) {
    for shift in (0..count).rev() {
        out.push(((val >> shift) & 1) as u8);
    }
}

fn append_general_purpose_bits(raw: &[u8], bits: &mut Vec<u8>) -> Result<ExpMode, BarcodeError> {
    let mut mode = ExpMode::Numeric;
    let mut i = 0_usize;
    while i < raw.len() {
        match mode {
            ExpMode::Numeric => {
                if i + 1 < raw.len()
                    && (raw[i].is_ascii_digit() || raw[i] == 0x1D)
                    && (raw[i + 1].is_ascii_digit() || raw[i + 1] == 0x1D)
                {
                    let d1 = if raw[i] == 0x1D {
                        10
                    } else {
                        u32::from(raw[i] - b'0')
                    };
                    let d2 = if raw[i + 1] == 0x1D {
                        10
                    } else {
                        u32::from(raw[i + 1] - b'0')
                    };
                    push_msb(bits, d1 * 11 + d2 + 8, 7);
                    i += 2;
                    continue;
                }
                if i + 1 == raw.len() && raw[i].is_ascii_digit() {
                    // Single trailing digit at end of stream: encode (d, FNC1) or 4-bit (d + 1) if fits.
                    let d1 = u32::from(raw[i] - b'0');
                    push_msb(bits, d1 * 11 + 10 + 8, 7);
                    i += 1;
                    continue;
                }
                // Latch Numeric -> Alphanumeric (`0000`).
                push_msb(bits, 0, 4);
                mode = ExpMode::Alnum;
            }
            ExpMode::Alnum => {
                // If >= 4 consecutive digits follow, latch back to Numeric (`000`).
                let digit_run = raw[i..].iter().take_while(|b| b.is_ascii_digit()).count();
                if digit_run >= 4 {
                    push_msb(bits, 0, 3);
                    mode = ExpMode::Numeric;
                    continue;
                }
                let b = raw[i];
                match b {
                    0x1D => {
                        push_msb(bits, 15, 5);
                        i += 1;
                    }
                    b'0'..=b'9' => {
                        push_msb(bits, u32::from(b - b'0') + 5, 5);
                        i += 1;
                    }
                    b'A'..=b'Z' => {
                        push_msb(bits, u32::from(b - b'A') + 32, 6);
                        i += 1;
                    }
                    b'*' => {
                        push_msb(bits, 58, 6);
                        i += 1;
                    }
                    b',' => {
                        push_msb(bits, 59, 6);
                        i += 1;
                    }
                    b'-' => {
                        push_msb(bits, 60, 6);
                        i += 1;
                    }
                    b'.' => {
                        push_msb(bits, 61, 6);
                        i += 1;
                    }
                    b'/' => {
                        push_msb(bits, 62, 6);
                        i += 1;
                    }
                    _ => {
                        // Latch Alphanumeric -> ISO/IEC 646 (`00100`).
                        push_msb(bits, 4, 5);
                        mode = ExpMode::Iso646;
                    }
                }
            }
            ExpMode::Iso646 => {
                let digit_run = raw[i..].iter().take_while(|b| b.is_ascii_digit()).count();
                if digit_run >= 4 {
                    push_msb(bits, 0, 3);
                    mode = ExpMode::Numeric;
                    continue;
                }
                let b = raw[i];
                match b {
                    0x1D => {
                        push_msb(bits, 15, 5);
                        i += 1;
                    }
                    b'0'..=b'9' => {
                        push_msb(bits, u32::from(b - b'0') + 5, 5);
                        i += 1;
                    }
                    b'A'..=b'Z' => {
                        push_msb(bits, u32::from(b - b'A') + 64, 7);
                        i += 1;
                    }
                    b'a'..=b'z' => {
                        push_msb(bits, u32::from(b - b'a') + 90, 7);
                        i += 1;
                    }
                    _ => {
                        let code: u32 = match b {
                            b'!' => 232,
                            b'"' => 233,
                            b'%' => 234,
                            b'&' => 235,
                            b'\'' => 236,
                            b'(' => 237,
                            b')' => 238,
                            b'*' => 239,
                            b'+' => 240,
                            b',' => 241,
                            b'-' => 242,
                            b'.' => 243,
                            b'/' => 244,
                            b':' => 245,
                            b';' => 246,
                            b'<' => 247,
                            b'=' => 248,
                            b'>' => 249,
                            b'?' => 250,
                            b'_' => 251,
                            b' ' => 252,
                            _ => {
                                return Err(BarcodeError::invalid_input(
                                    BarcodeFormat::DataBarExpanded,
                                    format!(
                                        "unsupported ISO/IEC 646 byte 0x{b:02X} in DataBar Expanded"
                                    ),
                                ));
                            }
                        };
                        push_msb(bits, code, 8);
                        i += 1;
                    }
                }
            }
        }
    }
    Ok(mode)
}

/// Encodes `text` into an ISO/IEC 24724 §7.2 bit stream (`2..=21` 12-bit data characters),
/// writing the linkage bit (`0`), encodation method (`1` for `(01)` GTIN + AIs, `00` for general
/// purpose), and the 2-bit variable-length symbol size field.
fn encode_exp_bits(text: &str) -> Result<Vec<u8>, BarcodeError> {
    if text.is_empty() {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::DataBarExpanded,
            "payload cannot be empty",
        ));
    }
    let raw = if text.starts_with('(') {
        prepare_gs1_bytes(BarcodeFormat::DataBarExpanded, text.as_bytes())?
    } else {
        text.as_bytes().to_vec()
    };

    // Check if payload begins with AI `01` + valid 14-digit GTIN (`AI01AndOtherAIs`, method `1`).
    let can_use_ai01 =
        raw.len() >= 16 && &raw[..2] == b"01" && raw[2..16].iter().all(u8::is_ascii_digit) && {
            let mut d = [0_u8; 14];
            for (dst, &src) in d.iter_mut().zip(&raw[2..16]) {
                *dst = src - b'0';
            }
            mod10_check_digit(&d[..13]) == d[13]
        };

    let mut bits = Vec::with_capacity(raw.len() * 8 + 24);
    let size_bit_pos: usize;
    let end_mode: ExpMode;

    if can_use_ai01 {
        // Method `1` (AI 01 and other AIs): linkage(1) + method `1`(1) + var-len(2) = 4 header bits.
        bits.push(0); // linkage = 0
        bits.push(1); // method `1`
        size_bit_pos = 2;
        bits.push(0); // placeholder for var-len parity bit
        bits.push(0); // placeholder for var-len >14 bit

        let indicator = u32::from(raw[2] - b'0');
        push_msb(&mut bits, indicator, 4);
        // Compress digits 3..15 (12 core GTIN digits, omitting AI `01`, indicator, and Mod-10 check digit)
        // in four 3-digit 10-bit groups (40 bits).
        for grp in 0..4 {
            let base = 3 + grp * 3;
            let v = u32::from(raw[base] - b'0') * 100
                + u32::from(raw[base + 1] - b'0') * 10
                + u32::from(raw[base + 2] - b'0');
            push_msb(&mut bits, v, 10);
        }
        end_mode = append_general_purpose_bits(&raw[16..], &mut bits)?;
    } else {
        // Method `00` (General-purpose AI stream): linkage(1) + method `00`(2) + var-len(2) = 5 header bits.
        bits.push(0); // linkage = 0
        bits.push(0);
        bits.push(0);
        size_bit_pos = 3;
        bits.push(0); // placeholder for var-len parity bit
        bits.push(0); // placeholder for var-len >14 bit
        end_mode = append_general_purpose_bits(&raw, &mut bits)?;
    }

    if bits.len() > 252 {
        return Err(BarcodeError::capacity(
            BarcodeFormat::DataBarExpanded,
            "payload exceeds 252-bit DataBar Expanded capacity (21 data characters)",
        ));
    }

    // Pad to at least 3 data characters (so total symbol chars = 1 + data_chars is in 4..=22).
    let num_data_chars = bits.len().div_ceil(12).max(3);
    let target_bits = num_data_chars * 12;
    let mut rem = target_bits - bits.len();
    if end_mode == ExpMode::Numeric && rem >= 4 {
        // Latch Numeric -> Alphanumeric (`0000`) before `00100` padding.
        for _ in 0..4 {
            bits.push(0);
        }
        rem -= 4;
    } else if end_mode == ExpMode::Numeric && rem > 0 {
        bits.resize(target_bits, 0);
        rem = 0;
    }
    const ALPHA_PAD: [u8; 5] = [0, 0, 1, 0, 0];
    for i in 0..rem {
        bits.push(ALPHA_PAD[i % 5]);
    }

    let total_symbol_chars = num_data_chars + 1;
    // ISO/IEC 24724 §7.2.2 variable-length symbol bit field:
    // first bit: 0 for even symbol character count, 1 for odd;
    // second bit: 0 for <= 14 symbol characters, 1 for >= 15.
    bits[size_bit_pos] = (total_symbol_chars % 2) as u8;
    bits[size_bit_pos + 1] = u8::from(total_symbol_chars > 14);
    Ok(bits)
}

/// Formats a raw GS1 element-string byte slice (`0x1D` separators, no parentheses) into
/// canonical human-readable `(AI)value` form when valid GS1 AI prefixes are present.
fn format_gs1_element_string(raw: &str) -> String {
    if let Some(formatted) = try_format_gs1_ais(raw.as_bytes()) {
        formatted
    } else {
        raw.to_owned()
    }
}

fn try_format_gs1_ais(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 3 || !bytes[0].is_ascii_digit() || !bytes[1].is_ascii_digit() {
        return None;
    }
    let mut out = String::with_capacity(bytes.len() + 8);
    let mut i = 0_usize;
    while i < bytes.len() {
        if bytes[i] == 0x1D {
            i += 1;
            continue;
        }
        if i + 2 > bytes.len() || !bytes[i].is_ascii_digit() || !bytes[i + 1].is_ascii_digit() {
            return None;
        }
        let p2 = (bytes[i] - b'0') * 10 + (bytes[i + 1] - b'0');
        // Lookup (ai_len, fixed_data_len_opt) per GS1 General Specifications.
        let spec: Option<(usize, Option<usize>)> = match p2 {
            0 => Some((2, Some(18))),
            1..=3 => Some((2, Some(14))),
            10 => Some((2, None)),
            11..=13 | 15..=17 => Some((2, Some(6))),
            20 => Some((2, Some(2))),
            21 | 22 => Some((2, None)),
            30 | 37 => Some((2, None)),
            31..=36 => (i + 4 <= bytes.len()
                && bytes[i + 2].is_ascii_digit()
                && bytes[i + 3].is_ascii_digit())
            .then_some((4, Some(6))),
            39 => (i + 4 <= bytes.len()
                && bytes[i + 2].is_ascii_digit()
                && bytes[i + 3].is_ascii_digit())
            .then_some((4, None)),
            40..=42 => (i + 3 <= bytes.len() && bytes[i + 2].is_ascii_digit()).then(|| {
                let d2 = bytes[i + 2];
                if p2 == 41 {
                    (3, Some(13))
                } else if p2 == 42 && matches!(d2, b'2' | b'4' | b'6') {
                    (3, Some(3))
                } else {
                    (3, None)
                }
            }),
            90..=99 => Some((2, None)),
            _ => None,
        };
        let (ai_len, fixed_len) = spec?;
        if i + ai_len > bytes.len() || !bytes[i..i + ai_len].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let ai_str = std::str::from_utf8(&bytes[i..i + ai_len]).ok()?;
        i += ai_len;
        let val_slice = if let Some(flen) = fixed_len {
            if i + flen > bytes.len() {
                return None;
            }
            let s = &bytes[i..i + flen];
            i += flen;
            if i < bytes.len() && bytes[i] == 0x1D {
                i += 1;
            }
            s
        } else {
            let end = bytes[i..]
                .iter()
                .position(|&b| b == 0x1D)
                .map_or(bytes.len(), |off| i + off);
            if end == i {
                return None;
            }
            let s = &bytes[i..end];
            i = (end + 1).min(bytes.len());
            s
        };
        let val_str = std::str::from_utf8(val_slice).ok()?;
        out.push('(');
        out.push_str(ai_str);
        out.push(')');
        out.push_str(val_str);
    }
    (!out.is_empty()).then_some(out)
}

fn decode_general_purpose_bits(bits: &[u8], start_pos: usize) -> Option<String> {
    let read = |pos: usize, len: usize| -> Option<u32> {
        if pos + len > bits.len() {
            return None;
        }
        let mut v = 0_u32;
        for &b in &bits[pos..pos + len] {
            v = (v << 1) | u32::from(b);
        }
        Some(v)
    };

    let mut mode = ExpMode::Numeric;
    let mut pos = start_pos;
    let mut out = String::new();

    while pos < bits.len() {
        match mode {
            ExpMode::Numeric => {
                if pos + 7 > bits.len() {
                    if pos + 4 <= bits.len() {
                        let v4 = read(pos, 4)?;
                        if v4 == 0 {
                            break;
                        }
                        if v4 <= 10 {
                            out.push((b'0' + (v4 - 1) as u8) as char);
                        }
                    }
                    break;
                }
                if read(pos, 4)? == 0 {
                    mode = ExpMode::Alnum;
                    pos += 4;
                    continue;
                }
                let v = read(pos, 7)?;
                if v < 8 {
                    return None;
                }
                let pair = v - 8;
                let d1 = pair / 11;
                let d2 = pair % 11;
                if d1 > 10 || d2 > 10 {
                    return None;
                }
                if d1 == 10 {
                    out.push('\u{001D}');
                } else {
                    out.push((b'0' + d1 as u8) as char);
                }
                if d2 == 10 {
                    if pos + 7 < bits.len() {
                        out.push('\u{001D}');
                    }
                } else {
                    out.push((b'0' + d2 as u8) as char);
                }
                pos += 7;
            }
            ExpMode::Alnum => {
                if pos + 3 <= bits.len() && read(pos, 3)? == 0 {
                    mode = ExpMode::Numeric;
                    pos += 3;
                    continue;
                }
                if pos + 5 > bits.len() {
                    break;
                }
                let p5 = read(pos, 5)?;
                if p5 == 4 {
                    mode = ExpMode::Iso646;
                    pos += 5;
                    continue;
                }
                if p5 == 15 {
                    out.push('\u{001D}');
                    pos += 5;
                    continue;
                }
                if (5..=14).contains(&p5) {
                    out.push((b'0' + (p5 - 5) as u8) as char);
                    pos += 5;
                    continue;
                }
                let Some(p6) = read(pos, 6) else {
                    break;
                };
                match p6 {
                    32..=57 => out.push((b'A' + (p6 - 32) as u8) as char),
                    58 => out.push('*'),
                    59 => out.push(','),
                    60 => out.push('-'),
                    61 => out.push('.'),
                    62 => out.push('/'),
                    _ => break,
                }
                pos += 6;
            }
            ExpMode::Iso646 => {
                if pos + 3 <= bits.len() && read(pos, 3)? == 0 {
                    mode = ExpMode::Numeric;
                    pos += 3;
                    continue;
                }
                if pos + 5 > bits.len() {
                    break;
                }
                let p5 = read(pos, 5)?;
                if p5 == 4 {
                    mode = ExpMode::Alnum;
                    pos += 5;
                    continue;
                }
                if p5 == 15 {
                    out.push('\u{001D}');
                    pos += 5;
                    continue;
                }
                if (5..=14).contains(&p5) {
                    out.push((b'0' + (p5 - 5) as u8) as char);
                    pos += 5;
                    continue;
                }
                let Some(p7) = read(pos, 7) else {
                    break;
                };
                if (64..=89).contains(&p7) {
                    out.push((b'A' + (p7 - 64) as u8) as char);
                    pos += 7;
                    continue;
                }
                if (90..=115).contains(&p7) {
                    out.push((b'a' + (p7 - 90) as u8) as char);
                    pos += 7;
                    continue;
                }
                let Some(p8) = read(pos, 8) else {
                    break;
                };
                let ch = match p8 {
                    232 => '!',
                    233 => '"',
                    234 => '%',
                    235 => '&',
                    236 => '\'',
                    237 => '(',
                    238 => ')',
                    239 => '*',
                    240 => '+',
                    241 => ',',
                    242 => '-',
                    243 => '.',
                    244 => '/',
                    245 => ':',
                    246 => ';',
                    247 => '<',
                    248 => '=',
                    249 => '>',
                    250 => '?',
                    251 => '_',
                    252 => ' ',
                    _ => break,
                };
                out.push(ch);
                pos += 8;
            }
        }
    }
    Some(out)
}

fn decode_exp_bits(bits: &[u8]) -> Option<String> {
    if bits.len() < 24 {
        return None;
    }
    let read = |pos: usize, len: usize| -> Option<u32> {
        if pos + len > bits.len() {
            return None;
        }
        let mut v = 0_u32;
        for &b in &bits[pos..pos + len] {
            v = (v << 1) | u32::from(b);
        }
        Some(v)
    };

    // Method `1`: AI (01) + other AIs (`bits[1] == 1`).
    if bits[1] == 1 {
        let mut digits = [0_u8; 14];
        digits[0] = read(4, 4)? as u8;
        if digits[0] > 9 {
            return None;
        }
        for grp in 0..4 {
            let v = read(8 + grp * 10, 10)?;
            if v >= 1000 {
                return None;
            }
            digits[1 + grp * 3] = (v / 100) as u8;
            digits[2 + grp * 3] = ((v / 10) % 10) as u8;
            digits[3 + grp * 3] = (v % 10) as u8;
        }
        digits[13] = mod10_check_digit(&digits[..13]);
        let mut raw = String::from("01");
        for d in digits {
            raw.push((b'0' + d) as char);
        }
        let tail = decode_general_purpose_bits(bits, 48)?;
        raw.push_str(&tail.trim_end_matches('\u{001D}'));
        return Some(format_gs1_element_string(&raw));
    }

    // Method `00`: General-purpose AI decoder (`bits[1] == 0 && bits[2] == 0`, 5-bit header).
    if bits[1] == 0 && bits[2] == 0 {
        let raw = decode_general_purpose_bits(bits, 5)?;
        let cleaned = raw.trim_end_matches('\u{001D}');
        if cleaned.is_empty() {
            return None;
        }
        return Some(format_gs1_element_string(cleaned));
    }

    // Compressed fixed-weight/date methods `0100` (`3103`), `0101` (`3202`/`3203`), `01100xx` (`392x`/`393x`), `0111xxx` (`310x`/`320x` + date).
    let m4 = read(1, 4)?;
    if m4 == 4 || m4 == 5 {
        let mut digits = [0_u8; 14];
        digits[0] = 9;
        for grp in 0..4 {
            let v = read(5 + grp * 10, 10)?;
            if v >= 1000 {
                return None;
            }
            digits[1 + grp * 3] = (v / 100) as u8;
            digits[2 + grp * 3] = ((v / 10) % 10) as u8;
            digits[3 + grp * 3] = (v % 10) as u8;
        }
        digits[13] = mod10_check_digit(&digits[..13]);
        let weight = read(45, 15)?;
        let gtin: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
        if m4 == 4 {
            return Some(format!("(01){gtin}(3103){weight:06}"));
        }
        let (ai, w_val) = if weight < 10_000 {
            ("3202", weight)
        } else {
            ("3203", weight - 10_000)
        };
        return Some(format!("(01){gtin}({ai}){w_val:06}"));
    }

    None
}

/// Encodes GS1 `DataBar` Expanded (single-row or multi-row stacked).
pub(crate) fn encode_databar_expanded(
    text: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let bits = encode_exp_bits(text)?;
    let num_data_chars = bits.len() / 12;
    let total_chars = num_data_chars + 1; // check char + data chars (3..=22)
    let num_pairs = total_chars.div_ceil(2); // 2..=11 pairs
    let finder_seq = FINDER_SEQ[num_pairs - 2];

    let mut data_widths: Vec<[u8; 8]> = Vec::with_capacity(num_data_chars);
    for chunk in bits.as_chunks::<12>().0 {
        let mut v = 0_u32;
        for &b in chunk {
            v = (v << 1) | u32::from(b);
        }
        data_widths.push(encode_exp_char(v));
    }

    // Compute Mod-211 weighted checksum across all non-check characters (character slots 1..total_chars).
    let mut check_sum = 0_u32;
    for (slot_idx, w) in data_widths.iter().enumerate() {
        let sym_pos = slot_idx + 1;
        let pair_idx = sym_pos / 2;
        let is_left = sym_pos.is_multiple_of(2);
        let is_odd_pattern = pair_idx.is_multiple_of(2);
        let finder_val = finder_seq[pair_idx];
        check_sum = (check_sum + exp_weight_portion(w, finder_val, is_odd_pattern, is_left)) % 211;
    }
    let check_val = 211 * ((total_chars - 4) as u32) + check_sum;
    let check_w = encode_exp_char(check_val);

    let mut all_chars = Vec::with_capacity(total_chars);
    all_chars.push(check_w);
    all_chars.extend_from_slice(&data_widths);

    // Emit pairs in `pair_range` using ISO/IEC 24724 §7.2 polarity and reversal rules:
    // - Left guard `[1, 1]` starts on SPACE if first pair is odd-numbered (`p % 2 == 0` -> `S, B`),
    //   or on BAR if the row begins with an even-numbered pair (`p % 2 == 1` -> `B, S`).
    // - For pair `p`:
    //   - `is_odd_pattern = (p % 2 == 0)`
    //   - `left_char` (`all_chars[2 * p]`): UNREVERSED, starts `S` when `is_odd_pattern` else `B`.
    //   - `finder`: `EXP_FINDERS[finder_seq[p]]` UNREVERSED (`S,B,S,B,S`) when `is_odd_pattern`,
    //     or REVERSED (`B,S,B,S,B`) when `!is_odd_pattern`.
    //   - `right_char` (`all_chars[2 * p + 1]`, if present): REVERSED, starts `B` when
    //     `is_odd_pattern` else `S`.
    // - Right guard `[1, 1]`: continues strict dark/light alternation after the final element.
    let emit_row = |pair_range: Range<usize>| -> Vec<u8> {
        let mut row = Vec::new();
        let first_is_odd = pair_range.start.is_multiple_of(2);
        push_widths(&mut row, &[1, 1], !first_is_odd);
        let mut next_dark = !first_is_odd;
        for p in pair_range {
            let is_odd = p.is_multiple_of(2);
            debug_assert_eq!(next_dark, !is_odd);
            push_widths(&mut row, &all_chars[p * 2], next_dark);
            let mut f_w = EXP_FINDERS[finder_seq[p]];
            if !is_odd {
                f_w.reverse();
            }
            push_widths(&mut row, &f_w, next_dark);
            next_dark = !next_dark;
            if let Some(&right_c) = all_chars.get(p * 2 + 1) {
                let mut r_rev = right_c;
                r_rev.reverse();
                push_widths(&mut row, &r_rev, next_dark);
            }
        }
        push_widths(&mut row, &[1, 1], next_dark);
        row
    };

    let hri = decode_exp_bits(&bits).unwrap_or_else(|| text.to_owned());

    if options.stacked == StackedMode::Stacked && num_pairs >= 2 {
        let pairs_per_row = 2_usize;
        let num_rows = num_pairs.div_ceil(pairs_per_row);
        let mut row_vecs = Vec::with_capacity(num_rows);
        let mut max_w = 0_usize;
        for r in 0..num_rows {
            let start_p = r * pairs_per_row;
            let end_p = (start_p + pairs_per_row).min(num_pairs);
            let rv = emit_row(start_p..end_p);
            max_w = max_w.max(rv.len());
            row_vecs.push(rv);
        }
        let row_h = 8_u32;
        let sep_h = 3_u32;
        let total_h = (num_rows as u32) * row_h + ((num_rows - 1) as u32) * sep_h;
        let mut modules = vec![0_u8; max_w * total_h as usize];
        for (r_idx, rv) in row_vecs.iter().enumerate() {
            let base_y = (r_idx as u32) * (row_h + sep_h);
            for dy in 0..row_h {
                let off = ((base_y + dy) as usize) * max_w;
                modules[off..off + rv.len()].copy_from_slice(rv);
            }
            if r_idx + 1 < num_rows {
                let sep_y = (base_y + row_h) as usize;
                let next_rv = &row_vecs[r_idx + 1];
                for x in 4..max_w.saturating_sub(4) {
                    let top_b = rv.get(x).copied().unwrap_or(0);
                    let bot_b = next_rv.get(x).copied().unwrap_or(0);
                    modules[sep_y * max_w + x] = u8::from(top_b == 0);
                    modules[(sep_y + 1) * max_w + x] = u8::from(x % 2 == 0);
                    modules[(sep_y + 2) * max_w + x] = u8::from(bot_b == 0);
                }
            }
        }
        return BarcodeSymbol::new(
            BarcodeFormat::DataBarExpanded,
            max_w as u32,
            total_h,
            SymbolGeometry::SquareModules,
            modules,
            hri,
            None,
            Some(String::from("Stacked")),
            options,
        );
    }

    let modules = emit_row(0..num_pairs);
    linear_symbol(BarcodeFormat::DataBarExpanded, modules, hri, options)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DecodedExpPair {
    finder_val: usize,
    is_odd_pattern: bool,
    left_val: u32,
    left_w: [u8; 8],
    right: Option<(u32, [u8; 8])>,
}

/// Extracts a contiguous sequence of expanded pairs from a single scanline starting with either
/// an odd-numbered pair (`start_from_even = false`, left guard `[S, B]`) or an even-numbered pair
/// (`start_from_even = true`, left guard `[B, S]`).
fn extract_expanded_pairs_mode(
    runs: &[Run],
    start_from_even: bool,
) -> Option<(Vec<DecodedExpPair>, f32, f32)> {
    if runs.len() < 15 {
        return None;
    }
    for start_idx in 0..runs.len().saturating_sub(14) {
        if !runs[start_idx].dark {
            continue;
        }
        let mut pos: usize;
        let unit: f32;
        let sx: f32;

        if !start_from_even {
            // Left guard is `[1, 1](S, B)`: `runs[start_idx]` is the 1-module `B` bar, followed by `left_char` (`S..B`).
            let Some(first_w) = normalize_fixed_widths::<8>(&runs[start_idx + 1..], 17, 0.45)
            else {
                continue;
            };
            let _ = first_w;
            let px17: u32 = runs[start_idx + 1..start_idx + 9]
                .iter()
                .map(|r| r.len)
                .sum();
            unit = px17 as f32 / 17.0;
            let gb = runs[start_idx].len as f32 / unit;
            if !(0.45..=1.75).contains(&gb) || !has_quiet_zone_before(runs, start_idx, unit * 0.5) {
                continue;
            }
            pos = start_idx + 1;
            sx = (runs[start_idx].start as f32 - unit).max(0.0);
        } else {
            // Left guard is `[1, 1](B, S)`: `runs[start_idx..start_idx + 2]` is `[B, S]`, followed by `left_char` (`B..S`).
            if normalize_fixed_widths::<2>(&runs[start_idx..], 2, 0.45) != Some([1, 1]) {
                continue;
            }
            unit = (runs[start_idx].len + runs[start_idx + 1].len) as f32 / 2.0;
            if !has_quiet_zone_before(runs, start_idx, unit * 0.5) {
                continue;
            }
            pos = start_idx + 2;
            sx = runs[start_idx].start as f32;
        }

        let is_right_guard = |p: usize, expected_dark: bool| -> Option<f32> {
            let r = runs.get(p)?;
            if r.dark != expected_dark {
                return None;
            }
            if expected_dark {
                // Right guard `[1, 1](B, S)`: `runs[p]` is 1-module `B`, followed by `>= 1` module `S` (quiet zone).
                let w = r.len as f32 / unit;
                if (0.45..=1.75).contains(&w) && has_quiet_zone_after(runs, p + 1, unit * 0.8) {
                    return Some((r.start + r.len) as f32 + unit);
                }
            } else if p + 1 < runs.len()
                && normalize_fixed_widths::<2>(&runs[p..], 2, 0.45) == Some([1, 1])
                && has_quiet_zone_after(runs, p + 2, unit * 0.5)
            {
                let last_b = runs[p + 1];
                return Some((last_b.start + last_b.len) as f32);
            }
            None
        };

        let mut pairs = Vec::new();
        let mut end_x_opt = None;

        while pos + 13 <= runs.len() {
            let is_odd = (pairs.len() + usize::from(start_from_even)).is_multiple_of(2);
            if runs[pos].dark != !is_odd {
                break;
            }
            let Some(wl) = normalize_fixed_widths::<8>(&runs[pos..], 17, 0.45) else {
                break;
            };
            let Some(vl) = decode_exp_char(wl) else {
                break;
            };
            let Some(mut fw) = normalize_fixed_widths::<5>(&runs[pos + 8..], 15, 0.45) else {
                break;
            };
            if !is_odd {
                fw.reverse();
            }
            let Some(finder_val) = EXP_FINDERS.iter().position(|&p| p == fw) else {
                break;
            };
            pos += 13;
            let next_dark = is_odd;

            // After finder: either a 17-module right character or the right guard (for odd-count symbols).
            if pos + 8 <= runs.len()
                && let Some(mut wr) = normalize_fixed_widths::<8>(&runs[pos..], 17, 0.45)
            {
                wr.reverse();
                if let Some(vr) = decode_exp_char(wr) {
                    pairs.push(DecodedExpPair {
                        finder_val,
                        is_odd_pattern: is_odd,
                        left_val: vl,
                        left_w: wl,
                        right: Some((vr, wr)),
                    });
                    pos += 8;
                    if let Some(ex) = is_right_guard(pos, next_dark) {
                        end_x_opt = Some(ex);
                        // Keep trying if another pair follows on the same row; only break if next pair doesn't match.
                        if pos + 13 > runs.len()
                            || normalize_fixed_widths::<8>(&runs[pos..], 17, 0.45).is_none()
                        {
                            break;
                        }
                        end_x_opt = None;
                    }
                    continue;
                }
            }

            if let Some(ex) = is_right_guard(pos, next_dark) {
                pairs.push(DecodedExpPair {
                    finder_val,
                    is_odd_pattern: is_odd,
                    left_val: vl,
                    left_w: wl,
                    right: None,
                });
                end_x_opt = Some(ex);
            }
            break;
        }

        if let Some(ex) = end_x_opt
            && !pairs.is_empty()
        {
            return Some((pairs, sx, ex));
        }
    }
    None
}

fn finish_expanded_pairs(pairs: &[DecodedExpPair]) -> Option<String> {
    if !(2..=11).contains(&pairs.len()) {
        return None;
    }
    let expected_seq = FINDER_SEQ[pairs.len() - 2];
    for (idx, (pair, &exp_f)) in pairs.iter().zip(expected_seq).enumerate() {
        if pair.finder_val != exp_f || pair.is_odd_pattern != idx.is_multiple_of(2) {
            return None;
        }
        if idx + 1 < pairs.len() && pair.right.is_none() {
            return None;
        }
    }

    let first = &pairs[0];
    let (first_data_val, first_data_w) = first.right?;
    let mut check_sum =
        exp_weight_portion(&first_data_w, first.finder_val, first.is_odd_pattern, false);
    let mut total_chars = 2_usize;
    let mut data_vals = Vec::with_capacity(pairs.len() * 2);
    data_vals.push(first_data_val);

    for pair in &pairs[1..] {
        check_sum = (check_sum
            + exp_weight_portion(&pair.left_w, pair.finder_val, pair.is_odd_pattern, true))
            % 211;
        total_chars += 1;
        data_vals.push(pair.left_val);
        if let Some((rv, rw)) = pair.right {
            check_sum = (check_sum
                + exp_weight_portion(&rw, pair.finder_val, pair.is_odd_pattern, false))
                % 211;
            total_chars += 1;
            data_vals.push(rv);
        }
    }

    if total_chars < 4 {
        // 3-character symbols have `211 * (3 - 4)` inapplicable? Wait: ISO/IEC 24724 minimum Expanded
        // symbol has 4 symbol characters (1 check + 3 data chars) -> `211 * (s - 4) + checksum`.
        // For 3-character symbols (if any), `check_val == checksum` would underflow `s - 4`; guard >= 4.
        if total_chars == 3 {
            return None;
        }
    }
    let expected_check_val = 211 * ((total_chars - 4) as u32) + check_sum;
    if first.left_val != expected_check_val {
        return None;
    }

    let mut bits = Vec::with_capacity(data_vals.len() * 12);
    for v in data_vals {
        push_msb(&mut bits, v, 12);
    }
    decode_exp_bits(&bits)
}

/// Scans a single scanline for a single-row GS1 `DataBar` Expanded symbol.
pub(crate) fn decode_databar_expanded_row(runs: &[Run]) -> Option<RowDecode> {
    let (pairs, start_x, end_x) = extract_expanded_pairs_mode(runs, false)?;
    let text = finish_expanded_pairs(&pairs)?;
    let raw_bytes = text.as_bytes().to_vec();
    Some(RowDecode {
        format: BarcodeFormat::DataBarExpanded,
        text,
        raw_bytes,
        start_x,
        end_x,
        reversed: false,
        addon: None,
    })
}

/// Decodes a multi-row GS1 `DataBar` Expanded Stacked symbol from a binary image.
pub(crate) fn decode_stacked_expanded(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Option<DecodedBarcode>, BarcodeError> {
    if matrix.width < 36 || matrix.height < 16 {
        return Ok(None);
    }
    let mut row_groups: Vec<(Vec<DecodedExpPair>, f32, f32, f32)> = Vec::new();
    let step = (matrix.height / 40).max(1);
    let mut y = 0_u32;
    while y < matrix.height {
        if y.is_multiple_of(step * 8) {
            options.cancel.check()?;
        }
        let runs = extract_runs(matrix, y);
        let found = extract_expanded_pairs_mode(&runs, false)
            .or_else(|| extract_expanded_pairs_mode(&runs, true));
        if let Some((pairs, sx, ex)) = found {
            let duplicate = row_groups.last().is_some_and(|prev| prev.0 == pairs);
            if !duplicate {
                row_groups.push((pairs, sx, ex, y as f32));
            }
        }
        y = y.saturating_add(step);
    }
    if row_groups.len() < 2 {
        return Ok(None);
    }

    let mut all_pairs = Vec::new();
    let mut x0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y0 = f32::INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for (pairs, sx, ex, ry) in &row_groups {
        all_pairs.extend_from_slice(pairs);
        x0 = x0.min(*sx);
        x1 = x1.max(*ex);
        y0 = y0.min(*ry);
        y1 = y1.max(*ry + 1.0);
    }
    let text_opt = finish_expanded_pairs(&all_pairs).or_else(|| {
        let mut rev_groups = row_groups.clone();
        rev_groups.reverse();
        let mut rev_pairs = Vec::new();
        for (pairs, ..) in &rev_groups {
            rev_pairs.extend_from_slice(pairs);
        }
        finish_expanded_pairs(&rev_pairs)
    });
    let Some(text) = text_opt else {
        return Ok(None);
    };
    let raw_bytes = text.as_bytes().to_vec();
    Ok(Some(DecodedBarcode {
        format: BarcodeFormat::DataBarExpanded,
        text,
        raw_bytes,
        quad: Quad {
            ul: Point::new(x0, y0),
            ur: Point::new(x1.min(matrix.width as f32), y0),
            ll: Point::new(x0, y1.min(matrix.height as f32)),
            lr: Point::new(x1.min(matrix.width as f32), y1.min(matrix.height as f32)),
        },
        orientation: SymbolOrientation::Deg0,
        ecc_level: None,
        version: Some(String::from("Stacked")),
        eci: None,
        addon: None,
        errors_corrected: 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_ranking_is_exact_bijection() {
        for v in [0_u32, 1, 17, 80, 160] {
            let w = rss_widths::<4>(v, 12, 8, false);
            assert_eq!(rss_value(&w, 8, false), Some(v));
        }
        for v in [0_u32, 1, 50, 125] {
            let w = rss_widths::<4>(v, 12, 8, true);
            assert_eq!(rss_value(&w, 8, true), Some(v));
        }
        for v in [0_u32, 1, 42, 88] {
            let w = rss_widths::<7>(v, 17, 6, false);
            assert_eq!(rss_value(&w, 6, false), Some(v));
        }
    }

    #[test]
    fn databar_limited_table_5_sums_to_2013571() {
        let mut total = 0_u32;
        for g in 0..7 {
            assert_eq!(total, LIMITED_GSUM[g], "group {g} gsum");
            let t_odd = count_compositions(LIMITED_ODD_SUM[g], 7, LIMITED_ODD_MAX[g], false);
            let t_even = count_compositions(26 - LIMITED_ODD_SUM[g], 7, LIMITED_EVEN_MAX[g], true);
            assert_eq!(t_even, LIMITED_T_EVEN[g], "group {g} t_even");
            total += t_odd * t_even;
        }
        assert_eq!(u64::from(total), LIMITED_SPLIT);
        for (idx, row) in LIMITED_CHECK_PATTERNS.iter().enumerate() {
            let s: u32 = row.iter().map(|&x| u32::from(x)).sum();
            assert_eq!(s, 18, "check pattern {idx} sum");
        }
    }
}
