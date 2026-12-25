//! Code 93 (ANSI/AIM BC5-1995 / USS-93) encoder and decoder with Mod-47 C/K checks and Full ASCII.

use crate::oned::{
    RowDecode, Run, has_quiet_zone_after, has_quiet_zone_before, linear_symbol,
    normalize_fixed_widths, push_widths,
};
use crate::{AsciiMode, BarcodeError, BarcodeFormat, BarcodeSymbol, EncodeOptions};

/// ANSI/AIM BC5-1995 48 symbol patterns (0..=46 data/shifts, 47 = Start/Stop `*`).
/// Each pattern is 6 alternating bar/space widths summing to 9 modules.
const PATTERNS: [[u8; 6]; 48] = [
    [1, 3, 1, 1, 1, 2], // 0: '0'
    [1, 1, 1, 2, 1, 3], // 1: '1'
    [1, 1, 1, 3, 1, 2], // 2: '2'
    [1, 1, 1, 4, 1, 1], // 3: '3'
    [1, 2, 1, 1, 1, 3], // 4: '4'
    [1, 2, 1, 2, 1, 2], // 5: '5'
    [1, 2, 1, 3, 1, 1], // 6: '6'
    [1, 1, 1, 1, 1, 4], // 7: '7'
    [1, 3, 1, 2, 1, 1], // 8: '8'
    [1, 4, 1, 1, 1, 1], // 9: '9'
    [2, 1, 1, 1, 1, 3], // 10: 'A'
    [2, 1, 1, 2, 1, 2], // 11: 'B'
    [2, 1, 1, 3, 1, 1], // 12: 'C'
    [2, 2, 1, 1, 1, 2], // 13: 'D'
    [2, 2, 1, 2, 1, 1], // 14: 'E'
    [2, 3, 1, 1, 1, 1], // 15: 'F'
    [1, 1, 2, 1, 1, 3], // 16: 'G'
    [1, 1, 2, 2, 1, 2], // 17: 'H'
    [1, 1, 2, 3, 1, 1], // 18: 'I'
    [1, 2, 2, 1, 1, 2], // 19: 'J'
    [1, 3, 2, 1, 1, 1], // 20: 'K'
    [1, 1, 1, 1, 2, 3], // 21: 'L'
    [1, 1, 1, 2, 2, 2], // 22: 'M'
    [1, 1, 1, 3, 2, 1], // 23: 'N'
    [1, 2, 1, 1, 2, 2], // 24: 'O'
    [1, 3, 1, 1, 2, 1], // 25: 'P'
    [2, 1, 2, 1, 1, 2], // 26: 'Q'
    [2, 1, 2, 2, 1, 1], // 27: 'R'
    [2, 1, 1, 1, 2, 2], // 28: 'S'
    [2, 1, 1, 2, 2, 1], // 29: 'T'
    [2, 2, 1, 1, 2, 1], // 30: 'U'
    [2, 2, 2, 1, 1, 1], // 31: 'V'
    [1, 1, 2, 1, 2, 2], // 32: 'W'
    [1, 1, 2, 2, 2, 1], // 33: 'X'
    [1, 2, 2, 1, 2, 1], // 34: 'Y'
    [1, 2, 3, 1, 1, 1], // 35: 'Z'
    [1, 2, 1, 1, 3, 1], // 36: '-'
    [3, 1, 1, 1, 1, 2], // 37: '.'
    [3, 1, 1, 2, 1, 1], // 38: ' '
    [3, 2, 1, 1, 1, 1], // 39: '$'
    [1, 1, 2, 1, 3, 1], // 40: '/'
    [1, 1, 3, 1, 2, 1], // 41: '+'
    [2, 1, 1, 1, 3, 1], // 42: '%'
    [1, 2, 1, 2, 2, 1], // 43: ($) Shift 1
    [3, 1, 2, 1, 1, 1], // 44: (%) Shift 2
    [3, 1, 1, 1, 2, 1], // 45: (/) Shift 3
    [1, 2, 2, 2, 1, 1], // 46: (+) Shift 4
    [1, 1, 1, 1, 4, 1], // 47: Start/Stop '*'
];

const ALPHABET: &[u8; 43] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-. $/+%";
const SHIFT_DOLLAR: usize = 43;
const SHIFT_PERCENT: usize = 44;
const SHIFT_SLASH: usize = 45;
const SHIFT_PLUS: usize = 46;
const START_STOP: usize = 47;

fn direct_value(b: u8) -> Option<usize> {
    ALPHABET.iter().position(|&c| c == b)
}

fn encode_values(text: &str) -> Result<Vec<usize>, BarcodeError> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if !ch.is_ascii() {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::Code93,
                format!("non-ASCII character {ch:?}"),
            ));
        }
        let b = ch as u8;
        if let Some(v) = direct_value(b) {
            out.push(v);
        } else {
            match b {
                0 => {
                    out.push(SHIFT_PERCENT);
                    out.push(30); // 'U'
                }
                1..=26 => {
                    out.push(SHIFT_DOLLAR);
                    out.push(10 + usize::from(b - 1));
                }
                27..=31 => {
                    out.push(SHIFT_PERCENT);
                    out.push(10 + usize::from(b - 27));
                }
                b'!'..=b'$' | b'&'..=b',' | b':' => {
                    out.push(SHIFT_SLASH);
                    let offset = if b == b':' { 25 } else { usize::from(b - 33) };
                    out.push(10 + offset);
                }
                b';'..=b'?' => {
                    out.push(SHIFT_PERCENT);
                    out.push(15 + usize::from(b - b';')); // 'F'..'J'
                }
                b'@' => {
                    out.push(SHIFT_PERCENT);
                    out.push(31); // 'V'
                }
                b'['..=b'_' => {
                    out.push(SHIFT_PERCENT);
                    out.push(20 + usize::from(b - b'[')); // 'K'..'O'
                }
                b'`' => {
                    out.push(SHIFT_PERCENT);
                    out.push(32); // 'W'
                }
                b'a'..=b'z' => {
                    out.push(SHIFT_PLUS);
                    out.push(10 + usize::from(b - b'a'));
                }
                b'{'..=127 => {
                    out.push(SHIFT_PERCENT);
                    out.push(25 + usize::from(b - b'{')); // 'P'..'T'
                }
                _ => {
                    return Err(BarcodeError::invalid_input(
                        BarcodeFormat::Code93,
                        format!("unsupported byte 0x{b:02X}"),
                    ));
                }
            }
        }
    }
    Ok(out)
}

fn check_digit(values: &[usize], max_weight: usize) -> usize {
    let mut sum = 0_usize;
    let mut weight = 1_usize;
    for &v in values.iter().rev() {
        sum += v * weight;
        weight += 1;
        if weight > max_weight {
            weight = 1;
        }
    }
    sum % 47
}

/// Encodes `text` as Code 93 with mandatory Mod-47 C and K check digits.
pub(crate) fn encode(text: &str, options: &EncodeOptions) -> Result<BarcodeSymbol, BarcodeError> {
    if text.is_empty() {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::Code93,
            "payload cannot be empty",
        ));
    }
    let mut values = encode_values(text)?;
    let c_check = check_digit(&values, 20);
    values.push(c_check);
    let k_check = check_digit(&values, 15);
    values.push(k_check);

    let mut modules = Vec::with_capacity((values.len() + 2) * 9 + 1);
    push_widths(&mut modules, &PATTERNS[START_STOP], true);
    for &v in &values {
        push_widths(&mut modules, &PATTERNS[v], true);
    }
    push_widths(&mut modules, &PATTERNS[START_STOP], true);
    modules.push(1); // Mandatory 1-module termination bar.

    linear_symbol(BarcodeFormat::Code93, modules, text.to_string(), options)
}

fn decode_symbol(runs: &[Run]) -> Option<(usize, f32)> {
    if runs.len() < 6 || !runs[0].dark {
        return None;
    }
    let widths = normalize_fixed_widths::<6>(runs, 9, 0.45)?;
    let idx = PATTERNS.iter().position(|&p| p == widths)?;
    let pixel_sum: u32 = runs[..6].iter().map(|r| r.len).sum();
    Some((idx, pixel_sum as f32 / 9.0))
}

fn decode_values_to_string(values: &[usize], _ascii: AsciiMode) -> Option<String> {
    let mut out = String::with_capacity(values.len());
    let mut i = 0;
    while i < values.len() {
        let v = values[i];
        if v < 43 {
            out.push(ALPHABET[v] as char);
            i += 1;
        } else {
            let next = *values.get(i + 1)?;
            if !(10..=35).contains(&next) {
                return None;
            }
            let letter = (b'A' + (next - 10) as u8) as char;
            let ch = match (v, letter) {
                (SHIFT_DOLLAR, 'A'..='Z') => (letter as u8 - b'A' + 1) as char,
                (SHIFT_PLUS, 'A'..='Z') => (letter as u8 - b'A' + b'a') as char,
                (SHIFT_SLASH, 'A'..='Z') => (letter as u8 - b'A' + 33) as char,
                (SHIFT_PERCENT, 'A'..='E') => (letter as u8 - b'A' + 27) as char,
                (SHIFT_PERCENT, 'F'..='J') => (letter as u8 - b'F' + b';') as char,
                (SHIFT_PERCENT, 'K'..='O') => (letter as u8 - b'K' + b'[') as char,
                (SHIFT_PERCENT, 'P'..='T') => (letter as u8 - b'P' + b'{') as char,
                (SHIFT_PERCENT, 'U') => '\0',
                (SHIFT_PERCENT, 'V') => '@',
                (SHIFT_PERCENT, 'W') => '`',
                (SHIFT_PERCENT, 'X'..='Z') => '\x7f',
                _ => return None,
            };
            out.push(ch);
            i += 2;
        }
    }
    Some(out)
}

/// Scans a horizontal run sequence for a valid Code 93 symbol.
pub(crate) fn decode_row(runs: &[Run], ascii: AsciiMode) -> Option<RowDecode> {
    // Minimum: Start(6) + 1 data(6) + C(6) + K(6) + Stop(6) + term bar(1) = 31 runs.
    if runs.len() < 31 {
        return None;
    }
    for start_idx in 0..runs.len().saturating_sub(30) {
        if !runs[start_idx].dark {
            continue;
        }
        let Some((sym, unit)) = decode_symbol(&runs[start_idx..]) else {
            continue;
        };
        if sym != START_STOP || !has_quiet_zone_before(runs, start_idx, unit * 4.0) {
            continue;
        }
        let mut values = Vec::new();
        let mut pos = start_idx + 6;
        let mut unit_sum = unit;
        let mut cnt = 1_u32;
        let mut found_stop = false;

        while pos + 6 < runs.len() {
            let Some((v, u)) = decode_symbol(&runs[pos..]) else {
                break;
            };
            unit_sum += u;
            cnt += 1;
            pos += 6;
            if v == START_STOP {
                // Must be followed by 1-module termination bar and quiet zone.
                let avg_u = unit_sum / cnt as f32;
                if let Some(term) = runs.get(pos)
                    && term.dark
                    && (term.len as f32) >= avg_u * 0.4
                    && (term.len as f32) <= avg_u * 2.2
                    && has_quiet_zone_after(runs, pos + 1, avg_u * 4.0)
                {
                    pos += 1;
                    found_stop = true;
                }
                break;
            }
            values.push(v);
        }

        if !found_stop || values.len() < 3 {
            continue;
        }
        let (Some(k_check), Some(c_check)) = (values.pop(), values.pop()) else {
            continue;
        };
        if check_digit(&values, 20) != c_check {
            continue;
        }
        let mut with_c = values.clone();
        with_c.push(c_check);
        if check_digit(&with_c, 15) != k_check {
            continue;
        }
        let Some(text) = decode_values_to_string(&values, ascii) else {
            continue;
        };
        let start_x = runs[start_idx].start as f32;
        let last_bar = runs[pos - 1];
        let end_x = (last_bar.start + last_bar.len) as f32;
        let raw_bytes = text.as_bytes().to_vec();
        return Some(RowDecode {
            format: BarcodeFormat::Code93,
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

    #[test]
    fn all_48_code93_patterns_sum_to_9_and_are_unique() {
        for (i, p) in PATTERNS.iter().enumerate() {
            let sum: u8 = p.iter().sum();
            assert_eq!(sum, 9, "pattern {i} sums to {sum}");
            for p2 in &PATTERNS[i + 1..] {
                assert_ne!(p, p2, "duplicate Code 93 pattern at {i}");
            }
        }
    }

    #[test]
    fn ansi_bc5_code93_check_digits_and_slash_digit_shifts() {
        // Published ANSI/AIM BC5-1995 worked example for "CODE 93":
        // values = [12, 24, 13, 14, 38, 9, 3], C = 14 ('E'), K = 0 ('0').
        let vals = encode_values("CODE 93").expect("values");
        assert_eq!(vals, vec![12, 24, 13, 14, 38, 9, 3]);
        let c = check_digit(&vals, 20);
        assert_eq!(c, 14);
        let mut with_c = vals;
        with_c.push(c);
        let k = check_digit(&with_c, 15);
        assert_eq!(k, 0);

        let sym = encode("CODE 93", &EncodeOptions::default()).expect("encode CODE 93");
        assert_eq!(sym.modules().len(), 100);
        assert_eq!(&sym.modules()[..9], &[1, 0, 1, 0, 1, 1, 1, 1, 0]);
        assert_eq!(sym.modules()[99], 1);

        // Full-ASCII (/P)..(/Y) shift sequences must decode to '0'..'9'.
        let shifted = [SHIFT_SLASH, 25, SHIFT_SLASH, 34, SHIFT_SLASH, 35]; // /P='0', /Y='9', /Z=':'
        assert_eq!(
            decode_values_to_string(&shifted, AsciiMode::FullAscii),
            Some(String::from("09:"))
        );
    }
}
