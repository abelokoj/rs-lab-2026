//! GS1 Application Identifier (AI) element-string parsing and FNC1 separator insertion.
//!
//! Implements GS1 General Specifications Section 7.8: bracketed human-readable element strings
//! such as `"(01)09501101530003(17)261231(10)BATCH42(21)SER99"` are validated, parentheses are
//! stripped, and ASCII `0x1D` (`<GS>`) FNC1 field separators are inserted immediately after
//! variable-length element strings that are followed by another element string (never after
//! predefined fixed-length AIs and never at the end of the symbol). Unbracketed raw GS1 streams
//! (already containing `0x1D` separators) pass through unchanged.

use crate::{BarcodeError, BarcodeFormat};

/// Predefined total length (`AI digits + data characters`) for GS1 Application Identifiers
/// listed in GS1 General Specifications Figure 7.8.5-2 ("Element Strings with Pre-Defined
/// Length Using Application Identifiers"), keyed by the first two digits of the AI.
///
/// Returns `(min_ai_len, max_ai_len, total_element_len)` when the 2-digit prefix has a
/// predefined fixed length, or `None` when the AI is variable-length and requires an FNC1
/// separator before any subsequent element string.
const fn predefined_ai_spec(d0: u8, d1: u8) -> Option<(usize, usize, usize)> {
    match (d0, d1) {
        (b'0', b'0') => Some((2, 2, 20)),
        (b'0', b'1'..=b'3') => Some((2, 2, 16)),
        (b'0', b'4') => Some((2, 2, 18)),
        (b'1', b'1'..=b'9') => Some((2, 2, 8)),
        (b'2', b'0') => Some((2, 2, 4)),
        (b'3', b'1'..=b'6') => Some((4, 4, 10)),
        (b'4', b'1') => Some((3, 3, 16)),
        _ => None,
    }
}

/// Normalizes a GS1 input payload into raw element-string bytes (without leading FNC1, with
/// `0x1D` marking every required mid-stream FNC1 field separator).
///
/// - If `payload` begins with `b'('`, parses `(AI)VALUE` pairs, strips the AI parentheses,
///   validates predefined-length AIs, and inserts `0x1D` after variable-length fields when
///   another `(AI)` follows.
/// - Otherwise, validates that `payload` is non-empty and returns it with any trailing `0x1D`
///   preserved or raw separators intact.
pub(crate) fn prepare_gs1_bytes(
    format: BarcodeFormat,
    payload: &[u8],
) -> Result<Vec<u8>, BarcodeError> {
    if payload.is_empty() {
        return Err(BarcodeError::invalid_input(
            format,
            "GS1 payload cannot be empty",
        ));
    }
    if payload[0] != b'(' {
        return Ok(payload.to_vec());
    }

    // Parse `(AI)value` element strings.
    let mut elements: Vec<(&[u8], &[u8])> = Vec::new();
    let mut i = 0_usize;
    while i < payload.len() {
        if payload[i] != b'(' {
            return Err(BarcodeError::invalid_input(
                format,
                "expected '(' starting GS1 Application Identifier",
            ));
        }
        let ai_start = i + 1;
        let mut ai_end = ai_start;
        while ai_end < payload.len() && payload[ai_end] != b')' {
            if !payload[ai_end].is_ascii_digit() {
                return Err(BarcodeError::invalid_input(
                    format,
                    "GS1 Application Identifier inside parentheses must be ASCII digits",
                ));
            }
            ai_end += 1;
        }
        if ai_end >= payload.len() || payload[ai_end] != b')' {
            return Err(BarcodeError::invalid_input(
                format,
                "unclosed '(' in GS1 Application Identifier",
            ));
        }
        let ai = &payload[ai_start..ai_end];
        if !(2..=4).contains(&ai.len()) {
            return Err(BarcodeError::invalid_input(
                format,
                "GS1 Application Identifier must be 2 to 4 digits",
            ));
        }
        let val_start = ai_end + 1;
        let mut val_end = val_start;
        while val_end < payload.len() && payload[val_end] != b'(' {
            if payload[val_end] == 0x1D {
                break;
            }
            val_end += 1;
        }
        let value = &payload[val_start..val_end];
        if value.is_empty() {
            return Err(BarcodeError::invalid_input(
                format,
                "GS1 Application Identifier data value cannot be empty",
            ));
        }
        elements.push((ai, value));
        i = val_end;
        if i < payload.len() && payload[i] == 0x1D {
            i += 1;
        }
    }

    let mut out = Vec::with_capacity(payload.len());
    let total_elems = elements.len();
    for (idx, &(ai, value)) in elements.iter().enumerate() {
        let is_last = idx + 1 == total_elems;
        if let Some((min_ai, max_ai, expected_total)) = predefined_ai_spec(ai[0], ai[1]) {
            if ai.len() < min_ai || ai.len() > max_ai {
                return Err(BarcodeError::invalid_input(
                    format,
                    format!(
                        "GS1 AI ({}) has invalid identifier length {}",
                        String::from_utf8_lossy(ai),
                        ai.len()
                    ),
                ));
            }
            if ai.len() + value.len() != expected_total {
                return Err(BarcodeError::invalid_input(
                    format,
                    format!(
                        "GS1 AI ({}) requires {} data characters, got {}",
                        String::from_utf8_lossy(ai),
                        expected_total - ai.len(),
                        value.len()
                    ),
                ));
            }
            out.extend_from_slice(ai);
            out.extend_from_slice(value);
        } else {
            out.extend_from_slice(ai);
            out.extend_from_slice(value);
            if !is_last {
                out.push(0x1D);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_gs1_omits_fnc1_after_fixed_and_inserts_after_variable_ais() {
        // (01) GTIN-14 is fixed (16), (17) date is fixed (8), (10) batch is variable -> needs 0x1D
        // before (21) serial, and (21) at end omits trailing 0x1D.
        let got = prepare_gs1_bytes(
            BarcodeFormat::Code128,
            b"(01)09501101530003(17)261231(10)BATCH42(21)SER99",
        )
        .expect("valid GS1 string");
        assert_eq!(got, b"01095011015300031726123110BATCH42\x1D21SER99");
    }

    #[test]
    fn bracketed_gs1_validates_predefined_ai_lengths() {
        // (01) requires 14 digits, not 5.
        let err = prepare_gs1_bytes(BarcodeFormat::DataMatrix, b"(01)12345");
        assert!(err.is_err());

        // (3102) net weight kg with 2 decimals: 4-digit AI + 6-digit value = 10 total, fixed.
        let got = prepare_gs1_bytes(BarcodeFormat::QrCode, b"(3102)001250(10)LOT1")
            .expect("valid 3102 + 10");
        assert_eq!(got, b"310200125010LOT1");
    }
}
