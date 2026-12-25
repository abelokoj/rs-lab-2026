//! `rupdf extract` -- extract embedded images and font programs from a PDF document.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel, encode};
use rupdf_color::{ColorParams, ColorSpace, Converter};
use rupdf_core::CancelToken;
use rupdf_display::{ImageKind, ImageRequest, RasterSamples};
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
/// # Errors
///
/// Returns [`CliError`] if the PDF cannot be opened or writing an extracted asset fails.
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
    let mut seen_fonts: HashSet<u32> = HashSet::new();

    let extract_cfg = ExtractImageConfig {
        out_dir: &out_dir,
        embed_alpha,
        force_rgb,
        disable_icc,
    };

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
                    let info = extract_image(&file, &loader, id, stream, &extract_cfg, &cancel)?;
                    if !json_mode {
                        writeln!(
                            io.stdout,
                            "extracting image {}",
                            info["file"].as_str().unwrap_or("")
                        )?;
                    }
                    extracted.push(info);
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
                        let info =
                            extract_font(&file, dict, font_ref, &stream, default_ext, &out_dir)?;
                        if !json_mode {
                            writeln!(
                                io.stdout,
                                "extracting font {}",
                                info["file"].as_str().unwrap_or("")
                            )?;
                        }
                        extracted.push(info);
                    }
                }
            }
            _ => {}
        }
    }

    if json_mode {
        io.write_json(&json!({
            "command": "extract",
            "input": input_path,
            "out_dir": out_dir.display().to_string(),
            "count": extracted.len(),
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

fn extract_image(
    file: &File,
    loader: &Loader,
    id: ObjRef,
    stream: &Arc<Stream>,
    cfg: &ExtractImageConfig<'_>,
    cancel: &CancelToken,
) -> CliResult<Value> {
    let out_dir = cfg.out_dir;
    let embed_alpha = cfg.embed_alpha;
    let force_rgb = cfg.force_rgb;
    let disable_icc = cfg.disable_icc;
    let partly = file.stream_partly_decoded(stream);
    let has_smask = stream.dict.contains_key("SMask");

    // Pass through untouched JPEG / JPEG 2000 when no RGB conversion or SMask embedding is needed.
    if !force_rgb && !(embed_alpha && has_smask) {
        match partly.image.as_ref().map(|f| f.name.as_bytes()) {
            Some(b"DCTDecode") => {
                let name = format!("img-{:04}.jpg", id.number);
                let path = out_dir.join(&name);
                fs::write(&path, &partly.decoded.data)?;
                return Ok(json!({
                    "kind": "image",
                    "object": id.number,
                    "format": "jpeg",
                    "file": path.display().to_string(),
                    "bytes": partly.decoded.data.len(),
                }));
            }
            Some(b"JPXDecode") => {
                let name = format!("img-{:04}.jp2", id.number);
                let path = out_dir.join(&name);
                fs::write(&path, &partly.decoded.data)?;
                return Ok(json!({
                    "kind": "image",
                    "object": id.number,
                    "format": "jp2",
                    "file": path.display().to_string(),
                    "bytes": partly.decoded.data.len(),
                }));
            }
            _ => {}
        }
    }

    // Decode via Loader to get true samples + optional SMask.
    let empty_res = Dict::new();
    let image = loader
        .image(stream, &empty_res)
        .map_err(|err| CliError::runtime(format!("image {}: {err}", id.number)))?;
    let req = ImageRequest {
        reduce: 0,
        limit: file.limits().max_bitmap,
    };
    let raster = image
        .decode(req, cancel)
        .map_err(|err| CliError::runtime(format!("decode image {}: {err}", id.number)))?;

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
    let src_bytes: Vec<u8> = match &raster.samples {
        RasterSamples::Eight(v) => v.clone(),
        RasterSamples::Sixteen(v) => v.iter().map(|&s| (s >> 8) as u8).collect(),
    };

    let (mut out_model, mut out_comps, mut color_bytes) =
        if force_rgb || !matches!(src_comps, 1 | 3 | 4) {
            let conv = Converter::new(
                &src_space,
                &ColorSpace::device_rgb(),
                ColorParams::default(),
            )?;
            let mut rgb = vec![0_u8; pixels * 3];
            if raster.has_alpha {
                let mut stripped = Vec::with_capacity(pixels * src_comps);
                for chunk in src_bytes.chunks_exact(src_comps + 1) {
                    stripped.extend_from_slice(&chunk[..src_comps]);
                }
                conv.convert_samples_8(&stripped, &mut rgb);
            } else {
                conv.convert_samples_8(&src_bytes, &mut rgb);
            }
            (SampleModel::Rgb, 3_usize, rgb)
        } else {
            let model = match src_comps {
                1 => SampleModel::Gray,
                4 => SampleModel::Cmyk,
                _ => SampleModel::Rgb,
            };
            let stripped = if raster.has_alpha {
                let mut buf = Vec::with_capacity(pixels * src_comps);
                for chunk in src_bytes.chunks_exact(src_comps + 1) {
                    buf.extend_from_slice(&chunk[..src_comps]);
                }
                buf
            } else {
                src_bytes.clone()
            };
            (model, src_comps, stripped)
        };

    // Embed SMask as straight alpha when `-a` is passed.
    let mut alpha_mode = AlphaMode::None;
    if embed_alpha
        && let Some(smask) = image.soft_mask()
        && let Ok(mask_raster) = smask.decode(req, cancel)
        && mask_raster.width == width
        && mask_raster.height == height
    {
        let mask_8: Vec<u8> = match &mask_raster.samples {
            RasterSamples::Eight(v) => v.clone(),
            RasterSamples::Sixteen(v) => v.iter().map(|&s| (s >> 8) as u8).collect(),
        };
        if out_model == SampleModel::Cmyk {
            // PNG supports gray/RGB + alpha; convert CMYK to RGB for alpha PNG.
            let conv = Converter::new(
                &ColorSpace::device_cmyk(),
                &ColorSpace::device_rgb(),
                ColorParams::default(),
            )?;
            let mut rgb = vec![0_u8; pixels * 3];
            conv.convert_samples_8(&color_bytes, &mut rgb);
            out_model = SampleModel::Rgb;
            out_comps = 3;
            color_bytes = rgb;
        }
        let mut combined = Vec::with_capacity(pixels * (out_comps + 1));
        for i in 0..pixels {
            let start = i * out_comps;
            combined.extend_from_slice(&color_bytes[start..start + out_comps]);
            combined.push(mask_8.get(i).copied().unwrap_or(255));
        }
        color_bytes = combined;
        alpha_mode = AlphaMode::Straight;
    }

    let stride = (width as usize) * (out_comps + usize::from(alpha_mode != AlphaMode::None));
    let img_data = ImageData {
        width,
        height,
        bits_per_component: 8,
        model: out_model.clone(),
        alpha: alpha_mode,
        stride,
        data: color_bytes,
        icc: None,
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
        ("pam", buf)
    } else {
        ("png", encode::png(&img_data)?)
    };

    let name = format!("img-{:04}.{ext}", id.number);
    let path = out_dir.join(&name);
    fs::write(&path, &bytes)?;

    Ok(json!({
        "kind": "image",
        "object": id.number,
        "width": width,
        "height": height,
        "format": ext,
        "file": path.display().to_string(),
        "bytes": bytes.len(),
    }))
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
         Extract embedded images and fonts from a PDF file.\n\
         \n\
         Options:\n\
           -p <password>   Password for encrypted PDFs\n\
           -a              Embed image SMask as alpha channel\n\
           -r              Convert extracted images to RGB\n\
           -N              Disable ICC color conversion during extraction\n\
           --out-dir <dir> Output directory (default: current directory)\n\
           --json          Emit JSON list of extracted assets",
        io.program
    )?;
    Ok(())
}
