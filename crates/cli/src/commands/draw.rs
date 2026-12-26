//! `rupdf draw` -- full `MuPDF`-compatible multi-format renderer, text extractor, and OCR runner.

use std::fs::{self, File as FsFile};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::time::Instant;

use rayon::prelude::*;
use rupdf::Document;
use rupdf_codec::crypto::md5;
use rupdf_codec::image::encode::{
    BandFormat, Jpeg2000Quality, band_encoder, jpeg, jpeg2000, png, tiff,
};
use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_color::{ColorSpace, ColorSpaceKind, IccProfile, SeparationBehavior, Separations};
use rupdf_core::options::Options;
use rupdf_core::{CancelToken, ColorRgba8, Limits, Matrix, Point, Quad, Rect};
use rupdf_display::{
    Device, DisplayList, Event, Group, Link, PageOptions, PageParts, PagedDocument, Paint,
    ReplayOptions, Tile, Usage,
};
use rupdf_font::Font;
use rupdf_ocr::{
    DEFAULT_LATIN_CHARSET, DeskewMode, LanguageSpec, ModelStore, NeuralOcrEngine,
    OcrDocumentResult, OcrEngine, OcrEngineKind, OcrError, OcrOptions, OcrResult, OcrScope,
    OcrWriteOptions, OcrsEngine, TemplateOcrEngine, ocr_display_list, write_ocr_output,
};
use rupdf_output::{OutputFormat, PageExtras, PagePattern, Sink, WriterOptions, create_writer};
use rupdf_pdf::content::{LayerState, LayerVisibility};
use rupdf_pdf::{ObjRef, PdfDocument};
use rupdf_render::{
    AlphaChannel, AntiAliasing, Background, Depth, Dithering, Halftone, OverprintMode, PixelFormat,
    Pixmap, RasterDevice, RenderOptions, Renderer, Samples, Screen, Splitting, autowarp, deskew,
};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{
    OpenOptionFlags, ParsedColorSpace, RunIo, TargetFormat, build_open_options, hex_lower,
    is_null_output, parse_byte_size, parse_colorspace, parse_hex_rgb, pixmap_to_image_data,
};
use crate::pages::parse_page_ranges;

/// Environment variable supplying an external neural OCR model directory when `--model-dir` is omitted.
pub(crate) const OCR_ENV_MODEL_DIR: &str = "RUPDF_OCR_MODEL_DIR";

/// Fail-fast error emitted when OCR runs without `--model-dir` / `RUPDF_OCR_MODEL_DIR` or explicit template mode.
pub(crate) const OCR_MODEL_DIR_REQUIRED_ERROR: &str = "OCR model directory required: pass --model-dir <dir> (or set RUPDF_OCR_MODEL_DIR) containing text-detection.rten and text-recognition.rten";

const DRAW_SHORT: &str = "qp:o:F:R:r:w:h:fB:c:e:G:Is:A:DiW:H:S:T:t:d:U:XLvPl:y:Yz:Z:M:NO:am:Kb:k:";

const DRAW_LONG: &[LongFlag] = &[
    LongFlag::value("models"),
    LongFlag::value("model-dir"),
    LongFlag::value("scope"),
    LongFlag::value("engine"),
    LongFlag::switch("template-ocr"),
    LongFlag::value("font"),
    LongFlag::value("tint"),
    LongFlag::switch("alpha"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
    LongFlag::value("notes"),
    LongFlag::value("tracked-changes"),
    LongFlag::switch("include-comments"),
    LongFlag::switch("include-hidden"),
    LongFlag::value("separations"),
    LongFlag::value("clip"),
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
    let save_alpha = parsed.has('a') || parsed.has_long("alpha");
    let no_display_list = parsed.has('D');
    let parallel_interpret = parsed.has('P');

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
    let explicit_band = parsed.parse_u32('B')?;
    if explicit_band == Some(0) {
        return Err(CliError::usage("band height -B must be at least 1"));
    }
    let band_height = explicit_band.or(if low_memory { Some(256) } else { None });
    let gamma = parsed.parse_f32('G')?;
    let invert = parsed.has('I');
    let tint = parse_tint_arg(parsed.long_value("tint"))?;

    let show_flags = parsed.values('s').join("");
    let show_timing = show_flags.contains('t');
    let show_memory = show_flags.contains('m');
    let show_features = show_flags.contains('f');
    let show_md5 = show_flags.contains('5');

    if let Some(sep_dir) = parsed.long_value("separations") {
        let Some(pdf) = custom_pdf.as_ref().or_else(|| doc.as_pdf()) else {
            return Err(CliError::usage("--separations requires a PDF document"));
        };
        let exported = crate::commands::phase19_20_cmds::export_separations(
            pdf,
            &selected_pages,
            dpi_x,
            Path::new(sep_dir),
            doc.cancel_token(),
        )?;
        if json_mode {
            let plates: Vec<Value> = exported
                .iter()
                .map(|p| {
                    json!({
                        "page": p.page + 1,
                        "plate": p.plate,
                        "path": p.path.display().to_string(),
                        "width": p.width,
                        "height": p.height,
                        "mean_coverage_pct": p.mean_coverage_pct,
                    })
                })
                .collect();
            io.write_json(&json!({
                "command": "draw-separations",
                "input": input_path,
                "output_dir": sep_dir,
                "plates": plates,
            }))?;
        } else if !quiet {
            writeln!(
                io.stdout,
                "Exported {} separation plate(s) to {sep_dir}",
                exported.len()
            )?;
        }
        if output_path.is_none() {
            return Ok(());
        }
    }

    if output_path.is_none() && show_flags.is_empty() && !parsed.has('Y') && !quiet && !json_mode {
        writeln!(
            io.stderr,
            "warning: neither -o nor -s specified; writing output to stdout"
        )?;
    }

    let (aa_graphics, aa_text) = parse_aa(parsed.value('A'))?;
    let threads = parsed.parse_u32('T')?.map(|n| n as usize);
    let mut spot_rendering = false;
    let mut overprint_mode = match parsed.value('M') {
        Some("0") => OverprintMode::Ignore,
        Some("2") => {
            spot_rendering = true;
            OverprintMode::Follow
        }
        Some("1") | None => OverprintMode::Follow,
        Some(other) => {
            return Err(CliError::usage(format!(
                "invalid overprint mode {other:?} for '-M'; expected 0, 1, or 2"
            )));
        }
    };

    let mut clip_rect = parsed
        .long_value("clip")
        .map(crate::commands::automation::parse_clip_rect)
        .transpose()?;

    let mut filtered_extra_opts: Vec<&str> = Vec::new();
    for group in parsed.values('O') {
        if let Some(spec) = group.trim().strip_prefix("clip=") {
            clip_rect = Some(crate::commands::automation::parse_clip_rect(spec)?);
            continue;
        }
        for tok in group.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match tok {
                "0" => {
                    spot_rendering = false;
                    overprint_mode = OverprintMode::Ignore;
                }
                "1" => {
                    spot_rendering = false;
                    overprint_mode = OverprintMode::Follow;
                }
                "2" => {
                    spot_rendering = true;
                    overprint_mode = OverprintMode::Follow;
                }
                other => filtered_extra_opts.push(other),
            }
        }
    }
    let extra_writer_opts = filtered_extra_opts.join(",");

    let mut colorspace = match parsed.value('c') {
        Some(cs_name) => parse_colorspace(cs_name)?,
        None => ParsedColorSpace {
            space: ColorSpace::device_rgb(),
            alpha: AlphaChannel::None,
            mono: false,
        },
    };
    if disable_icc && colorspace.space.kind() == ColorSpaceKind::Icc {
        colorspace.space = device_fallback_space(&colorspace.space);
    }
    if save_alpha && !colorspace.mono {
        colorspace.alpha = AlphaChannel::Premultiplied;
    }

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

    let clip_filter = match parsed.count('K') {
        0 => ClipFilter::None,
        1 => ClipFilter::DropTextClips,
        _ => ClipFilter::DropAllClips,
    };

    let page_box_name = parsed.value('b');

    if let TargetFormat::Standard(fmt) = target
        && !is_direct_raster_format(fmt)
    {
        validate_non_raster_flags(
            fmt,
            tint.is_some(),
            invert,
            gamma.is_some(),
            parsed.value('e').is_some(),
            parsed.value('c').is_some(),
            explicit_band.is_some(),
            save_alpha,
        )?;
    }

    let has_photo_post_opts = matches!(target, TargetFormat::Standard(fmt) if is_direct_raster_format(fmt))
        && has_direct_only_raster_opts(&extra_writer_opts);

    let started_total = Instant::now();
    let mut page_reports: Vec<Value> = Vec::with_capacity(selected_pages.len());
    let use_streaming_raster_writer = matches!(
        target,
        TargetFormat::Standard(fmt)
            if is_direct_raster_format(fmt)
                && (band_height.is_some()
                    || !extra_writer_opts.is_empty()
                    || colorspace.mono
                    || matches!(fmt, OutputFormat::Pbm | OutputFormat::Pgm | OutputFormat::Pkm))
                && !has_photo_post_opts
                && (!spot_rendering || can_stream_spots(fmt, &colorspace))
    ) && !no_display_list
        && gamma.is_none()
        && !invert
        && tint.is_none()
        && proof_space.is_none()
        && !(fit_exact && fit_width.is_some() && fit_height.is_some())
        && !show_md5
        && overprint_mode != OverprintMode::Ignore
        && parsed.value('c').is_none_or(is_writer_supported_cs);

    match target {
        TargetFormat::Ocr(ocr_fmt) => {
            let mut ocr_opts = if !extra_writer_opts.is_empty() {
                let (opts, warnings) = OcrOptions::parse(&extra_writer_opts)?;
                if !quiet {
                    for w in warnings {
                        writeln!(io.stderr, "warning: {w}")?;
                    }
                }
                opts
            } else {
                OcrOptions::default()
            };
            if let Some(ocr_lang) = parsed.value('t').or_else(|| parsed.value('l')) {
                ocr_opts.language = LanguageSpec::parse(ocr_lang)?;
            }
            if parsed.value('r').is_some() || extra_writer_opts.is_empty() {
                ocr_opts.dpi = dpi_x;
            }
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

            let ocr_pages = run_with_threads(threads, || {
                selected_pages
                    .par_iter()
                    .map(|&page_idx| {
                        let list = load_page_list(
                            &doc,
                            custom_pdf.as_ref(),
                            page_idx,
                            page_box_name,
                            clip_rect,
                            clip_filter,
                            disable_icc,
                        )?;
                        ocr_display_list(
                            page_idx,
                            list,
                            engine.as_ref(),
                            &ocr_opts,
                            custom_font.as_ref(),
                        )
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
            let mut write_opts = OcrWriteOptions::default();
            write_opts.layer_font = custom_font;
            let buf = write_ocr_output(&doc_result, ocr_fmt, Vec::new(), &write_opts)?;
            write_final_bytes(io, output_path, &buf, json_mode)?;
        }
        TargetFormat::Standard(fmt)
            if is_direct_raster_format(fmt) && !use_streaming_raster_writer =>
        {
            let (direct_opts, direct_warnings) =
                DirectRasterExtraOpts::parse(&extra_writer_opts, fmt, colorspace.mono)?;
            if !quiet {
                for warning in direct_warnings {
                    writeln!(io.stderr, "warning: {warning}")?;
                }
            }
            let effective_cs = if let Some(ref override_cs) = direct_opts.colorspace {
                override_cs.clone()
            } else if parsed.value('c').is_none() {
                match fmt {
                    OutputFormat::Pgm => ParsedColorSpace {
                        space: ColorSpace::device_gray(),
                        alpha: AlphaChannel::None,
                        mono: false,
                    },
                    OutputFormat::Pbm => ParsedColorSpace {
                        space: ColorSpace::device_gray(),
                        alpha: AlphaChannel::None,
                        mono: true,
                    },
                    OutputFormat::Pkm => ParsedColorSpace {
                        space: ColorSpace::device_cmyk(),
                        alpha: AlphaChannel::None,
                        mono: false,
                    },
                    _ => colorspace.clone(),
                }
            } else {
                colorspace.clone()
            };
            let eff_dpi_x = direct_opts.dpi_x.unwrap_or(dpi_x);
            let eff_dpi_y = direct_opts.dpi_y.unwrap_or(dpi_y);
            let eff_rotation = direct_opts.rotation.unwrap_or(rotation);
            let eff_width = direct_opts.width.or(fit_width);
            let eff_height = direct_opts.height.or(fit_height);
            let eff_band = direct_opts.band_height.or(band_height);
            let eff_spots = spot_rendering || direct_opts.spots;
            let eff_alpha = if direct_opts.alpha == Some(true) && !effective_cs.mono {
                AlphaChannel::Premultiplied
            } else {
                effective_cs.alpha
            };

            let pattern = output_path
                .filter(|p| *p != "-" && !is_null_output(p))
                .map(PagePattern::new);
            let discard_output = output_path.is_some_and(is_null_output)
                || (output_path.is_none() && (show_md5 || show_timing || json_mode));

            let render_with_list = |(seq, page_idx): (usize, usize),
                                    list: Arc<DisplayList>,
                                    t0: Instant|
             -> CliResult<(usize, PageRenderOutcome)> {
                let transform = compute_transform(
                    list.bounds(),
                    eff_dpi_x,
                    eff_dpi_y,
                    eff_rotation,
                    eff_width,
                    eff_height,
                    fit_exact,
                )
                .unwrap_or_else(|| {
                    let s = eff_dpi_x / 72.0;
                    Matrix::scale(s, s)
                });

                let mut render_opts = RenderOptions::default();
                render_opts.transform = transform;
                render_opts.space = effective_cs.space.clone();
                render_opts.proof_space = proof_space.clone();
                render_opts.overprint = overprint_mode;
                render_opts.alpha = eff_alpha;
                render_opts.depth = direct_opts.depth;
                render_opts.dithering = direct_opts.dithering;
                render_opts.background = if eff_alpha == AlphaChannel::Premultiplied {
                    Background::Transparent
                } else {
                    Background::Paper
                };
                render_opts.anti_aliasing = direct_opts.aa_graphics.unwrap_or(aa_graphics);
                render_opts.text_anti_aliasing = direct_opts.aa_text.unwrap_or(aa_text);
                if low_memory {
                    render_opts.splitting = Splitting::Whole;
                }
                render_opts.resolution = (eff_dpi_x, eff_dpi_y);
                render_opts.limits = doc.limits();
                if eff_spots {
                    render_opts.separations = collect_spot_separations(&list);
                }

                let renderer = Renderer::new(render_opts.clone());

                // Stream bands directly into band encoders when -B is requested without MD5 or
                // full-page photo/spot post-processing.
                if let Some(bh) = eff_band
                    && !show_md5
                    && !json_mode
                    && !direct_opts.autowarp
                    && !direct_opts.deskew
                    && !eff_spots
                    && !effective_cs.mono
                    && !matches!(fmt, OutputFormat::Pbm | OutputFormat::Pkm)
                    && let Some(band_fmt) = band_format_for(fmt, effective_cs.mono)
                {
                    let mut written_path: Option<String> = None;
                    let mut stdout_bytes: Vec<u8> = Vec::new();
                    let (width, height, channels, bytes_len, is_color) = if discard_output {
                        stream_bands_to_writer(
                            &renderer,
                            &list,
                            bh,
                            band_fmt,
                            gamma,
                            invert,
                            tint,
                            std::io::sink(),
                        )?
                    } else if let Some(ref pat) = pattern {
                        let dest = pat.page(seq + 1);
                        if let Some(parent) = dest.parent()
                            && !parent.as_os_str().is_empty()
                        {
                            fs::create_dir_all(parent)?;
                        }
                        let file_out = BufWriter::new(FsFile::create(&dest)?);
                        let meta = stream_bands_to_writer(
                            &renderer, &list, bh, band_fmt, gamma, invert, tint, file_out,
                        )?;
                        written_path = Some(dest.display().to_string());
                        meta
                    } else {
                        stream_bands_to_writer(
                            &renderer,
                            &list,
                            bh,
                            band_fmt,
                            gamma,
                            invert,
                            tint,
                            &mut stdout_bytes,
                        )?
                    };

                    return Ok((
                        page_idx,
                        PageRenderOutcome {
                            width,
                            height,
                            channels,
                            bytes_len,
                            is_color,
                            md5: None,
                            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                            written_path,
                            stdout_bytes,
                        },
                    ));
                }

                let mut pixmap = if no_display_list {
                    render_direct_to_device(&render_opts, &list)?
                } else if let Some(bh) = eff_band {
                    render_banded_into_pixmap(&renderer, &list, bh)?
                } else {
                    renderer.render(&list)?
                };
                if eff_spots
                    && !pixmap.format().spots.is_empty()
                    && !can_stream_spots(fmt, &effective_cs)
                {
                    pixmap = pixmap.flatten_spots(&render_opts.separations)?;
                }
                if direct_opts.deskew {
                    pixmap = deskew(&pixmap)?;
                }
                if direct_opts.autowarp
                    && let Some(warped) = autowarp(&pixmap)?
                {
                    pixmap = warped;
                }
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
                let bytes_len = pixel_bytes.len();
                let digest = if show_md5 || json_mode {
                    Some(hex_lower(&md5(&pixel_bytes)))
                } else {
                    None
                };
                drop(pixel_bytes);

                let width = pixmap.width();
                let height = pixmap.height();
                let channels = pixmap.channels();

                let mut written_path: Option<String> = None;
                let mut stdout_bytes: Vec<u8> = Vec::new();
                if !discard_output {
                    let encoded = encode_pixmap_format(
                        &pixmap,
                        fmt,
                        effective_cs.mono,
                        &direct_opts,
                        eff_dpi_x,
                    )?;
                    drop(pixmap);
                    if let Some(ref pat) = pattern {
                        let dest = pat.page(seq + 1);
                        if let Some(parent) = dest.parent()
                            && !parent.as_os_str().is_empty()
                        {
                            fs::create_dir_all(parent)?;
                        }
                        fs::write(&dest, &encoded)?;
                        written_path = Some(dest.display().to_string());
                    } else if output_path == Some("-") || output_path.is_none() {
                        stdout_bytes = encoded;
                    }
                }

                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                Ok((
                    page_idx,
                    PageRenderOutcome {
                        width,
                        height,
                        channels,
                        bytes_len,
                        is_color,
                        md5: digest,
                        elapsed_ms,
                        written_path,
                        stdout_bytes,
                    },
                ))
            };

            let render_fn =
                |(seq, page_idx): (usize, usize)| -> CliResult<(usize, PageRenderOutcome)> {
                    let t0 = Instant::now();
                    let list = load_page_list(
                        &doc,
                        custom_pdf.as_ref(),
                        page_idx,
                        page_box_name,
                        clip_rect,
                        clip_filter,
                        disable_icc,
                    )?;
                    render_with_list((seq, page_idx), list, t0)
                };

            let indexed_pages: Vec<(usize, usize)> =
                selected_pages.iter().copied().enumerate().collect();
            let use_parallel = indexed_pages.len() > 1 && threads != Some(1) && !parallel_interpret;

            let mut handle_outcome =
                |page_idx: usize, res: Result<PageRenderOutcome, CliError>| -> CliResult<()> {
                    let outcome = match res {
                        Ok(o) => o,
                        Err(err) if ignore_errors => {
                            if !quiet {
                                writeln!(io.stderr, "warning: page {}: {err}", page_idx + 1)?;
                            }
                            return Ok(());
                        }
                        Err(err) => return Err(err),
                    };

                    if !outcome.stdout_bytes.is_empty() && !json_mode {
                        io.stdout.write_all(&outcome.stdout_bytes)?;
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
                        "output": outcome.written_path,
                    }));
                    Ok(())
                };

            if use_parallel {
                let outcomes: Vec<(usize, Result<PageRenderOutcome, CliError>)> =
                    run_with_threads(threads, || {
                        indexed_pages
                            .par_iter()
                            .map(|&(seq, idx)| match render_fn((seq, idx)) {
                                Ok((i, out)) => (i, Ok(out)),
                                Err(err) => (idx, Err(err)),
                            })
                            .collect()
                    });
                for (page_idx, res) in outcomes {
                    handle_outcome(page_idx, res)?;
                }
            } else if parallel_interpret && indexed_pages.len() > 1 {
                std::thread::scope(|scope| -> CliResult<()> {
                    let (tx, rx) = sync_channel::<((usize, usize), CliResult<Arc<DisplayList>>)>(1);
                    let doc_ref = &doc;
                    let custom_pdf_ref = custom_pdf.as_ref();
                    let idx_slice = indexed_pages.as_slice();
                    scope.spawn(move || {
                        for &(seq, idx) in idx_slice {
                            let res = load_page_list(
                                doc_ref,
                                custom_pdf_ref,
                                idx,
                                page_box_name,
                                clip_rect,
                                clip_filter,
                                disable_icc,
                            );
                            if tx.send(((seq, idx), res)).is_err() {
                                break;
                            }
                        }
                    });
                    for ((seq, idx), list_res) in rx {
                        let t0 = Instant::now();
                        let res = list_res
                            .and_then(|list| render_with_list((seq, idx), list, t0))
                            .map(|(_, out)| out);
                        handle_outcome(idx, res)?;
                    }
                    Ok(())
                })?;
            } else {
                for &(seq, idx) in &indexed_pages {
                    let res = render_fn((seq, idx)).map(|(_, out)| out);
                    handle_outcome(idx, res)?;
                }
            }
        }
        TargetFormat::Standard(fmt) => {
            // Streaming DocumentWriter path: banded/-O raster formats plus PDF, SVG, PCL, PCLm,
            // PWG, URF, PS, CBZ, Text, HTML, XHTML, StextXml, StextJson, Markdown, CSV, Trace,
            // DOCX, ODT, XLSX, ODS, PPTX, EPUB.
            let mut opt_parts: Vec<String> = Vec::new();
            if is_printer_or_cbz_format(fmt) || is_direct_raster_format(fmt) {
                if parsed.value('r').is_some() {
                    opt_parts.push(format!("x-resolution={dpi_x},y-resolution={dpi_y}"));
                }
                if let Some(bh) = band_height {
                    opt_parts.push(format!("band-height={bh}"));
                }
                if let Some(w) = fit_width {
                    opt_parts.push(format!("width={w}"));
                }
                if let Some(h) = fit_height {
                    opt_parts.push(format!("height={h}"));
                }
                if let Some(cs) = parsed.value('c') {
                    opt_parts.push(format!("colorspace={}", normalize_writer_cs(cs)));
                }
                if is_direct_raster_format(fmt) && colorspace.alpha == AlphaChannel::Premultiplied {
                    opt_parts.push("alpha=yes".to_owned());
                }
                if spot_rendering && can_stream_spots(fmt, &colorspace) {
                    opt_parts.push("spots=yes".to_owned());
                }
                if parsed.value('A').is_some() {
                    let g_tok = aa_writer_token(aa_graphics);
                    let t_tok = aa_writer_token(aa_text);
                    opt_parts.push(format!("graphics={g_tok}"));
                    if t_tok != g_tok {
                        opt_parts.push(format!("text={t_tok}"));
                    }
                }
                if rotation != 0.0 {
                    opt_parts.push(format!("rotate={rotation}"));
                }
            } else if fmt == OutputFormat::Svg && parsed.value('r').is_some() {
                opt_parts.push(format!("resolution={dpi_x}"));
            }
            if !extra_writer_opts.is_empty() {
                opt_parts.push(extra_writer_opts);
            }
            let merged_opts = opt_parts.join(",");
            let mut writer_opts = if merged_opts.is_empty() {
                WriterOptions::default()
            } else {
                WriterOptions::from(Options::parse(&merged_opts)?)
            };
            writer_opts.limits = doc.limits();
            let writer_diagnostics = writer_opts.diagnostics.clone();

            let apply_vector_page_transform =
                matches!(
                    fmt,
                    OutputFormat::Svg
                        | OutputFormat::Pdf
                        | OutputFormat::Docx
                        | OutputFormat::Odt
                        | OutputFormat::Xlsx
                        | OutputFormat::Ods
                        | OutputFormat::Pptx
                        | OutputFormat::Epub
                ) && (fit_width.is_some() || fit_height.is_some() || rotation != 0.0);

            let discard_raster = is_direct_raster_format(fmt)
                && output_path.is_none()
                && (show_timing || show_memory || show_features || json_mode);
            let file_pattern = output_path
                .filter(|p| is_direct_raster_format(fmt) && *p != "-" && !is_null_output(p))
                .map(PagePattern::new);

            enum CollectedBuf {
                Facade(rupdf::SharedBuffer),
                Output(rupdf_output::SharedBuffer),
            }

            let (mut writer, mem_buf) = if fmt == OutputFormat::Pdf {
                let (sink, buf) = match output_path {
                    Some(p) if is_null_output(p) => (rupdf::Sink::stream(std::io::sink()), None),
                    Some("-") | None => {
                        let (s, b) = rupdf::Sink::memory();
                        (s, Some(CollectedBuf::Facade(b)))
                    }
                    Some(path) => (rupdf::Sink::path(PathBuf::from(path)), None),
                };
                (rupdf::create_writer(fmt, writer_opts, sink)?, buf)
            } else {
                let (sink, buf) = match output_path {
                    Some(p) if is_null_output(p) => (Sink::discard(), None),
                    None if discard_raster => (Sink::discard(), None),
                    Some("-") | None => {
                        let (s, b) = Sink::memory();
                        (s, Some(CollectedBuf::Output(b)))
                    }
                    Some(path) => (Sink::path(PathBuf::from(path)), None),
                };
                (create_writer(fmt, writer_opts, sink)?, buf)
            };
            let mut written_seq = 0_usize;
            let mut consume_stream_page = |page_idx: usize,
                                           list_res: CliResult<Arc<DisplayList>>,
                                           t0: Instant|
             -> CliResult<()> {
                let raw_list = match list_res {
                    Ok(list) => list,
                    Err(err) if ignore_errors => {
                        if !quiet {
                            writeln!(io.stderr, "warning: page {}: {err}", page_idx + 1)?;
                        }
                        return Ok(());
                    }
                    Err(err) => return Err(err),
                };
                let mut extras = PageExtras::default();
                if !is_direct_raster_format(fmt) {
                    extras.links = doc
                        .page(page_idx)
                        .and_then(|p| p.links())
                        .unwrap_or_default();
                }
                let list = if apply_vector_page_transform {
                    transform_vector_page(
                        &raw_list,
                        &mut extras.links,
                        fit_width,
                        fit_height,
                        fit_exact,
                        rotation,
                    )
                } else {
                    raw_list
                };
                if let Err(err) = writer.add_page_with(&list, &extras) {
                    if ignore_errors {
                        if !quiet {
                            writeln!(io.stderr, "warning: page {}: {err}", page_idx + 1)?;
                        }
                        return Ok(());
                    }
                    return Err(err.into());
                }
                written_seq += 1;
                let written_path = file_pattern
                    .as_ref()
                    .map(|pat| pat.page(written_seq).display().to_string());
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if !json_mode && !quiet {
                    if show_timing {
                        writeln!(io.stderr, "page {} {:.2}ms", page_idx + 1, elapsed_ms)?;
                    }
                    if verbose {
                        writeln!(io.stderr, "rendered page {}", page_idx + 1)?;
                    }
                }
                page_reports.push(json!({
                    "page": page_idx + 1,
                    "events": list.len(),
                    "elapsed_ms": elapsed_ms,
                    "output": written_path,
                }));
                Ok(())
            };

            if parallel_interpret && selected_pages.len() > 1 {
                std::thread::scope(|scope| -> CliResult<()> {
                    let (tx, rx) = sync_channel::<(usize, CliResult<Arc<DisplayList>>)>(1);
                    let doc_ref = &doc;
                    let custom_pdf_ref = custom_pdf.as_ref();
                    let pages_slice = selected_pages.as_slice();
                    scope.spawn(move || {
                        for &page_idx in pages_slice {
                            let res = load_page_list(
                                doc_ref,
                                custom_pdf_ref,
                                page_idx,
                                page_box_name,
                                clip_rect,
                                clip_filter,
                                disable_icc,
                            );
                            if tx.send((page_idx, res)).is_err() {
                                break;
                            }
                        }
                    });
                    for (page_idx, list_res) in rx {
                        consume_stream_page(page_idx, list_res, Instant::now())?;
                    }
                    Ok(())
                })?;
            } else {
                for &page_idx in &selected_pages {
                    let t0 = Instant::now();
                    let res = load_page_list(
                        &doc,
                        custom_pdf.as_ref(),
                        page_idx,
                        page_box_name,
                        clip_rect,
                        clip_filter,
                        disable_icc,
                    );
                    consume_stream_page(page_idx, res, t0)?;
                }
            }
            writer.finish()?;
            if !quiet {
                for warning in writer_diagnostics.take() {
                    writeln!(io.stderr, "warning: {warning}")?;
                }
            }

            if let Some(buf) = mem_buf {
                let data = match buf {
                    CollectedBuf::Facade(b) => b.take(),
                    CollectedBuf::Output(b) => b.take(),
                };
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

/// Clip/mask filtering triggered by `-K` (drop text clips) and `-KK` (drop all clips and soft masks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipFilter {
    None,
    DropTextClips,
    DropAllClips,
}

struct PageRenderOutcome {
    width: u32,
    height: u32,
    channels: usize,
    bytes_len: usize,
    is_color: bool,
    md5: Option<String>,
    elapsed_ms: f64,
    written_path: Option<String>,
    stdout_bytes: Vec<u8>,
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
    clip_rect: Option<Rect>,
    clip_filter: ClipFilter,
    disable_icc: bool,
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

    let boxed = if let Some(box_name) = page_box_name
        && let Some(pdf) = doc.as_pdf()
    {
        apply_pdf_box_crop(pdf, page_idx, raw, box_name)?
    } else {
        raw
    };

    let cropped = if let Some(rect) = clip_rect {
        apply_rect_crop(boxed, rect)
    } else {
        boxed
    };

    let icc_stripped = if disable_icc {
        strip_display_list_icc(&cropped)
    } else {
        cropped
    };

    if clip_filter == ClipFilter::None {
        return Ok(icc_stripped);
    }
    Ok(filter_display_list_clips(&icc_stripped, clip_filter))
}

fn device_fallback_space(space: &ColorSpace) -> ColorSpace {
    match space.components() {
        1 => ColorSpace::device_gray(),
        4 => ColorSpace::device_cmyk(),
        _ => ColorSpace::device_rgb(),
    }
}

fn strip_paint_icc(paint: &Paint) -> Paint {
    if paint.space.kind() == ColorSpaceKind::Icc {
        let mut out = paint.clone();
        out.space = device_fallback_space(&paint.space);
        out
    } else {
        paint.clone()
    }
}

/// Replaces ICC color spaces and drops `SetDefaultColorSpaces` events when `-N` is requested.
fn strip_display_list_icc(list: &DisplayList) -> Arc<DisplayList> {
    let mut builder = DisplayList::builder(list.bounds());
    for event in list.events() {
        match event {
            Event::SetDefaultColorSpaces(_) => {}
            Event::FillPath {
                path,
                rule,
                transform,
                paint,
            } => builder.push(Event::FillPath {
                path: Arc::clone(path),
                rule: *rule,
                transform: *transform,
                paint: strip_paint_icc(paint),
            }),
            Event::StrokePath {
                path,
                style,
                transform,
                paint,
            } => builder.push(Event::StrokePath {
                path: Arc::clone(path),
                style: Arc::clone(style),
                transform: *transform,
                paint: strip_paint_icc(paint),
            }),
            Event::FillText {
                text,
                transform,
                paint,
            } => builder.push(Event::FillText {
                text: Arc::clone(text),
                transform: *transform,
                paint: strip_paint_icc(paint),
            }),
            Event::StrokeText {
                text,
                style,
                transform,
                paint,
            } => builder.push(Event::StrokeText {
                text: Arc::clone(text),
                style: Arc::clone(style),
                transform: *transform,
                paint: strip_paint_icc(paint),
            }),
            Event::FillStencil {
                image,
                transform,
                paint,
            } => builder.push(Event::FillStencil {
                image: image.clone(),
                transform: *transform,
                paint: strip_paint_icc(paint),
            }),
            Event::BeginGroup(group)
                if group
                    .space
                    .as_ref()
                    .is_some_and(|s| s.kind() == ColorSpaceKind::Icc) =>
            {
                let mut g = (**group).clone();
                g.space = g.space.as_ref().map(device_fallback_space);
                builder.push(Event::BeginGroup(Arc::new(g)));
            }
            other => builder.push(other.clone()),
        }
    }
    Arc::new(builder.finish())
}

fn collect_spot_separations(list: &DisplayList) -> Separations {
    let mut spots = Separations::new();
    let mut add = |space: &ColorSpace| spots.add_space(space, SeparationBehavior::Spot);
    for event in list.events() {
        match event {
            Event::FillPath { paint, .. }
            | Event::StrokePath { paint, .. }
            | Event::FillText { paint, .. }
            | Event::StrokeText { paint, .. }
            | Event::FillStencil { paint, .. } => add(&paint.space),
            Event::FillShading { shading, .. } => add(&shading.space),
            Event::FillImage { image, .. } => {
                if let Some(space) = image.color_space() {
                    add(space);
                }
            }
            _ => {}
        }
    }
    spots
}

fn can_stream_spots(fmt: OutputFormat, colorspace: &ParsedColorSpace) -> bool {
    matches!(
        fmt,
        OutputFormat::Pam | OutputFormat::Psd | OutputFormat::Tiff
    ) && colorspace.space.kind() == ColorSpaceKind::Cmyk
        && !colorspace.mono
}

#[expect(
    clippy::too_many_arguments,
    reason = "format compatibility check across raster-only CLI flags"
)]
fn validate_non_raster_flags(
    fmt: OutputFormat,
    has_tint: bool,
    has_invert: bool,
    has_gamma: bool,
    has_proof: bool,
    has_colorspace: bool,
    has_band: bool,
    has_alpha: bool,
) -> CliResult<()> {
    let name = fmt.name();
    if has_tint {
        return Err(CliError::usage(format!(
            "--tint is not supported for {name} output"
        )));
    }
    if has_invert {
        return Err(CliError::usage(format!(
            "-I (invert) is not supported for {name} output"
        )));
    }
    if has_gamma {
        return Err(CliError::usage(format!(
            "-G (gamma) is not supported for {name} output"
        )));
    }
    if has_proof {
        return Err(CliError::usage(format!(
            "-e (proof ICC profile) is not supported for {name} output"
        )));
    }
    if !is_printer_or_cbz_format(fmt) {
        if has_colorspace {
            return Err(CliError::usage(format!(
                "-c (colorspace) is not supported for {name} output"
            )));
        }
        if has_band {
            return Err(CliError::usage(format!(
                "-B (band height) is not supported for {name} output"
            )));
        }
        if has_alpha {
            return Err(CliError::usage(format!(
                "-a/--alpha is not supported for {name} output"
            )));
        }
    }
    Ok(())
}

fn transform_vector_page(
    list: &Arc<DisplayList>,
    links: &mut [Link],
    fit_width: Option<u32>,
    fit_height: Option<u32>,
    fit_exact: bool,
    rotation: f32,
) -> Arc<DisplayList> {
    let bounds = list.bounds();
    if !bounds.is_valid() || bounds.is_infinite() || bounds.is_empty() {
        return Arc::clone(list);
    }
    let Some(matrix) = compute_transform(
        bounds, 72.0, 72.0, rotation, fit_width, fit_height, fit_exact,
    ) else {
        return Arc::clone(list);
    };
    let out_rect = matrix.transform_rect(bounds);
    let new_bounds = Rect::new(
        0.0,
        0.0,
        out_rect.width().max(1.0),
        out_rect.height().max(1.0),
    );
    for link in links {
        for quad in &mut link.areas {
            let map_pt = |p: Point| matrix.transform_point(p);
            *quad = Quad {
                ul: map_pt(quad.ul),
                ur: map_pt(quad.ur),
                ll: map_pt(quad.ll),
                lr: map_pt(quad.lr),
            };
        }
    }
    let mut builder = DisplayList::builder(new_bounds);
    let mut tile_depth = 0_usize;
    for event in list.events() {
        if tile_depth > 0 {
            match event {
                Event::BeginTile(_) => tile_depth += 1,
                Event::EndTile => tile_depth -= 1,
                _ => {}
            }
            builder.push(event.clone());
            continue;
        }
        let mapped = match event {
            Event::FillPath {
                path,
                rule,
                transform,
                paint,
            } => Event::FillPath {
                path: Arc::clone(path),
                rule: *rule,
                transform: transform.concat(matrix),
                paint: paint.clone(),
            },
            Event::StrokePath {
                path,
                style,
                transform,
                paint,
            } => Event::StrokePath {
                path: Arc::clone(path),
                style: Arc::clone(style),
                transform: transform.concat(matrix),
                paint: paint.clone(),
            },
            Event::ClipPath {
                path,
                rule,
                transform,
            } => Event::ClipPath {
                path: Arc::clone(path),
                rule: *rule,
                transform: transform.concat(matrix),
            },
            Event::ClipStrokePath {
                path,
                style,
                transform,
            } => Event::ClipStrokePath {
                path: Arc::clone(path),
                style: Arc::clone(style),
                transform: transform.concat(matrix),
            },
            Event::FillText {
                text,
                transform,
                paint,
            } => Event::FillText {
                text: Arc::clone(text),
                transform: transform.concat(matrix),
                paint: paint.clone(),
            },
            Event::StrokeText {
                text,
                style,
                transform,
                paint,
            } => Event::StrokeText {
                text: Arc::clone(text),
                style: Arc::clone(style),
                transform: transform.concat(matrix),
                paint: paint.clone(),
            },
            Event::ClipText { text, transform } => Event::ClipText {
                text: Arc::clone(text),
                transform: transform.concat(matrix),
            },
            Event::ClipStrokeText {
                text,
                style,
                transform,
            } => Event::ClipStrokeText {
                text: Arc::clone(text),
                style: Arc::clone(style),
                transform: transform.concat(matrix),
            },
            Event::IgnoreText { text, transform } => Event::IgnoreText {
                text: Arc::clone(text),
                transform: transform.concat(matrix),
            },
            Event::FillShading {
                shading,
                transform,
                alpha,
                params,
            } => Event::FillShading {
                shading: Arc::clone(shading),
                transform: transform.concat(matrix),
                alpha: *alpha,
                params: *params,
            },
            Event::FillImage {
                image,
                transform,
                alpha,
                params,
            } => Event::FillImage {
                image: image.clone(),
                transform: transform.concat(matrix),
                alpha: *alpha,
                params: *params,
            },
            Event::FillStencil {
                image,
                transform,
                paint,
            } => Event::FillStencil {
                image: image.clone(),
                transform: transform.concat(matrix),
                paint: paint.clone(),
            },
            Event::ClipStencil { image, transform } => Event::ClipStencil {
                image: image.clone(),
                transform: transform.concat(matrix),
            },
            Event::BeginMask(mask) => {
                let mut m = (**mask).clone();
                m.transform = m.transform.concat(matrix);
                Event::BeginMask(Arc::new(m))
            }
            Event::BeginGroup(group) => Event::BeginGroup(Arc::new(Group {
                area: group.area,
                transform: group.transform.concat(matrix),
                space: group.space.clone(),
                isolated: group.isolated,
                knockout: group.knockout,
                blend_mode: group.blend_mode,
                alpha: group.alpha,
            })),
            Event::BeginTile(tile) => {
                tile_depth = 1;
                Event::BeginTile(Arc::new(Tile {
                    area: tile.area,
                    cell: tile.cell,
                    x_step: tile.x_step,
                    y_step: tile.y_step,
                    transform: tile.transform.concat(matrix),
                    id: tile.id,
                }))
            }
            other => other.clone(),
        };
        builder.push(mapped);
    }
    Arc::new(builder.finish())
}

/// Filters clips/masks from `list` while maintaining an exact clip/mask depth stack so only the
/// `PopClip` / `EndMask` matching a dropped opener is suppressed and outer kept clips are never
/// prematurely popped.
pub(crate) fn filter_display_list_clips(list: &DisplayList, mode: ClipFilter) -> Arc<DisplayList> {
    let mut builder = DisplayList::builder(list.bounds());
    // Each entry records whether the clip/mask scope awaiting a future `PopClip` was kept (`true`)
    // or dropped (`false`).
    let mut clip_stack: Vec<bool> = Vec::new();
    // Nesting depth inside a dropped `BeginMask .. EndMask` definition (`-KK`).
    let mut dropped_mask_depth = 0_usize;

    for event in list.events() {
        if dropped_mask_depth > 0 {
            match event {
                Event::BeginMask(_) => dropped_mask_depth += 1,
                Event::EndMask => {
                    dropped_mask_depth -= 1;
                    if dropped_mask_depth == 0 {
                        // The finished soft mask would now act as an active clip in the outer
                        // stream until its matching `PopClip`; mark that `PopClip` for dropping.
                        clip_stack.push(false);
                    }
                }
                _ => {}
            }
            continue;
        }

        match event {
            Event::ClipText { .. } | Event::ClipStrokeText { .. } => {
                clip_stack.push(false);
            }
            Event::ClipPath { .. } | Event::ClipStrokePath { .. } | Event::ClipStencil { .. } => {
                let keep = mode != ClipFilter::DropAllClips;
                clip_stack.push(keep);
                if keep {
                    builder.push(event.clone());
                }
            }
            Event::BeginMask(_) => {
                if mode == ClipFilter::DropAllClips {
                    dropped_mask_depth = 1;
                } else {
                    clip_stack.push(true);
                    builder.push(event.clone());
                }
            }
            Event::PopClip => {
                if clip_stack.pop().unwrap_or(true) {
                    builder.push(Event::PopClip);
                }
            }
            _ => builder.push(event.clone()),
        }
    }
    Arc::new(builder.finish())
}

fn render_direct_to_device(opts: &RenderOptions, list: &DisplayList) -> CliResult<Pixmap> {
    let area = opts.area.unwrap_or_else(|| {
        let transformed = opts.transform.transform_rect(list.bounds());
        transformed.round_out()
    });
    let mut format = PixelFormat::new(opts.space.clone())
        .with_depth(opts.depth)
        .with_alpha(opts.alpha);
    format.spots = opts
        .separations
        .spots()
        .map(|s| s.name().to_owned())
        .collect();
    let mut pixmap = Pixmap::new(area, format, opts.limits.max_bitmap)?;
    pixmap.set_resolution(opts.resolution);
    pixmap.clear(opts.background);
    let mut single_opts = opts.clone();
    single_opts.splitting = Splitting::Whole;
    let mut device = RasterDevice::new(pixmap, single_opts)?;
    let replay = ReplayOptions {
        cancel: opts.cancel.clone(),
        ..ReplayOptions::default()
    };
    list.replay(&mut device, &replay)
        .map_err(|e| CliError::runtime(format!("direct rasterization failed: {e}")))?;
    device
        .finish()
        .map_err(|e| CliError::runtime(format!("direct rasterization finish failed: {e}")))?;
    Ok(device.into_pixmap())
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
    Ok(apply_rect_crop(list, page_rect))
}

fn apply_rect_crop(list: Arc<DisplayList>, rect: Rect) -> Arc<DisplayList> {
    if !rect.is_valid() || rect.is_empty() {
        return list;
    }
    let shift = Matrix::translate(-rect.x0, -rect.y0);
    let bounds = Rect::new(0.0, 0.0, rect.width(), rect.height());
    let mut builder = DisplayList::builder(bounds);
    let replay = ReplayOptions {
        transform: shift,
        area: Some(bounds),
        cancel: CancelToken::new(),
    };
    let _ = list.replay(&mut builder, &replay);
    Arc::new(builder.finish())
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
        let token = s.trim().to_ascii_lowercase();
        match token.as_str() {
            "off" | "none" => return Ok(AntiAliasing::Off),
            "cop" => return Ok(AntiAliasing::CenterOfPixel),
            "app" => return Ok(AntiAliasing::AnyPartOfPixel),
            _ => {}
        }
        let digits = token.strip_prefix("aa").unwrap_or(token.as_str());
        let bits: u32 = digits
            .parse()
            .map_err(|_| CliError::usage(format!("invalid anti-aliasing level {spec:?}")))?;
        match bits {
            0 => Ok(AntiAliasing::Off),
            1..=7 => Ok(AntiAliasing::Bits(bits as u8)),
            8 => Ok(AntiAliasing::Full),
            9 => Ok(AntiAliasing::CenterOfPixel),
            10 => Ok(AntiAliasing::AnyPartOfPixel),
            _ => Err(CliError::usage(format!(
                "invalid anti-aliasing level {spec:?}; expected 0..=10, cop, or app"
            ))),
        }
    };
    if let Some((g, t)) = spec.split_once('/') {
        if t.contains('/') {
            return Err(CliError::usage(format!(
                "invalid anti-aliasing level {spec:?}"
            )));
        }
        Ok((to_aa(g)?, to_aa(t)?))
    } else {
        let aa = to_aa(spec)?;
        Ok((aa, aa))
    }
}

const fn aa_writer_token(aa: AntiAliasing) -> &'static str {
    match aa {
        AntiAliasing::Off => "aa0",
        AntiAliasing::Bits(1) => "aa1",
        AntiAliasing::Bits(2) => "aa2",
        AntiAliasing::Bits(3) => "aa3",
        AntiAliasing::Bits(4) => "aa4",
        AntiAliasing::Bits(5) => "aa5",
        AntiAliasing::Bits(6) => "aa6",
        AntiAliasing::Bits(_) => "aa7",
        AntiAliasing::Full => "aa8",
        AntiAliasing::CenterOfPixel => "cop",
        AntiAliasing::AnyPartOfPixel => "app",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HalftoneMode {
    Ordered,
    Screen,
    Diffuse,
}

#[derive(Debug, Clone)]
struct DirectRasterExtraOpts {
    quality: Option<u8>,
    lossless: bool,
    depth: Depth,
    dithering: Dithering,
    halftone: HalftoneMode,
    spots: bool,
    autowarp: bool,
    deskew: bool,
    alpha: Option<bool>,
    colorspace: Option<ParsedColorSpace>,
    dpi_x: Option<f32>,
    dpi_y: Option<f32>,
    width: Option<u32>,
    height: Option<u32>,
    rotation: Option<f32>,
    band_height: Option<u32>,
    aa_graphics: Option<AntiAliasing>,
    aa_text: Option<AntiAliasing>,
}

impl Default for DirectRasterExtraOpts {
    fn default() -> Self {
        Self {
            quality: None,
            lossless: false,
            depth: Depth::Eight,
            dithering: Dithering::Off,
            halftone: HalftoneMode::Ordered,
            spots: false,
            autowarp: false,
            deskew: false,
            alpha: None,
            colorspace: None,
            dpi_x: None,
            dpi_y: None,
            width: None,
            height: None,
            rotation: None,
            band_height: None,
            aa_graphics: None,
            aa_text: None,
        }
    }
}

fn has_direct_only_raster_opts(extra: &str) -> bool {
    if extra.is_empty() {
        return false;
    }
    let Ok(opts) = Options::parse(extra) else {
        return false;
    };
    opts.get("autowarp").is_some() || opts.get("deskew").is_some()
}

impl DirectRasterExtraOpts {
    fn parse(extra: &str, fmt: OutputFormat, mono: bool) -> CliResult<(Self, Vec<String>)> {
        if extra.is_empty() {
            return Ok((Self::default(), Vec::new()));
        }
        let mut options = Options::parse(extra)?;
        let mut out = Self::default();
        if matches!(fmt, OutputFormat::Jpeg | OutputFormat::Jpeg2000)
            && let Some(q) = options.take_number("quality")?
        {
            let rounded = q.round();
            if !(1.0..=100.0).contains(&rounded) {
                return Err(CliError::usage(format!(
                    "invalid quality {q}; expected 1..=100"
                )));
            }
            out.quality = Some(rounded as u8);
        }
        if fmt == OutputFormat::Jpeg2000
            && let Some(l) = options.take_bool("lossless")?
        {
            out.lossless = l;
        }
        if let Some(d_str) = options.take_string("depth") {
            out.depth = match d_str.trim() {
                "8" => Depth::Eight,
                "16" if fmt != OutputFormat::Jpeg && !mono && fmt != OutputFormat::Pbm => {
                    Depth::Sixteen
                }
                _ => {
                    return Err(CliError::usage(format!(
                        "invalid depth {d_str:?} for {} output",
                        fmt.name()
                    )));
                }
            };
        }
        if options.take_bool("dither")? == Some(true) {
            out.dithering = Dithering::On;
        }
        if let Some(ht) = options.take_string("halftone") {
            out.halftone = match ht.trim().to_ascii_lowercase().as_str() {
                "ordered" => HalftoneMode::Ordered,
                "screen" => HalftoneMode::Screen,
                "diffuse" => HalftoneMode::Diffuse,
                _ => {
                    return Err(CliError::usage(format!(
                        "invalid halftone {ht:?}; expected ordered, screen, or diffuse"
                    )));
                }
            };
        }
        out.spots = options.take_bool("spots")?.unwrap_or(false);
        out.autowarp = options.take_bool("autowarp")?.unwrap_or(false);
        out.deskew = options.take_bool("deskew")?.unwrap_or(false);
        out.alpha = options.take_bool("alpha")?;
        if let Some(cs_str) = options.take_string("colorspace") {
            out.colorspace = Some(parse_colorspace(&cs_str)?);
        }
        let both_res = options.take_number("resolution")?.map(|v| v as f32);
        out.dpi_x = options
            .take_number("x-resolution")?
            .map(|v| v as f32)
            .or(both_res);
        out.dpi_y = options
            .take_number("y-resolution")?
            .map(|v| v as f32)
            .or(both_res);
        if let Some(w) = options.take_number("width")? {
            if !(1.0..=16_777_216.0).contains(&w) {
                return Err(CliError::usage(format!("invalid width {w}")));
            }
            out.width = Some(w as u32);
        }
        if let Some(h) = options.take_number("height")? {
            if !(1.0..=16_777_216.0).contains(&h) {
                return Err(CliError::usage(format!("invalid height {h}")));
            }
            out.height = Some(h as u32);
        }
        if let Some(rot) = options.take_number("rotate")? {
            out.rotation = Some(rot.rem_euclid(360.0) as f32);
        }
        if let Some(bh) = options.take_number("band-height")? {
            if bh < 1.0 {
                return Err(CliError::usage(format!("invalid band-height {bh}")));
            }
            out.band_height = Some(bh as u32);
        }
        if let Some(g_str) = options.take_string("graphics") {
            let (g_aa, _) = parse_aa(Some(&g_str))?;
            out.aa_graphics = Some(g_aa);
            out.aa_text = Some(g_aa);
        }
        if let Some(t_str) = options.take_string("text") {
            let (t_aa, _) = parse_aa(Some(&t_str))?;
            out.aa_text = Some(t_aa);
        }
        Ok((out, options.finish()))
    }
}

fn halftone_bitmap(
    pixmap: &Pixmap,
    mode: HalftoneMode,
    dpi: f32,
    cmyk_inks: bool,
) -> CliResult<rupdf_render::Bitmap> {
    match mode {
        HalftoneMode::Diffuse => Ok(pixmap.to_diffused_bitmap()?),
        HalftoneMode::Ordered => Ok(pixmap.to_bitmap(&Halftone::ordered())?),
        HalftoneMode::Screen => {
            let lpi = (dpi / 6.0).clamp(20.0, 150.0);
            let screens: Vec<Screen> = if cmyk_inks {
                [15.0, 75.0, 0.0, 45.0]
                    .into_iter()
                    .map(|angle| Screen {
                        lines_per_inch: lpi,
                        angle,
                    })
                    .collect()
            } else {
                vec![Screen {
                    lines_per_inch: lpi,
                    angle: 45.0,
                }]
            };
            Ok(pixmap.to_bitmap(&Halftone::screens(dpi, &screens))?)
        }
    }
}

fn encode_pixmap_format(
    pixmap: &Pixmap,
    fmt: OutputFormat,
    mono: bool,
    opts: &DirectRasterExtraOpts,
    dpi: f32,
) -> CliResult<Vec<u8>> {
    if fmt == OutputFormat::Pkm {
        let mut cmyk_pm = if pixmap.has_alpha() {
            pixmap.to_opaque()?
        } else {
            pixmap.clone()
        };
        if cmyk_pm.color_space().kind() != ColorSpaceKind::Cmyk {
            cmyk_pm = cmyk_pm.convert(
                &ColorSpace::device_cmyk(),
                rupdf_color::ColorParams::default(),
            )?;
        }
        let bitmap = halftone_bitmap(&cmyk_pm, opts.halftone, dpi, true)?;
        let samples = bitmap.width() as usize * bitmap.colorants();
        let mut data = Vec::with_capacity(samples * bitmap.height() as usize);
        for row in bitmap.data().chunks_exact(bitmap.stride()) {
            let bits = row
                .iter()
                .flat_map(|byte| (0..8_u32).map(move |i| byte << i));
            data.extend(
                bits.take(samples)
                    .map(|bit| if bit >= 0x80 { 255 } else { 0 }),
            );
        }
        let mut header = ImageData {
            width: bitmap.width(),
            height: bitmap.height(),
            bits_per_component: 8,
            model: SampleModel::Cmyk,
            alpha: AlphaMode::None,
            stride: 0,
            data,
            icc: None,
            dpi: Some(pixmap.resolution()),
            orientation: 1,
        };
        header.stride = header.row_bytes();
        return encode_band_image(&header, BandFormat::Pkm);
    }

    if mono || fmt == OutputFormat::Pbm {
        let mut gray_pm = if pixmap.has_alpha() {
            pixmap.to_opaque()?
        } else {
            pixmap.clone()
        };
        if !matches!(
            gray_pm.color_space().kind(),
            ColorSpaceKind::Gray | ColorSpaceKind::CalGray
        ) {
            gray_pm = gray_pm.convert(
                &ColorSpace::device_gray(),
                rupdf_color::ColorParams::default(),
            )?;
        }
        let bitmap = halftone_bitmap(&gray_pm, opts.halftone, dpi, false)?;
        let mut img = ImageData {
            width: bitmap.width(),
            height: bitmap.height(),
            bits_per_component: 1,
            model: SampleModel::Gray,
            alpha: AlphaMode::None,
            stride: bitmap.stride(),
            data: bitmap.data().to_vec(),
            icc: None,
            dpi: Some(pixmap.resolution()),
            orientation: 1,
        };
        img.stride = img.row_bytes();
        return match fmt {
            OutputFormat::Png => Ok(png(&img)?),
            OutputFormat::Tiff => Ok(tiff(&img)?),
            OutputFormat::Pbm | OutputFormat::Pnm | OutputFormat::Pgm | OutputFormat::Ppm => {
                encode_band_image(&img, BandFormat::Pnm)
            }
            _ => Err(CliError::usage(format!(
                "monochrome (-c mono) is not supported for {} output",
                fmt.name()
            ))),
        };
    }

    let converted;
    let src_pm = if fmt == OutputFormat::Pgm
        && !matches!(
            pixmap.color_space().kind(),
            ColorSpaceKind::Gray | ColorSpaceKind::CalGray
        ) {
        converted = pixmap.convert(
            &ColorSpace::device_gray(),
            rupdf_color::ColorParams::default(),
        )?;
        &converted
    } else {
        pixmap
    };

    let img = pixmap_to_image_data(src_pm)?;
    let quality = opts.quality.unwrap_or(90);
    match fmt {
        OutputFormat::Png => Ok(png(&img)?),
        OutputFormat::Jpeg => Ok(jpeg(&img, quality)?),
        OutputFormat::Jpeg2000 => Ok(jpeg2000(
            &img,
            if opts.lossless {
                Jpeg2000Quality::Lossless
            } else {
                Jpeg2000Quality::Lossy(quality)
            },
        )?),
        OutputFormat::Tiff => Ok(tiff(&img)?),
        OutputFormat::Pnm | OutputFormat::Pgm | OutputFormat::Ppm => {
            encode_band_image(&img, BandFormat::Pnm)
        }
        OutputFormat::Pam => encode_band_image(&img, BandFormat::Pam),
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

const fn band_format_for(fmt: OutputFormat, mono: bool) -> Option<BandFormat> {
    match fmt {
        OutputFormat::Png if !mono => Some(BandFormat::Png),
        OutputFormat::Pnm | OutputFormat::Pgm | OutputFormat::Ppm => Some(if mono {
            BandFormat::Pbm
        } else {
            BandFormat::Pnm
        }),
        OutputFormat::Pam => Some(BandFormat::Pam),
        OutputFormat::Pbm => Some(BandFormat::Pbm),
        OutputFormat::Pkm => Some(BandFormat::Pkm),
        OutputFormat::Psd if !mono => Some(BandFormat::Psd),
        _ => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "banded post-processing parameters"
)]
fn stream_bands_to_writer<W: Write>(
    renderer: &Renderer,
    list: &DisplayList,
    band_height: u32,
    band_fmt: BandFormat,
    gamma: Option<f32>,
    invert: bool,
    tint: Option<(ColorRgba8, ColorRgba8)>,
    mut sink: W,
) -> CliResult<(u32, u32, usize, usize, bool)> {
    let area = renderer.area(list);
    let total_w = area.width();
    let total_h = area.height();
    let opts = renderer.options();
    let model = match opts.space.kind() {
        ColorSpaceKind::Gray | ColorSpaceKind::CalGray => SampleModel::Gray,
        ColorSpaceKind::Rgb | ColorSpaceKind::CalRgb => SampleModel::Rgb,
        ColorSpaceKind::Cmyk => SampleModel::Cmyk,
        ColorSpaceKind::Lab => SampleModel::Lab,
        _ => SampleModel::Other(opts.space.components().min(255) as u8),
    };
    let alpha = match opts.alpha {
        AlphaChannel::None => AlphaMode::None,
        AlphaChannel::Premultiplied => AlphaMode::Premultiplied,
    };
    let bits_per_component = match opts.depth {
        Depth::Eight => 8,
        Depth::Sixteen => 16,
    };
    let channels = opts.space.components() + usize::from(opts.alpha != AlphaChannel::None);
    let is_color = !matches!(
        opts.space.kind(),
        ColorSpaceKind::Gray | ColorSpaceKind::CalGray
    );
    let mut header = ImageData {
        width: total_w,
        height: total_h,
        bits_per_component,
        model,
        alpha,
        stride: 0,
        data: Vec::new(),
        icc: None,
        dpi: Some(opts.resolution),
        orientation: 1,
    };
    header.stride = header.row_bytes();

    let mut total_bytes = 0_usize;
    let mut enc_err: Option<CliError> = None;
    {
        let mut encoder = band_encoder(&mut sink, band_fmt, &header)?;
        renderer.render_bands(list, band_height.max(1), |mut band| {
            if let Some(g) = gamma {
                band.gamma(g);
            }
            if invert {
                band.invert();
            }
            if let Some((black, white)) = tint {
                let _ = band.tint(black, white);
            }
            let img = match pixmap_to_image_data(&band) {
                Ok(i) => i,
                Err(err) => {
                    enc_err = Some(err);
                    return Err(rupdf_render::RenderError::Cancelled);
                }
            };
            total_bytes = total_bytes.saturating_add(img.data.len());
            for y in 0..img.height {
                if let Some(row) = img.row(y)
                    && let Err(err) = encoder.write_rows(row)
                {
                    enc_err = Some(err.into());
                    return Err(rupdf_render::RenderError::Cancelled);
                }
            }
            Ok(())
        })?;
        if let Some(err) = enc_err {
            return Err(err);
        }
        encoder.finish()?;
    }
    sink.flush()?;
    Ok((total_w, total_h, channels, total_bytes, is_color))
}

fn is_writer_supported_cs(cs: &str) -> bool {
    matches!(
        cs.trim().to_ascii_lowercase().as_str(),
        "m" | "mono"
            | "g"
            | "gray"
            | "grey"
            | "ga"
            | "grayalpha"
            | "greyalpha"
            | "rgb"
            | "rgba"
            | "rgbalpha"
            | "cmyk"
            | "cmyka"
            | "cmykalpha"
    )
}

fn normalize_writer_cs(cs: &str) -> &str {
    match cs.trim().to_ascii_lowercase().as_str() {
        "m" | "mono" => "mono",
        "g" | "gray" | "grey" | "ga" | "grayalpha" | "greyalpha" => "gray",
        "cmyk" | "cmyka" | "cmykalpha" => "cmyk",
        _ => "rgb",
    }
}

/// Resolves OCR model directories from `-d`, `--models`, `--model-dir`, or `RUPDF_OCR_MODEL_DIR`.
pub(crate) fn resolve_ocr_model_dirs(parsed: &ParsedArgs) -> Vec<PathBuf> {
    resolve_ocr_model_dirs_with_env(parsed, std::env::var_os(OCR_ENV_MODEL_DIR).as_deref())
}

/// Testable implementation of [`resolve_ocr_model_dirs`] accepting an explicit environment value.
pub(crate) fn resolve_ocr_model_dirs_with_env(
    parsed: &ParsedArgs,
    env_val: Option<&std::ffi::OsStr>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = parsed
        .values('d')
        .iter()
        .chain(parsed.long_values("models").iter())
        .chain(parsed.long_values("model-dir").iter())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();

    if dirs.is_empty()
        && let Some(os_val) = env_val
        && !os_val.is_empty()
    {
        for path in std::env::split_paths(os_val) {
            if !path.as_os_str().is_empty() && !dirs.contains(&path) {
                dirs.push(path);
            }
        }
    }
    dirs
}

/// Loads an optional `TrueType`/`OpenType` font file for OCR template synthesis or invisible text output.
pub(crate) fn load_optional_ocr_font(font_path: Option<&str>) -> CliResult<Option<Font>> {
    let Some(path) = font_path else {
        return Ok(None);
    };
    let font_bytes = fs::read(path)
        .map_err(|err| CliError::runtime(format!("cannot read font {path:?}: {err}")))?;
    Ok(Some(Font::from_bytes(font_bytes.into(), 0)?))
}

/// Parameters controlling CLI OCR engine selection and loading.
pub(crate) struct CliOcrEngineRequest<'a> {
    pub model_dirs: &'a [PathBuf],
    pub language: &'a LanguageSpec,
    pub engine_kind: OcrEngineKind,
    pub explicit_template: bool,
    pub custom_font: Option<&'a Font>,
    pub limits: &'a Limits,
}

fn build_template_ocr_engine(font: Option<&Font>) -> CliResult<Box<dyn OcrEngine>> {
    if let Some(font) = font {
        Ok(Box::new(TemplateOcrEngine::from_font(
            font,
            DEFAULT_LATIN_CHARSET,
        )?))
    } else {
        Ok(Box::new(TemplateOcrEngine::builtin_latin()))
    }
}

/// Builds an OCR engine from configured local `.rten` or `Safetensors` model directories, or fails
/// fast unless the caller explicitly requested [`TemplateOcrEngine`].
pub(crate) fn build_ocr_engine(
    req: &CliOcrEngineRequest<'_>,
) -> CliResult<(Box<dyn OcrEngine>, &'static str)> {
    if req.engine_kind == OcrEngineKind::Template || req.explicit_template {
        return Ok((build_template_ocr_engine(req.custom_font)?, "template"));
    }

    if req.model_dirs.is_empty() {
        if req.engine_kind == OcrEngineKind::Auto && req.custom_font.is_some() {
            return Ok((build_template_ocr_engine(req.custom_font)?, "template"));
        }
        return Err(CliError::runtime(OCR_MODEL_DIR_REQUIRED_ERROR));
    }

    match req.engine_kind {
        OcrEngineKind::Template => unreachable!("handled above"),
        OcrEngineKind::Ocrs => load_ocrs_from_dirs(req.model_dirs, req.language),
        OcrEngineKind::Neural => load_neural_from_dirs(req.model_dirs, req.language, req.limits),
        OcrEngineKind::Auto => {
            let mut partial_rten_err: Option<OcrError> = None;
            for dir in req.model_dirs {
                if OcrsEngine::has_model_files(dir, req.language) {
                    match OcrsEngine::from_dir(dir, req.language) {
                        Ok(engine) => return Ok((Box::new(engine), "ocrs")),
                        Err(err @ OcrError::ModelNotFound { .. }) => {
                            if partial_rten_err.is_none() {
                                partial_rten_err = Some(err);
                            }
                        }
                        Err(err) => return Err(CliError::from(err)),
                    }
                }
            }

            let mut store = ModelStore::new();
            for dir in req.model_dirs {
                store.add_directory(dir);
            }
            match store.load_bundle(req.language, req.limits) {
                Ok(_) => Ok((Box::new(NeuralOcrEngine::new(store)), "neural")),
                Err(OcrError::ModelNotInstalled { .. }) => {
                    if let Some(err) = partial_rten_err {
                        return Err(CliError::runtime(err.to_string()));
                    }
                    load_ocrs_from_dirs(req.model_dirs, req.language)
                }
                Err(err) => Err(CliError::from(err)),
            }
        }
    }
}

fn load_ocrs_from_dirs(
    model_dirs: &[PathBuf],
    language: &LanguageSpec,
) -> CliResult<(Box<dyn OcrEngine>, &'static str)> {
    let mut last_missing: Option<OcrError> = None;
    for dir in model_dirs {
        match OcrsEngine::from_dir(dir, language) {
            Ok(engine) => return Ok((Box::new(engine), "ocrs")),
            Err(err @ OcrError::ModelNotFound { .. }) => {
                last_missing = Some(err);
            }
            Err(err) => return Err(CliError::from(err)),
        }
    }
    match last_missing {
        Some(err) => Err(CliError::runtime(err.to_string())),
        None => Err(CliError::runtime(OCR_MODEL_DIR_REQUIRED_ERROR)),
    }
}

fn load_neural_from_dirs(
    model_dirs: &[PathBuf],
    language: &LanguageSpec,
    limits: &Limits,
) -> CliResult<(Box<dyn OcrEngine>, &'static str)> {
    let mut store = ModelStore::new();
    for dir in model_dirs {
        store.add_directory(dir);
    }
    store.load_bundle(language, limits)?;
    Ok((Box::new(NeuralOcrEngine::new(store)), "neural"))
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
           -a             Save alpha channel (alias: --alpha)\n\
           -D             Disable display-list tile splitting and render directly to device\n\
           -P             Overlap page display-list interpretation with rendering\n\
           -K             Disable text clipping (-KK disables all clipping and soft masks)\n\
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
           --notes <m>    Office slide notes placement: after, slide, or omit\n\
           --tracked-changes <m>  Office tracked changes: accept, reject, or markup\n\
           --include-comments     Include Office document comments\n\
           --include-hidden       Include hidden Office slides/sheets/text\n\
           -t <lang>      OCR language(s), e.g. eng or eng+deu (alias: -l)\n\
           -d <dir>       Local OCR model directory (aliases: --model-dir, --models)\n\
           --template-ocr Explicitly run synthetic offline template OCR without .rten models\n\
           -k <mode>      OCR deskew mode (auto, 0=off)\n\
           -i             Ignore per-page errors and continue\n\
           -q / -v        Quiet / verbose output\n\
           --json         Emit machine-readable JSON summary to stdout",
        io.program
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rupdf_core::Path as CorePath;
    use rupdf_display::{FillRule, Mask, MaskKind, Paint, Text};

    use super::*;

    #[test]
    fn clip_filter_preserves_outer_kept_clips_and_drops_matching_pops() {
        let mut p = CorePath::new();
        p.rect(Rect::new(10.0, 10.0, 90.0, 90.0));
        let path = Arc::new(p);
        let bounds = Rect::new(0.0, 0.0, 100.0, 100.0);

        let mut b = DisplayList::builder(bounds);
        // Outer path clip (kept under -K, dropped under -KK).
        b.push(Event::ClipPath {
            path: Arc::clone(&path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
        });
        // Inner text clip (dropped under both -K and -KK).
        b.push(Event::ClipText {
            text: Arc::new(Text::default()),
            transform: Matrix::IDENTITY,
        });
        b.push(Event::FillPath {
            path: Arc::clone(&path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.2),
        });
        // Pops inner ClipText.
        b.push(Event::PopClip);
        b.push(Event::FillPath {
            path: Arc::clone(&path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.5),
        });
        // Pops outer ClipPath.
        b.push(Event::PopClip);
        let list = b.finish();

        let filtered_k = filter_display_list_clips(&list, ClipFilter::DropTextClips);
        let events_k: Vec<&Event> = filtered_k.events().collect();
        // Expect: ClipPath, FillPath, FillPath, PopClip (exact 4 events, outer ClipPath stays open across both FillPaths!).
        assert_eq!(events_k.len(), 4);
        assert!(matches!(events_k[0], Event::ClipPath { .. }));
        assert!(matches!(events_k[1], Event::FillPath { .. }));
        assert!(matches!(events_k[2], Event::FillPath { .. }));
        assert!(matches!(events_k[3], Event::PopClip));

        // Now add a soft mask (BeginMask .. EndMask .. PopClip) and test -KK.
        let mut bm = DisplayList::builder(bounds);
        bm.push(Event::BeginMask(Arc::new(Mask {
            area: bounds,
            transform: Matrix::IDENTITY,
            kind: MaskKind::Alpha,
            transfer: None,
        })));
        bm.push(Event::ClipPath {
            path: Arc::clone(&path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
        });
        bm.push(Event::FillPath {
            path: Arc::clone(&path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(1.0),
        });
        bm.push(Event::PopClip);
        bm.push(Event::EndMask);
        // Visible page fill beneath the soft mask:
        bm.push(Event::FillPath {
            path: Arc::clone(&path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
        // Soft mask's matching PopClip:
        bm.push(Event::PopClip);
        let mask_list = bm.finish();

        let filtered_kk = filter_display_list_clips(&mask_list, ClipFilter::DropAllClips);
        let events_kk: Vec<&Event> = filtered_kk.events().collect();
        assert_eq!(events_kk.len(), 1);
        assert!(matches!(events_kk[0], Event::FillPath { .. }));
    }
}
