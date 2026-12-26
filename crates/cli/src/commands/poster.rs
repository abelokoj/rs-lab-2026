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

#[derive(Debug, Clone, Copy, PartialEq)]
enum MarginSpec {
    Points(f32),
    Percent(f32),
}

fn parse_poster_margin(raw: Option<&str>) -> CliResult<MarginSpec> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(MarginSpec::Points(0.0));
    };
    if let Some(pct_s) = text.strip_suffix('%') {
        let pct = pct_s
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 100.0)
            .ok_or_else(|| {
                CliError::usage(format!(
                    "invalid poster percentage margin {text:?} (expected 0%..<100%)"
                ))
            })?;
        Ok(MarginSpec::Percent(pct))
    } else {
        let pts = text
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| {
                CliError::usage(format!(
                    "poster overlap -m must be a non-negative number or percentage (got {text:?})"
                ))
            })?;
        Ok(MarginSpec::Points(pts))
    }
}

fn resolve_page_grid_and_overlap(
    file: &File,
    page_idx: usize,
    x_opt: Option<u32>,
    y_opt: Option<u32>,
    margin: MarginSpec,
) -> CliResult<(u32, u32, f32)> {
    let page = file.page(page_idx)?;
    let bounds = page.geometry(file).bounds();
    let (x_div, y_div) = match (x_opt, y_opt) {
        (None, None) => {
            if bounds.width() > bounds.height() {
                (2, 1)
            } else {
                (1, 2)
            }
        }
        (Some(x), None) => (x, 1),
        (None, Some(y)) => (1, y),
        (Some(x), Some(y)) => (x, y),
    };
    let overlap_pt = match margin {
        MarginSpec::Points(pt) => pt,
        MarginSpec::Percent(pct) => {
            let tile_w = bounds.width() / x_div as f32;
            let tile_h = bounds.height() / y_div as f32;
            let ref_span = match (x_div > 1, y_div > 1) {
                (true, false) => tile_w,
                (false, true) => tile_h,
                _ => tile_w.min(tile_h),
            };
            (pct / 100.0) * ref_span
        }
    };
    Ok((x_div, y_div, overlap_pt))
}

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

    let x_opt = parsed.parse_u32('x')?;
    let y_opt = parsed.parse_u32('y')?;
    if x_opt == Some(0) || y_opt == Some(0) {
        return Err(CliError::usage(
            "poster divisions -x and -y must be at least 1",
        ));
    }

    let margin = parse_poster_margin(parsed.value('m'))?;

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;

    let input_pages = file.page_count();
    let selected_indices: Vec<usize> = if page_specs.is_empty() {
        (0..input_pages).collect()
    } else {
        parse_page_ranges(page_specs, input_pages)?
    };

    let horizontal = if parsed.has('r') {
        HorizontalOrder::RightToLeft
    } else {
        HorizontalOrder::LeftToRight
    };
    let vertical = if parsed.has_long("bottom-up") {
        VerticalOrder::BottomToTop
    } else {
        VerticalOrder::TopToBottom
    };

    let mut page_plans: Vec<(usize, u32, u32, f32)> = Vec::with_capacity(selected_indices.len());
    for &idx in &selected_indices {
        let (xd, yd, ov) = resolve_page_grid_and_overlap(&file, idx, x_opt, y_opt, margin)?;
        page_plans.push((idx, xd, yd, ov));
    }

    let (report_x, report_y, report_overlap) = page_plans.first().map_or_else(
        || {
            (
                x_opt.unwrap_or(1),
                y_opt.unwrap_or(2),
                match margin {
                    MarginSpec::Points(pt) => pt,
                    MarginSpec::Percent(_) => 0.0,
                },
            )
        },
        |&(_, xd, yd, ov)| (xd, yd, ov),
    );

    let uniform = page_plans.iter().all(|&(_, xd, yd, ov)| {
        xd == report_x && yd == report_y && (ov - report_overlap).abs() <= 1e-4
    });

    let cancel = CancelToken::new();
    let tiled = if uniform {
        let mut opts = PosterOptions::new(report_x, report_y);
        opts.overlap = report_overlap;
        opts.horizontal = horizontal;
        opts.vertical = vertical;
        opts.pages = if page_specs.is_empty() {
            None
        } else {
            Some(selected_indices)
        };
        poster(&file, &opts, &cancel)?
    } else {
        let mut current = file.clone();
        for &(idx, xd, yd, ov) in page_plans.iter().rev() {
            let mut opts = PosterOptions::new(xd, yd);
            opts.overlap = ov;
            opts.horizontal = horizontal;
            opts.vertical = vertical;
            opts.pages = Some(vec![idx]);
            current = poster(&current, &opts, &cancel)?;
        }
        current
    };
    save(&tiled, output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "poster",
            "input": input_path,
            "output": output_path,
            "x_divisions": report_x,
            "y_divisions": report_y,
            "overlap_pt": report_overlap,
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
         When neither -x nor -y is specified, splits each page into 2 pieces along its longer edge.\n\
         \n\
         Options:\n\
           -p <password>  Password for encrypted PDFs\n\
           -x <cols>      Horizontal divisions\n\
           -y <rows>      Vertical divisions\n\
           -r             Order columns right-to-left (for RTL layouts)\n\
           -m <pt|pct%>   Overlap margin in points or percentage (e.g. 18 or 5%; default 0)\n\
           --bottom-up    Emit rows from bottom to top\n\
           --json         Emit JSON summary",
        io.program
    )?;
    Ok(())
}
