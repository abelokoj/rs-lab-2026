//! Subcommand dispatch and top-level help text for `rupdf` / `mutool`.

pub(crate) mod clean;
pub(crate) mod convert;
pub(crate) mod create;
pub(crate) mod draw;
pub(crate) mod extract;
pub(crate) mod info;
pub(crate) mod inspect_cmds;
pub(crate) mod merge;
pub(crate) mod pages_cmd;
pub(crate) mod phase12_cmds;
pub(crate) mod poster;
pub(crate) mod protect_cmds;
pub(crate) mod run_cmd;
pub(crate) mod show;
pub(crate) mod sign;
pub(crate) mod superset_cmds;

use serde_json::json;

use crate::error::{CliError, CliResult, EXIT_OK};
use crate::output_fmt::RunIo;

/// Package version reported by `rupdf -v` / `rupdf version`.
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Renders the top-level CLI usage banner.
pub(crate) fn top_level_usage(program_name: &str) -> String {
    format!(
        "\
usage: {program_name} <command> [options]

MuPDF-compatible commands:
\tdraw      -- render document pages to images, printer raster, SVG, text, PDF, or OCR formats
\tconvert   -- convert document between supported formats
\tclean     -- rewrite, repair, garbage-collect, compress, linearize, or encrypt PDF files
\textract   -- extract embedded images and font resources from a PDF
\tinfo      -- inspect document metadata, page boxes, fonts, images, shadings, and XObjects
\tpages     -- display page boxes, rotation, and user units
\tposter    -- split large pages into a printable grid of poster tiles
\tshow      -- inspect internal PDF trailer, xref, pages, outline, JS, or object paths
\tcreate    -- create a PDF from text markup directives and raw content streams
\tmerge     -- merge page ranges from multiple PDF files
\tsign      -- list, verify, clear, or apply PDF digital signatures (SHA-256 default)
\taudit     -- report PDF object and resource byte-size breakdown
\tbake      -- flatten annotations and/or interactive form fields into page content
\trecolor   -- convert PDF page colorspaces (gray, rgb, cmyk)
\ttrim      -- crop page boxes and physically remove clipped content outside the box
\ttrace     -- dump deterministic XML display-list drawing events
\tgrep      -- search text/regex across pages and multiple documents in parallel
\tcmapdump  -- compile Adobe CMap files into Rust or binary lookup tables
\tbarcode   -- decode and encode 20 1D/2D barcode symbologies
\trun       -- run MuPDF-compatible JavaScript scripts with sandbox controls

RuPDF superset commands:
\tcompare   -- compare two documents by structured text and rendered pixels (exit 3 on diff)
\tvalidate  -- check PDF structure plus PDF/A (1b/2b/2u/3b/4) and PDF/UA (1/2) (exit 3 on fail)
\tocr       -- run selective or full parallel OCR with local models or built-in template engine
\tform      -- import or export AcroForm fields and annotations in FDF or XFDF format
\tattach    -- manage embedded files, Factur-X/ZUGFeRD invoices, and PDF portfolios

Global notes:
\tPass --json on any command for machine-readable output.
\tRun `{program_name} <command> -h` for detailed flags.
\tRuPDF defaults: SHA-256 digital signing, safe pure-Rust decoding, deterministic output.
"
    )
}

/// Dispatches a subcommand by name and returns its numeric process exit code (`0..=255`).
pub(crate) fn dispatch(command: &str, args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    match command {
        "draw" => draw::run(args, io).map(|()| EXIT_OK),
        "convert" => convert::run(args, io).map(|()| EXIT_OK),
        "clean" => clean::run(args, io).map(|()| EXIT_OK),
        "extract" => extract::run(args, io).map(|()| EXIT_OK),
        "info" => info::run(args, io).map(|()| EXIT_OK),
        "pages" => pages_cmd::run(args, io).map(|()| EXIT_OK),
        "poster" => poster::run(args, io).map(|()| EXIT_OK),
        "show" => show::run(args, io).map(|()| EXIT_OK),
        "create" => create::run(args, io).map(|()| EXIT_OK),
        "merge" => merge::run(args, io).map(|()| EXIT_OK),
        "sign" => sign::run(args, io).map(|()| EXIT_OK),
        "audit" => protect_cmds::run_audit(args, io).map(|()| EXIT_OK),
        "bake" => protect_cmds::run_bake(args, io).map(|()| EXIT_OK),
        "recolor" => protect_cmds::run_recolor(args, io).map(|()| EXIT_OK),
        "trim" => protect_cmds::run_trim(args, io).map(|()| EXIT_OK),
        "form" | "xfdf" => protect_cmds::run_form(args, io).map(|()| EXIT_OK),
        "attach" | "portfolio" => protect_cmds::run_attach(args, io).map(|()| EXIT_OK),
        "trace" => inspect_cmds::run_trace(args, io).map(|()| EXIT_OK),
        "grep" => inspect_cmds::run_grep(args, io).map(|()| EXIT_OK),
        "cmapdump" => inspect_cmds::run_cmapdump(args, io).map(|()| EXIT_OK),
        "barcode" => phase12_cmds::run_barcode(args, io).map(|()| EXIT_OK),
        "run" => run_cmd::run(args, io),
        "compare" => superset_cmds::run_compare(args, io),
        "validate" => superset_cmds::run_validate(args, io),
        "ocr" => phase12_cmds::run_ocr(args, io).map(|()| EXIT_OK),
        "version" | "-v" | "--version" => {
            if io.global_json || args.iter().any(|a| a == "--json") {
                io.write_json(&json!({
                    "program": io.program,
                    "version": VERSION,
                    "commands": 25,
                }))?;
            } else {
                writeln!(
                    io.stdout,
                    "{} version {VERSION} (RuPDF pure-Rust)",
                    io.program
                )?;
            }
            Ok(EXIT_OK)
        }
        "help" | "-h" | "--help" => {
            if let Some(topic) = args.first() {
                dispatch(topic, &[String::from("-h")], io)
            } else {
                write!(io.stdout, "{}", top_level_usage(&io.program))?;
                Ok(EXIT_OK)
            }
        }
        other => Err(CliError::usage(format!(
            "unknown command {other:?}\n{}",
            top_level_usage(&io.program)
        ))),
    }
}
