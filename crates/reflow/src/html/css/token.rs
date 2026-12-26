//! Splitting style sheets into tokens (CSS Syntax Module Level 3).

/// Highest Unicode scalar value accepted in `unicode-range`.
const MAX_CODE_POINT: u32 = 0x10_FFFF;

/// A token. Names keep their case; compare them with [`str::eq_ignore_ascii_case`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Token {
    Ident(Box<str>),
    /// A function name; its arguments follow, up to the matching [`Token::Close`].
    Function(Box<str>),
    AtKeyword(Box<str>),
    Hash(Box<str>),
    String(Box<str>),
    Url(Box<str>),
    Number(f32),
    /// 100 stands for 100%.
    Percent(f32),
    Dimension(f32, Box<str>),
    /// An inclusive `<urange>` (`U+start-end` or `U+prefix??`) inside a `unicode-range` value.
    UnicodeRange(u32, u32),
    Delim(char),
    Whitespace,
    Colon,
    Semicolon,
    Comma,
    /// One of `(`, `[`, and `{`.
    Open(char),
    /// One of `)`, `]`, and `}`.
    Close(char),
    /// A string or address that breaks the rules; it makes its declaration invalid.
    Bad,
}

impl Token {
    /// Whether this is the given keyword, in any case.
    pub(crate) fn is_ident(&self, name: &str) -> bool {
        matches!(self, Self::Ident(ident) if ident.eq_ignore_ascii_case(name))
    }
}

pub(crate) fn tokenize(text: &str) -> Vec<Token> {
    let mut lexer = Lexer {
        text,
        at: 0,
        saw_unicode_range_ident: false,
        in_unicode_range: false,
    };
    let mut tokens = Vec::new();
    while let Some(token) = lexer.next_token() {
        let is_repeated_space =
            token == Token::Whitespace && tokens.last() == Some(&Token::Whitespace);
        if !is_repeated_space {
            tokens.push(token);
        }
    }
    tokens
}

/// Returns `tokens` without the spaces at both ends.
pub(crate) fn trim(mut tokens: &[Token]) -> &[Token] {
    while let [Token::Whitespace, rest @ ..] = tokens {
        tokens = rest;
    }
    while let [rest @ .., Token::Whitespace] = tokens {
        tokens = rest;
    }
    tokens
}

/// Returns the position of the token that closes the block or function that starts at `open`, or
/// the end of the tokens if it is never closed.
pub(crate) fn matching_close(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0_usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token {
            Token::Open(_) | Token::Function(_) => depth += 1,
            Token::Close(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return index;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// Splits tokens at the separators that are not inside a block or function, and trims the parts.
pub(crate) fn split_at_top(
    tokens: &[Token],
    is_separator: impl Fn(&Token) -> bool,
) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Open(_) | Token::Function(_) => depth += 1,
            Token::Close(_) => depth = depth.saturating_sub(1),
            token if depth == 0 && is_separator(token) => {
                parts.push(trim(&tokens[start..index]));
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(trim(&tokens[start..]));
    parts
}

pub(crate) fn split_commas(tokens: &[Token]) -> Vec<&[Token]> {
    split_at_top(tokens, |token| *token == Token::Comma)
}

/// Splits tokens at spaces into the components of a value.
pub(crate) fn split_spaces(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = split_at_top(tokens, |token| *token == Token::Whitespace);
    parts.retain(|part| !part.is_empty());
    parts
}

/// Returns the name in lower case and the arguments, if `tokens` are exactly one function.
pub(crate) fn as_function(tokens: &[Token]) -> Option<(String, &[Token])> {
    let Some(Token::Function(name)) = tokens.first() else {
        return None;
    };
    let close = matching_close(tokens, 0);
    (close + 1 >= tokens.len()).then(|| {
        let end = close.min(tokens.len());
        (name.to_ascii_lowercase(), trim(&tokens[1..end]))
    })
}

struct Lexer<'src> {
    text: &'src str,
    /// Always on a character boundary.
    at: usize,
    saw_unicode_range_ident: bool,
    in_unicode_range: bool,
}

const fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c as u32 >= 0x80
}

const fn is_name(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '-'
}

const fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')
}

impl<'src> Lexer<'src> {
    fn rest(&self) -> &'src str {
        &self.text[self.at..]
    }

    fn peek(&self, ahead: usize) -> Option<char> {
        self.rest().chars().nth(ahead)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.rest().chars().next()?;
        self.at += c.len_utf8();
        Some(c)
    }

    fn skip_while(&mut self, matches: impl Fn(char) -> bool) {
        let rest = self.rest();
        self.at += rest.find(|c| !matches(c)).unwrap_or(rest.len());
    }

    fn next_token(&mut self) -> Option<Token> {
        while self.rest().starts_with("/*") {
            let rest = self.rest();
            self.at += rest[2..].find("*/").map_or(rest.len(), |end| end + 4);
        }
        let c = self.peek(0)?;
        if is_space(c) {
            self.skip_while(is_space);
            return Some(Token::Whitespace);
        }
        if self.in_unicode_range && matches!(c, 'U' | 'u') && self.peek(1) == Some('+') {
            return Some(self.unicode_range());
        }
        if self.starts_number() {
            self.saw_unicode_range_ident = false;
            return Some(self.number());
        }
        if self.starts_ident(0) {
            let tok = self.ident_like();
            self.saw_unicode_range_ident = !self.in_unicode_range && tok.is_ident("unicode-range");
            return Some(tok);
        }
        self.bump();
        let tok = match c {
            '"' | '\'' => self.string(c),
            '#' if self.peek(0).is_some_and(|c| is_name(c) || c == '\\') => {
                Token::Hash(self.name().into())
            }
            '@' if self.starts_ident(0) => Token::AtKeyword(self.name().into()),
            ':' => {
                if self.saw_unicode_range_ident {
                    self.in_unicode_range = true;
                }
                Token::Colon
            }
            ';' => {
                self.in_unicode_range = false;
                Token::Semicolon
            }
            ',' => Token::Comma,
            '(' | '[' | '{' => {
                if c == '{' {
                    self.in_unicode_range = false;
                }
                Token::Open(c)
            }
            ')' | ']' | '}' => {
                if c == '}' {
                    self.in_unicode_range = false;
                }
                Token::Close(c)
            }
            '<' if self.rest().starts_with("!--") => {
                self.at += 3;
                return Some(Token::Whitespace);
            }
            '-' if self.rest().starts_with("->") => {
                self.at += 2;
                return Some(Token::Whitespace);
            }
            _ => Token::Delim(c),
        };
        self.saw_unicode_range_ident = false;
        Some(tok)
    }

    /// Reads a `<urange>` after `U+` / `u+` per CSS Fonts Module Level 4 section 4.5.
    fn unicode_range(&mut self) -> Token {
        self.at += 2;
        let hex_start = self.at;
        while self.at - hex_start < 6 && self.peek(0).is_some_and(|c| c.is_ascii_hexdigit()) {
            self.at += 1;
        }
        let hex1 = &self.text[hex_start..self.at];
        let mut wildcards = 0_usize;
        while hex1.len() + wildcards < 6 && self.peek(0) == Some('?') {
            self.at += 1;
            wildcards += 1;
        }
        // Reject trailing extra hex digits or `?` beyond 6 positions.
        if self
            .peek(0)
            .is_some_and(|c| c.is_ascii_hexdigit() || c == '?')
        {
            self.skip_while(|c| c.is_ascii_hexdigit() || c == '?' || c == '-');
            return Token::Bad;
        }
        if wildcards > 0 {
            if self.peek(0) == Some('-') {
                self.skip_while(|c| c.is_ascii_hexdigit() || c == '?' || c == '-');
                return Token::Bad;
            }
            let base = if hex1.is_empty() {
                0
            } else {
                let Ok(v) = u32::from_str_radix(hex1, 16) else {
                    return Token::Bad;
                };
                v
            };
            let shift = (wildcards as u32) * 4;
            let low = base << shift;
            let high = low | ((1_u32 << shift) - 1);
            if low > MAX_CODE_POINT {
                return Token::Bad;
            }
            return Token::UnicodeRange(low, high.min(MAX_CODE_POINT));
        }
        if hex1.is_empty() {
            return Token::Bad;
        }
        let Ok(start) = u32::from_str_radix(hex1, 16) else {
            return Token::Bad;
        };
        let end = if self.peek(0) == Some('-')
            && self.peek(1).is_some_and(|c| c.is_ascii_hexdigit())
        {
            self.at += 1;
            let end_start = self.at;
            while self.at - end_start < 6 && self.peek(0).is_some_and(|c| c.is_ascii_hexdigit()) {
                self.at += 1;
            }
            if self
                .peek(0)
                .is_some_and(|c| c.is_ascii_hexdigit() || c == '?')
            {
                self.skip_while(|c| c.is_ascii_hexdigit() || c == '?');
                return Token::Bad;
            }
            let Ok(v) = u32::from_str_radix(&self.text[end_start..self.at], 16) else {
                return Token::Bad;
            };
            v
        } else {
            start
        };
        if start > end || end > MAX_CODE_POINT {
            return Token::Bad;
        }
        Token::UnicodeRange(start, end)
    }

    fn starts_number(&self) -> bool {
        let mut chars = self.rest().chars();
        let mut c = chars.next();
        if matches!(c, Some('+' | '-')) {
            c = chars.next();
        }
        match c {
            Some('.') => chars.next().is_some_and(|c| c.is_ascii_digit()),
            Some(c) => c.is_ascii_digit(),
            None => false,
        }
    }

    fn starts_ident(&self, ahead: usize) -> bool {
        let is_escape = |at| {
            self.peek(at) == Some('\\') && self.peek(at + 1).is_some_and(|c| !matches!(c, '\n'))
        };
        match self.peek(ahead) {
            Some('-') => {
                self.peek(ahead + 1)
                    .is_some_and(|c| is_name_start(c) || c == '-')
                    || is_escape(ahead + 1)
            }
            Some(c) if is_name_start(c) => true,
            _ => is_escape(ahead),
        }
    }

    fn number(&mut self) -> Token {
        let start = self.at;
        if matches!(self.peek(0), Some('+' | '-')) {
            self.at += 1;
        }
        self.skip_while(|c| c.is_ascii_digit());
        if self.peek(0) == Some('.') && self.peek(1).is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
            self.skip_while(|c| c.is_ascii_digit());
        }
        if matches!(self.peek(0), Some('e' | 'E')) {
            let signed = matches!(self.peek(1), Some('+' | '-'));
            let digit = self.peek(if signed { 2 } else { 1 });
            if digit.is_some_and(|c| c.is_ascii_digit()) {
                self.at += if signed { 2 } else { 1 };
                self.skip_while(|c| c.is_ascii_digit());
            }
        }
        // Numbers too large for the type become infinite; no layout can use them.
        let value: f32 = self.text[start..self.at].parse().unwrap_or(0.0);
        let value = value.clamp(-1e9, 1e9);
        if self.peek(0) == Some('%') {
            self.at += 1;
            Token::Percent(value)
        } else if self.starts_ident(0) {
            Token::Dimension(value, self.name().to_ascii_lowercase().into())
        } else {
            Token::Number(value)
        }
    }

    fn name(&mut self) -> String {
        let mut name = String::new();
        while let Some(c) = self.peek(0) {
            if is_name(c) {
                name.push(c);
                self.bump();
            } else if c == '\\' && self.peek(1) != Some('\n') {
                self.bump();
                name.push(self.escape());
            } else {
                break;
            }
        }
        name
    }

    /// Reads the rest of an escape after its backslash.
    fn escape(&mut self) -> char {
        let digits = self
            .rest()
            .bytes()
            .take(6)
            .take_while(u8::is_ascii_hexdigit)
            .count();
        if digits == 0 {
            return self.bump().unwrap_or('\u{fffd}');
        }
        let code = u32::from_str_radix(&self.rest()[..digits], 16).unwrap_or(0);
        self.at += digits;
        if self.rest().starts_with("\r\n") {
            self.at += 2;
        } else if self.peek(0).is_some_and(is_space) {
            self.at += 1;
        }
        char::from_u32(code)
            .filter(|&c| c != '\0')
            .unwrap_or('\u{fffd}')
    }

    fn string(&mut self, quote: char) -> Token {
        let mut value = String::new();
        while let Some(c) = self.peek(0) {
            if c == '\n' {
                return Token::Bad;
            }
            self.bump();
            if c == quote {
                break;
            }
            if c != '\\' {
                value.push(c);
            } else if self.rest().starts_with("\r\n") {
                self.at += 2;
            } else if self.peek(0) == Some('\n') {
                self.at += 1;
            } else if self.peek(0).is_some() {
                value.push(self.escape());
            }
        }
        Token::String(value.into())
    }

    fn ident_like(&mut self) -> Token {
        let name = self.name();
        if self.peek(0) != Some('(') {
            return Token::Ident(name.into());
        }
        self.at += 1;
        if !name.eq_ignore_ascii_case("url") {
            return Token::Function(name.into());
        }
        self.skip_while(is_space);
        if let Some(quote @ ('"' | '\'')) = self.peek(0) {
            self.bump();
            let Token::String(value) = self.string(quote) else {
                return Token::Bad;
            };
            self.skip_while(|c| c != ')');
            self.bump();
            return Token::Url(value);
        }
        let mut value = String::new();
        while let Some(c) = self.bump() {
            match c {
                ')' => return Token::Url(value.trim_end_matches(is_space).into()),
                '\\' => value.push(self.escape()),
                _ => value.push(c),
            }
        }
        Token::Url(value.trim_end_matches(is_space).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_units() {
        assert_eq!(
            tokenize("1.5em -3 50% +.5e1px 1e"),
            [
                Token::Dimension(1.5, "em".into()),
                Token::Whitespace,
                Token::Number(-3.0),
                Token::Whitespace,
                Token::Percent(50.0),
                Token::Whitespace,
                Token::Dimension(5.0, "px".into()),
                Token::Whitespace,
                Token::Dimension(1.0, "e".into()),
            ]
        );
    }

    #[test]
    fn unicode_ranges_tokenize_only_in_descriptor_values() {
        assert_eq!(
            tokenize("unicode-range: U+4E00-9FFF, u+00??, U+26; u+a {}"),
            [
                Token::Ident("unicode-range".into()),
                Token::Colon,
                Token::Whitespace,
                Token::UnicodeRange(0x4E00, 0x9FFF),
                Token::Comma,
                Token::Whitespace,
                Token::UnicodeRange(0x0000, 0x00FF),
                Token::Comma,
                Token::Whitespace,
                Token::UnicodeRange(0x0026, 0x0026),
                Token::Semicolon,
                Token::Whitespace,
                Token::Ident("u".into()),
                Token::Delim('+'),
                Token::Ident("a".into()),
                Token::Whitespace,
                Token::Open('{'),
                Token::Close('}'),
            ]
        );
    }

    #[test]
    fn names_strings_and_addresses() {
        assert_eq!(
            tokenize(r#"-epub-x /* c */"a\"b\41 c"url( a.png )url("b c")#x9"#),
            [
                Token::Ident("-epub-x".into()),
                Token::Whitespace,
                Token::String("a\"bAc".into()),
                Token::Url("a.png".into()),
                Token::Url("b c".into()),
                Token::Hash("x9".into()),
            ]
        );
    }

    #[test]
    fn unfinished_input_does_not_panic() {
        for text in [
            "\"abc", "/* x", "url(", "\\", "a\\", "@", "#", "1e+", "-", "url('a",
        ] {
            let _ = tokenize(text);
        }
        assert_eq!(matching_close(&tokenize("a(b(c)"), 0), 4);
    }

    #[test]
    fn values_split_outside_functions() {
        let tokens = tokenize("rgb(1, 2, 3) , b");
        assert_eq!(split_commas(&tokens).len(), 2);
        let (name, arguments) = as_function(split_commas(&tokens)[0]).expect("a function");
        assert_eq!(name, "rgb");
        assert_eq!(split_commas(arguments).len(), 3);
    }
}
