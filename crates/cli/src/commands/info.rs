//! `rupdf info` -- report document metadata, page boxes, fonts, images, shadings, patterns, and
//! `XObject`s.

use std::collections::BTreeSet;

use rupdf::{Document, MetadataKey, OpenOptions};
use rupdf_core::CancelToken;
use rupdf_pdf::content::page_usage;
use rupdf_pdf::syntax::{Dict, File, Object};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::CliResult;
use crate::output_fmt::{RunIo, apply_parsed_resource_dirs};
use crate::pages::parse_page_ranges;

const INFO_SHORT: &str = "p:FIMPXS";
const INFO_LONG: &[LongFlag] = &[LongFlag::value("font-dir"), LongFlag::value("cmap-dir")];

/// Runs the `info` command.
///
/// # Errors
///
/// Returns [`CliError`] if the document cannot be opened or a page range is invalid.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: INFO_SHORT,
        long: INFO_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        write_help(io)?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let page_specs = &parsed.positionals()[1..];

    let mut open_opts = OpenOptions::default();
    if let Some(pw) = parsed.value('p') {
        open_opts = open_opts.with_password(pw);
    }
    open_opts = apply_parsed_resource_dirs(open_opts, &parsed)?;
    let doc = Document::open_with(input_path, &open_opts)?;

    let any_section = parsed.has('F')
        || parsed.has('I')
        || parsed.has('M')
        || parsed.has('P')
        || parsed.has('S')
        || parsed.has('X');
    let show_fonts = !any_section || parsed.has('F');
    let show_images = !any_section || parsed.has('I');
    let show_media = !any_section || parsed.has('M');
    let show_patterns = !any_section || parsed.has('P');
    let show_shadings = !any_section || parsed.has('S');
    let show_xobjects = !any_section || parsed.has('X');

    let mut meta_map = serde_json::Map::new();
    for (label, key) in [
        ("format", MetadataKey::Format),
        ("encryption", MetadataKey::Encryption),
        ("title", MetadataKey::Title),
        ("author", MetadataKey::Author),
        ("subject", MetadataKey::Subject),
        ("keywords", MetadataKey::Keywords),
        ("creator", MetadataKey::Creator),
        ("producer", MetadataKey::Producer),
        ("creation_date", MetadataKey::CreationDate),
        ("modification_date", MetadataKey::ModificationDate),
        ("language", MetadataKey::Language),
    ] {
        if let Some(val) = doc.metadata(key) {
            meta_map.insert(label.to_owned(), Value::String(val));
        }
    }

    let page_count = doc.page_count();
    let selected = if doc.needs_password() {
        Vec::new()
    } else {
        parse_page_ranges(page_specs, page_count)?
    };

    let mut media_boxes: Vec<Value> = Vec::new();
    let mut fonts_list: Vec<Value> = Vec::new();
    let mut images_list: Vec<Value> = Vec::new();
    let mut patterns_list: Vec<Value> = Vec::new();
    let mut shadings_list: Vec<Value> = Vec::new();
    let mut xobjects_list: Vec<Value> = Vec::new();
    let mut seen_fonts: BTreeSet<String> = BTreeSet::new();
    let mut seen_images: BTreeSet<String> = BTreeSet::new();

    if let Some(pdf) = doc.as_pdf() {
        let file = pdf.file();
        let cancel = CancelToken::new();
        for &idx in &selected {
            let page = file.page(idx)?;
            if show_media {
                let mb = page.media_box(file);
                let cb = page.crop_box(file);
                media_boxes.push(json!({
                    "page": idx + 1,
                    "media_box": [mb.x0, mb.y0, mb.x1, mb.y1],
                    "crop_box": [cb.x0, cb.y0, cb.x1, cb.y1],
                    "rotate": page.geometry(file).rotation(),
                }));
            }
            if (show_fonts || show_images)
                && let Ok(usage) = page_usage(pdf.loader(), idx, &cancel)
            {
                if show_fonts {
                    for f in &usage.fonts {
                        let key = format!("{}|{}", f.font.name(), f.is_embedded);
                        if seen_fonts.insert(key) {
                            fonts_list.push(json!({
                                "page": idx + 1,
                                "name": f.font.name(),
                                "embedded": f.is_embedded,
                                "glyphs_used": f.codes.len(),
                                "object": f.object.as_reference().map(|r| r.number),
                            }));
                        }
                    }
                }
                if show_images {
                    for img in &usage.images {
                        let obj_num = img
                            .object
                            .as_ref()
                            .and_then(Object::as_reference)
                            .map(|r| r.number);
                        let key =
                            format!("{:?}|{}x{}", obj_num, img.image.width(), img.image.height());
                        if seen_images.insert(key) {
                            images_list.push(json!({
                                "page": idx + 1,
                                "width": img.image.width(),
                                "height": img.image.height(),
                                "bpc": img.image.bits_per_component(),
                                "object": obj_num,
                            }));
                        }
                    }
                }
            }
            if show_patterns || show_shadings || show_xobjects {
                let res = page
                    .attribute("Resources")
                    .map(|o| file.resolve(o))
                    .and_then(|o| o.as_dict().cloned())
                    .unwrap_or_default();
                if show_patterns {
                    collect_resource_entries(file, &res, "Pattern", idx + 1, &mut patterns_list);
                }
                if show_shadings {
                    collect_resource_entries(file, &res, "Shading", idx + 1, &mut shadings_list);
                }
                if show_xobjects {
                    collect_resource_entries(file, &res, "XObject", idx + 1, &mut xobjects_list);
                }
            }
        }
    } else if show_media {
        for &idx in &selected {
            if let Ok(b) = doc.page_bounds(idx) {
                media_boxes.push(json!({
                    "page": idx + 1,
                    "media_box": [b.x0, b.y0, b.x1, b.y1],
                }));
            }
        }
    }

    if json_mode {
        io.write_json(&json!({
            "command": "info",
            "input": input_path,
            "format": format!("{:?}", doc.format()),
            "pages": page_count,
            "needs_password": doc.needs_password(),
            "metadata": Value::Object(meta_map),
            "media_boxes": media_boxes,
            "fonts": fonts_list,
            "images": images_list,
            "patterns": patterns_list,
            "shadings": shadings_list,
            "xobjects": xobjects_list,
        }))?;
        return Ok(());
    }

    writeln!(io.stdout, "{input_path}:")?;
    writeln!(io.stdout, "Format: {:?}", doc.format())?;
    writeln!(io.stdout, "Pages: {page_count}")?;
    for (k, v) in &meta_map {
        if let Some(s) = v.as_str() {
            writeln!(io.stdout, "  {k}: {s}")?;
        }
    }
    if show_media && !media_boxes.is_empty() {
        writeln!(io.stdout, "Mediaboxes ({}):", media_boxes.len())?;
        for m in &media_boxes {
            writeln!(io.stdout, "  page {}: {}", m["page"], m["media_box"])?;
        }
    }
    if show_fonts && !fonts_list.is_empty() {
        writeln!(io.stdout, "Fonts ({}):", fonts_list.len())?;
        for f in &fonts_list {
            writeln!(
                io.stdout,
                "  page {}: {} (embedded={}, glyphs={})",
                f["page"],
                f["name"].as_str().unwrap_or(""),
                f["embedded"],
                f["glyphs_used"]
            )?;
        }
    }
    if show_images && !images_list.is_empty() {
        writeln!(io.stdout, "Images ({}):", images_list.len())?;
        for img in &images_list {
            writeln!(
                io.stdout,
                "  page {}: {}x{} {}bpc",
                img["page"], img["width"], img["height"], img["bpc"]
            )?;
        }
    }
    if show_patterns && !patterns_list.is_empty() {
        writeln!(io.stdout, "Patterns ({}):", patterns_list.len())?;
        for p in &patterns_list {
            writeln!(
                io.stdout,
                "  page {}: /{}",
                p["page"],
                p["name"].as_str().unwrap_or("")
            )?;
        }
    }
    if show_shadings && !shadings_list.is_empty() {
        writeln!(io.stdout, "Shadings ({}):", shadings_list.len())?;
        for s in &shadings_list {
            writeln!(
                io.stdout,
                "  page {}: /{}",
                s["page"],
                s["name"].as_str().unwrap_or("")
            )?;
        }
    }
    if show_xobjects && !xobjects_list.is_empty() {
        writeln!(io.stdout, "XObjects ({}):", xobjects_list.len())?;
        for x in &xobjects_list {
            writeln!(
                io.stdout,
                "  page {}: /{} ({})",
                x["page"],
                x["name"].as_str().unwrap_or(""),
                x["subtype"].as_str().unwrap_or("unknown")
            )?;
        }
    }

    Ok(())
}

fn collect_resource_entries(
    file: &File,
    resources: &Dict,
    category: &str,
    page_num: usize,
    out: &mut Vec<Value>,
) {
    let sub = file.get(resources, category);
    let Some(dict) = sub.as_dict() else {
        return;
    };
    for (name, val) in dict.iter() {
        let obj_num = val.as_reference().map(|r| r.number);
        let resolved = file.resolve(val);
        let subtype = resolved.as_dict().and_then(|d| {
            file.get(d, "Subtype")
                .as_name()
                .map(|n| n.to_text().into_owned())
        });
        out.push(json!({
            "page": page_num,
            "name": name.to_text(),
            "object": obj_num,
            "subtype": subtype,
        }));
    }
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} info [options] <file> [pages...]\n\
         \n\
         Display document metadata, page dimensions, and resource summaries.\n\
         \n\
         Options:\n\
           -p <password>  Password for encrypted PDFs\n\
           -F             List fonts\n\
           -I             List images\n\
           -M             List page media/crop boxes\n\
           -P             List patterns\n\
           -S             List shadings\n\
           -X             List XObjects\n\
           --json         Emit structured JSON report",
        io.program
    )?;
    Ok(())
}
