//! Phase 19 & 20 CLI commands and pre-press helpers:
//!
//! - `redact`: search, regex, `PII`, and rectangle redaction with `--preview` (`E-62`).
//! - `pdfa-convert`: `PDF/A` (`1b`/`1a`/`2b`/`2u`/`2a`/`3b`/`3u`/`3a`/`4`/`4e`/`4f`) archival
//!   conversion (`E-46`).
//! - `tag`: structure tree inspection (`--dump`), heuristic auto-tagging (`--auto`), and tag
//!   attribute editing (`--set-alt`, `--set-role`) (`E-50`, `E-51`).
//! - [`export_separations`]: `CMYK` + spot-plate `PNG` separation export for `draw --separations`
//!   (`E-65`).
//! - [`compute_ink_report`]: per-page `CMYK` ink coverage report for `info --ink` (`E-66`).
//! - [`run_recolor_profile`]: `ICC` output-profile recoloring for `recolor --profile <icc>`
//!   (`E-68`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf_codec::image::encode::png;
use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_color::{ColorSpace, SeparationBehavior, Separations};
use rupdf_core::{CancelToken, Rect};
use rupdf_display::{PageOptions, PagedDocument};
use rupdf_pdf::PdfDocument;
use rupdf_pdf::content::page_usage;
use rupdf_pdf::interactive::{
    AutoTagOptions, TagEditor, TagNodeId, TagOverwritePolicy, auto_tag_pdf,
};
use rupdf_pdf::protect::{
    ActionPolicy, ExtendedPdfAProfile, IccRecolorOptions, InkCoverage, PdfAConvertOptions,
    PiiPattern, RedactOptions, RedactOverlay, RedactionArea, RedactionPreviewMatch, RedactionQuery,
    convert_to_pdfa, page_ink_coverage, preview_redaction_matches, recolor_to_icc_profile, redact,
};
use rupdf_pdf::resource::Loader;
use rupdf_pdf::syntax::write::{WriteOptions, save};
use rupdf_pdf::syntax::{File, OpenOptions};
use rupdf_render::{AlphaChannel, Background, Depth, RenderOptions, Renderer, Samples};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, build_loader_options};

const PROCESS_PLATES: [&str; 4] = ["Cyan", "Magenta", "Yellow", "Black"];

// =========================================================================
// redact (E-62)
// =========================================================================

/// Runs the `redact` subcommand supporting literal text, regex, built-in `PII` patterns,
/// explicit page rectangles, dry-run `--preview`, and overlay labels.
///
/// # Errors
///
/// Returns [`CliError`] if flags are invalid, the `PDF` cannot be opened, or redaction fails.
pub(crate) fn run_redact(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:o:",
        long: &[
            LongFlag::value("password"),
            LongFlag::value("output"),
            LongFlag::value("text"),
            LongFlag::value("regex"),
            LongFlag::value("pii"),
            LongFlag::switch("preview"),
            LongFlag::value("rect"),
            LongFlag::value("overlay"),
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
            "Usage: {} redact [options] <input.pdf>\n\
             \n\
             Permanently redact text, regex matches, PII patterns, or rectangles from a PDF.\n\
             \n\
             Options:\n\
               --text <literal>           Case-insensitive text to redact (repeatable)\n\
               --regex <pattern>          Regular expression to redact (repeatable)\n\
               --pii <list>               Comma-separated PII rules: email,card,ssn,phone,iban,ipv4,all\n\
               --rect <page:x0,y0,x1,y1>  Explicit 1-based page rectangle in points (repeatable)\n\
               --overlay <label>          Text drawn on top of black redaction boxes\n\
               --preview                  Report matched regions without modifying the PDF\n\
               -o, --output <out.pdf>     Output PDF path (default: redacted.pdf)\n\
               -p, --password <pw>        Password for encrypted PDFs\n\
               --json                     Emit machine-readable JSON output",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let password = parsed.value('p').or_else(|| parsed.long_value("password"));
    let output_path = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .unwrap_or("redacted.pdf");

    let mut queries: Vec<RedactionQuery> = Vec::new();
    for literal in parsed.long_values("text") {
        queries.push(RedactionQuery::Literal(literal.clone()));
    }
    for pattern in parsed.long_values("regex") {
        queries.push(RedactionQuery::Regex(pattern.clone()));
    }
    for pii_group in parsed.long_values("pii") {
        for token in pii_group.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("all") {
                for pat in [
                    PiiPattern::Email,
                    PiiPattern::CreditCard,
                    PiiPattern::UsSsn,
                    PiiPattern::Phone,
                    PiiPattern::Iban,
                    PiiPattern::Ipv4,
                ] {
                    queries.push(RedactionQuery::Pii(pat));
                }
            } else if let Some(pat) = PiiPattern::from_name(trimmed) {
                queries.push(RedactionQuery::Pii(pat));
            } else {
                return Err(CliError::usage(format!(
                    "unknown --pii rule {trimmed:?}; expected email, card, ssn, phone, iban, ipv4, or all"
                )));
            }
        }
    }

    let mut explicit_areas: Vec<RedactionArea> = Vec::new();
    for rect_spec in parsed.long_values("rect") {
        explicit_areas.push(parse_rect_arg(rect_spec)?);
    }

    if queries.is_empty() && explicit_areas.is_empty() {
        return Err(CliError::usage(
            "redact requires at least one of --text, --regex, --pii, or --rect",
        ));
    }

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: password.map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;
    let loader_opts = build_loader_options(&parsed)?;
    let loader = Loader::new(file.clone(), loader_opts);
    let cancel = CancelToken::new();

    let preview_matches = if queries.is_empty() {
        Vec::new()
    } else {
        preview_redaction_matches(&file, &loader, &queries, &cancel)?
    };

    if parsed.has_long("preview") {
        return emit_redact_preview(io, input_path, &preview_matches, &explicit_areas, json_mode);
    }

    let mut redact_opts = RedactOptions::default();
    redact_opts.password = password.map(str::to_owned);
    if let Some(label) = parsed.long_value("overlay") {
        redact_opts.default_overlay = Some(RedactOverlay::with_text(
            [0.0, 0.0, 0.0],
            label,
            [1.0, 1.0, 1.0],
        ));
    }

    let mut all_areas = explicit_areas;
    for hit in &preview_matches {
        all_areas.push(RedactionArea::quads(hit.page, hit.quads.clone()));
        if !redact_opts.extra_terms.contains(&hit.matched_text) {
            redact_opts.extra_terms.push(hit.matched_text.clone());
        }
    }

    let (redacted_file, report) = if all_areas.is_empty() {
        (file, rupdf_pdf::protect::RedactionReport::default())
    } else {
        redact(&file, &loader, &all_areas, &redact_opts, &cancel)?
    };
    save(&redacted_file, output_path, &WriteOptions::default())?;

    if json_mode {
        io.write_json(&json!({
            "command": "redact",
            "input": input_path,
            "output": output_path,
            "matches": preview_matches.len(),
            "areas_applied": all_areas.len(),
            "removed_glyphs": report.removed_glyphs,
            "blanked_images": report.blanked_images,
            "removed_images": report.removed_images,
            "removed_paths": report.removed_paths,
            "removed_annotations": report.removed_annotations,
        }))?;
        return Ok(());
    }

    writeln!(
        io.stdout,
        "Redacted {} match(es) / {} area(s) -> {output_path} (glyphs removed: {}, images blanked: {}, paths removed: {})",
        preview_matches.len(),
        all_areas.len(),
        report.removed_glyphs,
        report.blanked_images,
        report.removed_paths
    )?;
    Ok(())
}

fn emit_redact_preview(
    io: &mut RunIo<'_>,
    input_path: &str,
    matches: &[RedactionPreviewMatch],
    explicit_areas: &[RedactionArea],
    json_mode: bool,
) -> CliResult<()> {
    if json_mode {
        let items: Vec<Value> = matches
            .iter()
            .map(|m| {
                let rects: Vec<Value> = m
                    .quads
                    .iter()
                    .map(|q| {
                        let b = q.bounds();
                        json!([b.x0, b.y0, b.x1, b.y1])
                    })
                    .collect();
                json!({
                    "page": m.page + 1,
                    "rule": m.rule_label,
                    "text": m.matched_text,
                    "rects": rects,
                })
            })
            .collect();
        io.write_json(&json!({
            "command": "redact",
            "mode": "preview",
            "input": input_path,
            "match_count": matches.len(),
            "explicit_rect_count": explicit_areas.len(),
            "matches": items,
        }))?;
        return Ok(());
    }

    writeln!(
        io.stdout,
        "Redaction preview for {input_path}: {} query match(es), {} explicit rect(s)",
        matches.len(),
        explicit_areas.len()
    )?;
    for hit in matches {
        writeln!(
            io.stdout,
            "  page {:>4}  [{}]  {:?}  ({} quad(s))",
            hit.page + 1,
            hit.rule_label,
            hit.matched_text,
            hit.quads.len()
        )?;
    }
    Ok(())
}

fn parse_rect_arg(spec: &str) -> CliResult<RedactionArea> {
    let Some((page_str, coords_str)) = spec.split_once(':') else {
        return Err(CliError::usage(format!(
            "invalid --rect {spec:?}; expected <page:x0,y0,x1,y1>"
        )));
    };
    let page_1based: usize = page_str
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid page number in --rect {spec:?}")))?;
    if page_1based == 0 {
        return Err(CliError::usage("--rect page numbers are 1-based"));
    }
    let nums: Vec<f32> = coords_str
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<f32>()
                .map_err(|_| CliError::usage(format!("invalid coordinate in --rect {spec:?}")))
        })
        .collect::<CliResult<Vec<f32>>>()?;
    if nums.len() != 4 || nums.iter().any(|v| !v.is_finite()) {
        return Err(CliError::usage(format!(
            "invalid --rect {spec:?}; expected 4 finite numbers x0,y0,x1,y1"
        )));
    }
    let rect = Rect::new(
        nums[0].min(nums[2]),
        nums[1].min(nums[3]),
        nums[0].max(nums[2]),
        nums[1].max(nums[3]),
    );
    Ok(RedactionArea::rect(page_1based - 1, rect))
}

// =========================================================================
// pdfa-convert (E-46)
// =========================================================================

/// Runs the `pdfa-convert` subcommand converting an existing `PDF` to `PDF/A`.
///
/// # Errors
///
/// Returns [`CliError`] if arguments are invalid, input or `ICC` files cannot be read, or saving fails.
pub(crate) fn run_pdfa_convert(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:o:",
        long: &[
            LongFlag::value("password"),
            LongFlag::value("output"),
            LongFlag::value("level"),
            LongFlag::value("icc"),
            LongFlag::value("title"),
            LongFlag::value("lang"),
            LongFlag::switch("keep-actions"),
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
            "Usage: {} pdfa-convert [options] <input.pdf>\n\
             \n\
             Convert a PDF toward archival PDF/A conformance and report remediation results.\n\
             \n\
             Options:\n\
               --level <profile>      Target level: 1b|1a|2b|2u|2a|3b|3u|3a|4|4e|4f (default: 2b)\n\
               --icc <profile.icc>    Custom ICC output-intent profile file\n\
               --title <title>        Document title written to Info and XMP\n\
               --lang <bcp47>         Document language tag (e.g. en-US)\n\
               --keep-actions         Keep non-archival actions instead of stripping them\n\
               -o, --output <out.pdf> Output PDF path (default: pdfa.pdf)\n\
               -p, --password <pw>    Password for encrypted input PDFs\n\
               --json                 Emit JSON conversion report",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let password = parsed.value('p').or_else(|| parsed.long_value("password"));
    let output_path = parsed
        .value('o')
        .or_else(|| parsed.long_value("output"))
        .unwrap_or("pdfa.pdf");

    let level_str = parsed.long_value("level").unwrap_or("2b");
    let target = ExtendedPdfAProfile::parse_label(level_str).ok_or_else(|| {
        CliError::usage(format!(
            "unknown --level {level_str:?}; expected 1b, 1a, 2b, 2u, 2a, 3b, 3u, 3a, 4, 4e, or 4f"
        ))
    })?;

    let icc_bytes = parsed
        .long_value("icc")
        .map(fs::read)
        .transpose()
        .map_err(CliError::from)?;

    let loader_opts = build_loader_options(&parsed)?;
    let mut opts = PdfAConvertOptions::new(target);
    opts.output_intent_icc = icc_bytes;
    opts.title = parsed.long_value("title").map(str::to_owned);
    opts.language = parsed.long_value("lang").map(str::to_owned);
    opts.strip_forbidden_actions = if parsed.has_long("keep-actions") {
        ActionPolicy::KeepForbidden
    } else {
        ActionPolicy::StripForbidden
    };
    opts.font_library = Some(loader_opts.fonts);

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: password.map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;

    let (converted, report) = convert_to_pdfa(&file, &opts)?;
    save(&converted, output_path, &WriteOptions::default())?;

    if json_mode {
        let actions: Vec<String> = report
            .actions_taken
            .iter()
            .map(|a| format!("{a:?}"))
            .collect();
        let blockers: Vec<Value> = report
            .blockers
            .iter()
            .map(|b| {
                json!({
                    "clause": b.clause,
                    "reason": b.reason,
                    "object": b.object.map(|id| id.number),
                })
            })
            .collect();
        io.write_json(&json!({
            "command": "pdfa-convert",
            "input": input_path,
            "output": output_path,
            "target": report.target.label(),
            "converted": report.converted,
            "actions_taken": actions,
            "remaining_violations": report.remaining_violations.len(),
            "blockers": blockers,
        }))?;
        return Ok(());
    }

    writeln!(
        io.stdout,
        "PDF/A Conversion ({}) -> {output_path}: {}",
        report.target.label(),
        if report.converted {
            "CONFORMANT"
        } else {
            "PARTIAL (blockers remain)"
        }
    )?;
    writeln!(io.stdout, "Actions taken: {}", report.actions_taken.len())?;
    for blocker in &report.blockers {
        writeln!(
            io.stdout,
            "  blocker [{}]: {}",
            blocker.clause, blocker.reason
        )?;
    }
    Ok(())
}

// =========================================================================
// tag (E-50, E-51)
// =========================================================================

/// Runs the `tag` subcommand for heuristic auto-tagging, structure tree editing, and dumping.
///
/// # Errors
///
/// Returns [`CliError`] if arguments are invalid, node IDs are missing, or file I/O fails.
pub(crate) fn run_tag(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: "p:o:",
        long: &[
            LongFlag::value("password"),
            LongFlag::value("output"),
            LongFlag::switch("auto"),
            LongFlag::switch("force"),
            LongFlag::value("lang"),
            LongFlag::value("set-alt"),
            LongFlag::value("set-role"),
            LongFlag::switch("dump"),
        ],
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        writeln!(
            io.stdout,
            "Usage: {} tag [options] <input.pdf>\n\
             \n\
             Auto-tag untagged PDFs, edit logical structure attributes, or dump the tag tree.\n\
             \n\
             Options:\n\
               --auto                 Heuristically auto-tag an untagged PDF\n\
               --force                Replace existing tags when used with --auto\n\
               --lang <bcp47>         Set document language tag (/Catalog /Lang)\n\
               --set-alt <id=text>    Set /Alt text on structure node <id> (repeatable)\n\
               --set-role <id=role>   Set structure role /S on node <id> (repeatable)\n\
               --dump                 Print the document logical structure tree\n\
               -o, --output <out.pdf> Save modified PDF (required when modifying)\n\
               -p, --password <pw>    Password for encrypted PDFs\n\
               --json                 Emit JSON structure summary",
            io.program
        )?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let password = parsed.value('p').or_else(|| parsed.long_value("password"));
    let output_path = parsed.value('o').or_else(|| parsed.long_value("output"));
    let do_auto = parsed.has_long("auto");
    let do_dump = parsed.has_long("dump");
    let set_alts = parsed.long_values("set-alt");
    let set_roles = parsed.long_values("set-role");
    let lang = parsed.long_value("lang");

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let mut file = File::open(
        raw,
        &OpenOptions {
            password: password.map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;

    let mut auto_report = None;
    let mut modified = false;

    if do_auto {
        let mut opts = AutoTagOptions::default();
        opts.language = lang.map(str::to_owned);
        opts.overwrite = if parsed.has_long("force") {
            TagOverwritePolicy::ReplaceExisting
        } else {
            TagOverwritePolicy::PreserveExisting
        };
        let (tagged, report) = auto_tag_pdf(&file, &opts)?;
        file = tagged;
        auto_report = Some(report);
        modified = true;
    }

    let mut editor = TagEditor::load(&file);
    if !set_alts.is_empty() || !set_roles.is_empty() || (lang.is_some() && !do_auto) {
        if let Some(language) = lang {
            editor.set_document_lang(Some(language.to_owned()));
        }
        for spec_str in set_roles {
            let (id, role) = parse_node_assignment(spec_str, "--set-role")?;
            editor.set_role(id, role)?;
        }
        for spec_str in set_alts {
            let (id, alt) = parse_node_assignment(spec_str, "--set-alt")?;
            editor.set_alt_text(id, Some(alt.to_owned()))?;
        }
        file = editor.commit(&file)?;
        modified = true;
    }

    if modified {
        let dest = output_path.unwrap_or("tagged.pdf");
        save(&file, dest, &WriteOptions::default())?;
    }

    let show_dump = do_dump || !modified;
    if json_mode {
        let nodes: Vec<Value> = editor
            .preorder()
            .into_iter()
            .map(|(depth, node)| {
                json!({
                    "id": node.id.0,
                    "depth": depth,
                    "role": node.role,
                    "page": node.page_index.map(|p| p + 1),
                    "mcids": node.mcids,
                    "alt": node.alt,
                    "actual_text": node.actual_text,
                    "lang": node.lang,
                })
            })
            .collect();
        let auto_json = auto_report.as_ref().map(|r| {
            json!({
                "pages_tagged": r.pages_tagged,
                "headings": r.headings,
                "paragraphs": r.paragraphs,
                "lists": r.lists,
                "list_items": r.list_items,
                "figures": r.figures,
                "total_mcids": r.total_mcids,
                "skipped_already_tagged": r.skipped_already_tagged,
            })
        });
        io.write_json(&json!({
            "command": "tag",
            "input": input_path,
            "output": modified.then(|| output_path.unwrap_or("tagged.pdf")),
            "node_count": nodes.len(),
            "auto_tag": auto_json,
            "nodes": if show_dump { Value::Array(nodes) } else { Value::Null },
        }))?;
        return Ok(());
    }

    if let Some(report) = auto_report {
        writeln!(
            io.stdout,
            "Auto-tagged {} page(s): {} headings, {} paragraphs, {} lists ({} items), {} figures ({} MCIDs)",
            report.pages_tagged,
            report.headings,
            report.paragraphs,
            report.lists,
            report.list_items,
            report.figures,
            report.total_mcids
        )?;
    }
    if modified {
        writeln!(
            io.stdout,
            "Saved tagged PDF -> {}",
            output_path.unwrap_or("tagged.pdf")
        )?;
    }
    if show_dump {
        write!(io.stdout, "{}", editor.dump_tree())?;
    }
    Ok(())
}

fn parse_node_assignment<'a>(spec: &'a str, flag: &str) -> CliResult<(TagNodeId, &'a str)> {
    let Some((id_str, val)) = spec.split_once('=') else {
        return Err(CliError::usage(format!(
            "invalid {flag} {spec:?}; expected <node_id=value>"
        )));
    };
    let id: usize = id_str
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid node id in {flag} {spec:?}")))?;
    Ok((TagNodeId(id), val))
}

// =========================================================================
// draw --separations helper (E-65)
// =========================================================================

/// Metadata for one exported grayscale separation plate `PNG` produced by [`export_separations`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SeparationExport {
    /// Zero-based page index.
    pub(crate) page: usize,
    /// Plate ink name (e.g. `"Cyan"`, `"Magenta"`, `"Yellow"`, `"Black"`, or a spot color name).
    pub(crate) plate: String,
    /// Destination `PNG` path written to disk.
    pub(crate) path: PathBuf,
    /// Rendered plate width in pixels.
    pub(crate) width: u32,
    /// Rendered plate height in pixels.
    pub(crate) height: u32,
    /// Mean ink coverage on this plate (`0.0..=100.0`).
    pub(crate) mean_coverage_pct: f32,
}

/// Renders each page in `pages` to `CMYK` plus all discovered spot color channels and writes one
/// grayscale plate `PNG` per ink into `out_dir` (`draw --separations`, `E-65`).
///
/// # Errors
///
/// Returns [`CliError`] if page interpretation, rendering, `PNG` encoding, or filesystem I/O fails.
pub(crate) fn export_separations(
    pdf: &PdfDocument,
    pages: &[usize],
    dpi: f32,
    out_dir: &Path,
    cancel: &CancelToken,
) -> CliResult<Vec<SeparationExport>> {
    if !dpi.is_finite() || dpi <= 0.0 {
        return Err(CliError::usage(
            "separation DPI must be finite and positive",
        ));
    }
    fs::create_dir_all(out_dir)?;

    let mut exported = Vec::new();
    for &page_index in pages {
        cancel.check()?;
        let usage = page_usage(pdf.loader(), page_index, cancel)?;
        let mut seps = Separations::new();
        let cmyk = ColorSpace::device_cmyk();
        for ink in &usage.inks {
            if !PROCESS_PLATES.iter().any(|p| p.eq_ignore_ascii_case(ink)) {
                seps.add(
                    ink.clone(),
                    SeparationBehavior::Spot,
                    &cmyk,
                    &[0.0, 0.0, 0.0, 1.0],
                );
            }
        }

        let mut render_opts = RenderOptions::for_resolution(dpi);
        render_opts.space = cmyk;
        render_opts.alpha = AlphaChannel::None;
        render_opts.background = Background::Paper;
        render_opts.depth = Depth::Eight;
        render_opts.separations = seps;
        render_opts.cancel = cancel.clone();

        let mut page_opts = PageOptions::default();
        page_opts.cancel = cancel.clone();
        let display_list = pdf.display_list(page_index, &page_opts).map_err(|err| {
            CliError::runtime(format!(
                "page {} display list failed: {err}",
                page_index + 1
            ))
        })?;
        let renderer = Renderer::new(render_opts);
        let pixmap = renderer.render(&display_list)?;

        let width = pixmap.width();
        let height = pixmap.height();
        let channels = pixmap.channels();
        let area = pixmap.area();
        let mut plate_names: Vec<String> = PROCESS_PLATES.iter().map(|s| (*s).to_owned()).collect();
        for spot in pixmap.format().spots.iter() {
            plate_names.push(spot.clone());
        }

        let Samples::Eight(_) = pixmap.samples() else {
            return Err(CliError::runtime(
                "unexpected 16-bit pixmap in separation export",
            ));
        };

        for (plate_idx, plate_name) in plate_names.iter().enumerate() {
            if plate_idx >= channels {
                break;
            }
            let pixel_count = (width as usize).saturating_mul(height as usize);
            let mut gray_bytes = Vec::with_capacity(pixel_count);
            let mut ink_sum = 0u64;
            for y in area.y0..area.y1 {
                if let Some(row) = pixmap.row_8(y) {
                    for x in 0..width as usize {
                        let ink = row[x * channels + plate_idx];
                        ink_sum += u64::from(ink);
                        // Prepress plate convention: 0% ink = white (255), 100% ink = black (0).
                        gray_bytes.push(255 - ink);
                    }
                }
            }

            let mean_coverage_pct = if pixel_count > 0 {
                (ink_sum as f64 / (pixel_count as f64 * 255.0) * 100.0) as f32
            } else {
                0.0
            };

            let image = ImageData {
                width,
                height,
                bits_per_component: 8,
                model: SampleModel::Gray,
                alpha: AlphaMode::None,
                stride: width as usize,
                data: gray_bytes,
                icc: None,
                dpi: Some((dpi, dpi)),
                orientation: 1,
            };
            let png_bytes = png(&image)?;
            let safe_name = sanitize_plate_filename(plate_name);
            let file_path = out_dir.join(format!("page-{}-{safe_name}.png", page_index + 1));
            fs::write(&file_path, png_bytes)?;

            exported.push(SeparationExport {
                page: page_index,
                plate: plate_name.clone(),
                path: file_path,
                width,
                height,
                mean_coverage_pct,
            });
        }
    }

    Ok(exported)
}

fn sanitize_plate_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "spot".to_owned()
    } else {
        trimmed.to_owned()
    }
}

// =========================================================================
// info --ink helper (E-66)
// =========================================================================

/// Computes per-page `CMYK` ink coverage statistics for `info --ink` (`E-66`).
///
/// # Errors
///
/// Returns [`CliError`] if any page index is out of range, `dpi` is invalid, or rasterization
/// fails.
pub(crate) fn compute_ink_report(
    file: &File,
    loader: &Loader,
    pages: &[usize],
    dpi: f32,
    cancel: &CancelToken,
) -> CliResult<Vec<InkCoverage>> {
    let mut report = Vec::with_capacity(pages.len());
    for &page_index in pages {
        report.push(page_ink_coverage(file, loader, page_index, dpi, cancel)?);
    }
    Ok(report)
}

/// Formats `coverages` as `JSON` or a concise plain-text table for `info --ink`.
///
/// # Errors
///
/// Returns [`CliError::Io`] or [`CliError::Json`] if writing to `io.stdout` fails.
pub(crate) fn write_ink_report(
    io: &mut RunIo<'_>,
    coverages: &[InkCoverage],
    json_mode: bool,
) -> CliResult<()> {
    if json_mode {
        let items: Vec<Value> = coverages
            .iter()
            .map(|c| {
                json!({
                    "page": c.page + 1,
                    "cyan_pct": c.cyan_pct,
                    "magenta_pct": c.magenta_pct,
                    "yellow_pct": c.yellow_pct,
                    "black_pct": c.black_pct,
                    "total_ink_pct": c.total_ink_pct,
                    "max_pixel_tac_pct": c.max_pixel_tac_pct,
                })
            })
            .collect();
        io.write_json(&json!({ "ink_coverage": items }))?;
        return Ok(());
    }

    writeln!(io.stdout, "CMYK Ink Coverage:")?;
    for c in coverages {
        writeln!(
            io.stdout,
            "  page {:>4}: C {:5.1}%  M {:5.1}%  Y {:5.1}%  K {:5.1}%  | avg TAC {:5.1}%  max TAC {:5.1}%",
            c.page + 1,
            c.cyan_pct,
            c.magenta_pct,
            c.yellow_pct,
            c.black_pct,
            c.total_ink_pct,
            c.max_pixel_tac_pct
        )?;
    }
    Ok(())
}

// =========================================================================
// recolor --profile <icc> helper (E-68)
// =========================================================================

/// Recolors `file` to the `ICC` output profile at `profile_path` and embeds it in
/// `/OutputIntents` (`recolor --profile <icc>`, `E-68`).
///
/// # Errors
///
/// Returns [`CliError`] if `profile_path` cannot be read, the `ICC` profile is invalid, or
/// recoloring fails.
pub(crate) fn run_recolor_profile(
    file: &File,
    loader: &Loader,
    profile_path: &Path,
    pages: Option<Vec<usize>>,
    output_condition_identifier: Option<&str>,
    cancel: &CancelToken,
) -> CliResult<File> {
    let icc_bytes = fs::read(profile_path).map_err(|err| {
        CliError::runtime(format!(
            "cannot read ICC profile {:?}: {err}",
            profile_path.display()
        ))
    })?;
    let mut options = IccRecolorOptions::default();
    options.pages = pages;
    if let Some(id) = output_condition_identifier {
        options.output_condition_identifier = id.to_owned();
    } else if let Some(stem) = profile_path.file_stem().and_then(|s| s.to_str()) {
        options.output_condition_identifier = stem.to_owned();
    }
    Ok(recolor_to_icc_profile(
        file, loader, &icc_bytes, &options, cancel,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rect_arg_accepts_valid_and_rejects_zero_page() {
        let area = parse_rect_arg("2:10,20,100,80").expect("parses rect");
        assert_eq!(area.page, 1);
        assert_eq!(area.quads.len(), 1);
        assert!(parse_rect_arg("0:0,0,10,10").is_err());
        assert!(parse_rect_arg("1:0,0,10").is_err());
    }

    #[test]
    fn sanitize_plate_filename_cleans_spot_names() {
        assert_eq!(sanitize_plate_filename("PANTONE 485 C"), "pantone_485_c");
        assert_eq!(sanitize_plate_filename("Cyan"), "cyan");
        assert_eq!(sanitize_plate_filename("///"), "spot");
    }
}
