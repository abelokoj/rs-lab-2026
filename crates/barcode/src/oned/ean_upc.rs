//! EAN-13 (with 2- and 5-digit add-ons), EAN-8, UPC-A, and UPC-E (ISO/IEC 15420 / GS1).

use crate::oned::itf::mod10_check_digit;
use crate::oned::{
    RowDecode, Run, has_quiet_zone_after, has_quiet_zone_before, linear_symbol,
    normalize_fixed_widths, push_widths,
};
use crate::{BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, EncodeOptions};

/// ISO/IEC 15420 L-code (odd parity) patterns: 4 elements summing to 7 modules (S B S B).
const L_PATTERNS: [[u8; 4]; 10] = [
    [3, 2, 1, 1], // 0
    [2, 2, 2, 1], // 1
    [2, 1, 2, 2], // 2
    [1, 4, 1, 1], // 3
    [1, 1, 3, 2], // 4
    [1, 2, 3, 1], // 5
    [1, 1, 1, 4], // 6
    [1, 3, 1, 2], // 7
    [1, 2, 1, 3], // 8
    [3, 1, 1, 2], // 9
];

/// G-code (even parity) patterns: exact reverse of L-code (S B S B).
const G_PATTERNS: [[u8; 4]; 10] = [
    [1, 1, 2, 3], // 0
    [1, 2, 2, 2], // 1
    [2, 2, 1, 2], // 2
    [1, 1, 4, 1], // 3
    [2, 3, 1, 1], // 4
    [1, 3, 2, 1], // 5
    [4, 1, 1, 1], // 6
    [2, 1, 3, 1], // 7
    [3, 1, 2, 1], // 8
    [2, 1, 1, 3], // 9
];

/// EAN-13 first-digit parity bitmasks for the 6 left digits (bit 5..0: 0 = L, 1 = G).
const EAN13_FIRST_DIGIT_PARITY: [u8; 10] = [
    0b00_0000, // 0: LLLLLL
    0b00_1011, // 1: LLGLGG
    0b00_1101, // 2: LLGGLG
    0b00_1110, // 3: LLGGGL
    0b01_0011, // 4: LGLLGG
    0b01_1001, // 5: LGGLLG
    0b01_1100, // 6: LGGGLL
    0b01_0101, // 7: LGLGLG
    0b01_0110, // 8: LGLGGL
    0b01_1010, // 9: LGGLGL
];

/// UPC-E parity bitmasks indexed by `[number_system][check_digit]` (0 = L/odd, 1 = G/even).
/// Number system 0 uses even/odd patterns where bit = 1 means G (even); system 1 is bitwise inverted.
const UPCE_PARITY_SYS0: [u8; 10] = [
    0b11_1000, // 0: EEEOOO
    0b11_0100, // 1: EEOEOO
    0b11_0010, // 2: EEOOEO
    0b11_0001, // 3: EEOOOE
    0b10_1100, // 4: EOEEOO
    0b10_0110, // 5: EOOEEO
    0b10_0011, // 6: EOOOEE
    0b10_1010, // 7: EOEOEO
    0b10_1001, // 8: EOEOOE
    0b10_0101, // 9: EOOEOE
];

/// EAN-5 add-on checksum parity masks (bit 4..0: 0 = L, 1 = G).
const ADDON5_PARITY: [u8; 10] = [
    0b11000, // 0: GGLLL
    0b10100, // 1: GLGLL
    0b10010, // 2: GLLGL
    0b10001, // 3: GLLLG
    0b01100, // 4: LGGLL
    0b00110, // 5: LLGGL
    0b00011, // 6: LLLGG
    0b01010, // 7: LGLGL
    0b01001, // 8: LGLLG
    0b00101, // 9: LLGLG
];

fn parse_digits(format: BarcodeFormat, text: &str) -> Result<Vec<u8>, BarcodeError> {
    let mut digits = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let Some(d) = ch.to_digit(10) else {
            return Err(BarcodeError::invalid_input(
                format,
                format!("non-digit character {ch:?}"),
            ));
        };
        digits.push(d as u8);
    }
    Ok(digits)
}

/// Splits optional `+NN` or `+NNNNN` add-on suffix from `text` or reads `options.addon`.
fn split_addon(
    format: BarcodeFormat,
    text: &str,
    options: &EncodeOptions,
) -> Result<(String, Option<Vec<u8>>), BarcodeError> {
    let (main_str, explicit_addon) = if let Some((left, right)) = text.split_once('+') {
        (left.to_string(), Some(right.to_string()))
    } else {
        (text.to_string(), options.addon.clone())
    };
    let addon = match explicit_addon {
        None => None,
        Some(a) => {
            let d = parse_digits(format, &a)?;
            if d.len() != 2 && d.len() != 5 {
                return Err(BarcodeError::invalid_input(
                    format,
                    "add-on supplement must be 2 or 5 digits",
                ));
            }
            Some(d)
        }
    };
    Ok((main_str, addon))
}

fn append_addon(modules: &mut Vec<u8>, addon: &[u8]) {
    // 7-module gap between main symbol and add-on.
    for _ in 0..7 {
        modules.push(0);
    }
    // Add-on start guard: 1 bar, 1 space, 2 bar (4 modules).
    push_widths(modules, &[1, 1, 2], true);
    let parity = if addon.len() == 2 {
        let val = (addon[0] * 10 + addon[1]) % 4;
        // 0: LL (00), 1: LG (01), 2: GL (10), 3: GG (11)
        val
    } else {
        let check = (3 * (u32::from(addon[0]) + u32::from(addon[2]) + u32::from(addon[4]))
            + 9 * (u32::from(addon[1]) + u32::from(addon[3])))
            % 10;
        ADDON5_PARITY[check as usize]
    };
    let n = addon.len();
    for (i, &d) in addon.iter().enumerate() {
        if i > 0 {
            // Delineator: 1 space, 1 bar.
            push_widths(modules, &[1, 1], false);
        }
        let use_g = ((parity >> (n - 1 - i)) & 1) != 0;
        let pat = if use_g {
            &G_PATTERNS[usize::from(d)]
        } else {
            &L_PATTERNS[usize::from(d)]
        };
        push_widths(modules, pat, false);
    }
}

/// Encodes EAN-8 (7 digits -> auto-appends check digit, or 8 digits -> verifies check digit).
pub(crate) fn encode_ean8(
    text: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let mut digits = parse_digits(BarcodeFormat::Ean8, text)?;
    if digits.len() == 7 {
        digits.push(mod10_check_digit(&digits));
    } else if digits.len() == 8 {
        if mod10_check_digit(&digits[..7]) != digits[7] {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::Ean8,
                "invalid EAN-8 check digit",
            ));
        }
    } else {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::Ean8,
            "EAN-8 requires 7 or 8 digits",
        ));
    }

    let mut modules = Vec::with_capacity(67);
    push_widths(&mut modules, &[1, 1, 1], true);
    for &d in &digits[..4] {
        push_widths(&mut modules, &L_PATTERNS[usize::from(d)], false);
    }
    push_widths(&mut modules, &[1, 1, 1, 1, 1], false);
    for &d in &digits[4..8] {
        push_widths(&mut modules, &L_PATTERNS[usize::from(d)], true);
    }
    push_widths(&mut modules, &[1, 1, 1], true);

    let hri: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
    linear_symbol(BarcodeFormat::Ean8, modules, hri, options)
}

/// Encodes EAN-13 (12 or 13 digits, plus optional 2- or 5-digit add-on).
pub(crate) fn encode_ean13(
    text: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let (main, addon) = split_addon(BarcodeFormat::Ean13, text, options)?;
    let mut digits = parse_digits(BarcodeFormat::Ean13, &main)?;
    if digits.len() == 12 {
        digits.push(mod10_check_digit(&digits));
    } else if digits.len() == 13 {
        if mod10_check_digit(&digits[..12]) != digits[12] {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::Ean13,
                "invalid EAN-13 check digit",
            ));
        }
    } else {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::Ean13,
            "EAN-13 requires 12 or 13 digits",
        ));
    }

    let parity = EAN13_FIRST_DIGIT_PARITY[usize::from(digits[0])];
    let mut modules = Vec::with_capacity(95 + 56);
    push_widths(&mut modules, &[1, 1, 1], true);
    for (i, &d) in digits[1..7].iter().enumerate() {
        let use_g = ((parity >> (5 - i)) & 1) != 0;
        let pat = if use_g {
            &G_PATTERNS[usize::from(d)]
        } else {
            &L_PATTERNS[usize::from(d)]
        };
        push_widths(&mut modules, pat, false);
    }
    push_widths(&mut modules, &[1, 1, 1, 1, 1], false);
    for &d in &digits[7..13] {
        push_widths(&mut modules, &L_PATTERNS[usize::from(d)], true);
    }
    push_widths(&mut modules, &[1, 1, 1], true);

    let mut hri: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
    if let Some(addon_digits) = addon {
        append_addon(&mut modules, &addon_digits);
        hri.push('+');
        for &d in &addon_digits {
            hri.push((b'0' + d) as char);
        }
    }
    linear_symbol(BarcodeFormat::Ean13, modules, hri, options)
}

/// Encodes UPC-A (11 or 12 digits, plus optional 2- or 5-digit add-on).
pub(crate) fn encode_upca(
    text: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let (main, addon) = split_addon(BarcodeFormat::UpcA, text, options)?;
    let mut digits = parse_digits(BarcodeFormat::UpcA, &main)?;
    if digits.len() == 11 {
        digits.push(mod10_check_digit(&digits));
    } else if digits.len() == 12 {
        if mod10_check_digit(&digits[..11]) != digits[11] {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::UpcA,
                "invalid UPC-A check digit",
            ));
        }
    } else {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::UpcA,
            "UPC-A requires 11 or 12 digits",
        ));
    }

    let mut modules = Vec::with_capacity(95 + 56);
    push_widths(&mut modules, &[1, 1, 1], true);
    for &d in &digits[..6] {
        push_widths(&mut modules, &L_PATTERNS[usize::from(d)], false);
    }
    push_widths(&mut modules, &[1, 1, 1, 1, 1], false);
    for &d in &digits[6..12] {
        push_widths(&mut modules, &L_PATTERNS[usize::from(d)], true);
    }
    push_widths(&mut modules, &[1, 1, 1], true);

    let mut hri: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
    if let Some(addon_digits) = addon {
        append_addon(&mut modules, &addon_digits);
        hri.push('+');
        for &d in &addon_digits {
            hri.push((b'0' + d) as char);
        }
    }
    linear_symbol(BarcodeFormat::UpcA, modules, hri, options)
}

/// Expands an 8-digit UPC-E `(ns, d1..d6, check)` into its 12-digit UPC-A equivalent.
pub(crate) fn expand_upce_to_upca(ns: u8, middle: &[u8; 6], check: u8) -> [u8; 12] {
    let [d0, d1, d2, d3, d4, d5] = *middle;
    match d5 {
        0..=2 => [ns, d0, d1, d5, 0, 0, 0, 0, d2, d3, d4, check],
        3 => [ns, d0, d1, d2, 0, 0, 0, 0, 0, d3, d4, check],
        4 => [ns, d0, d1, d2, d3, 0, 0, 0, 0, 0, d4, check],
        _ => [ns, d0, d1, d2, d3, d4, 0, 0, 0, 0, d5, check],
    }
}

/// Encodes UPC-E (6 middle digits, 7 digits `ns + 6`, or 8 digits `ns + 6 + check`).
pub(crate) fn encode_upce(
    text: &str,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let digits = parse_digits(BarcodeFormat::UpcE, text)?;
    let (ns, middle, check) = match digits.len() {
        6 => {
            let m = [
                digits[0], digits[1], digits[2], digits[3], digits[4], digits[5],
            ];
            let expanded = expand_upce_to_upca(0, &m, 0);
            let chk = mod10_check_digit(&expanded[..11]);
            (0_u8, m, chk)
        }
        7 => {
            let ns = digits[0];
            if ns > 1 {
                return Err(BarcodeError::invalid_input(
                    BarcodeFormat::UpcE,
                    "UPC-E number system must be 0 or 1",
                ));
            }
            let m = [
                digits[1], digits[2], digits[3], digits[4], digits[5], digits[6],
            ];
            let expanded = expand_upce_to_upca(ns, &m, 0);
            let chk = mod10_check_digit(&expanded[..11]);
            (ns, m, chk)
        }
        8 => {
            let ns = digits[0];
            if ns > 1 {
                return Err(BarcodeError::invalid_input(
                    BarcodeFormat::UpcE,
                    "UPC-E number system must be 0 or 1",
                ));
            }
            let m = [
                digits[1], digits[2], digits[3], digits[4], digits[5], digits[6],
            ];
            let expanded = expand_upce_to_upca(ns, &m, digits[7]);
            if mod10_check_digit(&expanded[..11]) != digits[7] {
                return Err(BarcodeError::invalid_input(
                    BarcodeFormat::UpcE,
                    "invalid UPC-E check digit",
                ));
            }
            (ns, m, digits[7])
        }
        _ => {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::UpcE,
                "UPC-E requires 6, 7, or 8 digits",
            ));
        }
    };

    let mut parity = UPCE_PARITY_SYS0[usize::from(check)];
    if ns == 1 {
        parity = (!parity) & 0b11_1111;
    }

    let mut modules = Vec::with_capacity(51);
    // Start guard: 1 bar, 1 space, 1 bar (3 modules).
    push_widths(&mut modules, &[1, 1, 1], true);
    for (i, &d) in middle.iter().enumerate() {
        let use_g = ((parity >> (5 - i)) & 1) != 0;
        let pat = if use_g {
            &G_PATTERNS[usize::from(d)]
        } else {
            &L_PATTERNS[usize::from(d)]
        };
        push_widths(&mut modules, pat, false);
    }
    // UPC-E end guard: S B S B S B (6 modules).
    push_widths(&mut modules, &[1, 1, 1, 1, 1, 1], false);

    let mut hri = String::with_capacity(8);
    hri.push((b'0' + ns) as char);
    for &d in &middle {
        hri.push((b'0' + d) as char);
    }
    hri.push((b'0' + check) as char);
    linear_symbol(BarcodeFormat::UpcE, modules, hri, options)
}

fn is_guard_3(runs: &[Run]) -> Option<f32> {
    if runs.len() < 3 || !runs[0].dark {
        return None;
    }
    let w = normalize_fixed_widths::<3>(runs, 3, 0.45)?;
    if w == [1, 1, 1] {
        Some((runs[0].len + runs[1].len + runs[2].len) as f32 / 3.0)
    } else {
        None
    }
}

fn is_center_guard_5(runs: &[Run]) -> bool {
    if runs.len() < 5 || runs[0].dark {
        return false;
    }
    normalize_fixed_widths::<5>(runs, 5, 0.45) == Some([1, 1, 1, 1, 1])
}

fn decode_lg_digit(runs: &[Run]) -> Option<(u8, bool)> {
    let w = normalize_fixed_widths::<4>(runs, 7, 0.45)?;
    if let Some(d) = L_PATTERNS.iter().position(|&p| p == w) {
        return Some((d as u8, false)); // L = odd parity (0)
    }
    if let Some(d) = G_PATTERNS.iter().position(|&p| p == w) {
        return Some((d as u8, true)); // G = even parity (1)
    }
    None
}

fn decode_r_digit(runs: &[Run]) -> Option<u8> {
    let w = normalize_fixed_widths::<4>(runs, 7, 0.45)?;
    L_PATTERNS.iter().position(|&p| p == w).map(|d| d as u8)
}

/// Attempts to decode a 2-digit or 5-digit add-on supplement starting after the main end guard.
fn try_decode_addon(runs: &[Run], after_end: usize, unit: f32) -> Option<(String, f32)> {
    // Expect gap space (~5..15 modules), then guard [1, 1, 2] starting dark.
    let gap = runs.get(after_end)?;
    if gap.dark || (gap.len as f32) < unit * 3.5 || (gap.len as f32) > unit * 18.0 {
        return None;
    }
    let guard_idx = after_end + 1;
    let guard = runs.get(guard_idx..guard_idx + 3)?;
    if !guard[0].dark || normalize_fixed_widths::<3>(guard, 4, 0.45) != Some([1, 1, 2]) {
        return None;
    }
    // Try 5-digit add-on first, then 2-digit.
    for count in [5_usize, 2_usize] {
        let needed_runs = 3 + count * 4 + (count - 1) * 2;
        if guard_idx + needed_runs > runs.len() {
            continue;
        }
        let mut pos = guard_idx + 3;
        let mut digits = Vec::with_capacity(count);
        let mut parity = 0_u8;
        let mut ok = true;
        for i in 0..count {
            if i > 0 {
                let delin = &runs[pos..pos + 2];
                if delin[0].dark || normalize_fixed_widths::<2>(delin, 2, 0.45) != Some([1, 1]) {
                    ok = false;
                    break;
                }
                pos += 2;
            }
            if let Some((d, is_g)) = decode_lg_digit(&runs[pos..pos + 4]) {
                digits.push(d);
                parity = (parity << 1) | u8::from(is_g);
                pos += 4;
            } else {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        let valid = if count == 2 {
            (digits[0] * 10 + digits[1]) % 4 == parity
        } else {
            let chk = (3 * (u32::from(digits[0]) + u32::from(digits[2]) + u32::from(digits[4]))
                + 9 * (u32::from(digits[1]) + u32::from(digits[3])))
                % 10;
            ADDON5_PARITY[chk as usize] == parity
        };
        if valid && has_quiet_zone_after(runs, pos, unit * 3.0) {
            let s: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
            let last = runs[pos - 1];
            return Some((s, (last.start + last.len) as f32));
        }
    }
    None
}

/// Scans a horizontal run sequence for a valid EAN-13 or UPC-A symbol (with optional add-on).
pub(crate) fn decode_ean13_or_upca_row(runs: &[Run], options: &DecodeOptions) -> Option<RowDecode> {
    // 3 (start) + 24 (6 left) + 5 (center) + 24 (6 right) + 3 (end) = 59 runs.
    if runs.len() < 59 {
        return None;
    }
    for start_idx in 0..=runs.len() - 59 {
        let Some(unit) = is_guard_3(&runs[start_idx..]) else {
            continue;
        };
        if !has_quiet_zone_before(runs, start_idx, unit * 4.0) {
            continue;
        }
        let mut pos = start_idx + 3;
        let mut digits = [0_u8; 13];
        let mut parity = 0_u8;
        let mut ok = true;
        for i in 0..6 {
            let Some((d, is_g)) = decode_lg_digit(&runs[pos..pos + 4]) else {
                ok = false;
                break;
            };
            digits[i + 1] = d;
            parity = (parity << 1) | u8::from(is_g);
            pos += 4;
        }
        if !ok {
            continue;
        }
        let Some(first) = EAN13_FIRST_DIGIT_PARITY.iter().position(|&p| p == parity) else {
            continue;
        };
        digits[0] = first as u8;
        if !is_center_guard_5(&runs[pos..]) {
            continue;
        }
        pos += 5;
        for i in 0..6 {
            let Some(d) = decode_r_digit(&runs[pos..pos + 4]) else {
                ok = false;
                break;
            };
            digits[7 + i] = d;
            pos += 4;
        }
        if !ok || is_guard_3(&runs[pos..]).is_none() {
            continue;
        }
        let end_idx = pos + 3;
        if !has_quiet_zone_after(runs, end_idx, unit * 3.5) {
            continue;
        }
        if mod10_check_digit(&digits[..12]) != digits[12] {
            continue;
        }

        let addon_res = try_decode_addon(runs, end_idx, unit);
        let start_x = runs[start_idx].start as f32;
        let default_end = (runs[end_idx - 1].start + runs[end_idx - 1].len) as f32;
        let (addon, end_x) = match addon_res {
            Some((a, ex)) => (Some(a), ex),
            None => (None, default_end),
        };

        let is_upca = digits[0] == 0
            && options.allows(BarcodeFormat::UpcA)
            && !options.allows(BarcodeFormat::Ean13);
        let (format, text) = if is_upca {
            let s: String = digits[1..].iter().map(|&d| (b'0' + d) as char).collect();
            (BarcodeFormat::UpcA, s)
        } else if digits[0] == 0
            && options.allows(BarcodeFormat::UpcA)
            && options.formats.len() == 1
        {
            let s: String = digits[1..].iter().map(|&d| (b'0' + d) as char).collect();
            (BarcodeFormat::UpcA, s)
        } else if options.allows(BarcodeFormat::Ean13) {
            let s: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
            (BarcodeFormat::Ean13, s)
        } else if digits[0] == 0 && options.allows(BarcodeFormat::UpcA) {
            let s: String = digits[1..].iter().map(|&d| (b'0' + d) as char).collect();
            (BarcodeFormat::UpcA, s)
        } else {
            continue;
        };

        let raw_bytes = text.as_bytes().to_vec();
        return Some(RowDecode {
            format,
            text,
            raw_bytes,
            start_x,
            end_x,
            reversed: false,
            addon,
        });
    }
    None
}

/// Scans a horizontal run sequence for a valid EAN-8 symbol.
pub(crate) fn decode_ean8_row(runs: &[Run]) -> Option<RowDecode> {
    // 3 (start) + 16 (4 left) + 5 (center) + 16 (4 right) + 3 (end) = 43 runs.
    if runs.len() < 43 {
        return None;
    }
    for start_idx in 0..=runs.len() - 43 {
        let Some(unit) = is_guard_3(&runs[start_idx..]) else {
            continue;
        };
        if !has_quiet_zone_before(runs, start_idx, unit * 4.0) {
            continue;
        }
        let mut pos = start_idx + 3;
        let mut digits = [0_u8; 8];
        let mut ok = true;
        for d_slot in &mut digits[..4] {
            let Some((d, is_g)) = decode_lg_digit(&runs[pos..pos + 4]) else {
                ok = false;
                break;
            };
            if is_g {
                ok = false;
                break;
            }
            *d_slot = d;
            pos += 4;
        }
        if !ok || !is_center_guard_5(&runs[pos..]) {
            continue;
        }
        pos += 5;
        for d_slot in &mut digits[4..8] {
            let Some(d) = decode_r_digit(&runs[pos..pos + 4]) else {
                ok = false;
                break;
            };
            *d_slot = d;
            pos += 4;
        }
        if !ok || is_guard_3(&runs[pos..]).is_none() {
            continue;
        }
        let end_idx = pos + 3;
        if !has_quiet_zone_after(runs, end_idx, unit * 4.0) {
            continue;
        }
        if mod10_check_digit(&digits[..7]) != digits[7] {
            continue;
        }
        let text: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
        let start_x = runs[start_idx].start as f32;
        let end_x = (runs[end_idx - 1].start + runs[end_idx - 1].len) as f32;
        let raw_bytes = text.as_bytes().to_vec();
        return Some(RowDecode {
            format: BarcodeFormat::Ean8,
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

/// Scans a horizontal run sequence for a valid UPC-E symbol.
pub(crate) fn decode_upce_row(runs: &[Run]) -> Option<RowDecode> {
    // 3 (start) + 24 (6 digits) + 6 (end guard) = 33 runs.
    if runs.len() < 33 {
        return None;
    }
    for start_idx in 0..=runs.len() - 33 {
        let Some(unit) = is_guard_3(&runs[start_idx..]) else {
            continue;
        };
        if !has_quiet_zone_before(runs, start_idx, unit * 4.0) {
            continue;
        }
        let mut pos = start_idx + 3;
        let mut middle = [0_u8; 6];
        let mut parity = 0_u8;
        let mut ok = true;
        for d_slot in &mut middle {
            let Some((d, is_g)) = decode_lg_digit(&runs[pos..pos + 4]) else {
                ok = false;
                break;
            };
            *d_slot = d;
            parity = (parity << 1) | u8::from(is_g);
            pos += 4;
        }
        if !ok {
            continue;
        }
        if runs[pos].dark
            || normalize_fixed_widths::<6>(&runs[pos..pos + 6], 6, 0.45) != Some([1, 1, 1, 1, 1, 1])
        {
            continue;
        }
        let end_idx = pos + 6;
        if !has_quiet_zone_after(runs, end_idx, unit * 4.0) {
            continue;
        }
        // Match parity against number system 0 or 1.
        let (ns, check) = if let Some(chk) = UPCE_PARITY_SYS0.iter().position(|&p| p == parity) {
            (0_u8, chk as u8)
        } else if let Some(chk) = UPCE_PARITY_SYS0
            .iter()
            .position(|&p| ((!p) & 0b11_1111) == parity)
        {
            (1_u8, chk as u8)
        } else {
            continue;
        };
        let expanded = expand_upce_to_upca(ns, &middle, check);
        if mod10_check_digit(&expanded[..11]) != check {
            continue;
        }
        let mut text = String::with_capacity(8);
        text.push((b'0' + ns) as char);
        for &d in &middle {
            text.push((b'0' + d) as char);
        }
        text.push((b'0' + check) as char);
        let start_x = runs[start_idx].start as f32;
        let end_x = (runs[end_idx - 1].start + runs[end_idx - 1].len) as f32;
        let raw_bytes = text.as_bytes().to_vec();
        return Some(RowDecode {
            format: BarcodeFormat::UpcE,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodeOptions, decode_pixmap};

    fn bits_to_str(modules: &[u8]) -> String {
        modules
            .iter()
            .map(|&b| if b != 0 { '1' } else { '0' })
            .collect()
    }

    #[test]
    fn iso_15420_ean13_ean8_upca_upce_published_bit_patterns() {
        // 1. Published ISO/IEC 15420 EAN-13 "5901234123457" (95 modules, first digit 5 -> LGGLLG).
        let ean13 = encode_ean13("590123412345", &EncodeOptions::default()).expect("EAN-13");
        assert_eq!(ean13.payload_text(), "5901234123457");
        let want_ean13 = concat!(
            "101", "0001011", // 9 (L)
            "0100111", // 0 (G)
            "0110011", // 1 (G)
            "0010011", // 2 (L)
            "0111101", // 3 (L)
            "0011101", // 4 (G)
            "01010", "1100110", // 1 (R)
            "1101100", // 2 (R)
            "1000010", // 3 (R)
            "1011100", // 4 (R)
            "1001110", // 5 (R)
            "1000100", // 7 (R)
            "101"
        );
        assert_eq!(bits_to_str(ean13.modules()), want_ean13);

        // 2. Published EAN-8 "96385074" (67 modules).
        let ean8 = encode_ean8("9638507", &EncodeOptions::default()).expect("EAN-8");
        assert_eq!(ean8.payload_text(), "96385074");
        let want_ean8 = concat!(
            "101", "0001011", // 9 (L)
            "0101111", // 6 (L)
            "0111101", // 3 (L)
            "0110111", // 8 (L)
            "01010", "1001110", // 5 (R)
            "1110010", // 0 (R)
            "1000100", // 7 (R)
            "1011100", // 4 (R)
            "101"
        );
        assert_eq!(bits_to_str(ean8.modules()), want_ean8);

        // 3. Published UPC-A "036000291452" (95 modules).
        let upca = encode_upca("03600029145", &EncodeOptions::default()).expect("UPC-A");
        assert_eq!(upca.payload_text(), "036000291452");
        assert_eq!(upca.modules().len(), 95);
        let upca_opts = DecodeOptions {
            formats: vec![BarcodeFormat::UpcA],
            ..Default::default()
        };
        let upca_dec =
            decode_pixmap(&upca.to_pixmap(4).expect("pm"), &upca_opts).expect("decode UPC-A");
        assert_eq!(upca_dec[0].text, "036000291452");

        // 4. Published UPC-E "04252614" -> expands to UPC-A "042100005264" (51 modules, check=4 -> EOEEOO).
        let upce = encode_upce("0425261", &EncodeOptions::default()).expect("UPC-E");
        assert_eq!(upce.payload_text(), "04252614");
        let want_upce = concat!(
            "101", "0011101", // 4 (G/E)
            "0010011", // 2 (L/O)
            "0111001", // 5 (G/E)
            "0011011", // 2 (G/E)
            "0101111", // 6 (L/O)
            "0011001", // 1 (L/O)
            "010101"
        );
        assert_eq!(bits_to_str(upce.modules()), want_upce);
    }
}
