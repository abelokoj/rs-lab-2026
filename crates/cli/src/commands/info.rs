//! `rupdf info` -- report document metadata, page boxes, fonts, images, shadings, patterns, and
//! `XObject`s.

use std::collections::BTreeSet;

use rupdf::{Document, MetadataKey, OpenOptions};
use rupdf_core::CancelToken;
use rupdf_pdf::content::page_usage;
use rupdf_pdf::protect::{InvoiceInfo, read_collection, read_invoice};
use rupdf_pdf::syntax::write::{WriteOptions, save};
use rupdf_pdf::syntax::{Dict, File, Object};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::commands::phase19_20_cmds::{compute_ink_report, write_ink_report};
use crate::commands::protect_cmds::{
    apply_embed_invoice, apply_portfolio_layout, collection_view_name,
};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, apply_parsed_resource_dirs};
use crate::pages::parse_page_ranges;

const INFO_SHORT: &str = "p:o:FIMPXSZ";
const INFO_LONG: &[LongFlag] = &[
    LongFlag::value("password"),
    LongFlag::value("output"),
    LongFlag::switch("zugferd"),
    LongFlag::switch("invoice"),
    LongFlag::value("embed-invoice"),
    LongFlag::value("invoice-standard"),
    LongFlag::value("invoice-profile"),
    LongFlag::value("portfolio"),
    LongFlag::value("collection"),
    LongFlag::switch("ink"),
    LongFlag::value("ink-dpi"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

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
    if let Some(pw) = parsed.value('p').or_else(|| parsed.long_value("password")) {
        open_opts = open_opts.with_password(pw);
    }
    open_opts = apply_parsed_resource_dirs(open_opts, &parsed)?;
    let mut doc = Document::open_with(input_path, &open_opts)?;

    let embed_invoice_arg = parsed.long_value("embed-invoice");
    let portfolio_arg = parsed
        .long_value("portfolio")
        .or_else(|| parsed.long_value("collection"));
    let output_opt = parsed.value('o').or_else(|| parsed.long_value("output"));

    if embed_invoice_arg.is_some() || portfolio_arg.is_some() {
        let Some(pdf) = doc.as_pdf() else {
            return Err(CliError::usage(
                "--embed-invoice and --portfolio require a PDF document",
            ));
        };
        let mut updated = pdf.file().clone();
        if let Some(xml_path) = embed_invoice_arg {
            updated = apply_embed_invoice(
                &updated,
                xml_path,
                parsed.long_value("invoice-standard"),
                parsed.long_value("invoice-profile"),
            )?;
        }
        if let Some(layout) = portfolio_arg {
            updated = apply_portfolio_layout(&updated, layout)?;
        }
        let dest = output_opt.unwrap_or("out.pdf");
        save(&updated, dest, &WriteOptions::default())?;
        doc = Document::from_pdf_file(updated, &open_opts);
    }

    let explicit_invoice = parsed.has('Z')
        || parsed.has_long("zugferd")
        || parsed.has_long("invoice")
        || embed_invoice_arg.is_some();
    let any_section = parsed.has('F')
        || parsed.has('I')
        || parsed.has('M')
        || parsed.has('P')
        || parsed.has('S')
        || parsed.has('X')
        || explicit_invoice;
    let show_fonts = !any_section || parsed.has('F');
    let show_images = !any_section || parsed.has('I');
    let show_media = !any_section || parsed.has('M');
    let show_patterns = !any_section || parsed.has('P');
    let show_shadings = !any_section || parsed.has('S');
    let show_xobjects = !any_section || parsed.has('X');
    let show_invoice = !any_section || explicit_invoice;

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

    if parsed.has_long("ink") {
        let Some(pdf) = doc.as_pdf() else {
            return Err(CliError::usage("--ink requires a PDF document"));
        };
        let ink_dpi = match parsed.long_value("ink-dpi") {
            Some(raw) => raw.parse::<f32>().map_err(|_| {
                CliError::usage(format!(
                    "invalid --ink-dpi {raw:?}; expected positive float"
                ))
            })?,
            None => 72.0,
        };
        let coverages = compute_ink_report(
            pdf.file(),
            pdf.loader(),
            &selected,
            ink_dpi,
            &CancelToken::new(),
        )?;
        if !any_section {
            write_ink_report(io, &coverages, json_mode)?;
            return Ok(());
        }
        if !json_mode {
            write_ink_report(io, &coverages, false)?;
        }
    }

    let mut media_boxes: Vec<Value> = Vec::new();
    let mut fonts_list: Vec<Value> = Vec::new();
    let mut images_list: Vec<Value> = Vec::new();
    let mut patterns_list: Vec<Value> = Vec::new();
    let mut shadings_list: Vec<Value> = Vec::new();
    let mut xobjects_list: Vec<Value> = Vec::new();
    let mut seen_fonts: BTreeSet<String> = BTreeSet::new();
    let mut seen_font_objs: BTreeSet<u32> = BTreeSet::new();
    let mut seen_images: BTreeSet<String> = BTreeSet::new();
    let mut seen_image_objs: BTreeSet<u32> = BTreeSet::new();
    let mut seen_patterns: BTreeSet<String> = BTreeSet::new();
    let mut seen_shadings: BTreeSet<String> = BTreeSet::new();
    let mut seen_xobjects: BTreeSet<String> = BTreeSet::new();
    let mut invoice_info: Option<InvoiceInfo> = None;
    let mut portfolio_json: Option<Value> = None;

    if let Some(pdf) = doc.as_pdf() {
        let file = pdf.file();
        if let Some(col) = read_collection(file) {
            portfolio_json = Some(json!({
                "view": collection_view_name(col.view),
                "initial_document": col.initial_document,
                "schema_fields": col.schema.len(),
            }));
        }
        if show_invoice {
            match read_invoice(file) {
                Ok(inv) => invoice_info = inv,
                Err(err) if explicit_invoice => return Err(err.into()),
                Err(_) => {}
            }
        }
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
                        let obj_num = f.object.as_reference().map(|r| r.number);
                        if let Some(n) = obj_num {
                            seen_font_objs.insert(n);
                        }
                        let key = format!("{}|{}", f.font.name(), f.is_embedded);
                        if seen_fonts.insert(key) {
                            fonts_list.push(json!({
                                "page": idx + 1,
                                "name": f.font.name(),
                                "embedded": f.is_embedded,
                                "glyphs_used": f.codes.len(),
                                "object": obj_num,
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
                        if let Some(n) = obj_num {
                            seen_image_objs.insert(n);
                        }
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
            if show_fonts || show_images || show_patterns || show_shadings || show_xobjects {
                let res = page
                    .attribute("Resources")
                    .map(|o| file.resolve(o))
                    .and_then(|o| o.as_dict().cloned())
                    .unwrap_or_default();
                let mut visited_containers = BTreeSet::new();
                let mut collector = RecursiveResourceCollector {
                    file,
                    page_num: idx + 1,
                    show_fonts,
                    show_images,
                    show_patterns,
                    show_shadings,
                    show_xobjects,
                    seen_fonts: &mut seen_fonts,
                    seen_font_objs: &mut seen_font_objs,
                    seen_images: &mut seen_images,
                    seen_image_objs: &mut seen_image_objs,
                    seen_patterns: &mut seen_patterns,
                    seen_shadings: &mut seen_shadings,
                    seen_xobjects: &mut seen_xobjects,
                    fonts_list: &mut fonts_list,
                    images_list: &mut images_list,
                    patterns_list: &mut patterns_list,
                    shadings_list: &mut shadings_list,
                    xobjects_list: &mut xobjects_list,
                };
                collector.walk_resources(&res, &mut visited_containers);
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

    let invoice_json = invoice_info.as_ref().map(|inv| {
        json!({
            "standard": format!("{:?}", inv.standard),
            "profile": inv.profile.conformance_level(),
            "filename": inv.filename,
            "xml_bytes": inv.xml.len(),
            "invoice_number": inv.invoice_number,
            "issue_date": inv.issue_date,
            "seller_name": inv.seller_name,
            "buyer_name": inv.buyer_name,
            "currency": inv.currency,
            "grand_total": inv.grand_total,
            "due_payable": inv.due_payable,
            "checksum_matches": inv.checksum_matches,
        })
    });

    if json_mode {
        io.write_json(&json!({
            "command": "info",
            "input": input_path,
            "format": format!("{:?}", doc.format()),
            "pages": page_count,
            "needs_password": doc.needs_password(),
            "metadata": Value::Object(meta_map),
            "invoice": invoice_json,
            "portfolio": portfolio_json,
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
    if show_invoice {
        if let Some(inv) = &invoice_info {
            writeln!(io.stdout, "Invoice (ZUGFeRD / Factur-X):")?;
            writeln!(io.stdout, "  standard: {:?}", inv.standard)?;
            writeln!(io.stdout, "  profile: {}", inv.profile.conformance_level())?;
            writeln!(
                io.stdout,
                "  filename: {} ({} bytes)",
                inv.filename,
                inv.xml.len()
            )?;
            if let Some(num) = &inv.invoice_number {
                writeln!(io.stdout, "  invoice_number: {num}")?;
            }
            if let Some(date) = &inv.issue_date {
                writeln!(io.stdout, "  issue_date: {date}")?;
            }
            if let Some(seller) = &inv.seller_name {
                writeln!(io.stdout, "  seller: {seller}")?;
            }
            if let Some(buyer) = &inv.buyer_name {
                writeln!(io.stdout, "  buyer: {buyer}")?;
            }
            if let Some(total) = &inv.grand_total {
                let ccy = inv.currency.as_deref().unwrap_or("");
                writeln!(io.stdout, "  grand_total: {} {}", total, ccy)?;
            }
            if let Some(due) = &inv.due_payable {
                let ccy = inv.currency.as_deref().unwrap_or("");
                writeln!(io.stdout, "  due_payable: {} {}", due, ccy)?;
            }
            if let Some(chk) = inv.checksum_matches {
                writeln!(io.stdout, "  checksum_matches: {chk}")?;
            }
        } else if explicit_invoice {
            writeln!(io.stdout, "Invoice: none")?;
        }
    }

    if let Some(ref port) = portfolio_json {
        writeln!(
            io.stdout,
            "Portfolio: view={}",
            port["view"].as_str().unwrap_or("details")
        )?;
    }

    Ok(())
}

struct RecursiveResourceCollector<'a> {
    file: &'a File,
    page_num: usize,
    show_fonts: bool,
    show_images: bool,
    show_patterns: bool,
    show_shadings: bool,
    show_xobjects: bool,
    seen_fonts: &'a mut BTreeSet<String>,
    seen_font_objs: &'a mut BTreeSet<u32>,
    seen_images: &'a mut BTreeSet<String>,
    seen_image_objs: &'a mut BTreeSet<u32>,
    seen_patterns: &'a mut BTreeSet<String>,
    seen_shadings: &'a mut BTreeSet<String>,
    seen_xobjects: &'a mut BTreeSet<String>,
    fonts_list: &'a mut Vec<Value>,
    images_list: &'a mut Vec<Value>,
    patterns_list: &'a mut Vec<Value>,
    shadings_list: &'a mut Vec<Value>,
    xobjects_list: &'a mut Vec<Value>,
}

impl RecursiveResourceCollector<'_> {
    fn walk_resources(&mut self, resources: &Dict, visited: &mut BTreeSet<u32>) {
        if self.show_fonts
            && let Some(font_dict) = self.file.get(resources, "Font").as_dict()
        {
            for (res_name, val) in font_dict.iter() {
                let obj_num = val.as_reference().map(|r| r.number);
                if let Some(n) = obj_num
                    && self.seen_font_objs.contains(&n)
                {
                    continue;
                }
                let resolved = self.file.resolve(val);
                let Some(fdict) = resolved.as_dict() else {
                    continue;
                };
                let base_font = self.file.get(fdict, "BaseFont");
                let fallback_name = self.file.get(fdict, "Name");
                let font_name = base_font
                    .as_name()
                    .or_else(|| fallback_name.as_name())
                    .map_or_else(
                        || res_name.to_text().into_owned(),
                        |n| n.to_text().into_owned(),
                    );
                let embedded = is_font_dict_embedded(self.file, fdict);
                if let Some(n) = obj_num {
                    self.seen_font_objs.insert(n);
                }
                let key = format!("{font_name}|{embedded}");
                if self.seen_fonts.insert(key) {
                    self.fonts_list.push(json!({
                        "page": self.page_num,
                        "name": font_name,
                        "embedded": embedded,
                        "glyphs_used": 0,
                        "object": obj_num,
                    }));
                }
            }
        }

        if self.show_shadings
            && let Some(sh_dict) = self.file.get(resources, "Shading").as_dict()
        {
            for (name, val) in sh_dict.iter() {
                let obj_num = val.as_reference().map(|r| r.number);
                let key = format!("{}|{}|{:?}", self.page_num, name.to_text(), obj_num);
                if !self.seen_shadings.insert(key) {
                    continue;
                }
                let resolved = self.file.resolve(val);
                let subtype = resolved.as_dict().and_then(|d| {
                    self.file
                        .get(d, "Subtype")
                        .as_name()
                        .map(|n| n.to_text().into_owned())
                });
                self.shadings_list.push(json!({
                    "page": self.page_num,
                    "name": name.to_text(),
                    "object": obj_num,
                    "subtype": subtype,
                }));
            }
        }

        if let Some(pat_dict) = self.file.get(resources, "Pattern").as_dict() {
            for (name, val) in pat_dict.iter() {
                let obj_num = val.as_reference().map(|r| r.number);
                let resolved = self.file.resolve(val);
                if self.show_patterns {
                    let key = format!("{}|{}|{:?}", self.page_num, name.to_text(), obj_num);
                    if self.seen_patterns.insert(key) {
                        let subtype = resolved.as_dict().and_then(|d| {
                            self.file
                                .get(d, "Subtype")
                                .as_name()
                                .map(|n| n.to_text().into_owned())
                        });
                        self.patterns_list.push(json!({
                            "page": self.page_num,
                            "name": name.to_text(),
                            "object": obj_num,
                            "subtype": subtype,
                        }));
                    }
                }
                // Tiling patterns (PatternType 1) carry their own /Resources dictionary.
                if let Some(pdict) = resolved.as_dict()
                    && let Some(nested_res) = self.file.get(pdict, "Resources").as_dict()
                {
                    let can_enter = obj_num.is_none_or(|n| visited.insert(n));
                    if can_enter {
                        self.walk_resources(nested_res, visited);
                    }
                }
            }
        }

        if let Some(xobj_dict) = self.file.get(resources, "XObject").as_dict() {
            for (name, val) in xobj_dict.iter() {
                let obj_num = val.as_reference().map(|r| r.number);
                let resolved = self.file.resolve(val);
                let subtype = resolved.as_dict().and_then(|d| {
                    self.file
                        .get(d, "Subtype")
                        .as_name()
                        .map(|n| n.to_text().into_owned())
                });
                if self.show_xobjects {
                    let key = format!("{}|{}|{:?}", self.page_num, name.to_text(), obj_num);
                    if self.seen_xobjects.insert(key) {
                        self.xobjects_list.push(json!({
                            "page": self.page_num,
                            "name": name.to_text(),
                            "object": obj_num,
                            "subtype": subtype,
                        }));
                    }
                }
                if self.show_images
                    && subtype.as_deref() == Some("Image")
                    && let Some(idict) = resolved.as_dict()
                {
                    let already = obj_num.is_some_and(|n| self.seen_image_objs.contains(&n));
                    if !already {
                        let w = self.file.get(idict, "Width").as_int().unwrap_or(0);
                        let h = self.file.get(idict, "Height").as_int().unwrap_or(0);
                        let is_mask = self.file.get(idict, "ImageMask").as_bool() == Some(true);
                        let bpc = self
                            .file
                            .get(idict, "BitsPerComponent")
                            .as_int()
                            .unwrap_or(if is_mask { 1 } else { 8 });
                        if let Some(n) = obj_num {
                            self.seen_image_objs.insert(n);
                        }
                        let key = format!("{obj_num:?}|{w}x{h}");
                        if self.seen_images.insert(key) {
                            self.images_list.push(json!({
                                "page": self.page_num,
                                "width": w,
                                "height": h,
                                "bpc": bpc,
                                "object": obj_num,
                            }));
                        }
                    }
                }
                if subtype.as_deref() == Some("Form")
                    && let Some(fdict) = resolved.as_dict()
                    && let Some(nested_res) = self.file.get(fdict, "Resources").as_dict()
                {
                    let can_enter = obj_num.is_none_or(|n| visited.insert(n));
                    if can_enter {
                        self.walk_resources(nested_res, visited);
                    }
                }
            }
        }
    }
}

fn is_font_dict_embedded(file: &File, font_dict: &Dict) -> bool {
    if file
        .get(font_dict, "Subtype")
        .as_name()
        .is_some_and(|n| n.as_bytes() == b"Type3")
    {
        return true;
    }
    let check_descriptor = |desc: &Dict| -> bool {
        !file.get(desc, "FontFile").is_null()
            || !file.get(desc, "FontFile2").is_null()
            || !file.get(desc, "FontFile3").is_null()
    };
    if let Some(desc) = file.get(font_dict, "FontDescriptor").as_dict()
        && check_descriptor(desc)
    {
        return true;
    }
    if let Some(descendants) = file.get(font_dict, "DescendantFonts").as_array() {
        for item in descendants {
            if let Some(cid_dict) = file.resolve(item).as_dict()
                && let Some(desc) = file.get(cid_dict, "FontDescriptor").as_dict()
                && check_descriptor(desc)
            {
                return true;
            }
        }
    }
    false
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} info [options] <file> [pages...]\n\
         \n\
         Display document metadata, page dimensions, ZUGFeRD/Factur-X invoices, and resource summaries.\n\
         \n\
         Options:\n\
           -p <password>  Password for encrypted PDFs\n\
           -F             List fonts (including nested Form XObjects)\n\
           -I             List images (including nested Form XObjects)\n\
           -M             List page media/crop boxes\n\
           -P             List patterns\n\
           -S             List shadings\n\
           -X             List XObjects\n\
           -Z             Inspect embedded ZUGFeRD / Factur-X / XRechnung / Order-X invoice\n\
           --embed-invoice <xml>  Embed a Factur-X / ZUGFeRD XML invoice and save to -o <out.pdf>\n\
           --portfolio <layout>   Set PDF portfolio view (details, tile, hidden, custom, none)\n\
           -o <out.pdf>   Output PDF path when --embed-invoice or --portfolio is used\n\
           --json         Emit structured JSON report",
        io.program
    )?;

    Ok(())
}
