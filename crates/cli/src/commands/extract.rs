//! `rupdf extract` -- extract embedded images (including 16-bit PNGs, ICC profiles, inline
//! `BI..ID..EI` images, and scaled `/SMask`/`/Mask` alpha channels) and font programs from a PDF.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel, encode};
use rupdf_color::{ColorParams, ColorSpace, Converter};
use rupdf_core::CancelToken;
use rupdf_display::{ImageKind, ImageRequest, Raster, RasterSamples};
use rupdf_pdf::content::{Operation, OperationParser};
use rupdf_pdf::resource::Loader;
use rupdf_pdf::syntax::{Dict, File, ObjRef, Object, OpenOptions, Stream};
use serde_json::{Value, json};

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::{RunIo, build_loader_options};

const EXTRACT_SHORT: &str = "p:arN";
const EXTRACT_LONG: &[LongFlag] = &[
    LongFlag::value("out-dir"),
    LongFlag::value("font-dir"),
    LongFlag::value("cmap-dir"),
];

/// Runs the `extract` command.
///
/// Logs per-image / per-font extraction failures to `io.stderr` and continues extracting remaining
/// assets rather than aborting on the first damaged stream.
///
/// # Errors
///
/// Returns [`CliError`] if the PDF itself cannot be opened or the output directory cannot be created.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: EXTRACT_SHORT,
        long: EXTRACT_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        write_help(io)?;
        return Ok(());
    }

    let input_path = &parsed.positionals()[0];
    let filter_ids: HashSet<u32> = parsed.positionals()[1..]
        .iter()
        .map(|s| {
            s.parse::<u32>()
                .map_err(|_| CliError::usage(format!("invalid object number {s:?}")))
        })
        .collect::<CliResult<HashSet<u32>>>()?;

    let embed_alpha = parsed.has('a');
    let force_rgb = parsed.has('r');
    let disable_icc = parsed.has('N');
    let out_dir = PathBuf::from(parsed.long_value("out-dir").unwrap_or("."));
    fs::create_dir_all(&out_dir)?;

    let raw: Arc<[u8]> = fs::read(input_path)?.into();
    let file = File::open(
        raw,
        &OpenOptions {
            password: parsed.value('p').map(str::to_owned),
            ..OpenOptions::default()
        },
    )?;
    let loader = Loader::new(file.clone(), build_loader_options(&parsed)?);
    let cancel = CancelToken::new();

    let mut extracted: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut seen_fonts: HashSet<u32> = HashSet::new();

    let extract_cfg = ExtractImageConfig {
        out_dir: &out_dir,
        embed_alpha,
        force_rgb,
        disable_icc,
    };

    let empty_resources = Dict::new();

    for id in file.object_ids() {
        if !filter_ids.is_empty() && !filter_ids.contains(&id.number) {
            continue;
        }
        let obj = file.object(id);
        match &obj {
            Object::Stream(stream) => {
                let is_image = file
                    .get(&stream.dict, "Subtype")
                    .as_name()
                    .is_some_and(|n| *n == *"Image");
                if is_image {
                    let stem = format!("img-{:04}", id.number);
                    match extract_image(
                        &file,
                        &loader,
                        Some(id),
                        &stem,
                        stream,
                        &empty_resources,
                        &extract_cfg,
                        &cancel,
                    ) {
                        Ok(info) => {
                            if !json_mode {
                                writeln!(
                                    io.stdout,
                                    "extracting image {}",
                                    info["file"].as_str().unwrap_or("")
                                )?;
                            }
                            extracted.push(info);
                        }
                        Err(err) => {
                            let msg = format!("image object {}: {err}", id.number);
                            writeln!(io.stderr, "warning: failed to extract {msg}")?;
                            errors.push(msg);
                        }
                    }
                }
            }
            Object::Dict(dict) if dict.is_type("FontDescriptor") => {
                for (key, default_ext) in [
                    ("FontFile", "pfb"),
                    ("FontFile2", "ttf"),
                    ("FontFile3", "cff"),
                ] {
                    let Some(font_ref) = dict.get(key).and_then(Object::as_reference) else {
                        continue;
                    };
                    if !seen_fonts.insert(font_ref.number) {
                        continue;
                    }
                    if let Object::Stream(stream) = file.object(font_ref) {
                        match extract_font(&file, dict, font_ref, &stream, default_ext, &out_dir) {
                            Ok(info) => {
                                if !json_mode {
                                    writeln!(
                                        io.stdout,
                                        "extracting font {}",
                                        info["file"].as_str().unwrap_or("")
                                    )?;
                                }
                                extracted.push(info);
                            }
                            Err(err) => {
                                let msg = format!("font object {}: {err}", font_ref.number);
                                writeln!(io.stderr, "warning: failed to extract {msg}")?;
                                errors.push(msg);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Scan page content streams (and nested Form XObjects) for inline `BI ... ID ... EI` images
    // when extracting the document without an explicit indirect object filter.
    if filter_ids.is_empty() {
        let mut visited_forms: HashSet<u32> = HashSet::new();
        for page_idx in 0..file.page_count() {
            let Ok(page) = file.page(page_idx) else {
                continue;
            };
            let resources = page
                .attribute("Resources")
                .and_then(|obj| file.resolve(obj).as_dict().cloned())
                .unwrap_or_default();
            let content_bytes = collect_page_content_bytes(&file, page.dict());
            let mut inline_seq = 0_usize;
            scan_stream_for_inline_images(
                &file,
                &loader,
                &content_bytes,
                &resources,
                page_idx,
                &mut inline_seq,
                &mut visited_forms,
                &extract_cfg,
                &cancel,
                json_mode,
                io,
                &mut extracted,
                &mut errors,
            )?;
        }
    }

    if json_mode {
        io.write_json(&json!({
            "command": "extract",
            "input": input_path,
            "out_dir": out_dir.display().to_string(),
            "count": extracted.len(),
            "failed_count": errors.len(),
            "errors": errors,
            "extracted": extracted,
        }))?;
    }

    Ok(())
}

struct ExtractImageConfig<'a> {
    out_dir: &'a Path,
    embed_alpha: bool,
    force_rgb: bool,
    disable_icc: bool,
}

fn collect_page_content_bytes(file: &File, page_dict: &Dict) -> Vec<u8> {
    let Some(contents_obj) = page_dict.get("Contents") else {
        return Vec::new();
    };
    match file.resolve(contents_obj) {
        Object::Stream(st) => file.stream_bytes(&st).data,
        Object::Array(items) => {
            let mut combined = Vec::new();
            for item in items.iter() {
                if let Object::Stream(st) = file.resolve(item) {
                    if !combined.is_empty() {
                        combined.push(b'\n');
                    }
                    combined.extend_from_slice(&file.stream_bytes(&st).data);
                }
            }
            combined
        }
        _ => Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_stream_for_inline_images(
    file: &File,
    loader: &Loader,
    content_bytes: &[u8],
    resources: &Dict,
    page_idx: usize,
    inline_seq: &mut usize,
    visited_forms: &mut HashSet<u32>,
    cfg: &ExtractImageConfig<'_>,
    cancel: &CancelToken,
    json_mode: bool,
    io: &mut RunIo<'_>,
    extracted: &mut Vec<Value>,
    errors: &mut Vec<String>,
) -> CliResult<()> {
    if content_bytes.is_empty() {
        return Ok(());
    }
    for op in OperationParser::new(content_bytes, 64) {
        match op {
            Operation::InlineImage(inline_stream) => {
                *inline_seq += 1;
                let stem = format!("img-p{:04}-inline-{:04}", page_idx + 1, *inline_seq);
                match extract_image(
                    file,
                    loader,
                    None,
                    &stem,
                    &inline_stream,
                    resources,
                    cfg,
                    cancel,
                ) {
                    Ok(mut info) => {
                        if let Some(map) = info.as_object_mut() {
                            map.insert("inline".to_owned(), Value::Bool(true));
                            map.insert("page".to_owned(), json!(page_idx + 1));
                        }
                        if !json_mode {
                            writeln!(
                                io.stdout,
                                "extracting inline image {}",
                                info["file"].as_str().unwrap_or("")
                            )?;
                        }
                        extracted.push(info);
                    }
                    Err(err) => {
                        let msg = format!(
                            "inline image {} on page {}: {err}",
                            *inline_seq,
                            page_idx + 1
                        );
                        writeln!(io.stderr, "warning: failed to extract {msg}")?;
                        errors.push(msg);
                    }
                }
            }
            Operation::XObject(ref xobj_name) => {
                let Some(xobjects) = resources
                    .get("XObject")
                    .and_then(|o| file.resolve(o).as_dict().cloned())
                else {
                    continue;
                };
                let Some(target) = xobjects.get_bytes(xobj_name.as_bytes()) else {
                    continue;
                };
                if let Some(form_id) = target.as_reference()
                    && !visited_forms.insert(form_id.number)
                {
                    continue;
                }
                let Object::Stream(form_stream) = file.resolve(target) else {
                    continue;
                };
                let is_form = file
                    .get(&form_stream.dict, "Subtype")
                    .as_name()
                    .is_some_and(|n| *n == *"Form");
                if !is_form {
                    continue;
                }
                let form_res = form_stream
                    .dict
                    .get("Resources")
                    .and_then(|o| file.resolve(o).as_dict().cloned())
                    .unwrap_or_else(|| resources.clone());
                let form_bytes = file.stream_bytes(&form_stream).data;
                scan_stream_for_inline_images(
                    file,
                    loader,
                    &form_bytes,
                    &form_res,
                    page_idx,
                    inline_seq,
                    visited_forms,
                    cfg,
                    cancel,
                    json_mode,
                    io,
                    extracted,
                    errors,
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Extracts raw ICC profile bytes from `/ColorSpace [/ICCBased <stream>]` (including named
/// `/ColorSpace` entries in `resources` and `/Indexed` base spaces).
fn extract_stream_icc_bytes(file: &File, dict: &Dict, resources: &Dict) -> Option<Vec<u8>> {
    let cs_entry = dict.get("ColorSpace").or_else(|| dict.get("CS"))?;
    resolve_icc_from_cs_object(file, cs_entry, resources, 0)
}

fn resolve_icc_from_cs_object(
    file: &File,
    cs_obj: &Object,
    resources: &Dict,
    depth: usize,
) -> Option<Vec<u8>> {
    if depth > 4 {
        return None;
    }
    let resolved = file.resolve(cs_obj);
    match &resolved {
        Object::Name(name) => {
            let cs_map = resources
                .get("ColorSpace")
                .and_then(|o| file.resolve(o).as_dict().cloned())?;
            let mapped = cs_map.get_bytes(name.as_bytes())?;
            resolve_icc_from_cs_object(file, mapped, resources, depth + 1)
        }
        Object::Array(items) => {
            let kind = file.resolve(items.first()?).as_name()?.as_bytes().to_vec();
            if kind == b"ICCBased" {
                let Object::Stream(icc_stream) = file.resolve(items.get(1)?) else {
                    return None;
                };
                let data = file.stream_bytes(&icc_stream).data;
                (!data.is_empty()).then_some(data)
            } else if kind == b"Indexed" {
                resolve_icc_from_cs_object(file, items.get(1)?, resources, depth + 1)
            } else {
                None
            }
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_image(
    file: &File,
    loader: &Loader,
    id: Option<ObjRef>,
    stem: &str,
    stream: &Arc<Stream>,
    resources: &Dict,
    cfg: &ExtractImageConfig<'_>,
    cancel: &CancelToken,
) -> CliResult<Value> {
    let out_dir = cfg.out_dir;
    let embed_alpha = cfg.embed_alpha;
    let force_rgb = cfg.force_rgb;
    let disable_icc = cfg.disable_icc;
    let partly = file.stream_partly_decoded(stream);
    let has_smask = stream.dict.contains_key("SMask");
    let has_mask = stream.dict.contains_key("Mask");
    let icc_bytes = if disable_icc {
        None
    } else {
        extract_stream_icc_bytes(file, &stream.dict, resources)
    };

    // Pass through untouched JPEG / JPEG 2000 when no RGB conversion or mask compositing is needed.
    if !force_rgb && !(embed_alpha && (has_smask || has_mask)) {
        match partly.image.as_ref().map(|f| f.name.as_bytes()) {
            Some(b"DCTDecode") => {
                let path = out_dir.join(format!("{stem}.jpg"));
                fs::write(&path, &partly.decoded.data)?;
                let icc_file = write_optional_icc_sidecar(out_dir, stem, icc_bytes.as_deref())?;
                return Ok(json!({
                    "kind": "image",
                    "object": id.map(|r| r.number),
                    "format": "jpeg",
                    "file": path.display().to_string(),
                    "icc_file": icc_file,
                    "bytes": partly.decoded.data.len(),
                }));
            }
            Some(b"JPXDecode") => {
                let path = out_dir.join(format!("{stem}.jp2"));
                fs::write(&path, &partly.decoded.data)?;
                let icc_file = write_optional_icc_sidecar(out_dir, stem, icc_bytes.as_deref())?;
                return Ok(json!({
                    "kind": "image",
                    "object": id.map(|r| r.number),
                    "format": "jp2",
                    "file": path.display().to_string(),
                    "icc_file": icc_file,
                    "bytes": partly.decoded.data.len(),
                }));
            }
            _ => {}
        }
    }

    let label = id.map_or_else(|| stem.to_owned(), |r| r.number.to_string());
    let image = loader
        .image(stream, resources)
        .map_err(|err| CliError::runtime(format!("image {label}: {err}")))?;
    let req = ImageRequest {
        reduce: 0,
        limit: file.limits().max_bitmap,
    };
    let raster = image
        .decode(req, cancel)
        .map_err(|err| CliError::runtime(format!("decode image {label}: {err}")))?;

    let src_space = match image.kind() {
        ImageKind::Color(space) if !disable_icc => space.clone(),
        ImageKind::Color(space) => match space.components() {
            1 => ColorSpace::device_gray(),
            4 => ColorSpace::device_cmyk(),
            _ => ColorSpace::device_rgb(),
        },
        ImageKind::Stencil => ColorSpace::device_gray(),
    };

    let width = raster.width;
    let height = raster.height;
    let pixels = (width as usize).saturating_mul(height as usize);
    let src_comps = usize::from(raster.components);
    let is_16bit = matches!(raster.samples, RasterSamples::Sixteen(_));
    let bpc: u8 = if is_16bit { 16 } else { 8 };

    // Resolve optional alpha plane (in u16 0..=65535 so both 8-bit and 16-bit paths stay exact):
    // 1. `/SMask` soft mask stream (bilinearly scaled if dimensions differ from base image),
    // 2. Explicit `/Mask` image stream (nearest-neighbor scaled if dimensions differ),
    // 3. Color-key `/Mask` alpha already decoded into `raster.has_alpha`.
    let mut alpha_u16: Option<Vec<u16>> = None;
    if embed_alpha {
        if let Some(smask) = image.soft_mask()
            && let Ok(mask_raster) = smask.decode(req, cancel)
        {
            alpha_u16 = Some(resample_mask_to_u16(&mask_raster, width, height, true));
        } else if let Object::Stream(ref mask_stream) = file.get(&stream.dict, "Mask")
            && let Ok(mask_img) = loader.image(mask_stream, resources)
            && let Ok(mask_raster) = mask_img.decode(req, cancel)
        {
            alpha_u16 = Some(resample_mask_to_u16(&mask_raster, width, height, false));
        } else if raster.has_alpha {
            alpha_u16 = Some(extract_inline_raster_alpha_u16(&raster));
        }
    }

    let need_rgb_for_cmyk_alpha = alpha_u16.is_some() && src_comps == 4;
    let convert_to_rgb = force_rgb || need_rgb_for_cmyk_alpha || !matches!(src_comps, 1 | 3 | 4);
    // Keep embedded ICC profile only when the samples remain in their native color space.
    let preserved_icc = if convert_to_rgb { None } else { icc_bytes };

    let (out_model, out_comps) = if convert_to_rgb {
        (SampleModel::Rgb, 3_usize)
    } else {
        match src_comps {
            1 => (SampleModel::Gray, 1),
            4 => (SampleModel::Cmyk, 4),
            _ => (SampleModel::Rgb, 3),
        }
    };

    let alpha_mode = if alpha_u16.is_some() {
        AlphaMode::Straight
    } else {
        AlphaMode::None
    };
    let total_channels = out_comps + usize::from(alpha_mode != AlphaMode::None);
    let bytes_per_sample = if is_16bit { 2 } else { 1 };
    let stride = (width as usize) * total_channels * bytes_per_sample;
    let mut out_bytes = Vec::with_capacity(pixels * total_channels * bytes_per_sample);

    if is_16bit {
        let RasterSamples::Sixteen(ref samples_16) = raster.samples else {
            unreachable!()
        };
        let step = src_comps + usize::from(raster.has_alpha);
        if convert_to_rgb {
            let conv = Converter::new(
                &src_space,
                &ColorSpace::device_rgb(),
                ColorParams::default(),
            )?;
            let mut in_f = vec![0.0_f32; src_comps];
            let mut rgb_f = [0.0_f32; 3];
            for (px_idx, chunk) in samples_16.chunks_exact(step).take(pixels).enumerate() {
                for (dst, &s) in in_f.iter_mut().zip(&chunk[..src_comps]) {
                    *dst = f32::from(s) / 65535.0;
                }
                conv.convert(&in_f, &mut rgb_f);
                for &c in &rgb_f {
                    let q = (c.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
                    out_bytes.extend_from_slice(&q.to_be_bytes());
                }
                if let Some(ref a_plane) = alpha_u16 {
                    let a = a_plane.get(px_idx).copied().unwrap_or(65535);
                    out_bytes.extend_from_slice(&a.to_be_bytes());
                }
            }
        } else {
            for (px_idx, chunk) in samples_16.chunks_exact(step).take(pixels).enumerate() {
                for &s in &chunk[..src_comps] {
                    out_bytes.extend_from_slice(&s.to_be_bytes());
                }
                if let Some(ref a_plane) = alpha_u16 {
                    let a = a_plane.get(px_idx).copied().unwrap_or(65535);
                    out_bytes.extend_from_slice(&a.to_be_bytes());
                }
            }
        }
    } else {
        let RasterSamples::Eight(ref samples_8) = raster.samples else {
            unreachable!()
        };
        let step = src_comps + usize::from(raster.has_alpha);
        let mut color_8 = if convert_to_rgb {
            let conv = Converter::new(
                &src_space,
                &ColorSpace::device_rgb(),
                ColorParams::default(),
            )?;
            let mut stripped = Vec::with_capacity(pixels * src_comps);
            for chunk in samples_8.chunks_exact(step).take(pixels) {
                stripped.extend_from_slice(&chunk[..src_comps]);
            }
            let mut rgb = vec![0_u8; pixels * 3];
            conv.convert_samples_8(&stripped, &mut rgb);
            rgb
        } else if raster.has_alpha {
            let mut stripped = Vec::with_capacity(pixels * src_comps);
            for chunk in samples_8.chunks_exact(step).take(pixels) {
                stripped.extend_from_slice(&chunk[..src_comps]);
            }
            stripped
        } else {
            samples_8.clone()
        };

        if let Some(ref a_plane) = alpha_u16 {
            for i in 0..pixels {
                let start = i * out_comps;
                out_bytes.extend_from_slice(&color_8[start..start + out_comps]);
                let a16 = a_plane.get(i).copied().unwrap_or(65535);
                out_bytes.push(((u32::from(a16) + 128) / 257) as u8);
            }
        } else {
            out_bytes = std::mem::take(&mut color_8);
        }
    }

    let has_embedded_icc = preserved_icc.is_some();
    let mut icc_sidecar: Option<String> = None;
    let img_data = ImageData {
        width,
        height,
        bits_per_component: bpc,
        model: out_model.clone(),
        alpha: alpha_mode,
        stride,
        data: out_bytes,
        icc: if out_model == SampleModel::Cmyk {
            None
        } else {
            preserved_icc.clone()
        },
        dpi: None,
        orientation: 1,
    };

    let (ext, bytes) = if out_model == SampleModel::Cmyk {
        let mut buf = Vec::new();
        let mut enc = encode::band_encoder(&mut buf, encode::BandFormat::Pam, &img_data)?;
        for y in 0..img_data.height {
            if let Some(row) = img_data.row(y) {
                enc.write_rows(row)?;
            }
        }
        enc.finish()?;
        icc_sidecar = write_optional_icc_sidecar(out_dir, stem, preserved_icc.as_deref())?;
        ("pam", buf)
    } else {
        ("png", encode::png(&img_data)?)
    };

    let path = out_dir.join(format!("{stem}.{ext}"));
    fs::write(&path, &bytes)?;

    Ok(json!({
        "kind": "image",
        "object": id.map(|r| r.number),
        "width": width,
        "height": height,
        "bits_per_component": bpc,
        "has_alpha": alpha_mode != AlphaMode::None,
        "has_icc": has_embedded_icc,
        "icc_file": icc_sidecar,
        "format": ext,
        "file": path.display().to_string(),
        "bytes": bytes.len(),
    }))
}

fn write_optional_icc_sidecar(
    out_dir: &Path,
    stem: &str,
    icc: Option<&[u8]>,
) -> CliResult<Option<String>> {
    let Some(bytes) = icc else {
        return Ok(None);
    };
    let path = out_dir.join(format!("{stem}.icc"));
    fs::write(&path, bytes)?;
    Ok(Some(path.display().to_string()))
}

fn extract_inline_raster_alpha_u16(raster: &Raster) -> Vec<u16> {
    let comps = usize::from(raster.components);
    let step = comps + usize::from(raster.has_alpha);
    let pixels = (raster.width as usize).saturating_mul(raster.height as usize);
    match &raster.samples {
        RasterSamples::Eight(v) => v
            .chunks_exact(step)
            .take(pixels)
            .map(|px| u16::from(*px.last().unwrap_or(&255)) * 257)
            .collect(),
        RasterSamples::Sixteen(v) => v
            .chunks_exact(step)
            .take(pixels)
            .map(|px| *px.last().unwrap_or(&65535))
            .collect(),
    }
}

/// Extracts single-channel mask opacity in `0..=65535` and scales it to `(dst_w, dst_h)` using
/// bilinear interpolation (`bilinear == true`, for `/SMask`) or nearest-neighbor (`bilinear == false`,
/// for 1-bit stencil `/Mask`).
pub(crate) fn resample_mask_to_u16(
    mask: &Raster,
    dst_w: u32,
    dst_h: u32,
    bilinear: bool,
) -> Vec<u16> {
    let mw = mask.width.max(1) as usize;
    let mh = mask.height.max(1) as usize;
    let step = (usize::from(mask.components) + usize::from(mask.has_alpha)).max(1);
    let src_u16: Vec<u16> = match &mask.samples {
        RasterSamples::Eight(v) => v
            .chunks_exact(step)
            .take(mw * mh)
            .map(|px| u16::from(px[0]) * 257)
            .collect(),
        RasterSamples::Sixteen(v) => v.chunks_exact(step).take(mw * mh).map(|px| px[0]).collect(),
    };
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    if mw == dw && mh == dh && src_u16.len() == dw * dh {
        return src_u16;
    }

    let sample = |x: usize, y: usize| -> f32 {
        let idx = y.min(mh - 1) * mw + x.min(mw - 1);
        f32::from(src_u16.get(idx).copied().unwrap_or(65535))
    };

    let mut out = Vec::with_capacity(dw * dh);
    if !bilinear {
        for dy in 0..dh {
            let sy = ((dy * mh + mh / 2) / dh.max(1)).min(mh - 1);
            for dx in 0..dw {
                let sx = ((dx * mw + mw / 2) / dw.max(1)).min(mw - 1);
                out.push(src_u16.get(sy * mw + sx).copied().unwrap_or(65535));
            }
        }
        return out;
    }

    for dy in 0..dh {
        let fy =
            ((dy as f32 + 0.5) * (mh as f32 / dh.max(1) as f32) - 0.5).clamp(0.0, (mh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(mh - 1);
        let wy = fy - y0 as f32;
        for dx in 0..dw {
            let fx = ((dx as f32 + 0.5) * (mw as f32 / dw.max(1) as f32) - 0.5)
                .clamp(0.0, (mw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(mw - 1);
            let wx = fx - x0 as f32;
            let v00 = sample(x0, y0);
            let v10 = sample(x1, y0);
            let v01 = sample(x0, y1);
            let v11 = sample(x1, y1);
            let val = v00 * (1.0 - wx) * (1.0 - wy)
                + v10 * wx * (1.0 - wy)
                + v01 * (1.0 - wx) * wy
                + v11 * wx * wy;
            out.push(val.round().clamp(0.0, 65535.0) as u16);
        }
    }
    out
}

fn extract_font(
    file: &File,
    descriptor: &Dict,
    font_ref: ObjRef,
    stream: &Stream,
    default_ext: &str,
    out_dir: &Path,
) -> CliResult<Value> {
    let decoded = file.stream_bytes(stream);
    let ext = match file
        .get(&stream.dict, "Subtype")
        .as_name()
        .map(|n| n.as_bytes())
    {
        Some(b"OpenType") => "otf",
        Some(b"Type1C" | b"CIDFontType0C") => "cff",
        _ => {
            if decoded.data.starts_with(b"OTTO") {
                "otf"
            } else if decoded.data.starts_with(b"\x00\x01\x00\x00")
                || decoded.data.starts_with(b"true")
            {
                "ttf"
            } else {
                default_ext
            }
        }
    };
    let raw_name = file
        .get(descriptor, "FontName")
        .as_name()
        .map(|n| n.to_text().into_owned())
        .unwrap_or_else(|| "font".to_owned());
    let safe_name: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let filename = format!("{safe_name}-{:04}.{ext}", font_ref.number);
    let path = out_dir.join(&filename);
    fs::write(&path, &decoded.data)?;
    Ok(json!({
        "kind": "font",
        "object": font_ref.number,
        "font_name": raw_name,
        "format": ext,
        "file": path.display().to_string(),
        "bytes": decoded.data.len(),
    }))
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} extract [options] <file.pdf> [object-numbers...]\n\
         \n\
         Extract embedded images (indirect XObjects and inline BI..ID..EI images, preserving\n\
         16-bit depth and embedded ICC profiles) and fonts from a PDF file.\n\
         \n\
         Options:\n\
           -p <password>   Password for encrypted PDFs\n\
           -a              Composite image /SMask or /Mask as PNG alpha channel\n\
           -r              Convert extracted images to RGB\n\
           -N              Disable ICC profile preservation and conversion during extraction\n\
           --out-dir <dir> Output directory (default: current directory)\n\
           --json          Emit JSON list of extracted assets",
        io.program
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_mismatched_smask_and_stencil_mask_dimensions() {
        let mask = Raster {
            width: 2,
            height: 1,
            components: 1,
            has_alpha: false,
            samples: RasterSamples::Eight(vec![0, 255]),
        };
        let bilinear = resample_mask_to_u16(&mask, 4, 2, true);
        assert_eq!(bilinear.len(), 8);
        assert_eq!(bilinear[0], 0);
        assert!(bilinear[1] > 10_000 && bilinear[1] < 30_000);
        assert!(bilinear[2] > 35_000 && bilinear[2] < 55_000);
        assert_eq!(bilinear[3], 65535);

        let nearest = resample_mask_to_u16(&mask, 4, 2, false);
        assert_eq!(nearest, vec![0, 0, 65535, 65535, 0, 0, 65535, 65535]);
    }
}
