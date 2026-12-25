//! Builds objects from tokens (ISO 32000-2, 7.3), carrying on after errors.

use super::lexer::{Lexer, Token, is_regular, is_whitespace};
use super::object::{Dict, MAX_OBJECT_NUMBER, ObjRef, Object};

/// Words that end an object even when its closing brackets are missing.
const STRUCTURE_WORDS: [&[u8]; 8] = [
    b"obj",
    b"endobj",
    b"stream",
    b"endstream",
    b"xref",
    b"trailer",
    b"startxref",
    b"EI",
];

/// Whether `1 0 R` is a reference or, as in content streams, two numbers and an operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum References {
    Allowed,
    Forbidden,
}

/// Reads objects from a byte slice.
#[derive(Debug, Clone)]
pub struct Parser<'a> {
    lexer: Lexer<'a>,
    max_depth: usize,
    references: References,
}

/// What came next in the data.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item<'a> {
    Value(Object),
    Keyword(&'a [u8]),
    ArrayClose,
    DictClose,
    Eof,
}

impl<'a> Parser<'a> {
    /// Starts reading objects at `position`; anything nested deeper than `max_depth` reads as
    /// null.
    #[must_use]
    pub const fn new(data: &'a [u8], position: usize, max_depth: usize) -> Self {
        Self {
            lexer: Lexer::new(data, position),
            max_depth,
            references: References::Allowed,
        }
    }

    pub(crate) const fn for_content(data: &'a [u8], max_depth: usize) -> Self {
        Self {
            lexer: Lexer::for_content(data),
            max_depth,
            references: References::Forbidden,
        }
    }

    /// Reads one object, or returns `None` if something else comes next.
    pub fn parse_object(&mut self) -> Option<Object> {
        match self.item() {
            Item::Value(object) => Some(object),
            _ => None,
        }
    }

    /// Returns the offset of the next byte to read.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.lexer.position()
    }

    pub(crate) const fn seek(&mut self, position: usize) {
        self.lexer.seek(position);
    }

    pub(crate) fn item(&mut self) -> Item<'a> {
        self.item_at(0)
    }

    fn item_at(&mut self, depth: usize) -> Item<'a> {
        loop {
            return match self.lexer.next_token() {
                Token::Int(value) => {
                    Item::Value(self.reference(value).unwrap_or(Object::Int(value)))
                }
                Token::Real(value) => Item::Value(Object::Real(value)),
                Token::String(value) => Item::Value(Object::String(value)),
                Token::Name(value) => Item::Value(Object::Name(value)),
                Token::ArrayOpen | Token::DictOpen if depth >= self.max_depth => {
                    self.skip_nested();
                    Item::Value(Object::Null)
                }
                Token::ArrayOpen => Item::Value(self.array(depth + 1)),
                Token::DictOpen => Item::Value(self.dict(depth + 1).into()),
                Token::ArrayClose => Item::ArrayClose,
                Token::DictClose => Item::DictClose,
                Token::BraceOpen | Token::BraceClose => continue,
                Token::Keyword(b"true") => Item::Value(Object::Bool(true)),
                Token::Keyword(b"false") => Item::Value(Object::Bool(false)),
                Token::Keyword(b"null") => Item::Value(Object::Null),
                Token::Keyword(word) => Item::Keyword(word),
                Token::Eof => Item::Eof,
            };
        }
    }

    fn array(&mut self, depth: usize) -> Object {
        let mut items = Vec::new();
        loop {
            let before = self.lexer.position();
            match self.item_at(depth) {
                Item::Value(value) => items.push(value),
                Item::ArrayClose | Item::Eof => break,
                Item::Keyword(word) if !STRUCTURE_WORDS.contains(&word) => items.push(Object::Null),
                // The closing bracket is missing; let the enclosing object see this token.
                Item::DictClose | Item::Keyword(_) => {
                    self.lexer.seek(before);
                    break;
                }
            }
        }
        items.into()
    }

    fn dict(&mut self, depth: usize) -> Dict {
        let mut dict = Dict::new();
        loop {
            let before = self.lexer.position();
            let key = match self.lexer.next_token() {
                Token::Name(key) => key,
                Token::DictClose | Token::Eof => break,
                Token::Keyword(word) if STRUCTURE_WORDS.contains(&word) => {
                    self.lexer.seek(before);
                    break;
                }
                // A stray token where a key belongs.
                _ => continue,
            };
            let before = self.lexer.position();
            match self.item_at(depth) {
                Item::Value(value) => {
                    dict.insert(key, value);
                }
                Item::ArrayClose => {
                    dict.insert(key, Object::Null);
                }
                Item::Keyword(word) if !STRUCTURE_WORDS.contains(&word) => {
                    dict.insert(key, Object::Null);
                }
                Item::DictClose | Item::Eof => {
                    dict.insert(key, Object::Null);
                    break;
                }
                Item::Keyword(_) => {
                    self.lexer.seek(before);
                    break;
                }
            }
        }
        dict
    }

    /// Skips the rest of an array or dictionary that is nested too deeply.
    fn skip_nested(&mut self) {
        let mut open = 1usize;
        while open > 0 {
            let before = self.lexer.position();
            match self.lexer.next_token() {
                Token::ArrayOpen | Token::DictOpen => open += 1,
                Token::ArrayClose | Token::DictClose => open -= 1,
                Token::Eof => break,
                Token::Keyword(word) if STRUCTURE_WORDS.contains(&word) => {
                    self.lexer.seek(before);
                    break;
                }
                _ => {}
            }
        }
    }

    /// Reads the rest of `number generation R`, or leaves the position alone.
    fn reference(&mut self, number: i64) -> Option<Object> {
        if self.references == References::Forbidden {
            return None;
        }
        let number = u32::try_from(number).ok()?;
        let before = self.lexer.position();
        self.lexer.skip_whitespace();
        let generation = self.lexer.digits();
        self.lexer.skip_whitespace();
        let at = self.lexer.position();
        let ends = !self
            .lexer
            .data()
            .get(at + 1)
            .copied()
            .is_some_and(is_regular);
        match generation {
            Some(generation) if self.lexer.peek() == Some(b'R') && ends => {
                self.lexer.seek(at + 1);
                Some(if number == 0 || number > MAX_OBJECT_NUMBER {
                    Object::Null
                } else {
                    let generation = u16::try_from(generation).unwrap_or(u16::MAX);
                    Object::Reference(ObjRef::new(number, generation))
                })
            }
            _ => {
                self.lexer.seek(before);
                None
            }
        }
    }
}

/// An indirect object as found in the file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Indirect {
    pub(crate) id: ObjRef,
    /// For a stream, its dictionary.
    pub(crate) object: Object,
    /// Where the stream data begins, if this is a stream.
    pub(crate) stream_start: Option<usize>,
    /// Where the object, or the stream's dictionary, ends.
    pub(crate) end: usize,
}

/// Reads `number generation obj` and the object after it.
pub(crate) fn parse_indirect(data: &[u8], offset: usize, max_depth: usize) -> Option<Indirect> {
    let mut lexer = Lexer::new(data, offset);
    lexer.skip_whitespace();
    let number = lexer.digits()?;
    lexer.skip_whitespace();
    let generation = lexer.digits()?;
    lexer.skip_whitespace();
    let at = lexer.position();
    if !data.get(at..)?.starts_with(b"obj") || number > MAX_OBJECT_NUMBER {
        return None;
    }
    let id = ObjRef::new(number, u16::try_from(generation).unwrap_or(u16::MAX));

    let mut parser = Parser::new(data, at + 3, max_depth);
    let object = loop {
        let before = parser.position();
        match parser.item() {
            Item::Value(object) => break object,
            Item::Keyword(word) if STRUCTURE_WORDS.contains(&word) => {
                parser.seek(before);
                break Object::Null;
            }
            Item::Eof => break Object::Null,
            Item::Keyword(_) | Item::ArrayClose | Item::DictClose => {}
        }
    };
    let end = parser.position();
    let stream_start = match (&object, parser.item()) {
        (Object::Dict(_), Item::Keyword(word)) if word.starts_with(b"stream") => {
            Some(stream_data_start(data, parser.position() - word.len() + 6))
        }
        _ => None,
    };
    Some(Indirect {
        id,
        object,
        stream_start,
        end,
    })
}

/// Skips the line end after the `stream` keyword.
pub(crate) fn stream_data_start(data: &[u8], after_keyword: usize) -> usize {
    let rest = data.get(after_keyword..).unwrap_or_default();
    // Some writers put spaces before the line end.
    let spaces = rest.iter().take_while(|byte| **byte == b' ').count();
    after_keyword
        + match rest.get(spaces..).unwrap_or_default() {
            [b'\r', b'\n', ..] => spaces + 2,
            [b'\r' | b'\n', ..] => spaces + 1,
            _ => 0,
        }
}

/// Finds the object header whose `obj` keyword is at `obj_at`, looking backwards.
///
/// Returns the identity and the offset of the object number.
pub(crate) fn header_before(data: &[u8], obj_at: usize) -> Option<(ObjRef, usize)> {
    let (generation, at) = number_before(data, obj_at)?;
    let spaced = data
        .get(at.checked_sub(1)?)
        .copied()
        .is_some_and(is_whitespace);
    if !spaced {
        return None;
    }
    let (number, start) = number_before(data, at)?;
    // `obj` may touch the object after it, but not continue as another word.
    if data.get(obj_at + 3).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let id = ObjRef::new(number, u16::try_from(generation).unwrap_or(u16::MAX));
    (1..=MAX_OBJECT_NUMBER)
        .contains(&number)
        .then_some((id, start))
}

/// Reads a number of at most 10 digits that ends, after white space, just before `end`.
fn number_before(data: &[u8], end: usize) -> Option<(u32, usize)> {
    // Longer runs of white space or digits do not belong to an object header.
    const REACH: usize = 32;
    let low = end.saturating_sub(REACH);
    let window = data.get(low..end)?;
    let trimmed = window
        .iter()
        .rposition(|byte| !is_whitespace(*byte))
        .map(|last| last + 1)?;
    let digits = window[..trimmed]
        .iter()
        .rev()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 || digits > 10 {
        return None;
    }
    let start = trimmed - digits;
    let text = std::str::from_utf8(&window[start..trimmed]).ok()?;
    Some((text.parse().ok()?, low + start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::object::{Name, Real};
    use crate::syntax::string::PdfString;

    fn parse(data: &[u8]) -> Object {
        Parser::new(data, 0, 256).parse_object().expect("an object")
    }

    #[test]
    fn nested_objects_and_references() {
        let object = parse(b"<</A[1 0 R 2 0 5 0 R(s)]/B<</C -1.5>>/D null>>");
        let dict = object.as_dict().expect("a dictionary");
        let want = [
            Object::Reference(ObjRef::new(1, 0)),
            Object::Int(2),
            Object::Int(0),
            Object::Reference(ObjRef::new(5, 0)),
            Object::String(PdfString::new("s")),
        ];
        assert_eq!(dict.get("A").and_then(Object::as_array), Some(&want[..]));
        let inner = dict.get("B").and_then(Object::as_dict).expect("inner");
        assert_eq!(inner.get("C"), Some(&Object::Real(Real::new(-1.5))));
        assert_eq!(dict.get("D"), Some(&Object::Null));
    }

    #[test]
    fn missing_brackets_and_values() {
        let object = parse(b"<</A [1 2 /B 3 >> endobj");
        let items = object
            .as_dict()
            .and_then(|d| d.get("A")?.as_array().map(<[Object]>::len));
        assert_eq!(items, Some(4));
        let object = parse(b"<</A 1 /B>>");
        assert_eq!(
            object.as_dict().and_then(|d| d.get("B")),
            Some(&Object::Null)
        );
        let object = parse(b"<</A 1 endobj 2 0 obj <</Z 1>>");
        assert_eq!(object.as_dict().map(Dict::len), Some(1));
        let object = parse(b"<< junk 7 /A 1>>");
        assert_eq!(
            object.as_dict().and_then(|d| d.get("A")),
            Some(&Object::Int(1))
        );
    }

    #[test]
    fn deep_nesting_ends_in_null_without_overflow() {
        let mut data = vec![b'['; 1_000_000];
        data.extend(std::iter::repeat_n(b']', 1_000_000));
        data.extend_from_slice(b" 7");
        let mut parser = Parser::new(&data, 0, 256);
        let mut object = parser.parse_object().expect("an array");
        let mut depth = 0;
        while let Some(inner) = object.as_array().and_then(<[Object]>::first).cloned() {
            object = inner;
            depth += 1;
        }
        assert_eq!((depth, object), (256, Object::Null));
        assert_eq!(parser.parse_object(), Some(Object::Int(7)));
    }

    #[test]
    fn indirect_objects_with_loose_syntax() {
        let found = parse_indirect(b"\n 12 3 obj<</Length 2>>stream \r\nab", 0, 256).expect("one");
        assert_eq!(found.id, ObjRef::new(12, 3));
        assert_eq!(found.stream_start, Some(32));
        let found = parse_indirect(b"1 0 obj5 endobj", 0, 256).expect("one");
        assert_eq!(found.object, Object::Int(5));
        let found = parse_indirect(b"1 0 obj endobj", 0, 256).expect("one");
        assert_eq!(found.object, Object::Null);
        assert_eq!(parse_indirect(b"1 0 R", 0, 256), None);
        assert_eq!(parse_indirect(b"xref", 0, 256), None);
    }

    #[test]
    fn headers_are_found_backwards() {
        let data = b"endobj12 0 obj<<>>";
        assert_eq!(header_before(data, 11), Some((ObjRef::new(12, 0), 6)));
        assert_eq!(header_before(b"endobj", 3), None);
        assert_eq!(header_before(b"1 0 object", 4), None);
        assert_eq!(header_before(b"0 obj", 2), None);
    }

    #[test]
    fn names_as_values() {
        assert_eq!(parse(b"/Name"), Object::Name(Name::new("Name")));
    }
}
