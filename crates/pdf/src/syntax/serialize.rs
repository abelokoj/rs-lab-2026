//! Prints objects in PDF syntax.

use rupdf_core::number::format_real;

use super::lexer::is_regular;
use super::object::{Dict, Name, Object};
use super::string::PdfString;

/// Objects nested deeper than this print as null. Files cannot hold such objects anyway, because
/// readers have limits of their own.
pub(crate) const MAX_WRITE_DEPTH: usize = 512;

/// Column after which a pretty-printed array continues on a new line.
const WRAP_COLUMN: usize = 100;

/// How objects look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Style {
    /// Puts each dictionary entry on its own line.
    pub(crate) pretty: bool,
    /// Uses only printable ASCII characters.
    pub(crate) ascii: bool,
}

impl Style {
    pub(crate) const fn compact() -> Self {
        Self {
            pretty: false,
            ascii: false,
        }
    }
}

/// Appends `object` to `out`. A stream prints as its dictionary.
pub(crate) fn write_object(out: &mut Vec<u8>, object: &Object, style: &Style) {
    Printer::new(out, style).object(object, 0);
}

/// Appends `dict` to `out`.
pub(crate) fn write_dict(out: &mut Vec<u8>, dict: &Dict, style: &Style) {
    Printer::new(out, style).dict(dict, 0);
}

struct Printer<'a> {
    out: &'a mut Vec<u8>,
    style: &'a Style,
    line_start: usize,
}

impl<'a> Printer<'a> {
    fn new(out: &'a mut Vec<u8>, style: &'a Style) -> Self {
        let line_start = out.len();
        Self {
            out,
            style,
            line_start,
        }
    }

    fn object(&mut self, object: &Object, depth: usize) {
        match object {
            Object::Array(_) | Object::Dict(_) | Object::Stream(_) if depth >= MAX_WRITE_DEPTH => {
                self.word("null");
            }
            Object::Null => self.word("null"),
            Object::Bool(true) => self.word("true"),
            Object::Bool(false) => self.word("false"),
            Object::Int(value) => self.word(&value.to_string()),
            Object::Real(real) => match real.text() {
                Some(text) => self.word(text),
                None => {
                    let mut text = format_real(real.value());
                    if !text.contains('.') {
                        text.push_str(".0");
                    }
                    self.word(&text);
                }
            },
            Object::String(string) => self.string(string),
            Object::Name(name) => self.name(name),
            Object::Array(items) => self.array(items, depth + 1),
            Object::Dict(dict) => self.dict(dict, depth + 1),
            Object::Stream(stream) => self.dict(&stream.dict, depth + 1),
            Object::Reference(id) => {
                self.word(&id.to_string());
            }
        }
    }

    /// Writes a token of regular characters, apart from the one before it.
    fn word(&mut self, word: &str) {
        if self.out.last().copied().is_some_and(is_regular) {
            self.out.push(b' ');
        }
        self.out.extend_from_slice(word.as_bytes());
    }

    fn new_line(&mut self, indent: usize) {
        self.out.push(b'\n');
        self.line_start = self.out.len();
        self.out.extend(std::iter::repeat_n(b' ', indent * 2));
    }

    fn array(&mut self, items: &[Object], depth: usize) {
        self.out.push(b'[');
        for (at, item) in items.iter().enumerate() {
            if self.style.pretty && at > 0 {
                if self.out.len() - self.line_start > WRAP_COLUMN {
                    self.new_line(depth);
                } else {
                    self.out.push(b' ');
                }
            }
            self.object(item, depth);
        }
        self.out.push(b']');
    }

    fn dict(&mut self, dict: &Dict, depth: usize) {
        self.out.extend_from_slice(b"<<");
        for (key, value) in dict.iter() {
            if self.style.pretty {
                self.new_line(depth.max(1));
            }
            self.name(key);
            if self.style.pretty {
                self.out.push(b' ');
            }
            self.object(value, depth);
        }
        if self.style.pretty && !dict.is_empty() {
            self.new_line(depth.max(1) - 1);
        }
        self.out.extend_from_slice(b">>");
    }

    fn name(&mut self, name: &Name) {
        self.out.push(b'/');
        for &byte in name.as_bytes() {
            if byte.is_ascii_graphic() && is_regular(byte) && byte != b'#' {
                self.out.push(byte);
            } else {
                self.out.push(b'#');
                self.hex(byte);
            }
        }
        if name.as_bytes().is_empty() {
            // Otherwise the next token would become the name.
            self.out.push(b' ');
        }
    }

    fn string(&mut self, string: &PdfString) {
        let bytes = string.as_bytes();
        let plain_only = self.style.ascii || self.style.pretty;
        let unprintable = bytes
            .iter()
            .filter(|byte| !matches!(byte, b' '..=b'~'))
            .count();
        // An octal escape takes four characters, a hexadecimal pair two.
        if string.is_hex() || (plain_only && unprintable > bytes.len() / 3) {
            self.out.push(b'<');
            for &byte in bytes {
                self.hex(byte);
            }
            self.out.push(b'>');
            return;
        }
        self.out.push(b'(');
        for &byte in bytes {
            match byte {
                b'(' | b')' | b'\\' => self.out.extend_from_slice(&[b'\\', byte]),
                // A bare carriage return would read back as a line feed.
                b'\r' => self.out.extend_from_slice(b"\\r"),
                b'\n' if plain_only => self.out.extend_from_slice(b"\\n"),
                b' '..=b'~' => self.out.push(byte),
                _ if plain_only => {
                    let octal = [byte >> 6, byte >> 3 & 7, byte & 7].map(|digit| b'0' + digit);
                    self.out.push(b'\\');
                    self.out.extend_from_slice(&octal);
                }
                _ => self.out.push(byte),
            }
        }
        self.out.push(b')');
    }

    fn hex(&mut self, byte: u8) {
        const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
        self.out.push(DIGITS[usize::from(byte >> 4)]);
        self.out.push(DIGITS[usize::from(byte & 15)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parser::Parser;

    fn print(object: &Object, style: Style) -> Vec<u8> {
        let mut out = Vec::new();
        write_object(&mut out, object, &style);
        out
    }

    fn parse(text: &[u8]) -> Object {
        Parser::new(text, 0, 256).parse_object().expect("an object")
    }

    #[test]
    fn compact_output_uses_the_fewest_separators() {
        let text = b"<</A 1/B[1 0 R 2.50/C(x)true null]/D<41>/E<<>>>>";
        assert_eq!(print(&parse(text), Style::compact()), text);
    }

    #[test]
    fn everything_reads_back_the_same_in_every_style() {
        let all: Vec<u8> = (0..=255).collect();
        let mut dict = Dict::new();
        dict.insert(Name::new(&all), PdfString::new(&all).into());
        dict.set("Empty", vec![Object::name(""), Object::Int(1)]);
        dict.set("Hex", PdfString::new_hex(&all));
        dict.set("Text", PdfString::new("a (b) \\ c\r\n"));
        dict.set("Numbers", [0.1, -5.0, 1e-9].map(Object::from).to_vec());
        dict.set("Long", vec![Object::Int(123_456); 100]);
        let object = Object::from(dict);
        for pretty in [false, true] {
            for ascii in [false, true] {
                let text = print(&object, Style { pretty, ascii });
                assert_eq!(parse(&text), object, "pretty {pretty}, ascii {ascii}");
                assert!(!ascii || text.is_ascii());
            }
        }
    }

    #[test]
    fn endless_nesting_prints_and_drops() {
        let mut object = Object::Null;
        for _ in 0..2_000 {
            object = vec![object].into();
        }
        let text = print(&object, Style::compact());
        assert_eq!(text.len(), MAX_WRITE_DEPTH * 2 + 4);
    }
}
