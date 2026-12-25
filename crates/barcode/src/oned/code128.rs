//! Code 128 (ISO/IEC 15417) optimal-switching encoder and decoder with Sets A/B/C and `GS1-128`.

use crate::oned::{
    RowDecode, Run, has_quiet_zone_after, has_quiet_zone_before, linear_symbol,
    normalize_fixed_widths, push_widths,
};
use crate::{BarcodeError, BarcodeFormat, BarcodeSymbol, EncodeOptions, Gs1Mode};

/// ISO/IEC 15417 Table 1: all 106 11-module patterns (`0..=105`), 3 bars + 3 spaces, even bar sum.
const PATTERNS: [[u8; 6]; 106] = [
    [2, 1, 2, 2, 2, 2], // 0
    [2, 2, 2, 1, 2, 2], // 1
    [2, 2, 2, 2, 2, 1], // 2
    [1, 2, 1, 2, 2, 3], // 3
    [1, 2, 1, 3, 2, 2], // 4
    [1, 3, 1, 2, 2, 2], // 5
    [1, 2, 2, 2, 1, 3], // 6
    [1, 2, 2, 3, 1, 2], // 7
    [1, 3, 2, 2, 1, 2], // 8
    [2, 2, 1, 2, 1, 3], // 9
    [2, 2, 1, 3, 1, 2], // 10
    [2, 3, 1, 2, 1, 2], // 11
    [1, 1, 2, 2, 3, 2], // 12
    [1, 2, 2, 1, 3, 2], // 13
    [1, 2, 2, 2, 3, 1], // 14
    [1, 1, 3, 2, 2, 2], // 15
    [1, 2, 3, 1, 2, 2], // 16
    [1, 2, 3, 2, 2, 1], // 17
    [2, 2, 3, 2, 1, 1], // 18
    [2, 2, 1, 1, 3, 2], // 19
    [2, 2, 1, 2, 3, 1], // 20
    [2, 1, 3, 2, 1, 2], // 21
    [2, 2, 3, 1, 1, 2], // 22
    [3, 1, 2, 1, 3, 1], // 23
    [3, 1, 1, 2, 2, 2], // 24
    [3, 2, 1, 1, 2, 2], // 25
    [3, 2, 1, 2, 2, 1], // 26
    [3, 1, 2, 2, 1, 2], // 27
    [3, 2, 2, 1, 1, 2], // 28
    [3, 2, 2, 2, 1, 1], // 29
    [2, 1, 2, 1, 2, 3], // 30
    [2, 1, 2, 3, 2, 1], // 31
    [2, 3, 2, 1, 2, 1], // 32
    [1, 1, 1, 3, 2, 3], // 33
    [1, 3, 1, 1, 2, 3], // 34
    [1, 3, 1, 3, 2, 1], // 35
    [1, 1, 2, 3, 1, 3], // 36
    [1, 3, 2, 1, 1, 3], // 37
    [1, 3, 2, 3, 1, 1], // 38
    [2, 1, 1, 3, 1, 3], // 39
    [2, 3, 1, 1, 1, 3], // 40
    [2, 3, 1, 3, 1, 1], // 41
    [1, 1, 2, 1, 3, 3], // 42
    [1, 1, 2, 3, 3, 1], // 43
    [1, 3, 2, 1, 3, 1], // 44
    [1, 1, 3, 1, 2, 3], // 45
    [1, 1, 3, 3, 2, 1], // 46
    [1, 3, 3, 1, 2, 1], // 47
    [3, 1, 3, 1, 2, 1], // 48
    [2, 1, 1, 3, 3, 1], // 49
    [2, 3, 1, 1, 3, 1], // 50
    [2, 1, 3, 1, 1, 3], // 51
    [2, 1, 3, 3, 1, 1], // 52
    [2, 1, 3, 1, 3, 1], // 53
    [3, 1, 1, 1, 2, 3], // 54
    [3, 1, 1, 3, 2, 1], // 55
    [3, 3, 1, 1, 2, 1], // 56
    [3, 1, 2, 1, 1, 3], // 57
    [3, 1, 2, 3, 1, 1], // 58
    [3, 3, 2, 1, 1, 1], // 59
    [3, 1, 4, 1, 1, 1], // 60
    [2, 2, 1, 4, 1, 1], // 61
    [4, 3, 1, 1, 1, 1], // 62
    [1, 1, 1, 2, 2, 4], // 63
    [1, 1, 1, 4, 2, 2], // 64
    [1, 2, 1, 1, 2, 4], // 65
    [1, 2, 1, 4, 2, 1], // 66
    [1, 4, 1, 1, 2, 2], // 67
    [1, 4, 1, 2, 2, 1], // 68
    [1, 1, 2, 2, 1, 4], // 69
    [1, 1, 2, 4, 1, 2], // 70
    [1, 2, 2, 1, 1, 4], // 71
    [1, 2, 2, 4, 1, 1], // 72
    [1, 4, 2, 1, 1, 2], // 73
    [1, 4, 2, 2, 1, 1], // 74
    [2, 4, 1, 2, 1, 1], // 75
    [2, 2, 1, 1, 1, 4], // 76
    [4, 1, 3, 1, 1, 1], // 77
    [2, 4, 1, 1, 1, 2], // 78
    [1, 3, 4, 1, 1, 1], // 79
    [1, 1, 1, 2, 4, 2], // 80
    [1, 2, 1, 1, 4, 2], // 81
    [1, 2, 1, 2, 4, 1], // 82
    [1, 1, 4, 2, 1, 2], // 83
    [1, 2, 4, 1, 1, 2], // 84
    [1, 2, 4, 2, 1, 1], // 85
    [4, 1, 1, 2, 1, 2], // 86
    [4, 2, 1, 1, 1, 2], // 87
    [4, 2, 1, 2, 1, 1], // 88
    [2, 1, 2, 1, 4, 1], // 89
    [2, 1, 4, 1, 2, 1], // 90
    [4, 1, 2, 1, 2, 1], // 91
    [1, 1, 1, 1, 4, 3], // 92
    [1, 1, 1, 3, 4, 1], // 93
    [1, 3, 1, 1, 4, 1], // 94
    [1, 1, 4, 1, 1, 3], // 95
    [1, 1, 4, 3, 1, 1], // 96
    [4, 1, 1, 1, 1, 3], // 97
    [4, 1, 1, 3, 1, 1], // 98
    [1, 1, 3, 1, 4, 1], // 99: CODE C
    [1, 1, 4, 1, 3, 1], // 100: CODE B / FNC4
    [3, 1, 1, 1, 4, 1], // 101: CODE A / FNC4
    [4, 1, 1, 1, 3, 1], // 102: FNC1
    [2, 1, 1, 4, 1, 2], // 103: Start A
    [2, 1, 1, 2, 1, 4], // 104: Start B
    [2, 1, 1, 2, 3, 2], // 105: Start C
];

/// Stop pattern (code 106): 7 elements summing to 13 modules.
const STOP_PATTERN: [u8; 7] = [2, 3, 3, 1, 1, 1, 2];

const CODE_SHIFT: u8 = 98;
const CODE_C: u8 = 99;
const CODE_B: u8 = 100;
const CODE_A: u8 = 101;
const CODE_FNC1: u8 = 102;
const START_A: u8 = 103;
const START_B: u8 = 104;
const START_C: u8 = 105;

/// Special sentinel byte representing FNC1 inside the input token stream.
const TOKEN_FNC1: u16 = 0x100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodeSet {
    A = 0,
    B = 1,
    C = 2,
}

fn can_encode_a(tok: u16) -> bool {
    tok == TOKEN_FNC1 || tok < 96
}

fn can_encode_b(tok: u16) -> bool {
    tok == TOKEN_FNC1 || (32..=127).contains(&tok)
}

fn is_digit(tok: u16) -> bool {
    (u16::from(b'0')..=u16::from(b'9')).contains(&tok)
}

fn encode_char_a(tok: u16) -> u8 {
    if tok == TOKEN_FNC1 {
        CODE_FNC1
    } else if tok < 32 {
        (tok + 64) as u8
    } else {
        (tok - 32) as u8
    }
}

fn encode_char_b(tok: u16) -> u8 {
    if tok == TOKEN_FNC1 {
        CODE_FNC1
    } else {
        (tok - 32) as u8
    }
}

/// Optimal dynamic-programming encoder over Code Sets A, B, and C.
fn optimal_codewords(tokens: &[u16]) -> Result<Vec<u8>, BarcodeError> {
    let n = tokens.len();
    const INF: u32 = u32::MAX / 4;
    // dp[i][set] = min codewords needed to encode tokens[i..] starting in `set`.
    let mut dp = vec![[INF; 3]; n + 1];
    // choice[i][set] = (next_i, next_set, emit_len, [c0, c1])
    let mut choice = vec![[(n, 0_usize, 0_u8, [0_u8; 2]); 3]; n];
    dp[n] = [0, 0, 0];

    for i in (0..n).rev() {
        let tok = tokens[i];
        let pair_digits = i + 1 < n && is_digit(tok) && is_digit(tokens[i + 1]);
        let pair_val = if pair_digits {
            ((tok - u16::from(b'0')) * 10 + (tokens[i + 1] - u16::from(b'0'))) as u8
        } else {
            0
        };

        // Direct transitions within each set (staying in set, or single-char SHIFT A<->B).
        for set in 0..3 {
            let mut best_cost = INF;
            let mut best_choice = (n, set, 0_u8, [0_u8; 2]);

            match set {
                0 => {
                    if can_encode_a(tok) {
                        let cost = 1 + dp[i + 1][0];
                        if cost < best_cost {
                            best_cost = cost;
                            best_choice = (i + 1, 0, 1, [encode_char_a(tok), 0]);
                        }
                    } else if can_encode_b(tok) {
                        // SHIFT to B for one character.
                        let cost = 2 + dp[i + 1][0];
                        if cost < best_cost {
                            best_cost = cost;
                            best_choice = (i + 1, 0, 2, [CODE_SHIFT, encode_char_b(tok)]);
                        }
                    } else if (0x80..=0xFF).contains(&tok) && can_encode_a(tok - 0x80) {
                        // FNC4 (101 in Set A) shifts one character into ISO-8859-1 128..=255.
                        let cost = 2 + dp[i + 1][0];
                        if cost < best_cost {
                            best_cost = cost;
                            best_choice = (i + 1, 0, 2, [CODE_A, encode_char_a(tok - 0x80)]);
                        }
                    }
                }
                1 => {
                    if can_encode_b(tok) {
                        let cost = 1 + dp[i + 1][1];
                        if cost < best_cost {
                            best_cost = cost;
                            best_choice = (i + 1, 1, 1, [encode_char_b(tok), 0]);
                        }
                    } else if can_encode_a(tok) {
                        // SHIFT to A for one character.
                        let cost = 2 + dp[i + 1][1];
                        if cost < best_cost {
                            best_cost = cost;
                            best_choice = (i + 1, 1, 2, [CODE_SHIFT, encode_char_a(tok)]);
                        }
                    } else if (0x80..=0xFF).contains(&tok) && can_encode_b(tok - 0x80) {
                        // FNC4 (100 in Set B) shifts one character into ISO-8859-1 128..=255.
                        let cost = 2 + dp[i + 1][1];
                        if cost < best_cost {
                            best_cost = cost;
                            best_choice = (i + 1, 1, 2, [CODE_B, encode_char_b(tok - 0x80)]);
                        }
                    }
                }
                _ => {
                    if tok == TOKEN_FNC1 {
                        let cost = 1 + dp[i + 1][2];
                        if cost < best_cost {
                            best_cost = cost;
                            best_choice = (i + 1, 2, 1, [CODE_FNC1, 0]);
                        }
                    } else if pair_digits {
                        let cost = 1 + dp[i + 2][2];
                        if cost < best_cost {
                            best_cost = cost;
                            best_choice = (i + 2, 2, 1, [pair_val, 0]);
                        }
                    }
                }
            }
            dp[i][set] = best_cost;
            choice[i][set] = best_choice;
        }

        // Latch transitions between sets at position i (2 passes to allow convergence).
        for _ in 0..2 {
            for from in 0..3 {
                for to in 0..3 {
                    if from == to {
                        continue;
                    }
                    let latch = match to {
                        0 => CODE_A,
                        1 => CODE_B,
                        _ => CODE_C,
                    };
                    let cost = 1 + dp[i][to];
                    if cost < dp[i][from] {
                        dp[i][from] = cost;
                        choice[i][from] = (i, to, 1, [latch, 0]);
                    }
                }
            }
        }
    }

    // Pick cheapest starting Code Set (prefer B on tie, then C, then A).
    let mut best_start = 1_usize;
    for candidate in [2_usize, 0_usize] {
        if dp[0][candidate] < dp[0][best_start] {
            best_start = candidate;
        }
    }
    if dp[0][best_start] >= INF {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::Code128,
            "payload contains characters outside ISO-8859-1 0..=255",
        ));
    }

    let mut out = Vec::with_capacity(dp[0][best_start] as usize + 2);
    out.push(match best_start {
        0 => START_A,
        1 => START_B,
        _ => START_C,
    });
    let mut pos = 0;
    let mut set = best_start;
    let mut guard = 0_usize;
    while pos < n {
        guard += 1;
        if guard > n * 4 + 16 {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::Code128,
                "encoder transition cycle",
            ));
        }
        let (next_pos, next_set, len, codes) = choice[pos][set];
        for c in codes.iter().take(usize::from(len)) {
            out.push(*c);
        }
        pos = next_pos;
        set = next_set;
    }
    Ok(out)
}

/// Encodes `text` as Code 128 (or `GS1-128` when `options.gs1 == Gs1Mode::Gs1`).
pub(crate) fn encode(text: &str, options: &EncodeOptions) -> Result<BarcodeSymbol, BarcodeError> {
    if text.is_empty() {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::Code128,
            "payload cannot be empty",
        ));
    }
    let mut latin1 = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let cp = u32::from(ch);
        if cp <= 0xFF {
            latin1.push(cp as u8);
        } else {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::Code128,
                format!("character {ch:?} is outside ISO-8859-1 0..=255"),
            ));
        }
    }

    let mut tokens = Vec::with_capacity(latin1.len() + 2);
    if options.gs1 == Gs1Mode::Gs1 {
        let gs1_bytes = crate::gs1::prepare_gs1_bytes(BarcodeFormat::Code128, &latin1)?;
        tokens.push(TOKEN_FNC1);
        for b in gs1_bytes {
            if b == 0x1D {
                tokens.push(TOKEN_FNC1);
            } else {
                tokens.push(u16::from(b));
            }
        }
    } else {
        for b in latin1 {
            tokens.push(u16::from(b));
        }
    }

    let mut codewords = optimal_codewords(&tokens)?;
    // ISO/IEC 15417 weighted Mod-103 checksum.
    let mut sum = u32::from(codewords[0]);
    for (idx, &cw) in codewords.iter().enumerate().skip(1) {
        sum += (idx as u32) * u32::from(cw);
    }
    codewords.push((sum % 103) as u8);

    let mut modules = Vec::with_capacity(codewords.len() * 11 + 13);
    for &cw in &codewords {
        push_widths(&mut modules, &PATTERNS[usize::from(cw)], true);
    }
    push_widths(&mut modules, &STOP_PATTERN, true);

    linear_symbol(BarcodeFormat::Code128, modules, text.to_string(), options)
}

fn decode_codeword(runs: &[Run]) -> Option<(u8, f32)> {
    if runs.len() < 6 || !runs[0].dark {
        return None;
    }
    let widths = normalize_fixed_widths::<6>(runs, 11, 0.45)?;
    let idx = PATTERNS.iter().position(|&p| p == widths)?;
    let px: u32 = runs[..6].iter().map(|r| r.len).sum();
    Some((idx as u8, px as f32 / 11.0))
}

fn is_stop(runs: &[Run]) -> Option<f32> {
    if runs.len() < 7 || !runs[0].dark {
        return None;
    }
    let widths = normalize_fixed_widths::<7>(runs, 13, 0.45)?;
    if widths == STOP_PATTERN {
        let px: u32 = runs[..7].iter().map(|r| r.len).sum();
        Some(px as f32 / 13.0)
    } else {
        None
    }
}

fn decode_codeword_stream(codewords: &[u8]) -> Option<(String, Vec<u8>)> {
    if codewords.len() < 2 {
        return None;
    }
    let mut set = match codewords[0] {
        START_A => CodeSet::A,
        START_B => CodeSet::B,
        START_C => CodeSet::C,
        _ => return None,
    };
    let mut out = String::new();
    let mut raw_bytes = Vec::new();
    let mut shift = false;
    let mut gs1 = false;
    // ISO/IEC 15417 Clause 4.4.4 + Annex D: single FNC4 shifts next char +128; two consecutive
    // FNC4s toggle permanent +128 Latin-1 latch; single FNC4 while latched drops one char to 0..127.
    let mut fnc4_latch = false;
    let mut fnc4_shift = false;
    let mut prev_was_fnc4 = false;

    let emit_byte = |base: u8,
                     fnc4_latch: bool,
                     fnc4_shift: &mut bool,
                     prev_was_fnc4: &mut bool,
                     out: &mut String,
                     raw: &mut Vec<u8>| {
        *prev_was_fnc4 = false;
        let high = fnc4_latch ^ *fnc4_shift;
        *fnc4_shift = false;
        let byte = if high { base | 0x80 } else { base };
        out.push(char::from(byte));
        raw.push(byte);
    };

    for (idx, &cw) in codewords[1..].iter().enumerate() {
        let active_set = if shift {
            shift = false;
            match set {
                CodeSet::A => CodeSet::B,
                CodeSet::B => CodeSet::A,
                CodeSet::C => CodeSet::C,
            }
        } else {
            set
        };
        match active_set {
            CodeSet::A => match cw {
                0..=63 => emit_byte(
                    cw + 32,
                    fnc4_latch,
                    &mut fnc4_shift,
                    &mut prev_was_fnc4,
                    &mut out,
                    &mut raw_bytes,
                ),
                64..=95 => emit_byte(
                    cw - 64,
                    fnc4_latch,
                    &mut fnc4_shift,
                    &mut prev_was_fnc4,
                    &mut out,
                    &mut raw_bytes,
                ),
                CODE_SHIFT => {
                    prev_was_fnc4 = false;
                    shift = true;
                }
                CODE_B => {
                    prev_was_fnc4 = false;
                    set = CodeSet::B;
                }
                CODE_C => {
                    prev_was_fnc4 = false;
                    set = CodeSet::C;
                }
                CODE_A => {
                    // FNC4 in Code Set A.
                    if prev_was_fnc4 {
                        fnc4_latch = !fnc4_latch;
                        fnc4_shift = false;
                        prev_was_fnc4 = false;
                    } else {
                        fnc4_shift = true;
                        prev_was_fnc4 = true;
                    }
                }
                CODE_FNC1 => {
                    prev_was_fnc4 = false;
                    if idx == 0 {
                        gs1 = true;
                    } else if gs1 {
                        out.push('\u{001D}');
                        raw_bytes.push(0x1D);
                    }
                }
                96 | 97 => {
                    prev_was_fnc4 = false;
                }
                _ => return None,
            },
            CodeSet::B => match cw {
                0..=95 => emit_byte(
                    cw + 32,
                    fnc4_latch,
                    &mut fnc4_shift,
                    &mut prev_was_fnc4,
                    &mut out,
                    &mut raw_bytes,
                ),
                CODE_SHIFT => {
                    prev_was_fnc4 = false;
                    shift = true;
                }
                CODE_A => {
                    prev_was_fnc4 = false;
                    set = CodeSet::A;
                }
                CODE_C => {
                    prev_was_fnc4 = false;
                    set = CodeSet::C;
                }
                CODE_B => {
                    // FNC4 in Code Set B.
                    if prev_was_fnc4 {
                        fnc4_latch = !fnc4_latch;
                        fnc4_shift = false;
                        prev_was_fnc4 = false;
                    } else {
                        fnc4_shift = true;
                        prev_was_fnc4 = true;
                    }
                }
                CODE_FNC1 => {
                    prev_was_fnc4 = false;
                    if idx == 0 {
                        gs1 = true;
                    } else if gs1 {
                        out.push('\u{001D}');
                        raw_bytes.push(0x1D);
                    }
                }
                96 | 97 => {
                    prev_was_fnc4 = false;
                }
                _ => return None,
            },
            CodeSet::C => match cw {
                0..=99 => {
                    prev_was_fnc4 = false;
                    let d0 = b'0' + cw / 10;
                    let d1 = b'0' + cw % 10;
                    out.push(char::from(d0));
                    out.push(char::from(d1));
                    raw_bytes.push(d0);
                    raw_bytes.push(d1);
                }
                CODE_B => {
                    prev_was_fnc4 = false;
                    set = CodeSet::B;
                }
                CODE_A => {
                    prev_was_fnc4 = false;
                    set = CodeSet::A;
                }
                CODE_FNC1 => {
                    prev_was_fnc4 = false;
                    if idx == 0 {
                        gs1 = true;
                    } else if gs1 {
                        out.push('\u{001D}');
                        raw_bytes.push(0x1D);
                    }
                }
                _ => return None,
            },
        }
    }
    Some((out, raw_bytes))
}

/// Scans a horizontal run sequence for a valid Code 128 symbol.
pub(crate) fn decode_row(runs: &[Run]) -> Option<RowDecode> {
    // Minimum: Start(6) + 1 data(6) + Check(6) + Stop(7) = 25 runs.
    if runs.len() < 25 {
        return None;
    }
    for start_idx in 0..runs.len().saturating_sub(24) {
        if !runs[start_idx].dark {
            continue;
        }
        let Some((start_cw, unit)) = decode_codeword(&runs[start_idx..]) else {
            continue;
        };
        if !matches!(start_cw, START_A | START_B | START_C)
            || !has_quiet_zone_before(runs, start_idx, unit * 4.0)
        {
            continue;
        }
        let mut codewords = vec![start_cw];
        let mut pos = start_idx + 6;
        let mut unit_sum = unit;
        let mut cnt = 1_u32;
        let mut found_stop = false;

        while pos + 6 <= runs.len() {
            if let Some(stop_u) = is_stop(&runs[pos..]) {
                let avg_u = (unit_sum + stop_u) / (cnt + 1) as f32;
                if has_quiet_zone_after(runs, pos + 7, avg_u * 4.0) {
                    pos += 7;
                    found_stop = true;
                }
                break;
            }
            let Some((cw, u)) = decode_codeword(&runs[pos..]) else {
                break;
            };
            if cw >= START_A {
                break;
            }
            codewords.push(cw);
            unit_sum += u;
            cnt += 1;
            pos += 6;
        }

        if !found_stop || codewords.len() < 3 {
            continue;
        }
        let Some(check) = codewords.pop() else {
            continue;
        };
        let mut sum = u32::from(codewords[0]);
        for (i, &cw) in codewords.iter().enumerate().skip(1) {
            sum += (i as u32) * u32::from(cw);
        }
        if (sum % 103) as u8 != check {
            continue;
        }
        let Some((text, raw_bytes)) = decode_codeword_stream(&codewords) else {
            continue;
        };
        let start_x = runs[start_idx].start as f32;
        let last_bar = runs[pos - 1];
        let end_x = (last_bar.start + last_bar.len) as f32;
        return Some(RowDecode {
            format: BarcodeFormat::Code128,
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

    #[test]
    fn all_106_code128_patterns_valid_and_unique() {
        for (i, p) in PATTERNS.iter().enumerate() {
            let total: u8 = p.iter().sum();
            let bars = p[0] + p[2] + p[4];
            assert_eq!(total, 11, "pattern {i} total {total}");
            assert_eq!(bars % 2, 0, "pattern {i} bar sum {bars} must be even");
            for p2 in &PATTERNS[i + 1..] {
                assert_ne!(p, p2, "duplicate Code 128 pattern at {i}");
            }
        }
        let stop_total: u8 = STOP_PATTERN.iter().sum();
        assert_eq!(stop_total, 13);
    }

    #[test]
    fn iso_15417_aim_reference_modules_and_fnc4_latin1_and_gs1_128() {
        // 1. Published ISO/IEC 15417 Set B reference vector for "AIM":
        //    START_B(104), 'A'(33), 'I'(41), 'M'(45), check = (104 + 33 + 82 + 135) % 103 = 45, STOP.
        let sym = encode("AIM", &EncodeOptions::default()).expect("encode AIM");
        let expected_bits = concat!(
            "11010010000",   // 104: [2,1,1,2,1,4]
            "10100011000",   // 33:  [1,1,1,3,2,3]
            "11000100010",   // 41:  [2,3,1,3,1,1]
            "10111011000",   // 45:  [1,1,3,1,2,3]
            "10111011000",   // 45 (Mod-103 check)
            "1100011101011"  // STOP: [2,3,3,1,1,1,2]
        );
        let got_bits: String = sym
            .modules()
            .iter()
            .map(|&b| if b != 0 { '1' } else { '0' })
            .collect();
        assert_eq!(got_bits, expected_bits);

        // 2. BAR-17: FNC4 single-shift and double-FNC4 latch/unlatch decoding + Latin-1 encoding.
        let single_shift = [START_B, 67, 65, 70, CODE_B, 73]; // "caf" + FNC4 + ('i' | 0x80 = 0xE9)
        let (txt, raw) = decode_codeword_stream(&single_shift).expect("FNC4 single shift");
        assert_eq!(txt, "caf\u{00e9}");
        assert_eq!(raw, b"caf\xe9");

        // Double FNC4 latches +128, single FNC4 temporarily reverts one char to ASCII, double FNC4 unlatches.
        let latch_seq = [
            START_B, CODE_B, CODE_B, 73, 84, CODE_B, 33, 73, CODE_B, CODE_B, 34,
        ];
        let (ltxt, lraw) = decode_codeword_stream(&latch_seq).expect("FNC4 latch/unlatch");
        assert_eq!(ltxt, "\u{00e9}\u{00f4}A\u{00e9}B");
        assert_eq!(lraw, vec![0xE9, 0xF4, b'A', 0xE9, b'B']);

        let cafe_sym = encode("caf\u{00e9}", &EncodeOptions::default()).expect("encode cafe");
        let cafe_dec = decode_pixmap(
            &cafe_sym.to_pixmap(4).expect("pm"),
            &DecodeOptions::default(),
        )
        .expect("decode cafe");
        assert_eq!(cafe_dec[0].text, "caf\u{00e9}");
        assert_eq!(cafe_dec[0].raw_bytes, b"caf\xe9");

        // 3. BAR-16: GS1-128 bracketed AI strips parentheses and inserts FNC1 after variable AIs only.
        let gs1_opts = EncodeOptions {
            gs1: Gs1Mode::Gs1,
            ..Default::default()
        };
        let gs1_sym = encode("(01)09501101530003(17)261231(10)LOT1(21)99", &gs1_opts)
            .expect("encode GS1-128");
        let gs1_dec = decode_pixmap(
            &gs1_sym.to_pixmap(4).expect("pm"),
            &DecodeOptions::default(),
        )
        .expect("decode GS1-128");
        assert_eq!(gs1_dec[0].text, "01095011015300031726123110LOT1\x1D2199");
    }
}
