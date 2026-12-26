//! Bidirectional lossless PDF<->JSON conversion (`E-23`), human-editable `QDF` output and
//! `fix_qdf` repair (`E-24`), ISO 32000-2 Annex F linearization verification (`E-25`),
//! encryption settings extraction and usage-restriction removal (`E-26`), inline-image
//! externalization (`E-27`), and page `/Thumb` thumbnail access (`E-31`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_codec::image::{
    AlphaMode, DecodeOptions, ImageData, SampleModel, decode_dct, decode_image,
};
use rupdf_core::number::format_real;

use super::error::WritePdfError;
use super::objects::{print, print_dict};
use crate::syntax::object::int;
use crate::syntax::write::{EncryptionChange, WriteOptions, write as write_pdf};
use crate::syntax::{
    ContentItem, ContentParser, Dict, Edit, EncryptionMethod, EncryptionSettings, File, Lexer,
    Name, ObjRef, Object, OpenOptions, Parser, PdfString, PdfVersion, Permissions, Real, Stream,
    Token, is_regular, is_whitespace,
};

/// Maximum JSON nesting depth accepted while parsing PDF JSON payloads.
const MAX_JSON_DEPTH: usize = 256;

/// General non-image PDF stream filters eligible for decompression in `QDF` or decoded JSON mode.
const GENERAL_FILTERS: [&str; 6] = [
    "ASCIIHexDecode",
    "ASCII85Decode",
    "RunLengthDecode",
    "LZWDecode",
    "FlateDecode",
    "BrotliDecode",
];

// =========================================================================
// E-23: Bidirectional Lossless PDF <-> JSON
// =========================================================================

/// How stream payloads are encoded in JSON produced by [`pdf_to_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum StreamJsonMode {
    /// Emit exact raw (decrypted) stream bytes as `Base64`, preserving every filter and byte.
    #[default]
    Raw,
    /// Decode general compression filters (keeping image filters intact) before `Base64` encoding.
    Decoded,
}

/// Formatting style for JSON produced by [`pdf_to_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum JsonLayout {
    /// Indented multi-line JSON for human inspection and diffing.
    #[default]
    Pretty,
    /// Single-line compact JSON with no unnecessary whitespace.
    Compact,
}

/// Options controlling [`pdf_to_json`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct PdfJsonOptions {
    /// Whether stream bytes are kept raw (lossless) or decoded from general compression filters.
    pub stream_mode: StreamJsonMode,
    /// Whether the emitted JSON is pretty-printed or compact.
    pub layout: JsonLayout,
    /// Optional subset of indirect object numbers to export; `None` exports every object.
    pub object_filter: Option<Vec<u32>>,
}

/// Serializes `file` to a lossless, typed JSON representation (`rupdf-json` v1).
///
/// Preserves the PDF version, trailer dictionary, and every indirect object with unambiguous
/// encoding of null, boolean, integer, real, name, literal/hex/binary string, array, dictionary,
/// indirect reference, and stream (`Base64` payload).
///
/// # Errors
///
/// Returns [`WritePdfError::InvalidOption`] if `file` is only partially loaded.
pub fn pdf_to_json(file: &File, options: &PdfJsonOptions) -> Result<String, WritePdfError> {
    let filter_set: Option<BTreeSet<u32>> = options
        .object_filter
        .as_ref()
        .map(|ids| ids.iter().copied().collect());

    let mut root_entries = Vec::with_capacity(5);
    root_entries.push(("format".to_owned(), JsonVal::Str("rupdf-json".to_owned())));
    root_entries.push(("version".to_owned(), JsonVal::Int(1)));
    root_entries.push((
        "pdf_version".to_owned(),
        JsonVal::Str(file.version().to_string()),
    ));

    let mut trailer_clean = file.trailer().clone();
    trailer_clean.remove("Encrypt");
    root_entries.push(("trailer".to_owned(), dict_to_json(&trailer_clean)));

    let mut obj_entries = Vec::new();
    for id in file.object_ids() {
        if let Some(allowed) = &filter_set
            && !allowed.contains(&id.number)
        {
            continue;
        }
        let obj = file.object(id);
        let key = format!("{} {}", id.number, id.generation);
        let val = object_to_json(file, &obj, options.stream_mode);
        obj_entries.push((key, val));
    }
    root_entries.push(("objects".to_owned(), JsonVal::Object(obj_entries)));

    let doc = JsonVal::Object(root_entries);
    let mut out = String::new();
    write_json(&doc, &mut out, options.layout, 0);
    if options.layout == JsonLayout::Pretty {
        out.push('\n');
    }
    Ok(out)
}

/// Reconstructs a PDF [`File`] from a JSON document produced by [`pdf_to_json`].
///
/// Every indirect object number, generation, type, dictionary entry, and stream byte is restored
/// verbatim.
///
/// # Errors
///
/// Returns [`WritePdfError::InvalidInput`] if the JSON is malformed or missing required fields, or
/// [`WritePdfError::Syntax`] if the reconstructed PDF cannot be opened.
pub fn json_to_pdf(json: &str) -> Result<File, WritePdfError> {
    let parsed = parse_json(json)?;
    let root = parsed.as_object().ok_or(WritePdfError::InvalidInput(
        "root JSON value must be an object",
    ))?;

    let pdf_version = match find_json_field(root, "pdf_version").and_then(JsonVal::as_str) {
        Some(ver_str) => parse_pdf_version(ver_str)
            .ok_or(WritePdfError::InvalidInput("invalid pdf_version string"))?,
        None => PdfVersion::new(1, 7),
    };

    let trailer_val = find_json_field(root, "trailer").ok_or(WritePdfError::InvalidInput(
        "missing trailer object in PDF JSON",
    ))?;
    let trailer_dict = json_to_dict(trailer_val)?;

    let objects_val = find_json_field(root, "objects")
        .and_then(JsonVal::as_object)
        .ok_or(WritePdfError::InvalidInput(
            "missing objects map in PDF JSON",
        ))?;

    let mut objects: BTreeMap<u32, (u16, Object)> = BTreeMap::new();
    for (key, val) in objects_val {
        let id = parse_obj_key(key)?;
        if id.number == 0 {
            return Err(WritePdfError::InvalidInput("object number 0 is reserved"));
        }
        let obj = json_to_object(val)?;
        objects.insert(id.number, (id.generation, obj));
    }

    let bytes = serialize_exact_pdf(pdf_version, &trailer_dict, &objects);
    let file = File::open(Arc::from(bytes), &OpenOptions::default())?;
    Ok(file)
}

/// Applies a JSON patch to `file`, updating, adding, or deleting specified indirect objects and
/// trailer keys, and returning the updated [`File`] snapshot.
///
/// Objects mapped to `null` or `{"$delete": true}` (or listed in `"delete_objects"`) are removed;
/// trailer entries mapped to `null` or `{"$delete": true}` are removed.
///
/// # Errors
///
/// Returns [`WritePdfError::InvalidInput`] if `patch_json` is malformed.
pub fn update_from_json(file: &File, patch_json: &str) -> Result<File, WritePdfError> {
    let parsed = parse_json(patch_json)?;
    let root = parsed
        .as_object()
        .ok_or(WritePdfError::InvalidInput("patch JSON must be an object"))?;

    let mut edit = Edit::new(file);

    if let Some(ver_str) = find_json_field(root, "pdf_version").and_then(JsonVal::as_str) {
        let ver = parse_pdf_version(ver_str)
            .ok_or(WritePdfError::InvalidInput("invalid pdf_version in patch"))?;
        if ver > file.version() {
            edit.update_root(|catalog| {
                catalog.set("Version", Object::name(ver.to_string()));
            });
        }
    }

    if let Some(delete_list) = find_json_field(root, "delete_objects").and_then(JsonVal::as_array) {
        for item in delete_list {
            let id = match item {
                JsonVal::Str(s) => parse_obj_key(s)?,
                JsonVal::Int(n) => {
                    let num = u32::try_from(*n)
                        .map_err(|_| WritePdfError::InvalidInput("invalid object number"))?;
                    ObjRef::new(num, 0)
                }
                _ => {
                    return Err(WritePdfError::InvalidInput(
                        "delete_objects entries must be object keys or integers",
                    ));
                }
            };
            edit.delete(id);
        }
    }

    if let Some(objects_val) = find_json_field(root, "objects") {
        let map = objects_val.as_object().ok_or(WritePdfError::InvalidInput(
            "patch objects must be a JSON object",
        ))?;
        for (key, val) in map {
            let id = parse_obj_key(key)?;
            if matches!(val, JsonVal::Null) || is_delete_sentinel(val) {
                edit.delete(id);
            } else {
                let obj = json_to_object(val)?;
                edit.set(id, obj);
            }
        }
    }

    if let Some(trailer_val) = find_json_field(root, "trailer") {
        let map = trailer_val.as_object().ok_or(WritePdfError::InvalidInput(
            "patch trailer must be a JSON object",
        ))?;
        for (raw_key, val) in map {
            let name = decode_dict_json_key(raw_key)?;
            let key_text = name.to_text();
            if matches!(val, JsonVal::Null) || is_delete_sentinel(val) {
                edit.set_trailer_entry(&key_text, None);
            } else {
                let obj = json_to_object(val)?;
                edit.set_trailer_entry(&key_text, Some(obj));
            }
        }
    }

    Ok(edit.commit())
}

fn is_delete_sentinel(val: &JsonVal) -> bool {
    val.as_object().is_some_and(|entries| {
        entries.len() == 1
            && find_json_field(entries, "$delete").and_then(JsonVal::as_bool) == Some(true)
    })
}

fn serialize_exact_pdf(
    version: PdfVersion,
    trailer: &Dict,
    objects: &BTreeMap<u32, (u16, Object)>,
) -> Vec<u8> {
    let mut out = format!("%PDF-{version}\n").into_bytes();
    out.extend_from_slice(b"%\xE2\xE3\xCF\xD3\n");
    let mut offsets: BTreeMap<u32, (u16, usize)> = BTreeMap::new();
    let mut max_num = 0_u32;

    for (&num, (generation, obj)) in objects {
        max_num = max_num.max(num);
        offsets.insert(num, (*generation, out.len()));
        let header = format!("{num} {generation} obj\n");
        out.extend_from_slice(header.as_bytes());
        match obj {
            Object::Stream(stream) => {
                let data = stream.data.stored();
                let mut dict = stream.dict.clone();
                dict.set("Length", int(data.len()));
                print_dict(&mut out, &dict);
                out.extend_from_slice(b"\nstream\n");
                out.extend_from_slice(data);
                out.extend_from_slice(b"\nendstream\nendobj\n");
            }
            other => {
                print(&mut out, other);
                out.extend_from_slice(b"\nendobj\n");
            }
        }
    }

    let size = max_num.saturating_add(1);
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for num in 1..size {
        if let Some(&(generation, off)) = offsets.get(&num) {
            out.extend_from_slice(format!("{off:010} {generation:05} n \n").as_bytes());
        } else {
            out.extend_from_slice(b"0000000000 65535 f \n");
        }
    }
    let mut final_trailer = trailer.clone();
    final_trailer.set("Size", i64::from(size));
    out.extend_from_slice(b"trailer\n");
    print_dict(&mut out, &final_trailer);
    out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
    out
}

fn object_to_json(file: &File, obj: &Object, stream_mode: StreamJsonMode) -> JsonVal {
    match obj {
        Object::Null => JsonVal::Null,
        Object::Bool(b) => JsonVal::Bool(*b),
        Object::Int(i) => JsonVal::Int(*i),
        Object::Real(r) => JsonVal::Real(r.value()),
        Object::Name(n) => name_to_json(n),
        Object::String(s) => string_to_json(s),
        Object::Reference(r) => {
            JsonVal::Object(vec![("$ref".to_owned(), JsonVal::Str(r.to_string()))])
        }
        Object::Array(items) => {
            let vals = items
                .iter()
                .map(|item| object_to_json(file, item, stream_mode))
                .collect();
            JsonVal::Array(vals)
        }
        Object::Dict(dict) => dict_to_json(dict),
        Object::Stream(stream) => stream_to_json(file, stream, stream_mode),
    }
}

fn name_to_json(name: &Name) -> JsonVal {
    match std::str::from_utf8(name.as_bytes()) {
        Ok(text) => JsonVal::Object(vec![("$name".to_owned(), JsonVal::Str(text.to_owned()))]),
        Err(_) => JsonVal::Object(vec![(
            "$name_b64".to_owned(),
            JsonVal::Str(base64_encode(name.as_bytes())),
        )]),
    }
}

fn string_to_json(s: &PdfString) -> JsonVal {
    let bytes = s.as_bytes();
    if s.is_hex() {
        JsonVal::Object(vec![("$hex".to_owned(), JsonVal::Str(hex_encode(bytes)))])
    } else if let Ok(text) = std::str::from_utf8(bytes) {
        JsonVal::Object(vec![("$string".to_owned(), JsonVal::Str(text.to_owned()))])
    } else {
        JsonVal::Object(vec![(
            "$bytes_b64".to_owned(),
            JsonVal::Str(base64_encode(bytes)),
        )])
    }
}

fn dict_to_json(dict: &Dict) -> JsonVal {
    let entries = dict
        .iter()
        .map(|(k, v)| (encode_dict_json_key(k), direct_object_to_json(v)))
        .collect();
    JsonVal::Object(entries)
}

fn direct_object_to_json(obj: &Object) -> JsonVal {
    match obj {
        Object::Null => JsonVal::Null,
        Object::Bool(b) => JsonVal::Bool(*b),
        Object::Int(i) => JsonVal::Int(*i),
        Object::Real(r) => JsonVal::Real(r.value()),
        Object::Name(n) => name_to_json(n),
        Object::String(s) => string_to_json(s),
        Object::Reference(r) => {
            JsonVal::Object(vec![("$ref".to_owned(), JsonVal::Str(r.to_string()))])
        }
        Object::Array(items) => JsonVal::Array(items.iter().map(direct_object_to_json).collect()),
        Object::Dict(dict) => dict_to_json(dict),
        Object::Stream(stream) => dict_to_json(&stream.dict),
    }
}

fn stream_to_json(file: &File, stream: &Stream, stream_mode: StreamJsonMode) -> JsonVal {
    let (dict, data) = extract_stream_payload(file, stream, stream_mode);
    JsonVal::Object(vec![
        ("$stream_dict".to_owned(), dict_to_json(&dict)),
        ("$data_b64".to_owned(), JsonVal::Str(base64_encode(&data))),
    ])
}

fn extract_stream_payload(
    file: &File,
    stream: &Stream,
    stream_mode: StreamJsonMode,
) -> (Dict, Vec<u8>) {
    let mut dict = stream.dict.clone();
    strip_crypt_filter_from_dict(&mut dict);

    if stream_mode == StreamJsonMode::Decoded {
        let filters = file.stream_filters(stream);
        let non_crypt_count = filters.iter().filter(|f| f.name != "Crypt").count();
        let all_general = filters
            .iter()
            .filter(|f| f.name != "Crypt")
            .all(|f| GENERAL_FILTERS.iter().any(|name| f.name == *name));
        if non_crypt_count > 0 && all_general {
            let decoded = file.stream_bytes(stream);
            if decoded.error.is_none() {
                dict.remove("Filter");
                dict.remove("DecodeParms");
                dict.remove("DP");
                dict.set("Length", int(decoded.data.len()));
                return (dict, decoded.data);
            }
        }
    }

    let raw = file.stream_raw(stream);
    dict.set("Length", int(raw.len()));
    (dict, raw)
}

fn strip_crypt_filter_from_dict(dict: &mut Dict) {
    let is_crypt = |obj: &Object| obj.as_name().is_some_and(|n| *n == "Crypt");
    match dict.get("Filter").cloned() {
        Some(obj) if is_crypt(&obj) => {
            dict.remove("Filter");
            dict.remove("DecodeParms");
        }
        Some(Object::Array(items)) if items.iter().any(is_crypt) => {
            let kept: Vec<Object> = items.iter().filter(|o| !is_crypt(o)).cloned().collect();
            if kept.is_empty() {
                dict.remove("Filter");
                dict.remove("DecodeParms");
            } else {
                dict.set("Filter", kept);
            }
        }
        _ => {}
    }
}

fn encode_dict_json_key(name: &Name) -> String {
    let mut out = String::with_capacity(name.as_bytes().len() + 1);
    out.push('/');
    for &b in name.as_bytes() {
        if b.is_ascii_graphic() && b != b'#' && b != b'/' {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "#{b:02X}");
        }
    }
    out
}

fn decode_dict_json_key(key: &str) -> Result<Name, WritePdfError> {
    let body = key.strip_prefix('/').unwrap_or(key);
    let bytes = body.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(Name::new(out))
}

fn json_to_object(val: &JsonVal) -> Result<Object, WritePdfError> {
    match val {
        JsonVal::Null => Ok(Object::Null),
        JsonVal::Bool(b) => Ok(Object::Bool(*b)),
        JsonVal::Int(i) => Ok(Object::Int(*i)),
        JsonVal::Real(r) => Ok(Object::Real(Real::new(*r))),
        JsonVal::Str(s) => Ok(Object::String(PdfString::new(s.as_bytes()))),
        JsonVal::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_object(item)?);
            }
            Ok(out.into())
        }
        JsonVal::Object(entries) => {
            if let Some(real_val) = find_json_field(entries, "$real") {
                let n = real_val
                    .as_f64()
                    .ok_or(WritePdfError::InvalidInput("$real requires a number"))?;
                return Ok(Object::Real(Real::new(n)));
            }
            if let Some(name_str) = find_json_field(entries, "$name").and_then(JsonVal::as_str) {
                return Ok(Object::Name(Name::new(name_str.as_bytes())));
            }
            if let Some(b64) = find_json_field(entries, "$name_b64").and_then(JsonVal::as_str) {
                let bytes = base64_decode(b64)?;
                return Ok(Object::Name(Name::new(bytes)));
            }
            if let Some(s) = find_json_field(entries, "$string").and_then(JsonVal::as_str) {
                return Ok(Object::String(PdfString::new(s.as_bytes())));
            }
            if let Some(hex) = find_json_field(entries, "$hex").and_then(JsonVal::as_str) {
                let bytes = hex_decode(hex)?;
                return Ok(Object::String(PdfString::new_hex(bytes)));
            }
            if let Some(b64) = find_json_field(entries, "$bytes_b64").and_then(JsonVal::as_str) {
                let bytes = base64_decode(b64)?;
                return Ok(Object::String(PdfString::new(bytes)));
            }
            if let Some(ref_val) = find_json_field(entries, "$ref") {
                let id = match ref_val {
                    JsonVal::Str(s) => parse_ref_string(s)?,
                    JsonVal::Array(arr) if arr.len() == 2 => {
                        let num = arr[0]
                            .as_i64()
                            .and_then(|v| u32::try_from(v).ok())
                            .ok_or(WritePdfError::InvalidInput("invalid $ref object number"))?;
                        let generation = arr[1]
                            .as_i64()
                            .and_then(|v| u16::try_from(v).ok())
                            .ok_or(WritePdfError::InvalidInput("invalid $ref generation"))?;
                        ObjRef::new(num, generation)
                    }
                    _ => return Err(WritePdfError::InvalidInput("invalid $ref value")),
                };
                return Ok(Object::Reference(id));
            }
            if let Some(dict_val) = find_json_field(entries, "$stream_dict") {
                let dict = json_to_dict(dict_val)?;
                let data = if let Some(b64) =
                    find_json_field(entries, "$data_b64").and_then(JsonVal::as_str)
                {
                    base64_decode(b64)?
                } else if let Some(utf8) =
                    find_json_field(entries, "$data_utf8").and_then(JsonVal::as_str)
                {
                    utf8.as_bytes().to_vec()
                } else {
                    Vec::new()
                };
                return Ok(Stream::new(dict, data).into());
            }
            let dict = json_entries_to_dict(entries)?;
            Ok(dict.into())
        }
    }
}

fn json_to_dict(val: &JsonVal) -> Result<Dict, WritePdfError> {
    let entries = val.as_object().ok_or(WritePdfError::InvalidInput(
        "expected JSON object for PDF dictionary",
    ))?;
    json_entries_to_dict(entries)
}

fn json_entries_to_dict(entries: &[(String, JsonVal)]) -> Result<Dict, WritePdfError> {
    let mut dict = Dict::new();
    for (raw_key, val) in entries {
        let key = decode_dict_json_key(raw_key)?;
        let obj = json_to_object(val)?;
        dict.insert(key, obj);
    }
    Ok(dict)
}

fn parse_obj_key(key: &str) -> Result<ObjRef, WritePdfError> {
    let parts: Vec<&str> = key.split_whitespace().collect();
    match parts.as_slice() {
        [num_s] => {
            let num: u32 = num_s
                .parse()
                .map_err(|_| WritePdfError::InvalidInput("invalid object number in key"))?;
            Ok(ObjRef::new(num, 0))
        }
        [num_s, gen_s] | [num_s, gen_s, "R"] => {
            let num: u32 = num_s
                .parse()
                .map_err(|_| WritePdfError::InvalidInput("invalid object number in key"))?;
            let generation: u16 = gen_s
                .parse()
                .map_err(|_| WritePdfError::InvalidInput("invalid generation in key"))?;
            Ok(ObjRef::new(num, generation))
        }
        _ => Err(WritePdfError::InvalidInput(
            "object key must be \"N G\" or \"N\"",
        )),
    }
}

fn parse_ref_string(s: &str) -> Result<ObjRef, WritePdfError> {
    parse_obj_key(s)
}

fn parse_pdf_version(text: &str) -> Option<PdfVersion> {
    let (maj, min) = text.trim().split_once('.')?;
    let major: u8 = maj.parse().ok()?;
    let minor: u8 = min.parse().ok()?;
    ((major == 1 && minor <= 7) || (major == 2 && minor == 0))
        .then_some(PdfVersion::new(major, minor))
}

// =========================================================================
// E-24: QDF Human-Editable PDF Mode & fix_qdf
// =========================================================================

/// Writes `file` in human-editable `QDF` format.
///
/// General stream compression filters are removed where clean so content streams can be read and
/// edited in any text editor. Each indirect object is annotated with `%% Original object ID` and
/// `%% Page N` / `%% Contents for page N` comments, dictionaries are pretty-printed, and exact
/// `/Length`, `xref`, and `startxref` values are emitted.
///
/// # Errors
///
/// Returns [`WritePdfError`] if formatting fails.
pub fn write_qdf(file: &File) -> Result<Vec<u8>, WritePdfError> {
    let mut page_numbers: BTreeMap<u32, usize> = BTreeMap::new();
    let mut content_pages: BTreeMap<u32, usize> = BTreeMap::new();

    for idx in 0..file.page_count() {
        if let Ok(page) = file.page(idx) {
            if let Some(pid) = page.id() {
                page_numbers.insert(pid.number, idx + 1);
            }
            if let Some(contents) = page.dict().get("Contents") {
                match contents {
                    Object::Reference(r) => {
                        content_pages.entry(r.number).or_insert(idx + 1);
                    }
                    Object::Array(arr) => {
                        for item in arr.iter() {
                            if let Some(r) = item.as_reference() {
                                content_pages.entry(r.number).or_insert(idx + 1);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let mut out = format!("%PDF-{}\n%QDF-1.0\n\n", file.version()).into_bytes();
    let mut offsets: BTreeMap<u32, (u16, usize)> = BTreeMap::new();
    let mut max_num = 0_u32;

    for id in file.object_ids() {
        let obj = file.object(id);
        max_num = max_num.max(id.number);

        if let Some(&page_no) = page_numbers.get(&id.number) {
            out.extend_from_slice(format!("%% Page {page_no}\n").as_bytes());
        }
        if let Some(&page_no) = content_pages.get(&id.number) {
            out.extend_from_slice(format!("%% Contents for page {page_no}\n").as_bytes());
        }
        out.extend_from_slice(
            format!("%% Original object ID: {} {}\n", id.number, id.generation).as_bytes(),
        );

        offsets.insert(id.number, (id.generation, out.len()));
        out.extend_from_slice(format!("{} {} obj\n", id.number, id.generation).as_bytes());

        match obj {
            Object::Stream(stream) => {
                let (mut dict, data) =
                    extract_stream_payload(file, &stream, StreamJsonMode::Decoded);
                dict.set("Length", int(data.len()));
                write_pretty_dict(&mut out, &dict, 0);
                out.extend_from_slice(b"\nstream\n");
                out.extend_from_slice(&data);
                out.extend_from_slice(b"\nendstream\nendobj\n\n");
            }
            other => {
                write_pretty_object(&mut out, &other, 0);
                out.extend_from_slice(b"\nendobj\n\n");
            }
        }
    }

    let size = max_num.saturating_add(1);
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for num in 1..size {
        if let Some(&(generation, off)) = offsets.get(&num) {
            out.extend_from_slice(format!("{off:010} {generation:05} n \n").as_bytes());
        } else {
            out.extend_from_slice(b"0000000000 65535 f \n");
        }
    }

    let mut trailer = file.trailer().clone();
    trailer.remove("Encrypt");
    trailer.set("Size", i64::from(size));
    out.extend_from_slice(b"trailer\n");
    write_pretty_dict(&mut out, &trailer, 0);
    out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
    Ok(out)
}

/// Repairs a manually edited `QDF` (or uncompressed PDF) byte stream by recalculating every
/// stream `/Length`, object byte offset, cross-reference table, and `startxref` offset.
///
/// Comments (`%% ...`) preceding indirect objects are preserved, and indirect `/Length N G R`
/// targets are also kept consistent with the measured stream payload size.
///
/// # Errors
///
/// Returns [`WritePdfError::InvalidInput`] if `edited_bytes` contains no valid indirect objects or
/// has an unterminated stream.
pub fn fix_qdf(edited_bytes: &[u8]) -> Result<Vec<u8>, WritePdfError> {
    let mut parsed_objects: Vec<QdfScannedObject<'_>> = Vec::new();
    let mut indirect_lengths: BTreeMap<u32, usize> = BTreeMap::new();
    let mut trailer_dict: Option<Dict> = None;

    let mut pos = 0_usize;
    let mut header_end: Option<usize> = None;

    while pos < edited_bytes.len() {
        let comment_start = pos;
        let mut lexer = Lexer::new(edited_bytes, pos);
        lexer.skip_whitespace();
        let token_start = lexer.position();
        if token_start >= edited_bytes.len() {
            break;
        }

        let first = lexer.next_token();
        match first {
            Token::Keyword(b"xref") => {
                // Scan forward to `trailer` dictionary.
                if let Some(tr_pos) = find_keyword_token(edited_bytes, lexer.position(), b"trailer")
                {
                    let mut tr_parser = Parser::new(edited_bytes, tr_pos, 128);
                    if let Some(Object::Dict(dict)) = tr_parser.parse_object() {
                        trailer_dict = Some((*dict).clone());
                    }
                }
                break;
            }
            Token::Keyword(b"trailer") => {
                let mut tr_parser = Parser::new(edited_bytes, lexer.position(), 128);
                if let Some(Object::Dict(dict)) = tr_parser.parse_object() {
                    trailer_dict = Some((*dict).clone());
                }
                break;
            }
            Token::Keyword(b"startxref") => {
                break;
            }
            Token::Int(num_i) if num_i > 0 => {
                let num = u32::try_from(num_i)
                    .map_err(|_| WritePdfError::InvalidInput("object number out of range"))?;
                let second = lexer.next_token();
                let third = lexer.next_token();
                if let (Token::Int(gen_i), Token::Keyword(b"obj")) = (second, third)
                    && let Ok(generation) = u16::try_from(gen_i)
                {
                    let prefix_comments = if header_end.is_none() {
                        // Separate PDF header from per-object leading `%%` comments.
                        let lead = &edited_bytes[..token_start];
                        let split = find_qdf_header_split(lead);
                        header_end = Some(split);
                        &edited_bytes[split..token_start]
                    } else {
                        &edited_bytes[comment_start..token_start]
                    };

                    let mut obj_parser = Parser::new(edited_bytes, lexer.position(), 128);
                    let parsed_obj = obj_parser.parse_object().unwrap_or(Object::Null);
                    let mut post_lexer = Lexer::new(edited_bytes, obj_parser.position());
                    let next_kw = post_lexer.next_token();

                    if let (Object::Dict(dict), Token::Keyword(kw)) = (&parsed_obj, &next_kw)
                        && kw.starts_with(b"stream")
                    {
                        let kw_start = post_lexer.position() - kw.len();
                        let data_start = qdf_stream_data_start(edited_bytes, kw_start + 6);
                        let (data_end, after_endstream) =
                            find_endstream_marker(edited_bytes, data_start).ok_or(
                                WritePdfError::InvalidInput("unterminated stream in QDF input"),
                            )?;
                        let stream_slice = &edited_bytes[data_start..data_end];

                        let mut new_dict = (**dict).clone();
                        if let Some(len_ref) = new_dict.get("Length").and_then(Object::as_reference)
                        {
                            indirect_lengths.insert(len_ref.number, stream_slice.len());
                        } else {
                            new_dict.set("Length", int(stream_slice.len()));
                        }

                        // Advance past `endobj`.
                        let mut end_lexer = Lexer::new(edited_bytes, after_endstream);
                        let _ = end_lexer.next_token();
                        pos = skip_line_break(edited_bytes, end_lexer.position());

                        parsed_objects.push(QdfScannedObject {
                            id: ObjRef::new(num, generation),
                            leading_comments: prefix_comments,
                            kind: QdfObjectBody::Stream(new_dict, stream_slice),
                        });
                        continue;
                    }

                    // Non-stream object: skip until `endobj`.
                    let endobj_end = if matches!(next_kw, Token::Keyword(b"endobj")) {
                        post_lexer.position()
                    } else {
                        find_keyword_token(edited_bytes, obj_parser.position(), b"endobj")
                            .unwrap_or(post_lexer.position())
                    };
                    pos = skip_line_break(edited_bytes, endobj_end);
                    parsed_objects.push(QdfScannedObject {
                        id: ObjRef::new(num, generation),
                        leading_comments: prefix_comments,
                        kind: QdfObjectBody::Plain(parsed_obj),
                    });
                    continue;
                }
                pos = lexer.position().max(pos + 1);
            }
            Token::Eof => break,
            _ => {
                pos = lexer.position().max(pos + 1);
            }
        }
    }

    if parsed_objects.is_empty() {
        return Err(WritePdfError::InvalidInput(
            "no indirect objects found in QDF input",
        ));
    }

    let hdr_end = header_end.unwrap_or(0);
    let mut out = Vec::with_capacity(edited_bytes.len() + 256);
    if hdr_end > 0 {
        out.extend_from_slice(&edited_bytes[..hdr_end]);
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
    } else {
        out.extend_from_slice(b"%PDF-1.7\n%QDF-1.0\n");
    }

    let mut offsets: BTreeMap<u32, (u16, usize)> = BTreeMap::new();
    let mut max_num = 0_u32;

    for scanned in parsed_objects {
        max_num = max_num.max(scanned.id.number);
        let trimmed_lead = trim_leading_blank_lines(scanned.leading_comments);
        if !trimmed_lead.is_empty() {
            out.extend_from_slice(trimmed_lead);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
        offsets.insert(scanned.id.number, (scanned.id.generation, out.len()));
        out.extend_from_slice(
            format!("{} {} obj\n", scanned.id.number, scanned.id.generation).as_bytes(),
        );
        match scanned.kind {
            QdfObjectBody::Plain(mut obj) => {
                if let Some(&updated_len) = indirect_lengths.get(&scanned.id.number)
                    && matches!(obj, Object::Int(_))
                {
                    obj = int(updated_len);
                }
                write_pretty_object(&mut out, &obj, 0);
                out.extend_from_slice(b"\nendobj\n\n");
            }
            QdfObjectBody::Stream(dict, data) => {
                write_pretty_dict(&mut out, &dict, 0);
                out.extend_from_slice(b"\nstream\n");
                out.extend_from_slice(data);
                out.extend_from_slice(b"\nendstream\nendobj\n\n");
            }
        }
    }

    let size = max_num.saturating_add(1);
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for num in 1..size {
        if let Some(&(generation, off)) = offsets.get(&num) {
            out.extend_from_slice(format!("{off:010} {generation:05} n \n").as_bytes());
        } else {
            out.extend_from_slice(b"0000000000 65535 f \n");
        }
    }

    let mut trailer = trailer_dict.unwrap_or_else(|| {
        let mut fallback = Dict::new();
        fallback.set("Root", ObjRef::new(1, 0));
        fallback
    });
    trailer.set("Size", i64::from(size));
    out.extend_from_slice(b"trailer\n");
    write_pretty_dict(&mut out, &trailer, 0);
    out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
    Ok(out)
}

struct QdfScannedObject<'a> {
    id: ObjRef,
    leading_comments: &'a [u8],
    kind: QdfObjectBody<'a>,
}

enum QdfObjectBody<'a> {
    Plain(Object),
    Stream(Dict, &'a [u8]),
}

fn find_qdf_header_split(lead: &[u8]) -> usize {
    // Keep `%PDF-...` and optional `%QDF-...` / binary marker lines as file header, and leave
    // `%% ...` object annotations with the first object.
    let mut pos = 0;
    while pos < lead.len() {
        let line_start = pos;
        let line_end = lead[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(lead.len(), |rel| pos + rel + 1);
        let line = &lead[line_start..line_end];
        if line.starts_with(b"%%") {
            return line_start;
        }
        pos = line_end;
    }
    lead.len()
}

fn trim_leading_blank_lines(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < bytes.len() && matches!(bytes[start], b'\r' | b'\n') {
        start += 1;
    }
    &bytes[start..]
}

fn qdf_stream_data_start(data: &[u8], after_keyword: usize) -> usize {
    let rest = data.get(after_keyword..).unwrap_or_default();
    let spaces = rest.iter().take_while(|&&b| b == b' ').count();
    after_keyword
        + match rest.get(spaces..).unwrap_or_default() {
            [b'\r', b'\n', ..] => spaces + 2,
            [b'\r' | b'\n', ..] => spaces + 1,
            _ => 0,
        }
}

fn find_endstream_marker(data: &[u8], start: usize) -> Option<(usize, usize)> {
    const MARKER: &[u8] = b"endstream";
    let mut pos = start;
    while pos + MARKER.len() <= data.len() {
        if &data[pos..pos + MARKER.len()] == MARKER {
            let after = pos + MARKER.len();
            let boundary_after = data
                .get(after)
                .is_none_or(|&b| is_whitespace(b) || !is_regular(b));
            if boundary_after {
                // Trim at most one EOL (`\r\n`, `\n`, or `\r`) immediately preceding `endstream`.
                let mut content_end = pos;
                if content_end >= start + 2 && &data[content_end - 2..content_end] == b"\r\n" {
                    content_end -= 2;
                } else if content_end > start && matches!(data[content_end - 1], b'\n' | b'\r') {
                    content_end -= 1;
                }
                return Some((content_end, after));
            }
        }
        pos += 1;
    }
    None
}

fn find_keyword_token(data: &[u8], start: usize, keyword: &[u8]) -> Option<usize> {
    let mut lexer = Lexer::new(data, start);
    loop {
        match lexer.next_token() {
            Token::Keyword(word) if word == keyword => return Some(lexer.position()),
            Token::Eof => return None,
            _ => {}
        }
    }
}

fn skip_line_break(data: &[u8], mut pos: usize) -> usize {
    while pos < data.len() && matches!(data[pos], b' ' | b'\t') {
        pos += 1;
    }
    if data.get(pos..pos + 2) == Some(b"\r\n") {
        pos + 2
    } else if data.get(pos).is_some_and(|&b| b == b'\n' || b == b'\r') {
        pos + 1
    } else {
        pos
    }
}

fn write_pretty_object(out: &mut Vec<u8>, obj: &Object, depth: usize) {
    if depth >= 128 {
        out.extend_from_slice(b"null");
        return;
    }
    match obj {
        Object::Dict(dict) => write_pretty_dict(out, dict, depth),
        Object::Stream(stream) => write_pretty_dict(out, &stream.dict, depth),
        Object::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b' ');
                }
                write_pretty_object(out, item, depth + 1);
            }
            out.push(b']');
        }
        Object::String(s) => {
            if s.is_hex() || s.as_bytes().iter().any(|&b| !(0x20..=0x7E).contains(&b)) {
                out.push(b'<');
                out.extend_from_slice(hex_encode(s.as_bytes()).as_bytes());
                out.push(b'>');
            } else {
                print(out, obj);
            }
        }
        other => print(out, other),
    }
}

fn write_pretty_dict(out: &mut Vec<u8>, dict: &Dict, depth: usize) {
    if dict.is_empty() {
        out.extend_from_slice(b"<<>>");
        return;
    }
    out.extend_from_slice(b"<<\n");
    let indent = "  ".repeat(depth + 1);
    for (key, value) in dict.iter() {
        out.extend_from_slice(indent.as_bytes());
        print(out, &Object::Name(key.clone()));
        out.push(b' ');
        write_pretty_object(out, value, depth + 1);
        out.push(b'\n');
    }
    let close_indent = "  ".repeat(depth);
    out.extend_from_slice(close_indent.as_bytes());
    out.extend_from_slice(b">>");
}

// =========================================================================
// E-25: Linearization Verification (ISO 32000-2 Annex F)
// =========================================================================

/// Verification report returned by [`check_linearization`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct LinearizationReport {
    /// Whether a `/Linearized` dictionary was found near the start of the file.
    pub is_linearized: bool,
    /// Whether the file passes all ISO 32000-2 Annex F linearization checks.
    pub is_valid: bool,
    /// Value of `/Linearized` (normally `1.0`).
    pub version: Option<f64>,
    /// Declared file length `/L`.
    pub declared_length: Option<usize>,
    /// Actual byte length of the source file.
    pub actual_length: usize,
    /// Declared primary hint stream offset `/H[0]`.
    pub hint_offset: Option<usize>,
    /// Declared primary hint stream length `/H[1]`.
    pub hint_length: Option<usize>,
    /// Declared first-page object number `/O`.
    pub first_page_object: Option<u32>,
    /// Declared offset of the end of the first page `/E`.
    pub first_page_end: Option<usize>,
    /// Declared page count `/N`.
    pub declared_page_count: Option<usize>,
    /// Actual page count in `file`.
    pub actual_page_count: usize,
    /// Declared main cross-reference offset `/T`.
    pub main_xref_offset: Option<usize>,
    /// Detailed list of any Annex F violations found.
    pub issues: Vec<String>,
}

/// Validates ISO 32000-2 Annex F linearization parameters for `file`.
///
/// Inspects the raw source bytes directly so broken `/L`, `/H`, `/O`, `/E`, `/N`, or `/T` values
/// are reported explicitly rather than silently ignored.
#[must_use]
pub fn check_linearization(file: &File) -> LinearizationReport {
    let source = file.source();
    let actual_length = source.len();
    let actual_page_count = file.page_count();
    let mut issues = Vec::new();

    let Some(header_pos) = find_pdf_header_offset(source) else {
        return LinearizationReport {
            is_linearized: false,
            is_valid: false,
            version: None,
            declared_length: None,
            actual_length,
            hint_offset: None,
            hint_length: None,
            first_page_object: None,
            first_page_end: None,
            declared_page_count: None,
            actual_page_count,
            main_xref_offset: None,
            issues: vec!["file has no %PDF- header".to_owned()],
        };
    };

    let head_end = actual_length.min(header_pos.saturating_add(2048));
    let head = &source[..head_end];
    let first_obj = parse_first_indirect_dict(head, header_pos);
    let Some((obj_offset, lin_dict)) = first_obj.filter(|(_, d)| d.contains_key("Linearized"))
    else {
        return LinearizationReport {
            is_linearized: false,
            is_valid: false,
            version: None,
            declared_length: None,
            actual_length,
            hint_offset: None,
            hint_length: None,
            first_page_object: None,
            first_page_end: None,
            declared_page_count: None,
            actual_page_count,
            main_xref_offset: None,
            issues: vec![
                "no linearization dictionary found within the first 1024 bytes".to_owned(),
            ],
        };
    };

    if obj_offset.saturating_sub(header_pos) > 1024 {
        issues.push(format!(
            "linearization dictionary starts at offset {obj_offset}, beyond the first 1024 bytes"
        ));
    }

    if file.is_changed() {
        issues.push("file has uncommitted in-memory edits; linearization is stale".to_owned());
    }
    if file.was_repaired() {
        issues.push("cross-reference table required repair; linearization is invalid".to_owned());
    }

    let version = lin_dict.get("Linearized").and_then(Object::as_f64);
    if version.is_none() {
        issues.push("/Linearized entry is not a number".to_owned());
    }

    let declared_length = read_usize_entry(&lin_dict, "L");
    match declared_length {
        Some(len) if len == actual_length => {}
        Some(len) => issues.push(format!(
            "/L file length ({len}) does not match actual file length ({actual_length})"
        )),
        None => issues.push("missing or invalid /L (file length) entry".to_owned()),
    }

    let (hint_offset, hint_length) = match lin_dict.get("H").and_then(Object::as_array) {
        Some(arr) if arr.len() == 2 || arr.len() == 4 => {
            let off = arr
                .first()
                .and_then(Object::as_int)
                .and_then(|v| usize::try_from(v).ok());
            let len = arr
                .get(1)
                .and_then(Object::as_int)
                .and_then(|v| usize::try_from(v).ok());
            match (off, len) {
                (Some(o), Some(l)) if l > 0 && o.saturating_add(l) <= actual_length => {
                    if !looks_like_hint_stream(source, o, l) {
                        issues.push(format!(
                            "/H primary hint stream at offset {o} (length {l}) is not a valid stream object"
                        ));
                    }
                    (Some(o), Some(l))
                }
                (Some(o), Some(l)) => {
                    issues.push(format!(
                        "/H hint stream range {o}..{} exceeds file length {actual_length}",
                        o.saturating_add(l)
                    ));
                    (Some(o), Some(l))
                }
                _ => {
                    issues.push("/H hint array contains invalid offsets or lengths".to_owned());
                    (None, None)
                }
            }
        }
        Some(arr) => {
            issues.push(format!(
                "/H hint array must have 2 or 4 elements, found {}",
                arr.len()
            ));
            (None, None)
        }
        None => {
            issues.push("missing or invalid /H (hint stream offset array) entry".to_owned());
            (None, None)
        }
    };

    let first_page_object = lin_dict
        .get("O")
        .and_then(Object::as_int)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&n| n > 0);
    let first_page_index = read_usize_entry(&lin_dict, "P").unwrap_or(0);
    match first_page_object {
        Some(obj_num) => {
            let page_obj = file.object(ObjRef::new(obj_num, 0));
            if !page_obj.as_dict().is_some_and(|d| d.is_type("Page")) {
                issues.push(format!("/O object {obj_num} is not a /Page dictionary"));
            } else if let Ok(p) = file.page(first_page_index)
                && p.id().is_some_and(|pid| pid.number != obj_num)
            {
                issues.push(format!(
                    "/O object {obj_num} does not match page {first_page_index} object {:?}",
                    p.id()
                ));
            }
        }
        None => issues.push("missing or invalid /O (first page object number) entry".to_owned()),
    }

    let first_page_end = read_usize_entry(&lin_dict, "E");
    match first_page_end {
        Some(end) if end > 0 && end <= actual_length => {
            if let Some(h_off) = hint_offset
                && end <= h_off
            {
                issues.push(format!(
                    "/E end of first page ({end}) does not lie past hint stream offset ({h_off})"
                ));
            }
        }
        Some(end) => issues.push(format!(
            "/E end of first page ({end}) is out of range for file length {actual_length}"
        )),
        None => issues.push("missing or invalid /E (end of first page) entry".to_owned()),
    }

    let declared_page_count = read_usize_entry(&lin_dict, "N");
    match declared_page_count {
        Some(n) if n == actual_page_count => {}
        Some(n) => issues.push(format!(
            "/N page count ({n}) does not match actual page count ({actual_page_count})"
        )),
        None => issues.push("missing or invalid /N (page count) entry".to_owned()),
    }

    let main_xref_offset = read_usize_entry(&lin_dict, "T");
    match main_xref_offset {
        Some(t) if t > 0 && t < actual_length => {
            if !looks_like_main_xref(source, t) {
                issues.push(format!(
                    "/T main cross-reference offset ({t}) does not point to a valid xref section"
                ));
            }
        }
        Some(t) => issues.push(format!(
            "/T main cross-reference offset ({t}) is out of range for file length {actual_length}"
        )),
        None => issues.push("missing or invalid /T (main xref offset) entry".to_owned()),
    }

    LinearizationReport {
        is_linearized: true,
        is_valid: issues.is_empty(),
        version,
        declared_length,
        actual_length,
        hint_offset,
        hint_length,
        first_page_object,
        first_page_end,
        declared_page_count,
        actual_page_count,
        main_xref_offset,
        issues,
    }
}

fn find_pdf_header_offset(data: &[u8]) -> Option<usize> {
    let limit = data.len().min(1024);
    data[..limit].windows(5).position(|w| w == b"%PDF-")
}

fn parse_first_indirect_dict(data: &[u8], start: usize) -> Option<(usize, Dict)> {
    let mut lexer = Lexer::new(data, start);
    lexer.skip_whitespace();
    let obj_offset = lexer.position();
    let Token::Int(num) = lexer.next_token() else {
        return None;
    };
    let Token::Int(generation) = lexer.next_token() else {
        return None;
    };
    let Token::Keyword(b"obj") = lexer.next_token() else {
        return None;
    };
    if num <= 0 || generation < 0 {
        return None;
    }
    let mut parser = Parser::new(data, lexer.position(), 16);
    let obj = parser.parse_object()?;
    Some((obj_offset, obj.as_dict()?.clone()))
}

fn read_usize_entry(dict: &Dict, key: &str) -> Option<usize> {
    usize::try_from(dict.get(key)?.as_int()?).ok()
}

fn looks_like_hint_stream(data: &[u8], offset: usize, length: usize) -> bool {
    let Some(slice) = data.get(offset..offset.saturating_add(length)) else {
        return false;
    };
    let mut lexer = Lexer::new(slice, 0);
    let (Token::Int(n), Token::Int(g), Token::Keyword(b"obj")) =
        (lexer.next_token(), lexer.next_token(), lexer.next_token())
    else {
        return false;
    };
    if n <= 0 || g < 0 {
        return false;
    }
    let mut parser = Parser::new(slice, lexer.position(), 16);
    if parser
        .parse_object()
        .and_then(|o| o.as_dict().cloned())
        .is_none()
    {
        return false;
    }
    let mut post = Lexer::new(slice, parser.position());
    matches!(post.next_token(), Token::Keyword(kw) if kw.starts_with(b"stream"))
}

fn looks_like_main_xref(data: &[u8], t_offset: usize) -> bool {
    // Per Annex F.3, `/T` points either to the whitespace before the first entry of the main xref
    // table (just after `xref\n0 N`) OR directly to the start of a cross-reference stream object.
    let lookback = t_offset.saturating_sub(32);
    let before = data.get(lookback..t_offset).unwrap_or_default();
    if before.windows(4).any(|w| w == b"xref") {
        return true;
    }
    if let Some(at) = data.get(t_offset..) {
        let mut lexer = Lexer::new(at, 0);
        match lexer.next_token() {
            Token::Keyword(b"xref") => return true,
            Token::Int(_) => {
                if matches!(
                    (lexer.next_token(), lexer.next_token()),
                    (Token::Int(_), Token::Keyword(b"obj"))
                ) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

// =========================================================================
// E-26: Encryption Settings Copying & Usage Restriction Removal
// =========================================================================

/// Extracts cipher, permission, and metadata-encryption parameters from `source` when encrypted.
///
/// Cleartext passwords cannot be recovered from PDF encryption hashes, so `user_password` and
/// `owner_password` in the returned [`EncryptionSettings`] are left empty for the caller to set.
#[must_use]
pub fn copy_encryption_settings(source: &File) -> Option<EncryptionSettings> {
    let encrypt_obj = source.trailer().get("Encrypt")?;
    let resolved = source.resolve(encrypt_obj);
    let dict = resolved.as_dict()?;

    let version = dict.get("V").and_then(Object::as_int).unwrap_or(0);
    let revision = dict.get("R").and_then(Object::as_int).unwrap_or(0);
    let method = match (version, revision) {
        (1, _) => EncryptionMethod::Rc4Bits40,
        (2, _) => EncryptionMethod::Rc4Bits128,
        (4, _) => {
            if crypt_filter_uses(dict, b"AESV2") {
                EncryptionMethod::Aes128
            } else {
                EncryptionMethod::Rc4Bits128
            }
        }
        (5, _) => EncryptionMethod::Aes256,
        (6, _) => EncryptionMethod::Aes256Gcm,
        _ => return None,
    };

    let permissions = dict
        .get("P")
        .and_then(Object::as_int)
        .map_or(Permissions::ALL, |p| Permissions::from_entry(p as i32));
    let encrypt_metadata = dict
        .get("EncryptMetadata")
        .and_then(Object::as_bool)
        .unwrap_or(true);
    let supports_plain_metadata = !matches!(
        method,
        EncryptionMethod::Rc4Bits40 | EncryptionMethod::Rc4Bits128
    );

    Some(EncryptionSettings {
        method,
        user_password: String::new(),
        owner_password: String::new(),
        permissions,
        plain_metadata: !encrypt_metadata && supports_plain_metadata,
    })
}

fn crypt_filter_uses(encrypt_dict: &Dict, target_cfm: &[u8]) -> bool {
    let Some(cf) = encrypt_dict.get("CF").and_then(Object::as_dict) else {
        return false;
    };
    cf.iter().any(|(_, entry)| {
        entry
            .as_dict()
            .and_then(|d| d.get("CFM"))
            .and_then(Object::as_name)
            .is_some_and(|n| n.as_bytes() == target_cfm)
    })
}

/// Removes encryption and owner/usage-rights restrictions from `file`, returning an unrestricted
/// [`File`] snapshot that preserves every page and content stream.
///
/// Strips `/Encrypt` by rewriting decrypted objects and removes any catalog `/Perms` dictionary
/// (such as usage-rights `/UR` / `/UR3` entries).
///
/// # Errors
///
/// Returns [`WritePdfError::Syntax`] if rewriting or re-opening the file fails.
pub fn remove_usage_restrictions(file: &File) -> Result<File, WritePdfError> {
    let cleaned = if file.root().contains_key("Perms") {
        let mut edit = Edit::new(file);
        edit.update_root(|root| {
            root.remove("Perms");
        });
        edit.commit()
    } else {
        file.clone()
    };

    let bytes = write_pdf(
        &cleaned,
        &WriteOptions {
            encryption: EncryptionChange::Remove,
            ..WriteOptions::default()
        },
    )?;
    let unrestricted = File::open(Arc::from(bytes), &OpenOptions::default())?;
    Ok(unrestricted)
}

// =========================================================================
// E-27: Inline Image Externalization
// =========================================================================

/// Scans every page content stream in `file` for inline images (`BI ... ID ... EI`), creates
/// indirect `/Type /XObject /Subtype /Image` streams in each page's `/Resources /XObject`
/// dictionary, and replaces each inline image with a `Do` operator.
///
/// Returns the updated [`File`] and the total number of inline images externalized.
///
/// # Errors
///
/// Returns [`WritePdfError::Syntax`] or [`WritePdfError::Unsupported`] if a page cannot be edited.
pub fn externalize_inline_images(file: &File) -> Result<(File, usize), WritePdfError> {
    let mut edit = Edit::new(file);
    let mut total_externalized = 0_usize;

    for page_index in 0..file.page_count() {
        let snapshot = edit.file().clone();
        let page = snapshot.page(page_index)?;
        let Some(page_id) = page.id() else {
            return Err(WritePdfError::Unsupported(
                "cannot externalize inline images on a page stored inline in the page tree",
            ));
        };

        let content = read_page_content_bytes(&snapshot, page.dict());
        if content.is_empty() {
            continue;
        }

        let items: Vec<ContentItem<'_>> = ContentParser::new(&content, 64).collect();
        let has_inline = items
            .iter()
            .any(|item| matches!(item, ContentItem::InlineImage { .. }));
        if !has_inline {
            continue;
        }

        let mut resources = page
            .attribute("Resources")
            .and_then(|o| snapshot.resolve(o).as_dict().cloned())
            .unwrap_or_default();
        let mut xobjects = snapshot
            .get(&resources, "XObject")
            .as_dict()
            .cloned()
            .unwrap_or_default();
        let color_spaces = snapshot
            .get(&resources, "ColorSpace")
            .as_dict()
            .cloned()
            .unwrap_or_default();

        let mut rewritten = Vec::with_capacity(content.len());
        let mut counter = 0_usize;

        for item in items {
            match item {
                ContentItem::Operation { operands, operator } => {
                    for operand in &operands {
                        print(&mut rewritten, operand);
                        rewritten.push(b' ');
                    }
                    rewritten.extend_from_slice(operator);
                    rewritten.push(b'\n');
                }
                ContentItem::InlineImage { mut dict, data } => {
                    dict.set("Type", Object::name("XObject"));
                    dict.set("Subtype", Object::name("Image"));
                    dict.remove("Length");

                    // Resolve named page color spaces referenced by the inline image.
                    if let Some(Object::Name(cs_name)) = dict.get("ColorSpace").cloned()
                        && let Some(resolved_cs) = color_spaces.get_bytes(cs_name.as_bytes())
                    {
                        dict.set("ColorSpace", resolved_cs.clone());
                    }

                    let xobj_ref = edit.add(Stream::new(dict, data.to_vec()));
                    let res_name = fresh_resource_name(&xobjects, "ImExt", &mut counter);
                    xobjects.insert(res_name.clone(), xobj_ref.into());
                    print(&mut rewritten, &Object::Name(res_name));
                    rewritten.extend_from_slice(b" Do\n");
                    total_externalized += 1;
                }
            }
        }

        resources.set("XObject", xobjects);
        let mut stream_dict = Dict::new();
        stream_dict.set("Filter", Object::name("FlateDecode"));
        let new_content = edit.add(Stream::new(stream_dict, encode_flate(&rewritten, 6)));

        edit.update_dict(page_id, |dict| {
            dict.set("Contents", new_content);
            dict.set("Resources", resources);
        })?;
    }

    Ok((edit.commit(), total_externalized))
}

fn read_page_content_bytes(file: &File, page_dict: &Dict) -> Vec<u8> {
    let contents = file.get(page_dict, "Contents");
    let parts = match &contents {
        Object::Array(arr) => arr.as_slice(),
        single => std::slice::from_ref(single),
    };
    let mut out = Vec::new();
    for part in parts {
        if let Object::Stream(stream) = file.resolve(part) {
            let decoded = file.stream_bytes(&stream);
            if !out.is_empty() && !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(&decoded.data);
        }
    }
    out
}

fn fresh_resource_name(dict: &Dict, prefix: &str, counter: &mut usize) -> Name {
    loop {
        *counter += 1;
        let candidate = Name::new(format!("{prefix}{}", *counter));
        if dict.get_bytes(candidate.as_bytes()).is_none() {
            return candidate;
        }
    }
}

// =========================================================================
// E-31: Page Thumbnails (/Thumb)
// =========================================================================

/// Reads and decodes the embedded `/Thumb` image of 0-based `page_index`, if present.
///
/// Supports raw/Flate/ASCII-encoded `DeviceGray`, `DeviceRGB`, `DeviceCMYK`, and `Indexed`
/// thumbnails as well as `DCTDecode` (JPEG) and `JPXDecode` (JPEG 2000) thumbnail streams.
///
/// # Errors
///
/// Returns [`WritePdfError::Syntax`] if `page_index` is out of range, or
/// [`WritePdfError::InvalidInput`] / [`WritePdfError::Codec`] if the thumbnail stream is malformed.
pub fn read_page_thumbnail(
    file: &File,
    page_index: usize,
) -> Result<Option<ImageData>, WritePdfError> {
    let page = file.page(page_index)?;
    let Some(thumb_entry) = page.dict().get("Thumb") else {
        return Ok(None);
    };
    let resolved = file.resolve(thumb_entry);
    let Some(stream) = resolved.as_stream() else {
        return Ok(None);
    };

    let width = file
        .get(&stream.dict, "Width")
        .as_int()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&w| w > 0)
        .ok_or(WritePdfError::InvalidInput("thumbnail has invalid /Width"))?;
    let height = file
        .get(&stream.dict, "Height")
        .as_int()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&h| h > 0)
        .ok_or(WritePdfError::InvalidInput("thumbnail has invalid /Height"))?;
    let bpc = file
        .get(&stream.dict, "BitsPerComponent")
        .as_int()
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(8);

    let partly = file.stream_partly_decoded(stream);
    if let Some(img_filter) = partly.image {
        let decode_opts = DecodeOptions::default();
        if img_filter.name == "DCTDecode" {
            let decoded = decode_dct(&partly.decoded.data, &decode_opts)?;
            return Ok(Some(decoded.image));
        }
        let decoded = decode_image(&partly.decoded.data, &decode_opts)?;
        return Ok(Some(decoded));
    }

    let model = parse_thumbnail_color_space(file, &stream.dict)?;
    let row_bytes = (width as usize)
        .saturating_mul(model.components())
        .saturating_mul(usize::from(bpc))
        .div_ceil(8);
    let expected = row_bytes.saturating_mul(height as usize);
    let mut data = partly.decoded.data;
    if data.len() < expected {
        data.resize(expected, 0);
    } else {
        data.truncate(expected);
    }

    Ok(Some(ImageData {
        width,
        height,
        bits_per_component: bpc,
        model,
        alpha: AlphaMode::None,
        stride: row_bytes,
        data,
        icc: None,
        dpi: None,
        orientation: 1,
    }))
}

fn parse_thumbnail_color_space(file: &File, dict: &Dict) -> Result<SampleModel, WritePdfError> {
    let cs = file.get(dict, "ColorSpace");
    match &cs {
        Object::Name(n) if *n == "DeviceGray" || *n == "G" => Ok(SampleModel::Gray),
        Object::Name(n) if *n == "DeviceRGB" || *n == "RGB" => Ok(SampleModel::Rgb),
        Object::Name(n) if *n == "DeviceCMYK" || *n == "CMYK" => Ok(SampleModel::Cmyk),
        Object::Array(items) => {
            let first = items
                .first()
                .map(|o| file.resolve(o))
                .and_then(|o| o.as_name().cloned());
            match first.as_ref().map(Name::as_bytes) {
                Some(b"Indexed" | b"I") => {
                    let lookup_obj = items.get(3).map(|o| file.resolve(o)).ok_or(
                        WritePdfError::InvalidInput("indexed thumbnail missing palette"),
                    )?;
                    let palette_bytes = match lookup_obj {
                        Object::String(s) => s.as_bytes().to_vec(),
                        Object::Stream(st) => file.stream_bytes(&st).data,
                        _ => {
                            return Err(WritePdfError::InvalidInput(
                                "indexed thumbnail palette must be string or stream",
                            ));
                        }
                    };
                    Ok(SampleModel::Indexed {
                        palette: Arc::from(palette_bytes),
                    })
                }
                Some(b"CalGray") => Ok(SampleModel::Gray),
                Some(b"CalRGB") => Ok(SampleModel::Rgb),
                Some(b"Lab") => Ok(SampleModel::Lab),
                Some(b"ICCBased") => {
                    let comps = items
                        .get(1)
                        .map(|o| file.resolve(o))
                        .and_then(|o| o.as_stream().cloned())
                        .and_then(|st| file.get(&st.dict, "N").as_int())
                        .unwrap_or(3);
                    Ok(match comps {
                        1 => SampleModel::Gray,
                        4 => SampleModel::Cmyk,
                        _ => SampleModel::Rgb,
                    })
                }
                _ => Ok(SampleModel::Rgb),
            }
        }
        _ => Ok(SampleModel::Rgb),
    }
}

/// Encodes `thumb` as a `FlateDecode` image stream and attaches it as `/Thumb` on 0-based
/// `page_index`, returning the updated [`File`] snapshot.
///
/// # Errors
///
/// Returns [`WritePdfError::InvalidInput`] if `thumb` has zero dimensions or an unsupported color
/// model, [`WritePdfError::Syntax`] if `page_index` is out of range, or
/// [`WritePdfError::Unsupported`] if the page is stored inline in the page tree.
pub fn write_page_thumbnail(
    file: &File,
    page_index: usize,
    thumb: &ImageData,
) -> Result<File, WritePdfError> {
    if thumb.width == 0 || thumb.height == 0 {
        return Err(WritePdfError::InvalidInput(
            "thumbnail image dimensions must be positive",
        ));
    }
    let page = file.page(page_index)?;
    let Some(page_id) = page.id() else {
        return Err(WritePdfError::Unsupported(
            "cannot attach thumbnail to an inline page",
        ));
    };

    let color_space = match &thumb.model {
        SampleModel::Gray => Object::name("DeviceGray"),
        SampleModel::Rgb => Object::name("DeviceRGB"),
        SampleModel::Cmyk => Object::name("DeviceCMYK"),
        SampleModel::Indexed { palette } => {
            let entries = (palette.len() / 3).saturating_sub(1).min(255);
            vec![
                Object::name("Indexed"),
                Object::name("DeviceRGB"),
                Object::Int(entries as i64),
                Object::String(PdfString::new_hex(palette.as_ref())),
            ]
            .into()
        }
        _ => {
            return Err(WritePdfError::InvalidInput(
                "thumbnail color space must be Gray, RGB, CMYK, or Indexed",
            ));
        }
    };

    let color_comps = thumb.model.components();
    let total_comps = thumb.samples_per_pixel();
    let bpc = thumb.bits_per_component;
    let packed = pack_thumbnail_samples(thumb, color_comps, total_comps, bpc)?;

    let mut dict = Dict::new();
    dict.set("Type", Object::name("XObject"));
    dict.set("Subtype", Object::name("Image"));
    dict.set("Width", thumb.width);
    dict.set("Height", thumb.height);
    dict.set("ColorSpace", color_space);
    dict.set("BitsPerComponent", i32::from(bpc));
    dict.set("Filter", Object::name("FlateDecode"));

    let compressed = encode_flate(&packed, 6);
    let mut edit = Edit::new(file);
    let thumb_ref = edit.add(Stream::new(dict, compressed));
    edit.update_dict(page_id, |page_dict| {
        page_dict.set("Thumb", thumb_ref);
    })?;
    Ok(edit.commit())
}

fn pack_thumbnail_samples(
    thumb: &ImageData,
    color_comps: usize,
    total_comps: usize,
    bpc: u8,
) -> Result<Vec<u8>, WritePdfError> {
    let bytes_per_sample = match bpc {
        1 => 0_usize,
        8 => 1,
        16 => 2,
        _ => {
            return Err(WritePdfError::InvalidInput(
                "thumbnail BitsPerComponent must be 1, 8, or 16",
            ));
        }
    };
    let out_row_bytes = (thumb.width as usize)
        .saturating_mul(color_comps)
        .saturating_mul(usize::from(bpc))
        .div_ceil(8);
    let mut packed = Vec::with_capacity(out_row_bytes.saturating_mul(thumb.height as usize));

    for y in 0..thumb.height {
        let row = thumb.row(y).ok_or(WritePdfError::InvalidInput(
            "thumbnail image rows are truncated",
        ))?;
        if thumb.alpha == AlphaMode::None || bytes_per_sample == 0 {
            let take = out_row_bytes.min(row.len());
            packed.extend_from_slice(&row[..take]);
            if take < out_row_bytes {
                packed.resize(packed.len() + (out_row_bytes - take), 0);
            }
        } else {
            let pixel_in = total_comps * bytes_per_sample;
            let pixel_out = color_comps * bytes_per_sample;
            for px in row.chunks_exact(pixel_in) {
                packed.extend_from_slice(&px[..pixel_out]);
            }
        }
    }
    Ok(packed)
}

/// Removes `/Thumb` entries from every page in `file` and returns the updated [`File`].
#[must_use]
pub fn remove_page_thumbnails(file: &File) -> File {
    let mut edit = Edit::new(file);
    for page_index in 0..file.page_count() {
        let Ok(page) = file.page(page_index) else {
            continue;
        };
        if page.dict().contains_key("Thumb")
            && let Some(page_id) = page.id()
        {
            let _ = edit.update_dict(page_id, |dict| {
                dict.remove("Thumb");
            });
        }
    }
    edit.commit()
}

// =========================================================================
// Zero-dependency JSON AST, Parser, Serializer, Base64 & Hex Helpers
// =========================================================================

#[derive(Debug, Clone, PartialEq)]
enum JsonVal {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Str(String),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
}

impl JsonVal {
    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Real(r) => Some(*r),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(arr) => Some(arr),
            _ => None,
        }
    }

    fn as_object(&self) -> Option<&[(String, Self)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }
}

fn find_json_field<'a>(entries: &'a [(String, JsonVal)], key: &str) -> Option<&'a JsonVal> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn write_json(val: &JsonVal, out: &mut String, layout: JsonLayout, depth: usize) {
    match val {
        JsonVal::Null => out.push_str("null"),
        JsonVal::Bool(true) => out.push_str("true"),
        JsonVal::Bool(false) => out.push_str("false"),
        JsonVal::Int(i) => {
            let _ = write!(out, "{i}");
        }
        JsonVal::Real(r) => {
            let mut text = format_real(*r);
            if !text.contains('.') {
                text.push_str(".0");
            }
            out.push_str(&text);
        }
        JsonVal::Str(s) => write_json_string(s, out),
        JsonVal::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if layout == JsonLayout::Pretty {
                    out.push('\n');
                    push_indent(out, depth + 1);
                }
                write_json(item, out, layout, depth + 1);
            }
            if layout == JsonLayout::Pretty {
                out.push('\n');
                push_indent(out, depth);
            }
            out.push(']');
        }
        JsonVal::Object(entries) => {
            if entries.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (idx, (k, v)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if layout == JsonLayout::Pretty {
                    out.push('\n');
                    push_indent(out, depth + 1);
                }
                write_json_string(k, out);
                if layout == JsonLayout::Pretty {
                    out.push_str(": ");
                } else {
                    out.push(':');
                }
                write_json(v, out, layout, depth + 1);
            }
            if layout == JsonLayout::Pretty {
                out.push('\n');
                push_indent(out, depth);
            }
            out.push('}');
        }
    }
}

fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    src: &'a [u8],
    pos: usize,
}

fn parse_json(input: &str) -> Result<JsonVal, WritePdfError> {
    let mut parser = JsonParser {
        src: input.as_bytes(),
        pos: 0,
    };
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.src.len() {
        return Err(WritePdfError::InvalidInput(
            "trailing characters after JSON",
        ));
    }
    Ok(val)
}

impl<'a> JsonParser<'a> {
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

    fn parse_value(&mut self, depth: usize) -> Result<JsonVal, WritePdfError> {
        if depth > MAX_JSON_DEPTH {
            return Err(WritePdfError::LimitExceeded("JSON nesting depth exceeded"));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal(b"null", JsonVal::Null),
            Some(b't') => self.parse_literal(b"true", JsonVal::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", JsonVal::Bool(false)),
            Some(b'"') => Ok(JsonVal::Str(self.parse_string()?)),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(WritePdfError::InvalidInput("unexpected JSON token")),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: JsonVal) -> Result<JsonVal, WritePdfError> {
        if self.src.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(WritePdfError::InvalidInput("invalid JSON literal"))
        }
    }

    fn parse_string(&mut self) -> Result<String, WritePdfError> {
        if self.peek() != Some(b'"') {
            return Err(WritePdfError::InvalidInput("expected JSON string"));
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
                        .ok_or(WritePdfError::InvalidInput("unterminated JSON escape"))?;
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
                                    return Err(WritePdfError::InvalidInput(
                                        "unpaired high surrogate in JSON string",
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(WritePdfError::InvalidInput(
                                        "invalid low surrogate in JSON string",
                                    ));
                                }
                                let scalar = 0x10000
                                    + ((u32::from(code - 0xD800) << 10) | u32::from(low - 0xDC00));
                                let ch = char::from_u32(scalar)
                                    .ok_or(WritePdfError::InvalidInput("invalid unicode scalar"))?;
                                out.push(ch);
                            } else {
                                let ch = char::from_u32(u32::from(code))
                                    .ok_or(WritePdfError::InvalidInput("invalid unicode escape"))?;
                                out.push(ch);
                            }
                        }
                        _ => return Err(WritePdfError::InvalidInput("invalid JSON escape")),
                    }
                }
                c if c < 0x20 => {
                    return Err(WritePdfError::InvalidInput(
                        "unescaped control character in JSON string",
                    ));
                }
                _ => {
                    // Decode UTF-8 sequence starting at `self.pos - 1`.
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.src[start..])
                        .map_err(|_| WritePdfError::InvalidInput("invalid UTF-8 in JSON"))?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or(WritePdfError::InvalidInput("invalid UTF-8 in JSON"))?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err(WritePdfError::InvalidInput("unterminated JSON string"))
    }

    fn parse_hex4(&mut self) -> Result<u16, WritePdfError> {
        let bytes = self
            .src
            .get(self.pos..self.pos + 4)
            .ok_or(WritePdfError::InvalidInput("truncated \\uXXXX escape"))?;
        self.pos += 4;
        let mut val = 0_u16;
        for &b in bytes {
            let n =
                hex_nibble(b).ok_or(WritePdfError::InvalidInput("invalid hex digit in \\uXXXX"))?;
            val = (val << 4) | u16::from(n);
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonVal, WritePdfError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == digits_start {
            return Err(WritePdfError::InvalidInput("invalid JSON number"));
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            let frac_start = self.pos;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(WritePdfError::InvalidInput(
                    "invalid fraction in JSON number",
                ));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(WritePdfError::InvalidInput(
                    "invalid exponent in JSON number",
                ));
            }
        }
        let text = std::str::from_utf8(&self.src[start..self.pos])
            .map_err(|_| WritePdfError::InvalidInput("invalid UTF-8 in JSON number"))?;
        if is_float {
            let val: f64 = text
                .parse()
                .map_err(|_| WritePdfError::InvalidInput("invalid floating-point JSON number"))?;
            if !val.is_finite() {
                return Err(WritePdfError::InvalidInput("non-finite JSON number"));
            }
            Ok(JsonVal::Real(val))
        } else {
            let val: i64 = text
                .parse()
                .map_err(|_| WritePdfError::InvalidInput("integer out of range in JSON"))?;
            Ok(JsonVal::Int(val))
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonVal, WritePdfError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Array(items));
                }
                _ => {
                    return Err(WritePdfError::InvalidInput(
                        "expected ',' or ']' in JSON array",
                    ));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonVal, WritePdfError> {
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(WritePdfError::InvalidInput("expected ':' in JSON object"));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Object(entries));
                }
                _ => {
                    return Err(WritePdfError::InvalidInput(
                        "expected ',' or '}' in JSON object",
                    ));
                }
            }
        }
    }
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(B64_TABLE[((triple >> 18) & 0x3F) as usize]));
        out.push(char::from(B64_TABLE[((triple >> 12) & 0x3F) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(B64_TABLE[((triple >> 6) & 0x3F) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(B64_TABLE[(triple & 0x3F) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, WritePdfError> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return Err(WritePdfError::InvalidInput("invalid Base64 length"));
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk[2] != b'=' {
            let c = b64_val(chunk[2])?;
            out.push((((b & 0x0F) << 4) | (c >> 2)) as u8);
            if chunk[3] != b'=' {
                let d = b64_val(chunk[3])?;
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
    }
    Ok(out)
}

fn b64_val(b: u8) -> Result<u32, WritePdfError> {
    match b {
        b'A'..=b'Z' => Ok(u32::from(b - b'A')),
        b'a'..=b'z' => Ok(u32::from(b - b'a' + 26)),
        b'0'..=b'9' => Ok(u32::from(b - b'0' + 52)),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(WritePdfError::InvalidInput("invalid Base64 character")),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0F)]));
    }
    out
}

fn hex_decode(text: &str) -> Result<Vec<u8>, WritePdfError> {
    let clean: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(2) {
        return Err(WritePdfError::InvalidInput(
            "hex string must have even length",
        ));
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0]).ok_or(WritePdfError::InvalidInput("invalid hex digit"))?;
        let lo = hex_nibble(pair[1]).ok_or(WritePdfError::InvalidInput("invalid hex digit"))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<StreamJsonMode>();
    assert_shared::<JsonLayout>();
    assert_shared::<PdfJsonOptions>();
    assert_shared::<LinearizationReport>();
};

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rich_file() -> File {
        let mut edit = Edit::new(&File::empty());
        let stream_bytes = b"BT /F1 12 Tf 20 100 Td (Hello Gate 18!) Tj ET\n".to_vec();
        let mut stream_dict = Dict::new();
        stream_dict.set("Filter", Object::name("FlateDecode"));
        stream_dict.set("CustomReal", Object::Real(Real::new(3.25)));
        let content_ref = edit.add(Stream::new(stream_dict, encode_flate(&stream_bytes, 6)));

        let mut font = Dict::new();
        font.set("Type", Object::name("Font"));
        font.set("Subtype", Object::name("Type1"));
        font.set("BaseFont", Object::name("Helvetica"));
        let font_ref = edit.add(font);

        let mut fonts = Dict::new();
        fonts.set("F1", font_ref);
        let mut resources = Dict::new();
        resources.set("Font", fonts);

        let mut page = Dict::new();
        page.set("MediaBox", vec![0.into(), 0.into(), 300.into(), 200.into()]);
        page.set("Contents", content_ref);
        page.set("Resources", resources);
        edit.insert_page(0, page).expect("inserts page");

        let mut info = Dict::new();
        info.set("Title", PdfString::new(b"Gate 18 Round-Trip"));
        info.set("HexTag", PdfString::new_hex([0xDE, 0xAD, 0xBE, 0xEF]));
        info.set("RawBytes", PdfString::new([0xFF, 0x00, 0x80, 0x7F]));
        info.set("FlagTrue", true);
        info.set("FlagFalse", false);
        info.set("NullVal", Object::Null);
        info.set("IntVal", -42_i64);
        info.set("RealVal", Object::Real(Real::new(1.5)));
        info.set("Odd#Name/Key", Object::name("Value#1"));
        let info_ref = edit.add(info);
        edit.set_trailer_entry("Info", Some(info_ref.into()));

        // Commit, serialize, and reopen so all lengths and xref entries are canonical.
        let bytes = write_pdf(&edit.commit(), &WriteOptions::default()).expect("writes");
        File::open(Arc::from(bytes), &OpenOptions::default()).expect("opens")
    }

    #[test]
    fn gate18_pdf_json_round_trip_is_bit_exact() {
        let original = sample_rich_file();
        let json = pdf_to_json(&original, &PdfJsonOptions::default()).expect("to json");
        let restored = json_to_pdf(&json).expect("from json");

        assert_eq!(restored.version(), original.version());
        assert_eq!(restored.page_count(), original.page_count());
        assert_eq!(restored.object_ids(), original.object_ids());

        for id in original.object_ids() {
            let orig_obj = original.object(id);
            let rest_obj = restored.object(id);
            match (&orig_obj, &rest_obj) {
                (Object::Stream(a), Object::Stream(b)) => {
                    assert_eq!(a.dict, b.dict, "stream dict mismatch on {id}");
                    assert_eq!(
                        original.stream_raw(a),
                        restored.stream_raw(b),
                        "stream raw bytes mismatch on {id}"
                    );
                }
                _ => assert_eq!(orig_obj, rest_obj, "object mismatch on {id}"),
            }
        }

        // Verify hex flag and trailer Info keys survived verbatim.
        let info_obj = restored.get(restored.trailer(), "Info");
        let info = info_obj.as_dict().expect("info dict");
        assert!(
            info.get("HexTag")
                .and_then(Object::as_string)
                .is_some_and(PdfString::is_hex)
        );
        assert_eq!(
            info.get("RawBytes")
                .and_then(Object::as_string)
                .map(PdfString::as_bytes),
            Some(&[0xFF_u8, 0x00, 0x80, 0x7F][..])
        );
        assert_eq!(info.get("IntVal"), Some(&Object::Int(-42)));
        assert_eq!(info.get("RealVal"), Some(&Object::Real(Real::new(1.5))));
    }

    #[test]
    fn update_from_json_patches_and_deletes_objects() {
        let original = sample_rich_file();
        let info_ref = original
            .trailer()
            .get("Info")
            .and_then(Object::as_reference)
            .expect("info ref");
        let patch = format!(
            r#"{{
                "objects": {{
                    "{} {}": {{
                        "/Title": {{"$string": "Patched Title"}}
                    }},
                    "99 0": {{
                        "/Note": {{"$name": "Added"}}
                    }}
                }}
            }}"#,
            info_ref.number, info_ref.generation
        );
        let updated = update_from_json(&original, &patch).expect("patch applies");
        let title = updated
            .get(updated.trailer(), "Info")
            .as_dict()
            .and_then(|d| d.get("Title"))
            .and_then(Object::as_string)
            .map(PdfString::to_text);
        assert_eq!(title.as_deref(), Some("Patched Title"));
        assert_eq!(
            updated
                .object(ObjRef::new(99, 0))
                .as_dict()
                .and_then(|d| d.get("Note")),
            Some(&Object::name("Added"))
        );

        let delete_patch = r#"{"delete_objects": ["99 0"]}"#;
        let deleted = update_from_json(&updated, delete_patch).expect("delete applies");
        assert!(deleted.object(ObjRef::new(99, 0)).is_null());
    }

    #[test]
    fn qdf_write_manual_edit_and_fix_qdf_recalculates_lengths_and_xref() {
        let original = sample_rich_file();
        let qdf = write_qdf(&original).expect("writes QDF");
        let text = String::from_utf8(qdf).expect("QDF is valid UTF-8");
        assert!(text.contains("%QDF-1.0"));
        assert!(text.contains("%% Page 1"));
        assert!(text.contains("Hello Gate 18!"));

        // Simulate a manual text edit that changes stream byte length.
        let edited = text.replace(
            "(Hello Gate 18!)",
            "(Hello Manually Edited Much Longer QDF Content!)",
        );
        let fixed = fix_qdf(edited.as_bytes()).expect("fixes QDF");
        let reopened = File::open(Arc::from(fixed), &OpenOptions::default()).expect("opens fixed");
        assert!(
            !reopened.was_repaired(),
            "xref should be exact without repair"
        );
        let page = reopened.page(0).expect("page 0");
        let content = read_page_content_bytes(&reopened, page.dict());
        assert!(
            String::from_utf8_lossy(&content)
                .contains("Hello Manually Edited Much Longer QDF Content!")
        );
    }

    #[test]
    fn check_linearization_validates_valid_and_broken_files() {
        let base = sample_rich_file();
        assert!(!check_linearization(&base).is_linearized);

        let lin_bytes = write_pdf(
            &base,
            &WriteOptions {
                linearize: true,
                ..WriteOptions::default()
            },
        )
        .expect("linearizes");
        let lin_file = File::open(Arc::from(lin_bytes.clone()), &OpenOptions::default())
            .expect("opens linearized");
        let report = check_linearization(&lin_file);
        assert!(report.is_linearized);
        assert!(report.is_valid, "issues: {:?}", report.issues);
        assert_eq!(report.declared_length, Some(lin_bytes.len()));
        assert_eq!(report.declared_page_count, Some(1));

        // Corrupt file length by appending trailing bytes; check_linearization must detect /L mismatch.
        let mut tampered = lin_bytes;
        tampered.extend_from_slice(b"\n% trailing junk\n");
        let tampered_file =
            File::open(Arc::from(tampered), &OpenOptions::default()).expect("opens tampered");
        let bad_report = check_linearization(&tampered_file);
        assert!(bad_report.is_linearized);
        assert!(!bad_report.is_valid);
        assert!(bad_report.issues.iter().any(|i| i.contains("/L")));
    }

    #[test]
    fn copy_encryption_settings_and_remove_usage_restrictions() {
        let base = sample_rich_file();
        assert!(copy_encryption_settings(&base).is_none());

        let settings = EncryptionSettings {
            method: EncryptionMethod::Aes256,
            user_password: "user".to_owned(),
            owner_password: "owner".to_owned(),
            permissions: Permissions::PRINT,
            plain_metadata: true,
        };
        let enc_bytes = write_pdf(
            &base,
            &WriteOptions {
                encryption: EncryptionChange::Set(settings),
                ..WriteOptions::default()
            },
        )
        .expect("encrypts");
        let enc_file = File::open(
            Arc::from(enc_bytes),
            &OpenOptions {
                password: Some("user".to_owned()),
                ..OpenOptions::default()
            },
        )
        .expect("opens encrypted");
        let copied = copy_encryption_settings(&enc_file).expect("copies settings");
        assert_eq!(copied.method, EncryptionMethod::Aes256);
        assert_eq!(copied.permissions, Permissions::PRINT);
        assert!(copied.plain_metadata);

        let unrestricted = remove_usage_restrictions(&enc_file).expect("removes restrictions");
        assert!(!unrestricted.is_encrypted());
        assert_eq!(unrestricted.permissions(), Permissions::ALL);
        assert_eq!(unrestricted.page_count(), 1);
    }

    #[test]
    fn externalizes_inline_images_into_xobjects() {
        let mut edit = Edit::new(&File::empty());
        let stream_data =
            b"q 10 0 0 10 0 0 cm BI /W 2 /H 2 /BPC 8 /CS /G ID \x10\x20\x30\x40 EI Q\n".to_vec();
        let content_ref = edit.add(Stream::new(Dict::new(), stream_data));
        let mut page = Dict::new();
        page.set("MediaBox", vec![0.into(), 0.into(), 100.into(), 100.into()]);
        page.set("Contents", content_ref);
        edit.insert_page(0, page).expect("inserts page");
        let file = edit.commit();

        let (updated, count) = externalize_inline_images(&file).expect("externalizes");
        assert_eq!(count, 1);
        let p0 = updated.page(0).expect("page 0");
        let content =
            String::from_utf8_lossy(&read_page_content_bytes(&updated, p0.dict())).into_owned();
        assert!(!content.contains("BI"));
        assert!(content.contains("/ImExt1 Do"));
        let res = updated.get(p0.dict(), "Resources");
        let xobjs = updated.get(res.as_dict().expect("resources"), "XObject");
        let im_obj = updated.get(xobjs.as_dict().expect("xobject"), "ImExt1");
        let im_stream = im_obj.as_stream().expect("image stream");
        assert_eq!(im_stream.dict.get("Subtype"), Some(&Object::name("Image")));
        assert_eq!(updated.stream_bytes(im_stream).data, b"\x10\x20\x30\x40");
    }

    #[test]
    fn page_thumbnail_write_read_and_remove_round_trip() {
        let base = sample_rich_file();
        assert_eq!(read_page_thumbnail(&base, 0).expect("reads none"), None);

        let mut thumb = ImageData::new(4, 3, 8, SampleModel::Rgb, AlphaMode::None, 1024)
            .expect("creates thumb");
        for (i, byte) in thumb.data.iter_mut().enumerate() {
            *byte = (i * 19 % 251) as u8;
        }
        let with_thumb = write_page_thumbnail(&base, 0, &thumb).expect("writes thumb");
        let read_back = read_page_thumbnail(&with_thumb, 0)
            .expect("reads thumb")
            .expect("thumbnail present");
        assert_eq!(read_back.width, 4);
        assert_eq!(read_back.height, 3);
        assert_eq!(read_back.model, SampleModel::Rgb);
        assert_eq!(read_back.data, thumb.data);

        let stripped = remove_page_thumbnails(&with_thumb);
        assert_eq!(read_page_thumbnail(&stripped, 0).expect("reads none"), None);
    }
}
