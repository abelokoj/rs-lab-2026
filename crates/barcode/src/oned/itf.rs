//! Interleaved 2 of 5 and `ITF-14` (ISO/IEC 16390) encoder and decoder.

use crate::oned::{
    RowDecode, Run, has_quiet_zone_after, has_quiet_zone_before, linear_symbol, push_widths,
};
use crate::{BarcodeError, BarcodeFormat, BarcodeSymbol, ChecksumMode, EncodeOptions};

/// ISO/IEC 16390 digit patterns (weights 1, 2, 4, 7, parity; 1 = wide, 0 = narrow).
const DIGIT_PATTERNS: [[u8; 5]; 10] = [
    [0, 0, 1, 1, 0], // 0
    [1, 0, 0, 0, 1], // 1
    [0, 1, 0, 0, 1], // 2
    [1, 1, 0, 0, 0], // 3
    [0, 0, 1, 0, 1], // 4
    [1, 0, 1, 0, 0], // 5
    [0, 1, 1, 0, 0], // 6
    [0, 0, 0, 1, 1], // 7
    [1, 0, 0, 1, 0], // 8
    [0, 1, 0, 1, 0], // 9
];

/// Computes GS1/ITF-14 Mod-10 check digit (weights 3, 1 alternating from right).
pub(crate) fn mod10_check_digit(digits: &[u8]) -> u8 {
    let mut sum = 0_u32;
    for (idx, &d) in digits.iter().rev().enumerate() {
        let weight = if idx % 2 == 0 { 3 } else { 1 };
        sum += u32::from(d) * weight;
    }
    ((10 - (sum % 10)) % 10) as u8
}

/// Encodes digits as Interleaved 2 of 5 (or `ITF-14` with Mod-10 check digit if requested).
pub(crate) fn encode(text: &str, options: &EncodeOptions) -> Result<BarcodeSymbol, BarcodeError> {
    if text.is_empty() {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::Itf,
            "payload cannot be empty",
        ));
    }
    let mut digits = Vec::with_capacity(text.len() + 2);
    for ch in text.chars() {
        let Some(d) = ch.to_digit(10) else {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::Itf,
                format!("non-digit character {ch:?}"),
            ));
        };
        digits.push(d as u8);
    }
    if options.checksum == ChecksumMode::Include {
        digits.push(mod10_check_digit(&digits));
    }
    if digits.len() % 2 != 0 {
        digits.insert(0, 0);
    }

    let mut modules = Vec::with_capacity(4 + digits.len() * 7 + 4);
    // Start pattern: N bar, N space, N bar, N space.
    push_widths(&mut modules, &[1, 1, 1, 1], true);
    for pair in digits.as_chunks::<2>().0 {
        let p_bar = DIGIT_PATTERNS[usize::from(pair[0])];
        let p_spc = DIGIT_PATTERNS[usize::from(pair[1])];
        let mut widths = [1_u8; 10];
        for i in 0..5 {
            widths[i * 2] = if p_bar[i] != 0 { 3 } else { 1 };
            widths[i * 2 + 1] = if p_spc[i] != 0 { 3 } else { 1 };
        }
        push_widths(&mut modules, &widths, true);
    }
    // Stop pattern: W bar, N space, N bar.
    push_widths(&mut modules, &[3, 1, 1], true);

    let hri: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
    linear_symbol(BarcodeFormat::Itf, modules, hri, options)
}

fn decode_five(lens: [u32; 5]) -> Option<(u8, f32)> {
    let mut sorted = lens;
    sorted.sort_unstable();
    // 3 narrow (sorted[0..3]) and 2 wide (sorted[3..5]).
    let max_narrow = sorted[2];
    let min_wide = sorted[3];
    if sorted[0] == 0 || min_wide * 10 < max_narrow * 14 {
        return None;
    }
    if (sorted[4] as f32) > (sorted[0] as f32) * 4.8 {
        return None;
    }
    let thresh = (max_narrow + min_wide) as f32 * 0.5;
    let mut bits = [0_u8; 5];
    let mut wide_cnt = 0_u8;
    let mut narrow_sum = 0_u32;
    for i in 0..5 {
        if (lens[i] as f32) > thresh {
            bits[i] = 1;
            wide_cnt += 1;
        } else {
            narrow_sum += lens[i];
        }
    }
    if wide_cnt != 2 {
        return None;
    }
    let digit = DIGIT_PATTERNS.iter().position(|&p| p == bits)? as u8;
    Some((digit, narrow_sum as f32 / 3.0))
}

/// Scans a horizontal run sequence for a valid Interleaved 2 of 5 symbol.
pub(crate) fn decode_row(runs: &[Run]) -> Option<RowDecode> {
    // Minimum: Start(4) + 2 pairs(20) + Stop(3) = 27 runs (require >= 4 digits to avoid false hits).
    if runs.len() < 17 {
        return None;
    }
    for start_idx in 0..runs.len().saturating_sub(16) {
        if !runs[start_idx].dark {
            continue;
        }
        // Start pattern: 4 roughly equal narrow elements [1, 1, 1, 1].
        let s = &runs[start_idx..start_idx + 4];
        let min_s = s.iter().map(|r| r.len).min().unwrap_or(0);
        let max_s = s.iter().map(|r| r.len).max().unwrap_or(0);
        if min_s == 0 || max_s * 10 > min_s * 17 {
            continue;
        }
        let unit = s.iter().map(|r| r.len).sum::<u32>() as f32 / 4.0;
        if !has_quiet_zone_before(runs, start_idx, unit * 5.0) {
            continue;
        }

        let mut pos = start_idx + 4;
        let mut digits = Vec::new();
        let mut unit_sum = unit;
        let mut unit_cnt = 1_u32;
        let mut found_stop = false;

        while pos + 3 <= runs.len() {
            // Check stop pattern: W bar, N space, N bar, followed by quiet zone.
            let avg_u = unit_sum / unit_cnt as f32;
            let stop_b0 = runs[pos].len as f32;
            let stop_s0 = runs[pos + 1].len as f32;
            let stop_b1 = runs[pos + 2].len as f32;
            if runs[pos].dark
                && stop_b0 >= avg_u * 1.7
                && stop_b0 <= avg_u * 4.2
                && stop_s0 >= avg_u * 0.5
                && stop_s0 <= avg_u * 1.6
                && stop_b1 >= avg_u * 0.5
                && stop_b1 <= avg_u * 1.6
                && has_quiet_zone_after(runs, pos + 3, avg_u * 5.0)
                && digits.len() >= 2
            {
                pos += 3;
                found_stop = true;
                break;
            }
            if pos + 10 > runs.len() {
                break;
            }
            let bars = [
                runs[pos].len,
                runs[pos + 2].len,
                runs[pos + 4].len,
                runs[pos + 6].len,
                runs[pos + 8].len,
            ];
            let spaces = [
                runs[pos + 1].len,
                runs[pos + 3].len,
                runs[pos + 5].len,
                runs[pos + 7].len,
                runs[pos + 9].len,
            ];
            let (Some((d1, u1)), Some((d2, u2))) = (decode_five(bars), decode_five(spaces)) else {
                break;
            };
            if (u1 - avg_u).abs() > avg_u * 0.6 || (u2 - avg_u).abs() > avg_u * 0.6 {
                break;
            }
            digits.push(d1);
            digits.push(d2);
            unit_sum += (u1 + u2) * 0.5;
            unit_cnt += 1;
            pos += 10;
        }

        if found_stop && digits.len() >= 2 {
            let text: String = digits.iter().map(|&d| (b'0' + d) as char).collect();
            let start_x = runs[start_idx].start as f32;
            let last_bar = runs[pos - 1];
            let end_x = (last_bar.start + last_bar.len) as f32;
            let raw_bytes = text.as_bytes().to_vec();
            return Some(RowDecode {
                format: BarcodeFormat::Itf,
                text,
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
    use crate::{DecodeOptions, decode_pixmap};

    #[test]
    fn iso_16390_itf14_reference_vector_and_check_digit() {
        // Published GS1 / ISO/IEC 16390 ITF-14 vector: "1540014128876" -> check digit 3.
        assert_eq!(
            mod10_check_digit(&[1, 5, 4, 0, 0, 1, 4, 1, 2, 8, 8, 7, 6]),
            3
        );
        let opts = EncodeOptions {
            checksum: ChecksumMode::Include,
            ..Default::default()
        };
        let sym = encode("1540014128876", &opts).expect("encode ITF-14");
        assert_eq!(sym.payload_text(), "15400141288763");
        // Start NNNN (4) + 7 pairs * 18 modules at 3:1 wide:narrow (126) + Stop WNN (5) = 135 modules.
        assert_eq!(sym.modules().len(), 135);
        assert_eq!(&sym.modules()[..4], &[1, 0, 1, 0]);
        assert_eq!(&sym.modules()[130..], &[1, 1, 1, 0, 1]);

        let dec_opts = DecodeOptions {
            formats: vec![BarcodeFormat::Itf],
            ..Default::default()
        };
        let found = decode_pixmap(&sym.to_pixmap(4).expect("pm"), &dec_opts).expect("decode ITF");
        assert_eq!(found[0].text, "15400141288763");
    }
}
