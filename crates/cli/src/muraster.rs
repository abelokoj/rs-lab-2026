//! Phase 7 dedicated streaming/banded printer rasterizer CLI (`muraster`).

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use rupdf::{Document, OpenOptions, Sink, create_writer};
use rupdf_codec::crypto::sha256;
use rupdf_core::options::Options;
use rupdf_core::{CancelToken, Limits};
use rupdf_display::DisplayList;
use rupdf_output::{OutputFormat, WriterOptions};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult, EXIT_OK};
use crate::output_fmt::{
    RunIo, apply_parsed_resource_dirs, hex_lower, is_null_output, parse_byte_size,
    parse_colorspace, write_output_bytes,
};
use crate::pages::parse_page_ranges;

const MURASTER_SHORT: &str = "p:o:F:r:w:h:c:A:B:M:R:T:LG:PO:s:qv";
const MURASTER_LONG: &[LongFlag] = &[
    LongFlag::value("overprint"),
    LongFlag::switch("version"),
    LongFlag::value("output"),
    LongFlag::value("format"),
    LongFlag::value("password"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs the `muraster` printer rasterizer CLI.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    if args.is_empty() {
        write_help(io)?;
        return Ok(EXIT_OK);
    }
    let spec = FlagSpec {
        short: MURASTER_SHORT,
        long: MURASTER_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help {
        write_help(io)?;
        return Ok(EXIT_OK);
    }
    if parsed.has('v') || parsed.has_long("version") {
        writeln!(
            io.stdout,
            "muraster version {} (RuPDF)",
            crate::commands::VERSION
        )?;
        return Ok(EXIT_OK);
    }
    if parsed.positionals().is_empty() {
        return Err(CliError::usage(
            "muraster requires an input file (pass --help for usage)",
        ));
    }

    let input = &parsed.positionals()[0];
    let page_specs = &parsed.positionals()[1..];
    let quiet = parsed.has('q');
    let output_path = parsed.value('o').or_else(|| parsed.long_value("output"));

    let format = if let Some(fmt_str) = parsed.value('F').or_else(|| parsed.long_value("format")) {
        parse_printer_format(fmt_str)?
    } else if let Some(out) = output_path
        && !is_null_output(out)
        && out != "-"
    {
        OutputFormat::from_path(Path::new(out)).unwrap_or(OutputFormat::Pwg)
    } else {
        OutputFormat::Pwg
    };

    let (xdpi, ydpi) = parse_dpi_pair(parsed.value('r').unwrap_or("300"))?;
    let rotation = parsed.parse_f32('R')?.unwrap_or(0.0);

    let width_px = parsed
        .value('w')
        .map(|s| {
            s.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|inches| (inches * xdpi).round().max(1.0) as u32)
                .ok_or_else(|| CliError::usage(format!("invalid media width {s:?}")))
        })
        .transpose()?;
    let height_px = parsed
        .value('h')
        .map(|s| {
            s.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|inches| (inches * ydpi).round().max(1.0) as u32)
                .ok_or_else(|| CliError::usage(format!("invalid media height {s:?}")))
        })
        .transpose()?;

    let mut band_height = parsed.parse_u32('B')?;
    if band_height == Some(0) {
        return Err(CliError::usage("band height -B must be at least 1"));
    }

    if band_height.is_none()
        && let Some(mem_str) = parsed.value('M')
    {
        let budget = parse_byte_size(mem_str)?;
        let est_w = width_px.unwrap_or_else(|| (8.5 * xdpi).round().max(64.0) as u32) as usize;
        let row_bytes = est_w.saturating_mul(4).max(1);
        let derived = (budget / row_bytes).clamp(16, 4096) as u32;
        band_height = Some(derived);
    }

    let mut open_opts = OpenOptions::default();
    if let Some(pw) = parsed.value('p').or_else(|| parsed.long_value("password")) {
        open_opts = open_opts.with_password(pw);
    }
    if parsed.has('L') {
        let mut lim = Limits::default();
        lim.max_cache = 8 * 1024 * 1024;
        lim.max_bitmap = 64 * 1024 * 1024;
        open_opts = open_opts.with_limits(lim);
    }
    open_opts = apply_parsed_resource_dirs(open_opts, &parsed)?;

    let doc = Document::open_with(input, &open_opts)?;
    if doc.needs_password() {
        return Err(CliError::runtime(format!(
            "document {input:?} requires a password (pass -p)"
        )));
    }
    let cancel = CancelToken::new();
    let page_count = doc.try_page_count(&cancel)?;
    let pages = parse_page_ranges(page_specs, page_count)?;

    let mut opt_parts: Vec<String> = Vec::new();
    for extra in parsed.values('O') {
        if !extra.trim().is_empty() {
            opt_parts.push(extra.clone());
        }
    }
    opt_parts.push(format!("x-resolution={xdpi}"));
    opt_parts.push(format!("y-resolution={ydpi}"));
    if rotation != 0.0 {
        opt_parts.push(format!("rotate={rotation}"));
    }
    if let Some(w) = width_px {
        opt_parts.push(format!("width={w}"));
    }
    if let Some(h) = height_px {
        opt_parts.push(format!("height={h}"));
    }
    if let Some(bh) = band_height {
        opt_parts.push(format!("band-height={bh}"));
    }
    if let Some(cs_str) = parsed.value('c') {
        let normalized = match cs_str.trim().to_ascii_lowercase().as_str() {
            "mono" | "1" | "bw" | "bilevel" => "mono",
            other => {
                let _ = parse_colorspace(other)?;
                match other {
                    "g" | "grey" | "gray" | "devicegray" => "gray",
                    "cmyk" | "devicecmyk" => "cmyk",
                    _ => "rgb",
                }
            }
        };
        opt_parts.push(format!("colorspace={normalized}"));
    }
    if let Some(aa) = parsed.value('A') {
        let (graphics_aa, text_aa) = parse_muraster_aa(aa)?;
        opt_parts.push(format!("graphics={graphics_aa}"));
        if let Some(text_level) = text_aa {
            opt_parts.push(format!("text={text_level}"));
        }
    }
    if let Some(op) = parsed.long_value("overprint") {
        let mode = match op.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "no" => "off",
            "2" | "simulate" | "sim" => "simulate",
            "1" | "on" | "yes" => "on",
            _ => {
                return Err(CliError::usage(format!(
                    "invalid --overprint {op:?}; expected 0, 1, or 2"
                )));
            }
        };
        opt_parts.push(format!("overprint={mode}"));
    }

    let combined_opts = opt_parts.join(",");
    let mut writer_opts = WriterOptions::from(Options::parse(&combined_opts)?);
    writer_opts.limits = doc.limits();
    writer_opts.cancel = cancel;

    let stats_flags = parsed.values('s').join("");
    let want_time = stats_flags.contains('t');
    let want_hash = stats_flags.contains('5');
    let threads = parsed.parse_u32('T')?.map(|n| n as usize);

    let started = Instant::now();

    let lists: Vec<(usize, Arc<DisplayList>)> =
        if let Some(num_threads) = threads.filter(|&n| n > 1 && pages.len() > 1) {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(num_threads)
                .build()
                .map_err(|err| CliError::runtime(format!("thread pool error: {err}")))?;
            pool.install(|| {
                pages
                    .par_iter()
                    .map(|&idx| -> CliResult<_> {
                        let page = doc.page(idx)?;
                        Ok((idx, page.display_list()?))
                    })
                    .collect::<CliResult<Vec<_>>>()
            })?
        } else {
            pages
                .iter()
                .map(|&idx| -> CliResult<_> {
                    let page = doc.page(idx)?;
                    Ok((idx, page.display_list()?))
                })
                .collect::<CliResult<Vec<_>>>()?
        };

    let (sink, mem_buf) = match output_path {
        Some(path) if !is_null_output(path) && path != "-" && !want_hash => {
            (Sink::path(path), None)
        }
        _ => {
            let (s, buf) = Sink::memory();
            (s, Some(buf))
        }
    };

    let mut writer = create_writer(format, writer_opts, sink)?;
    for (_, list) in &lists {
        writer.add_page(list)?;
    }
    writer.finish()?;

    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut digest_hex: Option<String> = None;
    let mut written_bytes: Option<usize> = None;

    if let Some(buf) = mem_buf {
        let bytes = buf.take();
        written_bytes = Some(bytes.len());
        if want_hash {
            digest_hex = Some(hex_lower(&sha256(&bytes)));
        }
        match output_path {
            Some(path) if is_null_output(path) => {}
            Some(_) => write_output_bytes(io, output_path, &bytes)?,
            None if !json_mode => io.stdout.write_all(&bytes)?,
            None => {}
        }
    }

    if want_time && !quiet {
        writeln!(
            io.stderr,
            "muraster: {} page(s) in {:.2} ms ({:.2} ms/page)",
            pages.len(),
            elapsed_ms,
            elapsed_ms / (pages.len().max(1) as f64)
        )?;
    }
    if let Some(ref hex) = digest_hex
        && !json_mode
    {
        writeln!(io.stderr, "sha256: {hex}")?;
    }

    if json_mode {
        let report: Value = json!({
            "command": "muraster",
            "input": input,
            "output": output_path,
            "format": format.name(),
            "resolution": [xdpi, ydpi],
            "band_height": band_height,
            "pages_rendered": pages.len(),
            "elapsed_ms": elapsed_ms,
            "bytes": written_bytes,
            "sha256": digest_hex,
        });
        io.write_json(&report)?;
    }

    Ok(EXIT_OK)
}

/// Parses a `-A <bits>` or `-A <graphics>/<text>` flag into writer `aa0..aa8` tokens.
pub(crate) fn parse_muraster_aa(raw: &str) -> CliResult<(String, Option<String>)> {
    let parse_component = |part: &str| -> CliResult<String> {
        let token = part.trim().to_ascii_lowercase();
        match token.as_str() {
            "off" | "none" => Ok("aa0".to_owned()),
            "cop" => Ok("cop".to_owned()),
            "app" => Ok("app".to_owned()),
            _ => {
                let digits = token.strip_prefix("aa").unwrap_or(token.as_str());
                let bits: u32 = digits.parse().map_err(|_| {
                    CliError::usage(format!("invalid anti-aliasing level {raw:?} for '-A'"))
                })?;
                Ok(format!("aa{}", bits.min(8)))
            }
        }
    };

    if let Some((g_raw, t_raw)) = raw.split_once('/') {
        if t_raw.contains('/') {
            return Err(CliError::usage(format!(
                "invalid anti-aliasing level {raw:?} for '-A'"
            )));
        }
        Ok((parse_component(g_raw)?, Some(parse_component(t_raw)?)))
    } else {
        Ok((parse_component(raw)?, None))
    }
}

fn parse_printer_format(raw: &str) -> CliResult<OutputFormat> {
    let lower = raw.trim().to_ascii_lowercase();
    let fmt = match lower.as_str() {
        "pwg" => OutputFormat::Pwg,
        "urf" | "apple" => OutputFormat::Urf,
        "pcl" | "pcl5" => OutputFormat::Pcl,
        "pclm" => OutputFormat::Pclm,
        "ps" | "postscript" => OutputFormat::PostScript,
        "pam" => OutputFormat::Pam,
        "png" => OutputFormat::Png,
        "pbm" => OutputFormat::Pbm,
        "pkm" => OutputFormat::Pkm,
        "pnm" => OutputFormat::Pnm,
        "pgm" => OutputFormat::Pgm,
        "ppm" => OutputFormat::Ppm,
        "psd" => OutputFormat::Psd,
        "tif" | "tiff" => OutputFormat::Tiff,
        "jpg" | "jpeg" => OutputFormat::Jpeg,
        _ => OutputFormat::from_name(&lower)
            .map_err(|_| CliError::usage(format!("unknown muraster format {raw:?}")))?,
    };
    Ok(fmt)
}

fn parse_dpi_pair(raw: &str) -> CliResult<(f64, f64)> {
    let parts: Vec<&str> = raw.split([',', 'x', 'X']).collect();
    let parse_one = |s: &str| {
        s.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 1.0 && *v <= 100_000.0)
            .ok_or_else(|| CliError::usage(format!("invalid DPI {raw:?}")))
    };
    match parts.as_slice() {
        [both] => {
            let d = parse_one(both)?;
            Ok((d, d))
        }
        [x, y] => Ok((parse_one(x)?, parse_one(y)?)),
        _ => Err(CliError::usage(format!(
            "invalid DPI specification {raw:?}"
        ))),
    }
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} [options] <file> [pages...]\n\
         \n\
         Streaming/banded printer rasterizer (PWG, URF, PCL, PCLm, PS, PAM, PNG, PBM, PKM, PNM, PSD, TIFF).\n\
         \n\
         Options:\n\
           -p <password>     Password for encrypted PDF\n\
           -o <path>         Output file (supports %d patterns, '-' for stdout, or /dev/null)\n\
           -F <format>       pwg, urf, pcl, pclm, ps, pam, png, pbm, pkm, pnm, pgm, ppm, psd, tiff\n\
           -r <dpi[,ydpi]>   Resolution in DPI (default 300)\n\
           -w / -h <in>      Media width / height in inches\n\
           -c <space>        Colorspace: mono, gray, rgb, cmyk\n\
           -A <bits>         Anti-aliasing bits (0..8)\n\
           -B <rows>         Band height in scanlines\n\
           -M <bytes>        Max band memory budget (e.g. 16M)\n\
           -R <deg>          Clockwise rotation in degrees\n\
           -T <threads>      Worker threads for parallel page interpretation\n\
           -L                Low-memory mode\n\
           -O <options>      Comma-separated printer/raster options\n\
           --overprint <m>   Overprint mode: 0 (off), 1 (on), 2 (simulate)\n\
           -s <t|5>          Statistics: t (timing), 5 (SHA-256 digest)\n\
           -q                Quiet mode\n\
           --json            Emit JSON rasterization report",
        io.program
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn muraster_aa_maps_bits_and_split_graphics_text() {
        assert_eq!(parse_muraster_aa("8").expect("8"), ("aa8".to_owned(), None));
        assert_eq!(parse_muraster_aa("0").expect("0"), ("aa0".to_owned(), None));
        assert_eq!(
            parse_muraster_aa("12").expect("clamped"),
            ("aa8".to_owned(), None)
        );
        assert_eq!(
            parse_muraster_aa("4/8").expect("4/8"),
            ("aa4".to_owned(), Some("aa8".to_owned()))
        );
        assert_eq!(
            parse_muraster_aa("0/6").expect("0/6"),
            ("aa0".to_owned(), Some("aa6".to_owned()))
        );
        assert!(parse_muraster_aa("invalid").is_err());
        assert!(parse_muraster_aa("4/8/2").is_err());
    }
}
