//! Deterministic PDF object formatting and path selector resolution (used by `show`, `info`,
//! and `PDFObject.toString`).

use std::fmt::Write as _;

use rupdf_core::number::format_real;
use rupdf_pdf::syntax::write::{
    Compression, EncryptionChange, Garbage, IdPolicy, StreamMode, WriteMode, WriteOptions,
};
use rupdf_pdf::syntax::{Dict, File, Name, ObjRef, Object, PdfString};

use crate::error::{CliError, CliResult};

/// Maximum nesting depth when formatting PDF objects.
const MAX_FORMAT_DEPTH: usize = 64;

/// Formatting style for serialized PDF objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum FormatStyle {
    /// Single-line compact PDF syntax.
    #[default]
    Compact,
    /// Multi-line indented PDF syntax.
    Pretty,
    /// Single-line `mutool show -g` grep-friendly syntax.
    Grep,
}

/// Formats `object` as PDF syntax.
#[must_use]
pub(crate) fn format_object(object: &Object, style: FormatStyle, ascii: bool) -> String {
    let mut out = String::new();
    write_object(&mut out, object, style, ascii, 0);
    out
}

/// Formats `dict` as PDF syntax.
#[must_use]
pub(crate) fn format_dict(dict: &Dict, style: FormatStyle, ascii: bool) -> String {
    let mut out = String::new();
    write_dict(&mut out, dict, style, ascii, 0);
    out
}

fn write_object(out: &mut String, object: &Object, style: FormatStyle, ascii: bool, depth: usize) {
    if depth >= MAX_FORMAT_DEPTH {
        out.push_str("null");
        return;
    }
    match object {
        Object::Null => out.push_str("null"),
        Object::Bool(true) => out.push_str("true"),
        Object::Bool(false) => out.push_str("false"),
        Object::Int(v) => {
            let _ = write!(out, "{v}");
        }
        Object::Real(r) => match r.text() {
            Some(text) => out.push_str(text),
            None => out.push_str(&format_real(r.value())),
        },
        Object::String(s) => write_string(out, s, ascii),
        Object::Name(n) => write_name(out, n),
        Object::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                write_object(out, item, style, ascii, depth + 1);
            }
            out.push(']');
        }
        Object::Dict(dict) => write_dict(out, dict, style, ascii, depth + 1),
        Object::Stream(stream) => write_dict(out, &stream.dict, style, ascii, depth + 1),
        Object::Reference(id) => {
            let _ = write!(out, "{} {} R", id.number, id.generation);
        }
    }
}

fn write_dict(out: &mut String, dict: &Dict, style: FormatStyle, ascii: bool, depth: usize) {
    if dict.is_empty() {
        out.push_str("<<>>");
        return;
    }
    out.push_str("<<");
    match style {
        FormatStyle::Pretty => {
            let indent = "  ".repeat(depth.max(1));
            let close_indent = "  ".repeat(depth.saturating_sub(1));
            for (key, value) in dict.iter() {
                out.push('\n');
                out.push_str(&indent);
                write_name(out, key);
                out.push(' ');
                write_object(out, value, style, ascii, depth + 1);
            }
            out.push('\n');
            out.push_str(&close_indent);
            out.push_str(">>");
        }
        FormatStyle::Compact | FormatStyle::Grep => {
            for (i, (key, value)) in dict.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                write_name(out, key);
                out.push(' ');
                write_object(out, value, style, ascii, depth + 1);
            }
            out.push_str(">>");
        }
    }
}

fn write_name(out: &mut String, name: &Name) {
    out.push('/');
    for &b in name.as_bytes() {
        let needs_escape = b <= 0x20
            || b >= 0x7F
            || matches!(
                b,
                b'#' | b'%' | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/'
            );
        if needs_escape {
            let _ = write!(out, "#{b:02X}");
        } else {
            out.push(char::from(b));
        }
    }
}

fn write_string(out: &mut String, s: &PdfString, ascii: bool) {
    let bytes = s.as_bytes();
    let force_hex = s.is_hex() || (ascii && bytes.iter().any(|&b| !(0x20..0x7F).contains(&b)));
    if force_hex {
        out.push('<');
        for &b in bytes {
            let _ = write!(out, "{b:02X}");
        }
        out.push('>');
        return;
    }
    out.push('(');
    for &b in bytes {
        match b {
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'(' => out.push_str("\\("),
            b')' => out.push_str("\\)"),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7E => out.push(char::from(b)),
            other => {
                let _ = write!(out, "\\{other:03o}");
            }
        }
    }
    out.push(')');
}

/// Resolves a `mutool show` path selector such as `trailer`, `trailer/Root/Pages/Kids/0`, or
/// `12/Resources/Font` into its target object (and optional indirect object ID).
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the selector root is not `trailer` or a valid object number.
pub(crate) fn resolve_selector(file: &File, selector: &str) -> CliResult<(Option<ObjRef>, Object)> {
    let mut parts = selector.split('/').filter(|s| !s.is_empty());
    let Some(root_part) = parts.next() else {
        return Err(CliError::usage("empty object selector"));
    };

    let (mut current_id, mut current) = if root_part.eq_ignore_ascii_case("trailer") {
        (None, Object::from(file.trailer().clone()))
    } else if let Ok(num) = root_part.parse::<u32>() {
        let id = ObjRef::new(num, 0);
        (Some(id), file.object(id))
    } else {
        return Err(CliError::usage(format!(
            "invalid object selector {selector:?}; expected 'trailer' or an object number"
        )));
    };

    for step in parts {
        let resolved = file.resolve(&current);
        let next = match &resolved {
            Object::Dict(dict) => dict.get(step).cloned().unwrap_or(Object::Null),
            Object::Stream(stream) => stream.dict.get(step).cloned().unwrap_or(Object::Null),
            Object::Array(items) => {
                let idx: usize = step.parse().map_err(|_| {
                    CliError::usage(format!(
                        "expected array index at {step:?} in selector {selector:?}"
                    ))
                })?;
                items.get(idx).cloned().unwrap_or(Object::Null)
            }
            _ => Object::Null,
        };
        current_id = next.as_reference();
        current = if let Some(id) = current_id {
            file.object(id)
        } else {
            next
        };
    }

    Ok((current_id, current))
}

/// Converts a PDF [`Object`] into a structured [`serde_json::Value`] for `--json` output.
#[must_use]
pub(crate) fn object_to_json(object: &Object) -> serde_json::Value {
    object_to_json_depth(object, 0)
}

fn object_to_json_depth(object: &Object, depth: usize) -> serde_json::Value {
    if depth >= MAX_FORMAT_DEPTH {
        return serde_json::Value::Null;
    }
    match object {
        Object::Null => serde_json::Value::Null,
        Object::Bool(b) => serde_json::Value::Bool(*b),
        Object::Int(i) => serde_json::json!(i),
        Object::Real(r) => serde_json::json!(r.value()),
        Object::String(s) => serde_json::Value::String(s.to_text()),
        Object::Name(n) => serde_json::Value::String(format!("/{}", n.to_text())),
        Object::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| object_to_json_depth(item, depth + 1))
                .collect(),
        ),
        Object::Dict(dict) => dict_to_json(dict, depth + 1),
        Object::Stream(stream) => serde_json::json!({
            "dict": dict_to_json(&stream.dict, depth + 1),
            "stream_length": stream.data.len(),
        }),
        Object::Reference(id) => {
            serde_json::Value::String(format!("{} {} R", id.number, id.generation))
        }
    }
}

fn dict_to_json(dict: &Dict, depth: usize) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (k, v) in dict.iter() {
        map.insert(k.to_text().into_owned(), object_to_json_depth(v, depth));
    }
    serde_json::Value::Object(map)
}

/// Parsed `-O <write-options>` flags shared across `merge`, `create`, `clean`, `convert`, and JS `save`.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedPdfWriteOptions {
    /// Underlying syntax writer options.
    pub(crate) write: WriteOptions,
    /// Whether `clean` or `sanitize` content stream rewriting was requested.
    pub(crate) sanitize: bool,
    /// Whether `deduplicate` object/stream deduplication was requested.
    pub(crate) deduplicate: bool,
    /// Whether `subset-fonts` font resubsetting was requested.
    pub(crate) subset_fonts: bool,
}

/// Parses one or more comma-separated `-O` PDF write option strings (`decompress`, `compress`,
/// `compress-fonts`, `compress-images`, `ascii`, `pretty`, `linearize`, `clean`, `sanitize`,
/// `garbage`, `compact`, `deduplicate`, `incremental`, `incremental=no`, `object-streams`, etc.).
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any token or value is unrecognized.
pub(crate) fn parse_pdf_write_options<S: AsRef<str>>(
    option_strings: &[S],
) -> CliResult<ParsedPdfWriteOptions> {
    let mut out = ParsedPdfWriteOptions::default();
    for raw_group in option_strings {
        for token in raw_group
            .as_ref()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (raw_key, raw_val) = match token.split_once('=') {
                Some((k, v)) => (k.trim(), Some(v.trim())),
                None => (token, None),
            };
            let key = raw_key.to_ascii_lowercase();
            let bool_val = |v: Option<&str>, default: bool| -> CliResult<bool> {
                match v.map(str::to_ascii_lowercase).as_deref() {
                    None => Ok(default),
                    Some("1" | "yes" | "true" | "on") => Ok(true),
                    Some("0" | "no" | "false" | "off") => Ok(false),
                    Some(other) => Err(CliError::usage(format!(
                        "invalid boolean value {other:?} for PDF write option {raw_key:?}"
                    ))),
                }
            };

            match key.as_str() {
                "decompress" => {
                    if bool_val(raw_val, true)? {
                        out.write.streams = StreamMode::Decompress;
                    }
                }
                "no-decompress" => {
                    out.write.streams = StreamMode::Keep;
                }
                "compress" => {
                    out.write.streams = if bool_val(raw_val, true)? {
                        StreamMode::Compress
                    } else {
                        StreamMode::Keep
                    };
                }
                "no-compress" => {
                    out.write.streams = StreamMode::Keep;
                }
                "compress-fonts" => {
                    out.write.compress_fonts = Some(bool_val(raw_val, true)?);
                }
                "no-compress-fonts" => {
                    out.write.compress_fonts = Some(false);
                }
                "compress-images" => {
                    out.write.compress_images = Some(bool_val(raw_val, true)?);
                }
                "no-compress-images" => {
                    out.write.compress_images = Some(false);
                }
                "compress-effort" | "effort" => {
                    let v = raw_val.ok_or_else(|| {
                        CliError::usage(format!(
                            "option {raw_key:?} requires an effort value 0..10"
                        ))
                    })?;
                    let lvl: u8 = v.parse().ok().filter(|&n| n <= 10).ok_or_else(|| {
                        CliError::usage(format!("invalid compression effort {v:?}; expected 0..10"))
                    })?;
                    out.write.compression = match out.write.compression {
                        Compression::Brotli(_) => Compression::Brotli(lvl),
                        Compression::Flate(_) => Compression::Flate(lvl),
                    };
                }
                "brotli" => {
                    let q = match raw_val {
                        None => 6_u8,
                        Some(v) => v.parse().ok().filter(|&n| n <= 11).ok_or_else(|| {
                            CliError::usage(format!("invalid brotli quality {v:?}; expected 0..11"))
                        })?,
                    };
                    out.write.compression = Compression::Brotli(q);
                }
                "ascii" => {
                    out.write.ascii = bool_val(raw_val, true)?;
                }
                "no-ascii" => {
                    out.write.ascii = false;
                }
                "pretty" => {
                    out.write.pretty = bool_val(raw_val, true)?;
                }
                "no-pretty" => {
                    out.write.pretty = false;
                }
                "linearize" => {
                    out.write.linearize = bool_val(raw_val, true)?;
                }
                "no-linearize" => {
                    out.write.linearize = false;
                }
                "object-streams" | "objstms" => {
                    out.write.object_streams = bool_val(raw_val, true)?;
                }
                "no-object-streams" | "no-objstms" => {
                    out.write.object_streams = false;
                }
                "clean" | "sanitize" => {
                    out.sanitize = bool_val(raw_val, true)?;
                }
                "subset-fonts" => {
                    out.subset_fonts = bool_val(raw_val, true)?;
                }
                "garbage" => match raw_val.map(str::to_ascii_lowercase).as_deref() {
                    None | Some("1" | "yes" | "true" | "unused") => {
                        out.write.garbage = out.write.garbage.max(Garbage::Unused);
                    }
                    Some("0" | "no" | "false" | "none") => {
                        out.write.garbage = Garbage::None;
                    }
                    Some("2" | "compact") => {
                        out.write.garbage = out.write.garbage.max(Garbage::Compact);
                    }
                    Some("3" | "deduplicate" | "merge") => {
                        out.write.garbage = out.write.garbage.max(Garbage::MergeDuplicates);
                    }
                    Some("4" | "streams" | "all") => {
                        out.write.garbage = Garbage::MergeStreams;
                    }
                    Some(other) => {
                        return Err(CliError::usage(format!(
                            "invalid garbage option {other:?}; expected 0..4, compact, or deduplicate"
                        )));
                    }
                },
                "compact" => {
                    if bool_val(raw_val, true)? {
                        out.write.garbage = out.write.garbage.max(Garbage::Compact);
                    }
                }
                "deduplicate" => {
                    if bool_val(raw_val, true)? {
                        out.deduplicate = true;
                        out.write.garbage = out.write.garbage.max(Garbage::MergeStreams);
                    }
                }
                "incremental" => {
                    out.write.mode = if bool_val(raw_val, true)? {
                        WriteMode::Incremental
                    } else {
                        WriteMode::Rewrite
                    };
                }
                "no-incremental" => {
                    out.write.mode = WriteMode::Rewrite;
                }
                "snapshot" => {
                    if bool_val(raw_val, true)? {
                        out.write.mode = WriteMode::Snapshot;
                    }
                }
                "decrypt" => {
                    if bool_val(raw_val, true)? {
                        out.write.encryption = EncryptionChange::Remove;
                    }
                }
                "deterministic" => {
                    out.write.deterministic = bool_val(raw_val, true)?;
                }
                "keep-id" => {
                    if bool_val(raw_val, true)? {
                        out.write.id = IdPolicy::Keep;
                    }
                }
                "regenerate-id" => {
                    if bool_val(raw_val, true)? {
                        out.write.id = IdPolicy::Regenerate;
                    }
                }
                _ => {
                    return Err(CliError::usage(format!(
                        "unknown PDF write option {token:?}"
                    )));
                }
            }
        }
    }
    if out.write.linearize {
        out.write.mode = WriteMode::Rewrite;
        out.write.ascii = false;
        out.write.pretty = false;
    }
    Ok(out)
}
