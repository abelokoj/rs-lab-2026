//! `util.printf`.

use super::number::{Separators, fixed, is_zero};

/// Widest field and most decimals. A script that wants more is broken or hostile.
const MAX_SIZE: usize = 1024;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Piece {
    Text(String),
    Field(Field),
}

/// What a field expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Integer,
    Float,
    Text,
    Hex,
}

/// One conversion: `%[,nDecSep][cFlags][nWidth][.nPrecision]cConvChar`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Field {
    pub(super) kind: Kind,
    separators: Separators,
    has_plus: bool,
    has_space: bool,
    has_zeros: bool,
    is_alternate: bool,
    width: usize,
    precision: Option<usize>,
}

/// Splits a format into plain text and fields.
pub(super) fn parse(format: &str) -> Result<Vec<Piece>, &'static str> {
    let mut pieces = Vec::new();
    let mut rest = format;
    while let Some((text, after)) = rest.split_once('%') {
        pieces.push(Piece::Text(text.to_owned()));
        if let Some(after) = after.strip_prefix('%') {
            pieces.push(Piece::Text("%".to_owned()));
            rest = after;
        } else {
            let (field, after) = parse_field(after)?;
            pieces.push(Piece::Field(field));
            rest = after;
        }
    }
    pieces.push(Piece::Text(rest.to_owned()));
    Ok(pieces)
}

fn parse_field(text: &str) -> Result<(Field, &str), &'static str> {
    let mut field = Field {
        kind: Kind::Text,
        separators: Separators::PLAIN,
        has_plus: false,
        has_space: false,
        has_zeros: false,
        is_alternate: false,
        width: 0,
        precision: None,
    };
    let mut rest = text;
    if let Some(after) = rest.strip_prefix(',') {
        let digit = after.chars().next().and_then(|c| c.to_digit(10));
        let separators = digit.and_then(|digit| Separators::from_style(f64::from(digit)));
        field.separators = separators.ok_or("unknown separator style in the format")?;
        rest = after.get(1..).unwrap_or_default();
    }
    loop {
        match rest.as_bytes().first() {
            Some(b'+') => field.has_plus = true,
            Some(b' ') => field.has_space = true,
            Some(b'0') => field.has_zeros = true,
            Some(b'#') => field.is_alternate = true,
            _ => break,
        }
        rest = rest.get(1..).unwrap_or_default();
    }
    (field.width, rest) = size(rest)?;
    if let Some(after) = rest.strip_prefix('.') {
        let (precision, after) = size(after)?;
        field.precision = Some(precision);
        rest = after;
    }
    field.kind = match rest.as_bytes().first() {
        Some(b'd') => Kind::Integer,
        Some(b'f') => Kind::Float,
        Some(b's') => Kind::Text,
        Some(b'x') => Kind::Hex,
        _ => return Err("unknown conversion in the format"),
    };
    Ok((field, rest.get(1..).unwrap_or_default()))
}

/// Reads a number that may be missing.
fn size(text: &str) -> Result<(usize, &str), &'static str> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, rest) = text.split_at(end);
    if digits.is_empty() {
        return Ok((0, rest));
    }
    match digits.parse() {
        Ok(size) if size <= MAX_SIZE => Ok((size, rest)),
        _ => Err("width or precision in the format is too large"),
    }
}

impl Field {
    /// Writes a text, padded on the left.
    pub(super) fn text(&self, text: &str) -> String {
        format!("{text:>width$}", width = self.width)
    }

    /// Writes a number.
    pub(super) fn number(&self, value: f64) -> String {
        if !value.is_finite() {
            return self.text(if value.is_nan() {
                "NaN"
            } else if value > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            });
        }
        let mut digits = match self.kind {
            Kind::Hex => return self.text(&self.hex(value)),
            Kind::Float => fixed(value, self.precision.unwrap_or(6), self.separators),
            Kind::Integer | Kind::Text => fixed(value.trunc(), 0, self.separators),
        };
        if self.is_alternate && self.kind == Kind::Float && self.precision == Some(0) {
            digits.push(self.separators.decimal);
        }
        let sign = if value < 0.0 && !is_zero(&digits) {
            "-"
        } else if self.has_plus {
            "+"
        } else if self.has_space {
            " "
        } else {
            ""
        };
        if self.has_zeros {
            let width = self.width.saturating_sub(sign.len());
            return format!("{sign}{digits:0>width$}");
        }
        self.text(&format!("{sign}{digits}"))
    }

    fn hex(&self, value: f64) -> String {
        let start = if self.is_alternate { "0x" } else { "" };
        let width = if self.has_zeros {
            self.width.saturating_sub(start.len())
        } else {
            0
        };
        // Converting a float to an integer saturates. Negative numbers show their low 32 bits, as
        // an unsigned conversion does.
        let bits = if value < 0.0 {
            u64::from(value as i64 as u32)
        } else {
            value as u64
        };
        format!("{start}{bits:0>width$X}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(format: &str, value: f64) -> String {
        parse(format)
            .expect("a valid format")
            .iter()
            .map(|piece| match piece {
                Piece::Text(text) => text.clone(),
                Piece::Field(field) => field.number(value),
            })
            .collect()
    }

    #[test]
    fn writes_the_documented_examples() {
        let n = std::f64::consts::PI * 100.0;
        assert_eq!(number("Decimal format: %d", n), "Decimal format: 314");
        assert_eq!(number("Hex format: %x", n), "Hex format: 13A");
        assert_eq!(number("Float format: %.2f", n), "Float format: 314.16");
    }

    #[test]
    fn obeys_separators_flags_and_width() {
        assert_eq!(number("%,0.2f", 1234.5), "1,234.50");
        assert_eq!(number("%,1.2f", 1234.5), "1234.50");
        assert_eq!(number("%,2.2f", 1234.5), "1.234,50");
        assert_eq!(number("%,3.2f", 1234.5), "1234,50");
        assert_eq!(number("%+d", 5.0), "+5");
        assert_eq!(number("% d", 5.0), " 5");
        assert_eq!(number("%06.1f", -2.5), "-002.5");
        assert_eq!(number("[%6d]", 42.9), "[    42]");
        assert_eq!(number("%#.0f", 3.0), "3.");
        assert_eq!(number("100%%", 0.0), "100%");
        assert_eq!(number("%x", -1.0), "FFFFFFFF");
    }

    #[test]
    fn refuses_bad_formats() {
        for format in [
            "%",
            "%q",
            "%,9f",
            "%99999d",
            "%.99999999999999999999999f",
            "%,é",
        ] {
            assert!(parse(format).is_err(), "{format}");
        }
    }
}
