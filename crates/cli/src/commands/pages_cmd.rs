//! `rupdf pages` -- report per-page PDF boxes, rotation, and `UserUnit`.

use std::fs;
use std::sync::Arc;

use rupdf_core::Rect;
use rupdf_pdf::syntax::{File, OpenOptions, Page};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::CliResult;
use crate::output_fmt::RunIo;
use crate::pages::parse_page_ranges;

const PAGES_SHORT: &str = "p:";
const PAGES_LONG: &[LongFlag] = &[LongFlag::value("font-dir"), LongFlag::value("cmap-dir")];

/// Runs the `pages` command.
///
/// # Errors
///
/// Returns [`CliError`] if the PDF cannot be opened or page ranges are invalid.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: PAGES_SHORT,
        long: PAGES_LONG,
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

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;

    let selected = parse_page_ranges(page_specs, file.page_count())?;
    let mut rows: Vec<Value> = Vec::with_capacity(selected.len());

    for &idx in &selected {
        let page = file.page(idx)?;
        let geom = page.geometry(&file);
        let media = page.media_box(&file);
        let crop = read_opt_box(&file, &page, "CropBox");
        let art = read_opt_box(&file, &page, "ArtBox");
        let bleed = read_opt_box(&file, &page, "BleedBox");
        let trim = read_opt_box(&file, &page, "TrimBox");
        let rotate = geom.rotation();
        let user_unit = geom.user_unit();
        let obj_ref = page
            .id()
            .map(|id| format!("{} {} R", id.number, id.generation));

        if !json_mode {
            writeln!(io.stdout, "<page pagenum=\"{}\">", idx + 1)?;
            if let Some(ref r) = obj_ref {
                writeln!(io.stdout, "  <Object ref=\"{r}\" />")?;
            }
            write_xml_box(io, "MediaBox", media)?;
            if let Some(b) = crop {
                write_xml_box(io, "CropBox", b)?;
            }
            if let Some(b) = art {
                write_xml_box(io, "ArtBox", b)?;
            }
            if let Some(b) = bleed {
                write_xml_box(io, "BleedBox", b)?;
            }
            if let Some(b) = trim {
                write_xml_box(io, "TrimBox", b)?;
            }
            writeln!(io.stdout, "  <Rotate v=\"{rotate}\" />")?;
            writeln!(io.stdout, "  <UserUnit v=\"{user_unit}\" />")?;
            writeln!(io.stdout, "</page>")?;
        }

        rows.push(json!({
            "page": idx + 1,
            "object": page.id().map(|id| id.number),
            "media_box": box_json(media),
            "crop_box": crop.map(box_json),
            "art_box": art.map(box_json),
            "bleed_box": bleed.map(box_json),
            "trim_box": trim.map(box_json),
            "rotate": rotate,
            "user_unit": user_unit,
        }));
    }

    if json_mode {
        io.write_json(&json!({
            "command": "pages",
            "input": input_path,
            "page_count": file.page_count(),
            "pages": rows,
        }))?;
    }

    Ok(())
}

fn read_opt_box(file: &File, page: &Page, key: &str) -> Option<Rect> {
    let obj = page.attribute(key)?;
    let resolved = file.resolve(obj);
    let arr = resolved.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let x0 = file.resolve(&arr[0]).as_f64()? as f32;
    let y0 = file.resolve(&arr[1]).as_f64()? as f32;
    let x1 = file.resolve(&arr[2]).as_f64()? as f32;
    let y1 = file.resolve(&arr[3]).as_f64()? as f32;
    Some(Rect::new(x0, y0, x1, y1))
}

fn write_xml_box(io: &mut RunIo<'_>, name: &str, r: Rect) -> CliResult<()> {
    writeln!(
        io.stdout,
        "  <{name} l=\"{}\" b=\"{}\" r=\"{}\" t=\"{}\" />",
        r.x0, r.y0, r.x1, r.y1
    )?;
    Ok(())
}

fn box_json(r: Rect) -> Value {
    json!([r.x0, r.y0, r.x1, r.y1])
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} pages [options] <file.pdf> [pages...]\n\
         \n\
         Report MediaBox, CropBox, ArtBox, BleedBox, TrimBox, Rotate, and UserUnit per page.\n\
         \n\
         Options:\n\
           -p <password>  Password for encrypted PDFs\n\
           --json         Emit JSON page box table",
        io.program
    )?;
    Ok(())
}
