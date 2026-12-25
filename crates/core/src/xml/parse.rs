use std::collections::HashMap;

use super::write::{Place, is_xml_char};
use super::{
    AttributeData, Document, MAX_DEPTH, NONE, NodeData, NodeKind, Span, XmlError, split_name,
};
use crate::text::{Encoding, decode, detect_encoding};

/// Largest file accepted, before and after decoding. It keeps every offset within 32 bits.
const MAX_SOURCE: usize = 1 << 30;

/// Total size of the text that entities declared in the document may expand to.
const MAX_EXPANSION: usize = 1 << 20;

/// Longest entity name looked for after an ampersand.
const MAX_ENTITY_NAME: usize = 64;

/// How many open elements an unexpected end tag is compared with. More would let a hostile file
/// take quadratic time.
const MAX_END_TAG_SEARCH: usize = 256;

/// Finding the line of each mistake reads the file again, so only this many are recorded.
const MAX_WARNINGS: usize = 100;

/// The namespace that the prefix `xml` always stands for.
const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// Stop at the first mistake.
    Strict,
    /// Record mistakes and carry on.
    Lenient,
}

pub(super) fn parse(bytes: &[u8], mode: Mode) -> Result<Document, XmlError> {
    if bytes.len() > MAX_SOURCE {
        return Err(XmlError::TooLarge);
    }
    let source = decode_source(bytes, mode)?;
    if source.len() > MAX_SOURCE {
        return Err(XmlError::TooLarge);
    }
    let end = source.len();
    let mut parser = Parser {
        document: Document::empty(source),
        end,
        pos: 0,
        mode,
        open: vec![0],
        flattened: 0,
        namespaces: HashMap::new(),
        shadowed: Vec::new(),
        entities: HashMap::new(),
        expansion_left: MAX_EXPANSION,
    };
    let xml = parser.store(XML_NAMESPACE);
    parser.namespaces.insert("xml".to_owned(), xml);
    parser.run()?;
    Ok(parser.document)
}

fn decode_source(bytes: &[u8], mode: Mode) -> Result<String, XmlError> {
    let declared = declared_encoding(bytes);
    let encoding = match bytes {
        [0xFF, 0xFE, ..] | [b'<', 0, _, 0, ..] => Encoding::Utf16Le,
        [0xFE, 0xFF, ..] | [0, b'<', 0, _, ..] => Encoding::Utf16Be,
        [0xEF, 0xBB, 0xBF, ..] => Encoding::Utf8,
        _ => match declared {
            // The declaration was readable as ASCII, so the file cannot be UTF-16.
            None | Some(Encoding::Utf16Le | Encoding::Utf16Be) => Encoding::Utf8,
            Some(encoding) => encoding,
        },
    };
    if encoding != Encoding::Utf8 {
        return Ok(decode(bytes, encoding));
    }
    let content = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match (std::str::from_utf8(content), mode) {
        (Ok(text), _) => Ok(text.to_owned()),
        (Err(_), Mode::Strict) => Err(XmlError::InvalidEncoding),
        (Err(_), Mode::Lenient) if declared.is_some() => Ok(decode(bytes, encoding)),
        (Err(_), Mode::Lenient) => Ok(decode(bytes, detect_encoding(bytes))),
    }
}

/// Reads the encoding name from an XML declaration written in ASCII.
fn declared_encoding(bytes: &[u8]) -> Option<Encoding> {
    let start = bytes.trim_ascii_start();
    let head = &start[..start.len().min(256)];
    let declaration = head.strip_prefix(b"<?xml")?;
    let end = declaration.iter().position(|&byte| byte == b'>')?;
    let declaration = std::str::from_utf8(&declaration[..end]).ok()?;
    let (_, rest) = declaration.split_once("encoding")?;
    let rest = rest.trim_start().strip_prefix('=')?.trim_start();
    let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    Encoding::from_label(rest[1..].split(quote).next()?)
}

struct Parser {
    document: Document,
    /// Length of the decoded file. The document's text goes on with the strings stored later.
    end: usize,
    /// Always on a character boundary.
    pos: usize,
    mode: Mode,
    /// The elements around the current position. The first is the document node.
    open: Vec<u32>,
    /// How many elements deeper than the limit are open. They are added as if they were closed.
    flattened: usize,
    /// What each prefix stands for here. The empty prefix is the default namespace.
    namespaces: HashMap<String, Span>,
    /// Earlier meanings of prefixes, with the depth of the element that changed them.
    shadowed: Vec<(usize, String, Option<Span>)>,
    entities: HashMap<String, String>,
    expansion_left: usize,
}

impl Parser {
    fn run(&mut self) -> Result<(), XmlError> {
        if self.mode == Mode::Strict
            && let Some(at) = self.source().find(|c: char| !is_xml_char(c))
        {
            self.pos = at;
            self.problem("forbidden character")?;
        }
        while self.pos < self.end {
            if self.byte(self.pos) == Some(b'<') {
                self.markup()?;
            } else {
                self.text()?;
            }
        }
        if self.open.len() > 1 || self.flattened > 0 {
            self.problem("element is not closed")?;
        }
        if self.document.root().is_none() {
            self.problem("there is no root element")?;
        }
        Ok(())
    }

    fn source(&self) -> &str {
        self.document.text.get(..self.end).unwrap_or_default()
    }

    fn slice(&self, start: usize, end: usize) -> &str {
        self.document.text.get(start..end).unwrap_or_default()
    }

    fn rest(&self, start: usize) -> &str {
        self.slice(start, self.end)
    }

    fn byte(&self, at: usize) -> Option<u8> {
        self.source().as_bytes().get(at).copied()
    }

    /// Returns the offset of the first `pattern` at or after `from`.
    fn find(&self, from: usize, pattern: &str) -> Option<usize> {
        self.rest(from).find(pattern).map(|at| from + at)
    }

    fn skip_space(&self, from: usize) -> usize {
        let rest = self.source().as_bytes().get(from..).unwrap_or_default();
        from + rest
            .iter()
            .take_while(|byte| byte.is_ascii_whitespace())
            .count()
    }

    /// Returns the end of the name that starts at `from`. An empty name ends where it starts.
    fn name_end(&self, from: usize) -> usize {
        self.rest(from)
            .find(ends_name)
            .map_or(self.end, |length| from + length)
    }

    /// Reports a mistake: an error when strict, otherwise a warning.
    fn problem(&mut self, message: &'static str) -> Result<(), XmlError> {
        if self.mode == Mode::Lenient && self.document.warnings.len() >= MAX_WARNINGS {
            return Ok(());
        }
        let before = &self.source().as_bytes()[..self.pos.min(self.end)];
        let line = 1 + before.iter().filter(|&&byte| byte == b'\n').count();
        let error = XmlError::Syntax { line, message };
        match self.mode {
            Mode::Strict => Err(error),
            Mode::Lenient => {
                self.document.warnings.push(error.to_string());
                Ok(())
            }
        }
    }

    /// Keeps a string that does not appear in the file as such.
    fn store(&mut self, text: &str) -> Span {
        let start = self.document.text.len();
        self.document.text.push_str(text);
        span(start, self.document.text.len())
    }

    fn push_node(&mut self, kind: NodeKind, name: Span, value: Span) -> u32 {
        let parent = self.open.last().copied().unwrap_or(0);
        let index = self.document.nodes.len() as u32;
        let no_attributes = self.document.attributes.len() as u32;
        self.document.nodes.push(NodeData {
            kind,
            parent,
            next: NONE,
            first_child: NONE,
            last_child: NONE,
            name,
            value,
            first_attribute: no_attributes,
            end_attribute: no_attributes,
        });
        let nodes = &mut self.document.nodes;
        let previous = nodes[parent as usize].last_child;
        nodes[parent as usize].last_child = index;
        if previous == NONE {
            nodes[parent as usize].first_child = index;
        } else {
            nodes[previous as usize].next = index;
        }
        index
    }

    fn text(&mut self) -> Result<(), XmlError> {
        let start = self.pos;
        let end = self.find(start, "<").unwrap_or(self.end);
        if self.open.len() == 1 {
            // Only white space belongs outside the root element.
            if self.slice(start, end).trim().is_empty() {
                self.pos = end;
                return Ok(());
            }
            self.problem("text is outside the root element")?;
        }
        let value = self.unescape(start, end, Place::Text)?;
        self.push_node(NodeKind::Text, Span::default(), value);
        self.pos = end;
        Ok(())
    }

    /// Reads whatever starts with `<` at the current position.
    fn markup(&mut self) -> Result<(), XmlError> {
        let start = self.pos;
        let rest = self.rest(start);
        if rest.starts_with("<!--") {
            return self.section(NodeKind::Comment, 4, "-->", "comment is not closed");
        }
        if rest.starts_with("<![CDATA[") {
            if self.open.len() == 1 {
                self.problem("text is outside the root element")?;
            }
            return self.section(NodeKind::CData, 9, "]]>", "CDATA section is not closed");
        }
        if rest.starts_with("<?") {
            return self.instruction();
        }
        if rest.starts_with("</") {
            return self.end_tag();
        }
        if rest
            .get(..9)
            .is_some_and(|head| head.eq_ignore_ascii_case("<!DOCTYPE"))
        {
            return self.document_type();
        }
        if rest.starts_with("<!") {
            self.problem("unknown declaration")?;
            self.pos = self.find(start, ">").map_or(self.end, |at| at + 1);
            return Ok(());
        }
        if rest.chars().nth(1).is_some_and(starts_name) {
            return self.start_tag();
        }
        self.problem("'<' is not followed by a name")?;
        self.push_node(NodeKind::Text, Span::default(), span(start, start + 1));
        self.pos = start + 1;
        Ok(())
    }

    /// Reads a comment or CDATA section, whose content is taken as it is.
    fn section(
        &mut self,
        kind: NodeKind,
        prefix: usize,
        terminator: &str,
        unclosed: &'static str,
    ) -> Result<(), XmlError> {
        let start = self.pos + prefix;
        let (end, next) = match self.find(start, terminator) {
            Some(at) => (at, at + terminator.len()),
            None => {
                self.problem(unclosed)?;
                (self.end, self.end)
            }
        };
        self.push_node(kind, Span::default(), span(start, end));
        self.pos = next;
        Ok(())
    }

    fn instruction(&mut self) -> Result<(), XmlError> {
        let start = self.pos + 2;
        let (end, next) = match self.find(start, "?>") {
            Some(at) => (at, at + 2),
            None => {
                self.problem("processing instruction is not closed")?;
                (self.end, self.end)
            }
        };
        let content = self.slice(start, end);
        let name_end = content
            .find(|c: char| c.is_ascii_whitespace())
            .map_or(end, |length| start + length);
        if !self.slice(start, name_end).eq_ignore_ascii_case("xml") {
            let value = self.skip_space(name_end).min(end);
            self.push_node(
                NodeKind::ProcessingInstruction,
                span(start, name_end),
                span(value, end),
            );
        }
        self.pos = next;
        Ok(())
    }

    fn start_tag(&mut self) -> Result<(), XmlError> {
        if self.open.len() == 1 && self.document.root().is_some() {
            self.problem("there is more than one root element")?;
        }
        let name_start = self.pos + 1;
        let name_end = self.name_end(name_start);
        let name = span(name_start, name_end);
        let first_attribute = self.document.attributes.len();
        let is_empty = self.attributes(name_end)?;
        self.check_duplicates(first_attribute)?;

        let depth = self.open.len();
        self.declare_namespaces(first_attribute, depth);
        let namespace = self.namespace_of(name);
        for index in first_attribute..self.document.attributes.len() {
            let attribute = self.document.attributes[index].name;
            if split_name(self.document.slice(attribute)).0.is_some() {
                self.document.attributes[index].namespace = self.namespace_of(attribute);
            }
        }

        let index = self.push_node(NodeKind::Element, name, namespace);
        self.document.nodes[index as usize].first_attribute = first_attribute as u32;

        if is_empty {
            self.restore_namespaces(depth);
        } else if depth > MAX_DEPTH {
            self.problem("elements are nested too deeply")?;
            self.restore_namespaces(depth);
            self.flattened += 1;
        } else {
            self.open.push(index);
        }
        Ok(())
    }

    /// Reads the attributes from `from` to the end of the tag, and moves past the tag.
    ///
    /// Returns `true` if the tag closes itself.
    fn attributes(&mut self, from: usize) -> Result<bool, XmlError> {
        let mut at = from;
        loop {
            let after_space = self.skip_space(at);
            let has_space = after_space > at;
            at = after_space;
            let Some(byte) = self.byte(at) else {
                self.problem("tag is not closed")?;
                self.pos = self.end;
                return Ok(false);
            };
            match byte {
                b'>' => {
                    self.pos = at + 1;
                    return Ok(false);
                }
                b'/' if self.byte(at + 1) == Some(b'>') => {
                    self.pos = at + 2;
                    return Ok(true);
                }
                b'<' => {
                    self.problem("tag is not closed")?;
                    self.pos = at;
                    return Ok(false);
                }
                b'/' | b'=' | b'"' | b'\'' | b'&' => {
                    self.problem("unexpected character in a tag")?;
                    at += 1;
                }
                _ => {
                    if !has_space {
                        self.problem("no space before an attribute")?;
                    }
                    at = self.attribute(at)?;
                }
            }
        }
    }

    /// Reads one attribute at `start` and returns where it ends.
    fn attribute(&mut self, start: usize) -> Result<usize, XmlError> {
        let name_end = self.name_end(start);
        let equals = self.skip_space(name_end);
        let (value, next) = if self.byte(equals) == Some(b'=') {
            let value_start = self.skip_space(equals + 1);
            let quote = match self.byte(value_start) {
                Some(b'"') => Some("\""),
                Some(b'\'') => Some("'"),
                _ => None,
            };
            let text_start = value_start + quote.map_or(0, str::len);
            match quote.and_then(|quote| self.find(text_start, quote)) {
                Some(end) => (self.unescape(text_start, end, Place::Attribute)?, end + 1),
                None => {
                    self.problem("attribute value is not quoted")?;
                    let end = self
                        .rest(text_start)
                        .find(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '<'))
                        .map_or(self.end, |length| text_start + length);
                    (self.unescape(text_start, end, Place::Attribute)?, end)
                }
            }
        } else {
            self.problem("attribute has no value")?;
            (Span::default(), name_end)
        };
        self.document.attributes.push(AttributeData {
            name: span(start, name_end),
            value,
            namespace: Span::default(),
        });
        Ok(next)
    }

    fn check_duplicates(&mut self, first: usize) -> Result<(), XmlError> {
        let mut names: Vec<&str> = self.document.attributes[first..]
            .iter()
            .map(|attribute| self.document.slice(attribute.name))
            .collect();
        names.sort_unstable();
        let is_repeated = names.windows(2).any(|pair| pair[0] == pair[1]);
        if is_repeated {
            self.problem("attribute appears twice")?;
        }
        Ok(())
    }

    fn declare_namespaces(&mut self, first_attribute: usize, depth: usize) {
        for index in first_attribute..self.document.attributes.len() {
            let AttributeData { name, value, .. } = self.document.attributes[index];
            let prefix = match split_name(self.document.slice(name)) {
                (None, "xmlns") => "",
                (Some("xmlns"), prefix) if prefix != "xml" => prefix,
                _ => continue,
            };
            let prefix = prefix.to_owned();
            let earlier = self.namespaces.insert(prefix.clone(), value);
            self.shadowed.push((depth, prefix, earlier));
        }
    }

    /// Undoes the namespace declarations of the element at `depth`.
    fn restore_namespaces(&mut self, depth: usize) {
        while self.shadowed.last().is_some_and(|entry| entry.0 >= depth) {
            let Some((_, prefix, earlier)) = self.shadowed.pop() else {
                return;
            };
            match earlier {
                Some(namespace) => self.namespaces.insert(prefix, namespace),
                None => self.namespaces.remove(&prefix),
            };
        }
    }

    fn end_tag(&mut self) -> Result<(), XmlError> {
        let name_start = self.pos + 2;
        let name_end = self.name_end(name_start);
        let close = self.skip_space(name_end);
        let next = if self.byte(close) == Some(b'>') {
            close + 1
        } else {
            self.problem("end tag is not closed")?;
            match self.rest(close).find(['>', '<']) {
                Some(length) if self.byte(close + length) == Some(b'>') => close + length + 1,
                Some(length) => close + length,
                None => self.end,
            }
        };
        if self.flattened > 0 {
            self.flattened -= 1;
            self.pos = next;
            return Ok(());
        }
        // How many elements the tag closes: more than one when some were left open.
        let closed = self
            .open
            .iter()
            .skip(1)
            .rev()
            .take(MAX_END_TAG_SEARCH)
            .position(|&index| {
                let name = self.document.nodes[index as usize].name;
                self.document.slice(name) == self.slice(name_start, name_end)
            })
            .map_or(0, |unclosed| unclosed + 1);
        if closed != 1 {
            self.problem("end tag does not match the start tag")?;
        }
        if closed > 0 {
            self.open.truncate(self.open.len() - closed);
            self.restore_namespaces(self.open.len());
        }
        self.pos = next;
        Ok(())
    }

    /// Returns what the prefix of `name` stands for, or the default namespace for a plain name.
    fn namespace_of(&self, name: Span) -> Span {
        let prefix = split_name(self.document.slice(name)).0.unwrap_or_default();
        self.namespaces.get(prefix).copied().unwrap_or_default()
    }

    /// Replaces entities and normalizes line ends in part of the file.
    fn unescape(&mut self, start: usize, end: usize, place: Place) -> Result<Span, XmlError> {
        let raw = self.slice(start, end);
        let is_special = |c: char| match place {
            Place::Text => matches!(c, '&' | '\r'),
            Place::Attribute => matches!(c, '&' | '\r' | '\n' | '\t'),
        };
        if !raw.contains(is_special) {
            return Ok(span(start, end));
        }
        // Errors need `self`, so the text is copied out while it is worked on.
        let raw = raw.to_owned();
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw.as_str();
        while let Some(at) = rest.find(is_special) {
            out.push_str(&rest[..at]);
            // All the special characters are one byte long.
            let special = &rest[at..=at];
            rest = &rest[at + 1..];
            if special != "&" {
                if special == "\r" {
                    rest = rest.strip_prefix('\n').unwrap_or(rest);
                }
                out.push(if place == Place::Attribute { ' ' } else { '\n' });
                continue;
            }
            let name = rest
                .char_indices()
                .take(MAX_ENTITY_NAME)
                .find(|(_, c)| *c == ';')
                .map(|(length, _)| &rest[..length]);
            match name {
                Some(name) if self.push_entity(name, &mut out) => rest = &rest[name.len() + 1..],
                Some(_) => {
                    self.problem("unknown entity")?;
                    out.push('&');
                }
                None => {
                    self.problem("'&' does not start an entity")?;
                    out.push('&');
                }
            }
        }
        out.push_str(rest);
        Ok(self.store(&out))
    }

    /// Adds the text an entity stands for. Returns `false` if it is unknown or would grow the
    /// document too much.
    fn push_entity(&mut self, name: &str, out: &mut String) -> bool {
        if let Some(c) = built_in_entity(name) {
            out.push(c);
            return true;
        }
        let Some(text) = self.entities.get(name) else {
            return false;
        };
        let Some(left) = self.expansion_left.checked_sub(text.len()) else {
            return false;
        };
        self.expansion_left = left;
        out.push_str(text);
        true
    }

    fn document_type(&mut self) -> Result<(), XmlError> {
        let mut at = self.pos + 9;
        loop {
            match self.byte(at) {
                Some(b'>') => {
                    self.pos = at + 1;
                    return Ok(());
                }
                Some(b'[') => at = self.internal_subset(at + 1),
                Some(quote @ (b'"' | b'\'')) => at = self.after_quote(at + 1, quote),
                Some(_) => at += 1,
                None => {
                    self.problem("document type is not closed")?;
                    self.pos = self.end;
                    return Ok(());
                }
            }
        }
    }

    /// Reads the declarations between the brackets of a document type, and returns where they
    /// end. Only entities are kept.
    fn internal_subset(&mut self, from: usize) -> usize {
        let mut at = from;
        loop {
            at = self.skip_space(at);
            at = match self.byte(at) {
                None => return self.end,
                Some(b']') => return at + 1,
                Some(b'<') => {
                    let rest = self.rest(at);
                    if rest.starts_with("<!--") {
                        self.find(at + 4, "-->").map_or(self.end, |end| end + 3)
                    } else if rest.starts_with("<?") {
                        self.find(at + 2, "?>").map_or(self.end, |end| end + 2)
                    } else {
                        if rest.starts_with("<!ENTITY") {
                            self.entity_declaration(at + 8);
                        }
                        self.after_declaration(at + 1)
                    }
                }
                Some(_) => at + 1,
            };
        }
    }

    /// Remembers an entity whose value is plain text. All others stay unknown, which rules out
    /// loading files and entities that expand to more entities.
    fn entity_declaration(&mut self, from: usize) {
        let name_start = self.skip_space(from);
        let name_end = self.name_end(name_start);
        let value_start = self.skip_space(name_end);
        let Some(quote @ (b'"' | b'\'')) = self.byte(value_start) else {
            return;
        };
        let value_end = self.after_quote(value_start + 1, quote).saturating_sub(1);
        let name = self.slice(name_start, name_end);
        if name.is_empty() || name.starts_with('%') || self.entities.contains_key(name) {
            return;
        }
        let name = name.to_owned();
        if let Some(value) = plain_entity_text(self.slice(value_start + 1, value_end)) {
            self.entities.insert(name, value);
        }
    }

    /// Returns the position after the next `quote`.
    fn after_quote(&self, from: usize, quote: u8) -> usize {
        let bytes = self.source().as_bytes().get(from..).unwrap_or_default();
        bytes
            .iter()
            .position(|&byte| byte == quote)
            .map_or(self.end, |length| from + length + 1)
    }

    /// Returns the position after the `>` that ends a declaration, ignoring quoted text.
    fn after_declaration(&self, from: usize) -> usize {
        let mut at = from;
        loop {
            at = match self.byte(at) {
                None => return self.end,
                Some(b'>') => return at + 1,
                Some(quote @ (b'"' | b'\'')) => self.after_quote(at + 1, quote),
                Some(_) => at + 1,
            };
        }
    }
}

/// Offsets fit in 32 bits because [`MAX_SOURCE`] and [`MAX_EXPANSION`] bound the text.
fn span(start: usize, end: usize) -> Span {
    Span {
        start: start as u32,
        end: end as u32,
    }
}

fn starts_name(c: char) -> bool {
    c.is_ascii_alphabetic() || matches!(c, '_' | ':') || !c.is_ascii()
}

fn ends_name(c: char) -> bool {
    c.is_ascii_whitespace() || matches!(c, '/' | '>' | '=' | '<' | '"' | '\'' | '&')
}

/// Resolves the five entities every XML file has, and numeric references.
fn built_in_entity(name: &str) -> Option<char> {
    let number = match name {
        "amp" => return Some('&'),
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        _ => name.strip_prefix('#')?,
    };
    let (digits, radix) = match number.strip_prefix(['x', 'X']) {
        Some(digits) => (digits, 16),
        None => (number, 10),
    };
    // Parsing alone would also accept a plus sign.
    if !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let code = u32::from_str_radix(digits, radix).ok()?;
    char::from_u32(code).filter(|&c| is_xml_char(c))
}

/// Returns the text of an entity value, or `None` if it holds markup or other entities.
fn plain_entity_text(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some((before, after)) = rest.split_once('&') {
        let (name, tail) = after.split_once(';')?;
        out.push_str(before);
        out.push(built_in_entity(name)?);
        rest = tail;
    }
    out.push_str(rest);
    (!out.contains(['<', '&'])).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strict_error(xml: &[u8]) -> XmlError {
        Document::parse(xml).expect_err("input is malformed")
    }

    fn lenient(xml: &str) -> String {
        Document::parse_lenient(xml.as_bytes()).to_xml()
    }

    #[test]
    fn decodes_entities_and_line_ends() {
        let document =
            Document::parse(b"<a b='x&#x41;&quot;\n'>1\r\n2\r3&lt;&#65;</a>").expect("well formed");
        let root = document.root().expect("root");
        assert_eq!(root.attr("b"), Some("xA\" "));
        assert_eq!(root.text(), "1\n2\n3<A");
    }

    #[test]
    fn strict_parsing_rejects_mistakes() {
        for xml in [
            "",
            "text",
            "<a>",
            "<a></b>",
            "<a/><b/>",
            "<a b/>",
            "<a b=c/>",
            "<a b='1' b='2'/>",
            "<a b='1'c='2'/>",
            "<a>&nbsp;</a>",
            "<a>&</a>",
            "<a>&#0;</a>",
            "<a>\u{1}</a>",
            "<a><!-- </a>",
            "<a/>x",
            "<!DOCTYPE a",
        ] {
            assert!(Document::parse(xml.as_bytes()).is_err(), "accepted {xml:?}");
        }
        assert_eq!(strict_error(b"<a>\xFF</a>"), XmlError::InvalidEncoding);
        assert_eq!(
            strict_error(b"<a>\n</b>"),
            XmlError::Syntax {
                line: 2,
                message: "end tag does not match the start tag"
            }
        );
    }

    #[test]
    fn lenient_parsing_recovers() {
        for (input, want) in [
            ("<a><b>x</a>", "<a><b>x</b></a>"),
            ("<a>x</c></a>", "<a>x</a>"),
            ("<a b=c d>x", "<a b=\"c\" d=\"\">x</a>"),
            ("<a b=c/d>x", "<a b=\"c/d\">x</a>"),
            ("<a>1 < 2 & 3</a>", "<a>1 &lt; 2 &amp; 3</a>"),
            ("<a>&nbsp;</a>", "<a>&amp;nbsp;</a>"),
            ("<a <b/></a>", "<a><b/></a>"),
            ("<a/><b/>", "<a/><b/>"),
            ("<a b='1", "<a b=\"1\"/>"),
            ("<a><!-- x", "<a><!-- x--></a>"),
        ] {
            assert_eq!(lenient(input), want, "recovering {input:?}");
        }
        assert!(!Document::parse_lenient(b"<a>").warnings().is_empty());
        assert!(Document::parse_lenient(b"").root().is_none());
    }

    #[test]
    fn reads_declared_encodings() {
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("<a>é</a>".encode_utf16().flat_map(u16::to_le_bytes));
        let no_mark = &utf16[2..];
        let latin = b"<?xml version='1.0' encoding='windows-1251'?><a>\xCF</a>";
        for (bytes, want) in [
            (utf16.as_slice(), "é"),
            (no_mark, "é"),
            (latin.as_slice(), "П"),
            ("\u{FEFF}<a>é</a>".as_bytes(), "é"),
        ] {
            let document = Document::parse(bytes).expect("well formed");
            assert_eq!(
                document.root().map(|root| root.text()).as_deref(),
                Some(want)
            );
        }
    }

    #[test]
    fn declared_text_entities_expand() {
        let document = Document::parse(
            br#"<!DOCTYPE svg PUBLIC "-//W3C" "x>y" [
                <!-- ]> --> <!ELEMENT svg ANY>
                <!ENTITY ns "http://www.w3.org/2000/svg">
                <!ENTITY % p "ignored"> %p;
            ]><svg xmlns="&ns;"/>"#,
        )
        .expect("well formed");
        let root = document.root().expect("root");
        assert_eq!(root.namespace(), Some("http://www.w3.org/2000/svg"));
    }

    #[test]
    fn entity_attacks_do_not_expand() {
        let laughs = "<!DOCTYPE a [<!ENTITY a 'ha'><!ENTITY b '&a;&a;'>\
                      <!ENTITY f SYSTEM 'file:///etc/passwd'>]><a>&a;&b;&f;</a>";
        assert!(Document::parse(laughs.as_bytes()).is_err());
        let document = Document::parse_lenient(laughs.as_bytes());
        let text = document.root().map(|root| root.text());
        assert_eq!(text.as_deref(), Some("ha&b;&f;"));

        let value = "x".repeat(10_000);
        let uses = "&a;".repeat(10_000);
        let quadratic = format!("<!DOCTYPE a [<!ENTITY a '{value}'>]><a>{uses}</a>");
        assert!(Document::parse(quadratic.as_bytes()).is_err());
        let document = Document::parse_lenient(quadratic.as_bytes());
        let length = document.root().map_or(0, |root| root.text().len());
        assert!(length <= MAX_EXPANSION + uses.len(), "expanded to {length}");
    }

    #[test]
    fn depth_is_limited_without_recursion() {
        let deep = "<a>".repeat(MAX_DEPTH) + &"</a>".repeat(MAX_DEPTH);
        assert!(Document::parse(deep.as_bytes()).is_ok());
        let deeper = format!("<a>{deep}</a>");
        assert!(Document::parse(deeper.as_bytes()).is_err());
        let hostile = "<a>".repeat(200_000);
        let document = Document::parse_lenient(hostile.as_bytes());
        assert_eq!(document.document_node().descendants().count(), 200_000);
        assert!(!document.to_xml().is_empty());
        let after =
            "<a>".repeat(MAX_DEPTH + 1) + "<b></b></a>" + &"</a>".repeat(MAX_DEPTH) + "<c/>";
        let document = Document::parse_lenient(after.as_bytes());
        assert_eq!(document.document_node().elements().count(), 2);
    }

    #[test]
    fn prefixes_end_with_their_element() {
        let document =
            Document::parse(b"<a xmlns='1'><b xmlns='2'/><c xmlns=''/><d xml:lang='en'/></a>")
                .expect("well formed");
        let root = document.root().expect("root");
        let found: Vec<_> = root.elements().map(|node| node.namespace()).collect();
        assert_eq!(found, [Some("2"), None, Some("1")]);
        let d = root.child("d").expect("d");
        assert_eq!(d.attr_ns(XML_NAMESPACE, "lang"), Some("en"));
    }

    #[test]
    fn random_bytes_do_not_panic() {
        let pieces = [
            "<",
            ">",
            "/",
            "a",
            "=",
            "'",
            "\"",
            "&",
            ";",
            "<!",
            "<!--",
            "]]>",
            "é",
            " ",
            "<?",
            "[",
            "<!DOCTYPE",
            "<!ENTITY",
            "</a",
            "\r",
            "&#x",
            "xmlns:",
        ];
        let mut state = 1_u32;
        for _ in 0..2_000 {
            let mut xml = String::new();
            for _ in 0..30 {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                xml.push_str(pieces[(state >> 16) as usize % pieces.len()]);
            }
            let document = Document::parse_lenient(xml.as_bytes());
            let again = Document::parse_lenient(document.to_xml().as_bytes());
            assert!(again.document_node().descendants().count() < 1_000);
            let _ = Document::parse(xml.as_bytes());
        }
    }
}
