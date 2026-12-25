//! Splits PDF syntax into tokens (ISO 32000-2, 7.2), accepting malformed ones.

use rupdf_core::number::parse_real_lenient;

use super::object::{Name, Real};
use super::string::PdfString;

/// How many unclosed strings to cut short before giving up on the rest of the data.
///
/// Each one costs a scan to the end, so the number must stay small.
const MAX_UNCLOSED_STRINGS: u8 = 16;

/// Returns whether `byte` is one of the six white-space characters.
#[must_use]
pub const fn is_whitespace(byte: u8) -> bool {
    matches!(byte, 0 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

/// Returns whether `byte` is a delimiter character.
#[must_use]
pub const fn is_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

/// Returns whether `byte` is neither white space nor a delimiter.
#[must_use]
pub const fn is_regular(byte: u8) -> bool {
    !is_whitespace(byte) && !is_delimiter(byte)
}

/// One token.
#[derive(Debug, Clone, PartialEq)]
pub enum Token<'a> {
    /// An integer.
    Int(i64),
    /// A real number.
    Real(Real),
    /// A string in either form.
    String(PdfString),
    /// A name.
    Name(Name),
    /// `[`
    ArrayOpen,
    /// `]`
    ArrayClose,
    /// `<<`
    DictOpen,
    /// `>>`
    DictClose,
    /// `{`, used by `PostScript` functions.
    BraceOpen,
    /// `}`
    BraceClose,
    /// Any other word: an operator, `obj`, `true`, and so on.
    Keyword(&'a [u8]),
    /// The end of the data.
    Eof,
}

/// Whether real numbers remember their original text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NumberText {
    Keep,
    Drop,
}

/// Reads tokens from a byte slice.
#[derive(Debug, Clone)]
pub struct Lexer<'a> {
    data: &'a [u8],
    position: usize,
    number_text: NumberText,
    unclosed: u8,
}

impl<'a> Lexer<'a> {
    /// Starts reading `data` at `position`.
    #[must_use]
    pub const fn new(data: &'a [u8], position: usize) -> Self {
        Self {
            data,
            position,
            number_text: NumberText::Keep,
            unclosed: 0,
        }
    }

    /// Starts reading a content stream, whose numbers need not keep their text.
    pub(crate) const fn for_content(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
            number_text: NumberText::Drop,
            unclosed: 0,
        }
    }

    /// Returns the offset of the next byte to read.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.position
    }

    /// Moves to another offset.
    pub const fn seek(&mut self, position: usize) {
        self.position = position;
    }

    /// Returns the data being read.
    #[must_use]
    pub const fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Returns the byte at the current offset without reading it.
    #[must_use]
    pub fn peek(&self) -> Option<u8> {
        self.data.get(self.position).copied()
    }

    /// Skips white space and comments.
    pub fn skip_whitespace(&mut self) {
        while let Some(byte) = self.peek() {
            if byte == b'%' {
                while self.peek().is_some_and(|b| b != b'\n' && b != b'\r') {
                    self.position += 1;
                }
            } else if is_whitespace(byte) {
                self.position += 1;
            } else {
                break;
            }
        }
    }

    /// Reads the next token, skipping bytes that cannot start one.
    pub fn next_token(&mut self) -> Token<'a> {
        loop {
            self.skip_whitespace();
            let Some(byte) = self.peek() else {
                return Token::Eof;
            };
            let doubled = self.data.get(self.position + 1) == Some(&byte);
            let single = match byte {
                b'0'..=b'9' | b'+' | b'-' | b'.' => return self.number(),
                b'/' => return Token::Name(self.name()),
                b'(' => return Token::String(self.literal_string()),
                b'<' if doubled => {
                    self.position += 2;
                    return Token::DictOpen;
                }
                b'<' => return Token::String(self.hex_string()),
                b'>' if doubled => {
                    self.position += 2;
                    return Token::DictClose;
                }
                b'>' | b')' => {
                    self.position += 1;
                    continue;
                }
                b'[' => Token::ArrayOpen,
                b']' => Token::ArrayClose,
                b'{' => Token::BraceOpen,
                b'}' => Token::BraceClose,
                _ => return Token::Keyword(self.word()),
            };
            self.position += 1;
            return single;
        }
    }

    /// Reads a run of digits that fits in 32 bits, or nothing.
    pub(crate) fn digits(&mut self) -> Option<u32> {
        let start = self.position;
        let mut value = 0u32;
        while let Some(byte @ b'0'..=b'9') = self.peek() {
            value = value.checked_mul(10)?.checked_add(u32::from(byte - b'0'))?;
            self.position += 1;
        }
        (self.position > start).then_some(value)
    }

    fn word(&mut self) -> &'a [u8] {
        let start = self.position;
        while self.peek().is_some_and(is_regular) {
            self.position += 1;
        }
        &self.data[start..self.position]
    }

    fn number(&mut self) -> Token<'a> {
        let start = self.position;
        while matches!(self.peek(), Some(b'0'..=b'9' | b'+' | b'-' | b'.')) {
            self.position += 1;
        }
        self.skip_exponent();
        let text = &self.data[start..self.position];
        if let Some(value) = parse_int(text) {
            return Token::Int(value);
        }
        if is_decimal(text) {
            let text = std::str::from_utf8(text).unwrap_or_default();
            // Rust reads "4." and ".5", and a decimal without an exponent never fails.
            let value: f64 = text.parse().unwrap_or(0.0);
            return Token::Real(match self.number_text {
                NumberText::Keep => Real::with_text(value, text),
                NumberText::Drop => Real::new(value),
            });
        }
        let value = parse_real_lenient(text)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0);
        // Malformed text is not kept, so saving repairs it.
        if value.fract() == 0.0 && value.abs() < 1e15 && !text.contains(&b'.') {
            Token::Int(value as i64)
        } else {
            Token::Real(Real::new(value))
        }
    }

    /// PDF has no exponents, but some writers use them: `1e-5`.
    fn skip_exponent(&mut self) {
        if !matches!(self.peek(), Some(b'e' | b'E')) {
            return;
        }
        let mut end = self.position + 1;
        if matches!(self.data.get(end), Some(b'+' | b'-')) {
            end += 1;
        }
        let digits_start = end;
        while self.data.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        let ends_word = !self.data.get(end).copied().is_some_and(is_regular);
        if end > digits_start && ends_word {
            self.position = end;
        }
    }

    fn name(&mut self) -> Name {
        self.position += 1;
        let word = self.word();
        if !word.contains(&b'#') {
            return Name::new(word);
        }
        let mut bytes = Vec::with_capacity(word.len());
        let mut at = 0;
        while let Some(byte) = word.get(at) {
            let escape = (*byte == b'#')
                .then(|| {
                    Some((
                        hex_digit(*word.get(at + 1)?)?,
                        hex_digit(*word.get(at + 2)?)?,
                    ))
                })
                .flatten();
            if let Some((high, low)) = escape {
                bytes.push(high << 4 | low);
                at += 3;
            } else {
                bytes.push(*byte);
                at += 1;
            }
        }
        Name::new(bytes)
    }

    fn literal_string(&mut self) -> PdfString {
        let start = self.position + 1;
        let mut scanned = scan_literal(self.data, start);
        if !scanned.closed && self.unclosed < MAX_UNCLOSED_STRINGS {
            // Without a closing parenthesis, end at the line or dictionary end so that the
            // objects after it survive.
            self.unclosed += 1;
            let rest = self.data.get(start..).unwrap_or_default();
            let length = rest
                .iter()
                .enumerate()
                .position(|(at, byte)| {
                    matches!(byte, b'\r' | b'\n') || rest[at..].starts_with(b">>")
                })
                .unwrap_or(rest.len());
            scanned = scan_literal(&self.data[..start + length], start);
        }
        self.position = scanned.end;
        PdfString::new(scanned.bytes)
    }

    fn hex_string(&mut self) -> PdfString {
        self.position += 1;
        let mut bytes = Vec::new();
        let mut high = None;
        while let Some(byte) = self.peek() {
            self.position += 1;
            if byte == b'>' {
                break;
            }
            // Anything that is not a hexadecimal digit is skipped.
            let Some(digit) = hex_digit(byte) else {
                continue;
            };
            high = match high {
                None => Some(digit),
                Some(first) => {
                    bytes.push(first << 4 | digit);
                    None
                }
            };
        }
        if let Some(first) = high {
            bytes.push(first << 4);
        }
        PdfString::new_hex(bytes)
    }
}

struct ScannedString {
    bytes: Vec<u8>,
    end: usize,
    closed: bool,
}

/// Reads a string in parentheses, starting just past the opening one.
fn scan_literal(data: &[u8], start: usize) -> ScannedString {
    let mut bytes = Vec::new();
    let mut at = start;
    let mut depth = 1usize;
    while let Some(&byte) = data.get(at) {
        at += 1;
        match byte {
            b'(' => {
                depth += 1;
                bytes.push(byte);
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return ScannedString {
                        bytes,
                        end: at,
                        closed: true,
                    };
                }
                bytes.push(byte);
            }
            b'\r' => {
                // Every line ending reads as one line feed.
                at += usize::from(data.get(at) == Some(&b'\n'));
                bytes.push(b'\n');
            }
            b'\\' => {
                let Some(&escaped) = data.get(at) else {
                    break;
                };
                at += 1;
                match escaped {
                    b'n' => bytes.push(b'\n'),
                    b'r' => bytes.push(b'\r'),
                    b't' => bytes.push(b'\t'),
                    b'b' => bytes.push(0x08),
                    b'f' => bytes.push(0x0C),
                    b'\n' => {}
                    b'\r' => at += usize::from(data.get(at) == Some(&b'\n')),
                    b'0'..=b'7' => {
                        let mut value = u16::from(escaped - b'0');
                        for _ in 0..2 {
                            let Some(digit @ b'0'..=b'7') = data.get(at) else {
                                break;
                            };
                            value = value * 8 + u16::from(digit - b'0');
                            at += 1;
                        }
                        // Overflow above 0o377 is ignored, as the standard says.
                        bytes.push((value & 0xFF) as u8);
                    }
                    other => bytes.push(other),
                }
            }
            _ => bytes.push(byte),
        }
    }
    ScannedString {
        bytes,
        end: at.min(data.len()),
        closed: false,
    }
}

pub(crate) const fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Reads `[+-]digits`, or returns `None` for anything else or on overflow.
fn parse_int(text: &[u8]) -> Option<i64> {
    let (negative, digits) = match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    };
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0i64, |value, byte| {
        if !byte.is_ascii_digit() {
            return None;
        }
        let digit = i64::from(byte - b'0');
        let scaled = value.checked_mul(10)?;
        if negative {
            scaled.checked_sub(digit)
        } else {
            scaled.checked_add(digit)
        }
    })
}

/// Returns whether `text` is a real number as the standard writes it.
fn is_decimal(text: &[u8]) -> bool {
    let unsigned = match text {
        [b'+' | b'-', rest @ ..] => rest,
        _ => text,
    };
    let points = unsigned.iter().filter(|byte| **byte == b'.').count();
    points <= 1
        && unsigned.len() > points
        && unsigned
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b'.')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(data: &[u8]) -> Vec<Token<'_>> {
        let mut lexer = Lexer::new(data, 0);
        let mut all = Vec::new();
        loop {
            match lexer.next_token() {
                Token::Eof => return all,
                token => all.push(token),
            }
        }
    }

    #[test]
    fn numbers_in_every_form() {
        assert_eq!(
            tokens(b"12 -7 +3"),
            [Token::Int(12), Token::Int(-7), Token::Int(3)]
        );
        let found = tokens(b"4.50");
        let Token::Real(real) = &found[0] else {
            panic!("4.50 is a real number");
        };
        assert_eq!((real.value(), real.text()), (4.5, Some("4.50")));
        assert_eq!(
            tokens(b". -")[..],
            [Token::Real(Real::new(0.0)), Token::Int(0)]
        );
        // An operator may touch the number before it.
        assert_eq!(tokens(b"5w"), [Token::Int(5), Token::Keyword(b"w")]);
        // Too large for 64 bits.
        assert!(matches!(tokens(b"99999999999999999999")[0], Token::Real(_)));
    }

    #[test]
    fn strings_with_escapes_nesting_and_line_ends() {
        let found = tokens(b"(a\\(b\\051(c)\\\r\nd\\53\r\ne\\q)");
        let Token::String(text) = &found[0] else {
            panic!("a string");
        };
        assert_eq!(text.as_bytes(), b"a(b)(c)d+\neq");
        let found = tokens(b"<4 1z4>");
        let Token::String(text) = &found[0] else {
            panic!("a string");
        };
        assert_eq!(text.as_bytes(), b"A@");
    }

    #[test]
    fn unclosed_string_ends_at_its_line() {
        let found = tokens(b"(abc\n/Next (def >> 5");
        assert_eq!(found[0], Token::String(PdfString::new("abc")));
        assert_eq!(found[1], Token::Name(Name::new("Next")));
        assert_eq!(found[2], Token::String(PdfString::new("def ")));
        assert_eq!(found[3], Token::DictClose);
    }

    #[test]
    fn names_with_good_and_bad_escapes() {
        assert_eq!(
            tokens(b"/A#20B /C#G1 / /D#2"),
            [
                Token::Name(Name::new("A B")),
                Token::Name(Name::new("C#G1")),
                Token::Name(Name::new("")),
                Token::Name(Name::new("D#2")),
            ]
        );
    }

    #[test]
    fn stray_delimiters_are_skipped() {
        assert_eq!(tokens(b") > true % end\n)"), [Token::Keyword(b"true")]);
    }
}
