//! `rupdf poster` -- split large PDF pages into printable tiled poster grids.

use std::fs;
use std::sync::Arc;

use rupdf_core::CancelToken;
use rupdf_pdf::protect::{HorizontalOrder, PosterOptions, VerticalOrder, poster};
use rupdf_pdf::syntax::write::{WriteOptions, save};
use rupdf_pdf::syntax::{File, OpenOptions};
use serde_json::json;

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::RunIo;
use crate::pages::parse_page_ranges;

const POSTER_SHORT: &str = "p:x:y:rm:";
const POSTER_LONG: &[LongFlag] = &[
    LongFlag::switch("bottom-up"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs the `poster` command.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable input, or save errors.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: POSTER_SHORT,
        long: POSTER_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        write_help(io)?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let output_path = parsed
        .positionals()
        .get(1)
        .map_or("out.pdf", String::as_str);
    let page_specs = if parsed.positionals().len() > 2 {
        &parsed.positionals()[2..]
    } else {
        &[]
    };

    let x_div = parsed.parse_u32('x')?.unwrap_or(1);
    let y_div = parsed.parse_u32('y')?.unwrap_or(1);
    if x_div == 0 || y_div == 0 {
        return Err(CliError::usage(
            "poster divisions -x and -y must be at least 1",
        ));
    }

    let overlap = parsed.parse_f32('m')?.unwrap_or(0.0);
    if overlap < 0.0 {
        return Err(CliError::usage("poster overlap -m must be non-negative"));
    }

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;

    let input_pages = file.page_count();
    let selected = if page_specs.is_empty() {
        None
    } else {
        Some(parse_page_ranges(page_specs, input_pages)?)
    };

    let mut opts = PosterOptions::new(x_div, y_div);
    opts.overlap = overlap;
    opts.horizontal = if parsed.has('r') {
        HorizontalOrder::RightToLeft
    } else {
        HorizontalOrder::LeftToRight
    };
    opts.vertical = if parsed.has_long("bottom-up") {
        VerticalOrder::BottomToTop
    } else {
        VerticalOrder::TopToBottom
    };
    opts.pages = selected;

    let cancel = CancelToken::new();
    let tiled = poster(&file, &opts, &cancel)?;
    save(&tiled, output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "poster",
            "input": input_path,
            "output": output_path,
            "x_divisions": x_div,
            "y_divisions": y_div,
            "overlap_pt": overlap,
            "rtl": parsed.has('r'),
            "input_pages": input_pages,
            "output_pages": tiled.page_count(),
        }))?;
    }

    Ok(())
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} poster [options] <input.pdf> [output.pdf] [pages...]\n\
         \n\
         Split large PDF pages into a grid of smaller printable tiles.\n\
         \n\
         Options:\n\
           -p <password>  Password for encrypted PDFs\n\
           -x <cols>      Horizontal divisions (default 1)\n\
           -y <rows>      Vertical divisions (default 1)\n\
           -r             Order columns right-to-left (for RTL layouts)\n\
           -m <pt>        Overlap margin in points along cut edges (default 0)\n\
           --bottom-up    Emit rows from bottom to top\n\
           --json         Emit JSON summary",
        io.program
    )?;
    Ok(())
}
