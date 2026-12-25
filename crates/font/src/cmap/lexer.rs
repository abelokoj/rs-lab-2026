//! Splits `PostScript` text into tokens. `CMap` files and Type 1 fonts share it.
//!
//! It never fails: damaged strings end where they stop making sense, and stray closing brackets
//! are skipped.

use std::str;

/// One `PostScript` token.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Token<'a> {
    /// A literal name, without its slash.
    Name(&'a [u8]),
    /// An operator, or one of `[`, `]`, `{`, `}`, `<<` and `>>`.
    Word(&'a [u8]),
    /// A whole number, also in radix form such as `16#FF`.
    Int(i64),
    /// A number with a fraction or an exponent.
    Real(f64),
    /// The bytes of a `(literal)` or `<hexadecimal>` string.
    Str(Vec<u8>),
}

/// Reads tokens from a byte slice.
#[derive(Clone, Debug)]
pub(crate) struct Lexer<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Lexer<'a> {
    pub(crate) const fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    /// Returns the offset of the next unread byte.
    pub(crate) const fn offset(&self) -> usize {
        self.position
    }

    /// Goes back to an offset that [`Self::offset`] returned.
    pub(crate) const fn seek(&mut self, position: usize) {
        self.position = position;
    }

    /// Takes the next `count` raw bytes, or as many as are left.
    pub(crate) fn take_bytes(&mut self, count: usize) -> &'a [u8] {
        let rest = self.data.get(self.position..).unwrap_or_default();
        let bytes = rest.get(..count).unwrap_or(rest);
        self.position += bytes.len();
        bytes
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.position).copied()
    }

    fn take_while(&mut self, keep: impl Fn(u8) -> bool) -> &'a [u8] {
        let rest = self.data.get(self.position..).unwrap_or_default();
        let count = rest.iter().position(|&b| !keep(b)).unwrap_or(rest.len());
        self.take_bytes(count)
    }

    /// Reads a literal string whose opening parenthesis was just read.
    fn literal_string(&mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut depth = 1_usize;
        while let Some(byte) = self.peek() {
            self.position += 1;
            match byte {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                b'\\' => {
                    bytes.extend(self.escape());
                    continue;
                }
                _ => {}
            }
            bytes.push(byte);
        }
        bytes
    }

    /// Reads the part of an escape sequence after its backslash.
    fn escape(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.position += 1;
        match byte {
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'b' => Some(8),
            b'f' => Some(12),
            b'\n' => None,
            b'\r' => {
                if self.peek() == Some(b'\n') {
                    self.position += 1;
                }
                None
            }
            b'0'..=b'7' => {
                let mut value = byte - b'0';
                for _ in 0..2 {
                    let Some(digit @ b'0'..=b'7') = self.peek() else {
                        break;
                    };
                    self.position += 1;
                    value = value.wrapping_mul(8).wrapping_add(digit - b'0');
                }
                Some(value)
            }
            other => Some(other),
        }
    }

    /// Reads a hexadecimal string whose opening bracket was just read.
    fn hex_string(&mut self) -> Vec<u8> {
        let digits: Vec<u8> = self
            .take_while(|b| b.is_ascii_hexdigit() || is_space(b))
            .iter()
            .filter_map(|&b| hex_value(b))
            .collect();
        if self.peek() == Some(b'>') {
            self.position += 1;
        }
        join_hex(&digits)
    }
}

impl<'a> Iterator for Lexer<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        loop {
            self.take_while(is_space);
            let start = self.position;
            let byte = self.peek()?;
            match byte {
                b'%' => {
                    self.take_while(|b| b != b'\n' && b != b'\r');
                }
                b'/' => {
                    self.position += 1;
                    return Some(Token::Name(self.take_while(is_regular)));
                }
                b'(' => {
                    self.position += 1;
                    return Some(Token::Str(self.literal_string()));
                }
                b'<' if self.data.get(start + 1) == Some(&b'<') => {
                    return Some(Token::Word(self.take_bytes(2)));
                }
                b'<' => {
                    self.position += 1;
                    return Some(Token::Str(self.hex_string()));
                }
                b'>' if self.data.get(start + 1) == Some(&b'>') => {
                    return Some(Token::Word(self.take_bytes(2)));
                }
                b'>' | b')' => self.position += 1,
                b'[' | b']' | b'{' | b'}' => return Some(Token::Word(self.take_bytes(1))),
                _ => {
                    let word = self.take_while(is_regular);
                    return Some(number(word).unwrap_or(Token::Word(word)));
                }
            }
        }
    }
}

/// Returns whether `PostScript` treats `byte` as white space.
pub(crate) const fn is_space(byte: u8) -> bool {
    matches!(byte, 0 | b'\t' | b'\n' | 12 | b'\r' | b' ')
}

const fn is_regular(byte: u8) -> bool {
    !is_space(byte)
        && !matches!(
            byte,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
}

/// Returns the value of a hexadecimal digit.
pub(crate) const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Joins digit values into bytes. A missing last digit counts as zero.
pub(crate) fn join_hex(digits: &[u8]) -> Vec<u8> {
    digits
        .chunks(2)
        .map(|pair| match *pair {
            [high, low] => (high << 4) | low,
            [high] => high << 4,
            _ => 0,
        })
        .collect()
}

fn number(word: &[u8]) -> Option<Token<'static>> {
    if !matches!(word.first()?, b'0'..=b'9' | b'+' | b'-' | b'.')
        || !word.iter().any(u8::is_ascii_digit)
    {
        return None;
    }
    let text = str::from_utf8(word).ok()?;
    if let Ok(value) = text.parse() {
        return Some(Token::Int(value));
    }
    if let Some((radix, digits)) = text.split_once('#') {
        let radix = radix.parse().ok().filter(|r| (2..=36).contains(r))?;
        return i64::from_str_radix(digits, radix).ok().map(Token::Int);
    }
    text.parse().ok().map(Token::Real)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_kind_of_token() {
        let source = b"/Name 12 -3.5 8#101 (a\\(b\\051\\\nc) <4 1 4> [ {def} << >> -| % end\n/";
        let tokens: Vec<Token<'_>> = Lexer::new(source).collect();
        let expected = [
            Token::Name(b"Name"),
            Token::Int(12),
            Token::Real(-3.5),
            Token::Int(65),
            Token::Str(b"a(b)c".to_vec()),
            Token::Str(vec![0x41, 0x40]),
            Token::Word(b"["),
            Token::Word(b"{"),
            Token::Word(b"def"),
            Token::Word(b"}"),
            Token::Word(b"<<"),
            Token::Word(b">>"),
            Token::Word(b"-|"),
            Token::Name(b""),
        ];
        assert_eq!(tokens, expected);
    }

    #[test]
    fn damaged_text_ends_without_a_panic() {
        for source in [
            &b"(never (closed"[..],
            b"<41",
            b"<4x>",
            b"(\\",
            b">",
            b"1#5",
            b"99#1",
            b"-inf",
            b"\xff\xfe",
        ] {
            let count = Lexer::new(source).count();
            assert!(count <= source.len(), "{source:?}");
        }
    }

    #[test]
    fn raw_bytes_stop_at_the_end() {
        let mut lexer = Lexer::new(b"ab");
        assert_eq!(lexer.take_bytes(usize::MAX), b"ab");
        assert_eq!(lexer.next(), None);
    }
}
