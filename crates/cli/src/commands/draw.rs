//! `rupdf draw` — full `MuPDF`-compatible multi-format renderer, text extractor, and OCR runner.

use std::fs::{self, File as FsFile};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rayon::prelude::*;
use rupdf::{Document, Sink, create_writer};
use rupdf_codec::crypto::md5;
use rupdf_codec::image::ImageData;
use rupdf_codec::image::encode::{
    BandFormat, Jpeg2000Quality, band_encoder, jpeg, jpeg2000, png, tiff,
};
use rupdf_color::{ColorSpace, ColorSpaceKind, IccProfile};
use rupdf_core::options::Options;
use rupdf_core::{CancelToken, ColorRgba8, Limits, Matrix, Rect};
use rupdf_display::{
    DisplayList, Event, PageOptions, PageParts, PagedDocument, ReplayOptions, Usage,
};
use rupdf_ocr::{
    DeskewMode, LanguageSpec, ModelStore, NeuralOcrEngine, OcrDocumentResult, OcrEngine,
    OcrOptions, OcrResult, OcrScope, OcrWriteOptions, TemplateOcrEngine, ocr_display_list,
    write_ocr_output,
};
use rupdf_output::{OutputFormat, PageExtras, PagePattern, WriterOptions};
use rupdf_pdf::content::{LayerState, LayerVisibility};
use rupdf_pdf::{ObjRef, PdfDocument};
use rupdf_render::{
    AlphaChannel, AntiAliasing, Background, OverprintMode, Pixmap, RenderOptions, Renderer,
    Samples, Splitting,
};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{
    NullSink, OpenOptionFlags, ParsedColorSpace, RunIo, TargetFormat, build_open_options,
    hex_lower, is_null_output, parse_byte_size, parse_colorspace, parse_hex_rgb,
    pixmap_to_image_data,
};
use crate::pages::parse_page_ranges;

const DRAW_SHORT: &str = "qp:o:F:R:r:w:h:fB:c:e:G:Is:A:DiW:H:S:T:t:d:U:XLvPl:y:Yz:Z:M:NO:am:Kb:k:";

const DRAW_LONG: &[LongFlag] = &[
    LongFlag::value("models"),
    LongFlag::value("scope"),
    LongFlag::value("tint"),
    LongFlag::switch("alpha"),
];

/// Runs the `draw` command.
///
/// # Errors
///
/// Returns [`CliError`] on invalid flags, document errors, rendering failures, or I/O errors.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: DRAW_SHORT,
        long: DRAW_LONG,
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

    let quiet = parsed.has('q');
    let verbose = parsed.has('v');
    let ignore_errors = parsed.has('i');
    let low_memory = parsed.has('L');
    let disable_icc = parsed.has('N');
    let _no_accel = parsed.has('a');
    let _no_display_list = parsed.has('D');
    let _parallel_interpret = parsed.has('P');

    let memory_limit = parsed.value('m').map(parse_byte_size).transpose()?;
    let open_opts = build_open_options(&OpenOptionFlags {
        password: parsed.value('p'),
        width: parsed.parse_f32('W')?,
        height: parsed.parse_f32('H')?,
        font_size: parsed.parse_f32('S')?,
        user_css_path: parsed.value('U'),
        disable_doc_css: parsed.has('X'),
        low_memory,
        memory_limit,
    })?;

    let doc = Document::open_with(input_path, &open_opts)?;
    if doc.needs_password() {
        return Err(CliError::runtime(
            "document is encrypted; provide password with -p <password>",
        ));
    }

    // Configure PDF optional content layers (-y, -Y, -z, -Z).
    let custom_pdf = configure_pdf_layers(&doc, &parsed, io, quiet)?;

    let page_count = doc.try_page_count(doc.cancel_token())?;
    let selected_pages = parse_page_ranges(page_specs, page_count)?;

    let output_path = parsed.value('o');
    let target = TargetFormat::resolve(parsed.value('F'), output_path, OutputFormat::Png)?;

    let (dpi_x, dpi_y) = parse_resolution(parsed.value('r'))?;
    let rotation = parsed.parse_f32('R')?.unwrap_or(0.0);
    let fit_width = parsed.parse_u32('w')?;
    let fit_height = parsed.parse_u32('h')?;
    let fit_exact = parsed.has('f');
    let band_height = parsed
        .parse_u32('B')?
        .or(if low_memory { Some(256) } else { None });
    let gamma = parsed.parse_f32('G')?;
    let invert = parsed.has('I');
    let tint = parse_tint_arg(parsed.long_value("tint"))?;

    let show_flags = parsed.values('s').join("");
    let show_timing = show_flags.contains('t');
    let show_memory = show_flags.contains('m');
    let show_features = show_flags.contains('f');
    let show_md5 = show_flags.contains('5');

    let (aa_graphics, aa_text) = parse_aa(parsed.value('A'))?;
    let threads = parsed.parse_u32('T')?.map(|n| n as usize);
    let overprint_mode = match parsed.value('M') {
        Some("0") => OverprintMode::Ignore,
        Some("1" | "2") | None => OverprintMode::Follow,
        Some(other) => {
            return Err(CliError::usage(format!(
                "invalid overprint mode {other:?} for '-M'; expected 0, 1, or 2"
            )));
        }
    };

    let colorspace = match parsed.value('c') {
        Some(cs_name) => parse_colorspace(cs_name)?,
        None => ParsedColorSpace {
            space: ColorSpace::device_rgb(),
            alpha: if parsed.has_long("alpha") {
                AlphaChannel::Premultiplied
            } else {
                AlphaChannel::None
            },
            mono: false,
        },
    };

    let proof_space = if let Some(proof_path) = parsed.value('e')
        && !disable_icc
    {
        let bytes = fs::read(proof_path).map_err(|err| {
            CliError::runtime(format!("cannot read proof ICC {proof_path:?}: {err}"))
        })?;
        let profile = IccProfile::parse(&bytes)?;
        Some(ColorSpace::from_icc(&bytes, profile.components())?)
    } else {
        None
    };

    let text_filter = match parsed.count('K') {
        0 => TextFilter::All,
        1 => TextFilter::SkipText,
        _ => TextFilter::OnlyText,
    };

    let page_box_name = parsed.value('b');
    let extra_writer_opts = parsed.values('O').join(",");

    let started_total = Instant::now();
    let mut page_reports: Vec<Value> = Vec::with_capacity(selected_pages.len());

    match target {
        TargetFormat::Ocr(ocr_fmt) => {
            let ocr_lang = parsed
                .value('t')
                .or_else(|| parsed.value('l'))
                .unwrap_or("eng");
            let mut ocr_opts = OcrOptions::for_language(ocr_lang)?;
            ocr_opts.dpi = dpi_x;
            ocr_opts.limits = doc.limits();
            if let Some(skew) = parsed.value('k') {
                ocr_opts.deskew = match skew.to_ascii_lowercase().as_str() {
                    "0" | "off" | "none" | "false" => DeskewMode::Off,
                    _ => DeskewMode::Auto,
                };
            }
            if let Some(scope_name) = parsed.long_value("scope") {
                ocr_opts.selective.scope = OcrScope::parse(scope_name)?;
            }
            let model_dir = parsed.value('d').or_else(|| parsed.long_value("models"));
            let engine = build_ocr_engine(model_dir, &ocr_opts.language, &ocr_opts.limits)?;

            let ocr_pages = run_with_threads(threads, || {
                selected_pages
                    .par_iter()
                    .map(|&page_idx| {
                        let list = load_page_list(
                            &doc,
                            custom_pdf.as_ref(),
                            page_idx,
                            page_box_name,
                            text_filter,
                        )?;
                        ocr_display_list(page_idx, list, engine.as_ref(), &ocr_opts, None)
                            .map_err(CliError::from)
                    })
                    .collect::<CliResult<Vec<_>>>()
            })?;

            let mut warnings = ocr_opts.diagnostics.take();
            for page in &ocr_pages {
                if let Some(ref res) = page.result {
                    warnings.extend(res.warnings.iter().cloned());
                }
                page_reports.push(json!({
                    "page": page.page_index + 1,
                    "ocr_applied": page.result.is_some(),
                    "confidence": page.result.as_ref().map_or(0.0_f32, OcrResult::mean_confidence),
                    "text_length": page.result.as_ref().map_or(0_usize, |r| r.plain_text().len()),
                }));
            }
            let doc_result = OcrDocumentResult {
                pages: ocr_pages,
                warnings,
            };
            let write_opts = OcrWriteOptions::default();
            let buf = write_ocr_output(&doc_result, ocr_fmt, Vec::new(), &write_opts)?;
            write_final_bytes(io, output_path, &buf, json_mode)?;
        }
        TargetFormat::Standard(fmt) if is_direct_raster_format(fmt) => {
            let pattern = output_path
                .filter(|p| *p != "-" && !is_null_output(p))
                .map(PagePattern::new);
            let render_fn = |page_idx: usize| -> CliResult<(usize, PageRenderOutcome)> {
                let t0 = Instant::now();
                let list = load_page_list(
                    &doc,
                    custom_pdf.as_ref(),
                    page_idx,
                    page_box_name,
                    text_filter,
                )?;
                let transform = compute_transform(
                    list.bounds(),
                    dpi_x,
                    dpi_y,
                    rotation,
                    fit_width,
                    fit_height,
                    fit_exact,
                )
                .unwrap_or_else(|| {
                    let s = dpi_x / 72.0;
                    Matrix::scale(s, s)
                });

                let mut render_opts = RenderOptions::default();
                render_opts.transform = transform;
                render_opts.space = colorspace.space.clone();
                render_opts.proof_space = proof_space.clone();
                render_opts.overprint = overprint_mode;
                render_opts.alpha = colorspace.alpha;
                render_opts.background = if colorspace.alpha == AlphaChannel::Premultiplied {
                    Background::Transparent
                } else {
                    Background::Paper
                };
                render_opts.anti_aliasing = aa_graphics;
                render_opts.text_anti_aliasing = aa_text;
                if low_memory {
                    render_opts.splitting = Splitting::Whole;
                }
                render_opts.resolution = (dpi_x, dpi_y);
                render_opts.limits = doc.limits();

                let renderer = Renderer::new(render_opts);
                let mut pixmap = if let Some(bh) = band_height {
                    render_banded_into_pixmap(&renderer, &list, bh)?
                } else {
                    renderer.render(&list)?
                };
                if let Some(g) = gamma {
                    pixmap.gamma(g);
                }
                if invert {
                    pixmap.invert();
                }
                if let Some((black, white)) = tint {
                    let _ = pixmap.tint(black, white);
                }

                let is_color = !matches!(
                    pixmap.color_space().kind(),
                    ColorSpaceKind::Gray | ColorSpaceKind::CalGray
                );
                let pixel_bytes = pixmap_raw_bytes(&pixmap);
                let digest = if show_md5 || json_mode {
                    Some(hex_lower(&md5(&pixel_bytes)))
                } else {
                    None
                };
                let encoded = if output_path.is_some_and(is_null_output)
                    || (output_path.is_none() && (show_md5 || show_timing || json_mode))
                {
                    Vec::new()
                } else {
                    encode_pixmap_format(&pixmap, fmt, colorspace.mono)?
                };

                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                Ok((
                    page_idx,
                    PageRenderOutcome {
                        width: pixmap.width(),
                        height: pixmap.height(),
                        channels: pixmap.channels(),
                        bytes_len: pixel_bytes.len(),
                        is_color,
                        md5: digest,
                        elapsed_ms,
                        encoded,
                    },
                ))
            };

            let outcomes: Vec<(usize, Result<PageRenderOutcome, CliError>)> =
                run_with_threads(threads, || {
                    if selected_pages.len() > 1 && threads != Some(1) {
                        selected_pages
                            .par_iter()
                            .map(|&idx| match render_fn(idx) {
                                Ok((i, out)) => (i, Ok(out)),
                                Err(err) => (idx, Err(err)),
                            })
                            .collect()
                    } else {
                        selected_pages
                            .iter()
                            .map(|&idx| match render_fn(idx) {
                                Ok((i, out)) => (i, Ok(out)),
                                Err(err) => (idx, Err(err)),
                            })
                            .collect()
                    }
                });

            for (seq, (page_idx, res)) in outcomes.into_iter().enumerate() {
                let outcome = match res {
                    Ok(o) => o,
                    Err(err) if ignore_errors => {
                        if !quiet {
                            writeln!(io.stderr, "warning: page {}: {err}", page_idx + 1)?;
                        }
                        continue;
                    }
                    Err(err) => return Err(err),
                };

                let mut written_path: Option<String> = None;
                if !outcome.encoded.is_empty() {
                    if let Some(ref pat) = pattern {
                        let dest = pat.page(seq + 1);
                        if let Some(parent) = dest.parent()
                            && !parent.as_os_str().is_empty()
                        {
                            fs::create_dir_all(parent)?;
                        }
                        fs::write(&dest, &outcome.encoded)?;
                        written_path = Some(dest.display().to_string());
                    } else if output_path == Some("-") && !json_mode {
                        io.stdout.write_all(&outcome.encoded)?;
                    }
                }

                if !json_mode && !quiet {
                    if show_md5 && let Some(ref hash) = outcome.md5 {
                        writeln!(io.stderr, "page {} {hash}", page_idx + 1)?;
                    }
                    if show_timing {
                        writeln!(
                            io.stderr,
                            "page {} {:.2}ms",
                            page_idx + 1,
                            outcome.elapsed_ms
                        )?;
                    }
                    if show_memory {
                        writeln!(
                            io.stderr,
                            "page {} {}x{} ({} bytes)",
                            page_idx + 1,
                            outcome.width,
                            outcome.height,
                            outcome.bytes_len
                        )?;
                    }
                    if show_features {
                        writeln!(
                            io.stderr,
                            "page {} {}",
                            page_idx + 1,
                            if outcome.is_color { "color" } else { "gray" }
                        )?;
                    }
                    if verbose {
                        writeln!(
                            io.stderr,
                            "rendered page {} ({}x{})",
                            page_idx + 1,
                            outcome.width,
                            outcome.height
                        )?;
                    }
                }

                page_reports.push(json!({
                    "page": page_idx + 1,
                    "width": outcome.width,
                    "height": outcome.height,
                    "channels": outcome.channels,
                    "bytes": outcome.bytes_len,
                    "md5": outcome.md5,
                    "elapsed_ms": outcome.elapsed_ms,
                    "output": written_path,
                }));
            }
        }
        TargetFormat::Standard(fmt) => {
            // Streaming DocumentWriter path: PDF, SVG, PCL, PCLm, PWG, URF, PS, CBZ, Text,
            // HTML, XHTML, StextXml, StextJson, Markdown, CSV, Trace, DOCX, ODT, XLSX, ODS,
            // PPTX, EPUB.
            let mut opt_parts: Vec<String> = Vec::new();
            if !extra_writer_opts.is_empty() {
                opt_parts.push(extra_writer_opts);
            }
            if is_printer_or_cbz_format(fmt) {
                if parsed.value('r').is_some() {
                    opt_parts.push(format!("x-resolution={dpi_x},y-resolution={dpi_y}"));
                }
                if let Some(bh) = band_height {
                    opt_parts.push(format!("band-height={bh}"));
                }
                if let Some(cs) = parsed.value('c') {
                    opt_parts.push(format!("colorspace={}", normalize_writer_cs(cs)));
                }
                if rotation != 0.0 {
                    opt_parts.push(format!("rotate={rotation}"));
                }
            }
            let merged_opts = opt_parts.join(",");
            let mut writer_opts = if merged_opts.is_empty() {
                WriterOptions::default()
            } else {
                WriterOptions::from(Options::parse(&merged_opts)?)
            };
            writer_opts.limits = doc.limits();

            let (sink, mem_buf) = match output_path {
                Some(p) if is_null_output(p) => (Sink::stream(NullSink), None),
                Some("-") | None => {
                    let (s, buf) = Sink::memory();
                    (s, Some(buf))
                }
                Some(path) => (Sink::path(PathBuf::from(path)), None),
            };

            let mut writer = create_writer(fmt, writer_opts, sink)?;
            for &page_idx in &selected_pages {
                let t0 = Instant::now();
                let list = match load_page_list(
                    &doc,
                    custom_pdf.as_ref(),
                    page_idx,
                    page_box_name,
                    text_filter,
                ) {
                    Ok(list) => list,
                    Err(err) if ignore_errors => {
                        if !quiet {
                            writeln!(io.stderr, "warning: page {}: {err}", page_idx + 1)?;
                        }
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                let mut extras = PageExtras::default();
                extras.links = doc
                    .page(page_idx)
                    .and_then(|p| p.links())
                    .unwrap_or_default();
                writer.add_page_with(&list, &extras)?;
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if !json_mode && !quiet && show_timing {
                    writeln!(io.stderr, "page {} {:.2}ms", page_idx + 1, elapsed_ms)?;
                }
                page_reports.push(json!({
                    "page": page_idx + 1,
                    "events": list.len(),
                    "elapsed_ms": elapsed_ms,
                }));
            }
            writer.finish()?;

            if let Some(buf) = mem_buf {
                let data = buf.take();
                if !json_mode {
                    io.stdout.write_all(&data)?;
                    io.stdout.flush()?;
                }
            }
        }
    }

    if json_mode {
        io.write_json(&json!({
            "command": "draw",
            "input": input_path,
            "format": target.name(),
            "output": output_path,
            "total_pages": page_count,
            "rendered_pages": page_reports.len(),
            "elapsed_ms": started_total.elapsed().as_secs_f64() * 1000.0,
            "pages": page_reports,
        }))?;
    } else if show_timing && !quiet {
        writeln!(
            io.stderr,
            "total {:.2}ms",
            started_total.elapsed().as_secs_f64() * 1000.0
        )?;
    }

    Ok(())
}

/// Optional text filtering triggered by `-K` / `-KK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextFilter {
    All,
    SkipText,
    OnlyText,
}

struct PageRenderOutcome {
    width: u32,
    height: u32,
    channels: usize,
    bytes_len: usize,
    is_color: bool,
    md5: Option<String>,
    elapsed_ms: f64,
    encoded: Vec<u8>,
}

fn configure_pdf_layers(
    doc: &Document,
    parsed: &ParsedArgs,
    io: &mut RunIo<'_>,
    quiet: bool,
) -> CliResult<Option<PdfDocument>> {
    let Some(pdf) = doc.as_pdf() else {
        return Ok(None);
    };
    let mut state: LayerState = pdf.layers().clone();
    let mut modified = false;

    if parsed.has('Y') && !quiet {
        let layers = state.layers();
        for (i, cfg) in layers.configurations().iter().enumerate() {
            writeln!(
                io.stderr,
                "config {}: {}",
                i,
                cfg.name.as_deref().unwrap_or("(default)")
            )?;
        }
        for (i, layer) in layers.layers().iter().enumerate() {
            let vis = state.visibility(layer.id);
            writeln!(
                io.stderr,
                "layer {} (obj {}): {} [{:?}]",
                i, layer.id.number, layer.name, vis
            )?;
        }
    }

    if let Some(cfg_sel) = parsed.value('y') {
        let layers = state.layers();
        let index = if let Ok(idx) = cfg_sel.parse::<usize>() {
            Some(idx)
        } else {
            layers
                .configurations()
                .iter()
                .position(|c| c.name.as_deref() == Some(cfg_sel))
        };
        let Some(idx) = index else {
            return Err(CliError::usage(format!(
                "layer configuration {cfg_sel:?} not found"
            )));
        };
        if !state.select_configuration(idx) {
            return Err(CliError::usage(format!(
                "layer configuration index {idx} out of range"
            )));
        }
        modified = true;
    }

    for hide in parsed.values('z') {
        apply_layer_toggle(&mut state, hide, LayerVisibility::Hidden)?;
        modified = true;
    }
    for show in parsed.values('Z') {
        apply_layer_toggle(&mut state, show, LayerVisibility::Shown)?;
        modified = true;
    }

    Ok(modified.then(|| pdf.with_layers(state)))
}

fn apply_layer_toggle(
    state: &mut LayerState,
    selector: &str,
    visibility: LayerVisibility,
) -> CliResult<()> {
    let ids: Vec<ObjRef> = {
        let layers = state.layers().layers();
        selector
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(|token| {
                let t = token.trim();
                if let Ok(num) = t.parse::<u32>()
                    && let Some(layer) = layers.iter().find(|l| l.id.number == num)
                {
                    return Ok(layer.id);
                }
                if let Ok(idx) = t.parse::<usize>()
                    && let Some(layer) = layers.get(idx)
                {
                    return Ok(layer.id);
                }
                layers
                    .iter()
                    .find(|l| l.name == t)
                    .map(|l| l.id)
                    .ok_or_else(|| CliError::usage(format!("unknown layer {t:?}")))
            })
            .collect::<CliResult<Vec<_>>>()?
    };
    for id in ids {
        state.set_visibility(id, visibility);
    }
    Ok(())
}

fn load_page_list(
    doc: &Document,
    custom_pdf: Option<&PdfDocument>,
    page_idx: usize,
    page_box_name: Option<&str>,
    text_filter: TextFilter,
) -> CliResult<Arc<DisplayList>> {
    let mut page_opts = PageOptions::default();
    page_opts.usage = Usage::View;
    page_opts.parts = PageParts::All;
    page_opts.cancel = doc.cancel_token().clone();

    let raw = match custom_pdf {
        Some(pdf) => pdf
            .display_list(page_idx, &page_opts)
            .map_err(|err| CliError::runtime(format!("page {} failed: {err}", page_idx + 1)))?,
        None => doc.page(page_idx)?.display_list_with(&page_opts)?,
    };

    let cropped = if let Some(box_name) = page_box_name
        && let Some(pdf) = doc.as_pdf()
    {
        apply_pdf_box_crop(pdf, page_idx, raw, box_name)?
    } else {
        raw
    };

    if text_filter == TextFilter::All {
        return Ok(cropped);
    }
    let mut builder = DisplayList::builder(cropped.bounds());
    for event in cropped.events() {
        let is_text = matches!(
            event,
            Event::FillText { .. }
                | Event::StrokeText { .. }
                | Event::ClipText { .. }
                | Event::ClipStrokeText { .. }
                | Event::IgnoreText { .. }
        );
        let keep = match text_filter {
            TextFilter::All => true,
            TextFilter::SkipText => !is_text,
            TextFilter::OnlyText => {
                is_text
                    || matches!(
                        event,
                        Event::ClipPath { .. }
                            | Event::PopClip
                            | Event::BeginGroup(_)
                            | Event::EndGroup
                            | Event::BeginLayer(_)
                            | Event::EndLayer
                    )
            }
        };
        if keep {
            builder.push(event.clone());
        }
    }
    Ok(Arc::new(builder.finish()))
}

fn apply_pdf_box_crop(
    pdf: &PdfDocument,
    page_idx: usize,
    list: Arc<DisplayList>,
    box_name: &str,
) -> CliResult<Arc<DisplayList>> {
    let key = match box_name.trim().to_ascii_lowercase().as_str() {
        "media" | "mediabox" => "MediaBox",
        "crop" | "cropbox" => "CropBox",
        "bleed" | "bleedbox" => "BleedBox",
        "trim" | "trimbox" => "TrimBox",
        "art" | "artbox" => "ArtBox",
        other => {
            return Err(CliError::usage(format!(
                "unknown page box {other:?}; expected MediaBox, CropBox, BleedBox, TrimBox, or ArtBox"
            )));
        }
    };
    let file = pdf.file();
    let page = file.page(page_idx)?;
    let geom = page.geometry(file);
    let pdf_rect = page
        .attribute(key)
        .and_then(|obj| {
            let resolved = file.resolve(obj);
            let arr = resolved.as_array()?;
            if arr.len() < 4 {
                return None;
            }
            let x0 = file.resolve(&arr[0]).as_f64()? as f32;
            let y0 = file.resolve(&arr[1]).as_f64()? as f32;
            let x1 = file.resolve(&arr[2]).as_f64()? as f32;
            let y1 = file.resolve(&arr[3]).as_f64()? as f32;
            let r = Rect::new(x0, y0, x1, y1);
            (!r.is_empty()).then_some(r)
        })
        .unwrap_or_else(|| page.media_box(file));
    let page_rect = geom.to_page().transform_rect(pdf_rect);
    if !page_rect.is_valid() || page_rect.is_empty() {
        return Ok(list);
    }
    let shift = Matrix::translate(-page_rect.x0, -page_rect.y0);
    let bounds = Rect::new(0.0, 0.0, page_rect.width(), page_rect.height());
    let mut builder = DisplayList::builder(bounds);
    let replay = ReplayOptions {
        transform: shift,
        area: Some(bounds),
        cancel: CancelToken::new(),
    };
    let _ = list.replay(&mut builder, &replay);
    Ok(Arc::new(builder.finish()))
}

fn parse_resolution(raw: Option<&str>) -> CliResult<(f32, f32)> {
    let Some(spec) = raw else {
        return Ok((72.0, 72.0));
    };
    let parse_one = |s: &str| -> CliResult<f32> {
        let v: f32 = s
            .trim()
            .parse()
            .map_err(|_| CliError::usage(format!("invalid DPI {spec:?}")))?;
        if !v.is_finite() || v <= 0.0 {
            return Err(CliError::usage(format!("DPI must be positive: {spec:?}")));
        }
        Ok(v)
    };
    if let Some((a, b)) = spec.split_once('x').or_else(|| spec.split_once(',')) {
        Ok((parse_one(a)?, parse_one(b)?))
    } else {
        let v = parse_one(spec)?;
        Ok((v, v))
    }
}

fn parse_aa(raw: Option<&str>) -> CliResult<(AntiAliasing, AntiAliasing)> {
    let Some(spec) = raw else {
        return Ok((AntiAliasing::Full, AntiAliasing::Full));
    };
    let to_aa = |s: &str| -> CliResult<AntiAliasing> {
        let bits: u32 = s
            .trim()
            .parse()
            .map_err(|_| CliError::usage(format!("invalid anti-aliasing level {spec:?}")))?;
        Ok(if bits == 0 {
            AntiAliasing::Off
        } else {
            AntiAliasing::Full
        })
    };
    if let Some((g, t)) = spec.split_once('/') {
        Ok((to_aa(g)?, to_aa(t)?))
    } else {
        let aa = to_aa(spec)?;
        Ok((aa, aa))
    }
}

fn parse_tint_arg(raw: Option<&str>) -> CliResult<Option<(ColorRgba8, ColorRgba8)>> {
    let Some(spec) = raw else {
        return Ok(None);
    };
    let (black_s, white_s) = spec
        .split_once(',')
        .ok_or_else(|| CliError::usage("--tint expects 'BLACK_HEX,WHITE_HEX'"))?;
    Ok(Some((parse_hex_rgb(black_s)?, parse_hex_rgb(white_s)?)))
}

fn compute_transform(
    bounds: Rect,
    dpi_x: f32,
    dpi_y: f32,
    rotation: f32,
    width: Option<u32>,
    height: Option<u32>,
    fit_exact: bool,
) -> Option<Matrix> {
    if width.is_none() && height.is_none() && (dpi_x - dpi_y).abs() < 1e-4 && rotation == 0.0 {
        return None;
    }
    let rot_m = Matrix::rotate(rotation);
    let rot_bounds = rot_m.transform_rect(bounds);
    let rw = rot_bounds.width().max(1.0);
    let rh = rot_bounds.height().max(1.0);

    let (sx, sy) = match (width, height) {
        (Some(w), Some(h)) if fit_exact => (w as f32 / rw, h as f32 / rh),
        (Some(w), Some(h)) => {
            let s = (w as f32 / rw).min(h as f32 / rh);
            (s, s)
        }
        (Some(w), None) => {
            let s = w as f32 / rw;
            (s, s)
        }
        (None, Some(h)) => {
            let s = h as f32 / rh;
            (s, s)
        }
        (None, None) => (dpi_x / 72.0, dpi_y / 72.0),
    };
    let scaled = rot_m.concat(Matrix::scale(sx, sy));
    let out_rect = scaled.transform_rect(bounds);
    if out_rect.is_valid() && !out_rect.is_infinite() {
        Some(scaled.concat(Matrix::translate(-out_rect.x0, -out_rect.y0)))
    } else {
        Some(scaled)
    }
}

fn render_banded_into_pixmap(
    renderer: &Renderer,
    list: &DisplayList,
    band_height: u32,
) -> CliResult<Pixmap> {
    let area = renderer.area(list);
    let mut assembled: Option<Pixmap> = None;
    renderer.render_bands(list, band_height.max(1), |band| {
        if let Some(ref mut whole) = assembled {
            whole.copy_from(&band)?;
        } else {
            let mut whole = Pixmap::new(
                area,
                band.format().clone(),
                renderer.options().limits.max_bitmap,
            )?;
            whole.set_resolution(band.resolution());
            whole.copy_from(&band)?;
            assembled = Some(whole);
        }
        Ok(())
    })?;
    assembled.ok_or_else(|| CliError::runtime("banded render produced no pixels"))
}

fn pixmap_raw_bytes(pixmap: &Pixmap) -> Vec<u8> {
    let area = pixmap.area();
    match pixmap.samples() {
        Samples::Eight(_) => {
            let mut out = Vec::with_capacity(
                (pixmap.width() as usize) * (pixmap.height() as usize) * pixmap.channels(),
            );
            for y in area.y0..area.y1 {
                if let Some(row) = pixmap.row_8(y) {
                    out.extend_from_slice(row);
                }
            }
            out
        }
        Samples::Sixteen(_) => {
            let mut out = Vec::with_capacity(
                (pixmap.width() as usize) * (pixmap.height() as usize) * pixmap.channels() * 2,
            );
            for y in area.y0..area.y1 {
                if let Some(row) = pixmap.row_16(y) {
                    for &v in row {
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                }
            }
            out
        }
    }
}

fn encode_pixmap_format(pixmap: &Pixmap, fmt: OutputFormat, mono: bool) -> CliResult<Vec<u8>> {
    let img = pixmap_to_image_data(pixmap)?;
    match fmt {
        OutputFormat::Png => Ok(png(&img)?),
        OutputFormat::Jpeg => Ok(jpeg(&img, 90)?),
        OutputFormat::Jpeg2000 => Ok(jpeg2000(&img, Jpeg2000Quality::Lossy(90))?),
        OutputFormat::Tiff => Ok(tiff(&img)?),
        OutputFormat::Pnm | OutputFormat::Pgm | OutputFormat::Ppm => encode_band_image(
            &img,
            if mono {
                BandFormat::Pbm
            } else {
                BandFormat::Pnm
            },
        ),
        OutputFormat::Pam => encode_band_image(&img, BandFormat::Pam),
        OutputFormat::Pbm => encode_band_image(&img, BandFormat::Pbm),
        OutputFormat::Pkm => encode_band_image(&img, BandFormat::Pkm),
        OutputFormat::Psd => encode_band_image(&img, BandFormat::Psd),
        _ => Err(CliError::runtime(format!(
            "format {} is not a direct raster format",
            fmt.name()
        ))),
    }
}

fn encode_band_image(img: &ImageData, fmt: BandFormat) -> CliResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = band_encoder(&mut out, fmt, img)?;
    for y in 0..img.height {
        if let Some(row) = img.row(y) {
            encoder.write_rows(row)?;
        }
    }
    encoder.finish()?;
    Ok(out)
}

const fn is_direct_raster_format(fmt: OutputFormat) -> bool {
    matches!(
        fmt,
        OutputFormat::Png
            | OutputFormat::Jpeg
            | OutputFormat::Jpeg2000
            | OutputFormat::Tiff
            | OutputFormat::Pnm
            | OutputFormat::Pgm
            | OutputFormat::Ppm
            | OutputFormat::Pam
            | OutputFormat::Pbm
            | OutputFormat::Pkm
            | OutputFormat::Psd
    )
}

const fn is_printer_or_cbz_format(fmt: OutputFormat) -> bool {
    matches!(
        fmt,
        OutputFormat::Pcl
            | OutputFormat::Pclm
            | OutputFormat::Pwg
            | OutputFormat::Urf
            | OutputFormat::PostScript
            | OutputFormat::Cbz
    )
}

fn normalize_writer_cs(cs: &str) -> &str {
    match cs.to_ascii_lowercase().as_str() {
        "m" | "mono" => "mono",
        "g" | "gray" | "grey" | "ga" | "grayalpha" => "gray",
        "cmyk" | "cmyka" | "cmykalpha" => "cmyk",
        _ => "rgb",
    }
}

/// Builds an OCR engine from an explicit local model directory, default local store, or falls
/// back to the built-in zero-download [`TemplateOcrEngine`].
pub(crate) fn build_ocr_engine(
    model_dir: Option<&str>,
    language: &LanguageSpec,
    limits: &Limits,
) -> CliResult<Box<dyn OcrEngine>> {
    let store = match model_dir {
        Some(dir) => {
            let mut s = ModelStore::new();
            s.add_directory(dir);
            s
        }
        None => ModelStore::with_default_paths(),
    };
    if store.load_bundle(language, limits).is_ok() {
        return Ok(Box::new(NeuralOcrEngine::new(store)));
    }
    if let Some(dir) = model_dir {
        return Err(CliError::runtime(format!(
            "no matching OCR model bundle for '{}' found in {:?}",
            language.canonical_string(),
            dir
        )));
    }
    Ok(Box::new(TemplateOcrEngine::builtin_latin()))
}

pub(crate) fn run_with_threads<R: Send>(
    threads: Option<usize>,
    work: impl FnOnce() -> R + Send,
) -> R {
    match threads {
        Some(n) if n > 0 => match rayon::ThreadPoolBuilder::new().num_threads(n).build() {
            Ok(pool) => pool.install(work),
            Err(_) => work(),
        },
        _ => work(),
    }
}

fn write_final_bytes(
    io: &mut RunIo<'_>,
    output_path: Option<&str>,
    bytes: &[u8],
    json_mode: bool,
) -> CliResult<()> {
    match output_path {
        Some(p) if is_null_output(p) => Ok(()),
        Some("-") | None => {
            if !json_mode {
                io.stdout.write_all(bytes)?;
                io.stdout.flush()?;
            }
            Ok(())
        }
        Some(path) => {
            let mut out = BufWriter::new(FsFile::create(path)?);
            out.write_all(bytes)?;
            out.flush()?;
            Ok(())
        }
    }
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} draw [options] <file> [pages...]\n\
         \n\
         Render pages to raster, print, vector, office, text, or OCR formats.\n\
         \n\
         Options:\n\
           -o <path>      Output file path (supports %d/%03d patterns or '-' for stdout)\n\
           -F <format>    Output format (png, pnm, pgm, ppm, pam, pbm, pkm, psd, jpeg, jp2,\n\
                          tiff, pwg, urf, pcl, pclm, ps, svg, pdf, cbz, txt, flat, html, xhtml,\n\
                          stext, stext.json, md, csv, trace, docx, odt, xlsx, ods, pptx, epub,\n\
                          ocr.txt, ocr.html, ocr.xhtml, ocr.stext, ocr.stext.json, ocr.trace, ocr.pdf)\n\
           -p <password>  Password for encrypted PDF documents\n\
           -r <dpi>       Resolution in DPI (default 72; supports XxY)\n\
           -R <degrees>   Clockwise rotation in degrees\n\
           -w <px>        Target width in pixels\n\
           -h <px>        Target height in pixels\n\
           -f             Fit exact -w and -h without preserving aspect ratio\n\
           -B <height>    Banded rendering strip height in pixels\n\
           -c <space>     Colorspace: mono, gray, grayalpha, rgb, rgbalpha, bgr, bgralpha,\n\
                          cmyk, cmykalpha, or icc:<profile>\n\
           -e <icc>       Proof ICC profile path\n\
           -G <gamma>     Apply gamma correction\n\
           -I             Invert output colors\n\
           -A <bits>      Anti-aliasing level (0=off, 1-8=on, or graphics/text e.g. 0/8)\n\
           -M <0|1|2>     Overprint mode (0=off, 1=simulate [default], 2=spot rendering)\n\
           -N             Disable ICC color management\n\
           -O <options>   Format/device option string (comma, ?query, or JSON)\n\
           -s <mft5>      Show extra stats: m=memory, f=features, t=timings, 5=MD5\n\
           -T <threads>   Number of worker threads for multi-page rendering\n\
           -L             Low-memory banded rendering mode\n\
           -m <bytes>     Memory limit (supports K/M/G suffix)\n\
           -K             Skip text (-KK renders text only)\n\
           -b <box>       Page box: MediaBox, CropBox, BleedBox, TrimBox, ArtBox\n\
           -y <cfg>       Select optional content layer configuration\n\
           -Y             List optional content layers to stderr\n\
           -z <layer>     Hide optional content layer(s)\n\
           -Z <layer>     Show optional content layer(s)\n\
           -W <pt>        Reflowable page width in points\n\
           -H <pt>        Reflowable page height in points\n\
           -S <pt>        Reflowable base font size in points\n\
           -U <css>       User CSS file for reflowable documents\n\
           -X             Disable document CSS styles\n\
           -t <lang>      OCR language(s), e.g. eng or eng+deu (alias: -l)\n\
           -d <dir>       Local OCR model directory (alias: --models)\n\
           -k <mode>      OCR deskew mode (auto, 0=off)\n\
           -D -P -a -i -q -v  Display/parallel/error/verbosity compatibility switches\n\
           --json         Emit machine-readable JSON summary to stdout",
        io.program
    )?;
    Ok(())
}
