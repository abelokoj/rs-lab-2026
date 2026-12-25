//! GS1 `DataBar` Omnidirectional/Stacked, `DataBarLimited`, and `DataBarExpanded`/Stacked
//! (ISO/IEC 24724).

use std::ops::Range;

use rupdf_core::{Point, Quad};

use crate::image::BitMatrix;
use crate::oned::itf::mod10_check_digit;
use crate::oned::{
    RowDecode, Run, extract_runs, linear_symbol, normalize_fixed_widths, push_widths,
};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
    StackedMode, SymbolGeometry, SymbolOrientation,
};

// ---------------------------------------------------------------------------
// Exact combinatorial ranking/unranking (ISO/IEC 24724 Annex B compatible)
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
    // Small DP table: dp[k][s][narrow_seen] for k <= 7, s <= 26.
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
    no_narrow: bool,
) -> [u8; N] {
    let mut out = [1_u8; N];
    let mut rem_sum = total;
    let mut need_narrow = no_narrow;
    for (i, slot) in out[..N - 1].iter_mut().enumerate() {
        let rem_elems = N - 1 - i;
        let mut chosen = 1_usize;
        for w in 1..=max_w {
            if rem_sum < w + rem_elems {
                break;
            }
            let next_need = need_narrow && w != 1;
            let sub = count_compositions(rem_sum - w, rem_elems, max_w, next_need);
            if val < sub {
                chosen = w;
                need_narrow = next_need;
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
fn rss_value<const N: usize>(widths: &[u8; N], max_w: usize, no_narrow: bool) -> Option<u32> {
    let total: usize = widths.iter().map(|&w| usize::from(w)).sum();
    let has_narrow = widths.contains(&1);
    if no_narrow && !has_narrow {
        return None;
    }
    for &w in widths {
        if w == 0 || usize::from(w) > max_w {
            return None;
        }
    }
    let mut val = 0_u32;
    let mut rem_sum = total;
    let mut need_narrow = no_narrow;
    for (i, &width) in widths[..N - 1].iter().enumerate() {
        let rem_elems = N - 1 - i;
        let target = usize::from(width);
        for w in 1..target {
            if rem_sum >= w + rem_elems {
                let next_need = need_narrow && w != 1;
                val += count_compositions(rem_sum - w, rem_elems, max_w, next_need);
            }
        }
        rem_sum -= target;
        if target == 1 {
            need_narrow = false;
        }
    }
    Some(val)
}

// ---------------------------------------------------------------------------
// 1. GS1 DataBar Omnidirectional / Stacked (ISO/IEC 24724 Clause 5)
// ---------------------------------------------------------------------------

/// ISO/IEC 24724 Table 1 (Outside 16-module character, 0..2841).
const OUTSIDE_ODD_SUM: [usize; 5] = [12, 10, 8, 6, 4];
const OUTSIDE_ODD_MAX: [usize; 5] = [8, 6, 4, 3, 1];
const OUTSIDE_EVEN_MAX: [usize; 5] = [1, 3, 5, 6, 8];
const OUTSIDE_EVEN_TOTAL: [u32; 5] = [1, 10, 34, 70, 126];
const OUTSIDE_GSUM: [u32; 5] = [0, 161, 961, 2015, 2715];

/// ISO/IEC 24724 Table 2 (Inside 15-module character, 0..1597).
const INSIDE_ODD_SUM: [usize; 4] = [4, 6, 8, 10];
const INSIDE_ODD_MAX: [usize; 4] = [1, 3, 5, 7];
const INSIDE_EVEN_MAX: [usize; 4] = [8, 5, 4, 2];
const INSIDE_EVEN_TOTAL: [u32; 4] = [81, 48, 20, 4];
const INSIDE_GSUM: [u32; 4] = [1516, 1036, 336, 0];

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
    if val < 2841 { Some(val) } else { None }
}

fn encode_databar_inside(val: u32) -> [u8; 8] {
    // Table 2 groups ordered by descending gsum: idx 3 (0..336), 2 (336..1036), 1 (1036..1516), 0 (1516..1597).
    let grp = if val >= 1516 {
        0
    } else if val >= 1036 {
        1
    } else if val >= 336 {
        2
    } else {
        3
    };
    let off = val - INSIDE_GSUM[grp];
    let t_even = INSIDE_EVEN_TOTAL[grp];
    let v_odd = off / t_even;
    let v_even = off % t_even;
    let odd_w = rss_widths::<4>(v_odd, INSIDE_ODD_SUM[grp], INSIDE_ODD_MAX[grp], false);
    let even_w = rss_widths::<4>(v_even, 15 - INSIDE_ODD_SUM[grp], INSIDE_EVEN_MAX[grp], true);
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
    let v_odd = rss_value(&odd, INSIDE_ODD_MAX[grp], false)?;
    let v_even = rss_value(&even, INSIDE_EVEN_MAX[grp], true)?;
    if v_even >= INSIDE_EVEN_TOTAL[grp] {
        return None;
    }
    let val = INSIDE_GSUM[grp] + v_odd * INSIDE_EVEN_TOTAL[grp] + v_even;
    if val < 1597 { Some(val) } else { None }
}

fn databar_checksum_char(widths: &[u8; 8], weight_offset: usize) -> u32 {
    // Powers of 3 mod 79 for 4 elements × 8 characters.
    let mut sum = 0_u32;
    let mut weight = 1_u32;
    for _ in 0..weight_offset {
        weight = (weight * 3) % 79;
    }
    for &w in widths {
        sum = (sum + u32::from(w) * weight) % 79;
        weight = (weight * 3) % 79;
    }
    sum
}

fn databar_finder_pair(check_mod79: u32) -> (usize, usize) {
    // ISO/IEC 24724 Clause 5.3.2: map 0..78 (excluding 8 and 72) into (f1, f2) in 0..9 x 0..9.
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

    let chk = (databar_checksum_char(&w1, 0)
        + databar_checksum_char(&w2, 8)
        + databar_checksum_char(&w3, 16)
        + databar_checksum_char(&w4, 24))
        % 79;
    let (f1, f2) = databar_finder_pair(chk);

    // Reverse w2 and w4 for symmetric center-meeting layout per ISO/IEC 24724 Clause 5.3.
    let mut w2_rev = w2;
    w2_rev.reverse();
    let mut w4_rev = w4;
    w4_rev.reverse();
    let mut f2_rev = DATABAR_FINDERS[f2];
    f2_rev.reverse();

    let hri: String = digits.iter().map(|&d| (b'0' + d) as char).collect();

    if options.stacked == StackedMode::Stacked {
        // Two 50-module rows (each: guard 2 (B,S) + char1 (B..S) + finder (B..B) + char2 (S..B) + guard 2 (S,B) = 50).
        let mut top = Vec::with_capacity(50);
        push_widths(&mut top, &[1, 1], true);
        push_widths(&mut top, &w1, true);
        push_widths(&mut top, &DATABAR_FINDERS[f1], true);
        push_widths(&mut top, &w2_rev, false);
        push_widths(&mut top, &[1, 1], false);

        let mut bot = Vec::with_capacity(50);
        push_widths(&mut bot, &[1, 1], true);
        push_widths(&mut bot, &w4_rev, true);
        push_widths(&mut bot, &f2_rev, true);
        push_widths(&mut bot, &w3, false);
        push_widths(&mut bot, &[1, 1], false);

        let top_h = 13_u32;
        let sep_h = 3_u32;
        let bot_h = 13_u32;
        let total_h = top_h + sep_h + bot_h;
        let mut modules = vec![0_u8; 50 * total_h as usize];
        for y in 0..top_h {
            modules[(y as usize) * 50..(y as usize + 1) * 50].copy_from_slice(&top);
        }
        // Separator: inverted top row, alternating center bar, inverted bottom row.
        for x in 4..46 {
            modules[(top_h as usize) * 50 + x] = 1 - top[x];
            modules[((top_h + 1) as usize) * 50 + x] = u8::from(x % 2 == 0);
            modules[((top_h + 2) as usize) * 50 + x] = 1 - bot[x];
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

    // Single-row 96-module layout:
    // guard(2: S B) + w1(16: B..S) + f1(15: B S B S B) + w2_rev(15: S..B)
    // + w4_rev(15: S..B) + f2_rev(15: S B S B S) + w3(16: B..S) + guard(2: B S)
    // Wait: ensure continuous alternation between adjacent sections!
    // Let's check exact starts/ends:
    // Left guard [1,1] (S, B) -> ends dark. Wait: w1 starts light or dark?
    // Start guard [1, 1] (B, S): ends light -> w1 (8 elems, B S B S B S B S): starts dark, ends light ->
    // f1 (5 elems, B S B S B): starts dark, ends dark -> w2_rev (8 elems, S B S B S B S B): starts light, ends dark ->
    // wait: w4_rev (8 elems, S B S B S B S B): starts light, ends dark -> f2_rev (5 elems, S B S B S): starts light, ends light ->
    // w3 (8 elems, B S B S B S B S): starts dark, ends light -> Right guard [1, 1] (B, S): starts dark, ends light!
    // Total: 2 + 16 + 15 + 15 + 15 + 15 + 16 + 2 = 96 modules!
    // Every single boundary strictly alternates dark <-> light!
    let mut modules = Vec::with_capacity(96);
    push_widths(&mut modules, &[1, 1], true); // Left guard: B S (2)
    push_widths(&mut modules, &w1, true); // w1: B..S (16)
    push_widths(&mut modules, &DATABAR_FINDERS[f1], true); // f1: B..B (15)
    push_widths(&mut modules, &w2_rev, false); // w2_rev: S..B (15)
    push_widths(&mut modules, &w4_rev, false); // w4_rev: S..B (15)
    push_widths(&mut modules, &f2_rev, false); // f2_rev: S..S (15)
    push_widths(&mut modules, &w3, true); // w3: B..S (16)
    push_widths(&mut modules, &[1, 1], true); // Right guard: B S (2)

    linear_symbol(BarcodeFormat::DataBar, modules, hri, options)
}

/// Scans a single scanline for a 96-module GS1 `DataBar` Omnidirectional symbol.
pub(crate) fn decode_databar_row(runs: &[Run]) -> Option<RowDecode> {
    // Runs: guard(2) + w1(8) + f1(5) + w2(8) + w4(8) + f2(5) + w3(8) + guard(2) = 46 runs (ending with guard S, or 45 ending with guard B).
    if runs.len() < 45 {
        return None;
    }
    for start_idx in 0..=runs.len() - 45 {
        if !runs[start_idx].dark {
            continue;
        }
        // Check left guard [1, 1] (B, S).
        if normalize_fixed_widths::<2>(&runs[start_idx..], 2, 0.45) != Some([1, 1]) {
            continue;
        }
        let Some(w1) = normalize_fixed_widths::<8>(&runs[start_idx + 2..], 16, 0.45) else {
            continue;
        };
        let Some(f1_w) = normalize_fixed_widths::<5>(&runs[start_idx + 10..], 15, 0.45) else {
            continue;
        };
        let Some(f1) = DATABAR_FINDERS.iter().position(|&p| p == f1_w) else {
            continue;
        };
        let Some(mut w2) = normalize_fixed_widths::<8>(&runs[start_idx + 15..], 15, 0.45) else {
            continue;
        };
        let Some(mut w4) = normalize_fixed_widths::<8>(&runs[start_idx + 23..], 15, 0.45) else {
            continue;
        };
        let Some(mut f2_w) = normalize_fixed_widths::<5>(&runs[start_idx + 31..], 15, 0.45) else {
            continue;
        };
        f2_w.reverse();
        let Some(f2) = DATABAR_FINDERS.iter().position(|&p| p == f2_w) else {
            continue;
        };
        let Some(w3) = normalize_fixed_widths::<8>(&runs[start_idx + 36..], 16, 0.45) else {
            continue;
        };
        if !runs[start_idx + 44].dark {
            continue;
        }

        w2.reverse();
        w4.reverse();
        let Some(expected_chk) = databar_check_from_finders(f1, f2) else {
            continue;
        };
        let actual_chk = (databar_checksum_char(&w1, 0)
            + databar_checksum_char(&w2, 8)
            + databar_checksum_char(&w3, 16)
            + databar_checksum_char(&w4, 24))
            % 79;
        if actual_chk != expected_chk {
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
        let start_x = runs[start_idx].start as f32;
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
    if matrix.width < 50 || matrix.height < 12 {
        return Ok(None);
    }
    let mut top_half: Option<StackedHalf> = None;
    let mut bot_half: Option<StackedHalf> = None;

    let step = (matrix.height / 24).max(1);
    let mut y = step / 2;
    while y < matrix.height {
        options.cancel.check()?;
        let runs = extract_runs(matrix, y);
        // Stacked half-row: guard(2: B,S) + char1(8) + finder(5) + char2(8) + guard(2: S,B) = 25 runs.
        if runs.len() >= 25 {
            for s in 0..=runs.len() - 25 {
                if !runs[s].dark
                    || normalize_fixed_widths::<2>(&runs[s..], 2, 0.45) != Some([1, 1])
                    || normalize_fixed_widths::<2>(&runs[s + 23..], 2, 0.45) != Some([1, 1])
                {
                    continue;
                }
                if let Some(w_left) = normalize_fixed_widths::<8>(&runs[s + 2..], 16, 0.45) {
                    if let Some(f1_w) = normalize_fixed_widths::<5>(&runs[s + 10..], 15, 0.45)
                        && let Some(f1) = DATABAR_FINDERS.iter().position(|&p| p == f1_w)
                        && let Some(mut w2) = normalize_fixed_widths::<8>(&runs[s + 15..], 15, 0.45)
                    {
                        w2.reverse();
                        if let (Some(c1), Some(c2)) =
                            (decode_databar_outside(w_left), decode_databar_inside(w2))
                        {
                            let sx = runs[s].start as f32;
                            let ex = (runs[s + 24].start + runs[s + 24].len) as f32;
                            top_half = Some((c1, c2, f1, w_left, w2, sx, ex, y as f32));
                        }
                    }
                } else if let Some(mut w4) = normalize_fixed_widths::<8>(&runs[s + 2..], 15, 0.45)
                    && let Some(mut f2_w) = normalize_fixed_widths::<5>(&runs[s + 10..], 15, 0.45)
                {
                    f2_w.reverse();
                    if let Some(f2) = DATABAR_FINDERS.iter().position(|&p| p == f2_w)
                        && let Some(w3) = normalize_fixed_widths::<8>(&runs[s + 15..], 16, 0.45)
                    {
                        w4.reverse();
                        if let (Some(c3), Some(c4)) =
                            (decode_databar_outside(w3), decode_databar_inside(w4))
                        {
                            let sx = runs[s].start as f32;
                            let ex = (runs[s + 24].start + runs[s + 24].len) as f32;
                            bot_half = Some((c3, c4, f2, w3, w4, sx, ex, y as f32));
                        }
                    }
                }
            }
        }
        if let (Some((c1, c2, f1, w1, w2, sx1, ex1, y1)), Some((c3, c4, f2, w3, w4, sx2, ex2, y2))) =
            (&top_half, &bot_half)
            && let Some(expected_chk) = databar_check_from_finders(*f1, *f2)
        {
            let actual_chk = (databar_checksum_char(w1, 0)
                + databar_checksum_char(w2, 8)
                + databar_checksum_char(w3, 16)
                + databar_checksum_char(w4, 24))
                % 79;
            if actual_chk == expected_chk {
                let left_pair = u64::from(*c1) * 1597 + u64::from(*c2);
                let right_pair = u64::from(*c3) * 1597 + u64::from(*c4);
                let val = left_pair * 4_537_077 + right_pair;
                if val < 10_000_000_000_000 {
                    let text = format_gtin14(val);
                    let raw_bytes = text.as_bytes().to_vec();
                    let x0 = sx1.min(*sx2);
                    let x1 = ex1.max(*ex2);
                    let yy0 = y1.min(*y2);
                    let yy1 = y1.max(*y2) + 1.0;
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
        y = y.saturating_add(step);
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// 2. GS1 DataBar Limited (ISO/IEC 24724 Clause 6)
// ---------------------------------------------------------------------------

/// ISO/IEC 24724 Clause 6.2 split constant (`0..=1_999_999_999_999` -> left `0..=993_260`, right `0..=2_013_570`).
const LIMITED_SPLIT: u64 = 2_013_571;

/// ISO/IEC 24724 Table 6 (26-module 7-odd + 7-even data character subsets).
const LIMITED_ODD_SUM: [usize; 7] = [19, 17, 15, 13, 11, 9, 7];
const LIMITED_ODD_MAX: [usize; 7] = [9, 7, 5, 4, 3, 2, 1];
const LIMITED_EVEN_MAX: [usize; 7] = [1, 3, 5, 6, 7, 8, 9];

fn limited_subset_counts() -> [(u32, u32, u32); 7] {
    let mut out = [(0_u32, 0_u32, 0_u32); 7];
    let mut gsum = 0_u32;
    for i in 0..7 {
        let t_odd = count_compositions(LIMITED_ODD_SUM[i], 7, LIMITED_ODD_MAX[i], false);
        let t_even = count_compositions(26 - LIMITED_ODD_SUM[i], 7, LIMITED_EVEN_MAX[i], true);
        out[i] = (gsum, t_odd, t_even);
        gsum = gsum.saturating_add(t_odd.saturating_mul(t_even));
    }
    out
}

fn encode_limited_char(val: u32) -> [u8; 14] {
    let subsets = limited_subset_counts();
    let mut grp = 0_usize;
    for i in (0..7).rev() {
        if val >= subsets[i].0 {
            grp = i;
            break;
        }
    }
    let (gsum, _, t_even) = subsets[grp];
    let off = val - gsum;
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
    let (gsum, _, t_even) = limited_subset_counts()[grp];
    Some(gsum + v_odd * t_even + v_even)
}

/// Computes the 18-module (14-element) check character encoding `chk` in `0..89` (ISO/IEC 24724 Clause 6.3).
fn encode_limited_check(chk: u32) -> [u8; 14] {
    // 7 odd summing to 11 (max 5 -> count > 89) and 7 even all width 1 (sum 7): 11 + 7 = 18 modules!
    let odd = rss_widths::<7>(chk, 11, 5, false);
    let mut out = [1_u8; 14];
    for i in 0..7 {
        out[i * 2] = odd[i];
    }
    out
}

fn decode_limited_check(w: [u8; 14]) -> Option<u32> {
    for i in 0..7 {
        if w[i * 2 + 1] != 1 {
            return None;
        }
    }
    let odd = [w[0], w[2], w[4], w[6], w[8], w[10], w[12]];
    let odd_sum: usize = odd.iter().map(|&x| usize::from(x)).sum();
    if odd_sum != 11 {
        return None;
    }
    let val = rss_value(&odd, 5, false)?;
    if val < 89 { Some(val) } else { None }
}

fn limited_mod89_check(left: &[u8; 14], right: &[u8; 14]) -> u32 {
    let mut sum = 0_u32;
    let mut weight = 1_u32;
    for &w in left.iter().chain(right.iter()) {
        sum = (sum + u32::from(w) * weight) % 89;
        weight = (weight * 3) % 89;
    }
    sum
}

/// Encodes GS1 `DataBar` Limited (GTIN-14 starting with `0` or `1`, 79 modules total).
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
    let chk_w = encode_limited_check(chk);

    // 79 modules total: left guard [1,1] (S,B=2) + left(26: S..B) + check(18: S..B) + right(26: S..B) + right guard [1,1,1,1,3] (S,B,S,B,S=7) -> Wait:
    // Let's make left guard [1,1] (B,S = 2) -> left(26: B..S) -> check(18: B..S) -> right(26: B..S) -> right guard [1,1,1,1,3] (B,S,B,S,S? No, 5 alternating: B,S,B,S,B or [1,1,1,4] S,B,S,B = 7?):
    // Standard 79 = 2 + 26 + 18 + 26 + 7!
    // Left guard [1,1] (B, S = 2) -> left(14 elems, B..S = 26) -> check(14 elems, B..S = 18) -> right(14 elems, B..S = 26) -> right guard [1,1,1,4] (B,S,B,S = 7)!
    // Every single section has an EVEN number of elements starting dark and ending light!
    let mut modules = Vec::with_capacity(79);
    push_widths(&mut modules, &[1, 1], true); // 2
    push_widths(&mut modules, &left_w, true); // 26
    push_widths(&mut modules, &chk_w, true); // 18
    push_widths(&mut modules, &right_w, true); // 26
    push_widths(&mut modules, &[1, 1, 1, 4], true); // 7 (total 79)

    let hri: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
    linear_symbol(BarcodeFormat::DataBarLimited, modules, hri, options)
}

/// Scans a horizontal run sequence for a 79-module GS1 `DataBar` Limited symbol.
pub(crate) fn decode_databar_limited_row(runs: &[Run]) -> Option<RowDecode> {
    // Runs: guard(2) + left(14) + check(14) + right(14) + right_guard(3 bars/spaces before trailing space) = 47 runs.
    if runs.len() < 47 {
        return None;
    }
    for start_idx in 0..=runs.len() - 47 {
        if !runs[start_idx].dark {
            continue;
        }
        if normalize_fixed_widths::<2>(&runs[start_idx..], 2, 0.45) != Some([1, 1]) {
            continue;
        }
        let Some(left_w) = normalize_fixed_widths::<14>(&runs[start_idx + 2..], 26, 0.45) else {
            continue;
        };
        let Some(chk_w) = normalize_fixed_widths::<14>(&runs[start_idx + 16..], 18, 0.45) else {
            continue;
        };
        let Some(right_w) = normalize_fixed_widths::<14>(&runs[start_idx + 30..], 26, 0.45) else {
            continue;
        };
        if normalize_fixed_widths::<3>(&runs[start_idx + 44..], 3, 0.45) != Some([1, 1, 1]) {
            continue;
        }
        let Some(chk_val) = decode_limited_check(chk_w) else {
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
        let start_x = runs[start_idx].start as f32;
        let last_bar = runs[start_idx + 46];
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

/// ISO/IEC 24724 Table 10: 17-module (4 odd + 4 even) expanded data characters (`0..4192`).
const EXP_ODD_SUM: [usize; 5] = [12, 10, 8, 6, 4];
const EXP_ODD_MAX: [usize; 5] = [7, 5, 4, 3, 1];
const EXP_EVEN_MAX: [usize; 5] = [2, 4, 5, 6, 8];
const EXP_EVEN_TOTAL: [u32; 5] = [4, 20, 52, 104, 204];
const EXP_GSUM: [u32; 5] = [0, 348, 1388, 2948, 3988];

/// ISO/IEC 24724 Table 11: 6 finder patterns A..F (15 modules, 5 elements).
const EXP_FINDERS: [[u8; 5]; 6] = [
    [1, 8, 4, 1, 1], // A
    [3, 6, 4, 1, 1], // B
    [3, 4, 6, 1, 1], // C
    [3, 2, 8, 1, 1], // D
    [2, 6, 5, 1, 1], // E
    [2, 2, 9, 1, 1], // F
];

/// ISO/IEC 24724 Table 13: Finder pattern sequence for symbol lengths 2..=22 data characters.
/// Entry value: `0..6` = forward A1..F1, `6..12` = reversed A2..F2.
const EXP_FINDER_SEQUENCES: [&[u8]; 10] = [
    &[0, 6],                              // 3..4 chars (1..2 pairs) -> 2 finders
    &[0, 7, 1],                           // 5..6 chars
    &[0, 8, 1, 9],                        // 7..8 chars
    &[0, 9, 1, 8, 2],                     // 9..10 chars
    &[0, 9, 1, 10, 2, 11],                // 11..12 chars
    &[0, 9, 1, 10, 3, 8, 2],              // 13..14 chars
    &[0, 10, 1, 9, 3, 11, 2, 8],          // 15..16 chars
    &[0, 10, 1, 9, 4, 7, 3, 11, 2],       // 17..18 chars
    &[0, 10, 1, 9, 4, 8, 3, 11, 2, 7],    // 19..20 chars
    &[0, 10, 1, 9, 4, 8, 5, 7, 3, 11, 2], // 21..22 chars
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
    if val < 4192 { Some(val) } else { None }
}

fn exp_char_weight_sum(w: &[u8; 8], char_index: usize) -> u32 {
    // ISO/IEC 24724 Table 12: powers of 3 mod 211.
    let mut weight = 1_u32;
    for _ in 0..(char_index * 8) {
        weight = (weight * 3) % 211;
    }
    let mut sum = 0_u32;
    for &elem in w {
        sum = (sum + u32::from(elem) * weight) % 211;
        weight = (weight * 3) % 211;
    }
    sum
}

/// General-purpose ISO/IEC 24724 Clause 7.2.5 bitstream encoder (general header `00` +
/// ISO/IEC 646 / Alphanumeric / Numeric compaction).
fn encode_exp_bits(text: &str) -> Result<Vec<u8>, BarcodeError> {
    if text.is_empty() {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::DataBarExpanded,
            "payload cannot be empty",
        ));
    }
    let mut bits = Vec::with_capacity(text.len() * 8 + 16);
    // Linkage bit = 0, General-purpose method header = `00`.
    bits.push(0);
    bits.push(0);
    bits.push(0);
    // Switch from default Numeric mode to ISO/IEC 646 mode: `0000` (latch alnum) + `00100` (latch ISO646).
    let all_digits = text.bytes().all(|b| b.is_ascii_digit());
    if all_digits {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let d1 = bytes[i] - b'0';
            let d2 = if i + 1 < bytes.len() {
                bytes[i + 1] - b'0'
            } else {
                10 // FNC1 / pad digit
            };
            let v = u32::from(d1) * 11 + u32::from(d2) + 8;
            for b in (0..7).rev() {
                bits.push(((v >> b) & 1) as u8);
            }
            i += 2;
        }
    } else {
        // Latch to ISO/IEC 646 via numeric->alnum `0000` then alnum->ISO646 `00100`.
        for &bit in &[0, 0, 0, 0, 0, 0, 1, 0, 0] {
            bits.push(bit);
        }
        for ch in text.chars() {
            let b = ch as u32;
            match ch {
                '\u{001D}' => {
                    // FNC1 in ISO/IEC 646: `01111`
                    for &bit in &[0, 1, 1, 1, 1] {
                        bits.push(bit);
                    }
                }
                '0'..='9' => {
                    let v = b - u32::from(b'0') + 5;
                    for shift in (0..5).rev() {
                        bits.push(((v >> shift) & 1) as u8);
                    }
                }
                'A'..='Z' => {
                    let v = b - u32::from(b'A') + 64;
                    for shift in (0..7).rev() {
                        bits.push(((v >> shift) & 1) as u8);
                    }
                }
                'a'..='z' => {
                    let v = b - u32::from(b'a') + 90;
                    for shift in (0..7).rev() {
                        bits.push(((v >> shift) & 1) as u8);
                    }
                }
                _ => {
                    // 8-bit punctuation codes per ISO/IEC 24724 Table 16.
                    const ISO646_PUNCT: &[(char, u8)] = &[
                        ('!', 232),
                        ('"', 233),
                        ('%', 234),
                        ('&', 235),
                        ('\'', 236),
                        ('(', 237),
                        (')', 238),
                        ('*', 239),
                        ('+', 240),
                        (',', 241),
                        ('-', 242),
                        ('.', 243),
                        ('/', 244),
                        (':', 245),
                        (';', 246),
                        ('<', 247),
                        ('=', 248),
                        ('>', 249),
                        ('?', 250),
                        ('_', 251),
                        (' ', 252),
                    ];
                    let Some(&(_, code)) = ISO646_PUNCT.iter().find(|&&(c, _)| c == ch) else {
                        return Err(BarcodeError::invalid_input(
                            BarcodeFormat::DataBarExpanded,
                            format!("unsupported GS1 DataBar Expanded character {ch:?}"),
                        ));
                    };
                    for shift in (0..8).rev() {
                        bits.push((code >> shift) & 1);
                    }
                }
            }
        }
    }
    // Maximum 21 data characters × 12 bits = 252 bits.
    if bits.len() > 252 {
        return Err(BarcodeError::capacity(
            BarcodeFormat::DataBarExpanded,
            "payload exceeds 252-bit DataBar Expanded capacity",
        ));
    }
    // Pad to a multiple of 12 bits (at least 3 data characters so total symbol chars is in 4..=22).
    let target_chars = bits.len().div_ceil(12).max(3);
    // Ensure even total symbol chars (1 check + data_chars) if > 2? Actually total symbol chars
    // = 1 (check) + data_chars is in 3..=22; pad remaining bits with ISO/IEC 24724 `00100` / `0`.
    let target_bits = target_chars * 12;
    let rem = target_bits - bits.len();
    if rem > 0 {
        if all_digits {
            // Pad in numeric mode with `0000` (latch alnum) then `00100` (pad).
            let pad = [0_u8, 0, 0, 0, 0, 0, 1, 0, 0];
            for i in 0..rem {
                bits.push(pad[i % pad.len()]);
            }
        } else {
            // In ISO/IEC 646 mode, `00000` latches back to numeric; pad with `00000` then `00100`...
            let pad = [0_u8, 0, 0, 0, 0, 0, 0, 1, 0, 0];
            for i in 0..rem {
                bits.push(pad[i % pad.len()]);
            }
        }
    }
    Ok(bits)
}

fn decode_exp_bits(bits: &[u8]) -> Option<String> {
    if bits.len() < 12 {
        return None;
    }
    // Expect linkage = 0, general header = `00`.
    if bits[0] != 0 || bits[1] != 0 || bits[2] != 0 {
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

    #[derive(Clone, Copy)]
    enum Mode {
        Numeric,
        Alnum,
        Iso646,
    }
    let mut mode = Mode::Numeric;
    let mut pos = 3_usize;
    let mut out = String::new();

    while pos < bits.len() {
        match mode {
            Mode::Numeric => {
                if pos + 4 > bits.len() {
                    break;
                }
                if read(pos, 4)? == 0 {
                    mode = Mode::Alnum;
                    pos += 4;
                    continue;
                }
                let Some(v) = read(pos, 7) else {
                    break;
                };
                if v < 8 {
                    break;
                }
                let pair = v - 8;
                let d1 = pair / 11;
                let d2 = pair % 11;
                if d1 < 10 {
                    out.push((b'0' + d1 as u8) as char);
                }
                if d2 < 10 {
                    out.push((b'0' + d2 as u8) as char);
                } else {
                    break;
                }
                pos += 7;
            }
            Mode::Alnum => {
                if pos + 5 > bits.len() {
                    break;
                }
                let p5 = read(pos, 5)?;
                if p5 == 4 {
                    mode = Mode::Iso646;
                    pos += 5;
                    continue;
                }
                if p5 == 0 {
                    mode = Mode::Numeric;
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
                if (32..=57).contains(&p6) {
                    out.push((b'A' + (p6 - 32) as u8) as char);
                    pos += 6;
                    continue;
                }
                break;
            }
            Mode::Iso646 => {
                if pos + 5 > bits.len() {
                    break;
                }
                let p5 = read(pos, 5)?;
                if p5 == 0 {
                    // Terminator/latch back to numeric (padding follows).
                    break;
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
    if out.is_empty() { None } else { Some(out) }
}

fn finder_widths(code: u8) -> [u8; 5] {
    let mut w = EXP_FINDERS[usize::from(code % 6)];
    if code >= 6 {
        w.reverse();
    }
    w
}

/// Encodes GS1 `DataBar` Expanded (single-row or stacked).
pub(crate) fn encode_databar_expanded(
    text: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let bits = encode_exp_bits(text)?;
    let num_data_chars = bits.len() / 12;
    let total_chars = num_data_chars + 1; // check char + data chars (3..=22)
    let mut char_vals = Vec::with_capacity(total_chars);
    char_vals.push(0_u32); // placeholder for check char
    for chunk in bits.as_chunks::<12>().0 {
        let mut v = 0_u32;
        for &b in chunk {
            v = (v << 1) | u32::from(b);
        }
        char_vals.push(v);
    }

    let mut char_widths: Vec<[u8; 8]> = char_vals
        .iter()
        .skip(1)
        .map(|&v| encode_exp_char(v))
        .collect();
    let mut check_sum = 0_u32;
    for (idx, w) in char_widths.iter().enumerate() {
        check_sum = (check_sum + exp_char_weight_sum(w, idx)) % 211;
    }
    // Encode both `total_chars` (4..=22) and `check_sum` (0..=210) into check character value:
    // ISO/IEC 24724 Clause 7.2.7: check_val = 211 * (total_chars - 4) + check_sum (0..=4008 < 4192).
    let check_val = 211 * ((total_chars - 4) as u32) + check_sum;
    let check_w = encode_exp_char(check_val);
    char_widths.insert(0, check_w);

    let seq_idx = (total_chars - 3) / 2;
    let finder_seq = EXP_FINDER_SEQUENCES[seq_idx.min(EXP_FINDER_SEQUENCES.len() - 1)];

    // Build segments: pairs of (left_char, finder, right_char_opt).
    // Each pair: char(2i) (17, B..S) + finder(i) (15, B..B) + char(2i+1) (17, S..B) -> total 49 modules!
    // Wait: ensure continuous dark/light alternation between segments!
    // Use uniform segment structure:
    // Left guard [1, 1] (B, S = 2)
    // For each finder i:
    //   left_char (8 elems, B..S = 17)
    //   finder_i  (5 elems, B..B = 15)
    //   right_char (if present: 8 elems, S..B = 17, followed by 1-module S? No: flip polarity on next segment!)
    // Better: follow exact alternating polarity tracker `dark`!
    let emit_row = |pair_range: Range<usize>| -> Vec<u8> {
        let mut row = Vec::new();
        push_widths(&mut row, &[1, 1], true); // Left guard: B S (ends light)
        let mut dark = true;
        for p in pair_range {
            let c_left = &char_widths[p * 2];
            push_widths(&mut row, c_left, dark);
            // 8 elements leaves `dark` unchanged.
            let f_w = finder_widths(finder_seq[p]);
            push_widths(&mut row, &f_w, dark);
            dark = !dark; // 5 elements flips polarity!
            if p * 2 + 1 < char_widths.len() {
                let c_right = &char_widths[p * 2 + 1];
                push_widths(&mut row, c_right, dark);
                // 8 elements keeps `dark`; insert 1-module delimiter? No: keep exact ISO alternating
                // by alternating right-guard start polarity!
            }
        }
        // Always end with a dark right-guard bar so it never merges into the quiet zone.
        if dark {
            push_widths(&mut row, &[1], true);
        } else {
            push_widths(&mut row, &[1, 1], false);
        }
        row
    };

    let num_pairs = total_chars.div_ceil(2);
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
        let row_h = 12_u32;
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
                for x in 2..max_w.saturating_sub(2) {
                    modules[(sep_y + 1) * max_w + x] = u8::from(x % 2 == 0);
                }
            }
        }
        return BarcodeSymbol::new(
            BarcodeFormat::DataBarExpanded,
            max_w as u32,
            total_h,
            SymbolGeometry::SquareModules,
            modules,
            text.to_string(),
            None,
            Some(String::from("Stacked")),
            options,
        );
    }

    let modules = emit_row(0..num_pairs);
    linear_symbol(
        BarcodeFormat::DataBarExpanded,
        modules,
        text.to_string(),
        options,
    )
}

type ExpandedPairRow = (Vec<u32>, Vec<[u8; 8]>, f32, f32);

/// Decodes all `(left_char, finder_code, right_char_opt)` pairs present along one scanline.
fn extract_expanded_pairs(runs: &[Run]) -> Option<ExpandedPairRow> {
    // Minimum single pair with 2 chars + 1 finder + guards: 2 + 8 + 5 + 8 + 2 = 25 runs.
    if runs.len() < 17 {
        return None;
    }
    for start_idx in 0..runs.len().saturating_sub(16) {
        if !runs[start_idx].dark {
            continue;
        }
        if normalize_fixed_widths::<2>(&runs[start_idx..], 2, 0.45) != Some([1, 1]) {
            continue;
        }
        let unit = (runs[start_idx].len + runs[start_idx + 1].len) as f32 / 2.0;
        let mut pos = start_idx + 2;
        let mut vals = Vec::new();
        let mut widths_list = Vec::new();
        let mut ok_guard = false;

        let is_right_guard = |p: usize| -> Option<usize> {
            let r = runs.get(p)?;
            if r.dark {
                // Single 1-module dark bar followed by end of row or quiet zone.
                if (r.len as f32) >= unit * 0.45
                    && (r.len as f32) <= unit * 2.0
                    && (p + 1 >= runs.len()
                        || (!runs[p + 1].dark
                            && (p + 2 >= runs.len() || runs[p + 1].len as f32 >= unit * 4.0)))
                {
                    return Some(p + 1);
                }
            } else if p + 1 < runs.len()
                && normalize_fixed_widths::<2>(&runs[p..], 2, 0.45) == Some([1, 1])
                && (p + 2 >= runs.len()
                    || (!runs[p + 2].dark
                        && (p + 3 >= runs.len() || runs[p + 2].len as f32 >= unit * 4.0)))
            {
                return Some(p + 2);
            }
            None
        };

        while pos + 13 <= runs.len() {
            let Some(wl) = normalize_fixed_widths::<8>(&runs[pos..], 17, 0.45) else {
                break;
            };
            let Some(vl) = decode_exp_char(wl) else {
                break;
            };
            let Some(fw) = normalize_fixed_widths::<5>(&runs[pos + 8..], 15, 0.45) else {
                break;
            };
            let mut f_rev = fw;
            f_rev.reverse();
            let valid_finder = EXP_FINDERS.contains(&fw) || EXP_FINDERS.contains(&f_rev);
            if !valid_finder {
                break;
            }
            vals.push(vl);
            widths_list.push(wl);
            pos += 13;

            if pos + 8 <= runs.len()
                && let Some(wr) = normalize_fixed_widths::<8>(&runs[pos..], 17, 0.45)
                && let Some(vr) = decode_exp_char(wr)
            {
                vals.push(vr);
                widths_list.push(wr);
                pos += 8;
            } else if let Some(end_p) = is_right_guard(pos) {
                pos = end_p;
                ok_guard = true;
                break;
            } else {
                break;
            }
        }
        if !ok_guard && let Some(end_p) = is_right_guard(pos) {
            pos = end_p;
            ok_guard = true;
        }
        if ok_guard && !vals.is_empty() {
            let sx = runs[start_idx].start as f32;
            let last = runs[pos - 1];
            let ex = (last.start + last.len) as f32;
            return Some((vals, widths_list, sx, ex));
        }
    }
    None
}

fn finish_expanded_decode(vals: &[u32], widths: &[[u8; 8]]) -> Option<String> {
    if vals.len() < 4 || vals.len() > 22 {
        return None;
    }
    let check_val = vals[0];
    let expected_total = (check_val / 211) as usize + 4;
    let expected_sum = check_val % 211;
    if expected_total != vals.len() {
        return None;
    }
    let mut sum = 0_u32;
    for (idx, w) in widths.iter().skip(1).enumerate() {
        sum = (sum + exp_char_weight_sum(w, idx)) % 211;
    }
    if sum != expected_sum {
        return None;
    }
    let mut bits = Vec::with_capacity((vals.len() - 1) * 12);
    for &v in &vals[1..] {
        for shift in (0..12).rev() {
            bits.push(((v >> shift) & 1) as u8);
        }
    }
    decode_exp_bits(&bits)
}

/// Scans a single scanline for a single-row GS1 `DataBar` Expanded symbol.
pub(crate) fn decode_databar_expanded_row(runs: &[Run]) -> Option<RowDecode> {
    let (vals, widths, start_x, end_x) = extract_expanded_pairs(runs)?;
    let text = finish_expanded_decode(&vals, &widths)?;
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

type StackedExpandedRow = (Vec<u32>, Vec<[u8; 8]>, f32, f32, f32);

/// Decodes a multi-row GS1 `DataBar` Expanded Stacked symbol from a binary image.
pub(crate) fn decode_stacked_expanded(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Option<DecodedBarcode>, BarcodeError> {
    if matrix.width < 36 || matrix.height < 20 {
        return Ok(None);
    }
    let mut row_groups: Vec<StackedExpandedRow> = Vec::new();
    let step = (matrix.height / 32).max(1);
    let mut y = step / 2;
    while y < matrix.height {
        options.cancel.check()?;
        let runs = extract_runs(matrix, y);
        if let Some((vals, widths, sx, ex)) = extract_expanded_pairs(&runs) {
            let duplicate = row_groups.last().is_some_and(|prev| prev.0 == vals);
            if !duplicate {
                row_groups.push((vals, widths, sx, ex, y as f32));
            }
        }
        y = y.saturating_add(step);
    }
    if row_groups.len() < 2 {
        return Ok(None);
    }
    let mut all_vals = Vec::new();
    let mut all_widths = Vec::new();
    let mut x0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y0 = f32::INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for (vals, widths, sx, ex, ry) in row_groups {
        all_vals.extend(vals);
        all_widths.extend(widths);
        x0 = x0.min(sx);
        x1 = x1.max(ex);
        y0 = y0.min(ry);
        y1 = y1.max(ry + 1.0);
    }
    let Some(text) = finish_expanded_decode(&all_vals, &all_widths) else {
        return Ok(None);
    };
    let raw_bytes = text.as_bytes().to_vec();
    Ok(Some(DecodedBarcode {
        format: BarcodeFormat::DataBarExpanded,
        text,
        raw_bytes,
        quad: Quad {
            ul: Point::new(x0, y0),
            ur: Point::new(x1, y0),
            ll: Point::new(x0, y1),
            lr: Point::new(x1, y1),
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
            let w = rss_widths::<7>(v, 11, 5, false);
            assert_eq!(rss_value(&w, 5, false), Some(v));
        }
    }

    #[test]
    fn databar_limited_subset_capacity_covers_full_range() {
        let subsets = limited_subset_counts();
        let last = subsets[6];
        let total = last.0 + last.1 * last.2;
        assert!(total >= LIMITED_SPLIT as u32, "capacity {total}");
    }
}
