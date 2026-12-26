//! Whole-document PDF protect and interchange commands: `audit`, `bake`, `recolor`, `trim`,
//! `form` (`xfdf`), and `attach` (`portfolio`).

use std::fs;
use std::path::Path;
use std::sync::Arc;

use rupdf_core::xml::Document as XmlDocument;
use rupdf_core::{CancelToken, Rect};
use rupdf_pdf::content::TargetColors;
use rupdf_pdf::interactive::InteractiveAppearances;
use rupdf_pdf::protect::{
    AfRelationship, AssociatedTarget, BakeOptions, CollectionField, CollectionFieldKind,
    CollectionView, EmbedInvoiceOptions, ExchangeScope, ExportOptions, ImportOptions,
    InvoiceProfile, InvoiceStandard, PageBox, RecolorOptions, TrimOptions, TrimOutside,
    add_associated_file, associated_files, attach_file, audit, bake, embed_invoice, export_fdf,
    export_xfdf, import_fdf, import_xfdf, list_attachments, read_collection, read_invoice, recolor,
    remove_associated_file, remove_attachment, remove_collection, set_collection, trim,
};
use rupdf_pdf::resource::Loader;
use rupdf_pdf::syntax::write::{WriteOptions, save};
use rupdf_pdf::syntax::{File, FileSpec, OpenOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, build_loader_options, write_output_bytes};
use crate::pages::parse_page_ranges;

// =========================================================================
// audit
// =========================================================================

/// Runs the `audit` command -- structural object and byte-budget breakdown.
///
/// # Errors
///
/// Returns [`CliError`] if the PDF cannot be opened or audited.
pub(crate) fn run_audit(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:n:",
        long: &[
            LongFlag::value("top"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} audit [options] <file.pdf>\n\
             \n\
             Report PDF object counts and byte budgets by resource category.\n\
             \n\
             Options:\n\
               -p <password>  Password for encrypted PDFs\n\
               -n <count>     Number of largest objects to list (default 10; alias: --top)\n\
               --json         Emit JSON audit report",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let top_n = parsed
        .parse_u32('n')?
        .map(|v| v as usize)
        .or_else(|| parsed.long_value("top").and_then(|s| s.parse().ok()))
        .unwrap_or(10);

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;
    let report = audit(&file, top_n, &CancelToken::new())?;

    if json_mode {
        let categories: Vec<Value> = report
            .categories
            .iter()
            .map(|c| {
                json!({
                    "category": format!("{:?}", c.category),
                    "objects": c.object_count,
                    "dict_bytes": c.dict_bytes,
                    "stream_stored_bytes": c.stream_stored_bytes,
                    "stream_decoded_bytes": c.stream_decoded_bytes,
                    "total_bytes": c.total_bytes,
                    "share": c.share,
                })
            })
            .collect();
        let largest: Vec<Value> = report
            .largest_objects
            .iter()
            .map(|o| {
                json!({
                    "object": o.id.number,
                    "generation": o.id.generation,
                    "category": format!("{:?}", o.category),
                    "total_bytes": o.total_bytes,
                    "stream_stored_bytes": o.stream_stored_bytes,
                    "stream_decoded_bytes": o.stream_decoded_bytes,
                    "reachable": o.reachable,
                })
            })
            .collect();
        io.write_json(&json!({
            "command": "audit",
            "input": input_path,
            "file_bytes": report.file_bytes,
            "total_objects": report.total_objects,
            "reachable_objects": report.reachable_objects,
            "unused_objects": report.unused_objects,
            "unused_bytes": report.unused_bytes,
            "xref_and_overhead_bytes": report.xref_and_overhead_bytes,
            "categories": categories,
            "largest_objects": largest,
        }))?;
        return Ok(());
    }

    writeln!(io.stdout, "PDF Audit: {input_path}")?;
    writeln!(
        io.stdout,
        "File bytes: {} | Objects: {} (reachable: {}, unused: {} [{} bytes]) | Overhead: {} bytes",
        report.file_bytes,
        report.total_objects,
        report.reachable_objects,
        report.unused_objects,
        report.unused_bytes,
        report.xref_and_overhead_bytes
    )?;
    writeln!(io.stdout, "\nCategory Breakdown:")?;
    for cat in &report.categories {
        writeln!(
            io.stdout,
            "  {:20} {:6} obj  {:10} B ({:5.1}%)  decoded {:10} B",
            format!("{:?}", cat.category),
            cat.object_count,
            cat.total_bytes,
            cat.share * 100.0,
            cat.stream_decoded_bytes
        )?;
    }
    if !report.largest_objects.is_empty() {
        writeln!(io.stdout, "\nLargest Objects:")?;
        for obj in &report.largest_objects {
            writeln!(
                io.stdout,
                "  obj {:6} {:18} {:10} B (reachable={})",
                obj.id.number,
                format!("{:?}", obj.category),
                obj.total_bytes,
                obj.reachable
            )?;
        }
    }
    Ok(())
}

// =========================================================================
// bake
// =========================================================================

/// Runs the `bake` command -- flatten annotations and form widgets into page contents.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable PDF, or save failure.
pub(crate) fn run_bake(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:AFo:",
        long: &[LongFlag::value("font-dir"), LongFlag::value("cmap-dir")],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} bake [options] <input.pdf> [output.pdf] [pages...]\n\
             \n\
             Flatten annotations and interactive form widgets permanently into page contents.\n\
             \n\
             Options:\n\
               -p <password>  Password for encrypted PDFs\n\
               -A             Keep annotations (do not bake non-widget annotations)\n\
               -F             Keep form widgets (do not bake AcroForm fields)\n\
               -o <out.pdf>   Output PDF path (alternative to positional output.pdf)\n\
               --json         Emit JSON report",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let (output_path, page_specs): (String, &[String]) = if let Some(o) = parsed.value('o') {
        (o.to_owned(), &parsed.positionals()[1..])
    } else if let Some(pos) = parsed.positionals().get(1) {
        (pos.clone(), &parsed.positionals()[2..])
    } else {
        ("out.pdf".to_owned(), &[])
    };

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;

    let mut opts = BakeOptions::default();
    opts.annotations = !parsed.has('A');
    opts.forms = !parsed.has('F');
    opts.appearance_builder = Some(Arc::new(InteractiveAppearances::new(build_loader_options(
        &parsed,
    )?)));
    if !page_specs.is_empty() {
        opts.pages = Some(parse_page_ranges(page_specs, file.page_count())?);
    }

    let (baked, report) = bake(&file, &opts, &CancelToken::new())?;
    save(&baked, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "bake",
            "input": input_path,
            "output": output_path,
            "baked_annotations": report.baked_annotations,
            "baked_widgets": report.baked_widgets,
        }))?;
    }
    Ok(())
}

// =========================================================================
// recolor
// =========================================================================

/// Runs the `recolor` command -- convert all page colorspaces to gray, RGB, or CMYK.
///
/// # Errors
///
/// Returns [`CliError`] on invalid target colorspace, unreadable PDF, or write error.
pub(crate) fn run_recolor(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:c:o:",
        long: &[
            LongFlag::switch("strip-output-intents"),
            LongFlag::value("profile"),
            LongFlag::value("output-condition"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} recolor [options] <input.pdf> [output.pdf] [pages...]\n\
             \n\
             Convert PDF colors, images, shadings, and groups to gray, RGB, or CMYK.\n\
             \n\
             Options:\n\
               -p <password>           Password for encrypted PDFs\n\
               -c <gray|rgb|cmyk>      Target device colorspace (default gray)\n\
               -o <out.pdf>            Output PDF path\n\
               --strip-output-intents  Remove catalog /OutputIntents\n\
               --json                  Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let (output_path, page_specs): (String, &[String]) = if let Some(o) = parsed.value('o') {
        (o.to_owned(), &parsed.positionals()[1..])
    } else if let Some(pos) = parsed.positionals().get(1) {
        (pos.clone(), &parsed.positionals()[2..])
    } else {
        ("out.pdf".to_owned(), &[])
    };

    let target_str = parsed.value('c').unwrap_or("gray");
    let target = match target_str.trim().to_ascii_lowercase().as_str() {
        "g" | "gray" | "grey" => TargetColors::Gray,
        "rgb" => TargetColors::Rgb,
        "cmyk" => TargetColors::Cmyk,
        other => {
            return Err(CliError::usage(format!(
                "unsupported recolor target {other:?}; expected gray, rgb, or cmyk"
            )));
        }
    };

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;
    let loader = Loader::new(file.clone(), build_loader_options(&parsed)?);
    let pages_opt = if page_specs.is_empty() {
        None
    } else {
        Some(parse_page_ranges(page_specs, file.page_count())?)
    };

    if let Some(profile_path) = parsed.long_value("profile") {
        let out_file = crate::commands::phase19_20_cmds::run_recolor_profile(
            &file,
            &loader,
            Path::new(profile_path),
            pages_opt,
            parsed.long_value("output-condition"),
            &CancelToken::new(),
        )?;
        save(&out_file, &output_path, &WriteOptions::default())?;
        if json_mode {
            io.write_json(&json!({
                "command": "recolor",
                "input": input_path,
                "output": output_path,
                "profile": profile_path,
                "pages": out_file.page_count(),
            }))?;
        }
        return Ok(());
    }

    let mut opts = RecolorOptions::new(target);
    opts.strip_output_intents = parsed.has_long("strip-output-intents");
    opts.pages = pages_opt;

    let out_file = recolor(&file, &loader, &opts, &CancelToken::new())?;
    save(&out_file, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "recolor",
            "input": input_path,
            "output": output_path,
            "target": target_str,
            "pages": out_file.page_count(),
        }))?;
    }
    Ok(())
}

// =========================================================================
// trim
// =========================================================================

/// Runs the `trim` command -- crop page boxes and physically remove clipped content.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable PDF, or save failure.
pub(crate) fn run_trim(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:b:m:efo:",
        long: &[
            LongFlag::switch("keep-content"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} trim [options] <input.pdf> [output.pdf] [pages...]\n\
             \n\
             Crop page boxes and physically remove content falling outside the trimmed area.\n\
             \n\
             Options:\n\
               -p <password>  Password for encrypted PDFs\n\
               -b <box>       Target box: mediabox (default), cropbox, bleedbox, trimbox, artbox\n\
               -m <margins>   Inset margins: <all> | <v>,<h> | <top>,<right>,<bottom>,<left>\n\
               -e             Exclude content inside the target box while keeping outer page boxes\n\
               -f             Fall back to MediaBox if requested -b box is absent on a page\n\
               -o <out.pdf>   Output PDF path\n\
               --keep-content Update page boxes without filtering content streams\n\
               --json         Emit JSON trim report",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let (output_path, page_specs): (String, &[String]) = if let Some(o) = parsed.value('o') {
        (o.to_owned(), &parsed.positionals()[1..])
    } else if let Some(pos) = parsed.positionals().get(1) {
        (pos.clone(), &parsed.positionals()[2..])
    } else {
        ("out.pdf".to_owned(), &[])
    };

    let explicit_box = parsed.value('b').is_some();
    let box_kind = match parsed.value('b') {
        None => PageBox::Media,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "media" | "mediabox" => PageBox::Media,
            "crop" | "cropbox" => PageBox::Crop,
            "bleed" | "bleedbox" => PageBox::Bleed,
            "trim" | "trimbox" => PageBox::Trim,
            "art" | "artbox" => PageBox::Art,
            other => {
                return Err(CliError::usage(format!(
                    "unknown page box {other:?}; expected mediabox, cropbox, bleedbox, trimbox, or artbox"
                )));
            }
        },
    };

    let margins = parsed.value('m').map(parse_margins).transpose()?;
    let exclude = parsed.has('e');
    let fallback_media = parsed.has('f');
    let keep_content = parsed.has_long("keep-content");

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;
    let loader = Loader::new(file.clone(), build_loader_options(&parsed)?);
    let selected = if page_specs.is_empty() {
        (0..file.page_count()).collect()
    } else {
        parse_page_ranges(page_specs, file.page_count())?
    };

    let outside = if keep_content {
        TrimOutside::KeepContent
    } else {
        TrimOutside::Remove
    };

    let cancel = CancelToken::new();
    let mut current = file;
    let mut total_pages_trimmed = 0_usize;
    let mut total_glyphs = 0_usize;
    let mut total_paths = 0_usize;
    let mut total_images = 0_usize;
    let mut total_annots = 0_usize;

    for &idx in &selected {
        let page = current.page(idx)?;
        let Some(base_pdf_rect) =
            resolve_trim_target_pdf_box(&current, &page, box_kind, explicit_box, fallback_media)
        else {
            if !json_mode {
                writeln!(
                    io.stderr,
                    "warning: page {} lacks requested {:?} box (pass -f to fall back to MediaBox)",
                    idx + 1,
                    box_kind
                )?;
            }
            continue;
        };

        let geometry = page.geometry(&current);
        let mut target_page_rect = geometry.to_page().transform_rect(base_pdf_rect);
        if let Some([top, right, bottom, left]) = margins {
            target_page_rect = Rect::new(
                target_page_rect.x0 + left,
                target_page_rect.y0 + top,
                target_page_rect.x1 - right,
                target_page_rect.y1 - bottom,
            );
        }

        if exclude {
            total_pages_trimmed += 1;
            if !keep_content && !target_page_rect.is_empty() {
                let mut r_opts = rupdf_pdf::protect::RedactOptions::default();
                r_opts.default_overlay = None;
                r_opts.images = rupdf_pdf::protect::RedactImageMode::Remove;
                r_opts.graphics = rupdf_pdf::protect::RedactGraphicsMode::RemoveIfTouched;
                r_opts.scrub_structure = false;
                r_opts.scrub_metadata = false;
                r_opts.verify_removed = false;
                r_opts.password = parsed.value('p').map(str::to_owned);
                let area = rupdf_pdf::protect::RedactionArea::rect(idx, target_page_rect);
                let page_loader = loader.with_file(current.clone());
                let (next, rep) =
                    rupdf_pdf::protect::redact(&current, &page_loader, &[area], &r_opts, &cancel)?;
                current = next;
                total_glyphs += rep.removed_glyphs;
                total_paths += rep.removed_paths;
                total_images += rep.removed_images + rep.blanked_images;
                total_annots += rep.removed_annotations;
            }
        } else {
            let mut opts = TrimOptions::default();
            opts.box_kind = box_kind;
            opts.custom_box = Some(target_page_rect);
            opts.pages = Some(vec![idx]);
            opts.outside = outside;
            opts.trim_annotations = outside;
            let page_loader = loader.with_file(current.clone());
            let (next, rep) = trim(&current, &page_loader, &opts, &cancel)?;
            current = next;
            total_pages_trimmed += rep.pages_trimmed;
            total_glyphs += rep.removed_glyphs;
            total_paths += rep.removed_paths;
            total_images += rep.removed_images;
            total_annots += rep.removed_annotations;
        }
    }

    save(&current, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "trim",
            "input": input_path,
            "output": output_path,
            "pages_trimmed": total_pages_trimmed,
            "removed_glyphs": total_glyphs,
            "removed_paths": total_paths,
            "removed_images": total_images,
            "removed_annotations": total_annots,
        }))?;
    }
    Ok(())
}

/// Parses `<all>` | `<v>,<h>` | `<top>,<right>,<bottom>,<left>` margins.
fn parse_margins(spec: &str) -> CliResult<[f32; 4]> {
    let nums: Vec<f32> = spec
        .split(',')
        .map(|s| s.trim().parse::<f32>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| CliError::usage(format!("invalid margin list {spec:?}")))?;
    if nums.iter().any(|v| !v.is_finite()) {
        return Err(CliError::usage(format!("non-finite margin in {spec:?}")));
    }
    match nums.as_slice() {
        [all] => Ok([*all, *all, *all, *all]),
        [v, h] => Ok([*v, *h, *v, *h]),
        [t, r, b, l] => Ok([*t, *r, *b, *l]),
        _ => Err(CliError::usage(
            "-m expects 1, 2, or 4 comma-separated numbers",
        )),
    }
}

fn resolve_trim_target_pdf_box(
    file: &File,
    page: &rupdf_pdf::syntax::Page,
    box_kind: PageBox,
    explicit_box: bool,
    fallback_media: bool,
) -> Option<Rect> {
    if box_kind == PageBox::Media {
        return Some(page.media_box(file));
    }
    let key = match box_kind {
        PageBox::Media => "MediaBox",
        PageBox::Crop => "CropBox",
        PageBox::Bleed => "BleedBox",
        PageBox::Trim => "TrimBox",
        PageBox::Art => "ArtBox",
    };
    let explicit_rect = page.attribute(key).and_then(|obj| {
        let resolved = file.resolve(obj);
        let arr = resolved.as_array()?;
        if arr.len() < 4 {
            return None;
        }
        let x0 = file.resolve(&arr[0]).as_f64()? as f32;
        let y0 = file.resolve(&arr[1]).as_f64()? as f32;
        let x1 = file.resolve(&arr[2]).as_f64()? as f32;
        let y1 = file.resolve(&arr[3]).as_f64()? as f32;
        let r = Rect::new(x0, y0, x1, y1);
        (!r.is_empty()).then_some(r)
    });
    if let Some(r) = explicit_rect {
        return Some(r);
    }
    if fallback_media || !explicit_box {
        Some(page.media_box(file))
    } else {
        None
    }
}

// =========================================================================
// form / xfdf (FDF & XFDF import/export)
// =========================================================================

/// Runs the `form` / `xfdf` command -- import or export `AcroForm` fields and annotations in FDF
/// or XFDF format.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable input, malformed FDF/XFDF data, or write
/// failures.
pub(crate) fn run_form(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:o:i:e",
        long: &[
            LongFlag::switch("fdf"),
            LongFlag::switch("xfdf"),
            LongFlag::value("import"),
            LongFlag::switch("export"),
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::switch("fields-only"),
            LongFlag::switch("annots-only"),
            LongFlag::switch("annotations-only"),
            LongFlag::value("href"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} form [options] <input.pdf> [output]\n\
             \n\
             Export or import AcroForm field values and annotations in XFDF or FDF format.\n\
             \n\
             Options:\n\
               -p / --password <pw>       Password for encrypted PDFs\n\
               --fdf                      Use binary/text FDF format (export_fdf / import_fdf)\n\
               --xfdf                     Use XML XFDF format (default unless .fdf extension)\n\
               -e / --export              Export fields/annotations from <input.pdf> (default)\n\
               -i / --import <data>       Import FDF or XFDF file into <input.pdf>\n\
               -o / --output <path>       Output FDF/XFDF file (export) or PDF path (import)\n\
               --fields-only              Include only AcroForm field values\n\
               --annots-only              Include only non-widget annotations\n\
               --href <path>              Optional source PDF reference stored in exported data\n\
               --json                     Emit JSON import/export report",
            io.program
        )?;
        return Ok(());
    }

    if parsed.has_long("fdf") && parsed.has_long("xfdf") {
        return Err(CliError::usage("cannot specify both --fdf and --xfdf"));
    }

    let input_path = &parsed.positionals()[0];
    let output_opt = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .or_else(|| parsed.positionals().get(1).map(String::as_str));
    let password = parsed
        .value('p')
        .or_else(|| parsed.long_value("password"))
        .map(str::to_owned);

    let scope = match (
        parsed.has_long("fields-only"),
        parsed.has_long("annots-only") || parsed.has_long("annotations-only"),
    ) {
        (true, true) => {
            return Err(CliError::usage(
                "cannot specify both --fields-only and --annots-only",
            ));
        }
        (true, false) => ExchangeScope::FieldsOnly,
        (false, true) => ExchangeScope::AnnotationsOnly,
        (false, false) => ExchangeScope::All,
    };

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password,
            ..OpenOptions::default()
        },
    )?;

    if let Some(import_path) = parsed.value('i').or_else(|| parsed.long_value("import")) {
        let data = fs::read(import_path)
            .map_err(|err| CliError::runtime(format!("cannot read {import_path:?}: {err}")))?;
        let use_fdf = parsed.has_long("fdf")
            || (!parsed.has_long("xfdf")
                && (import_path.to_ascii_lowercase().ends_with(".fdf")
                    || data.starts_with(b"%FDF-")));
        let mut import_opts = ImportOptions::default();
        import_opts.scope = scope;
        let (updated, report) = if use_fdf {
            import_fdf(&file, &data, &import_opts)?
        } else {
            import_xfdf(&file, &data, &import_opts)?
        };
        let out_pdf = output_opt.unwrap_or("out.pdf");
        save(&updated, out_pdf, &WriteOptions::default())?;

        if json_mode {
            io.write_json(&json!({
                "command": "form",
                "mode": "import",
                "format": if use_fdf { "fdf" } else { "xfdf" },
                "input": input_path,
                "import": import_path,
                "output": out_pdf,
                "fields_updated": report.fields_updated,
                "annotations_imported": report.annotations_imported,
            }))?;
        }
        return Ok(());
    }

    let use_fdf = parsed.has_long("fdf")
        || (!parsed.has_long("xfdf")
            && output_opt.is_some_and(|p| p.to_ascii_lowercase().ends_with(".fdf")));
    let mut export_opts = ExportOptions::default();
    export_opts.scope = scope;
    export_opts.source_href = parsed.long_value("href").map(str::to_owned);
    let payload: Vec<u8> = if use_fdf {
        export_fdf(&file, &export_opts)?
    } else {
        export_xfdf(&file, &export_opts)?.into_bytes()
    };

    if output_opt.is_some() {
        write_output_bytes(io, output_opt, &payload)?;
    } else if !json_mode {
        io.stdout.write_all(&payload)?;
        io.stdout.flush()?;
    }

    if json_mode {
        io.write_json(&json!({
            "command": "form",
            "mode": "export",
            "format": if use_fdf { "fdf" } else { "xfdf" },
            "input": input_path,
            "output": output_opt,
            "bytes": payload.len(),
        }))?;
    }
    Ok(())
}

// =========================================================================
// attach / portfolio (Embedded files, ZUGFeRD/Factur-X invoices, collections)
// =========================================================================

/// Parses a `--portfolio <layout>` argument into `Some(CollectionView)` or `None` (`none`/`off`).
pub(crate) fn parse_portfolio_view(raw: &str) -> CliResult<Option<CollectionView>> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "d" | "details" | "detail" | "list" => Ok(Some(CollectionView::Details)),
        "t" | "tile" | "tiles" | "icons" => Ok(Some(CollectionView::Tile)),
        "h" | "hidden" | "hide" => Ok(Some(CollectionView::Hidden)),
        "c" | "custom" => Ok(Some(CollectionView::Custom)),
        "none" | "off" | "remove" => Ok(None),
        other => Err(CliError::usage(format!(
            "invalid --portfolio layout {other:?}; expected details, tile, hidden, custom, or none"
        ))),
    }
}

/// Applies `--portfolio <layout>` to `file` using `set_collection` or `remove_collection`.
pub(crate) fn apply_portfolio_layout(file: &File, layout: &str) -> CliResult<File> {
    let Some(view) = parse_portfolio_view(layout)? else {
        return Ok(remove_collection(file));
    };
    let mut collection = read_collection(file).unwrap_or_default();
    collection.view = view;
    if collection.schema.is_empty() {
        collection.schema = vec![
            CollectionField::new("FileName", "Name", CollectionFieldKind::FileName),
            CollectionField::new(
                "Description",
                "Description",
                CollectionFieldKind::Description,
            ),
            CollectionField::new("ModDate", "Modified", CollectionFieldKind::ModDate),
            CollectionField::new("Size", "Size", CollectionFieldKind::Size),
        ];
    }
    if collection.initial_document.is_none()
        && let Some((first_name, _)) = list_attachments(file).first()
    {
        collection.initial_document = Some(first_name.clone());
    }
    Ok(set_collection(file, &collection))
}

/// Embeds an XML invoice file into `file` via [`embed_invoice`], inferring standard and profile
/// from the XML when not explicitly specified.
pub(crate) fn apply_embed_invoice(
    file: &File,
    xml_path: &str,
    standard_override: Option<&str>,
    profile_override: Option<&str>,
) -> CliResult<File> {
    let xml = fs::read(xml_path)
        .map_err(|err| CliError::runtime(format!("cannot read invoice XML {xml_path:?}: {err}")))?;
    let doc = XmlDocument::parse(&xml)
        .map_err(|err| CliError::usage(format!("invalid invoice XML {xml_path:?}: {err}")))?;
    let root = doc
        .root()
        .ok_or_else(|| CliError::usage(format!("invoice XML {xml_path:?} has no root element")))?;
    let guideline = root
        .find("GuidelineSpecifiedDocumentContextParameter")
        .and_then(|n| n.find("ID"))
        .map(|n| n.text().trim().to_owned())
        .or_else(|| {
            root.find("CustomizationID")
                .map(|n| n.text().trim().to_owned())
        })
        .unwrap_or_default();

    let standard = match standard_override {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "zugferd1" | "zugferd-1" | "zf1" => InvoiceStandard::Zugferd1,
            "zugferd2" | "zugferd-2" | "zugferd" | "zf2" => InvoiceStandard::Zugferd2,
            "facturx" | "factur-x" | "fx" => InvoiceStandard::FacturX,
            "xrechnung" | "xr" => InvoiceStandard::XRechnung,
            "orderx" | "order-x" => InvoiceStandard::OrderX,
            other => {
                return Err(CliError::usage(format!(
                    "unknown --invoice-standard {other:?}; expected factur-x, zugferd2, zugferd1, xrechnung, or order-x"
                )));
            }
        },
        None => {
            let lower_name = Path::new(xml_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let upper_guide = guideline.to_ascii_uppercase();
            if lower_name.contains("order-x")
                || root.local_name() == "SCRDMCCBDACIOMessageStructure"
            {
                InvoiceStandard::OrderX
            } else if lower_name.contains("xrechnung") || upper_guide.contains("XRECHNUNG") {
                InvoiceStandard::XRechnung
            } else if root.local_name() == "CrossIndustryDocument"
                || upper_guide.contains("FERD:CROSSINDUSTRYDOCUMENT:INVOICE:1P0")
            {
                InvoiceStandard::Zugferd1
            } else if lower_name.contains("zugferd") {
                InvoiceStandard::Zugferd2
            } else {
                InvoiceStandard::FacturX
            }
        }
    };

    let profile = match profile_override {
        Some(raw) => InvoiceProfile::from_guideline(raw),
        None if !guideline.is_empty() => InvoiceProfile::from_guideline(&guideline),
        None => InvoiceProfile::En16931,
    };

    let opts = EmbedInvoiceOptions::new(standard, profile, xml);
    Ok(embed_invoice(file, &opts)?)
}

/// Formats a [`CollectionView`] as a lowercase CLI layout name.
pub(crate) const fn collection_view_name(view: CollectionView) -> &'static str {
    match view {
        CollectionView::Details => "details",
        CollectionView::Tile => "tile",
        CollectionView::Hidden => "hidden",
        CollectionView::Custom => "custom",
    }
}

/// Runs the `attach` / `portfolio` command -- list, add, remove, or extract PDF attachments,
/// embed `ZUGFeRD` / `Factur-X` invoices, and configure PDF portfolio collections.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable input, or save failure.
pub(crate) fn run_attach(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:o:a:d:x:l",
        long: &[
            LongFlag::switch("list"),
            LongFlag::value("add"),
            LongFlag::value("remove"),
            LongFlag::value("extract"),
            LongFlag::value("name"),
            LongFlag::value("mime"),
            LongFlag::value("desc"),
            LongFlag::value("af"),
            LongFlag::value("embed-invoice"),
            LongFlag::value("invoice-standard"),
            LongFlag::value("invoice-profile"),
            LongFlag::value("portfolio"),
            LongFlag::value("collection"),
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} attach [options] <input.pdf> [output.pdf]\n\
             \n\
             Manage PDF embedded files, Factur-X / ZUGFeRD invoices, and PDF portfolio layouts.\n\
             \n\
             Options:\n\
               -p / --password <pw>          Password for encrypted PDFs\n\
               -l / --list                   List embedded attachments, portfolio, and invoice\n\
               -a / --add <file>             Attach a file to /Names /EmbeddedFiles (repeatable)\n\
               --name <filename>             Override stored attachment filename for --add\n\
               --mime <type>                 MIME type for --add (e.g. text/csv, application/xml)\n\
               --desc <text>                 Attachment description (/Desc) for --add\n\
               --af <rel>                    Also register in catalog /AF (Source, Data, Alternative, Supplement)\n\
               -d / --remove <name>          Remove an attachment by filename (repeatable)\n\
               -x / --extract <dir>          Extract all embedded attachments into <dir>\n\
               --embed-invoice <xml>         Embed Factur-X / ZUGFeRD / XRechnung / Order-X XML invoice\n\
               --invoice-standard <std>      factur-x, zugferd2, zugferd1, xrechnung, or order-x\n\
               --invoice-profile <prof>      minimum, basic-wl, basic, en16931, extended, xrechnung\n\
               --portfolio <layout>          Configure PDF portfolio (/Collection): details, tile, hidden, custom, none\n\
               -o / --output <out.pdf>       Output PDF path when modifying the document\n\
               --json                        Emit JSON report",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let output_opt = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .or_else(|| parsed.positionals().get(1).map(String::as_str));
    let password = parsed
        .value('p')
        .or_else(|| parsed.long_value("password"))
        .map(str::to_owned);

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let mut file = File::open(
        raw,
        &OpenOptions {
            password,
            ..OpenOptions::default()
        },
    )?;

    let add_files: Vec<&str> = parsed
        .values('a')
        .iter()
        .chain(parsed.long_values("add").iter())
        .map(String::as_str)
        .collect();
    let remove_names: Vec<&str> = parsed
        .values('d')
        .iter()
        .chain(parsed.long_values("remove").iter())
        .map(String::as_str)
        .collect();
    let invoice_xml = parsed.long_value("embed-invoice");
    let portfolio_layout = parsed
        .long_value("portfolio")
        .or_else(|| parsed.long_value("collection"));
    let extract_dir = parsed.value('x').or_else(|| parsed.long_value("extract"));

    let mut modified = false;

    for rem_name in &remove_names {
        let (next, _) = remove_attachment(&file, rem_name);
        let (next, _) = remove_associated_file(&next, AssociatedTarget::Catalog, rem_name)?;
        file = next;
        modified = true;
    }

    let custom_name = parsed.long_value("name");
    if custom_name.is_some() && add_files.len() > 1 {
        return Err(CliError::usage(
            "--name can only be used with a single --add <file>",
        ));
    }
    let af_rel = parsed
        .long_value("af")
        .map(|r| match r.trim().to_ascii_lowercase().as_str() {
            "source" => AfRelationship::Source,
            "data" => AfRelationship::Data,
            "alternative" | "alt" => AfRelationship::Alternative,
            "supplement" => AfRelationship::Supplement,
            "encryptedpayload" => AfRelationship::EncryptedPayload,
            "formdata" => AfRelationship::FormData,
            "schema" => AfRelationship::Schema,
            "unspecified" => AfRelationship::Unspecified,
            _ => AfRelationship::Custom(r.trim().to_owned()),
        });

    for path_str in &add_files {
        let data = fs::read(path_str)
            .map_err(|err| CliError::runtime(format!("cannot read {path_str:?}: {err}")))?;
        let filename = custom_name.map(str::to_owned).unwrap_or_else(|| {
            Path::new(path_str)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "attachment.bin".to_owned())
        });
        let mut spec = FileSpec::default();
        spec.name = filename;
        spec.mime_type = parsed.long_value("mime").map(str::to_owned);
        spec.description = parsed.long_value("desc").map(str::to_owned);
        file = if let Some(ref rel) = af_rel {
            add_associated_file(&file, AssociatedTarget::Catalog, &spec, rel, &data)?
        } else {
            attach_file(&file, &spec, &data, None)
        };
        modified = true;
    }

    if let Some(xml_path) = invoice_xml {
        file = apply_embed_invoice(
            &file,
            xml_path,
            parsed.long_value("invoice-standard"),
            parsed.long_value("invoice-profile"),
        )?;
        modified = true;
    }

    if let Some(layout) = portfolio_layout {
        file = apply_portfolio_layout(&file, layout)?;
        modified = true;
    }

    let saved_output = if modified {
        let dest = output_opt.unwrap_or("out.pdf");
        save(&file, dest, &WriteOptions::default())?;
        Some(dest.to_owned())
    } else {
        None
    };

    let attachments = list_attachments(&file);
    let mut extracted_count = 0_usize;
    if let Some(dir) = extract_dir {
        fs::create_dir_all(dir)?;
        for (key_name, spec) in &attachments {
            if let Some(decoded) = spec.data(&file) {
                let raw_name = if spec.name.is_empty() {
                    key_name.as_str()
                } else {
                    spec.name.as_str()
                };
                let safe_name = Path::new(raw_name)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "attachment.bin".to_owned());
                fs::write(Path::new(dir).join(safe_name), &decoded.data)?;
                extracted_count += 1;
            }
        }
    }

    let af_count = associated_files(&file, AssociatedTarget::Catalog)
        .map(|v| v.len())
        .unwrap_or(0);
    let collection = read_collection(&file);
    let invoice = read_invoice(&file).ok().flatten();

    if json_mode {
        let items_json: Vec<Value> = attachments
            .iter()
            .map(|(key, spec)| {
                let size = spec.data(&file).map_or(0, |d| d.data.len());
                json!({
                    "key": key,
                    "name": spec.name,
                    "mime_type": spec.mime_type,
                    "description": spec.description,
                    "bytes": size,
                })
            })
            .collect();
        let portfolio_json = collection.as_ref().map(|col| {
            json!({
                "view": collection_view_name(col.view),
                "initial_document": col.initial_document,
                "schema_fields": col.schema.len(),
            })
        });
        let invoice_json = invoice.as_ref().map(|inv| {
            json!({
                "standard": format!("{:?}", inv.standard),
                "profile": inv.profile.conformance_level(),
                "filename": inv.filename,
                "invoice_number": inv.invoice_number,
                "grand_total": inv.grand_total,
                "currency": inv.currency,
            })
        });
        io.write_json(&json!({
            "command": "attach",
            "input": input_path,
            "output": saved_output,
            "modified": modified,
            "extracted": extracted_count,
            "associated_files": af_count,
            "attachments": items_json,
            "portfolio": portfolio_json,
            "invoice": invoice_json,
        }))?;
        return Ok(());
    }

    if !modified || parsed.has('l') || parsed.has_long("list") {
        writeln!(io.stdout, "Attachments ({}):", attachments.len())?;
        for (key, spec) in &attachments {
            let size = spec.data(&file).map_or(0, |d| d.data.len());
            let name = if spec.name.is_empty() {
                key.as_str()
            } else {
                spec.name.as_str()
            };
            writeln!(
                io.stdout,
                "  {name} ({size} bytes{})",
                spec.mime_type
                    .as_deref()
                    .map_or_else(String::new, |m| format!(", {m}"))
            )?;
        }
        if let Some(col) = &collection {
            writeln!(
                io.stdout,
                "Portfolio: view={}{}",
                collection_view_name(col.view),
                col.initial_document
                    .as_deref()
                    .map_or_else(String::new, |d| format!(", initial={d}"))
            )?;
        }
        if let Some(inv) = &invoice {
            writeln!(
                io.stdout,
                "Invoice: {:?} ({}) - {}",
                inv.standard,
                inv.profile.conformance_level(),
                inv.filename
            )?;
        }
    }
    Ok(())
}
