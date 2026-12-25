//! Option strings from command lines, in three interchangeable syntaxes.
//!
//! - Comma-separated: `compress,level=9,title="Hello, ""world"""`
//! - Query string: `?compress=yes&level=9&title=Hello%2C%20world`
//! - JSON: `{"compress": true, "level": 9, "title": "Hello"}`
//!
//! # Examples
//!
//! ```
//! use rupdf_core::options::Options;
//!
//! # fn main() -> Result<(), rupdf_core::options::OptionError> {
//! let mut options = Options::parse("compress,resolution=150,colour=gray")?;
//! assert_eq!(options.take_bool("compress")?, Some(true));
//! assert_eq!(options.take_number("resolution")?, Some(150.0));
//! assert_eq!(options.take_string("color"), None);
//! assert_eq!(options.finish(), ["unknown option \"colour\"; did you mean \"color\"?"]);
//! # Ok(())
//! # }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

/// Longer names get no spelling suggestion, because comparing them is slow.
const MAX_SUGGESTION_LENGTH: usize = 64;

/// Named values that have not been used yet.
///
/// Take each option you know, then call [`Options::finish`] for warnings about the rest.
/// `Debug` output shows only names, because values can be passwords.
#[derive(Clone, Default)]
pub struct Options {
    values: BTreeMap<String, String>,
    known: BTreeSet<String>,
}

/// Why an option string or one of its values could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OptionError {
    /// The option string breaks the rules of its syntax.
    Syntax {
        /// Byte offset of the problem.
        position: usize,
        /// What should have been there.
        expected: &'static str,
    },
    /// An option has a value of the wrong kind.
    InvalidValue {
        /// Name of the option.
        name: String,
        /// The value it was given.
        value: String,
        /// What kind of value it needs.
        expected: &'static str,
    },
}

impl fmt::Display for OptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { position, expected } => {
                write!(f, "invalid options at byte {position}: expected {expected}")
            }
            Self::InvalidValue {
                name,
                value,
                expected,
            } => write!(f, "option {name:?} needs {expected}, not {value:?}"),
        }
    }
}

impl Error for OptionError {}

impl Options {
    /// Reads an option string in any of the three syntaxes.
    ///
    /// Text starting with `?` is a query string, text starting with `{` is JSON, and anything else
    /// is comma-separated. If a name is repeated, its last value counts. A JSON array of numbers
    /// becomes its numbers joined by commas, and a JSON `null` counts as not given.
    ///
    /// # Errors
    ///
    /// Returns [`OptionError::Syntax`] if the text is malformed. Nothing is guessed, since a
    /// misread option could, for example, save a file without its password.
    pub fn parse(text: &str) -> Result<Self, OptionError> {
        let values = if let Some(query) = text.strip_prefix('?') {
            parse_query(query)?
        } else if text.trim_start().starts_with('{') {
            JsonReader { text, position: 0 }.options()?
        } else {
            parse_comma_separated(text)?
        };
        Ok(Self {
            values,
            known: BTreeSet::new(),
        })
    }

    /// Returns the value of `name` without marking it as known. An option without a value gives `""`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    /// Removes the option `name` and returns it as a switch, or `None` if it was not given.
    ///
    /// `true`, `yes`, `on`, `enable`, `1`, and an empty value are true. `false`, `no`, `off`,
    /// `disable`, and `0` are false. Case does not matter.
    ///
    /// # Errors
    ///
    /// Returns [`OptionError::InvalidValue`] for any other value.
    pub fn take_bool(&mut self, name: &str) -> Result<Option<bool>, OptionError> {
        let Some(value) = self.take_string(name) else {
            return Ok(None);
        };
        match value.to_ascii_lowercase().as_str() {
            "" | "true" | "yes" | "on" | "enable" | "1" => Ok(Some(true)),
            "false" | "no" | "off" | "disable" | "0" => Ok(Some(false)),
            _ => Err(OptionError::InvalidValue {
                name: name.to_owned(),
                value,
                expected: "yes or no",
            }),
        }
    }

    /// Removes the option `name` and returns it as a finite number, or `None` if it was not given.
    ///
    /// # Errors
    ///
    /// Returns [`OptionError::InvalidValue`] if the value is not a number.
    pub fn take_number(&mut self, name: &str) -> Result<Option<f64>, OptionError> {
        let Some(value) = self.take_string(name) else {
            return Ok(None);
        };
        match value.parse::<f64>() {
            Ok(number) if number.is_finite() => Ok(Some(number)),
            _ => Err(OptionError::InvalidValue {
                name: name.to_owned(),
                value,
                expected: "a number",
            }),
        }
    }

    /// Removes the option `name` and returns its text, or `None` if it was not given.
    pub fn take_string(&mut self, name: &str) -> Option<String> {
        if !self.known.contains(name) {
            self.known.insert(name.to_owned());
        }
        self.values.remove(name)
    }

    /// Returns a warning for each option nobody took, with the most similar known name.
    ///
    /// The known names are those passed to the `take` methods, whether or not they were given.
    #[must_use]
    pub fn finish(self) -> Vec<String> {
        self.values
            .keys()
            .map(|name| match nearest(name, &self.known) {
                Some(known) => format!("unknown option {name:?}; did you mean {known:?}?"),
                None => format!("unknown option {name:?}"),
            })
            .collect()
    }
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("names", &self.values.keys())
            .field("known", &self.known)
            .finish_non_exhaustive()
    }
}

/// The known name that takes the fewest edits, unless half of the letters or more would change.
fn nearest<'known>(name: &str, known: &'known BTreeSet<String>) -> Option<&'known str> {
    let normalize = |text: &str| -> Vec<char> {
        text.chars()
            .map(|c| {
                if c == '_' {
                    '-'
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect()
    };
    if name.len() > MAX_SUGGESTION_LENGTH {
        return None;
    }
    let wanted = normalize(name);
    known
        .iter()
        .filter(|candidate| candidate.len() <= MAX_SUGGESTION_LENGTH)
        .filter_map(|candidate| {
            let letters = normalize(candidate);
            let distance = edit_distance(&wanted, &letters);
            (distance * 2 < wanted.len().max(letters.len())).then_some((distance, candidate))
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate.as_str())
}

/// Counts the insertions, deletions, and replacements that turn `a` into `b`.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, from) in a.iter().enumerate() {
        // `left` is the finished cell to the left, `diagonal` the one above it.
        let mut diagonal = i;
        let mut left = i + 1;
        for (cell, to) in row.iter_mut().skip(1).zip(b) {
            let above = *cell;
            left = (diagonal + usize::from(from != to))
                .min(above + 1)
                .min(left + 1);
            diagonal = above;
            *cell = left;
        }
        if let Some(first) = row.first_mut() {
            *first = i + 1;
        }
    }
    row.last().copied().unwrap_or(0)
}

const fn syntax_error(position: usize, expected: &'static str) -> OptionError {
    OptionError::Syntax { position, expected }
}

fn parse_comma_separated(text: &str) -> Result<BTreeMap<String, String>, OptionError> {
    let mut values = BTreeMap::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(values);
        }
        let name_end = rest.find([',', '=']).unwrap_or(rest.len());
        let position = text.len() - rest.len();
        let (name, after_name) = rest.split_at(name_end);
        let name = name.trim_end();
        let Some(after_equals) = after_name.strip_prefix('=') else {
            // An empty name here is only a stray comma.
            if !name.is_empty() {
                values.insert(name.to_owned(), String::new());
            }
            rest = after_name.strip_prefix(',').unwrap_or(after_name);
            continue;
        };
        if name.is_empty() {
            return Err(syntax_error(position, "an option name"));
        }
        let after_equals = after_equals.trim_start();
        let (value, after_value) = if let Some(quoted) = after_equals.strip_prefix('"') {
            let position = text.len() - quoted.len();
            let (value, after) =
                split_quoted(quoted).ok_or(syntax_error(position, "a closing quote"))?;
            (value, after.trim_start())
        } else {
            let end = after_equals.find(',').unwrap_or(after_equals.len());
            let (value, after) = after_equals.split_at(end);
            (value.trim_end().to_owned(), after)
        };
        rest = match after_value.strip_prefix(',') {
            Some(next) => next,
            None if after_value.is_empty() => after_value,
            None => return Err(syntax_error(text.len() - after_value.len(), "a comma")),
        };
        values.insert(name.to_owned(), value);
    }
}

/// Splits after the closing quote of text whose opening quote is already gone; `""` means `"`.
fn split_quoted(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut rest = text;
    loop {
        let (part, after) = rest.split_once('"')?;
        value.push_str(part);
        match after.strip_prefix('"') {
            Some(next) => {
                value.push('"');
                rest = next;
            }
            None => return Some((value, after)),
        }
    }
}

/// `query` is the text after the question mark, which is why positions are one higher.
fn parse_query(query: &str) -> Result<BTreeMap<String, String>, OptionError> {
    let mut values = BTreeMap::new();
    let mut position = 1;
    for pair in query.split('&') {
        if !pair.is_empty() {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            if name.is_empty() {
                return Err(syntax_error(position, "an option name"));
            }
            let value_position = position + name.len() + 1;
            values.insert(
                percent_decode(name, position)?,
                percent_decode(value, value_position)?,
            );
        }
        position += pair.len() + 1;
    }
    Ok(values)
}

fn percent_decode(text: &str, position: usize) -> Result<String, OptionError> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.bytes().enumerate();
    while let Some((offset, byte)) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let mut digit = || {
            let (_, byte) = bytes.next()?;
            char::from(byte).to_digit(16)
        };
        let (Some(high), Some(low)) = (digit(), digit()) else {
            return Err(syntax_error(
                position + offset,
                "two hexadecimal digits after %",
            ));
        };
        decoded.push((high * 16 + low) as u8);
    }
    String::from_utf8(decoded).map_err(|_| syntax_error(position, "UTF-8 text"))
}

/// Reads the subset of JSON that options use: one object of plain values.
struct JsonReader<'text> {
    text: &'text str,
    position: usize,
}

impl JsonReader<'_> {
    fn options(mut self) -> Result<BTreeMap<String, String>, OptionError> {
        let mut values = BTreeMap::new();
        self.expect('{', "an opening brace")?;
        if !self.accept('}') {
            loop {
                let name = self.string("an option name in quotes")?;
                self.expect(':', "a colon")?;
                match self.value()? {
                    Some(value) => values.insert(name, value),
                    None => values.remove(&name),
                };
                if self.accept('}') {
                    break;
                }
                self.expect(',', "a comma or closing brace")?;
            }
        }
        if self.peek().is_some() {
            return Err(self.error("nothing after the closing brace"));
        }
        Ok(values)
    }

    /// Reads a value as text; `None` stands for `null`.
    fn value(&mut self) -> Result<Option<String>, OptionError> {
        match self.peek() {
            Some('"') => self.string("a string").map(Some),
            Some('[') => {
                self.expect('[', "an array")?;
                let mut numbers = Vec::new();
                while !self.accept(']') {
                    if !numbers.is_empty() {
                        self.expect(',', "a comma or closing bracket")?;
                    }
                    numbers.push(self.number()?);
                }
                Ok(Some(numbers.join(",")))
            }
            Some('t' | 'f' | 'n') => {
                for word in ["true", "false", "null"] {
                    if self.rest().starts_with(word) {
                        self.position += word.len();
                        return Ok((word != "null").then(|| word.to_owned()));
                    }
                }
                Err(self.error("a value"))
            }
            _ => self.number().map(Some),
        }
    }

    fn number(&mut self) -> Result<String, OptionError> {
        self.skip_whitespace();
        let rest = self.rest();
        let end = rest
            .find(|c: char| !matches!(c, '0'..='9' | '+' | '-' | '.' | 'e' | 'E'))
            .unwrap_or(rest.len());
        let digits = rest[..end].to_owned();
        if digits.parse::<f64>().is_err() {
            return Err(self.error("a number, a string, true, false, or an array of numbers"));
        }
        self.position += end;
        Ok(digits)
    }

    fn string(&mut self, expected: &'static str) -> Result<String, OptionError> {
        self.expect('"', expected)?;
        let mut value = String::new();
        loop {
            match self.next_char() {
                Some('"') => return Ok(value),
                Some('\\') => value.push(self.escape()?),
                Some(c) => value.push(c),
                None => return Err(self.error("a closing quote")),
            }
        }
    }

    /// Reads the part of an escape after its backslash.
    fn escape(&mut self) -> Result<char, OptionError> {
        const EXPECTED: &str = "a valid escape after the backslash";
        match self.next_char() {
            Some(c @ ('"' | '\\' | '/')) => Ok(c),
            Some('b') => Ok('\u{8}'),
            Some('f') => Ok('\u{C}'),
            Some('n') => Ok('\n'),
            Some('r') => Ok('\r'),
            Some('t') => Ok('\t'),
            Some('u') => {
                let first = self.hex4()?;
                // Characters past U+FFFF are written as two escapes, a surrogate pair.
                let code = if (0xD800..0xDC00).contains(&first) {
                    if !self.rest().starts_with("\\u") {
                        return Err(self.error("the second half of a surrogate pair"));
                    }
                    self.position += 2;
                    let second = self.hex4()?;
                    if !(0xDC00..0xE000).contains(&second) {
                        return Err(self.error("the second half of a surrogate pair"));
                    }
                    0x1_0000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                } else {
                    first
                };
                char::from_u32(code).ok_or_else(|| self.error(EXPECTED))
            }
            _ => Err(self.error(EXPECTED)),
        }
    }

    fn hex4(&mut self) -> Result<u32, OptionError> {
        let mut code = 0;
        for _ in 0..4 {
            let digit = self.next_char().and_then(|c| c.to_digit(16));
            let digit = digit.ok_or_else(|| self.error("four hexadecimal digits"))?;
            code = code * 16 + digit;
        }
        Ok(code)
    }

    fn rest(&self) -> &str {
        self.text.get(self.position..).unwrap_or_default()
    }

    fn next_char(&mut self) -> Option<char> {
        let c = self.rest().chars().next()?;
        self.position += c.len_utf8();
        Some(c)
    }

    fn skip_whitespace(&mut self) {
        let rest = self.rest();
        self.position += rest.len() - rest.trim_start().len();
    }

    /// The next character that is not whitespace, without consuming it.
    fn peek(&mut self) -> Option<char> {
        self.skip_whitespace();
        self.rest().chars().next()
    }

    /// Consumes `wanted` if it comes next.
    fn accept(&mut self, wanted: char) -> bool {
        let found = self.peek() == Some(wanted);
        if found {
            self.position += wanted.len_utf8();
        }
        found
    }

    fn expect(&mut self, wanted: char, expected: &'static str) -> Result<(), OptionError> {
        if self.accept(wanted) {
            Ok(())
        } else {
            Err(self.error(expected))
        }
    }

    const fn error(&self, expected: &'static str) -> OptionError {
        syntax_error(self.position, expected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_syntaxes_mean_the_same() {
        let texts = [
            r#"compress,encrypt=aes-256,owner-password="Hello, ""world""!""#,
            "?compress&encrypt=aes-256&owner-password=Hello,%20%22world%22%21",
            r#" {"compress": true, "encrypt": "aes-256", "owner-password": "Hello, \"world\"!"} "#,
        ];
        for text in texts {
            let mut options = Options::parse(text).expect(text);
            assert_eq!(options.get("encrypt"), Some("aes-256"));
            assert_eq!(options.take_bool("compress"), Ok(Some(true)), "{text}");
            assert_eq!(options.take_string("encrypt").as_deref(), Some("aes-256"));
            assert_eq!(
                options.take_string("owner-password").as_deref(),
                Some("Hello, \"world\"!"),
                "{text}"
            );
            assert!(options.finish().is_empty());
        }
    }

    #[test]
    fn switches_accept_every_spelling() {
        let text = "a=true,b=yes,c=on,d=enable,e=1,f,g=,h=YES";
        let mut options = Options::parse(text).expect(text);
        for name in ["a", "b", "c", "d", "e", "f", "g", "h"] {
            assert_eq!(options.take_bool(name), Ok(Some(true)), "{name}");
        }
        let text = "a=false,b=no,c=off,d=disable,e=0";
        let mut options = Options::parse(text).expect(text);
        for name in ["a", "b", "c", "d", "e"] {
            assert_eq!(options.take_bool(name), Ok(Some(false)), "{name}");
        }
        assert_eq!(options.take_bool("missing"), Ok(None));
    }

    #[test]
    fn wrong_values_are_errors() {
        let mut options = Options::parse("a=maybe,b=wide,c=inf,d").expect("valid syntax");
        assert!(options.take_bool("a").is_err());
        assert!(options.take_number("b").is_err());
        assert!(options.take_number("c").is_err());
        assert!(options.take_number("d").is_err());
        let error = Options::parse("a=maybe")
            .and_then(|mut options| options.take_bool("a"))
            .expect_err("not a switch");
        assert_eq!(
            error.to_string(),
            r#"option "a" needs yes or no, not "maybe""#
        );
    }

    #[test]
    fn unknown_names_get_the_nearest_suggestion() {
        let mut options = Options::parse("compres,zzz,COLOR_SPACE=x").expect("valid syntax");
        for name in ["compress", "compress-fonts", "color-space"] {
            assert_eq!(options.take_string(name), None);
        }
        assert_eq!(
            options.finish(),
            [
                r#"unknown option "COLOR_SPACE"; did you mean "color-space"?"#,
                r#"unknown option "compres"; did you mean "compress"?"#,
                r#"unknown option "zzz""#,
            ]
        );
    }

    #[test]
    fn edit_distance_counts_changes() {
        let distance = |a: &str, b: &str| {
            let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
            edit_distance(&a, &b)
        };
        assert_eq!(distance("kitten", "sitting"), 3);
        assert_eq!(distance("", "abc"), 3);
        assert_eq!(distance("abc", ""), 3);
        assert_eq!(distance("same", "same"), 0);
    }

    #[test]
    fn json_covers_numbers_arrays_and_escapes() {
        let text = r#"{"n": -1.5e2, "list": [1, 2.5 ,3], "none": null, "s": "\u00e9\uD83D\uDE00\n", "off": false, "empty": []}"#;
        let mut options = Options::parse(text).expect(text);
        assert_eq!(options.take_number("n"), Ok(Some(-150.0)));
        assert_eq!(options.take_string("list").as_deref(), Some("1,2.5,3"));
        assert_eq!(options.take_string("none"), None);
        assert_eq!(options.take_string("s").as_deref(), Some("é😀\n"));
        assert_eq!(options.take_bool("off"), Ok(Some(false)));
        assert_eq!(options.take_string("empty").as_deref(), Some(""));
    }

    #[test]
    fn malformed_text_is_an_error() {
        let texts = [
            "=5",
            "a=\"open",
            "a=\"x\"y",
            "?a=%2",
            "?a=%zz",
            "?a=%FF",
            "?=1",
            "{",
            "{\"a\"}",
            "{\"a\":}",
            "{\"a\":1,}",
            "{\"a\":{}}",
            "{\"a\":[\"b\"]}",
            "{\"a\":1} x",
            "{\"a\":\"\\uD800\"}",
            "{\"a\":\"\\q\"}",
            "{\"a\":\"open",
        ];
        for text in texts {
            assert!(
                matches!(Options::parse(text), Err(OptionError::Syntax { .. })),
                "{text}"
            );
        }
    }

    #[test]
    fn stray_commas_spaces_and_repeats_are_fine() {
        let options = Options::parse(" , a = 1 ,, b , a=2,").expect("valid syntax");
        assert_eq!((options.get("a"), options.get("b")), (Some("2"), Some("")));
        assert!(Options::parse("").expect("empty").finish().is_empty());
        assert!(Options::parse("?").expect("empty").finish().is_empty());
        assert!(Options::parse("{}").expect("empty").finish().is_empty());
    }

    #[test]
    fn debug_output_hides_values() {
        let options = Options::parse("password=secret").expect("valid syntax");
        let text = format!("{options:?}");
        assert!(text.contains("password") && !text.contains("secret"));
    }
}
