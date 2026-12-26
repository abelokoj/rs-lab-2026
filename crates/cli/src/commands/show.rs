//! `rupdf show` -- inspect PDF trailers, cross-reference objects, pages, outlines, `JavaScript`,
//! grep-formatted object dumps, and arbitrary object/path selectors.

use std::fs;
use std::io::Write;
use std::sync::Arc;

use rupdf::{Document, OpenOptions as DocOpenOptions, OutlineItem};
use rupdf_display::LinkTarget;
use rupdf_pdf::interactive::{FieldKind, FieldValue, Form};
use rupdf_pdf::protect::{ExportOptions, export_fdf, export_xfdf};
use rupdf_pdf::syntax::{File, Object, OpenOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::CliResult;
use crate::output_fmt::{RunIo, apply_parsed_resource_dirs, write_output_bytes};
use crate::pdf_fmt::{FormatStyle, format_dict, format_object, object_to_json, resolve_selector};

const SHOW_SHORT: &str = "p:o:begrL";
const SHOW_LONG: &[LongFlag] = &[
    LongFlag::value("password"),
    LongFlag::value("output"),
    LongFlag::switch("fdf"),
    LongFlag::switch("xfdf"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs the `show` command.
///
/// # Errors
///
/// Returns [`CliError`] if the PDF cannot be opened or a selector is invalid.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: SHOW_SHORT,
        long: SHOW_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        write_help(io)?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let binary_mode = parsed.has('b');
    let raw_stream = parsed.has('e') || parsed.has('r');
    let grep_mode = parsed.has('g');
    let list_lengths_only = parsed.has('L');
    let output_path = parsed.value('o').or_else(|| parsed.long_value("output"));

    let selectors: Vec<String> = if parsed.has_long("fdf") {
        vec!["fdf".to_owned()]
    } else if parsed.has_long("xfdf") {
        vec!["xfdf".to_owned()]
    } else if parsed.positionals().len() > 1 {
        parsed.positionals()[1..].to_vec()
    } else if list_lengths_only {
        vec!["xref".to_owned()]
    } else {
        vec!["trailer".to_owned()]
    };

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        Arc::clone(&raw),
        &OpenOptions {
            password: parsed
                .value('p')
                .or_else(|| parsed.long_value("password"))
                .map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;

    let style = if grep_mode {
        FormatStyle::Grep
    } else {
        FormatStyle::Pretty
    };

    let mut out_bytes: Vec<u8> = Vec::new();
    let mut json_results: Vec<Value> = Vec::new();

    for selector in &selectors {
        match selector.as_str() {
            "trailer" => {
                let text = format_dict(file.trailer(), style, false);
                writeln!(out_bytes, "trailer\n{text}")?;
                json_results.push(json!({
                    "selector": "trailer",
                    "value": object_to_json(&Object::from(file.trailer().clone())),
                }));
            }
            "xref" => {
                let ids = file.object_ids();
                if !list_lengths_only {
                    writeln!(out_bytes, "xref ({} objects):", ids.len())?;
                }
                let mut entries = Vec::with_capacity(ids.len());
                for id in ids {
                    let obj = file.object(id);
                    let kind = object_kind(&obj);
                    let byte_len = object_byte_length(&file, &obj, raw_stream);
                    if list_lengths_only {
                        writeln!(
                            out_bytes,
                            "{:6} {:5} {:7} {} bytes",
                            id.number, id.generation, kind, byte_len
                        )?;
                    } else {
                        writeln!(out_bytes, "{:6} {:5} {}", id.number, id.generation, kind)?;
                    }
                    entries.push(json!({
                        "number": id.number,
                        "generation": id.generation,
                        "kind": kind,
                        "length": byte_len,
                    }));
                }
                json_results.push(json!({
                    "selector": "xref",
                    "objects": entries,
                }));
            }
            "pages" => {
                let mut page_entries = Vec::new();
                for idx in 0..file.page_count() {
                    let page = file.page(idx)?;
                    let mb = page.media_box(&file);
                    let id_str = page
                        .id()
                        .map_or_else(|| "inline".to_owned(), |id| format!("{id}"));
                    writeln!(
                        out_bytes,
                        "page {} = {id_str} [{} {} {} {}]",
                        idx + 1,
                        mb.x0,
                        mb.y0,
                        mb.x1,
                        mb.y1
                    )?;
                    page_entries.push(json!({
                        "page": idx + 1,
                        "object": page.id().map(|id| id.number),
                        "media_box": [mb.x0, mb.y0, mb.x1, mb.y1],
                    }));
                }
                json_results.push(json!({
                    "selector": "pages",
                    "pages": page_entries,
                }));
            }
            "grep" => {
                let mut lines = Vec::new();
                for id in file.object_ids() {
                    let obj = file.object(id);
                    let formatted = format_object(&obj, FormatStyle::Grep, false);
                    let line = format!("{} {} obj {formatted}", id.number, id.generation);
                    writeln!(out_bytes, "{line}")?;
                    lines.push(Value::String(line));
                }
                let trailer_line = format!(
                    "trailer {}",
                    format_dict(file.trailer(), FormatStyle::Grep, false)
                );
                writeln!(out_bytes, "{trailer_line}")?;
                lines.push(Value::String(trailer_line));
                json_results.push(json!({
                    "selector": "grep",
                    "lines": lines,
                }));
            }
            "outline" => {
                let doc_opts = apply_parsed_resource_dirs(DocOpenOptions::default(), &parsed)?;
                let doc = Document::from_pdf_file(file.clone(), &doc_opts);
                let outline = doc.outline();
                write_outline_text(&mut out_bytes, &outline, 0)?;
                json_results.push(json!({
                    "selector": "outline",
                    "items": outline_to_json(&outline),
                }));
            }
            "form" => {
                let form = Form::new(&file);
                let has_form = form.has_form();
                let has_xfa = form.has_xfa();
                let need_appearances = form.need_appearances();
                let fields = form.fields();
                if !has_form && fields.is_empty() {
                    writeln!(out_bytes, "form: none")?;
                } else {
                    writeln!(
                        out_bytes,
                        "form ({} fields, need_appearances={}, xfa={}):",
                        fields.len(),
                        need_appearances,
                        has_xfa
                    )?;
                    for field in &fields {
                        let kind = field.kind().map_or("group", FieldKind::js_name);
                        let id_label = field.id().map_or_else(
                            || "direct".to_owned(),
                            |id| format!("{} {} R", id.number, id.generation),
                        );
                        let page_num = field
                            .widgets()
                            .first()
                            .and_then(|w| {
                                w.page()
                                    .or_else(|| w.id().and_then(|wid| form.widget_page(wid)))
                            })
                            .map(|p| p + 1);
                        let val_display =
                            format_field_value(field.kind(), &field.value(), field.is_signed());
                        let mut attrs = Vec::new();
                        if let Some(p) = page_num {
                            attrs.push(format!("page {p}"));
                        }
                        if field.is_read_only() {
                            attrs.push("readonly".to_owned());
                        }
                        if field.is_required() {
                            attrs.push("required".to_owned());
                        }
                        let attr_suffix = if attrs.is_empty() {
                            String::new()
                        } else {
                            format!(", {}", attrs.join(", "))
                        };
                        writeln!(
                            out_bytes,
                            "  [{kind}] {} ({id_label}{attr_suffix}) = {val_display}",
                            field.full_name()
                        )?;
                    }
                }
                let fields_json: Vec<Value> = fields
                    .iter()
                    .map(|field| {
                        let page_num = field
                            .widgets()
                            .first()
                            .and_then(|w| {
                                w.page()
                                    .or_else(|| w.id().and_then(|wid| form.widget_page(wid)))
                            })
                            .map(|p| p + 1);
                        json!({
                            "name": field.full_name(),
                            "partial_name": field.partial_name(),
                            "type": field.kind().map_or("group", FieldKind::js_name),
                            "object": field.id().map(|id| id.number),
                            "page": page_num,
                            "value": field.value().to_plain_string(),
                            "read_only": field.is_read_only(),
                            "required": field.is_required(),
                            "signed": field.is_signed(),
                        })
                    })
                    .collect();
                json_results.push(json!({
                    "selector": "form",
                    "has_form": has_form,
                    "need_appearances": need_appearances,
                    "has_xfa": has_xfa,
                    "fields": fields_json,
                }));
            }
            "fdf" => {
                let fdf = export_fdf(&file, &ExportOptions::default())?;
                out_bytes.extend_from_slice(&fdf);
                json_results.push(json!({
                    "selector": "fdf",
                    "length": fdf.len(),
                }));
            }
            "xfdf" => {
                let xfdf = export_xfdf(&file, &ExportOptions::default())?;
                out_bytes.extend_from_slice(xfdf.as_bytes());
                json_results.push(json!({
                    "selector": "xfdf",
                    "xml": xfdf,
                }));
            }
            "js" => {
                let scripts = collect_document_js(&file);
                for (source_label, code) in &scripts {
                    writeln!(out_bytes, "// --- {source_label} ---")?;
                    writeln!(out_bytes, "{code}")?;
                }
                json_results.push(json!({
                    "selector": "js",
                    "scripts": scripts
                        .into_iter()
                        .map(|(label, code)| json!({ "source": label, "code": code }))
                        .collect::<Vec<_>>(),
                }));
            }
            path_sel => {
                let (obj_id, obj) = resolve_selector(&file, path_sel)?;
                let byte_len = object_byte_length(&file, &obj, raw_stream);
                if list_lengths_only {
                    let label = obj_id.map_or_else(
                        || path_sel.to_owned(),
                        |id| format!("{} {} R", id.number, id.generation),
                    );
                    writeln!(
                        out_bytes,
                        "{label}: {} ({byte_len} bytes)",
                        object_kind(&obj)
                    )?;
                } else if binary_mode {
                    match &obj {
                        Object::Stream(stream) => {
                            let data = if raw_stream {
                                file.stream_raw(stream)
                            } else {
                                file.stream_bytes(stream).data
                            };
                            out_bytes.extend_from_slice(&data);
                        }
                        Object::String(s) => out_bytes.extend_from_slice(s.as_bytes()),
                        other => {
                            let s = format_object(other, style, false);
                            out_bytes.extend_from_slice(s.as_bytes());
                        }
                    }
                } else {
                    if let Some(id) = obj_id {
                        writeln!(out_bytes, "{} {} obj", id.number, id.generation)?;
                    }
                    writeln!(out_bytes, "{}", format_object(&obj, style, false))?;
                    if let Object::Stream(stream) = &obj {
                        let data = if raw_stream {
                            file.stream_raw(stream)
                        } else {
                            file.stream_bytes(stream).data
                        };
                        writeln!(out_bytes, "stream")?;
                        out_bytes.extend_from_slice(&data);
                        if !data.ends_with(b"\n") {
                            out_bytes.push(b'\n');
                        }
                        writeln!(out_bytes, "endstream")?;
                    }
                    if obj_id.is_some() {
                        writeln!(out_bytes, "endobj")?;
                    }
                }
                json_results.push(json!({
                    "selector": path_sel,
                    "object": obj_id.map(|id| id.number),
                    "length": byte_len,
                    "value": object_to_json(&obj),
                }));
            }
        }
    }

    if json_mode && output_path.is_none() {
        io.write_json(&json!({
            "command": "show",
            "input": input_path,
            "results": json_results,
        }))?;
    } else {
        write_output_bytes(io, output_path, &out_bytes)?;
        if json_mode {
            io.write_json(&json!({
                "command": "show",
                "input": input_path,
                "output": output_path,
                "bytes_written": out_bytes.len(),
                "results": json_results,
            }))?;
        }
    }

    Ok(())
}

const fn object_kind(obj: &Object) -> &'static str {
    match obj {
        Object::Null => "null",
        Object::Bool(_) => "bool",
        Object::Int(_) => "int",
        Object::Real(_) => "real",
        Object::String(_) => "string",
        Object::Name(_) => "name",
        Object::Array(_) => "array",
        Object::Dict(_) => "dict",
        Object::Stream(_) => "stream",
        Object::Reference(_) => "ref",
    }
}

fn object_byte_length(file: &File, obj: &Object, raw_stream: bool) -> usize {
    match obj {
        Object::Stream(stream) => {
            if raw_stream {
                file.stream_raw(stream).len()
            } else {
                file.stream_bytes(stream).data.len()
            }
        }
        Object::String(s) => s.as_bytes().len(),
        other => format_object(other, FormatStyle::Grep, false).len(),
    }
}

fn format_field_value(kind: Option<FieldKind>, val: &FieldValue, is_signed: bool) -> String {
    if kind == Some(FieldKind::Signature) {
        return if is_signed {
            "<signed>".to_owned()
        } else {
            "<unsigned>".to_owned()
        };
    }
    match val {
        FieldValue::None => "<empty>".to_owned(),
        FieldValue::Text(s) => format!("{s:?}"),
        FieldValue::Button(state) => format!("/{state}"),
        FieldValue::Choices(items) => format!("{items:?}"),
    }
}

fn format_link_target(target: &LinkTarget) -> String {
    match target {
        LinkTarget::Internal(dest) => format!("page {}", dest.page + 1),
        LinkTarget::Uri(uri) => uri.clone(),
        LinkTarget::Named(name) => format!("#{name}"),
        LinkTarget::File { path, destination } => match destination {
            Some(sub) => format!("{path} ({})", format_link_target(sub)),
            None => path.clone(),
        },
        LinkTarget::Attachment { name, destination } => match destination {
            Some(sub) => format!("attachment:{name} ({})", format_link_target(sub)),
            None => format!("attachment:{name}"),
        },
        LinkTarget::Command(cmd) => format!("command:{cmd}"),
        LinkTarget::Launch(app) => format!("launch:{app}"),
        LinkTarget::Script(_) => "javascript".to_owned(),
        _ => "destination".to_owned(),
    }
}

fn write_outline_text(out: &mut Vec<u8>, items: &[OutlineItem], depth: usize) -> CliResult<()> {
    if items.is_empty() && depth == 0 {
        writeln!(out, "outline: none")?;
        return Ok(());
    }
    let indent = "  ".repeat(depth);
    for item in items {
        match &item.target {
            Some(target) => {
                writeln!(
                    out,
                    "{indent}{} -> {}",
                    item.title,
                    format_link_target(target)
                )?;
            }
            None => {
                writeln!(out, "{indent}{}", item.title)?;
            }
        }
        write_outline_text(out, &item.children, depth + 1)?;
    }
    Ok(())
}

fn outline_to_json(items: &[OutlineItem]) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            let page = item.target.as_ref().and_then(|t| match t {
                LinkTarget::Internal(dest) => Some(dest.page + 1),
                _ => None,
            });
            json!({
                "title": item.title,
                "open": item.open,
                "page": page,
                "target": item.target.as_ref().map(format_link_target),
                "children": outline_to_json(&item.children),
            })
        })
        .collect()
}

fn collect_document_js(file: &File) -> Vec<(String, String)> {
    let mut scripts = Vec::new();
    for id in file.object_ids() {
        let obj = file.object(id);
        let Some(dict) = obj.as_dict() else {
            continue;
        };
        let Some(js_obj) = dict.get("JS") else {
            continue;
        };
        let resolved = file.resolve(js_obj);
        let text = match resolved {
            Object::String(s) => s.to_text(),
            Object::Stream(stream) => {
                String::from_utf8_lossy(&file.stream_bytes(&stream).data).into_owned()
            }
            _ => continue,
        };
        scripts.push((format!("obj {}", id.number), text));
    }
    scripts
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} show [options] <file.pdf> [selectors...]\n\
         \n\
         Inspect PDF internals by keyword (trailer, xref, pages, grep, outline, form, js) or\n\
         object/path selector (e.g. trailer/Root/Pages/Kids/0 or 12/Resources/Font).\n\
         \n\
         Options:\n\
           -p <password>  Password for encrypted PDFs\n\
           -o <path>      Write output to file\n\
           -b             Output raw binary stream/string bytes without PDF headers\n\
           -e / -r        Show raw compressed/undecoded stream bytes\n\
           -L             List only object numbers, types, and byte lengths\n\
           -g             Print dictionaries in single-line grep-friendly format\n\
           --fdf / --xfdf Export interactive AcroForm fields and annotations as FDF or XFDF\n\
           --json         Emit JSON object structure",
        io.program
    )?;
    Ok(())
}
