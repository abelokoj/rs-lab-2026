//! Pure-Rust data-driven template engine for `HTML` and `DOCX` documents.
//!
//! Supports mustache-style placeholders and control blocks:
//! - `{{path.to.field}}` (`HTML`- or `XML`-escaped substitution)
//! - `{{{raw}}}` (unescaped raw substitution)
//! - `{{#each array}}...{{/each}}` (with `{{this}}`, `{{@index}}`, `{{@first}}`, `{{@last}}`,
//!   `{{@key}}`, parent `../` lookup, and optional `{{else}}`)
//! - `{{#if expr}}...{{else}}...{{/if}}`
//! - `{{#unless expr}}...{{else}}...{{/unless}}`
//! - `{{! comment }}`
//!
//! For `DOCX` packages, [`render_docx_template`] reads the `ZIP` archive, merges `Word` `<w:t>`
//! runs split across `{{...}}` placeholders in `word/document.xml`, headers, and footers,
//! evaluates the template, and writes a valid updated `DOCX` `ZIP` archive.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_core::archive::{Archive, ZipArchive};

/// Maximum `JSON` nesting depth.
const MAX_JSON_DEPTH: usize = 128;

/// Maximum template block nesting depth.
const MAX_TEMPLATE_DEPTH: usize = 64;

/// Maximum expanded output size in bytes (64 MiB).
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum uncompressed size of a single `DOCX` `ZIP` entry (64 MiB).
const MAX_DOCX_PART_BYTES: usize = 64 * 1024 * 1024;

/// Why template parsing, `JSON` decoding, or rendering failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TemplateError {
    /// Input `JSON` data could not be parsed.
    InvalidJson {
        /// Byte offset where parsing failed.
        position: usize,
        /// Human-readable description.
        message: String,
    },
    /// Template syntax error (unclosed block, mismatched end tag, stray `else`).
    Syntax {
        /// Byte offset where the error occurred.
        position: usize,
        /// Human-readable description.
        message: String,
    },
    /// `DOCX` archive is not a readable `ZIP` or lacks `word/document.xml`.
    InvalidArchive(String),
    /// An `XML` part inside a `DOCX` archive is not valid `UTF-8`.
    InvalidUtf8(String),
    /// A nesting or output-size limit was exceeded.
    LimitExceeded(&'static str),
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson { position, message } => {
                write!(f, "invalid JSON at byte {position}: {message}")
            }
            Self::Syntax { position, message } => {
                write!(f, "template syntax error at byte {position}: {message}")
            }
            Self::InvalidArchive(msg) => write!(f, "invalid DOCX archive: {msg}"),
            Self::InvalidUtf8(msg) => write!(f, "invalid UTF-8 in DOCX part: {msg}"),
            Self::LimitExceeded(what) => write!(f, "template limit exceeded: {what}"),
        }
    }
}

impl Error for TemplateError {}

/// Dynamic `JSON`-compatible data value bound to template expressions.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum TemplateValue {
    /// `JSON` `null`.
    Null,
    /// `JSON` boolean.
    Bool(bool),
    /// `JSON` number.
    Number(f64),
    /// `JSON` string.
    String(String),
    /// `JSON` array.
    Array(Vec<Self>),
    /// `JSON` object.
    Object(BTreeMap<String, Self>),
}

impl TemplateValue {
    /// Parses a `JSON` string (RFC 8259) into a [`TemplateValue`].
    ///
    /// # Errors
    ///
    /// Returns [`TemplateError::InvalidJson`] on syntax errors or [`TemplateError::LimitExceeded`]
    /// if nesting exceeds the depth limit.
    pub fn parse_json(input: &str) -> Result<Self, TemplateError> {
        let mut parser = JsonParser::new(input);
        parser.skip_ws();
        let value = parser.parse_value(0)?;
        parser.skip_ws();
        if parser.pos < parser.bytes.len() {
            return Err(TemplateError::InvalidJson {
                position: parser.pos,
                message: "unexpected trailing content".to_owned(),
            });
        }
        Ok(value)
    }

    /// Returns whether this value counts as truthy in `{{#if}}` and `{{#unless}}` blocks.
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(b) => *b,
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::String(s) => !s.is_empty(),
            Self::Array(items) => !items.is_empty(),
            Self::Object(map) => !map.is_empty(),
        }
    }

    /// Formats this value as plain text for substitution into a template.
    #[must_use]
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => {
                if n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
                    (*n as i64).to_string()
                } else {
                    n.to_string()
                }
            }
            Self::String(s) => s.clone(),
            Self::Array(items) => items
                .iter()
                .map(Self::to_display_string)
                .collect::<Vec<_>>()
                .join(", "),
            Self::Object(_) => "[object]".to_owned(),
        }
    }

    /// Resolves a dotted path such as `"customer.address.city"` or `"items.0.name"`.
    #[must_use]
    pub fn get_path(&self, path: &str) -> Option<&Self> {
        if path.is_empty() || path == "." || path == "this" {
            return Some(self);
        }
        let mut current = self;
        for segment in path.split('.') {
            if segment.is_empty() || segment == "this" {
                continue;
            }
            current = match current {
                Self::Object(map) => map.get(segment)?,
                Self::Array(items) => {
                    let idx: usize = segment.parse().ok()?;
                    items.get(idx)?
                }
                _ => return None,
            };
        }
        Some(current)
    }
}

/// Renders an `HTML` template string with `JSON` data.
///
/// Double braces (`{{field}}`) are `HTML`-escaped; triple braces (`{{{field}}}`) emit raw text.
///
/// # Errors
///
/// Returns [`TemplateError`] if `data_json` is invalid `JSON`, the template has syntax errors, or
/// output exceeds limits.
pub fn render_html_template(html: &str, data_json: &str) -> Result<String, TemplateError> {
    let data = TemplateValue::parse_json(data_json)?;
    render_html_template_value(html, &data)
}

/// Renders an `HTML` template string with a pre-parsed [`TemplateValue`].
///
/// # Errors
///
/// Returns [`TemplateError`] if the template has syntax errors or output exceeds limits.
pub fn render_html_template_value(
    html: &str,
    data: &TemplateValue,
) -> Result<String, TemplateError> {
    let nodes = parse_template(html)?;
    render_nodes(&nodes, data, EscapeMode::Html)
}

/// Renders a `DOCX` template (`ZIP` package bytes) with `JSON` data.
///
/// Rewrites `word/document.xml` as well as all `word/header*.xml` and `word/footer*.xml` parts,
/// merging split `<w:t>` runs around `{{...}}` placeholders before substituting values and
/// lifting standalone block-directive paragraphs (`{{#each}}`, `{{#if}}`, etc.).
///
/// # Errors
///
/// Returns [`TemplateError`] if `docx_bytes` is not a valid `DOCX` `ZIP` archive, `data_json` is
/// invalid `JSON`, or any template expression fails to parse or evaluate.
pub fn render_docx_template(docx_bytes: &[u8], data_json: &str) -> Result<Vec<u8>, TemplateError> {
    let data = TemplateValue::parse_json(data_json)?;
    render_docx_template_value(docx_bytes, &data)
}

/// Renders a `DOCX` template (`ZIP` package bytes) with a pre-parsed [`TemplateValue`].
///
/// # Errors
///
/// Returns [`TemplateError`] if `docx_bytes` is not a valid `DOCX` `ZIP` archive or template
/// evaluation fails.
pub fn render_docx_template_value(
    docx_bytes: &[u8],
    data: &TemplateValue,
) -> Result<Vec<u8>, TemplateError> {
    let archive = ZipArchive::new(Arc::from(docx_bytes))
        .map_err(|err| TemplateError::InvalidArchive(err.to_string()))?;
    let names = archive.names();
    if !names
        .iter()
        .any(|name| name.eq_ignore_ascii_case("word/document.xml"))
    {
        return Err(TemplateError::InvalidArchive(
            "missing word/document.xml".to_owned(),
        ));
    }

    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(names.len());
    for name in names {
        let raw = archive
            .read(&name, MAX_DOCX_PART_BYTES)
            .map_err(|err| TemplateError::InvalidArchive(err.to_string()))?;
        if is_docx_template_part(&name) {
            let xml = String::from_utf8(raw)
                .map_err(|err| TemplateError::InvalidUtf8(format!("{name}: {err}")))?;
            let coalesced = coalesce_split_docx_runs(&xml);
            let normalized = lift_standalone_block_paragraphs(&coalesced);
            let nodes = parse_template(&normalized)?;
            let rendered = render_nodes(&nodes, data, EscapeMode::Xml)?;
            entries.push((name, rendered.into_bytes()));
        } else {
            entries.push((name, raw));
        }
    }

    Ok(write_zip(&entries))
}

fn is_docx_template_part(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "word/document.xml"
        || (lower.starts_with("word/header") && lower.ends_with(".xml"))
        || (lower.starts_with("word/footer") && lower.ends_with(".xml"))
}

// ============================================================================
// Self-contained RFC 8259 JSON parser
// ============================================================================

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    const fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn err(&self, message: impl Into<String>) -> TemplateError {
        TemplateError::InvalidJson {
            position: self.pos,
            message: message.into(),
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<TemplateValue, TemplateError> {
        if depth > MAX_JSON_DEPTH {
            return Err(TemplateError::LimitExceeded("JSON nesting depth"));
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(self.err("unexpected end of JSON input"));
        };
        match b {
            b'n' => self.parse_literal(b"null", TemplateValue::Null),
            b't' => self.parse_literal(b"true", TemplateValue::Bool(true)),
            b'f' => self.parse_literal(b"false", TemplateValue::Bool(false)),
            b'"' => self.parse_string().map(TemplateValue::String),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(self.err(format!("unexpected character '{}'", char::from(b)))),
        }
    }

    fn parse_literal(
        &mut self,
        expected: &[u8],
        value: TemplateValue,
    ) -> Result<TemplateValue, TemplateError> {
        if self
            .bytes
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(expected))
        {
            self.pos += expected.len();
            Ok(value)
        } else {
            Err(self.err(format!("expected '{}'", String::from_utf8_lossy(expected))))
        }
    }

    fn parse_number(&mut self) -> Result<TemplateValue, TemplateError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("expected digit in number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err(self.err("expected digit after decimal point"));
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err(self.err("expected digit in exponent"));
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let slice = &self.src[start..self.pos];
        let parsed: f64 = slice.parse().map_err(|_| TemplateError::InvalidJson {
            position: start,
            message: format!("invalid number '{slice}'"),
        })?;
        if !parsed.is_finite() {
            return Err(TemplateError::InvalidJson {
                position: start,
                message: "number out of finite range".to_owned(),
            });
        }
        Ok(TemplateValue::Number(parsed))
    }

    fn parse_string(&mut self) -> Result<String, TemplateError> {
        if self.peek() != Some(b'"') {
            return Err(self.err("expected '\"'"));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let Some(esc) = self.peek() else {
                    return Err(self.err("unterminated escape sequence"));
                };
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(self.err("missing low surrogate escape"));
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(self.err("invalid low surrogate"));
                            }
                            let combined = 0x10000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            let ch = char::from_u32(combined)
                                .ok_or_else(|| self.err("invalid unicode scalar"))?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(self.err("unexpected lone low surrogate"));
                        } else {
                            let ch = char::from_u32(u32::from(code))
                                .ok_or_else(|| self.err("invalid unicode scalar"))?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(self.err("invalid escape character")),
                }
            } else if b < 0x20 {
                return Err(self.err("unescaped control character in string"));
            } else {
                let ch = self.src[self.pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| self.err("unexpected end of string"))?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err(self.err("unterminated string"))
    }

    fn parse_hex4(&mut self) -> Result<u16, TemplateError> {
        let Some(slice) = self.src.get(self.pos..self.pos + 4) else {
            return Err(self.err("incomplete \\u escape"));
        };
        let value = u16::from_str_radix(slice, 16).map_err(|_| self.err("invalid hex in \\u"))?;
        self.pos += 4;
        Ok(value)
    }

    fn parse_array(&mut self, depth: usize) -> Result<TemplateValue, TemplateError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(TemplateValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(TemplateValue::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']' in array")),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<TemplateValue, TemplateError> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(TemplateValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected ':' after object key"));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(TemplateValue::Object(map));
                }
                _ => return Err(self.err("expected ',' or '}' in object")),
            }
        }
    }
}

// ============================================================================
// Template AST, parser, and evaluator
// ============================================================================

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Var {
        path: String,
        raw: bool,
    },
    Each {
        path: String,
        body: Vec<Self>,
        else_body: Vec<Self>,
    },
    If {
        expr: String,
        then_body: Vec<Self>,
        else_body: Vec<Self>,
    },
    Unless {
        expr: String,
        then_body: Vec<Self>,
        else_body: Vec<Self>,
    },
}

#[derive(Debug, Clone)]
enum Token {
    Text(String),
    Var { path: String, raw: bool },
    OpenEach { path: String, pos: usize },
    OpenIf { expr: String, pos: usize },
    OpenUnless { expr: String, pos: usize },
    Else { pos: usize },
    Close { name: String, pos: usize },
}

fn tokenize(input: &str) -> Result<Vec<Token>, TemplateError> {
    let mut tokens = Vec::new();
    let mut pos = 0_usize;
    let bytes = input.as_bytes();

    while pos < bytes.len() {
        let Some(rel) = input[pos..].find("{{") else {
            tokens.push(Token::Text(input[pos..].to_owned()));
            break;
        };
        if rel > 0 {
            tokens.push(Token::Text(input[pos..pos + rel].to_owned()));
        }
        let tag_start = pos + rel;
        let is_raw = input[tag_start..].starts_with("{{{");
        let (open_len, close_delim) = if is_raw { (3, "}}}") } else { (2, "}}") };
        let body_start = tag_start + open_len;
        let Some(close_rel) = input[body_start..].find(close_delim) else {
            return Err(TemplateError::Syntax {
                position: tag_start,
                message: format!("unclosed template tag starting with '{open_len}' braces"),
            });
        };
        let raw_inner = &input[body_start..body_start + close_rel];
        let trimmed = raw_inner.trim();
        pos = body_start + close_rel + close_delim.len();

        if is_raw {
            if trimmed.is_empty() {
                return Err(TemplateError::Syntax {
                    position: tag_start,
                    message: "empty raw placeholder".to_owned(),
                });
            }
            tokens.push(Token::Var {
                path: trimmed.to_owned(),
                raw: true,
            });
        } else if trimmed.starts_with('!') {
            // Comment tag: ignored.
        } else if let Some(rest) = trimmed.strip_prefix("#each") {
            let path = rest.trim();
            if path.is_empty() {
                return Err(TemplateError::Syntax {
                    position: tag_start,
                    message: "#each requires a collection path".to_owned(),
                });
            }
            tokens.push(Token::OpenEach {
                path: path.to_owned(),
                pos: tag_start,
            });
        } else if let Some(rest) = trimmed.strip_prefix("#if") {
            let expr = rest.trim();
            if expr.is_empty() {
                return Err(TemplateError::Syntax {
                    position: tag_start,
                    message: "#if requires a condition expression".to_owned(),
                });
            }
            tokens.push(Token::OpenIf {
                expr: expr.to_owned(),
                pos: tag_start,
            });
        } else if let Some(rest) = trimmed.strip_prefix("#unless") {
            let expr = rest.trim();
            if expr.is_empty() {
                return Err(TemplateError::Syntax {
                    position: tag_start,
                    message: "#unless requires a condition expression".to_owned(),
                });
            }
            tokens.push(Token::OpenUnless {
                expr: expr.to_owned(),
                pos: tag_start,
            });
        } else if trimmed == "else" {
            tokens.push(Token::Else { pos: tag_start });
        } else if let Some(rest) = trimmed.strip_prefix('/') {
            tokens.push(Token::Close {
                name: rest.trim().to_owned(),
                pos: tag_start,
            });
        } else if !trimmed.is_empty() {
            tokens.push(Token::Var {
                path: trimmed.to_owned(),
                raw: false,
            });
        } else {
            return Err(TemplateError::Syntax {
                position: tag_start,
                message: "empty template placeholder".to_owned(),
            });
        }
    }

    Ok(tokens)
}

fn parse_template(input: &str) -> Result<Vec<Node>, TemplateError> {
    let tokens = tokenize(input)?;
    let mut cursor = 0_usize;
    let (nodes, stop) = parse_block(&tokens, &mut cursor, None, 0)?;
    if let Some((kind, pos)) = stop {
        return Err(TemplateError::Syntax {
            position: pos,
            message: format!("unexpected '{kind}' outside block"),
        });
    }
    Ok(nodes)
}

type ParsedBlock = (Vec<Node>, Option<(String, usize)>);

fn parse_block(
    tokens: &[Token],
    cursor: &mut usize,
    expected_close: Option<&str>,
    depth: usize,
) -> Result<ParsedBlock, TemplateError> {
    if depth > MAX_TEMPLATE_DEPTH {
        return Err(TemplateError::LimitExceeded("template nesting depth"));
    }
    let mut nodes = Vec::new();
    while *cursor < tokens.len() {
        let tok = &tokens[*cursor];
        *cursor += 1;
        match tok {
            Token::Text(t) => nodes.push(Node::Text(t.clone())),
            Token::Var { path, raw } => nodes.push(Node::Var {
                path: path.clone(),
                raw: *raw,
            }),
            Token::Else { pos } => {
                if expected_close.is_some() {
                    return Ok((nodes, Some(("else".to_owned(), *pos))));
                }
                return Err(TemplateError::Syntax {
                    position: *pos,
                    message: "unexpected {{else}} without opening block".to_owned(),
                });
            }
            Token::Close { name, pos } => {
                if expected_close == Some(name.as_str()) {
                    return Ok((nodes, Some((format!("/{name}"), *pos))));
                }
                return Err(TemplateError::Syntax {
                    position: *pos,
                    message: format!("unexpected {{{{/{name}}}}}"),
                });
            }
            Token::OpenEach { path, pos } => {
                let (body, else_body) =
                    parse_branch_block(tokens, cursor, "each", *pos, depth + 1)?;
                nodes.push(Node::Each {
                    path: path.clone(),
                    body,
                    else_body,
                });
            }
            Token::OpenIf { expr, pos } => {
                let (then_body, else_body) =
                    parse_branch_block(tokens, cursor, "if", *pos, depth + 1)?;
                nodes.push(Node::If {
                    expr: expr.clone(),
                    then_body,
                    else_body,
                });
            }
            Token::OpenUnless { expr, pos } => {
                let (then_body, else_body) =
                    parse_branch_block(tokens, cursor, "unless", *pos, depth + 1)?;
                nodes.push(Node::Unless {
                    expr: expr.clone(),
                    then_body,
                    else_body,
                });
            }
        }
    }
    if let Some(close) = expected_close {
        return Err(TemplateError::Syntax {
            position: tokens.len(),
            message: format!("unclosed {{{{#{close}}}}} block"),
        });
    }
    Ok((nodes, None))
}

fn parse_branch_block(
    tokens: &[Token],
    cursor: &mut usize,
    tag_name: &str,
    open_pos: usize,
    depth: usize,
) -> Result<(Vec<Node>, Vec<Node>), TemplateError> {
    let (primary, stop) = parse_block(tokens, cursor, Some(tag_name), depth)?;
    match stop {
        Some((ref kind, _)) if kind == "else" => {
            let (secondary, end_stop) = parse_block(tokens, cursor, Some(tag_name), depth)?;
            match end_stop {
                Some((ref end_kind, _)) if end_kind.strip_prefix('/') == Some(tag_name) => {
                    Ok((primary, secondary))
                }
                Some((_, pos)) => Err(TemplateError::Syntax {
                    position: pos,
                    message: format!("duplicate {{{{else}}}} in {{{{#{tag_name}}}}}"),
                }),
                None => Err(TemplateError::Syntax {
                    position: open_pos,
                    message: format!("unclosed {{{{#{tag_name}}}}} block"),
                }),
            }
        }
        Some((ref kind, _)) if kind.strip_prefix('/') == Some(tag_name) => {
            Ok((primary, Vec::new()))
        }
        _ => Err(TemplateError::Syntax {
            position: open_pos,
            message: format!("unclosed {{{{#{tag_name}}}}} block"),
        }),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EscapeMode {
    Html,
    Xml,
}

struct ScopeFrame<'a> {
    value: &'a TemplateValue,
    index: Option<usize>,
    first: bool,
    last: bool,
    key: Option<&'a str>,
}

fn render_nodes(
    nodes: &[Node],
    root: &TemplateValue,
    escape: EscapeMode,
) -> Result<String, TemplateError> {
    let mut scopes = vec![ScopeFrame {
        value: root,
        index: None,
        first: false,
        last: false,
        key: None,
    }];
    let mut out = String::new();
    eval_nodes(nodes, &mut scopes, escape, &mut out)?;
    Ok(out)
}

fn eval_nodes<'a>(
    nodes: &[Node],
    scopes: &mut Vec<ScopeFrame<'a>>,
    escape: EscapeMode,
    out: &mut String,
) -> Result<(), TemplateError> {
    for node in nodes {
        if out.len() > MAX_OUTPUT_BYTES {
            return Err(TemplateError::LimitExceeded("rendered template output"));
        }
        match node {
            Node::Text(text) => out.push_str(text),
            Node::Var { path, raw } => {
                let text = resolve_to_string(scopes, path);
                if *raw {
                    out.push_str(&text);
                } else {
                    push_escaped(out, &text, escape);
                }
            }
            Node::If {
                expr,
                then_body,
                else_body,
            } => {
                if eval_truthy(scopes, expr) {
                    eval_nodes(then_body, scopes, escape, out)?;
                } else {
                    eval_nodes(else_body, scopes, escape, out)?;
                }
            }
            Node::Unless {
                expr,
                then_body,
                else_body,
            } => {
                if !eval_truthy(scopes, expr) {
                    eval_nodes(then_body, scopes, escape, out)?;
                } else {
                    eval_nodes(else_body, scopes, escape, out)?;
                }
            }
            Node::Each {
                path,
                body,
                else_body,
            } => match resolve_value(scopes, path) {
                Some(TemplateValue::Array(items)) if !items.is_empty() => {
                    let len = items.len();
                    for (idx, item) in items.iter().enumerate() {
                        scopes.push(ScopeFrame {
                            value: item,
                            index: Some(idx),
                            first: idx == 0,
                            last: idx + 1 == len,
                            key: None,
                        });
                        eval_nodes(body, scopes, escape, out)?;
                        scopes.pop();
                    }
                }
                Some(TemplateValue::Object(map)) if !map.is_empty() => {
                    let len = map.len();
                    for (idx, (k, v)) in map.iter().enumerate() {
                        scopes.push(ScopeFrame {
                            value: v,
                            index: Some(idx),
                            first: idx == 0,
                            last: idx + 1 == len,
                            key: Some(k.as_str()),
                        });
                        eval_nodes(body, scopes, escape, out)?;
                        scopes.pop();
                    }
                }
                _ => {
                    eval_nodes(else_body, scopes, escape, out)?;
                }
            },
        }
    }
    Ok(())
}

fn eval_truthy(scopes: &[ScopeFrame<'_>], expr: &str) -> bool {
    let trimmed = expr.trim();
    match trimmed {
        "@first" => scopes.last().is_some_and(|f| f.first),
        "@last" => scopes.last().is_some_and(|f| f.last),
        "@index" => scopes.last().and_then(|f| f.index).is_some(),
        "@key" => scopes.last().and_then(|f| f.key).is_some(),
        _ => resolve_value(scopes, trimmed).is_some_and(TemplateValue::is_truthy),
    }
}

fn resolve_to_string(scopes: &[ScopeFrame<'_>], path: &str) -> String {
    match path.trim() {
        "@index" => scopes
            .last()
            .and_then(|f| f.index)
            .map_or_else(String::new, |i| i.to_string()),
        "@first" => scopes.last().is_some_and(|f| f.first).to_string(),
        "@last" => scopes.last().is_some_and(|f| f.last).to_string(),
        "@key" => scopes
            .last()
            .and_then(|f| f.key)
            .unwrap_or_default()
            .to_owned(),
        other => resolve_value(scopes, other)
            .map(TemplateValue::to_display_string)
            .unwrap_or_default(),
    }
}

fn resolve_value<'a>(scopes: &[ScopeFrame<'a>], path: &str) -> Option<&'a TemplateValue> {
    let mut rest = path.trim();
    let mut up = 0_usize;
    while let Some(after) = rest.strip_prefix("../") {
        up += 1;
        rest = after;
    }
    if up > 0 {
        let target_idx = scopes.len().checked_sub(1 + up)?;
        return scopes[target_idx].value.get_path(rest);
    }
    if rest == "." || rest == "this" {
        return scopes.last().map(|f| f.value);
    }
    if let Some(after_this) = rest.strip_prefix("this.") {
        return scopes.last()?.value.get_path(after_this);
    }
    for frame in scopes.iter().rev() {
        if let Some(found) = frame.value.get_path(rest) {
            return Some(found);
        }
    }
    None
}

fn push_escaped(out: &mut String, text: &str, mode: EscapeMode) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => match mode {
                EscapeMode::Html => out.push_str("&#39;"),
                EscapeMode::Xml => out.push_str("&apos;"),
            },
            _ => out.push(ch),
        }
    }
}

// ============================================================================
// DOCX XML run coalescing & standalone block-paragraph lifting
// ============================================================================

#[derive(Debug, Clone)]
struct WtSpan {
    content_start: usize,
    content_end: usize,
}

/// Merges `{{...}}` and `{{{...}}}` template tags split across multiple `<w:t>` runs inside the
/// same `<w:p>` paragraph so template parsing sees intact placeholders.
fn coalesce_split_docx_runs(xml: &str) -> String {
    let bytes = xml.as_bytes();
    let mut para_stack: Vec<Vec<WtSpan>> = Vec::new();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut pos = 0_usize;

    while pos < bytes.len() {
        let Some(lt_rel) = xml[pos..].find('<') else {
            break;
        };
        let tag_start = pos + lt_rel;
        let rest = &xml[tag_start..];
        let Some(gt_rel) = rest.find('>') else {
            break;
        };
        let tag_end = tag_start + gt_rel + 1;
        let tag_body = &xml[tag_start + 1..tag_end - 1];
        let is_self_closing = tag_body.ends_with('/');

        if is_tag(tag_body, "w:p") {
            if !is_self_closing {
                para_stack.push(Vec::new());
            }
            pos = tag_end;
        } else if tag_body.trim() == "/w:p" {
            if let Some(spans) = para_stack.pop() {
                coalesce_paragraph_spans(xml, &spans, &mut edits);
            }
            pos = tag_end;
        } else if is_tag(tag_body, "w:t") && !is_self_closing {
            if let Some(close_rel) = xml[tag_end..].find("</w:t>") {
                let content_end = tag_end + close_rel;
                if let Some(top) = para_stack.last_mut() {
                    top.push(WtSpan {
                        content_start: tag_end,
                        content_end,
                    });
                }
                pos = content_end + "</w:t>".len();
            } else {
                pos = tag_end;
            }
        } else {
            pos = tag_end;
        }
    }

    if edits.is_empty() {
        return xml.to_owned();
    }
    edits.sort_by_key(|(start, _, _)| *start);
    let mut out = String::with_capacity(xml.len() + 64);
    let mut cursor = 0_usize;
    for (start, end, replacement) in edits {
        if start >= cursor && end <= xml.len() {
            out.push_str(&xml[cursor..start]);
            out.push_str(&replacement);
            cursor = end;
        }
    }
    out.push_str(&xml[cursor..]);
    out
}

fn is_tag(tag_body: &str, name: &str) -> bool {
    let Some(rest) = tag_body.strip_prefix(name) else {
        return false;
    };
    rest.is_empty() || rest.starts_with('/') || rest.starts_with(|c: char| c.is_ascii_whitespace())
}

fn coalesce_paragraph_spans(xml: &str, spans: &[WtSpan], edits: &mut Vec<(usize, usize, String)>) {
    if spans.len() < 2 {
        return;
    }
    let mut concat = String::new();
    let mut byte_owner: Vec<usize> = Vec::new();
    for (idx, span) in spans.iter().enumerate() {
        let slice = &xml[span.content_start..span.content_end];
        concat.push_str(slice);
        byte_owner.extend(std::iter::repeat_n(idx, slice.len()));
    }
    if !concat.contains("{{") {
        return;
    }

    // Locate every template tag in `concat`.
    let mut cross_tags: Vec<(usize, usize)> = Vec::new();
    let mut scan = 0_usize;
    while scan < concat.len() {
        let Some(rel) = concat[scan..].find("{{") else {
            break;
        };
        let start = scan + rel;
        let is_raw = concat[start..].starts_with("{{{");
        let (open_len, close_delim) = if is_raw { (3, "}}}") } else { (2, "}}") };
        let body = start + open_len;
        let Some(close_rel) = concat[body..].find(close_delim) else {
            break;
        };
        let end = body + close_rel + close_delim.len();
        if byte_owner[start] != byte_owner[end - 1] {
            cross_tags.push((start, end));
        }
        scan = end;
    }

    if cross_tags.is_empty() {
        return;
    }

    let mut rebuilt = vec![String::new(); spans.len()];
    let mut pos = 0_usize;
    let mut tag_idx = 0_usize;
    while pos < concat.len() {
        if let Some(&(ts, te)) = cross_tags.get(tag_idx)
            && pos == ts
        {
            let owner = byte_owner[ts];
            rebuilt[owner].push_str(&concat[ts..te]);
            pos = te;
            tag_idx += 1;
            continue;
        }
        let ch = concat[pos..].chars().next().unwrap_or('\0');
        let owner = byte_owner[pos];
        rebuilt[owner].push(ch);
        pos += ch.len_utf8();
    }

    for (span, new_text) in spans.iter().zip(rebuilt) {
        let orig = &xml[span.content_start..span.content_end];
        if orig != new_text {
            edits.push((span.content_start, span.content_end, new_text));
        }
    }
}

/// Replaces `<w:p ...>...</w:p>` paragraphs whose entire visible text is a single block directive
/// (`{{#each ...}}`, `{{/each}}`, `{{#if ...}}`, `{{else}}`, `{{/if}}`, `{{#unless ...}}`,
/// `{{/unless}}`) with the directive itself so repeating paragraphs produce clean `OOXML`.
fn lift_standalone_block_paragraphs(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut pos = 0_usize;

    while pos < xml.len() {
        let Some(rel) = xml[pos..].find("<w:p") else {
            out.push_str(&xml[pos..]);
            break;
        };
        let start = pos + rel;
        let after_wp = &xml[start + 4..];
        let is_para = after_wp
            .chars()
            .next()
            .is_some_and(|c| c == '>' || c == '/' || c.is_ascii_whitespace());
        if !is_para {
            out.push_str(&xml[pos..start + 4]);
            pos = start + 4;
            continue;
        }
        let Some(open_gt) = xml[start..].find('>') else {
            out.push_str(&xml[pos..]);
            break;
        };
        if xml[start..start + open_gt].ends_with('/') {
            let end = start + open_gt + 1;
            out.push_str(&xml[pos..end]);
            pos = end;
            continue;
        }
        let Some(close_rel) = xml[start..].find("</w:p>") else {
            out.push_str(&xml[pos..]);
            break;
        };
        let end = start + close_rel + "</w:p>".len();
        let para_xml = &xml[start..end];
        // Skip paragraphs that contain nested `<w:p` (e.g. drawing textboxes).
        let has_nested_p = para_xml[4..].contains("<w:p>") || para_xml[4..].contains("<w:p ");
        if !has_nested_p && let Some(directive) = extract_sole_block_directive(para_xml) {
            out.push_str(&xml[pos..start]);
            out.push_str(&directive);
            pos = end;
            continue;
        }
        out.push_str(&xml[pos..end]);
        pos = end;
    }

    out
}

fn extract_sole_block_directive(para_xml: &str) -> Option<String> {
    let mut text = String::new();
    let mut pos = 0_usize;
    while pos < para_xml.len() {
        let Some(rel) = para_xml[pos..].find("<w:t") else {
            break;
        };
        let start = pos + rel;
        let next = para_xml[start + 4..].chars().next();
        if !matches!(next, Some('>' | ' ' | '\t' | '\r' | '\n')) {
            pos = start + 4;
            continue;
        }
        let gt = para_xml[start..].find('>')?;
        if para_xml[start..start + gt].ends_with('/') {
            pos = start + gt + 1;
            continue;
        }
        let body_start = start + gt + 1;
        let close = para_xml[body_start..].find("</w:t>")?;
        text.push_str(&para_xml[body_start..body_start + close]);
        pos = body_start + close + "</w:t>".len();
    }
    let trimmed = text.trim();
    if !trimmed.starts_with("{{") || !trimmed.ends_with("}}") {
        return None;
    }
    // Must be a single tag with no additional `{{` or `}}` inside.
    let inner = &trimmed[2..trimmed.len() - 2];
    if inner.contains("{{") || inner.contains("}}") {
        return None;
    }
    let inner_trimmed = inner.trim();
    let is_directive = starts_with_keyword(inner_trimmed, "#each")
        || starts_with_keyword(inner_trimmed, "#if")
        || starts_with_keyword(inner_trimmed, "#unless")
        || inner_trimmed == "else"
        || inner_trimmed == "/each"
        || inner_trimmed == "/if"
        || inner_trimmed == "/unless";
    is_directive.then(|| trimmed.to_owned())
}

fn starts_with_keyword(text: &str, keyword: &str) -> bool {
    text.strip_prefix(keyword)
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_whitespace()))
}

// ============================================================================
// Pure-Rust ZIP writer (Stored + RFC 1951 Deflate)
// ============================================================================

static CRC32_TABLE: [u32; 256] = {
    let mut table = [0_u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0_u32, |crc, &byte| {
        CRC32_TABLE[usize::from((crc as u8) ^ byte)] ^ (crc >> 8)
    })
}

fn write_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    struct CentralRecord {
        name: Vec<u8>,
        method: u16,
        crc: u32,
        compressed_len: u32,
        uncompressed_len: u32,
        local_offset: u32,
    }

    let mut out = Vec::new();
    let mut central = Vec::with_capacity(entries.len());

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let checksum = crc32(data);
        let zlib = encode_flate(data, 6);
        let raw_deflate = (zlib.len() >= 6 && (zlib[0] & 0x0F) == 8 && (zlib[1] & 0x20) == 0)
            .then(|| &zlib[2..zlib.len() - 4]);

        let (method, payload): (u16, &[u8]) = match raw_deflate {
            Some(deflated) if deflated.len() < data.len() => (8, deflated),
            _ => (0, data.as_slice()),
        };

        let local_offset = out.len() as u32;
        let comp_len = payload.len() as u32;
        let uncomp_len = data.len() as u32;

        // Local file header (30 bytes + name).
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20_u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&0x0800_u16.to_le_bytes()); // UTF-8 filename flag
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0_u16.to_le_bytes()); // mod date
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.extend_from_slice(&uncomp_len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(payload);

        central.push(CentralRecord {
            name: name_bytes.to_vec(),
            method,
            crc: checksum,
            compressed_len: comp_len,
            uncompressed_len: uncomp_len,
            local_offset,
        });
    }

    let cd_offset = out.len() as u32;
    for rec in &central {
        out.extend_from_slice(b"PK\x01\x02");
        out.extend_from_slice(&20_u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800_u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&rec.method.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&rec.crc.to_le_bytes());
        out.extend_from_slice(&rec.compressed_len.to_le_bytes());
        out.extend_from_slice(&rec.uncompressed_len.to_le_bytes());
        out.extend_from_slice(&(rec.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0_u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0_u16.to_le_bytes()); // disk start
        out.extend_from_slice(&0_u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0_u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&rec.local_offset.to_le_bytes());
        out.extend_from_slice(&rec.name);
    }

    let cd_size = (out.len() as u32).saturating_sub(cd_offset);
    let count = central.len() as u16;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0_u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0_u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes()); // comment len

    out
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<TemplateError>();
    assert_shared::<TemplateValue>();
};

#[cfg(test)]
mod tests {
    use rupdf_core::CancelToken;
    use rupdf_font::FontLibrary;

    use super::*;
    use crate::OpenOptions;

    fn minimal_docx(doc_xml: &str, header_xml: Option<&str>, footer_xml: Option<&str>) -> Vec<u8> {
        let mut entries = vec![
            (
                "[Content_Types].xml".to_owned(),
                b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                  <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
                  <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
                  <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
                  <Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
                  </Types>"
                    .to_vec(),
            ),
            (
                "_rels/.rels".to_owned(),
                b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                  <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
                  <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/>\
                  </Relationships>"
                    .to_vec(),
            ),
            ("word/document.xml".to_owned(), doc_xml.as_bytes().to_vec()),
        ];
        if let Some(hdr) = header_xml {
            entries.push(("word/header1.xml".to_owned(), hdr.as_bytes().to_vec()));
        }
        if let Some(ftr) = footer_xml {
            entries.push(("word/footer1.xml".to_owned(), ftr.as_bytes().to_vec()));
        }
        write_zip(&entries)
    }

    #[test]
    fn renders_html_template_with_escaping_raw_each_if_and_unless() {
        let html = "\
<h1>{{company.name}}</h1>\
<div>{{{badge_html}}}</div>\
{{#if paid}}<p>PAID</p>{{else}}<p>DUE</p>{{/if}}\
{{#unless archived}}<span>ACTIVE</span>{{/unless}}\
<ul>{{#each items}}<li>{{@index}}: {{this.label}} ({{../currency}})</li>{{/each}}</ul>\
<p>{{#each tags}}{{this}} {{/each}}</p>";

        let json = r#"{
            "company": { "name": "A & B <Corp>" },
            "badge_html": "<strong>VIP</strong>",
            "paid": true,
            "archived": false,
            "currency": "USD",
            "items": [
                { "label": "Widget" },
                { "label": "Gadget" }
            ],
            "tags": ["alpha", "beta"]
        }"#;

        let out = render_html_template(html, json).expect("renders HTML");
        assert!(out.contains("<h1>A &amp; B &lt;Corp&gt;</h1>"));
        assert!(out.contains("<div><strong>VIP</strong></div>"));
        assert!(out.contains("<p>PAID</p>"));
        assert!(!out.contains("<p>DUE</p>"));
        assert!(out.contains("<span>ACTIVE</span>"));
        assert!(out.contains("<li>0: Widget (USD)</li>"));
        assert!(out.contains("<li>1: Gadget (USD)</li>"));
        assert!(out.contains("<p>alpha beta </p>"));
    }

    #[test]
    fn renders_docx_template_merging_split_runs_headers_footers_and_loops() {
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:t>Hello </w:t></w:r>
      <w:r><w:t>{{</w:t></w:r>
      <w:proofErr w:type="spellStart"/>
      <w:r><w:t>client.</w:t></w:r>
      <w:r><w:t>name}}</w:t></w:r>
      <w:r><w:t>!</w:t></w:r>
    </w:p>
    <w:p><w:r><w:t>{{#each rows}}</w:t></w:r></w:p>
    <w:p><w:r><w:t>Row {{@index}}: {{title}}</w:t></w:r></w:p>
    <w:p><w:r><w:t>{{/each}}</w:t></w:r></w:p>
  </w:body>
</w:document>"#;

        let header_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:p><w:r><w:t>Doc {{doc_id}}</w:t></w:r></w:p>
</w:hdr>"#;

        let footer_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:ftr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:p><w:r><w:t>{{#unless draft}}Final{{/unless}}</w:t></w:r></w:p>
</w:ftr>"#;

        let docx = minimal_docx(doc_xml, Some(header_xml), Some(footer_xml));
        let data = r#"{
            "doc_id": 42,
            "draft": false,
            "client": { "name": "R&D <Team>" },
            "rows": [
                { "title": "First" },
                { "title": "Second" }
            ]
        }"#;

        let rendered = render_docx_template(&docx, data).expect("renders DOCX");
        let zip = ZipArchive::new(Arc::from(rendered.clone())).expect("valid output ZIP");
        let out_doc = String::from_utf8(zip.read("word/document.xml", 1 << 20).expect("doc xml"))
            .expect("utf8");
        let out_hdr = String::from_utf8(zip.read("word/header1.xml", 1 << 20).expect("hdr xml"))
            .expect("utf8");
        let out_ftr = String::from_utf8(zip.read("word/footer1.xml", 1 << 20).expect("ftr xml"))
            .expect("utf8");

        assert!(out_doc.contains("Hello "));
        assert!(out_doc.contains("R&amp;D &lt;Team&gt;"));
        assert!(out_doc.contains("Row 0: First"));
        assert!(out_doc.contains("Row 1: Second"));
        assert!(!out_doc.contains("{{"));
        assert!(out_hdr.contains("Doc 42"));
        assert!(out_ftr.contains("Final"));

        // Verify the rendered DOCX opens cleanly through RuPDF's own DOCX reader.
        let open_opts = OpenOptions {
            fonts: Arc::new(FontLibrary::bundled()),
            ..OpenOptions::default()
        };
        let opened = crate::books::docx::open(Arc::from(rendered), &open_opts)
            .expect("rendered DOCX opens in reflow reader");
        assert!(opened.page_count(&CancelToken::new()).expect("pages") >= 1);
    }

    #[test]
    fn rejects_invalid_json_and_unclosed_blocks() {
        assert!(matches!(
            render_html_template("{{a}}", "{bad json}"),
            Err(TemplateError::InvalidJson { .. })
        ));
        assert!(matches!(
            render_html_template("{{#if ok}}hi", r#"{"ok":true}"#),
            Err(TemplateError::Syntax { .. })
        ));
        assert!(matches!(
            render_html_template("{{#if ok}}hi{{/each}}", r#"{"ok":true}"#),
            Err(TemplateError::Syntax { .. })
        ));
    }

    #[test]
    fn parses_json_unicode_surrogate_pairs_and_numbers() {
        let val = TemplateValue::parse_json(r#"{"emoji":"\uD83D\uDE00","int":42,"flt":3.5}"#)
            .expect("parses json");
        assert_eq!(
            val.get_path("emoji").map(TemplateValue::to_display_string),
            Some("\u{1F600}".to_owned())
        );
        assert_eq!(
            val.get_path("int").map(TemplateValue::to_display_string),
            Some("42".to_owned())
        );
        assert_eq!(
            val.get_path("flt").map(TemplateValue::to_display_string),
            Some("3.5".to_owned())
        );
    }
}
