//! Batch `AcroForm` filling from `CSV` (`RFC 4180`) and `JSON` record sets (`E-30`).
//!
//! [`parse_csv_records`] and [`parse_json_records`] parse tabular or structured data without
//! external dependencies, and [`multifill_forms`] populates a template PDF into one independent
//! [`File`] per record with regenerated widget appearances and optional form flattening via
//! [`crate::protect::bake`].

use std::collections::BTreeMap;

use rupdf_core::CancelToken;

use crate::interactive::appearance::Appearances;
use crate::interactive::error::InteractiveError;
use crate::interactive::form::{Field, FieldKind, FieldValue, Form, FormEdit, WritePolicy};
use crate::protect::{BakeOptions, ProtectError, bake};
use crate::resource::LoaderOptions;
use crate::syntax::{Edit, File};

/// Maximum JSON nesting depth accepted by [`parse_json_records`].
const MAX_JSON_DEPTH: usize = 64;

/// Whether filled forms remain interactive or are flattened into page contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum FlattenMode {
    /// Keep interactive form fields editable after filling.
    #[default]
    KeepEditable,
    /// Flatten filled form widgets permanently into page contents while preserving annotations.
    FlattenForms,
    /// Flatten both form widgets and non-widget annotations permanently into page contents.
    FlattenAll,
}

/// How [`multifill_forms`] responds when a record contains a field name absent from the template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum UnknownFieldPolicy {
    /// Silently skip keys that do not match any field in the template PDF.
    #[default]
    Ignore,
    /// Fail with [`InteractiveError::NoSuchField`] when a key does not match any template field.
    Error,
}

/// Options controlling [`multifill_forms`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct MultifillOptions {
    /// Whether read-only fields reject writes or accept programmatic fills.
    pub write_policy: WritePolicy,
    /// Whether to leave forms editable or bake widgets into page contents.
    pub flatten: FlattenMode,
    /// How keys missing from the template form are handled.
    pub unknown_fields: UnknownFieldPolicy,
    /// Font and `CMap` loader options used when generating widget appearances.
    pub loader: LoaderOptions,
}

/// Parses an `RFC 4180` comma-separated values (`CSV`) table whose first row names the form fields.
///
/// Supports UTF-8 BOM stripping, `\r\n` / `\n` / `\r` line endings, quoted fields containing
/// commas or embedded newlines, and doubled quotes (`""`). Completely empty trailing lines are
/// ignored.
///
/// # Errors
///
/// Returns [`InteractiveError::InvalidData`] if the header row is missing/empty or a quoted field
/// is unterminated.
pub fn parse_csv_records(csv: &str) -> Result<Vec<BTreeMap<String, String>>, InteractiveError> {
    let input = csv.strip_prefix('\u{FEFF}').unwrap_or(csv);
    let rows = parse_csv_rows(input)?;
    let Some((header, body)) = rows.split_first() else {
        return Ok(Vec::new());
    };
    if header.is_empty() || header.iter().all(|h| h.trim().is_empty()) {
        return Err(InteractiveError::InvalidData("CSV header row is empty"));
    }

    let keys: Vec<&str> = header.iter().map(|h| h.trim()).collect();
    let mut records = Vec::with_capacity(body.len());

    for row in body {
        // Ignore completely empty blank lines (e.g., trailing newline).
        if row.len() == 1 && row[0].is_empty() {
            continue;
        }
        let mut map = BTreeMap::new();
        for (idx, &key) in keys.iter().enumerate() {
            if key.is_empty() {
                continue;
            }
            let val = row.get(idx).cloned().unwrap_or_default();
            map.insert(key.to_owned(), val);
        }
        records.push(map);
    }

    Ok(records)
}

fn parse_csv_rows(input: &str) -> Result<Vec<Vec<String>>, InteractiveError> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = input.chars().peekable();
    let mut in_quotes = false;
    let mut at_field_start = true;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }

        match ch {
            '"' if at_field_start => {
                in_quotes = true;
                at_field_start = false;
            }
            ',' => {
                current_row.push(std::mem::take(&mut field));
                at_field_start = true;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                current_row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut current_row));
                at_field_start = true;
            }
            '\n' => {
                current_row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut current_row));
                at_field_start = true;
            }
            other => {
                field.push(other);
                at_field_start = false;
            }
        }
    }

    if in_quotes {
        return Err(InteractiveError::InvalidData(
            "unterminated quoted field in CSV",
        ));
    }

    if !current_row.is_empty() || !field.is_empty() {
        current_row.push(field);
        rows.push(current_row);
    }

    Ok(rows)
}

/// Parses a `JSON` array of flat field-value objects (or a single `JSON` object) into fill records.
///
/// String, boolean, integer, floating-point, and null values are converted into form strings;
/// arrays of primitive values are joined with `"; "` so multi-select list boxes can consume them.
///
/// # Errors
///
/// Returns [`InteractiveError::InvalidData`] if `json` is malformed or contains unsupported nested
/// structures.
pub fn parse_json_records(json: &str) -> Result<Vec<BTreeMap<String, String>>, InteractiveError> {
    let mut parser = SimpleJsonParser {
        src: json.strip_prefix('\u{FEFF}').unwrap_or(json).as_bytes(),
        pos: 0,
    };
    let root = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.src.len() {
        return Err(InteractiveError::InvalidData(
            "trailing characters after JSON records",
        ));
    }

    match root {
        SimpleJson::Array(items) => {
            let mut records = Vec::with_capacity(items.len());
            for item in items {
                records.push(json_object_to_record(item)?);
            }
            Ok(records)
        }
        obj @ SimpleJson::Object(_) => Ok(vec![json_object_to_record(obj)?]),
        _ => Err(InteractiveError::InvalidData(
            "JSON records must be an object or an array of objects",
        )),
    }
}

fn json_object_to_record(val: SimpleJson) -> Result<BTreeMap<String, String>, InteractiveError> {
    let SimpleJson::Object(entries) = val else {
        return Err(InteractiveError::InvalidData(
            "each JSON record must be a JSON object",
        ));
    };
    let mut record = BTreeMap::new();
    for (k, v) in entries {
        let text = match v {
            SimpleJson::Null => String::new(),
            SimpleJson::Bool(b) => if b { "true" } else { "false" }.to_owned(),
            SimpleJson::Number(n) => n,
            SimpleJson::Str(s) => s,
            SimpleJson::Array(items) => {
                let mut parts = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        SimpleJson::Str(s) => parts.push(s),
                        SimpleJson::Number(n) => parts.push(n),
                        SimpleJson::Bool(b) => {
                            parts.push(if b { "true" } else { "false" }.to_owned());
                        }
                        SimpleJson::Null => {}
                        SimpleJson::Array(_) | SimpleJson::Object(_) => {
                            return Err(InteractiveError::InvalidData(
                                "nested objects/arrays are not supported in form field records",
                            ));
                        }
                    }
                }
                parts.join("; ")
            }
            SimpleJson::Object(_) => {
                return Err(InteractiveError::InvalidData(
                    "nested objects are not supported as form field values",
                ));
            }
        };
        record.insert(k, text);
    }
    Ok(record)
}

/// Fills `template` once for each entry in `records`, regenerating appearances and optionally
/// flattening widgets into page contents.
///
/// Each record produces an independent [`File`] snapshot derived from a fresh [`Edit`] on
/// `template`.
///
/// # Errors
///
/// Returns [`InteractiveError`] if a field value fails validation, an unknown field is encountered
/// under [`UnknownFieldPolicy::Error`], appearance generation fails, or flattening fails.
pub fn multifill_forms(
    template: &File,
    records: &[BTreeMap<String, String>],
    options: &MultifillOptions,
) -> Result<Vec<File>, InteractiveError> {
    let template_form = Form::new(template);
    let mut results = Vec::with_capacity(records.len());

    for record in records {
        let mut edit = Edit::new(template);
        let mut appearances = Appearances::new(options.loader.clone());

        for (field_name, raw_value) in record {
            let Some(field) = template_form.find(field_name) else {
                if options.unknown_fields == UnknownFieldPolicy::Error {
                    return Err(InteractiveError::NoSuchField(field_name.clone()));
                }
                continue;
            };
            let Some(field_id) = field.id() else {
                continue;
            };
            let Some(kind) = field.kind() else {
                continue;
            };
            if matches!(kind, FieldKind::PushButton | FieldKind::Signature) {
                continue;
            }

            let typed_value = coerce_field_value(&field, kind, raw_value);
            FormEdit::new(&mut edit).set_value(
                field_id,
                &typed_value,
                options.write_policy,
                &mut appearances,
            )?;
        }

        appearances.finish(&mut edit)?;
        let filled = edit.commit();

        let final_file = match options.flatten {
            FlattenMode::KeepEditable => filled,
            FlattenMode::FlattenForms | FlattenMode::FlattenAll => {
                let bake_opts = BakeOptions {
                    annotations: options.flatten == FlattenMode::FlattenAll,
                    forms: true,
                    ..BakeOptions::default()
                };
                let (baked, _) =
                    bake(&filled, &bake_opts, &CancelToken::new()).map_err(|err| match err {
                        ProtectError::Syntax(s) => InteractiveError::Syntax(s),
                        _ => InteractiveError::InvalidData("flattening filled form failed"),
                    })?;
                baked
            }
        };

        results.push(final_file);
    }

    Ok(results)
}

fn coerce_field_value(field: &Field, kind: FieldKind, raw: &str) -> FieldValue {
    match kind {
        FieldKind::CheckBox | FieldKind::RadioGroup => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("off")
                || trimmed.eq_ignore_ascii_case("false")
                || trimmed.eq_ignore_ascii_case("no")
                || trimmed == "0"
            {
                FieldValue::Button("Off".to_owned())
            } else if trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("yes")
                || trimmed.eq_ignore_ascii_case("on")
                || trimmed.eq_ignore_ascii_case("checked")
                || trimmed == "1"
            {
                let on_state = field
                    .widgets()
                    .first()
                    .map_or_else(|| "Yes".to_owned(), |w| w.on_state());
                FieldValue::Button(on_state)
            } else {
                FieldValue::Button(trimmed.to_owned())
            }
        }
        FieldKind::ListBox if field.is_multi_select() => {
            let sep = if raw.contains(';') { ';' } else { ',' };
            let items: Vec<String> = raw
                .split(sep)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if items.is_empty() {
                FieldValue::None
            } else {
                FieldValue::Choices(items)
            }
        }
        FieldKind::Text | FieldKind::ComboBox | FieldKind::ListBox => {
            FieldValue::Text(raw.to_owned())
        }
        FieldKind::PushButton | FieldKind::Signature => FieldValue::None,
    }
}

// =========================================================================
// Minimal Zero-Dep JSON Parser for Form Records
// =========================================================================

enum SimpleJson {
    Null,
    Bool(bool),
    Number(String),
    Str(String),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
}

struct SimpleJsonParser<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> SimpleJsonParser<'a> {
    fn skip_ws(&mut self) {
        while self
            .src
            .get(self.pos)
            .is_some_and(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<SimpleJson, InteractiveError> {
        if depth > MAX_JSON_DEPTH {
            return Err(InteractiveError::InvalidData("JSON nesting too deep"));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal(b"null", SimpleJson::Null),
            Some(b't') => self.parse_literal(b"true", SimpleJson::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", SimpleJson::Bool(false)),
            Some(b'"') => Ok(SimpleJson::Str(self.parse_string()?)),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(InteractiveError::InvalidData("unexpected token in JSON")),
        }
    }

    fn parse_literal(
        &mut self,
        lit: &[u8],
        val: SimpleJson,
    ) -> Result<SimpleJson, InteractiveError> {
        if self.src.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(InteractiveError::InvalidData("invalid JSON literal"))
        }
    }

    fn parse_string(&mut self) -> Result<String, InteractiveError> {
        if self.peek() != Some(b'"') {
            return Err(InteractiveError::InvalidData("expected JSON string"));
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.src.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self
                        .src
                        .get(self.pos)
                        .ok_or(InteractiveError::InvalidData("unterminated escape in JSON"))?;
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
                                if self.src.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(InteractiveError::InvalidData(
                                        "unpaired high surrogate in JSON string",
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(InteractiveError::InvalidData(
                                        "invalid low surrogate in JSON string",
                                    ));
                                }
                                let scalar = 0x10000
                                    + ((u32::from(code - 0xD800) << 10) | u32::from(low - 0xDC00));
                                let ch = char::from_u32(scalar).ok_or(
                                    InteractiveError::InvalidData("invalid unicode escape"),
                                )?;
                                out.push(ch);
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or(
                                    InteractiveError::InvalidData("invalid unicode escape"),
                                )?;
                                out.push(ch);
                            }
                        }
                        _ => return Err(InteractiveError::InvalidData("invalid JSON escape")),
                    }
                }
                c if c < 0x20 => {
                    return Err(InteractiveError::InvalidData(
                        "unescaped control character in JSON string",
                    ));
                }
                _ => {
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.src[start..])
                        .map_err(|_| InteractiveError::InvalidData("invalid UTF-8 in JSON"))?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or(InteractiveError::InvalidData("invalid UTF-8 in JSON"))?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err(InteractiveError::InvalidData("unterminated JSON string"))
    }

    fn parse_hex4(&mut self) -> Result<u16, InteractiveError> {
        let bytes = self
            .src
            .get(self.pos..self.pos + 4)
            .ok_or(InteractiveError::InvalidData("truncated unicode escape"))?;
        self.pos += 4;
        let mut val = 0_u16;
        for &b in bytes {
            let digit = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return Err(InteractiveError::InvalidData("invalid hex digit in JSON")),
            };
            val = (val << 4) | u16::from(digit);
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<SimpleJson, InteractiveError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let d0 = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == d0 {
            return Err(InteractiveError::InvalidData("invalid JSON number"));
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let f0 = self.pos;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == f0 {
                return Err(InteractiveError::InvalidData("invalid fraction in JSON"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let e0 = self.pos;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == e0 {
                return Err(InteractiveError::InvalidData("invalid exponent in JSON"));
            }
        }
        let text = std::str::from_utf8(&self.src[start..self.pos])
            .map_err(|_| InteractiveError::InvalidData("invalid UTF-8 in JSON number"))?;
        Ok(SimpleJson::Number(text.to_owned()))
    }

    fn parse_array(&mut self, depth: usize) -> Result<SimpleJson, InteractiveError> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(SimpleJson::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(SimpleJson::Array(items));
                }
                _ => {
                    return Err(InteractiveError::InvalidData(
                        "expected ',' or ']' in JSON array",
                    ));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<SimpleJson, InteractiveError> {
        self.pos += 1;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(SimpleJson::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(InteractiveError::InvalidData("expected ':' in JSON object"));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(SimpleJson::Object(entries));
                }
                _ => {
                    return Err(InteractiveError::InvalidData(
                        "expected ',' or '}' in JSON object",
                    ));
                }
            }
        }
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<FlattenMode>();
    assert_shared::<UnknownFieldPolicy>();
    assert_shared::<MultifillOptions>();
};

#[cfg(test)]
mod tests {
    use rupdf_core::Rect;

    use super::*;
    use crate::interactive::testing::{appearances, one_page};

    fn make_template() -> File {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        FormEdit::new(&mut edit)
            .create_field(
                0,
                "name",
                FieldKind::Text,
                Rect::new(10.0, 10.0, 140.0, 30.0),
                &mut looks,
            )
            .expect("name field");
        FormEdit::new(&mut edit)
            .create_field(
                0,
                "agree",
                FieldKind::CheckBox,
                Rect::new(10.0, 40.0, 30.0, 60.0),
                &mut looks,
            )
            .expect("agree field");
        looks.finish(&mut edit).expect("fonts");
        edit.commit()
    }

    #[test]
    fn parses_rfc4180_csv_with_quotes_commas_and_newlines() {
        let csv = "\u{FEFF}name,note,agree\r\n\"Ada, \"\"Countess\"\"\",\"line1\nline2\",yes\r\nAlan,Plain,no\r\n";
        let records = parse_csv_records(csv).expect("parses csv");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["name"], "Ada, \"Countess\"");
        assert_eq!(records[0]["note"], "line1\nline2");
        assert_eq!(records[0]["agree"], "yes");
        assert_eq!(records[1]["name"], "Alan");
        assert_eq!(records[1]["agree"], "no");
    }

    #[test]
    fn parses_json_array_and_single_object_records() {
        let json = r#"[
            {"name": "Ada", "count": 42, "agree": true},
            {"name": "Grace", "count": null, "agree": false}
        ]"#;
        let records = parse_json_records(json).expect("parses json array");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["name"], "Ada");
        assert_eq!(records[0]["count"], "42");
        assert_eq!(records[0]["agree"], "true");
        assert_eq!(records[1]["count"], "");

        let single = parse_json_records(r#"{"name": "Solo"}"#).expect("parses single");
        assert_eq!(single.len(), 1);
        assert_eq!(single[0]["name"], "Solo");
    }

    #[test]
    fn multifill_populates_and_optionally_flattens_each_record() {
        let template = make_template();
        let records = parse_csv_records("name,agree\nAda,true\nAlan,false\n").expect("csv");

        let editable = multifill_forms(&template, &records, &MultifillOptions::default())
            .expect("fills editable");
        assert_eq!(editable.len(), 2);
        assert_eq!(
            Form::new(&editable[0]).find("name").expect("name").value(),
            FieldValue::Text("Ada".to_owned())
        );
        assert!(
            Form::new(&editable[0])
                .find("agree")
                .expect("agree")
                .is_checked()
        );
        assert_eq!(
            Form::new(&editable[1]).find("name").expect("name").value(),
            FieldValue::Text("Alan".to_owned())
        );
        assert!(
            !Form::new(&editable[1])
                .find("agree")
                .expect("agree")
                .is_checked()
        );

        // Flattened mode bakes widgets into page contents and removes AcroForm.
        let flat_opts = MultifillOptions {
            flatten: FlattenMode::FlattenForms,
            ..MultifillOptions::default()
        };
        let flattened = multifill_forms(&template, &records, &flat_opts).expect("flattens");
        assert_eq!(flattened.len(), 2);
        assert!(!Form::new(&flattened[0]).has_form());
    }
}
