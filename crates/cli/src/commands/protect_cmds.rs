//! Whole-document PDF protect commands: `audit`, `bake`, `recolor`, and `trim`.

use std::fs;
use std::sync::Arc;

use rupdf_core::{CancelToken, Rect};
use rupdf_pdf::content::TargetColors;
use rupdf_pdf::interactive::InteractiveAppearances;
use rupdf_pdf::protect::{
    BakeOptions, PageBox, RecolorOptions, TrimOptions, TrimOutside, audit, bake, recolor, trim,
};
use rupdf_pdf::resource::Loader;
use rupdf_pdf::syntax::write::{WriteOptions, save};
use rupdf_pdf::syntax::{File, OpenOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, build_loader_options};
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

    let mut opts = RecolorOptions::new(target);
    opts.strip_output_intents = parsed.has_long("strip-output-intents");
    if !page_specs.is_empty() {
        opts.pages = Some(parse_page_ranges(page_specs, file.page_count())?);
    }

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
