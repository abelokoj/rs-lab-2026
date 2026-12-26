//! `RuPDF` superset commands beyond `MuPDF`: `compare` and `validate`.

use std::fs;
use std::path::Path;

use rupdf::{
    CompareMode, CompareOptions, Conformance, Document, OpenOptions, PagePresence, PdfALevel,
    PdfUaLevel, TextChangeKind, compare_documents, validate_pdf_detailed,
};
use rupdf_codec::image::encode::png;
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult, EXIT_CHECK_FAILED, EXIT_OK};
use crate::output_fmt::{RunIo, apply_parsed_resource_dirs, pixmap_to_image_data};
use crate::pages::parse_page_ranges;

const COMPARE_SHORT: &str = "m:r:p:";
const COMPARE_LONG: &[LongFlag] = &[
    LongFlag::value("mode"),
    LongFlag::value("dpi"),
    LongFlag::value("tolerance"),
    LongFlag::value("min-cluster"),
    LongFlag::value("shift"),
    LongFlag::value("diff-dir"),
    LongFlag::switch("keep-whitespace"),
    LongFlag::value("password"),
    LongFlag::value("password-right"),
    LongFlag::value("pages"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

const VALIDATE_SHORT: &str = "p:";
const VALIDATE_LONG: &[LongFlag] = &[
    LongFlag::value("pdfa"),
    LongFlag::value("pdfua"),
    LongFlag::value("password"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs `rupdf compare`. Returns exit code `0` if equal, `3` if differences are found.
pub(crate) fn run_compare(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: COMPARE_SHORT,
        long: COMPARE_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help {
        writeln!(
            io.stdout,
            "Usage: {} compare [options] <left-file> <right-file> [pages...]\n\
             \n\
             Compare two documents by reading-order structured text and rendered pixels.\n\
             Exit codes: 0 = identical, 3 = differences found.\n\
             \n\
             Options:\n\
               -m / --mode <m>        both (default), text, visual\n\
               -r / --dpi <dpi>       Rasterization DPI (default 150)\n\
               --tolerance <0..255>   Max per-channel pixel diff treated as equal (default 16)\n\
               --min-cluster <N>      Min connected differing pixels (default 4)\n\
               --shift <0..4>         Max anti-aliasing pixel shift tolerance (default 1)\n\
               --diff-dir <dir>       Write diff-page-<N>.png images for differing pages\n\
               --keep-whitespace      Do not collapse whitespace runs in text comparison\n\
               -p / --password <pw>   Password for left (and right) document\n\
               --password-right <pw>  Separate password for right document\n\
               --pages <range>        Page range to compare\n\
               --json                 Emit JSON comparison report",
            io.program
        )?;
        return Ok(EXIT_OK);
    }

    if parsed.positionals().len() < 2 {
        return Err(CliError::usage(
            "compare requires two input documents (pass -h for help)",
        ));
    }

    let left_path = &parsed.positionals()[0];
    let right_path = &parsed.positionals()[1];
    let page_specs = &parsed.positionals()[2..];

    let left_pw = parsed.value('p').or_else(|| parsed.long_value("password"));
    let right_pw = parsed.long_value("password-right").or(left_pw);

    let mut left_open = OpenOptions::default();
    if let Some(pw) = left_pw {
        left_open = left_open.with_password(pw);
    }
    left_open = apply_parsed_resource_dirs(left_open, &parsed)?;
    let mut right_open = OpenOptions::default();
    if let Some(pw) = right_pw {
        right_open = right_open.with_password(pw);
    }
    right_open = apply_parsed_resource_dirs(right_open, &parsed)?;

    let left = Document::open_with(left_path, &left_open)?;
    let right = Document::open_with(right_path, &right_open)?;
    if left.needs_password() {
        return Err(CliError::runtime(format!(
            "left document {left_path:?} requires a password"
        )));
    }
    if right.needs_password() {
        return Err(CliError::runtime(format!(
            "right document {right_path:?} requires a password"
        )));
    }

    let mut opts = CompareOptions::default();
    if let Some(mode) = parsed.value('m').or_else(|| parsed.long_value("mode")) {
        opts.mode = match mode.to_ascii_lowercase().as_str() {
            "both" | "all" | "text+visual" => CompareMode::TextAndVisual,
            "text" | "text-only" => CompareMode::TextOnly,
            "visual" | "visual-only" | "pixel" | "pixels" => CompareMode::VisualOnly,
            _ => {
                return Err(CliError::usage(format!(
                    "invalid comparison mode {mode:?}; expected both, text, or visual"
                )));
            }
        };
    }
    if let Some(dpi) = parsed.value('r').or_else(|| parsed.long_value("dpi")) {
        opts.dpi = dpi
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 18.0)
            .ok_or_else(|| CliError::usage(format!("invalid DPI {dpi:?}")))?;
    }
    if let Some(tol) = parsed.long_value("tolerance") {
        opts.pixel_tolerance = tol
            .parse::<u8>()
            .map_err(|_| CliError::usage(format!("invalid --tolerance {tol:?} (0..255)")))?;
    }
    if let Some(cluster) = parsed.long_value("min-cluster") {
        opts.min_cluster_pixels = cluster
            .parse::<u32>()
            .map_err(|_| CliError::usage(format!("invalid --min-cluster {cluster:?}")))?;
    }
    if let Some(shift) = parsed.long_value("shift") {
        opts.shift_tolerance = shift
            .parse::<u8>()
            .map_err(|_| CliError::usage(format!("invalid --shift {shift:?}")))?;
    }
    if parsed.has_long("keep-whitespace") {
        opts.ignore_whitespace_runs = false;
    }

    let diff_dir = parsed.long_value("diff-dir");
    if diff_dir.is_some() {
        opts.generate_diff_images = true;
    }

    let left_pages = left.try_page_count(left.cancel_token())?;
    let right_pages = right.try_page_count(right.cancel_token())?;
    let max_pages = left_pages.max(right_pages);
    if !page_specs.is_empty() {
        opts.pages = Some(parse_page_ranges(page_specs, max_pages)?);
    } else if let Some(spec_str) = parsed.long_value("pages") {
        opts.pages = Some(parse_page_ranges(&[spec_str.to_owned()], max_pages)?);
    }

    let report = compare_documents(&left, &right, &opts)?;

    let mut saved_diffs: Vec<(usize, String)> = Vec::new();
    if let Some(dir) = diff_dir {
        let dir_path = Path::new(dir);
        fs::create_dir_all(dir_path)?;
        for entry in &report.pages {
            if let Some(visual) = &entry.visual
                && !visual.equal
                && let Some(pixmap) = &visual.diff_pixmap
            {
                let img = pixmap_to_image_data(pixmap)?;
                let encoded = png(&img)?;
                let out_path = dir_path.join(format!("diff-page-{}.png", entry.page + 1));
                fs::write(&out_path, encoded)?;
                saved_diffs.push((entry.page + 1, out_path.display().to_string()));
            }
        }
    }

    let equal = report.is_equal();
    let exit_code = if equal { EXIT_OK } else { EXIT_CHECK_FAILED };

    if json_mode {
        let pages_json: Vec<Value> = report
            .pages
            .iter()
            .map(|p| {
                let presence = match p.presence {
                    PagePresence::Both => "both",
                    PagePresence::OnlyLeft => "only-left",
                    PagePresence::OnlyRight => "only-right",
                };
                let text_json = p.text.as_ref().map(|t| {
                    let changes: Vec<Value> = t
                        .changes
                        .iter()
                        .map(|c| {
                            json!({
                                "kind": match c.kind {
                                    TextChangeKind::Added => "added",
                                    TextChangeKind::Removed => "removed",
                                },
                                "line_a": c.line_a,
                                "line_b": c.line_b,
                                "text": c.text,
                            })
                        })
                        .collect();
                    json!({
                        "equal": t.equal,
                        "lines_a": t.lines_a,
                        "lines_b": t.lines_b,
                        "added_lines": t.added_lines,
                        "removed_lines": t.removed_lines,
                        "changes": changes,
                    })
                });
                let visual_json = p.visual.as_ref().map(|v| {
                    let diff_file = saved_diffs
                        .iter()
                        .find(|(pg, _)| *pg == p.page + 1)
                        .map(|(_, path)| path.as_str());
                    json!({
                        "equal": v.equal,
                        "size_a": [v.size_a.0, v.size_a.1],
                        "size_b": [v.size_b.0, v.size_b.1],
                        "differing_pixels": v.differing_pixels,
                        "total_pixels": v.total_pixels,
                        "diff_ratio": v.diff_ratio,
                        "max_channel_diff": v.max_channel_diff,
                        "region_count": v.regions.len(),
                        "diff_image": diff_file,
                    })
                });
                json!({
                    "page": p.page + 1,
                    "equal": p.is_equal(),
                    "presence": presence,
                    "text": text_json,
                    "visual": visual_json,
                })
            })
            .collect();

        io.write_json(&json!({
            "command": "compare",
            "left": left_path,
            "right": right_path,
            "equal": equal,
            "page_count_left": report.page_count_a,
            "page_count_right": report.page_count_b,
            "differing_pages": report.differing_pages().iter().map(|p| p + 1).collect::<Vec<_>>(),
            "pages": pages_json,
        }))?;
    } else if equal {
        writeln!(
            io.stdout,
            "identical: {left_path} and {right_path} ({} pages)",
            report.page_count_a
        )?;
    } else {
        writeln!(
            io.stdout,
            "differences found between {left_path} ({} pages) and {right_path} ({} pages):",
            report.page_count_a, report.page_count_b
        )?;
        for entry in &report.pages {
            if entry.is_equal() {
                continue;
            }
            match entry.presence {
                PagePresence::OnlyLeft => {
                    writeln!(
                        io.stdout,
                        "  page {}: only in left document",
                        entry.page + 1
                    )?;
                }
                PagePresence::OnlyRight => {
                    writeln!(
                        io.stdout,
                        "  page {}: only in right document",
                        entry.page + 1
                    )?;
                }
                PagePresence::Both => {
                    writeln!(io.stdout, "  page {}:", entry.page + 1)?;
                    if let Some(t) = &entry.text
                        && !t.equal
                    {
                        writeln!(
                            io.stdout,
                            "    text: +{} / -{} lines",
                            t.added_lines, t.removed_lines
                        )?;
                        for change in t.changes.iter().take(10) {
                            let prefix = match change.kind {
                                TextChangeKind::Added => '+',
                                TextChangeKind::Removed => '-',
                            };
                            writeln!(io.stdout, "      {prefix} {}", change.text)?;
                        }
                    }
                    if let Some(v) = &entry.visual
                        && !v.equal
                    {
                        writeln!(
                            io.stdout,
                            "    visual: {} / {} pixels differ ({:.3}%, max channel diff {}, {} region(s))",
                            v.differing_pixels,
                            v.total_pixels,
                            v.diff_ratio * 100.0,
                            v.max_channel_diff,
                            v.regions.len()
                        )?;
                    }
                }
            }
        }
    }

    Ok(exit_code)
}

/// Runs `rupdf validate`. Returns exit code `0` if valid, `3` if violations are found.
pub(crate) fn run_validate(args: &[String], io: &mut RunIo<'_>) -> CliResult<u8> {
    let spec = FlagSpec {
        short: VALIDATE_SHORT,
        long: VALIDATE_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} validate [options] <file.pdf>\n\
             \n\
             Validate PDF structural syntax and optional PDF/A or PDF/UA conformance.\n\
             Exit codes: 0 = valid, 3 = violations found.\n\
             \n\
             Options:\n\
               --pdfa <level>  PDF/A profile: 1b, 2b, 2u, 3b, 4, 4f\n\
               --pdfua <level> PDF/UA profile: 1, 2\n\
               -p <password>   Password for encrypted PDF\n\
               --json          Emit JSON validation report",
            io.program
        )?;
        return Ok(EXIT_OK);
    }

    let input = &parsed.positionals()[0];
    let mut target = Conformance::default();
    if let Some(pdfa) = parsed.long_value("pdfa") {
        target.pdf_a = Some(match pdfa.trim().to_ascii_lowercase().as_str() {
            "1b" | "pdf/a-1b" | "a-1b" | "pdfa-1b" => PdfALevel::A1b,
            "2b" | "pdf/a-2b" | "a-2b" | "pdfa-2b" => PdfALevel::A2b,
            "2u" | "pdf/a-2u" | "a-2u" | "pdfa-2u" => PdfALevel::A2u,
            "3b" | "pdf/a-3b" | "a-3b" | "pdfa-3b" => PdfALevel::A3b,
            "4" | "pdf/a-4" | "a-4" | "pdfa-4" => PdfALevel::A4,
            "4f" | "pdf/a-4f" | "a-4f" | "pdfa-4f" => PdfALevel::A4f,
            _ => {
                return Err(CliError::usage(format!(
                    "unknown --pdfa profile {pdfa:?}; expected 1b, 2b, 2u, 3b, 4, or 4f"
                )));
            }
        });
    }
    if let Some(pdfua) = parsed.long_value("pdfua") {
        target.pdf_ua = Some(match pdfua.trim().to_ascii_lowercase().as_str() {
            "1" | "pdf/ua-1" | "ua-1" => PdfUaLevel::Ua1,
            "2" | "pdf/ua-2" | "ua-2" => PdfUaLevel::Ua2,
            _ => {
                return Err(CliError::usage(format!(
                    "unknown --pdfua profile {pdfua:?}; expected 1 or 2"
                )));
            }
        });
    }

    let mut open_opts = OpenOptions::default();
    if let Some(pw) = parsed.value('p').or_else(|| parsed.long_value("password")) {
        open_opts = open_opts.with_password(pw);
    }
    open_opts = apply_parsed_resource_dirs(open_opts, &parsed)?;
    let doc = Document::open_with(input, &open_opts)?;
    if doc.needs_password() {
        return Err(CliError::runtime(format!(
            "document {input:?} requires a password (pass -p)"
        )));
    }

    let report = validate_pdf_detailed(&doc, target)?;
    let valid = report.is_valid();
    let exit_code = if valid { EXIT_OK } else { EXIT_CHECK_FAILED };

    if json_mode {
        let violations: Vec<Value> = report
            .conformance
            .violations
            .iter()
            .map(|v| {
                json!({
                    "standard": v.standard,
                    "clause": v.clause,
                    "message": v.message,
                    "object": v.object.map(|id| format!("{} {} R", id.number, id.generation)),
                })
            })
            .collect();
        let syntax_problems: Vec<Value> = report
            .syntax
            .problems
            .iter()
            .map(|p| {
                json!({
                    "message": p.message,
                    "object": p.object.map(|id| format!("{} {} R", id.number, id.generation)),
                    "is_fixed": p.is_fixed,
                })
            })
            .collect();
        io.write_json(&json!({
            "command": "validate",
            "input": input,
            "valid": valid,
            "pdf_a": target.pdf_a.map(PdfALevel::label),
            "pdf_ua": target.pdf_ua.map(PdfUaLevel::label),
            "violation_count": violations.len(),
            "syntax_problem_count": syntax_problems.len(),
            "violations": violations,
            "syntax_problems": syntax_problems,
        }))?;
    } else if valid {
        writeln!(
            io.stdout,
            "valid: {input} ({})",
            report.conformance.conformance
        )?;
    } else {
        let profile_violations: Vec<_> = report
            .conformance
            .violations
            .iter()
            .filter(|v| v.standard != "PDF" || report.syntax.problems.is_empty())
            .collect();
        writeln!(
            io.stdout,
            "invalid: {input} ({}) -- {} syntax issue(s), {} conformance violation(s)",
            report.conformance.conformance,
            report.syntax.problems.len(),
            profile_violations.len()
        )?;
        if !report.syntax.problems.is_empty() {
            writeln!(
                io.stdout,
                "Syntax issues ({}):",
                report.syntax.problems.len()
            )?;
            for problem in &report.syntax.problems {
                let status = if problem.is_fixed {
                    " [repairable]"
                } else {
                    ""
                };
                match problem.object {
                    Some(id) => writeln!(
                        io.stdout,
                        "  - object {} {} R: {}{status}",
                        id.number, id.generation, problem.message
                    )?,
                    None => writeln!(io.stdout, "  - {}{status}", problem.message)?,
                }
            }
        }
        if !profile_violations.is_empty() {
            writeln!(
                io.stdout,
                "Conformance violations ({}):",
                profile_violations.len()
            )?;
            for violation in profile_violations {
                match violation.object {
                    Some(id) => writeln!(
                        io.stdout,
                        "  - [{} ({})] {} (object {} {} R)",
                        violation.standard,
                        violation.clause,
                        violation.message,
                        id.number,
                        id.generation
                    )?,
                    None => writeln!(
                        io.stdout,
                        "  - [{} ({})] {}",
                        violation.standard, violation.clause, violation.message
                    )?,
                }
            }
        }
    }

    Ok(exit_code)
}
