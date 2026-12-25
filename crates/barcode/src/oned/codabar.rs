//! Codabar (`NW-7` / `USD-4`) encoder and decoder (EN 798 / ANSI/AIM BC3-1995).

use crate::oned::{
    RowDecode, Run, has_quiet_zone_after, has_quiet_zone_before, linear_symbol, push_widths,
};
use crate::{BarcodeError, BarcodeFormat, BarcodeSymbol, EncodeOptions};

/// Codabar 20-character table: `(char, 7-bit wide mask)` where bit 6..0 = `b0 s0 b1 s1 b2 s2 b3`.
const TABLE: [(char, u8); 20] = [
    ('0', 0x03),
    ('1', 0x06),
    ('2', 0x09),
    ('3', 0x60),
    ('4', 0x12),
    ('5', 0x42),
    ('6', 0x21),
    ('7', 0x24),
    ('8', 0x30),
    ('9', 0x48),
    ('-', 0x0C),
    ('$', 0x18),
    (':', 0x45),
    ('/', 0x51),
    ('.', 0x54),
    ('+', 0x15),
    ('A', 0x1A),
    ('B', 0x29),
    ('C', 0x0B),
    ('D', 0x0E),
];

fn normalize_start_stop(ch: char) -> Option<char> {
    match ch.to_ascii_uppercase() {
        'A' | 'T' => Some('A'),
        'B' | 'N' => Some('B'),
        'C' | '*' => Some('C'),
        'D' | 'E' => Some('D'),
        _ => None,
    }
}

fn pattern_for(ch: char) -> Option<u8> {
    TABLE.iter().find(|&&(c, _)| c == ch).map(|&(_, p)| p)
}

fn is_start_stop(ch: char) -> bool {
    matches!(ch, 'A'..='D')
}

/// Encodes `text` as Codabar. If no start/stop characters (`A`–`D`) are provided, wraps with `A`/`A`.
pub(crate) fn encode(text: &str, options: &EncodeOptions) -> Result<BarcodeSymbol, BarcodeError> {
    if text.is_empty() {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::Codabar,
            "payload cannot be empty",
        ));
    }
    let chars: Vec<char> = text.chars().collect();
    let mut encoded_chars = Vec::with_capacity(chars.len() + 2);
    let has_bounds = chars.len() >= 2
        && normalize_start_stop(chars[0]).is_some()
        && normalize_start_stop(chars[chars.len() - 1]).is_some();

    if has_bounds {
        let first = normalize_start_stop(chars[0]).unwrap_or('A');
        let last = normalize_start_stop(chars[chars.len() - 1]).unwrap_or('A');
        encoded_chars.push(first);
        for &ch in &chars[1..chars.len() - 1] {
            if pattern_for(ch).is_none() || is_start_stop(ch) {
                return Err(BarcodeError::invalid_input(
                    BarcodeFormat::Codabar,
                    format!("unsupported Codabar character {ch:?}"),
                ));
            }
            encoded_chars.push(ch);
        }
        encoded_chars.push(last);
    } else {
        encoded_chars.push('A');
        for &ch in &chars {
            if pattern_for(ch).is_none() || is_start_stop(ch) {
                return Err(BarcodeError::invalid_input(
                    BarcodeFormat::Codabar,
                    format!("unsupported Codabar character {ch:?}"),
                ));
            }
            encoded_chars.push(ch);
        }
        encoded_chars.push('A');
    }

    let mut modules = Vec::with_capacity(encoded_chars.len() * 11);
    for (idx, &ch) in encoded_chars.iter().enumerate() {
        if idx > 0 {
            // 1-module narrow intercharacter gap space.
            modules.push(0);
        }
        let mask = pattern_for(ch).ok_or_else(|| {
            BarcodeError::invalid_input(BarcodeFormat::Codabar, format!("invalid char {ch:?}"))
        })?;
        let mut widths = [1_u8; 7];
        for (bit_idx, w) in widths.iter_mut().enumerate() {
            let is_wide = ((mask >> (6 - bit_idx)) & 1) != 0;
            *w = if is_wide { 2 } else { 1 };
        }
        push_widths(&mut modules, &widths, true);
    }
    let hri: String = encoded_chars.into_iter().collect();
    linear_symbol(BarcodeFormat::Codabar, modules, hri, options)
}

/// Decodes a single 7-element Codabar character from `runs` (starting with a dark bar).
fn decode_char(runs: &[Run]) -> Option<(char, f32)> {
    if runs.len() < 7 || !runs[0].dark {
        return None;
    }
    let bars = [runs[0].len, runs[2].len, runs[4].len, runs[6].len];
    let spaces = [runs[1].len, runs[3].len, runs[5].len];
    let min_b = *bars.iter().min()?;
    let max_b = *bars.iter().max()?;
    let min_s = *spaces.iter().min()?;
    let max_s = *spaces.iter().max()?;
    if min_b == 0 || min_s == 0 {
        return None;
    }
    // Every Codabar character has at least one narrow bar and at least one wide bar.
    if max_b * 2 < min_b * 3 {
        return None;
    }
    let bar_thresh = (min_b + max_b) as f32 * 0.5;
    // Spaces may have 0, 1, or 2 wide elements (e.g., ':', '/', '.', '+' have 0 wide spaces).
    // Only treat `max_s` as wide when it exceeds the narrow/wide bar midpoint `bar_thresh`.
    let space_thresh = if max_s * 2 >= min_s * 3 && (max_s as f32) > bar_thresh {
        (min_s + max_s) as f32 * 0.5
    } else {
        (max_s as f32) + 1.0
    };
    // Sanity check wide:narrow ratio bounded in [1.4, 4.5].
    if max_b as f32 > min_b as f32 * 4.5 || max_s as f32 > min_s as f32 * 4.5 {
        return None;
    }
    let mut mask = 0_u8;
    let mut narrow_sum = 0_u32;
    let mut narrow_cnt = 0_u32;
    for (i, run) in runs[..7].iter().enumerate() {
        let thresh = if i % 2 == 0 { bar_thresh } else { space_thresh };
        let wide = (run.len as f32) > thresh;
        mask = (mask << 1) | u8::from(wide);
        if !wide {
            narrow_sum += run.len;
            narrow_cnt += 1;
        }
    }
    let ch = TABLE.iter().find(|&&(_, m)| m == mask).map(|&(c, _)| c)?;
    let narrow_unit = narrow_sum as f32 / narrow_cnt.max(1) as f32;
    Some((ch, narrow_unit))
}

/// Scans a horizontal run sequence for a valid Codabar symbol.
pub(crate) fn decode_row(runs: &[Run]) -> Option<RowDecode> {
    if runs.len() < 23 {
        return None;
    }
    for start_idx in 0..runs.len().saturating_sub(22) {
        if !runs[start_idx].dark {
            continue;
        }
        let Some((start_ch, unit)) = decode_char(&runs[start_idx..]) else {
            continue;
        };
        if !is_start_stop(start_ch) || !has_quiet_zone_before(runs, start_idx, unit * 4.0) {
            continue;
        }
        let mut decoded = String::new();
        decoded.push(start_ch);
        let mut pos = start_idx + 7;
        let mut unit_sum = unit;
        let mut char_cnt = 1_u32;
        let mut found_stop = false;

        while pos + 7 < runs.len() {
            // Intercharacter gap space must be narrow-ish (<= 3.5 * unit).
            let gap = runs[pos];
            if gap.dark || (gap.len as f32) > (unit_sum / char_cnt as f32) * 3.5 {
                break;
            }
            pos += 1;
            let Some((ch, u)) = decode_char(&runs[pos..]) else {
                break;
            };
            decoded.push(ch);
            unit_sum += u;
            char_cnt += 1;
            pos += 7;
            if is_start_stop(ch) {
                let avg_u = unit_sum / char_cnt as f32;
                if decoded.len() >= 3 && has_quiet_zone_after(runs, pos, avg_u * 4.0) {
                    found_stop = true;
                }
                break;
            }
        }
        if found_stop {
            let start_x = runs[start_idx].start as f32;
            let last_bar = runs[pos - 1];
            let end_x = (last_bar.start + last_bar.len) as f32;
            let raw_bytes = decoded.as_bytes().to_vec();
            return Some(RowDecode {
                format: BarcodeFormat::Codabar,
                text: decoded,
                raw_bytes,
                start_x,
                end_x,
                reversed: false,
                addon: None,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_bc3_codabar_reference_modules_and_zero_wide_space_jitter() {
        // 'A' = 0x1A (0011010 = N N W W N W N -> [1,1,2,2,1,2,1] = 1011001001)
        let sym = encode("A40156B", &EncodeOptions::default()).expect("encode Codabar");
        assert_eq!(&sym.modules()[..10], &[1, 0, 1, 1, 0, 0, 1, 0, 0, 1]);

        // ':' (0x45 = W N N N W N W) has 3 wide bars [5, 2, 5, 5] and 3 narrow spaces.
        // With 1-pixel quantization jitter [2, 2, 3], all 3 spaces must still classify as narrow.
        let runs = [
            Run {
                start: 0,
                len: 5,
                dark: true,
            },
            Run {
                start: 5,
                len: 2,
                dark: false,
            },
            Run {
                start: 7,
                len: 2,
                dark: true,
            },
            Run {
                start: 9,
                len: 2,
                dark: false,
            },
            Run {
                start: 11,
                len: 5,
                dark: true,
            },
            Run {
                start: 16,
                len: 3,
                dark: false,
            },
            Run {
                start: 19,
                len: 5,
                dark: true,
            },
        ];
        let (ch, _) = decode_char(&runs).expect("':' with 1px narrow-space jitter must decode");
        assert_eq!(ch, ':');
    }
}
