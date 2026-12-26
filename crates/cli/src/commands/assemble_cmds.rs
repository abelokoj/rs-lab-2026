//! Page assembly, imposition, splitting, and removable stamp CLI subcommands:
//! `rupdf assemble`, `rupdf split`, and `rupdf stamp`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf_pdf::protect::{
    Anchor, BatesOptions, BindingEdge, BookletMarks, BookletOptions, BookletPagesPerSide,
    CellBorder, CutOptions, HeaderFooterBand, HeaderFooterOptions, HorizontalOrder,
    ImagePageOptions, ImagePageSize, NdownOptions, NupOptions, NupReadingOrder, OverlayMode,
    OverlayOptions, PaperSize, ResizeOptions, ScaleMode, SheetOrientation, StampContent,
    StampFilter, StampId, StampKind, StampLayer, StampOptions, StampPlacement, VerticalOrder,
    apply_header_footer, apply_stamp, booklet, collect_pages, copy_page, cut_free_lines,
    flatten_rotation, image_as_page, list_stamps, ndown, nup, overlay, remove_stamps, resize_pages,
    split_by_bookmarks, split_by_max_bytes, split_every_n, underlay,
};
use rupdf_pdf::syntax::write::{WriteOptions, save};
use rupdf_pdf::syntax::{File, OpenOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, parse_byte_size, parse_hex_rgb};
use crate::pages::parse_page_range;

// =========================================================================
// `rupdf assemble <action> [options] ...`
// =========================================================================

/// Runs the `assemble` command (`nup`, `booklet`, `overlay`, `underlay`, `resize`,
/// `flatten-rotation`, `cut`, `ndown`, `image-page`, `collect`, `copy-page`).
///
/// # Errors
///
/// Returns [`CliError`] on invalid subcommand, malformed flags, unreadable inputs, or save errors.
pub(crate) fn run_assemble(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let (action_opt, forwarded) = extract_subaction(args);
    let Some(action) = action_opt else {
        write_assemble_help(io)?;
        return Ok(());
    };
    let lower = action.to_ascii_lowercase();
    if matches!(lower.as_str(), "help" | "-h" | "--help") {
        write_assemble_help(io)?;
        return Ok(());
    }
    match lower.as_str() {
        "nup" => run_nup(&forwarded, io),
        "booklet" => run_booklet(&forwarded, io),
        "overlay" => run_overlay(&forwarded, io, StampLayer::Foreground),
        "underlay" => run_overlay(&forwarded, io, StampLayer::Background),
        "resize" => run_resize(&forwarded, io),
        "flatten-rotation" | "flatten_rotation" => run_flatten_rotation(&forwarded, io),
        "cut" => run_cut(&forwarded, io),
        "ndown" => run_ndown(&forwarded, io),
        "image-page" | "image_page" => run_image_page(&forwarded, io),
        "collect" => run_collect(&forwarded, io),
        "copy-page" | "copy_page" => run_copy_page(&forwarded, io),
        other => Err(CliError::usage(format!(
            "unknown assemble action {other:?}; expected nup, booklet, overlay, underlay, resize, \
             flatten-rotation, cut, ndown, image-page, collect, or copy-page"
        ))),
    }
}

fn write_assemble_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} assemble <action> [options] ...\n\
         \n\
         Page imposition, geometry, and assembly operations.\n\
         \n\
         Actions:\n\
           nup               Impose cols x rows source pages onto each output sheet\n\
           booklet           Impose saddle-stitch or multi-signature booklets (2/4/8-up)\n\
           overlay           Overlay pages from a second PDF on top of a base PDF\n\
           underlay          Underlay pages from a second PDF behind a base PDF\n\
           resize            Scale and align pages onto a target paper size\n\
           flatten-rotation  Bake page /Rotate into content, boxes, and annotations\n\
           cut               Cut pages along normalized horizontal/vertical split lines\n\
           ndown             Split each page into cols x rows equal sub-sheets\n\
           image-page        Insert or append a raster image (PNG/JPEG/TIFF/WebP) as a PDF page\n\
           collect           Build a new PDF from a reordered or duplicated page range\n\
           copy-page         Duplicate a single page and insert it at a target position\n\
         \n\
         Run `{} assemble <action> -h` for action-specific flags.",
        io.program, io.program
    )?;
    Ok(())
}

/// Extracts the first non-flag action token while preserving any leading global flags (`--json`,
/// `--font-dir`, `--cmap-dir`) so they are forwarded to the action parser.
fn extract_subaction(args: &[String]) -> (Option<String>, Vec<String>) {
    let mut forwarded = Vec::with_capacity(args.len());
    let mut action: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if action.is_none() {
            if tok == "--font-dir" || tok == "--cmap-dir" {
                forwarded.push(tok.clone());
                if let Some(val) = args.get(i + 1) {
                    forwarded.push(val.clone());
                    i += 2;
                    continue;
                }
            } else if tok.starts_with("--font-dir=")
                || tok.starts_with("--cmap-dir=")
                || tok == "--json"
            {
                forwarded.push(tok.clone());
                i += 1;
                continue;
            } else if tok == "-h" || tok == "--help" {
                return (None, forwarded);
            } else if !tok.starts_with('-') {
                action = Some(tok.clone());
                i += 1;
                continue;
            }
        }
        forwarded.push(tok.clone());
        i += 1;
    }
    (action, forwarded)
}

fn run_nup(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:x:y:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("cols"),
            LongFlag::value("rows"),
            LongFlag::value("grid"),
            LongFlag::value("paper"),
            LongFlag::value("orientation"),
            LongFlag::value("margin"),
            LongFlag::value("gutter"),
            LongFlag::value("order"),
            LongFlag::value("border"),
            LongFlag::value("pages"),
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
            "Usage: {} assemble nup [options] <input.pdf> [output.pdf]\n\
             \n\
             Impose cols x rows source pages onto each output sheet.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               -x / --cols <N>          Columns per sheet (default 2)\n\
               -y / --rows <N>          Rows per sheet (default 1)\n\
               --grid <CxR>             Shorthand for cols x rows (e.g. 2x2)\n\
               --paper <size>           a3, a4 (default), a5, letter, legal, tabloid, or WxH\n\
               --orientation <mode>     auto (default), portrait, or landscape\n\
               --margin <pt>            Outer sheet margin in points (default 18)\n\
               --gutter <pt>            Gap between cells in points (default 12)\n\
               --order <mode>           lrtb (default), rltb, tblr, or tbrl\n\
               --border <pt>            Optional border stroke width in points\n\
               --pages <range>          Page range subset to impose\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let (input_path, output_path) = input_and_output(&parsed, "out.pdf")?;
    let (mut cols, mut rows) = (2_u32, 1_u32);
    if let Some(grid) = parsed.long_value("grid") {
        let (c, r) = parse_grid_pair(grid)?;
        cols = c;
        rows = r;
    }
    if let Some(c) = parse_opt_u32(
        parsed.value('x').or_else(|| parsed.long_value("cols")),
        "cols",
    )? {
        cols = c;
    }
    if let Some(r) = parse_opt_u32(
        parsed.value('y').or_else(|| parsed.long_value("rows")),
        "rows",
    )? {
        rows = r;
    }

    let file = open_pdf(&input_path, password_of(&parsed))?;
    let mut opts = NupOptions::new(cols, rows);
    if let Some(p) = parsed.long_value("paper") {
        opts.paper = parse_paper(p)?;
    }
    if let Some(o) = parsed.long_value("orientation") {
        opts.orientation = parse_orientation(o)?;
    }
    if let Some(m) = parse_opt_f32(parsed.long_value("margin"), "margin")? {
        opts.margin = m;
    }
    if let Some(g) = parse_opt_f32(parsed.long_value("gutter"), "gutter")? {
        opts.gutter = g;
    }
    if let Some(ord) = parsed.long_value("order") {
        opts.order = parse_nup_order(ord)?;
    }
    if let Some(bw) = parse_opt_f32(parsed.long_value("border"), "border")?
        && bw > 0.0
    {
        opts.border = CellBorder::solid(bw, [0.35, 0.35, 0.35]);
    }
    if let Some(ps) = parsed.long_value("pages") {
        opts.pages = Some(parse_page_range(ps, file.page_count())?);
    }

    let imposed = nup(&file, &opts)?;
    save(&imposed, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "nup",
            "input": input_path,
            "output": output_path,
            "cols": cols,
            "rows": rows,
            "input_pages": file.page_count(),
            "output_pages": imposed.page_count(),
        }))?;
    }
    Ok(())
}

fn run_booklet(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("up"),
            LongFlag::value("signature"),
            LongFlag::value("binding"),
            LongFlag::value("paper"),
            LongFlag::value("orientation"),
            LongFlag::value("margin"),
            LongFlag::value("gutter"),
            LongFlag::switch("marks"),
            LongFlag::value("pages"),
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
            "Usage: {} assemble booklet [options] <input.pdf> [output.pdf]\n\
             \n\
             Impose pages into a saddle-stitch or multi-signature booklet.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               --up <2|4|8>             Pages per side (default 2)\n\
               --signature <N>          Pages per signature (default all pages in one signature)\n\
               --binding <edge>         left (default), right, or top\n\
               --paper <size>           a3, a4 (default), a5, letter, legal, tabloid, or WxH\n\
               --orientation <mode>     auto (default), portrait, or landscape\n\
               --margin <pt>            Outer margin in points (default 12)\n\
               --gutter <pt>            Panel gutter in points (default 0)\n\
               --marks                  Draw dashed fold centerlines and trim crop marks\n\
               --pages <range>          Page range subset to impose\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let (input_path, output_path) = input_and_output(&parsed, "out.pdf")?;
    let file = open_pdf(&input_path, password_of(&parsed))?;

    let mut opts = BookletOptions::default();
    if let Some(up_raw) = parsed.long_value("up") {
        opts.pages_per_side = match up_raw.trim() {
            "2" => BookletPagesPerSide::Two,
            "4" => BookletPagesPerSide::Four,
            "8" => BookletPagesPerSide::Eight,
            other => {
                return Err(CliError::usage(format!(
                    "invalid --up {other:?}; expected 2, 4, or 8"
                )));
            }
        };
    }
    if let Some(sig) = parse_opt_u32(parsed.long_value("signature"), "signature")? {
        opts.signature_size = Some(sig);
    }
    if let Some(b) = parsed.long_value("binding") {
        opts.binding = match b.trim().to_ascii_lowercase().as_str() {
            "left" | "l" => BindingEdge::Left,
            "right" | "r" => BindingEdge::Right,
            "top" | "t" => BindingEdge::Top,
            other => {
                return Err(CliError::usage(format!(
                    "invalid --binding {other:?}; expected left, right, or top"
                )));
            }
        };
    }
    if let Some(p) = parsed.long_value("paper") {
        opts.paper = parse_paper(p)?;
    }
    if let Some(o) = parsed.long_value("orientation") {
        opts.orientation = parse_orientation(o)?;
    }
    if let Some(m) = parse_opt_f32(parsed.long_value("margin"), "margin")? {
        opts.margin = m;
    }
    if let Some(g) = parse_opt_f32(parsed.long_value("gutter"), "gutter")? {
        opts.gutter = g;
    }
    if parsed.has_long("marks") {
        opts.marks = BookletMarks::FoldAndCrop;
    }
    if let Some(ps) = parsed.long_value("pages") {
        opts.pages = Some(parse_page_range(ps, file.page_count())?);
    }

    let imposed = booklet(&file, &opts)?;
    save(&imposed, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "booklet",
            "input": input_path,
            "output": output_path,
            "input_pages": file.page_count(),
            "output_pages": imposed.page_count(),
        }))?;
    }
    Ok(())
}

fn run_overlay(args: &[String], io: &mut RunIo<'_>, layer: StampLayer) -> CliResult<()> {
    let action_name = match layer {
        StampLayer::Foreground => "overlay",
        StampLayer::Background => "underlay",
        _ => "overlay",
    };
    let spec = FlagSpec {
        short: "o:p:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("mode"),
            LongFlag::value("scale"),
            LongFlag::value("scale-factor"),
            LongFlag::value("anchor"),
            LongFlag::value("offset-x"),
            LongFlag::value("offset-y"),
            LongFlag::value("opacity"),
            LongFlag::value("pages"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;
    if parsed.help || parsed.positionals().len() < 2 {
        writeln!(
            io.stdout,
            "Usage: {} assemble {action_name} [options] <base.pdf> <stamp.pdf> [output.pdf]\n\
             \n\
             Compose pages of <stamp.pdf> onto <base.pdf>.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               --mode <mode>            cycle (default), first, last, match-or-last, match-only\n\
               --scale <mode>           fit (default), fill, none, stretch\n\
               --scale-factor <f>       Additional scale multiplier (default 1.0)\n\
               --anchor <pos>           center (default), top-left, top-right, bottom-left, ...\n\
               --offset-x <pt>          Horizontal offset in points\n\
               --offset-y <pt>          Vertical offset in points\n\
               --opacity <0..1>         Opacity (default 1.0)\n\
               --pages <range>          Base page range to modify\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let base_path = parsed.positionals()[0].clone();
    let stamp_path = parsed.positionals()[1].clone();
    let output_path = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .or_else(|| parsed.positionals().get(2).map(String::as_str))
        .unwrap_or("out.pdf")
        .to_owned();
    let pw = password_of(&parsed);

    let base_file = open_pdf(&base_path, pw.clone())?;
    let stamp_file = open_pdf(&stamp_path, pw)?;

    let mut opts = OverlayOptions::default();
    if let Some(m) = parsed.long_value("mode") {
        opts.mode = match m.trim().to_ascii_lowercase().as_str() {
            "first" | "repeat-first" => OverlayMode::RepeatFirst,
            "last" | "repeat-last" => OverlayMode::RepeatLast,
            "cycle" | "repeat" => OverlayMode::Cycle,
            "match-or-last" | "hold-last" => OverlayMode::MatchOrLast,
            "match-only" | "once" => OverlayMode::MatchOnly,
            other => {
                return Err(CliError::usage(format!(
                    "invalid --mode {other:?}; expected cycle, first, last, match-or-last, or match-only"
                )));
            }
        };
    }
    if let Some(s) = parsed.long_value("scale") {
        opts.scale = parse_scale_mode(s)?;
    }
    if let Some(sf) = parse_opt_f32(parsed.long_value("scale-factor"), "scale-factor")? {
        opts.scale_factor = sf;
    }
    if let Some(a) = parsed.long_value("anchor") {
        opts.anchor = parse_anchor(a)?;
    }
    if let Some(ox) = parse_opt_f32(parsed.long_value("offset-x"), "offset-x")? {
        opts.offset_x = ox;
    }
    if let Some(oy) = parse_opt_f32(parsed.long_value("offset-y"), "offset-y")? {
        opts.offset_y = oy;
    }
    if let Some(op) = parse_opt_f32(parsed.long_value("opacity"), "opacity")? {
        opts.opacity = op;
    }
    if let Some(ps) = parsed.long_value("pages") {
        opts.pages = Some(parse_page_range(ps, base_file.page_count())?);
    }

    let result = match layer {
        StampLayer::Background => underlay(&base_file, &stamp_file, &opts)?,
        _ => overlay(&base_file, &stamp_file, &opts)?,
    };
    save(&result, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": action_name,
            "base": base_path,
            "stamp": stamp_path,
            "output": output_path,
            "pages": result.page_count(),
        }))?;
    }
    Ok(())
}

fn run_resize(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("paper"),
            LongFlag::value("orientation"),
            LongFlag::value("scale"),
            LongFlag::value("anchor"),
            LongFlag::value("margin"),
            LongFlag::value("pages"),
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
            "Usage: {} assemble resize [options] <input.pdf> [output.pdf]\n\
             \n\
             Scale and align pages onto a target paper size.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               --paper <size>           a3, a4 (default), a5, letter, legal, tabloid, or WxH\n\
               --orientation <mode>     portrait (default), landscape, or auto\n\
               --scale <mode>           fit (default), fill, none, or stretch\n\
               --anchor <pos>           center (default), top-left, bottom-right, ...\n\
               --margin <pt>            Margin inset in points (default 0)\n\
               --pages <range>          Page range subset to resize\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let (input_path, output_path) = input_and_output(&parsed, "out.pdf")?;
    let file = open_pdf(&input_path, password_of(&parsed))?;
    let paper = match parsed.long_value("paper") {
        Some(p) => parse_paper(p)?,
        None => PaperSize::A4,
    };
    let mut opts = ResizeOptions::new(paper);
    if let Some(o) = parsed.long_value("orientation") {
        opts.orientation = parse_orientation(o)?;
    }
    if let Some(s) = parsed.long_value("scale") {
        opts.scale = parse_scale_mode(s)?;
    }
    if let Some(a) = parsed.long_value("anchor") {
        opts.anchor = parse_anchor(a)?;
    }
    if let Some(m) = parse_opt_f32(parsed.long_value("margin"), "margin")? {
        opts.margin = m;
    }
    if let Some(ps) = parsed.long_value("pages") {
        opts.pages = Some(parse_page_range(ps, file.page_count())?);
    }

    let resized = resize_pages(&file, &opts)?;
    save(&resized, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "resize",
            "input": input_path,
            "output": output_path,
            "pages": resized.page_count(),
        }))?;
    }
    Ok(())
}

fn run_flatten_rotation(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("pages"),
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
            "Usage: {} assemble flatten-rotation [options] <input.pdf> [output.pdf]\n\
             \n\
             Bake /Rotate (90/180/270) into page content, boxes, and annotations.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               --pages <range>          Page range subset to flatten\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let (input_path, output_path) = input_and_output(&parsed, "out.pdf")?;
    let file = open_pdf(&input_path, password_of(&parsed))?;
    let selected = match parsed.long_value("pages") {
        Some(ps) => Some(parse_page_range(ps, file.page_count())?),
        None => None,
    };

    let flattened = flatten_rotation(&file, selected.as_deref())?;
    save(&flattened, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "flatten-rotation",
            "input": input_path,
            "output": output_path,
            "pages": flattened.page_count(),
        }))?;
    }
    Ok(())
}

fn run_cut(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:r",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("x-cuts"),
            LongFlag::value("y-cuts"),
            LongFlag::value("overlap"),
            LongFlag::switch("rtl"),
            LongFlag::switch("bottom-up"),
            LongFlag::value("pages"),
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
            "Usage: {} assemble cut [options] <input.pdf> [output.pdf]\n\
             \n\
             Cut pages along normalized vertical (--x-cuts) and horizontal (--y-cuts) lines.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>   Output PDF path (default out.pdf)\n\
               -p / --password <pw>      Password for encrypted PDFs\n\
               --x-cuts <0.5,...>        Comma-separated vertical cut ratios in (0, 1)\n\
               --y-cuts <0.5,...>        Comma-separated horizontal cut ratios in (0, 1)\n\
               --overlap <pt>            Overlap margin along interior cut edges (default 0)\n\
               -r / --rtl                Emit columns right to left\n\
               --bottom-up               Emit rows bottom to top\n\
               --pages <range>           Page range subset to cut\n\
               --json                    Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let (input_path, output_path) = input_and_output(&parsed, "out.pdf")?;
    let file = open_pdf(&input_path, password_of(&parsed))?;
    let x_cuts = parse_float_list(parsed.long_value("x-cuts"), "x-cuts")?;
    let y_cuts = parse_float_list(parsed.long_value("y-cuts"), "y-cuts")?;

    let mut opts = CutOptions::new(x_cuts, y_cuts);
    if let Some(ov) = parse_opt_f32(parsed.long_value("overlap"), "overlap")? {
        opts.overlap = ov;
    }
    if parsed.has('r') || parsed.has_long("rtl") {
        opts.horizontal = HorizontalOrder::RightToLeft;
    }
    if parsed.has_long("bottom-up") {
        opts.vertical = VerticalOrder::BottomToTop;
    }
    if let Some(ps) = parsed.long_value("pages") {
        opts.pages = Some(parse_page_range(ps, file.page_count())?);
    }

    let out = cut_free_lines(&file, &opts)?;
    save(&out, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "cut",
            "input": input_path,
            "output": output_path,
            "input_pages": file.page_count(),
            "output_pages": out.page_count(),
        }))?;
    }
    Ok(())
}

fn run_ndown(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:x:y:r",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("cols"),
            LongFlag::value("rows"),
            LongFlag::value("count"),
            LongFlag::value("overlap"),
            LongFlag::switch("rtl"),
            LongFlag::switch("bottom-up"),
            LongFlag::value("pages"),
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
            "Usage: {} assemble ndown [options] <input.pdf> [output.pdf]\n\
             \n\
             Split each page into cols x rows equal sub-sheets.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               -x / --cols <N>          Horizontal sub-sheets\n\
               -y / --rows <N>          Vertical sub-sheets\n\
               --count <N>              Total equal sub-sheets per page (e.g. 2, 4, 6)\n\
               --overlap <pt>           Overlap margin along interior edges (default 0)\n\
               -r / --rtl               Emit columns right to left\n\
               --bottom-up              Emit rows bottom to top\n\
               --pages <range>          Page range subset to split\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let (input_path, output_path) = input_and_output(&parsed, "out.pdf")?;
    let file = open_pdf(&input_path, password_of(&parsed))?;

    let mut opts = if let Some(n) = parse_opt_u32(parsed.long_value("count"), "count")? {
        NdownOptions::split_count(n)
    } else {
        let cols = parse_opt_u32(
            parsed.value('x').or_else(|| parsed.long_value("cols")),
            "cols",
        )?
        .unwrap_or(2);
        let rows = parse_opt_u32(
            parsed.value('y').or_else(|| parsed.long_value("rows")),
            "rows",
        )?
        .unwrap_or(1);
        NdownOptions::new(cols, rows)
    };
    if let Some(ov) = parse_opt_f32(parsed.long_value("overlap"), "overlap")? {
        opts.overlap = ov;
    }
    if parsed.has('r') || parsed.has_long("rtl") {
        opts.horizontal = HorizontalOrder::RightToLeft;
    }
    if parsed.has_long("bottom-up") {
        opts.vertical = VerticalOrder::BottomToTop;
    }
    if let Some(ps) = parsed.long_value("pages") {
        opts.pages = Some(parse_page_range(ps, file.page_count())?);
    }

    let out = ndown(&file, &opts)?;
    save(&out, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "ndown",
            "input": input_path,
            "output": output_path,
            "cols": opts.cols,
            "rows": opts.rows,
            "input_pages": file.page_count(),
            "output_pages": out.page_count(),
        }))?;
    }
    Ok(())
}

fn run_image_page(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("base"),
            LongFlag::value("paper"),
            LongFlag::value("orientation"),
            LongFlag::value("scale"),
            LongFlag::value("anchor"),
            LongFlag::value("margin"),
            LongFlag::value("dpi"),
            LongFlag::value("at"),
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
            "Usage: {} assemble image-page [options] <image> [-o <out.pdf>]\n\
             \n\
             Insert or append a raster image (PNG, JPEG, TIFF, WebP, BMP) as a PDF page.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               --base <base.pdf>        Existing PDF to insert the image page into\n\
               -p / --password <pw>     Password for encrypted base PDF\n\
               --paper <size>           Fit image onto a paper size instead of matching image size\n\
               --orientation <mode>     auto (default), portrait, or landscape\n\
               --scale <mode>           fit (default), fill, none, or stretch\n\
               --anchor <pos>           center (default), top-left, ...\n\
               --margin <pt>            Margin in points when --paper is set (default 0)\n\
               --dpi <dpi>              Override image DPI when matching native image size\n\
               --at <1-based>           Insertion page number (1..=N+1; default append)\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let pos = parsed.positionals();
    let (base_path, image_path, fallback_out) = if let Some(b) = parsed.long_value("base") {
        (Some(b.to_owned()), pos[0].clone(), pos.get(1).cloned())
    } else if pos.len() >= 2 && pos[0].to_ascii_lowercase().ends_with(".pdf") {
        (Some(pos[0].clone()), pos[1].clone(), pos.get(2).cloned())
    } else {
        (None, pos[0].clone(), pos.get(1).cloned())
    };
    let output_path = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .map(str::to_owned)
        .or(fallback_out)
        .unwrap_or_else(|| "out.pdf".to_owned());

    let base_file = match &base_path {
        Some(p) => open_pdf(p, password_of(&parsed))?,
        None => File::empty(),
    };
    let img_bytes = fs::read(&image_path)
        .map_err(|err| CliError::runtime(format!("cannot read image {image_path:?}: {err}")))?;

    let mut opts = ImagePageOptions::default();
    if let Some(p_raw) = parsed.long_value("paper") {
        let paper = parse_paper(p_raw)?;
        let orientation = match parsed.long_value("orientation") {
            Some(o) => parse_orientation(o)?,
            None => SheetOrientation::Auto,
        };
        let scale = match parsed.long_value("scale") {
            Some(s) => parse_scale_mode(s)?,
            None => ScaleMode::Fit,
        };
        let anchor = match parsed.long_value("anchor") {
            Some(a) => parse_anchor(a)?,
            None => Anchor::Center,
        };
        let margin = parse_opt_f32(parsed.long_value("margin"), "margin")?.unwrap_or(0.0);
        opts.sizing = ImagePageSize::paper(paper, orientation, scale, anchor, margin);
    }
    if let Some(dpi) = parse_opt_f32(parsed.long_value("dpi"), "dpi")? {
        opts.dpi = Some(dpi);
    }
    if let Some(at_raw) = parsed.long_value("at") {
        let one_based: usize = at_raw
            .trim()
            .parse()
            .ok()
            .filter(|&v| v >= 1)
            .ok_or_else(|| CliError::usage(format!("invalid --at {at_raw:?}; expected >= 1")))?;
        opts.insert_at = Some(one_based - 1);
    }

    let out = image_as_page(&base_file, &img_bytes, &opts)?;
    save(&out, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "image-page",
            "image": image_path,
            "base": base_path,
            "output": output_path,
            "pages": out.page_count(),
        }))?;
    }
    Ok(())
}

fn run_collect(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("pages"),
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
            "Usage: {} assemble collect [options] <input.pdf> <page-order> [-o <out.pdf>]\n\
             \n\
             Build a new PDF containing pages in the specified order (subsets, reversals, repeats).\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               --pages <range>          Page order specification (alternative to positional)\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let input_path = parsed.positionals()[0].clone();
    let range_spec = parsed
        .long_value("pages")
        .or_else(|| parsed.positionals().get(1).map(String::as_str))
        .ok_or_else(|| CliError::usage("collect requires a page-order specification"))?;
    let output_path = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .or_else(|| {
            if parsed.long_value("pages").is_some() {
                parsed.positionals().get(1).map(String::as_str)
            } else {
                parsed.positionals().get(2).map(String::as_str)
            }
        })
        .unwrap_or("out.pdf")
        .to_owned();

    let file = open_pdf(&input_path, password_of(&parsed))?;
    let order = parse_page_range(range_spec, file.page_count())?;
    let collected = collect_pages(&file, &order)?;
    save(&collected, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "collect",
            "input": input_path,
            "output": output_path,
            "input_pages": file.page_count(),
            "output_pages": collected.page_count(),
        }))?;
    }
    Ok(())
}

fn run_copy_page(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "o:p:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("page"),
            LongFlag::value("at"),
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
            "Usage: {} assemble copy-page [options] <input.pdf> --page <N> [--at <pos>] [-o <out.pdf>]\n\
             \n\
             Duplicate a single 1-based page and insert it at a 1-based target position.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               --page <1-based>         Source page number to duplicate (default 1)\n\
               --at <1-based>           Insertion page position (default append at end)\n\
               --json                   Emit JSON summary",
            io.program
        )?;
        return Ok(());
    }

    let (input_path, output_path) = input_and_output(&parsed, "out.pdf")?;
    let file = open_pdf(&input_path, password_of(&parsed))?;
    let src_one: usize = parsed.long_value("page").map_or(Ok(1_usize), |raw| {
        raw.trim()
            .parse::<usize>()
            .ok()
            .filter(|&v| v >= 1)
            .ok_or_else(|| {
                CliError::usage(format!("invalid --page {raw:?}; expected 1-based integer"))
            })
    })?;
    let insert_at = match parsed.long_value("at") {
        Some(raw) => {
            let one: usize = raw.trim().parse().ok().filter(|&v| v >= 1).ok_or_else(|| {
                CliError::usage(format!("invalid --at {raw:?}; expected 1-based integer"))
            })?;
            one - 1
        }
        None => file.page_count(),
    };

    let copied = copy_page(&file, src_one - 1, insert_at)?;
    save(&copied, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "assemble",
            "action": "copy-page",
            "input": input_path,
            "output": output_path,
            "source_page": src_one,
            "insert_at": insert_at + 1,
            "output_pages": copied.page_count(),
        }))?;
    }
    Ok(())
}

// =========================================================================
// `rupdf split`
// =========================================================================

/// Runs the `split` command (`--every N`, `--bookmarks [depth]`, `--max-bytes N`, `--output-dir`,
/// `--prefix`, `--json`).
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable input, or filesystem write errors.
pub(crate) fn run_split(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let normalized = normalize_optional_bookmarks_arg(args);
    let spec = FlagSpec {
        short: "p:",
        long: &[
            LongFlag::value("password"),
            LongFlag::value("every"),
            LongFlag::value("bookmarks"),
            LongFlag::value("max-bytes"),
            LongFlag::value("output-dir"),
            LongFlag::value("prefix"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(&normalized, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} split [options] <input.pdf>\n\
             \n\
             Split a PDF by fixed page count, document bookmarks, or maximum file size.\n\
             \n\
             Options:\n\
               -p / --password <pw>   Password for encrypted PDFs\n\
               --every <N>            Split every N pages (default 1 when no mode is given)\n\
               --bookmarks [depth]    Split at outline bookmarks up to depth (default 1)\n\
               --max-bytes <size>     Split so each output fits within size (e.g. 512K, 2M)\n\
               --output-dir <dir>     Directory for output PDF parts (default '.')\n\
               --prefix <name>        Output filename prefix (default input file stem)\n\
               --json                 Emit JSON report listing written parts",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let every_opt = parsed.long_value("every");
    let bookmarks_opt = parsed.long_value("bookmarks");
    let max_bytes_opt = parsed.long_value("max-bytes");

    let modes_chosen = usize::from(every_opt.is_some())
        + usize::from(bookmarks_opt.is_some())
        + usize::from(max_bytes_opt.is_some());
    if modes_chosen > 1 {
        return Err(CliError::usage(
            "choose only one of --every, --bookmarks, or --max-bytes",
        ));
    }

    let file = open_pdf(input_path, password_of(&parsed))?;
    let out_dir = PathBuf::from(parsed.long_value("output-dir").unwrap_or("."));
    fs::create_dir_all(&out_dir)?;

    let prefix = parsed
        .long_value("prefix")
        .map(str::to_owned)
        .unwrap_or_else(|| {
            Path::new(input_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("part")
                .to_owned()
        });

    let write_opts = WriteOptions::default();
    let mut part_reports: Vec<Value> = Vec::new();
    let mode_label: &str;

    if let Some(depth_raw) = bookmarks_opt {
        mode_label = "bookmarks";
        let depth: usize = depth_raw
            .trim()
            .parse()
            .ok()
            .filter(|&d| d >= 1)
            .ok_or_else(|| {
                CliError::usage(format!(
                    "invalid --bookmarks depth {depth_raw:?}; expected positive integer"
                ))
            })?;
        let sections = split_by_bookmarks(&file, depth)?;
        for (idx, (title, part)) in sections.into_iter().enumerate() {
            let slug = sanitize_filename_slug(&title);
            let filename = format!("{prefix}_{:03}_{slug}.pdf", idx + 1);
            let dest = out_dir.join(filename);
            save(&part, &dest, &write_opts)?;
            let bytes = fs::metadata(&dest).map_or(0, |m| m.len());
            part_reports.push(json!({
                "path": dest.to_string_lossy(),
                "title": title,
                "pages": part.page_count(),
                "bytes": bytes,
            }));
        }
    } else if let Some(limit_raw) = max_bytes_opt {
        mode_label = "max-bytes";
        let max_bytes = parse_byte_size(limit_raw)?;
        let chunks = split_by_max_bytes(&file, max_bytes)?;
        for (idx, part) in chunks.into_iter().enumerate() {
            let filename = format!("{prefix}_{:03}.pdf", idx + 1);
            let dest = out_dir.join(filename);
            save(&part, &dest, &write_opts)?;
            let bytes = fs::metadata(&dest).map_or(0, |m| m.len());
            part_reports.push(json!({
                "path": dest.to_string_lossy(),
                "pages": part.page_count(),
                "bytes": bytes,
            }));
        }
    } else {
        mode_label = "every";
        let n: usize = match every_opt {
            Some(raw) => raw.trim().parse().ok().filter(|&v| v >= 1).ok_or_else(|| {
                CliError::usage(format!(
                    "invalid --every {raw:?}; expected positive integer"
                ))
            })?,
            None => 1,
        };
        let chunks = split_every_n(&file, n)?;
        for (idx, part) in chunks.into_iter().enumerate() {
            let filename = format!("{prefix}_{:03}.pdf", idx + 1);
            let dest = out_dir.join(filename);
            save(&part, &dest, &write_opts)?;
            let bytes = fs::metadata(&dest).map_or(0, |m| m.len());
            part_reports.push(json!({
                "path": dest.to_string_lossy(),
                "pages": part.page_count(),
                "bytes": bytes,
            }));
        }
    }

    if json_mode {
        io.write_json(&json!({
            "command": "split",
            "mode": mode_label,
            "input": input_path,
            "input_pages": file.page_count(),
            "parts": part_reports,
        }))?;
    } else {
        for part in &part_reports {
            writeln!(
                io.stdout,
                "{} ({} pages, {} bytes)",
                part["path"].as_str().unwrap_or(""),
                part["pages"].as_u64().unwrap_or(0),
                part["bytes"].as_u64().unwrap_or(0),
            )?;
        }
    }
    Ok(())
}

/// Converts bare `--bookmarks` (without a following integer depth) into `--bookmarks=1`.
fn normalize_optional_bookmarks_arg(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--bookmarks" {
            if let Some(next) = args.get(i + 1)
                && next.trim().parse::<usize>().is_ok()
            {
                out.push(args[i].clone());
                out.push(next.clone());
                i += 2;
                continue;
            }
            out.push("--bookmarks=1".to_owned());
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn sanitize_filename_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "section".to_owned()
    } else {
        trimmed.to_owned()
    }
}

// =========================================================================
// `rupdf stamp`
// =========================================================================

/// Runs the `stamp` command (`--text`, `--image`, `--pdf`, `--bates`, `--header`, `--footer`,
/// `--underlay`, `--opacity`, `--rotation`, `--pages`, `--list`, `--remove [id|all]`, `--json`).
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, missing content specification, or I/O errors.
pub(crate) fn run_stamp(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let normalized = normalize_optional_remove_arg(args);
    let spec = FlagSpec {
        short: "o:p:",
        long: &[
            LongFlag::value("output"),
            LongFlag::value("password"),
            LongFlag::value("text"),
            LongFlag::value("image"),
            LongFlag::value("pdf"),
            LongFlag::value("pdf-page"),
            LongFlag::value("bates"),
            LongFlag::value("bates-suffix"),
            LongFlag::value("bates-digits"),
            LongFlag::value("bates-start"),
            LongFlag::value("header"),
            LongFlag::value("header-left"),
            LongFlag::value("header-center"),
            LongFlag::value("header-right"),
            LongFlag::value("footer"),
            LongFlag::value("footer-left"),
            LongFlag::value("footer-center"),
            LongFlag::value("footer-right"),
            LongFlag::switch("underlay"),
            LongFlag::value("opacity"),
            LongFlag::value("rotation"),
            LongFlag::value("font-size"),
            LongFlag::value("color"),
            LongFlag::value("scale"),
            LongFlag::value("anchor"),
            LongFlag::value("offset-x"),
            LongFlag::value("offset-y"),
            LongFlag::value("margin-x"),
            LongFlag::value("margin-y"),
            LongFlag::value("start-number"),
            LongFlag::value("date"),
            LongFlag::value("id"),
            LongFlag::value("pages"),
            LongFlag::switch("list"),
            LongFlag::value("remove"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(&normalized, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} stamp [options] <input.pdf> [output.pdf]\n\
             \n\
             Apply, list, or cleanly remove stamps, watermarks, headers, footers, and Bates numbers.\n\
             \n\
             Options:\n\
               -o / --output <out.pdf>  Output PDF path (default out.pdf)\n\
               -p / --password <pw>     Password for encrypted PDFs\n\
               --text <string>          Apply a removable text stamp/watermark\n\
               --image <path>           Apply a removable image stamp (PNG/JPEG/TIFF/WebP)\n\
               --pdf <path>             Apply a page from another PDF as a removable stamp\n\
               --pdf-page <1-based>     Source page of --pdf (default 1)\n\
               --bates <prefix>         Apply sequential Bates numbers with this prefix\n\
               --bates-suffix <str>     Optional suffix for Bates numbers\n\
               --bates-digits <N>       Zero-padded digit count for Bates numbers (default 6)\n\
               --bates-start <N>        Starting Bates sequence number (default 1)\n\
               --header <L|C|R>         Header template (single string or left|center|right)\n\
               --footer <L|C|R>         Footer template (single string or left|center|right)\n\
               --underlay               Draw stamp behind existing page content\n\
               --opacity <0..1>         Stamp opacity (default 1.0)\n\
               --rotation <deg>         Counter-clockwise rotation for text stamps (default 0)\n\
               --font-size <pt>         Font size for text/header/footer/Bates stamps\n\
               --color <#RRGGBB>        Hex RGB color (default #262626)\n\
               --scale <factor>         Uniform scale factor (default 1.0)\n\
               --anchor <pos>           center, top-left, top-right, bottom-left, bottom-right...\n\
               --pages <range>          Page range to stamp\n\
               --id <stamp-id>          Explicit stamp identifier\n\
               --list                   List all removable stamps on <input.pdf>\n\
               --remove [id|all]        Remove matching stamps (id, 'all', 'bates', 'header-footer')\n\
               --json                   Emit JSON output",
            io.program
        )?;
        return Ok(());
    }

    let input_path = parsed.positionals()[0].clone();
    let pw = password_of(&parsed);
    let file = open_pdf(&input_path, pw.clone())?;

    // 1. `--list`
    if parsed.has_long("list") {
        let stamps = list_stamps(&file);
        if json_mode {
            let items: Vec<Value> = stamps
                .iter()
                .map(|s| {
                    json!({
                        "id": s.id.as_str(),
                        "kind": format!("{:?}", s.kind),
                        "layer": format!("{:?}", s.layer),
                        "pages": s.pages.iter().map(|p| p + 1).collect::<Vec<usize>>(),
                        "label": s.label,
                    })
                })
                .collect();
            io.write_json(&json!({
                "command": "stamp",
                "mode": "list",
                "input": input_path,
                "stamps": items,
            }))?;
        } else if stamps.is_empty() {
            writeln!(io.stdout, "No removable stamps found in {input_path}.")?;
        } else {
            for s in &stamps {
                let pages_1: Vec<String> = s.pages.iter().map(|p| (p + 1).to_string()).collect();
                let label = s.label.as_deref().unwrap_or("");
                writeln!(
                    io.stdout,
                    "{}  kind={:?}  layer={:?}  pages=[{}]  {}",
                    s.id,
                    s.kind,
                    s.layer,
                    pages_1.join(","),
                    label,
                )?;
            }
        }
        return Ok(());
    }

    let output_path = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .or_else(|| parsed.positionals().get(1).map(String::as_str))
        .unwrap_or("out.pdf")
        .to_owned();

    // 2. `--remove [id|all]`
    if let Some(target_raw) = parsed.long_value("remove") {
        let filter = match target_raw.trim().to_ascii_lowercase().as_str() {
            "" | "all" | "*" => StampFilter::All,
            "bates" => StampFilter::ByKind(StampKind::Bates),
            "header-footer" | "header_footer" | "headers" | "footers" => {
                StampFilter::ByKind(StampKind::HeaderFooter)
            }
            "stamp" | "stamps" => StampFilter::ByKind(StampKind::Stamp),
            _ => StampFilter::ById(StampId::new(target_raw.trim())),
        };
        let (cleaned, removed_count) = remove_stamps(&file, filter)?;
        save(&cleaned, &output_path, &WriteOptions::default())?;
        if json_mode {
            io.write_json(&json!({
                "command": "stamp",
                "mode": "remove",
                "input": input_path,
                "output": output_path,
                "target": target_raw,
                "removed": removed_count,
            }))?;
        }
        return Ok(());
    }

    // 3. Apply stamp or header/footer/Bates.
    let pages_opt = match parsed.long_value("pages") {
        Some(ps) => Some(parse_page_range(ps, file.page_count())?),
        None => None,
    };
    let color = match parsed.long_value("color") {
        Some(hex) => {
            let c = parse_hex_rgb(hex)?;
            [
                f32::from(c.r) / 255.0,
                f32::from(c.g) / 255.0,
                f32::from(c.b) / 255.0,
            ]
        }
        None => [0.15, 0.15, 0.15],
    };
    let opacity = parse_opt_f32(parsed.long_value("opacity"), "opacity")?.unwrap_or(1.0);
    let explicit_id = parsed.long_value("id").map(StampId::new);

    let has_hf_or_bates = parsed.long_value("bates").is_some()
        || parsed.long_value("header").is_some()
        || parsed.long_value("header-left").is_some()
        || parsed.long_value("header-center").is_some()
        || parsed.long_value("header-right").is_some()
        || parsed.long_value("footer").is_some()
        || parsed.long_value("footer-left").is_some()
        || parsed.long_value("footer-center").is_some()
        || parsed.long_value("footer-right").is_some();

    let (result_file, applied_id, mode_name) = if has_hf_or_bates {
        let mut bates = BatesOptions::default();
        if let Some(prefix) = parsed.long_value("bates") {
            bates.prefix = prefix.to_owned();
        }
        if let Some(suffix) = parsed.long_value("bates-suffix") {
            bates.suffix = suffix.to_owned();
        }
        if let Some(digits) = parse_opt_u32(parsed.long_value("bates-digits"), "bates-digits")? {
            bates.digits = u8::try_from(digits.clamp(1, 20)).unwrap_or(6);
        }
        if let Some(start_raw) = parsed.long_value("bates-start") {
            bates.start = start_raw
                .trim()
                .parse()
                .map_err(|_| CliError::usage(format!("invalid --bates-start {start_raw:?}")))?;
        }

        let mut opts = if parsed.long_value("bates").is_some()
            && parsed.long_value("header").is_none()
            && parsed.long_value("footer").is_none()
            && parsed.long_value("header-left").is_none()
            && parsed.long_value("header-center").is_none()
            && parsed.long_value("header-right").is_none()
            && parsed.long_value("footer-left").is_none()
            && parsed.long_value("footer-center").is_none()
            && parsed.long_value("footer-right").is_none()
        {
            let anchor = match parsed.long_value("anchor") {
                Some(a) => parse_anchor(a)?,
                None => Anchor::BottomRight,
            };
            HeaderFooterOptions::bates_only(bates, anchor)
        } else {
            let mut o = HeaderFooterOptions::default();
            o.bates = bates;
            if parsed.long_value("bates").is_some() {
                o.kind = StampKind::Bates;
            }
            o
        };

        if let Some(h) = parsed.long_value("header") {
            opts.header = parse_band_spec(h);
        }
        if let Some(v) = parsed.long_value("header-left") {
            opts.header.left = Some(v.to_owned());
        }
        if let Some(v) = parsed.long_value("header-center") {
            opts.header.center = Some(v.to_owned());
        }
        if let Some(v) = parsed.long_value("header-right") {
            opts.header.right = Some(v.to_owned());
        }
        if let Some(f) = parsed.long_value("footer") {
            opts.footer = parse_band_spec(f);
        }
        if let Some(v) = parsed.long_value("footer-left") {
            opts.footer.left = Some(v.to_owned());
        }
        if let Some(v) = parsed.long_value("footer-center") {
            opts.footer.center = Some(v.to_owned());
        }
        if let Some(v) = parsed.long_value("footer-right") {
            opts.footer.right = Some(v.to_owned());
        }
        if let Some(fsz) = parse_opt_f32(parsed.long_value("font-size"), "font-size")? {
            opts.font_size = fsz;
        }
        if let Some(mx) = parse_opt_f32(parsed.long_value("margin-x"), "margin-x")? {
            opts.margin_x = mx;
        }
        if let Some(my) = parse_opt_f32(parsed.long_value("margin-y"), "margin-y")? {
            opts.margin_y = my;
        }
        if let Some(sn) = parsed.long_value("start-number") {
            opts.start_number = sn
                .trim()
                .parse()
                .map_err(|_| CliError::usage(format!("invalid --start-number {sn:?}")))?;
        }
        if let Some(d) = parsed.long_value("date") {
            opts.date = Some(d.to_owned());
        }
        opts.color = color;
        opts.opacity = opacity;
        opts.pages = pages_opt;
        opts.id = explicit_id;

        let (stamped, id) = apply_header_footer(&file, &opts)?;
        (stamped, id, "header-footer")
    } else {
        let content = if let Some(txt) = parsed.long_value("text") {
            let font_size =
                parse_opt_f32(parsed.long_value("font-size"), "font-size")?.unwrap_or(36.0);
            let rotation_deg =
                parse_opt_f32(parsed.long_value("rotation"), "rotation")?.unwrap_or(0.0);
            StampContent::text(txt, font_size, color, rotation_deg)
        } else if let Some(img_path) = parsed.long_value("image") {
            let data = fs::read(img_path).map_err(|err| {
                CliError::runtime(format!("cannot read stamp image {img_path:?}: {err}"))
            })?;
            StampContent::encoded_image(data)
        } else if let Some(pdf_path) = parsed.long_value("pdf") {
            let stamp_pdf = open_pdf(pdf_path, pw)?;
            let page_one: usize = parsed.long_value("pdf-page").map_or(Ok(1_usize), |raw| {
                raw.trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|&v| v >= 1)
                    .ok_or_else(|| CliError::usage(format!("invalid --pdf-page {raw:?}")))
            })?;
            StampContent::pdf_page(stamp_pdf, page_one - 1)
        } else {
            return Err(CliError::usage(
                "stamp requires one of --text, --image, --pdf, --bates, --header, --footer, \
                 --list, or --remove",
            ));
        };

        let mut placement = StampPlacement::default();
        if let Some(a) = parsed.long_value("anchor") {
            placement.anchor = parse_anchor(a)?;
        }
        if let Some(ox) = parse_opt_f32(parsed.long_value("offset-x"), "offset-x")? {
            placement.offset_x = ox;
        }
        if let Some(oy) = parse_opt_f32(parsed.long_value("offset-y"), "offset-y")? {
            placement.offset_y = oy;
        }
        if let Some(sc) = parse_opt_f32(parsed.long_value("scale"), "scale")? {
            placement.scale = sc;
        }
        placement.opacity = opacity;
        placement.pages = pages_opt;

        let mut opts = StampOptions::new(content);
        opts.layer = if parsed.has_long("underlay") {
            StampLayer::Background
        } else {
            StampLayer::Foreground
        };
        opts.placement = placement;
        opts.id = explicit_id;

        let (stamped, id) = apply_stamp(&file, &opts)?;
        (stamped, id, "stamp")
    };

    save(&result_file, &output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "stamp",
            "mode": mode_name,
            "input": input_path,
            "output": output_path,
            "stamp_id": applied_id.as_str(),
            "pages": result_file.page_count(),
        }))?;
    }
    Ok(())
}

/// Converts bare `--remove` into `--remove=all` when the following argument is absent, a flag, a
/// `.pdf` path, or an existing file on disk.
fn normalize_optional_remove_arg(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--remove" {
            if let Some(next) = args.get(i + 1)
                && !next.starts_with('-')
                && !next.to_ascii_lowercase().ends_with(".pdf")
                && !Path::new(next).exists()
            {
                out.push(format!("--remove={next}"));
                i += 2;
                continue;
            }
            out.push("--remove=all".to_owned());
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn parse_band_spec(spec: &str) -> HeaderFooterBand {
    let mut band = HeaderFooterBand::default();
    if spec.contains('|') {
        let mut parts = spec.splitn(3, '|');
        if let Some(l) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
            band.left = Some(l.to_owned());
        }
        if let Some(c) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
            band.center = Some(c.to_owned());
        }
        if let Some(r) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
            band.right = Some(r.to_owned());
        }
    } else if !spec.trim().is_empty() {
        band.center = Some(spec.trim().to_owned());
    }
    band
}

// =========================================================================
// Shared CLI argument parsing helpers
// =========================================================================

fn open_pdf(path: &str, password: Option<String>) -> CliResult<File> {
    let bytes: Arc<[u8]> = fs::read(path)
        .map_err(|err| CliError::runtime(format!("cannot read {path:?}: {err}")))?
        .into();
    Ok(File::open(
        bytes,
        &OpenOptions {
            password,
            ..OpenOptions::default()
        },
    )?)
}

fn password_of(parsed: &ParsedArgs) -> Option<String> {
    parsed
        .value('p')
        .or_else(|| parsed.long_value("password"))
        .map(str::to_owned)
}

fn input_and_output(parsed: &ParsedArgs, default_out: &str) -> CliResult<(String, String)> {
    let Some(input) = parsed.positionals().first().cloned() else {
        return Err(CliError::usage("missing input PDF path"));
    };
    let output = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .or_else(|| parsed.positionals().get(1).map(String::as_str))
        .unwrap_or(default_out)
        .to_owned();
    Ok((input, output))
}

fn parse_opt_u32(raw: Option<&str>, label: &str) -> CliResult<Option<u32>> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let val: u32 = text
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid integer {text:?} for --{label}")))?;
    Ok(Some(val))
}

fn parse_opt_f32(raw: Option<&str>, label: &str) -> CliResult<Option<f32>> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let val: f32 = text
        .trim()
        .parse()
        .ok()
        .filter(|v: &f32| v.is_finite())
        .ok_or_else(|| CliError::usage(format!("invalid number {text:?} for --{label}")))?;
    Ok(Some(val))
}

fn parse_grid_pair(raw: &str) -> CliResult<(u32, u32)> {
    let lower = raw.trim().to_ascii_lowercase();
    let (c_s, r_s) = lower
        .split_once('x')
        .ok_or_else(|| CliError::usage(format!("invalid --grid {raw:?}; expected CxR like 2x2")))?;
    let cols: u32 = c_s
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid column count in --grid {raw:?}")))?;
    let rows: u32 = r_s
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid row count in --grid {raw:?}")))?;
    Ok((cols, rows))
}

fn parse_paper(raw: &str) -> CliResult<PaperSize> {
    PaperSize::from_name(raw).ok_or_else(|| {
        CliError::usage(format!(
            "unknown --paper {raw:?}; expected a3, a4, a5, letter, legal, tabloid, or WxH"
        ))
    })
}

fn parse_orientation(raw: &str) -> CliResult<SheetOrientation> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "portrait" | "p" => Ok(SheetOrientation::Portrait),
        "landscape" | "l" => Ok(SheetOrientation::Landscape),
        "auto" => Ok(SheetOrientation::Auto),
        other => Err(CliError::usage(format!(
            "unknown --orientation {other:?}; expected portrait, landscape, or auto"
        ))),
    }
}

fn parse_nup_order(raw: &str) -> CliResult<NupReadingOrder> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "lrtb" | "ltr" => Ok(NupReadingOrder::LeftToRightTopToBottom),
        "rltb" | "rtl" => Ok(NupReadingOrder::RightToLeftTopToBottom),
        "tblr" => Ok(NupReadingOrder::TopToBottomLeftToRight),
        "tbrl" => Ok(NupReadingOrder::TopToBottomRightToLeft),
        other => Err(CliError::usage(format!(
            "unknown --order {other:?}; expected lrtb, rltb, tblr, or tbrl"
        ))),
    }
}

fn parse_scale_mode(raw: &str) -> CliResult<ScaleMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fit" => Ok(ScaleMode::Fit),
        "fill" => Ok(ScaleMode::Fill),
        "none" | "1:1" => Ok(ScaleMode::None),
        "stretch" => Ok(ScaleMode::Stretch),
        other => Err(CliError::usage(format!(
            "unknown --scale {other:?}; expected fit, fill, none, or stretch"
        ))),
    }
}

fn parse_anchor(raw: &str) -> CliResult<Anchor> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tl" | "top-left" | "topleft" => Ok(Anchor::TopLeft),
        "tc" | "top-center" | "topcenter" | "top" => Ok(Anchor::TopCenter),
        "tr" | "top-right" | "topright" => Ok(Anchor::TopRight),
        "cl" | "center-left" | "centerleft" | "left" => Ok(Anchor::CenterLeft),
        "c" | "center" | "middle" => Ok(Anchor::Center),
        "cr" | "center-right" | "centerright" | "right" => Ok(Anchor::CenterRight),
        "bl" | "bottom-left" | "bottomleft" => Ok(Anchor::BottomLeft),
        "bc" | "bottom-center" | "bottomcenter" | "bottom" => Ok(Anchor::BottomCenter),
        "br" | "bottom-right" | "bottomright" => Ok(Anchor::BottomRight),
        other => Err(CliError::usage(format!(
            "unknown --anchor {other:?}; expected center, top-left, top-center, top-right, \
             center-left, center-right, bottom-left, bottom-center, or bottom-right"
        ))),
    }
}

fn parse_float_list(raw: Option<&str>, label: &str) -> CliResult<Vec<f32>> {
    let Some(text) = raw else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let val: f32 = item
            .parse()
            .ok()
            .filter(|v: &f32| v.is_finite())
            .ok_or_else(|| CliError::usage(format!("invalid float {item:?} in --{label}")))?;
        out.push(val);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rupdf_display::{PageOptions, PagedDocument};
    use rupdf_pdf::PdfDocument;
    use rupdf_render::{RenderOptions, Renderer};

    use super::*;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "rupdf_phase16_cli_{tag}_{}_{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self, name: &str) -> String {
            self.0.join(name).to_string_lossy().into_owned()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_sample_pdf(path: &str, page_count: usize) {
        use std::fmt::Write as _;
        let mut objs = String::new();
        let mut kids = String::new();
        objs.push_str(
            "10 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>endobj\n",
        );
        let mut next = 11_u32;
        for i in 0..page_count {
            let pid = next;
            let cid = next + 1;
            next += 2;
            let _ = write!(kids, "{pid} 0 R ");
            let body = format!(
                "0.2 0.3 0.7 rg 20 20 60 30 re f BT /F1 14 Tf 20 70 Td (Sample Page {}) Tj ET",
                i + 1
            );
            let _ = writeln!(
                objs,
                "{pid} 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 120]\
                 /Resources<</Font<</F1 10 0 R>>>>/Contents {cid} 0 R>>endobj"
            );
            let _ = writeln!(
                objs,
                "{cid} 0 obj<</Length {}>>stream\n{body}\nendstream endobj",
                body.len()
            );
        }
        let pdf = format!(
            "%PDF-1.7\n\
             1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
             2 0 obj<</Type/Pages/Kids[{kids}]/Count {page_count}>>endobj\n\
             {objs}\
             trailer<</Root 1 0 R>>\nstartxref\n0\n%%EOF\n"
        );
        fs::write(path, pdf.as_bytes()).expect("writes sample PDF");
    }

    fn render_first_page_samples(path: &str) -> rupdf_render::Samples {
        let bytes: Arc<[u8]> = fs::read(path).expect("reads PDF").into();
        let file = File::open(bytes, &OpenOptions::default()).expect("opens PDF");
        let doc = PdfDocument::from(file);
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("builds display list");
        let renderer = Renderer::new(RenderOptions::for_resolution(72.0));
        renderer
            .render(&list)
            .expect("renders pixmap")
            .samples()
            .clone()
    }

    fn vec_args(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn stamp_apply_render_differs_and_remove_restores_identical_pixels() {
        let tmp = TestDir::new("stamp_pixels");
        let base_pdf = tmp.path("base.pdf");
        let stamped_pdf = tmp.path("stamped.pdf");
        let restored_pdf = tmp.path("restored.pdf");
        write_sample_pdf(&base_pdf, 2);

        let orig_pixels = render_first_page_samples(&base_pdf);

        let mut out = Vec::new();
        let mut err = Vec::new();
        {
            let mut io = RunIo::new(&mut out, &mut err, "rupdf");
            run_stamp(
                &vec_args(&[
                    "--text",
                    "DRAFT",
                    "--opacity",
                    "0.5",
                    "--rotation",
                    "30",
                    "--color",
                    "#cc2222",
                    "--json",
                    "-o",
                    &stamped_pdf,
                    &base_pdf,
                ]),
                &mut io,
            )
            .expect("stamp succeeds");
        }
        let stamp_json: Value = serde_json::from_slice(&out).expect("stamp json");
        let stamp_id = stamp_json["stamp_id"]
            .as_str()
            .expect("stamp_id string")
            .to_owned();

        let stamped_pixels = render_first_page_samples(&stamped_pdf);
        assert_ne!(
            stamped_pixels, orig_pixels,
            "stamped page pixels must differ from original"
        );

        // List stamps via CLI.
        out.clear();
        {
            let mut io = RunIo::new(&mut out, &mut err, "rupdf");
            run_stamp(&vec_args(&["--list", "--json", &stamped_pdf]), &mut io)
                .expect("list succeeds");
        }
        let list_json: Value = serde_json::from_slice(&out).expect("list json");
        assert_eq!(list_json["stamps"].as_array().expect("arr").len(), 1);

        // Remove stamp via CLI and verify 100% pixel-identical restoration.
        out.clear();
        {
            let mut io = RunIo::new(&mut out, &mut err, "rupdf");
            run_stamp(
                &vec_args(&[
                    "--remove",
                    &stamp_id,
                    "--json",
                    "-o",
                    &restored_pdf,
                    &stamped_pdf,
                ]),
                &mut io,
            )
            .expect("remove succeeds");
        }
        let rem_json: Value = serde_json::from_slice(&out).expect("remove json");
        assert_eq!(rem_json["removed"].as_u64(), Some(2));

        let restored_pixels = render_first_page_samples(&restored_pdf);
        assert_eq!(
            restored_pixels, orig_pixels,
            "removed stamp must restore 100% identical rendered pixels"
        );
    }

    #[test]
    fn assemble_split_and_merge_collate_cli_flows() {
        let tmp = TestDir::new("flows");
        let src_pdf = tmp.path("src.pdf");
        let nup_pdf = tmp.path("nup.pdf");
        let split_dir = tmp.path("split_out");
        let collated_pdf = tmp.path("collated.pdf");
        write_sample_pdf(&src_pdf, 4);

        let mut out = Vec::new();
        let mut err = Vec::new();
        {
            let mut io = RunIo::new(&mut out, &mut err, "rupdf");
            run_assemble(
                &vec_args(&["nup", "--grid", "2x1", "--json", "-o", &nup_pdf, &src_pdf]),
                &mut io,
            )
            .expect("assemble nup");
        }
        let nup_json: Value = serde_json::from_slice(&out).expect("nup json");
        assert_eq!(nup_json["output_pages"].as_u64(), Some(2));

        out.clear();
        {
            let mut io = RunIo::new(&mut out, &mut err, "rupdf");
            run_split(
                &vec_args(&[
                    "--every",
                    "2",
                    "--output-dir",
                    &split_dir,
                    "--prefix",
                    "chunk",
                    "--json",
                    &src_pdf,
                ]),
                &mut io,
            )
            .expect("split every 2");
        }
        let split_json: Value = serde_json::from_slice(&out).expect("split json");
        assert_eq!(split_json["parts"].as_array().expect("parts").len(), 2);

        out.clear();
        {
            let mut io = RunIo::new(&mut out, &mut err, "rupdf");
            crate::commands::merge::run(
                &vec_args(&[
                    "--collate",
                    "--reverse-second",
                    "--json",
                    "-o",
                    &collated_pdf,
                    &src_pdf,
                    &src_pdf,
                ]),
                &mut io,
            )
            .expect("merge collate");
        }
        let merge_json: Value = serde_json::from_slice(&out).expect("merge json");
        assert_eq!(merge_json["total_pages"].as_u64(), Some(8));
        assert_eq!(merge_json["collated"].as_bool(), Some(true));
        assert_eq!(merge_json["reverse_second"].as_bool(), Some(true));
    }
}
