//! Code 39 (ISO/IEC 16388) encoder and decoder with optional Mod-43 checksum and Full ASCII.

use crate::oned::{
    RowDecode, Run, has_quiet_zone_after, has_quiet_zone_before, linear_symbol, push_widths,
};
use crate::{AsciiMode, BarcodeError, BarcodeFormat, BarcodeSymbol, ChecksumMode, EncodeOptions};

/// ISO/IEC 16388 43-character alphabet plus `*` start/stop at index 43.
/// Each 9-bit mask stores `b0 s0 b1 s1 b2 s2 b3 s3 b4` (1 = wide, 0 = narrow).
const TABLE: [(char, u16); 44] = [
    ('0', 0x034),
    ('1', 0x121),
    ('2', 0x061),
    ('3', 0x160),
    ('4', 0x031),
    ('5', 0x130),
    ('6', 0x070),
    ('7', 0x025),
    ('8', 0x124),
    ('9', 0x064),
    ('A', 0x109),
    ('B', 0x049),
    ('C', 0x148),
    ('D', 0x019),
    ('E', 0x118),
    ('F', 0x058),
    ('G', 0x00D),
    ('H', 0x10C),
    ('I', 0x04C),
    ('J', 0x01C),
    ('K', 0x103),
    ('L', 0x043),
    ('M', 0x142),
    ('N', 0x013),
    ('O', 0x112),
    ('P', 0x052),
    ('Q', 0x007),
    ('R', 0x106),
    ('S', 0x046),
    ('T', 0x016),
    ('U', 0x181),
    ('V', 0x0C1),
    ('W', 0x1C0),
    ('X', 0x091),
    ('Y', 0x190),
    ('Z', 0x0D0),
    ('-', 0x085),
    ('.', 0x184),
    (' ', 0x0C4),
    ('$', 0x0A8),
    ('/', 0x0A2),
    ('+', 0x08A),
    ('%', 0x02A),
    ('*', 0x094),
];

fn value_of(ch: char) -> Option<usize> {
    TABLE[..43].iter().position(|&(c, _)| c == ch)
}

/// Converts a 7-bit ASCII string to Code 39 Full ASCII shift pairs.
fn encode_full_ascii(text: &str) -> Result<String, BarcodeError> {
    let mut out = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if !ch.is_ascii() {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::Code39,
                format!("non-ASCII character {ch:?}"),
            ));
        }
        let b = ch as u8;
        match b {
            0 => out.push_str("%U"),
            1..=26 => {
                out.push('$');
                out.push((b'A' + b - 1) as char);
            }
            27..=31 => {
                out.push('%');
                out.push((b'A' + (b - 27)) as char);
            }
            b' ' => out.push(' '),
            b'!'..=b'$' | b'&'..=b',' | b'/' | b':' => {
                out.push('/');
                out.push((b'A' + (b - 33)) as char);
            }
            b'%' => out.push_str("/E"),
            b'-' | b'.' | b'0'..=b'9' | b'A'..=b'Z' => out.push(ch),
            b';'..=b'?' => {
                out.push('%');
                out.push((b'F' + (b - b';')) as char);
            }
            b'@' => out.push_str("%V"),
            b'['..=b'_' => {
                out.push('%');
                out.push((b'K' + (b - b'[')) as char);
            }
            b'`' => out.push_str("%W"),
            b'a'..=b'z' => {
                out.push('+');
                out.push((b'A' + (b - b'a')) as char);
            }
            b'{'..=127 => {
                out.push('%');
                out.push((b'P' + (b - b'{')) as char);
            }
            _ => {
                return Err(BarcodeError::invalid_input(
                    BarcodeFormat::Code39,
                    format!("unsupported byte 0x{b:02X}"),
                ));
            }
        }
    }
    Ok(out)
}

/// Decodes Code 39 Full ASCII shift pairs back into 7-bit ASCII.
fn decode_full_ascii(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'$' | b'%' | b'/' | b'+') {
            let next = *bytes.get(i + 1)?;
            let decoded = match (b, next) {
                (b'$', b'A'..=b'Z') => next - b'A' + 1,
                (b'+', b'A'..=b'Z') => next - b'A' + b'a',
                (b'/', b'A'..=b'Z') => next - b'A' + 33,
                (b'%', b'A'..=b'E') => next - b'A' + 27,
                (b'%', b'F'..=b'J') => next - b'F' + b';',
                (b'%', b'K'..=b'O') => next - b'K' + b'[',
                (b'%', b'P'..=b'T') => next - b'P' + b'{',
                (b'%', b'U') => 0,
                (b'%', b'V') => b'@',
                (b'%', b'W') => b'`',
                (b'%', b'X'..=b'Z') => 127,
                _ => return None,
            };
            out.push(decoded as char);
            i += 2;
        } else {
            out.push(b as char);
            i += 1;
        }
    }
    Some(out)
}

/// Encodes `text` as Code 39 (standard or Full ASCII, with optional Mod-43 check digit).
pub(crate) fn encode(text: &str, options: &EncodeOptions) -> Result<BarcodeSymbol, BarcodeError> {
    if text.is_empty() {
        return Err(BarcodeError::invalid_input(
            BarcodeFormat::Code39,
            "payload cannot be empty",
        ));
    }
    let body = match options.ascii {
        AsciiMode::Standard => {
            let trimmed = text
                .strip_prefix('*')
                .and_then(|s| s.strip_suffix('*'))
                .unwrap_or(text);
            for ch in trimmed.chars() {
                if value_of(ch).is_none() {
                    return Err(BarcodeError::invalid_input(
                        BarcodeFormat::Code39,
                        format!("character {ch:?} is not in standard Code 39 alphabet"),
                    ));
                }
            }
            trimmed.to_string()
        }
        AsciiMode::FullAscii => encode_full_ascii(text)?,
    };

    let mut symbols: Vec<usize> = Vec::with_capacity(body.len() + 3);
    symbols.push(43); // Start '*'
    let mut sum = 0_usize;
    for ch in body.chars() {
        let v = value_of(ch).ok_or_else(|| {
            BarcodeError::invalid_input(BarcodeFormat::Code39, format!("invalid char {ch:?}"))
        })?;
        sum += v;
        symbols.push(v);
    }
    if options.checksum == ChecksumMode::Include {
        symbols.push(sum % 43);
    }
    symbols.push(43); // Stop '*'

    let mut modules = Vec::with_capacity(symbols.len() * 14);
    for (idx, &sym_idx) in symbols.iter().enumerate() {
        if idx > 0 {
            modules.push(0); // 1-module intercharacter gap.
        }
        let mask = TABLE[sym_idx].1;
        let mut widths = [1_u8; 9];
        for (bit_idx, w) in widths.iter_mut().enumerate() {
            let wide = ((mask >> (8 - bit_idx)) & 1) != 0;
            *w = if wide { 2 } else { 1 };
        }
        push_widths(&mut modules, &widths, true);
    }
    let hri = format!("*{text}*");
    linear_symbol(BarcodeFormat::Code39, modules, hri, options)
}

/// Decodes one 9-element Code 39 character (exactly 3 wide, 6 narrow elements).
fn decode_char(runs: &[Run]) -> Option<(usize, f32)> {
    if runs.len() < 9 || !runs[0].dark {
        return None;
    }
    let mut sorted = [0_u32; 9];
    for (i, dst) in sorted.iter_mut().enumerate() {
        *dst = runs[i].len;
    }
    sorted.sort_unstable();
    // 6 narrow elements are sorted[0..6], 3 wide elements are sorted[6..9].
    let max_narrow = sorted[5];
    let min_wide = sorted[6];
    if sorted[0] == 0 || min_wide <= max_narrow {
        return None;
    }
    if (sorted[8] as f32) > (sorted[0] as f32) * 5.0 {
        return None;
    }
    let thresh = (max_narrow + min_wide) as f32 * 0.5;
    let mut mask = 0_u16;
    let mut wide_cnt = 0_u32;
    let mut narrow_sum = 0_u32;
    for run in &runs[..9] {
        let wide = (run.len as f32) > thresh;
        mask = (mask << 1) | u16::from(wide);
        if wide {
            wide_cnt += 1;
        } else {
            narrow_sum += run.len;
        }
    }
    if wide_cnt != 3 {
        return None;
    }
    let idx = TABLE.iter().position(|&(_, m)| m == mask)?;
    Some((idx, narrow_sum as f32 / 6.0))
}

/// Scans a horizontal run sequence for a valid Code 39 symbol.
pub(crate) fn decode_row(
    runs: &[Run],
    checksum: ChecksumMode,
    ascii: AsciiMode,
) -> Option<RowDecode> {
    if runs.len() < 29 {
        return None;
    }
    for start_idx in 0..runs.len().saturating_sub(28) {
        if !runs[start_idx].dark {
            continue;
        }
        let Some((idx, unit)) = decode_char(&runs[start_idx..]) else {
            continue;
        };
        if idx != 43 || !has_quiet_zone_before(runs, start_idx, unit * 4.0) {
            continue;
        }
        let mut values = Vec::new();
        let mut pos = start_idx + 9;
        let mut unit_sum = unit;
        let mut count = 1_u32;
        let mut found_stop = false;

        while pos + 9 < runs.len() {
            let gap = runs[pos];
            if gap.dark || (gap.len as f32) > (unit_sum / count as f32) * 4.0 {
                break;
            }
            pos += 1;
            let Some((sym, u)) = decode_char(&runs[pos..]) else {
                break;
            };
            unit_sum += u;
            count += 1;
            pos += 9;
            if sym == 43 {
                let avg_u = unit_sum / count as f32;
                if !values.is_empty() && has_quiet_zone_after(runs, pos, avg_u * 4.0) {
                    found_stop = true;
                }
                break;
            }
            values.push(sym);
        }
        if !found_stop {
            continue;
        }

        if checksum == ChecksumMode::Include {
            if values.len() < 2 {
                continue;
            }
            let Some(check) = values.pop() else {
                continue;
            };
            let calc: usize = values.iter().sum::<usize>() % 43;
            if calc != check {
                continue;
            }
        }
        let raw_str: String = values.iter().map(|&v| TABLE[v].0).collect();
        let text = match ascii {
            AsciiMode::Standard => raw_str,
            AsciiMode::FullAscii => {
                let Some(decoded) = decode_full_ascii(&raw_str) else {
                    continue;
                };
                decoded
            }
        };
        let start_x = runs[start_idx].start as f32;
        let last_bar = runs[pos - 1];
        let end_x = (last_bar.start + last_bar.len) as f32;
        let raw_bytes = text.as_bytes().to_vec();
        return Some(RowDecode {
            format: BarcodeFormat::Code39,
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
    fn all_44_code39_patterns_have_3_wide_elements_and_are_unique() {
        for (i, &(c, mask)) in TABLE.iter().enumerate() {
            assert_eq!(mask.count_ones(), 3, "char {c:?} mask 0x{mask:03X}");
            for &(c2, mask2) in &TABLE[i + 1..] {
                assert_ne!(mask, mask2, "duplicate mask for {c:?} and {c2:?}");
            }
        }
    }

    #[test]
    fn iso_16388_code39_mod43_reference_and_full_ascii_slash_digits() {
        // ISO/IEC 16388: "CODE39" values 12+24+13+14+3+9 = 75, 75 % 43 = 32 ('W').
        // '*' start/stop mask 0x094 = N W N N W N W N N -> 1,0,0,1,0,1,1,0,1,1,0,1 (at 2:1 ratio).
        let opts = EncodeOptions {
            checksum: ChecksumMode::Include,
            ..Default::default()
        };
        let sym = encode("CODE39", &opts).expect("encode CODE39+Mod43");
        assert_eq!(&sym.modules()[..12], &[1, 0, 0, 1, 0, 1, 1, 0, 1, 1, 0, 1]);

        // Decode without checksum stripping verifies 'W' was emitted as the Mod-43 check character.
        let raw_dec_opts = DecodeOptions {
            formats: vec![BarcodeFormat::Code39],
            verify_code39_checksum: ChecksumMode::Omit,
            ..Default::default()
        };
        let raw_found =
            decode_pixmap(&sym.to_pixmap(4).expect("pm"), &raw_dec_opts).expect("decode raw");
        assert_eq!(raw_found[0].text, "CODE39W");

        // ISO/IEC 16388 Annex B: /P../Y map to '0'..'9', /Z maps to ':'.
        assert_eq!(decode_full_ascii("/P/Y/Z"), Some(String::from("09:")));
    }
}
