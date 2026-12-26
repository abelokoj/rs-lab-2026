//! `rupdf convert` -- batch multi-format document conversion.

use std::fs::File as FsFile;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use rupdf::{Document, Sink, convert_document};
use rupdf_core::options::Options;
use rupdf_ocr::{
    LanguageSpec, OcrEngineKind, OcrOptions, OcrScope, OcrWriteOptions, ocr_document,
    write_ocr_output,
};
use rupdf_output::{OutputFormat, WriterOptions};
use serde_json::json;

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::commands::draw::{
    CliOcrEngineRequest, build_ocr_engine, load_optional_ocr_font, resolve_ocr_model_dirs,
};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{OpenOptionFlags, RunIo, TargetFormat, build_open_options, is_null_output};
use crate::pages::parse_page_ranges;

const CONVERT_SHORT: &str = "o:F:O:W:H:S:U:XLp:l:d:";
const CONVERT_LONG: &[LongFlag] = &[
    LongFlag::value("models"),
    LongFlag::value("model-dir"),
    LongFlag::value("scope"),
    LongFlag::value("engine"),
    LongFlag::switch("template-ocr"),
    LongFlag::value("font"),
    LongFlag::value("pdfa"),
    LongFlag::value("pdfua"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
    LongFlag::value("notes"),
    LongFlag::value("tracked-changes"),
    LongFlag::switch("include-comments"),
    LongFlag::switch("include-hidden"),
];

/// Runs the `convert` command.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable input, or conversion failure.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: CONVERT_SHORT,
        long: CONVERT_LONG,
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
    let output_path = parsed.value('o');
    let target = TargetFormat::resolve(parsed.value('F'), output_path, OutputFormat::Pdf)?;

    let open_opts = build_open_options(&OpenOptionFlags {
        password: parsed.value('p'),
        width: parsed.parse_f32('W')?,
        height: parsed.parse_f32('H')?,
        font_size: parsed.parse_f32('S')?,
        user_css_path: parsed.value('U'),
        disable_doc_css: parsed.has('X'),
        low_memory: parsed.has('L'),
        memory_limit: None,
        font_dirs: parsed.long_values("font-dir"),
        cmap_dirs: parsed.long_values("cmap-dir"),
        notes: parsed.long_value("notes"),
        tracked_changes: parsed.long_value("tracked-changes"),
        include_comments: parsed.has_long("include-comments"),
        include_hidden: parsed.has_long("include-hidden"),
    })?;

    let doc = Document::open_with(input_path, &open_opts)?;
    if doc.needs_password() {
        return Err(CliError::runtime(
            "document is encrypted; provide password with -p <password>",
        ));
    }
    let total_pages = doc.try_page_count(doc.cancel_token())?;
    let selected = parse_page_ranges(page_specs, total_pages)?;

    match target {
        TargetFormat::Ocr(ocr_fmt) => {
            let opt_str = parsed.values('O').join(",");
            let mut ocr_opts = if !opt_str.is_empty() {
                let (opts, warnings) = OcrOptions::parse(&opt_str)?;
                for w in warnings {
                    writeln!(io.stderr, "warning: {w}")?;
                }
                opts
            } else {
                OcrOptions::default()
            };
            if let Some(lang) = parsed.value('l') {
                ocr_opts.language = LanguageSpec::parse(lang)?;
            }
            ocr_opts.limits = doc.limits();
            if let Some(scope_name) = parsed.long_value("scope") {
                ocr_opts.selective.scope = OcrScope::parse(scope_name)?;
            }
            if let Some(eng_name) = parsed.long_value("engine") {
                ocr_opts.engine = OcrEngineKind::parse(eng_name)
                    .map_err(|err| CliError::usage(err.to_string()))?;
            }
            let explicit_template = parsed.has_long("template-ocr");
            if explicit_template {
                ocr_opts.engine = OcrEngineKind::Template;
            }
            let custom_font = load_optional_ocr_font(parsed.long_value("font"))?;
            let model_dirs = resolve_ocr_model_dirs(&parsed);
            let (engine, _engine_kind) = build_ocr_engine(&CliOcrEngineRequest {
                model_dirs: &model_dirs,
                language: &ocr_opts.language,
                engine_kind: ocr_opts.engine,
                explicit_template,
                custom_font: custom_font.as_ref(),
                limits: &ocr_opts.limits,
            })?;
            let result = ocr_document(
                &doc,
                Some(&selected),
                engine.as_ref(),
                &ocr_opts,
                custom_font.as_ref(),
            )?;
            let mut write_opts = OcrWriteOptions::default();
            write_opts.layer_font = custom_font;
            let bytes = write_ocr_output(&result, ocr_fmt, Vec::new(), &write_opts)?;
            match output_path {
                Some(p) if is_null_output(p) => {}
                Some("-") | None => {
                    if !json_mode {
                        io.stdout.write_all(&bytes)?;
                        io.stdout.flush()?;
                    }
                }
                Some(path) => {
                    let mut out = BufWriter::new(FsFile::create(path)?);
                    out.write_all(&bytes)?;
                    out.flush()?;
                }
            }
        }
        TargetFormat::Standard(fmt) => {
            let mut opt_parts: Vec<String> = parsed.values('O').to_vec();
            if let Some(pdfa) = parsed.long_value("pdfa") {
                opt_parts.push(format!("pdfa={pdfa}"));
            }
            if let Some(pdfua) = parsed.long_value("pdfua") {
                opt_parts.push(format!("pdfua={pdfua}"));
            }
            let joined = opt_parts.join(",");
            let mut writer_opts = if joined.is_empty() {
                WriterOptions::default()
            } else {
                WriterOptions::from(Options::parse(&joined)?)
            };
            writer_opts.limits = doc.limits();
            let writer_diagnostics = writer_opts.diagnostics.clone();

            let (sink, mem_buf) = match output_path {
                Some(p) if is_null_output(p) => (Sink::stream(std::io::sink()), None),
                Some("-") | None => {
                    let (s, b) = Sink::memory();
                    (s, Some(b))
                }
                Some(path) => (Sink::path(PathBuf::from(path)), None),
            };
            convert_document(&doc, fmt, writer_opts, sink, Some(&selected))?;
            for warning in writer_diagnostics.take() {
                writeln!(io.stderr, "warning: {warning}")?;
            }
            if let Some(buf) = mem_buf
                && !json_mode
            {
                io.stdout.write_all(&buf.take())?;
                io.stdout.flush()?;
            }
        }
    }

    if json_mode {
        io.write_json(&json!({
            "command": "convert",
            "input": input_path,
            "output": output_path,
            "format": target.name(),
            "total_pages": total_pages,
            "converted_pages": selected.len(),
        }))?;
    }

    Ok(())
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} convert [options] <file> [pages...]\n\
         \n\
         Convert documents between PDF (including PDF/A and PDF/UA), raster, print, vector,\n\
         text, office (DOCX/ODT/XLSX/ODS/PPTX/EPUB), and OCR formats.\n\
         \n\
         Options:\n\
           -o <path>      Output file path (supports %d patterns or '-' for stdout)\n\
           -F <format>    Explicit output format (inferred from -o extension if omitted)\n\
           -O <options>   Format options (comma, ?query, or JSON)\n\
           -p <password>  Password for encrypted PDFs\n\
           -W <pt>        Reflowable page width in points\n\
           -H <pt>        Reflowable page height in points\n\
           -S <pt>        Reflowable font size in points\n\
           -U <css>       User CSS stylesheet\n\
           -X             Disable document CSS styles\n\
           -L             Low-memory mode\n\
           -l <lang>      OCR language(s) when converting to an ocr.* format\n\
           -d <dir>       Local OCR model directory (aliases: --model-dir, --models)\n\
           --template-ocr Explicitly run synthetic offline template OCR without .rten models\n\
           --pdfa <lvl>   PDF/A conformance level (1b, 2b, 2u, 3b, 4)\n\
           --pdfua <lvl>  PDF/UA conformance level (1, 2)\n\
           --notes <m>    Office slide notes placement: after, slide, or omit\n\
           --tracked-changes <m>  Office tracked changes: accept, reject, or markup\n\
           --include-comments     Include Office document comments\n\
           --include-hidden       Include hidden Office slides/sheets/text\n\
           --json         Emit JSON summary",
        io.program
    )?;
    Ok(())
}
