//! Reading and writing decimal numbers.

/// Powers of ten that `f64` holds exactly.
const POWERS_OF_TEN: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// Digits that always fit in the 53 bits `f64` holds exactly.
const EXACT_DIGITS: u32 = 15;

/// Reads the number at the start of `bytes`, accepting the malformed ones real files contain.
///
/// - Leading PDF whitespace is skipped, and anything after the number is ignored.
/// - Several signs count as one, negative if any is a minus: `--5` is -5.
/// - Minus signs between or after digits are ignored: `12-34` is 1234.
/// - A second decimal point ends the number: `1.2.3` is 1.2.
/// - Signs and points without digits, such as `-` or `.`, are 0 if nothing follows them.
/// - Exponents are understood, and values too large for `f64` become its largest one.
///
/// Returns `None` if there is no number. The result is always finite and never negative zero.
#[must_use]
pub fn parse_real_lenient(bytes: &[u8]) -> Option<f64> {
    let start = bytes
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0))?;
    let signed = bytes.get(start..)?;
    let sign_count = signed
        .iter()
        .take_while(|byte| matches!(byte, b'+' | b'-'))
        .count();
    let (signs, body) = signed.split_at(sign_count);

    let mut mantissa = 0_u64;
    let mut significant_digits = 0_u32;
    let mut decimals = 0_usize;
    let mut has_digits = false;
    let mut has_point = false;
    let mut length = 0;
    for &byte in body {
        match byte {
            b'0'..=b'9' => {
                has_digits = true;
                decimals += usize::from(has_point);
                if significant_digits > 0 || byte != b'0' {
                    significant_digits = significant_digits.saturating_add(1);
                }
                if significant_digits <= EXACT_DIGITS {
                    mantissa = mantissa * 10 + u64::from(byte - b'0');
                }
            }
            b'.' if !has_point => has_point = true,
            b'-' if has_digits || has_point => {}
            _ => break,
        }
        length += 1;
    }
    let (number, rest) = body.split_at(length);
    if !has_digits {
        return (rest.is_empty() && !signed.is_empty()).then_some(0.0);
    }

    let exponent = exponent_prefix(rest);
    let magnitude = match POWERS_OF_TEN.get(decimals) {
        // Both operands are exact, so the division rounds correctly.
        Some(divisor) if significant_digits <= EXACT_DIGITS && exponent.is_empty() => {
            mantissa as f64 / divisor
        }
        _ => {
            let text: String = number
                .iter()
                .filter(|&&byte| byte != b'-')
                .chain(exponent)
                .map(|&byte| char::from(byte))
                .collect();
            text.parse::<f64>().ok()?.min(f64::MAX)
        }
    };
    if signs.contains(&b'-') && magnitude != 0.0 {
        Some(-magnitude)
    } else {
        Some(magnitude)
    }
}

/// The complete exponent at the start of `bytes`, such as `e-5`, or nothing.
fn exponent_prefix(bytes: &[u8]) -> &[u8] {
    let digits_at = match bytes {
        [b'e' | b'E', b'+' | b'-', b'0'..=b'9', ..] => 2,
        [b'e' | b'E', b'0'..=b'9', ..] => 1,
        _ => return &[],
    };
    let digits = bytes[digits_at..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    &bytes[..digits_at + digits]
}

/// Writes the shortest decimal text that reads back as the same value, never with an exponent.
///
/// PDF has no text for the special values, so NaN becomes `0`, and infinity becomes the largest
/// finite number. For values that started as `f32`, use [`format_real_f32`]: it needs fewer digits.
///
/// # Examples
///
/// ```
/// use rupdf_core::number::format_real;
///
/// assert_eq!(format_real(12.0), "12");
/// assert_eq!(format_real(-0.1), "-0.1");
/// assert_eq!(format_real(1e-7), "0.0000001");
/// ```
#[must_use]
pub fn format_real(value: f64) -> String {
    // `Display` for floats is defined to give the shortest round trip without an exponent.
    if value == 0.0 || value.is_nan() {
        "0".to_owned()
    } else {
        value.clamp(f64::MIN, f64::MAX).to_string()
    }
}

/// Like [`format_real`], but with only the digits an `f32` needs to read back unchanged.
#[must_use]
pub fn format_real_f32(value: f32) -> String {
    if value == 0.0 || value.is_nan() {
        "0".to_owned()
    } else {
        value.clamp(f32::MIN, f32::MAX).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_well_formed_numbers() {
        let cases: [(&[u8], f64); 7] = [
            (b"0", 0.0),
            (b"42", 42.0),
            (b"+17", 17.0),
            (b"-98.5", -98.5),
            (b"4.", 4.0),
            (b"-.002", -0.002),
            (b"0.1", 0.1),
        ];
        for (text, want) in cases {
            let name = String::from_utf8_lossy(text);
            assert_eq!(parse_real_lenient(text), Some(want), "{name}");
        }
    }

    #[test]
    fn long_numbers_round_correctly() {
        for text in [
            "123456789012345678901234567890",
            "0.12345678901234567890123456789",
            "9007199254740993",
            "0.000000000000000000000000000123",
        ] {
            assert_eq!(parse_real_lenient(text.as_bytes()), text.parse().ok());
        }
    }

    #[test]
    fn reads_malformed_numbers() {
        let cases: [(&[u8], Option<f64>); 17] = [
            (b"--5", Some(-5.0)),
            (b"+-5", Some(-5.0)),
            (b"12-34", Some(1234.0)),
            (b"5-", Some(5.0)),
            (b"1.2.3", Some(1.2)),
            (b"1.5e-3", Some(0.0015)),
            (b"2E2", Some(200.0)),
            (b"7em", Some(7.0)),
            (b" \n8 9", Some(8.0)),
            (b"1e999", Some(f64::MAX)),
            (b"-", Some(0.0)),
            (b"-.", Some(0.0)),
            (b"", None),
            (b"  ", None),
            (b"abc", None),
            (b"-x", None),
            (b"NaN", None),
        ];
        for (text, want) in cases {
            let name = String::from_utf8_lossy(text);
            assert_eq!(parse_real_lenient(text), want, "{name:?}");
        }
        let zero = parse_real_lenient(b"-0").expect("zero");
        assert!(zero.is_sign_positive());
        let long = [b'0'; 5000];
        assert_eq!(parse_real_lenient(&long), Some(0.0));
    }

    #[test]
    fn writing_then_reading_gives_the_same_value() {
        let values = [
            1.0,
            -1.5,
            0.1,
            1.0 / 3.0,
            1e-9,
            1e21,
            123_456.789,
            f64::MAX,
            f64::MIN_POSITIVE,
        ];
        for value in values {
            let text = format_real(value);
            assert!(!text.contains(['e', 'E']), "{text}");
            assert_eq!(parse_real_lenient(text.as_bytes()), Some(value), "{text}");
        }
    }

    #[test]
    fn special_values_stay_readable() {
        assert_eq!(format_real(-0.0), "0");
        assert_eq!(format_real(f64::NAN), "0");
        assert_eq!(format_real(f64::INFINITY), format_real(f64::MAX));
        assert_eq!(format_real_f32(0.1), "0.1");
        assert_eq!(format_real_f32(-0.0), "0");
    }
}
