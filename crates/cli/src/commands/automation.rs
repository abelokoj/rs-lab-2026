//! Phase 18 automation commands and layout helpers: JSON job runner and shell completions (`E-29`),
//! PDF<->JSON / `QDF` / linearization-check / inline-image CLI (`E-23`..`E-27`), batch form
//! `multifill` (`E-30`), `RAG` chunks and `hOCR`/`ALTO`/`TSV`/`exact-HTML` export (`E-34`, `E-35`,
//! `E-42`, `E-45`), debug layout overlay rendering (`E-37`), and clip rectangle parsing (`E-38`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf::Document;
use rupdf_codec::image::encode::png;
use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, Matrix, Rect};
use rupdf_display::DisplayList;
use rupdf_output::{
    ChunkBoundary, ChunkOptions, ExactHtmlOptions, extract_rag_chunks, write_alto_v4,
    write_bbox_layout_xhtml, write_chunks_json, write_exact_html, write_hocr, write_tsv_words,
};
use rupdf_pdf::interactive::{
    FlattenMode, MultifillOptions, UnknownFieldPolicy, multifill_forms, parse_csv_records,
    parse_json_records,
};
use rupdf_pdf::syntax::write::{WriteOptions, save as save_pdf, write as write_pdf};
use rupdf_pdf::syntax::{File, OpenOptions};
use rupdf_pdf::writer::{
    JsonLayout, PdfJsonOptions, StreamJsonMode, check_linearization, externalize_inline_images,
    fix_qdf, json_to_pdf, pdf_to_json, update_from_json, write_qdf,
};
use rupdf_render::{AlphaChannel, Background, Depth, Pixmap, RenderOptions, Renderer, Samples};
use rupdf_stext::{
    BlockContent, RunningMarginConfig, StextOptions, TableStrategy, TextPage,
    detect_running_headers_footers, detect_tables_with_strategy, strip_running_headers_footers,
};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult, EXIT_CHECK_FAILED, EXIT_OK};
use crate::output_fmt::{
    OpenOptionFlags, RunIo, build_loader_options, build_open_options, pixmap_to_image_data,
    write_output_bytes,
};
use crate::pages::parse_page_ranges;

/// Every CLI subcommand included in generated shell completion scripts.
const ALL_SUBCOMMANDS: &[(&str, &str)] = &[
    (
        "draw",
        "Render document pages to images, raster, SVG, text, PDF, or OCR",
    ),
    ("convert", "Convert document between supported formats"),
    (
        "clean",
        "Rewrite, repair, garbage-collect, compress, linearize, or encrypt PDF",
    ),
    ("extract", "Extract embedded images and fonts from a PDF"),
    (
        "info",
        "Inspect document metadata, page boxes, fonts, and resources",
    ),
    ("pages", "Display page boxes, rotation, and user units"),
    ("poster", "Split large pages into a grid of poster tiles"),
    (
        "show",
        "Inspect internal PDF trailer, xref, pages, outline, or object paths",
    ),
    ("create", "Create a PDF from text markup directives"),
    ("merge", "Merge page ranges from multiple PDF files"),
    (
        "sign",
        "List, verify, clear, or apply PDF digital signatures",
    ),
    (
        "audit",
        "Report PDF object and resource byte-size breakdown",
    ),
    (
        "bake",
        "Flatten annotations and/or interactive form fields into page content",
    ),
    ("recolor", "Convert PDF page colorspaces"),
    (
        "trim",
        "Crop page boxes and physically remove clipped content",
    ),
    (
        "trace",
        "Dump deterministic XML display-list drawing events",
    ),
    (
        "grep",
        "Search text/regex across pages and multiple documents",
    ),
    (
        "cmapdump",
        "Compile Adobe CMap files into Rust or binary lookup tables",
    ),
    ("barcode", "Decode and encode 1D/2D barcode symbologies"),
    ("run", "Run sandboxed JavaScript document scripts"),
    (
        "compare",
        "Compare two documents by text and rendered pixels",
    ),
    (
        "validate",
        "Validate PDF structure and PDF/A or PDF/UA conformance",
    ),
    ("ocr", "Run optical character recognition on document pages"),
    ("form", "Import or export AcroForm fields in FDF or XFDF"),
    (
        "attach",
        "Manage embedded files, invoices, and PDF portfolios",
    ),
    (
        "json",
        "Convert PDF<->JSON, emit/fix QDF, check linearization, externalize inline images",
    ),
    (
        "multifill",
        "Batch-fill an AcroForm template from CSV or JSON records",
    ),
    (
        "chunks",
        "Extract RAG chunks, TSV, hOCR, ALTO v4, bbox-layout XHTML, or exact HTML",
    ),
    ("job", "Execute a JSON batch command pipeline"),
    (
        "completions",
        "Generate shell completion script for bash, zsh, fish, or powershell",
    ),
    (
        "debug-layout",
        "Render visual debug overlay of blocks, lines, words, and table cells",
    ),
];

// =========================================================================
// E-29: JSON Job Runner & Shell Completions
// =========================================================================

/// Executes a batch pipeline of `rupdf` CLI commands declared in a JSON job file at `job_path`
/// (`E-29`).
///
/// The job file must contain a JSON object with a `"steps"` (or `"jobs"`) array where each element
/// specifies either `{"command": "<subcmd>", "args": [...]}` or `{"args": ["<subcmd>", ...]}`.
/// Setting `"continue_on_error": true` runs remaining steps after a failure and returns the first
/// non-zero exit code.
///
/// # Errors
///
/// Returns [`CliError`] if the job file cannot be read or its JSON schema is invalid.
pub(crate) fn run_job_json(job_path: &str, io: &mut RunIo<'_>) -> CliResult<u8> {
    let raw = fs::read_to_string(job_path)
        .map_err(|err| CliError::runtime(format!("cannot read job file {job_path:?}: {err}")))?;
    let root: Value = serde_json::from_str(&raw)?;
    let obj = root
        .as_object()
        .ok_or_else(|| CliError::usage("job JSON root must be an object"))?;

    let continue_on_error = obj
        .get("continue_on_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let steps = obj
        .get("steps")
        .or_else(|| obj.get("jobs"))
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::usage("job JSON must contain a 'steps' (or 'jobs') array"))?;

    let mut results = Vec::with_capacity(steps.len());
    let mut first_error_code: Option<u8> = None;
    let mut succeeded = 0_usize;
    let mut failed = 0_usize;

    for (idx, step) in steps.iter().enumerate() {
        let step_obj = step
            .as_object()
            .ok_or_else(|| CliError::usage(format!("job step {idx} must be a JSON object")))?;
        let name = step_obj
            .get("name")
            .and_then(Value::as_str)
            .map_or_else(|| format!("step-{}", idx + 1), str::to_owned);

        let mut argv: Vec<String> = Vec::new();
        if let Some(cmd) = step_obj.get("command").and_then(Value::as_str) {
            argv.push(cmd.to_owned());
        }
        if let Some(arg_list) = step_obj.get("args").and_then(Value::as_array) {
            for a in arg_list {
                let s = a.as_str().ok_or_else(|| {
                    CliError::usage(format!("job step {name:?} has non-string argument"))
                })?;
                argv.push(s.to_owned());
            }
        }
        if argv.is_empty() {
            return Err(CliError::usage(format!(
                "job step {name:?} must specify 'command' and/or 'args'"
            )));
        }

        let mut step_out = Vec::new();
        let mut step_err = Vec::new();
        let code = {
            let mut step_io = RunIo::new(&mut step_out, &mut step_err, io.program.clone());
            crate::run_cli_with_io(&argv, &mut step_io)
        };
        let stdout_text = String::from_utf8_lossy(&step_out).into_owned();
        let stderr_text = String::from_utf8_lossy(&step_err).into_owned();

        if code == EXIT_OK {
            succeeded += 1;
        } else {
            failed += 1;
            if first_error_code.is_none() {
                first_error_code = Some(code);
            }
        }

        if !io.global_json {
            if !stdout_text.is_empty() {
                io.stdout.write_all(stdout_text.as_bytes())?;
            }
            if !stderr_text.is_empty() {
                io.stderr.write_all(stderr_text.as_bytes())?;
            }
        }

        results.push(json!({
            "name": name,
            "argv": argv,
            "exit_code": code,
            "stdout": stdout_text,
            "stderr": stderr_text,
        }));

        if code != EXIT_OK && !continue_on_error {
            break;
        }
    }

    let final_code = first_error_code.unwrap_or(EXIT_OK);
    if io.global_json {
        io.write_json(&json!({
            "command": "job",
            "job_file": job_path,
            "succeeded": succeeded,
            "failed": failed,
            "exit_code": final_code,
            "steps": results,
        }))?;
    }

    Ok(final_code)
}

/// CLI handler for `rupdf job <job.json>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags or unreadable job file.
pub(crate) fn run_job_cmd(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: "",
        long: &[],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    if parsed.json {
        io.global_json = true;
    }
    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} job [--json] <job.json>\n\
             \n\
             Run a batch pipeline of CLI commands declared in a JSON job file.",
            io.program
        )?;
        return Ok(EXIT_OK);
    }
    run_job_json(&parsed.positionals()[0], io)
}

/// Generates a shell completion script for `bash`, `zsh`, `fish`, or `powershell` covering every
/// subcommand of `program` (`E-29`).
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `shell` is not one of `bash`, `zsh`, `fish`, or `powershell`.
pub(crate) fn generate_shell_completion(shell: &str, program: &str) -> CliResult<String> {
    let prog = if program.trim().is_empty() {
        "rupdf"
    } else {
        program.trim()
    };
    let func_ident: String = prog
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let names_space: String = ALL_SUBCOMMANDS
        .iter()
        .map(|(cmd, _)| *cmd)
        .collect::<Vec<_>>()
        .join(" ");

    match shell.trim().to_ascii_lowercase().as_str() {
        "bash" => Ok(format!(
            "# bash completion for {prog}\n\
             _{func_ident}_completions() {{\n\
               local cur prev cmds\n\
               COMPREPLY=()\n\
               cur=\"${{COMP_WORDS[COMP_CWORD]}}\"\n\
               prev=\"${{COMP_WORDS[COMP_CWORD-1]}}\"\n\
               cmds=\"{names_space}\"\n\
               if [[ $COMP_CWORD -eq 1 ]]; then\n\
                 COMPREPLY=( $(compgen -W \"$cmds --json --help --version\" -- \"$cur\") )\n\
                 return 0\n\
               fi\n\
               COMPREPLY=( $(compgen -f -- \"$cur\") )\n\
             }}\n\
             complete -F _{func_ident}_completions {prog}\n"
        )),
        "zsh" => {
            let mut entries = String::new();
            for (cmd, desc) in ALL_SUBCOMMANDS {
                let escaped = desc.replace('\'', "'\\''");
                entries.push_str(&format!("    '{cmd}:{escaped}'\n"));
            }
            Ok(format!(
                "#compdef {prog}\n\
                 _{func_ident}() {{\n\
                   local -a commands\n\
                   commands=(\n\
                 {entries}\
                   )\n\
                   _arguments -C \\\n\
                     '--json[Emit machine-readable JSON output]' \\\n\
                     '--help[Display usage information]' \\\n\
                     '1:command:->cmd' \\\n\
                     '*::arg:->args'\n\
                   case $state in\n\
                     cmd) _describe 'command' commands ;;\n\
                     args) _files ;;\n\
                   esac\n\
                 }}\n\
                 _{func_ident} \"$@\"\n"
            ))
        }
        "fish" => {
            let mut script = format!("# fish completion for {prog}\n");
            for (cmd, desc) in ALL_SUBCOMMANDS {
                let escaped = desc.replace('\'', "\\'");
                script.push_str(&format!(
                    "complete -c {prog} -f -n \"__fish_use_subcommand\" -a \"{cmd}\" -d '{escaped}'\n"
                ));
            }
            script.push_str(&format!(
                "complete -c {prog} -l json -d 'Emit machine-readable JSON output'\n"
            ));
            Ok(script)
        }
        "powershell" | "pwsh" => {
            let mut items = String::new();
            for (cmd, desc) in ALL_SUBCOMMANDS {
                let escaped = desc.replace('\'', "''");
                items.push_str(&format!(
                    "    [System.Management.Automation.CompletionResult]::new('{cmd}', '{cmd}', 'ParameterValue', '{escaped}')\n"
                ));
            }
            Ok(format!(
                "# PowerShell completion for {prog}\n\
                 Register-ArgumentCompleter -Native -CommandName '{prog}' -ScriptBlock {{\n\
                   param($wordToComplete, $commandAst, $cursorPosition)\n\
                   $commands = @(\n\
                 {items}\
                   )\n\
                   $commands | Where-Object {{ $_.CompletionText -like \"$wordToComplete*\" }}\n\
                 }}\n"
            ))
        }
        other => Err(CliError::usage(format!(
            "unsupported shell {other:?}; expected bash, zsh, fish, or powershell"
        ))),
    }
}

/// CLI handler for `rupdf completions <bash|zsh|fish|powershell>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid shell name or I/O error.
pub(crate) fn run_completions_cmd(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: "o:",
        long: &[LongFlag::value("program")],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} completions [-o <file>] [--program <name>] <bash|zsh|fish|powershell>",
            io.program
        )?;
        return Ok(EXIT_OK);
    }
    let prog = parsed.long_value("program").unwrap_or(&io.program);
    let script = generate_shell_completion(&parsed.positionals()[0], prog)?;
    write_output_bytes(io, parsed.value('o'), script.as_bytes())?;
    Ok(EXIT_OK)
}

// =========================================================================
// E-23..E-27: `rupdf json` Subcommand
// =========================================================================

/// Runs `rupdf json` supporting `pdf->json`, `json->pdf`, `--update-from-json`, `--qdf`,
/// `--fix-qdf`, `--check-linearization`, and `--externalize-inline-images`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable input, or write failures.
pub(crate) fn run_json_cmd(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: "p:o:",
        long: &[
            LongFlag::switch("to-json"),
            LongFlag::switch("from-json"),
            LongFlag::value("update-from-json"),
            LongFlag::switch("qdf"),
            LongFlag::switch("fix-qdf"),
            LongFlag::switch("check-linearization"),
            LongFlag::switch("externalize-inline-images"),
            LongFlag::switch("decoded"),
            LongFlag::switch("compact"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} json [options] <input> [output]\n\
             \n\
             Modes:\n\
               --to-json                    Convert PDF to lossless JSON (default)\n\
               --from-json                  Reconstruct PDF from lossless JSON\n\
               --update-from-json <patch>   Patch PDF objects/trailer from JSON file\n\
               --qdf                        Emit human-editable QDF PDF\n\
               --fix-qdf                    Repair stream lengths and xref after QDF edit\n\
               --check-linearization        Verify ISO 32000-2 Annex F linearization (exit 3 if invalid)\n\
               --externalize-inline-images  Convert BI..ID..EI inline images to XObject streams\n\
             \n\
             Options:\n\
               -p <password>                Password for encrypted PDFs\n\
               -o <path>                    Output file path (defaults to stdout for text/JSON)\n\
               --decoded                    Decode general compression filters in JSON output\n\
               --compact                    Emit compact single-line JSON",
            io.program
        )?;
        return Ok(EXIT_OK);
    }

    let input_path = &parsed.positionals()[0];
    let output_path = parsed
        .value('o')
        .or_else(|| parsed.positionals().get(1).map(String::as_str));

    if parsed.has_long("from-json") {
        let json_text = fs::read_to_string(input_path)?;
        let restored = json_to_pdf(&json_text)?;
        let out_dest = output_path.unwrap_or("out.pdf");
        save_pdf(&restored, out_dest, &WriteOptions::default())?;
        if json_mode {
            io.write_json(&json!({
                "command": "json",
                "mode": "from-json",
                "output": out_dest,
                "pages": restored.page_count(),
                "objects": restored.object_ids().len(),
            }))?;
        }
        return Ok(EXIT_OK);
    }

    if parsed.has_long("fix-qdf") {
        let edited = fs::read(input_path)?;
        let fixed = fix_qdf(&edited)?;
        write_output_bytes(io, output_path, &fixed)?;
        return Ok(EXIT_OK);
    }

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let open_opts = OpenOptions {
        password: parsed.value('p').map(str::to_owned),
        ..OpenOptions::default()
    };
    let file = File::open(raw, &open_opts)?;

    if parsed.has_long("check-linearization") {
        let report = check_linearization(&file);
        if json_mode {
            io.write_json(&json!({
                "command": "json",
                "mode": "check-linearization",
                "is_linearized": report.is_linearized,
                "is_valid": report.is_valid,
                "version": report.version,
                "declared_length": report.declared_length,
                "actual_length": report.actual_length,
                "hint_offset": report.hint_offset,
                "hint_length": report.hint_length,
                "first_page_object": report.first_page_object,
                "first_page_end": report.first_page_end,
                "declared_page_count": report.declared_page_count,
                "actual_page_count": report.actual_page_count,
                "main_xref_offset": report.main_xref_offset,
                "issues": report.issues,
            }))?;
        } else if report.is_valid {
            writeln!(
                io.stdout,
                "linearized: valid ({} pages, {} bytes)",
                report.actual_page_count, report.actual_length
            )?;
        } else {
            writeln!(
                io.stdout,
                "linearized: {} ({} issue(s))",
                if report.is_linearized {
                    "invalid"
                } else {
                    "no"
                },
                report.issues.len()
            )?;
            for issue in &report.issues {
                writeln!(io.stdout, "  - {issue}")?;
            }
        }
        return Ok(if report.is_valid {
            EXIT_OK
        } else {
            EXIT_CHECK_FAILED
        });
    }

    if parsed.has_long("qdf") {
        let qdf_bytes = write_qdf(&file)?;
        write_output_bytes(io, output_path, &qdf_bytes)?;
        return Ok(EXIT_OK);
    }

    if let Some(patch_path) = parsed.long_value("update-from-json") {
        let patch_text = fs::read_to_string(patch_path)?;
        let updated = update_from_json(&file, &patch_text)?;
        let out_dest = output_path.unwrap_or("out.pdf");
        save_pdf(&updated, out_dest, &WriteOptions::default())?;
        if json_mode {
            io.write_json(&json!({
                "command": "json",
                "mode": "update-from-json",
                "output": out_dest,
                "objects": updated.object_ids().len(),
            }))?;
        }
        return Ok(EXIT_OK);
    }

    if parsed.has_long("externalize-inline-images") {
        let (updated, count) = externalize_inline_images(&file)?;
        let out_dest = output_path.unwrap_or("out.pdf");
        save_pdf(&updated, out_dest, &WriteOptions::default())?;
        if json_mode {
            io.write_json(&json!({
                "command": "json",
                "mode": "externalize-inline-images",
                "output": out_dest,
                "externalized": count,
            }))?;
        } else {
            writeln!(
                io.stdout,
                "externalized {count} inline image(s) -> {out_dest}"
            )?;
        }
        return Ok(EXIT_OK);
    }

    // Default: `--to-json`
    let mut opts = PdfJsonOptions::default();
    opts.stream_mode = if parsed.has_long("decoded") {
        StreamJsonMode::Decoded
    } else {
        StreamJsonMode::Raw
    };
    opts.layout = if parsed.has_long("compact") {
        JsonLayout::Compact
    } else {
        JsonLayout::Pretty
    };
    let json_str = pdf_to_json(&file, &opts)?;
    write_output_bytes(io, output_path, json_str.as_bytes())?;
    Ok(EXIT_OK)
}

// =========================================================================
// E-30: `rupdf multifill` Subcommand
// =========================================================================

/// Runs `rupdf multifill` to batch-fill an `AcroForm` template PDF from `CSV` or `JSON` records.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, malformed CSV/JSON records, form validation errors, or
/// write failures.
pub(crate) fn run_multifill_cmd(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: "p:d:o:F:",
        long: &[
            LongFlag::value("data"),
            LongFlag::value("format"),
            LongFlag::switch("flatten"),
            LongFlag::switch("flatten-all"),
            LongFlag::switch("strict"),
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
            "Usage: {} multifill [options] -d <records.csv|json> -o <out-%d.pdf> <template.pdf>\n\
             \n\
             Options:\n\
               -d / --data <path>    CSV or JSON record file\n\
               -F / --format <fmt>   Force input format (csv or json)\n\
               -o <pattern>          Output file pattern (supports %d) or directory\n\
               --flatten             Flatten filled form widgets into page contents\n\
               --flatten-all         Flatten both forms and annotations\n\
               --strict              Fail if a record references an unknown field name\n\
               -p <password>         Password for encrypted template PDF",
            io.program
        )?;
        return Ok(EXIT_OK);
    }

    let template_path = &parsed.positionals()[0];
    let data_path = parsed
        .value('d')
        .or_else(|| parsed.long_value("data"))
        .or_else(|| parsed.positionals().get(1).map(String::as_str))
        .ok_or_else(|| CliError::usage("multifill requires -d <records.csv|json>"))?;
    let out_pattern = parsed.value('o').unwrap_or("filled-%d.pdf");

    let raw_template: Arc<[u8]> = fs::read(template_path)?.into();
    let template = File::open(
        raw_template,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;

    let raw_data = fs::read_to_string(data_path)?;
    let fmt = parsed
        .value('F')
        .or_else(|| parsed.long_value("format"))
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| {
            if Path::new(data_path)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            {
                "json".to_owned()
            } else {
                "csv".to_owned()
            }
        });

    let records = match fmt.as_str() {
        "csv" => parse_csv_records(&raw_data)?,
        "json" => parse_json_records(&raw_data)?,
        other => {
            return Err(CliError::usage(format!(
                "unsupported multifill data format {other:?}; expected csv or json"
            )));
        }
    };

    let mut options = MultifillOptions::default();
    options.flatten = if parsed.has_long("flatten-all") {
        FlattenMode::FlattenAll
    } else if parsed.has_long("flatten") {
        FlattenMode::FlattenForms
    } else {
        FlattenMode::KeepEditable
    };
    options.unknown_fields = if parsed.has_long("strict") {
        UnknownFieldPolicy::Error
    } else {
        UnknownFieldPolicy::Ignore
    };
    options.loader = build_loader_options(&parsed)?;

    let filled_files = multifill_forms(&template, &records, &options)?;
    let mut written_paths = Vec::with_capacity(filled_files.len());

    for (idx, filled) in filled_files.iter().enumerate() {
        let dest = format_multifill_output_path(out_pattern, idx + 1);
        let bytes = write_pdf(filled, &WriteOptions::default())?;
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, bytes)?;
        written_paths.push(dest.to_string_lossy().into_owned());
    }

    if json_mode {
        io.write_json(&json!({
            "command": "multifill",
            "template": template_path,
            "records": records.len(),
            "outputs": written_paths,
        }))?;
    } else {
        writeln!(
            io.stdout,
            "filled {} record(s) from {data_path}",
            written_paths.len()
        )?;
    }

    Ok(EXIT_OK)
}

fn format_multifill_output_path(pattern: &str, index: usize) -> PathBuf {
    if pattern.contains("%d") {
        PathBuf::from(pattern.replace("%d", &index.to_string()))
    } else if pattern.contains("%03d") {
        PathBuf::from(pattern.replace("%03d", &format!("{index:03}")))
    } else if pattern.contains("%04d") {
        PathBuf::from(pattern.replace("%04d", &format!("{index:04}")))
    } else {
        let path = Path::new(pattern);
        if path.is_dir() || pattern.ends_with(['/', '\\']) {
            path.join(format!("record-{index}.pdf"))
        } else if index == 1 {
            path.to_path_buf()
        } else {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("filled");
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("pdf");
            path.with_file_name(format!("{stem}-{index}.{ext}"))
        }
    }
}

// =========================================================================
// E-34, E-35, E-42, E-43, E-45: `rupdf chunks` Subcommand
// =========================================================================

/// Runs `rupdf chunks` to extract `RAG` chunks (`JSON`) or structured `TSV` / `hOCR` / `ALTO` v4 /
/// `-bbox-layout` `XHTML` / exact-layout `HTML`, with optional `--clip` and `--strip-headers`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, unreadable document, or write failure.
pub(crate) fn run_chunks_cmd(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: "p:o:F:",
        long: &[
            LongFlag::value("format"),
            LongFlag::value("max-tokens"),
            LongFlag::value("overlap"),
            LongFlag::switch("fixed-size"),
            LongFlag::switch("strip-headers"),
            LongFlag::value("clip"),
            LongFlag::value("font-dir"),
            LongFlag::value("cmap-dir"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} chunks [options] <document> [pages...]\n\
             \n\
             Options:\n\
               -F / --format <fmt>   json (RAG chunks, default), tsv, bbox-layout, hocr, alto, exact-html\n\
               --max-tokens <N>      Max estimated tokens per RAG chunk (default 512)\n\
               --overlap <N>         Overlap tokens between consecutive chunks (default 64)\n\
               --fixed-size          Pack chunks strictly by token count rather than heading boundaries\n\
               --strip-headers       Detect and strip running headers and footers across pages\n\
               --clip <x0,y0,x1,y1>  Restrict extraction to rectangle in points\n\
               -o <path>             Write output to file (defaults to stdout)\n\
               -p <password>         Password for encrypted documents",
            io.program
        )?;
        return Ok(EXIT_OK);
    }

    let input_path = &parsed.positionals()[0];
    let page_specs = &parsed.positionals()[1..];

    let open_opts = build_open_options(&OpenOptionFlags {
        password: parsed.value('p'),
        font_dirs: parsed.long_values("font-dir"),
        cmap_dirs: parsed.long_values("cmap-dir"),
        ..OpenOptionFlags::default()
    })?;
    let doc = Document::open_with(input_path, &open_opts)?;
    if doc.needs_password() {
        return Err(CliError::runtime(
            "document is encrypted; provide password with -p <password>",
        ));
    }

    let total_pages = doc.try_page_count(doc.cancel_token())?;
    let selected = parse_page_ranges(page_specs, total_pages)?;

    let mut stext_opts = StextOptions::semantic();
    if let Some(clip_spec) = parsed.long_value("clip") {
        stext_opts.clip_rect = Some(parse_clip_rect(clip_spec)?);
    }

    let cancel = CancelToken::new();
    let mut text_pages = Vec::with_capacity(selected.len());
    for page_idx in selected {
        text_pages.push(doc.page(page_idx)?.text_with(&stext_opts, &cancel)?);
    }

    if parsed.has_long("strip-headers") && text_pages.len() >= 2 {
        let margins = detect_running_headers_footers(&text_pages, &RunningMarginConfig::default());
        text_pages = text_pages
            .iter()
            .map(|p| strip_running_headers_footers(p, &margins))
            .collect();
    }

    let format = parsed
        .value('F')
        .or_else(|| parsed.long_value("format"))
        .unwrap_or("json")
        .trim()
        .to_ascii_lowercase();

    let mut out_bytes = Vec::new();
    match format.as_str() {
        "json" | "chunks" | "rag" => {
            let max_tokens = match parsed.long_value("max-tokens") {
                Some(raw) => raw
                    .parse::<usize>()
                    .map_err(|_| CliError::usage(format!("invalid --max-tokens {raw:?}")))?,
                None => 512,
            };
            let overlap_tokens = match parsed.long_value("overlap") {
                Some(raw) => raw
                    .parse::<usize>()
                    .map_err(|_| CliError::usage(format!("invalid --overlap {raw:?}")))?,
                None => 64,
            };
            let mut chunk_opts = ChunkOptions::default();
            chunk_opts.max_tokens = max_tokens;
            chunk_opts.overlap_tokens = overlap_tokens;
            chunk_opts.boundary = if parsed.has_long("fixed-size") {
                ChunkBoundary::FixedSize
            } else {
                ChunkBoundary::HeadingAware
            };
            let chunks = extract_rag_chunks(&text_pages, &chunk_opts);
            write_chunks_json(&chunks, &mut out_bytes)?;
        }
        "tsv" => write_tsv_words(&text_pages, &mut out_bytes)?,
        "bbox-layout" | "bbox" | "xhtml-bbox" => {
            write_bbox_layout_xhtml(&text_pages, &mut out_bytes)?;
        }
        "hocr" => write_hocr(&text_pages, &mut out_bytes)?,
        "alto" | "alto-v4" => write_alto_v4(&text_pages, &mut out_bytes)?,
        "exact-html" | "exact_html" => {
            write_exact_html(&text_pages, &ExactHtmlOptions::default(), &mut out_bytes)?;
        }
        other => {
            return Err(CliError::usage(format!(
                "unknown chunks format {other:?}; expected json, tsv, bbox-layout, hocr, alto, or exact-html"
            )));
        }
    }

    write_output_bytes(io, parsed.value('o'), &out_bytes)?;
    Ok(EXIT_OK)
}

// =========================================================================
// E-37: Visual Debug Layout Overlay Rendering
// =========================================================================

/// Renders `list` at `dpi` and draws color-coded diagnostic bounding boxes over the resulting
/// [`Pixmap`] (`E-37`):
/// - Text blocks in blue (`#1e78e6`)
/// - Lines in green (`#1eaf55`)
/// - Words in amber/orange (`#f08c14`)
/// - Scored table cells and outer table frames in crimson (`#d7236e`)
///
/// # Errors
///
/// Returns [`CliError`] if rendering or pixmap reconstruction fails.
pub(crate) fn render_debug_layout_overlay(
    list: &DisplayList,
    page: &TextPage,
    dpi: f32,
) -> Result<Pixmap, CliError> {
    let eff_dpi = if dpi.is_finite() && dpi > 0.0 {
        dpi
    } else {
        72.0
    };
    let scale = eff_dpi / 72.0;

    let mut render_opts = RenderOptions::default();
    render_opts.transform = Matrix::scale(scale, scale);
    render_opts.space = ColorSpace::device_rgb();
    render_opts.depth = Depth::Eight;
    render_opts.alpha = AlphaChannel::None;
    render_opts.background = Background::Paper;
    render_opts.resolution = (eff_dpi, eff_dpi);

    let pixmap = Renderer::new(render_opts).render(list)?;
    let area = pixmap.area();
    let format = pixmap.format().clone();
    let stride = pixmap.stride();
    let channels = pixmap.channels();
    let resolution = pixmap.resolution();

    let Samples::Eight(mut pixels) = pixmap.into_samples() else {
        return Err(CliError::runtime(
            "debug layout overlay expected 8-bit RGB pixmap",
        ));
    };

    let mut canvas = OverlayCanvas {
        pixels: &mut pixels,
        width: area.width() as i32,
        height: area.height() as i32,
        stride,
        channels,
        origin_x: area.x0,
        origin_y: area.y0,
        scale,
    };

    // 1. Blocks (blue, 1px).
    for block in page.all_blocks() {
        if matches!(block.content, BlockContent::Text(_)) {
            canvas.stroke_rect(block.bbox, [30, 120, 230], 1, 200);
        }
    }

    // 2. Lines (green, 1px) and words (orange, 1px).
    for line in page.lines() {
        canvas.stroke_rect(line.bbox, [30, 175, 85], 1, 190);
        for word_range in page.words(line) {
            let mut wbox = Rect::INVALID;
            for ch in page
                .chars()
                .get(word_range.start as usize..word_range.end as usize)
                .unwrap_or_default()
            {
                wbox = wbox.enclose(ch.quad.bounds());
            }
            if wbox.is_valid() {
                canvas.stroke_rect(wbox, [240, 140, 20], 1, 180);
            }
        }
    }

    // 3. Scored tables (crimson cells 1px + 2px outer frame).
    for scored in detect_tables_with_strategy(page, TableStrategy::Auto) {
        let mut table_box = Rect::INVALID;
        for cell in &scored.table.cells {
            table_box = table_box.enclose(cell.bbox);
            canvas.stroke_rect(cell.bbox, [215, 35, 110], 1, 210);
        }
        if table_box.is_valid() {
            canvas.stroke_rect(table_box, [180, 15, 85], 2, 235);
        }
    }

    let mut out = Pixmap::from_samples(area, format, stride, Samples::Eight(pixels))?;
    out.set_resolution(resolution);
    Ok(out)
}

/// CLI handler for `rupdf debug-layout [-r dpi] [-o out.png] <document> [page]`.
///
/// # Errors
///
/// Returns [`CliError`] if the document cannot be opened, rendered, or written.
pub(crate) fn run_debug_layout_cmd(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: "p:r:o:",
        long: &[LongFlag::value("font-dir"), LongFlag::value("cmap-dir")],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} debug-layout [-r <dpi>] [-p <pw>] -o <out.png> <document> [page]",
            io.program
        )?;
        return Ok(EXIT_OK);
    }

    let input_path = &parsed.positionals()[0];
    let dpi = parsed.parse_f32('r')?.unwrap_or(144.0);
    let open_opts = build_open_options(&OpenOptionFlags {
        password: parsed.value('p'),
        font_dirs: parsed.long_values("font-dir"),
        cmap_dirs: parsed.long_values("cmap-dir"),
        ..OpenOptionFlags::default()
    })?;
    let doc = Document::open_with(input_path, &open_opts)?;
    let page_count = doc.try_page_count(doc.cancel_token())?;
    let page_index = match parsed.positionals().get(1) {
        Some(spec_str) => parse_page_ranges(std::slice::from_ref(spec_str), page_count)?
            .into_iter()
            .next()
            .unwrap_or(0),
        None => 0,
    };

    let page = doc.page(page_index)?;
    let list = page.display_list()?;
    let stext = TextPage::from_display_list(&list, &StextOptions::semantic(), &CancelToken::new())?;
    let overlaid = render_debug_layout_overlay(&list, &stext, dpi)?;
    let img = pixmap_to_image_data(&overlaid)?;
    let png_bytes = png(&img)?;
    write_output_bytes(io, parsed.value('o'), &png_bytes)?;
    Ok(EXIT_OK)
}

struct OverlayCanvas<'a> {
    pixels: &'a mut [u8],
    width: i32,
    height: i32,
    stride: usize,
    channels: usize,
    origin_x: i32,
    origin_y: i32,
    scale: f32,
}

impl OverlayCanvas<'_> {
    fn stroke_rect(&mut self, rect: Rect, rgb: [u8; 3], thickness: i32, alpha: u8) {
        if !rect.is_valid() || self.channels < 3 {
            return;
        }
        let x0 = (rect.x0 * self.scale).floor() as i32 - self.origin_x;
        let y0 = (rect.y0 * self.scale).floor() as i32 - self.origin_y;
        let x1 = (rect.x1 * self.scale).ceil() as i32 - self.origin_x;
        let y1 = (rect.y1 * self.scale).ceil() as i32 - self.origin_y;
        if x1 <= x0 || y1 <= y0 {
            return;
        }

        let t = thickness.max(1);
        for d in 0..t {
            self.draw_hline(x0, x1, y0 + d, rgb, alpha);
            self.draw_hline(x0, x1, y1 - 1 - d, rgb, alpha);
            self.draw_vline(x0 + d, y0, y1, rgb, alpha);
            self.draw_vline(x1 - 1 - d, y0, y1, rgb, alpha);
        }
    }

    fn draw_hline(&mut self, x0: i32, x1: i32, y: i32, rgb: [u8; 3], alpha: u8) {
        if y < 0 || y >= self.height {
            return;
        }
        let start = x0.max(0);
        let end = x1.min(self.width);
        for x in start..end {
            self.blend_pixel(x, y, rgb, alpha);
        }
    }

    fn draw_vline(&mut self, x: i32, y0: i32, y1: i32, rgb: [u8; 3], alpha: u8) {
        if x < 0 || x >= self.width {
            return;
        }
        let start = y0.max(0);
        let end = y1.min(self.height);
        for y in start..end {
            self.blend_pixel(x, y, rgb, alpha);
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: u8) {
        let offset = (y as usize) * self.stride + (x as usize) * self.channels;
        if offset + 3 > self.pixels.len() {
            return;
        }
        let a = u16::from(alpha);
        let inv = 255 - a;
        for c in 0..3 {
            let dst = u16::from(self.pixels[offset + c]);
            let src = u16::from(rgb[c]);
            self.pixels[offset + c] = ((src * a + dst * inv + 127) / 255) as u8;
        }
    }
}

// =========================================================================
// E-38: Clip Rectangle Parser (`-O clip=x0,y0,x1,y1`)
// =========================================================================

/// Parses a comma-separated rectangle `x0,y0,x1,y1` (in points) for `-O clip=` or `--clip`
/// (`E-38`).
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `spec` does not contain exactly four finite numbers defining a
/// non-empty rectangle.
pub(crate) fn parse_clip_rect(spec: &str) -> CliResult<Rect> {
    let parts: Vec<&str> = spec.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(CliError::usage(format!(
            "invalid clip rectangle {spec:?}; expected x0,y0,x1,y1"
        )));
    }
    let mut nums = [0.0_f32; 4];
    for (idx, part) in parts.iter().enumerate() {
        let val: f32 = part.parse().map_err(|_| {
            CliError::usage(format!(
                "invalid number {part:?} in clip rectangle {spec:?}"
            ))
        })?;
        if !val.is_finite() {
            return Err(CliError::usage(format!(
                "non-finite number {part:?} in clip rectangle {spec:?}"
            )));
        }
        nums[idx] = val;
    }
    let rect = Rect::new(nums[0], nums[1], nums[2], nums[3]);
    if rect.is_empty() {
        return Err(CliError::usage(format!(
            "clip rectangle {spec:?} must have non-zero width and height"
        )));
    }
    Ok(rect)
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rupdf_core::Path as CorePath;
    use rupdf_display::{Event, FillRule, Paint};

    use super::*;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "rupdf_automation_test_{label}_{}_{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn parses_valid_and_rejects_invalid_clip_rects() {
        assert_eq!(
            parse_clip_rect("10, 20, 300, 400").expect("parses"),
            Rect::new(10.0, 20.0, 300.0, 400.0)
        );
        assert!(parse_clip_rect("10,20,30").is_err());
        assert!(parse_clip_rect("10,20,10,40").is_err());
        assert!(parse_clip_rect("NaN,0,10,10").is_err());
    }

    #[test]
    fn generates_completions_for_all_four_shells() {
        for shell in ["bash", "zsh", "fish", "powershell"] {
            let script = generate_shell_completion(shell, "rupdf").expect("completion");
            assert!(script.contains("draw"), "{shell} missing draw");
            assert!(script.contains("multifill"), "{shell} missing multifill");
            assert!(script.contains("chunks"), "{shell} missing chunks");
            assert!(script.contains("json"), "{shell} missing json");
        }
        assert!(generate_shell_completion("csh", "rupdf").is_err());
    }

    #[test]
    fn job_json_executes_multi_step_pipeline() {
        let dir = temp_dir("job");
        let job_path = dir.join("pipeline.json");
        fs::write(
            &job_path,
            r#"{
                "steps": [
                    { "name": "ver", "command": "version", "args": ["--json"] }
                ]
            }"#,
        )
        .expect("writes job");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = {
            let mut io = RunIo::new(&mut out, &mut err, "rupdf");
            io.global_json = true;
            run_job_json(&job_path.to_string_lossy(), &mut io).expect("runs job")
        };
        assert_eq!(code, EXIT_OK);
        let parsed: Value = serde_json::from_slice(&out).expect("json report");
        assert_eq!(parsed["succeeded"], 1);
        assert_eq!(parsed["failed"], 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_layout_overlay_draws_boxes_over_rendered_page() {
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 120.0, 80.0));
        let mut path = CorePath::new();
        path.rect(Rect::new(10.0, 10.0, 50.0, 30.0));
        builder.push(Event::FillPath {
            path: Arc::new(path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.8),
        });
        let list = builder.finish();
        let stext =
            TextPage::from_display_list(&list, &StextOptions::semantic(), &CancelToken::new())
                .expect("stext");
        let pm = render_debug_layout_overlay(&list, &stext, 72.0).expect("overlay");
        assert_eq!((pm.width(), pm.height()), (120, 80));
        assert!(pm.pixel(20, 20).is_some());
    }
}
