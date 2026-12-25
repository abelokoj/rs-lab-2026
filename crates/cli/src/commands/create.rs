//! `rupdf create` -- assemble a PDF from `%%MediaBox`, `%%Font`, `%%CJKFont`, and `%%Image`
//! directives plus raw PDF page content streams.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_codec::image::{
    AlphaMode, DecodeOptions, ImageFormat, SampleModel, decode_image, detect, info as image_info,
};
use rupdf_core::Limits;
use rupdf_font::{Font, FontFormat, WritingMode};
use rupdf_pdf::syntax::write::{WriteOptions, save};
use rupdf_pdf::syntax::{Dict, Edit, ObjRef, Object, PdfString, Stream};
use rupdf_pdf::writer::{PdfBuilder, StandardFont};
use serde_json::json;

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::RunIo;

const CREATE_SHORT: &str = "o:O:d";
const CREATE_LONG: &[LongFlag] = &[LongFlag::switch("deterministic")];

/// Runs the `create` command.
///
/// # Errors
///
/// Returns [`CliError`] if an input content file, font, or image cannot be read or parsed.
pub(crate) fn run(args: &[String], io: &mut RunIo<'_>) -> CliResult<()> {
    let spec = FlagSpec {
        short: CREATE_SHORT,
        long: CREATE_LONG,
        stop_at_first_positional: false,
    };
    let parsed = ParsedArgs::parse(args, &spec)?;
    let json_mode = parsed.json || io.global_json;

    if parsed.help || parsed.positionals().is_empty() {
        write_help(io)?;
        return Ok(());
    }

    let output_path = parsed.value('o').unwrap_or("out.pdf");
    let compress = !parsed.has('d');
    let inputs = parsed.positionals();

    let mut builder = PdfBuilder::new();
    let mut total_fonts = 0_usize;
    let mut total_images = 0_usize;

    for input_path in inputs {
        let base_dir = Path::new(input_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let text = fs::read_to_string(input_path).map_err(|err| {
            CliError::runtime(format!("cannot read content file {input_path:?}: {err}"))
        })?;
        let page_spec = parse_page_script(&text)?;
        let (fonts_added, images_added) =
            add_scripted_page(builder.edit_mut(), base_dir, &page_spec, compress)?;
        total_fonts += fonts_added;
        total_images += images_added;
    }

    let file = builder.edit().file().clone();
    let write_opts = WriteOptions {
        deterministic: parsed.has_long("deterministic"),
        ..WriteOptions::default()
    };
    save(&file, output_path, &write_opts)?;

    if json_mode {
        io.write_json(&json!({
            "command": "create",
            "inputs": inputs,
            "output": output_path,
            "pages": file.page_count(),
            "fonts": total_fonts,
            "images": total_images,
        }))?;
    }

    Ok(())
}

/// Parsed representation of a `mutool create` page content file.
#[derive(Debug, Clone)]
pub(crate) struct PageScript {
    /// Page media box `[x0, y0, x1, y1]` (default US Letter `[0, 0, 612, 792]`).
    pub(crate) media_box: [f64; 4],
    /// Optional page rotation in degrees.
    pub(crate) rotate: Option<i64>,
    /// `%%Font <ResName> <FontSpec>` directives.
    pub(crate) fonts: Vec<(String, String)>,
    /// `%%CJKFont <ResName> <Ordering> <WritingMode>` directives.
    pub(crate) cjk_fonts: Vec<(String, String, String)>,
    /// `%%Image <ResName> <ImagePath>` directives.
    pub(crate) images: Vec<(String, String)>,
    /// Raw PDF content stream operators.
    pub(crate) content: String,
}

/// Parses `%%MediaBox`, `%%Rotate`, `%%Font`, `%%CJKFont`, and `%%Image` directives from a page
/// description text file.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if a directive has missing or invalid operands.
pub(crate) fn parse_page_script(source: &str) -> CliResult<PageScript> {
    let mut media_box = [0.0, 0.0, 612.0, 792.0];
    let mut rotate = None;
    let mut fonts = Vec::new();
    let mut cjk_fonts = Vec::new();
    let mut images = Vec::new();
    let mut content = String::new();

    for (line_idx, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("%%MediaBox") {
            let nums: Vec<f64> = rest
                .split_whitespace()
                .map(str::parse::<f64>)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| {
                    CliError::usage(format!("invalid %%MediaBox on line {}", line_idx + 1))
                })?;
            if nums.len() != 4 || nums.iter().any(|v| !v.is_finite()) {
                return Err(CliError::usage(format!(
                    "%%MediaBox requires 4 finite numbers on line {}",
                    line_idx + 1
                )));
            }
            media_box = [nums[0], nums[1], nums[2], nums[3]];
        } else if let Some(rest) = trimmed.strip_prefix("%%Rotate") {
            let deg: i64 = rest.trim().parse().map_err(|_| {
                CliError::usage(format!("invalid %%Rotate on line {}", line_idx + 1))
            })?;
            rotate = Some(deg);
        } else if let Some(rest) = trimmed.strip_prefix("%%Font") {
            let mut parts = rest.split_whitespace();
            let Some(res_name) = parts.next() else {
                return Err(CliError::usage(format!(
                    "%%Font missing resource name on line {}",
                    line_idx + 1
                )));
            };
            let font_spec = parts.collect::<Vec<_>>().join(" ");
            if font_spec.is_empty() {
                return Err(CliError::usage(format!(
                    "%%Font missing font name or file path on line {}",
                    line_idx + 1
                )));
            }
            fonts.push((res_name.to_owned(), font_spec));
        } else if let Some(rest) = trimmed.strip_prefix("%%CJKFont") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 2 {
                return Err(CliError::usage(format!(
                    "%%CJKFont requires <ResName> <Ordering> [H|V] on line {}",
                    line_idx + 1
                )));
            }
            let ordering = parts[1].to_owned();
            let wmode = parts.get(2).copied().unwrap_or("H").to_owned();
            cjk_fonts.push((parts[0].to_owned(), ordering, wmode));
        } else if let Some(rest) = trimmed.strip_prefix("%%Image") {
            let mut parts = rest.split_whitespace();
            let Some(res_name) = parts.next() else {
                return Err(CliError::usage(format!(
                    "%%Image missing resource name on line {}",
                    line_idx + 1
                )));
            };
            let img_path = parts.collect::<Vec<_>>().join(" ");
            if img_path.is_empty() {
                return Err(CliError::usage(format!(
                    "%%Image missing path on line {}",
                    line_idx + 1
                )));
            }
            images.push((res_name.to_owned(), img_path));
        } else {
            content.push_str(line);
            content.push('\n');
        }
    }

    Ok(PageScript {
        media_box,
        rotate,
        fonts,
        cjk_fonts,
        images,
        content,
    })
}

/// Inserts a page described by `spec` into `edit`, returning `(fonts_added, images_added)`.
pub(crate) fn add_scripted_page(
    edit: &mut Edit,
    base_dir: &Path,
    spec: &PageScript,
    compress: bool,
) -> CliResult<(usize, usize)> {
    let mut font_res = Dict::new();
    let mut xobj_res = Dict::new();

    for (res_name, font_spec) in &spec.fonts {
        let font_ref = add_font_object(edit, base_dir, font_spec, compress)?;
        font_res.set(res_name, font_ref);
    }

    for (res_name, ordering, wmode) in &spec.cjk_fonts {
        let font_ref = add_cjk_font_object(edit, ordering, wmode);
        font_res.set(res_name, font_ref);
    }

    for (res_name, img_spec) in &spec.images {
        let path = resolve_asset_path(base_dir, img_spec);
        let bytes = fs::read(&path).map_err(|err| {
            CliError::runtime(format!("cannot read %%Image {:?}: {err}", path.display()))
        })?;
        let img_ref = add_image_object(edit, &bytes, compress)?;
        xobj_res.set(res_name, img_ref);
    }

    let mut resources = Dict::new();
    if !font_res.is_empty() {
        resources.set("Font", font_res);
    }
    if !xobj_res.is_empty() {
        resources.set("XObject", xobj_res);
    }

    let raw_content = spec.content.as_bytes();
    let mut content_dict = Dict::new();
    let content_stream = if compress {
        content_dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(content_dict, encode_flate(raw_content, 6))
    } else {
        Stream::new(content_dict, raw_content.to_vec())
    };
    let content_ref = edit.add(content_stream);

    let mut page_dict = Dict::new();
    page_dict.set("Type", Object::name("Page"));
    page_dict.set(
        "MediaBox",
        vec![
            Object::from(spec.media_box[0]),
            Object::from(spec.media_box[1]),
            Object::from(spec.media_box[2]),
            Object::from(spec.media_box[3]),
        ],
    );
    if let Some(rot) = spec.rotate {
        page_dict.set("Rotate", rot);
    }
    if !resources.is_empty() {
        page_dict.set("Resources", resources);
    }
    page_dict.set("Contents", content_ref);

    let at = edit.file().page_count();
    edit.insert_page(at, page_dict)?;
    Ok((spec.fonts.len() + spec.cjk_fonts.len(), spec.images.len()))
}

fn resolve_asset_path(base_dir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() || p.exists() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

fn parse_standard_font(name: &str) -> Option<StandardFont> {
    match name.trim().to_ascii_lowercase().as_str() {
        "helvetica" | "helv" | "sans" | "arial" => Some(StandardFont::Helvetica),
        "helvetica-bold" | "hebo" => Some(StandardFont::HelveticaBold),
        "helvetica-oblique" | "helvetica-italic" => Some(StandardFont::HelveticaOblique),
        "helvetica-boldoblique" | "helvetica-bolditalic" => {
            Some(StandardFont::HelveticaBoldOblique)
        }
        "times-roman" | "times" | "tiro" | "serif" => Some(StandardFont::TimesRoman),
        "times-bold" => Some(StandardFont::TimesBold),
        "times-italic" => Some(StandardFont::TimesItalic),
        "times-bolditalic" => Some(StandardFont::TimesBoldItalic),
        "courier" | "cour" | "mono" => Some(StandardFont::Courier),
        "courier-bold" => Some(StandardFont::CourierBold),
        "courier-oblique" | "courier-italic" => Some(StandardFont::CourierOblique),
        "courier-boldoblique" | "courier-bolditalic" => Some(StandardFont::CourierBoldOblique),
        "symbol" => Some(StandardFont::Symbol),
        "zapfdingbats" => Some(StandardFont::ZapfDingbats),
        _ => None,
    }
}

fn add_font_object(
    edit: &mut Edit,
    base_dir: &Path,
    spec: &str,
    compress: bool,
) -> CliResult<ObjRef> {
    if let Some(std_font) = parse_standard_font(spec) {
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Font"));
        dict.set("Subtype", Object::name("Type1"));
        dict.set("BaseFont", Object::name(std_font.pdf_name()));
        if !std_font.is_symbolic() {
            dict.set("Encoding", Object::name("WinAnsiEncoding"));
        }
        return Ok(edit.add(dict));
    }

    let path = resolve_asset_path(base_dir, spec);
    let bytes: Arc<[u8]> = fs::read(&path)
        .map_err(|err| {
            CliError::runtime(format!("cannot read %%Font {:?}: {err}", path.display()))
        })?
        .into();
    let font = Font::from_bytes(Arc::clone(&bytes), 0)?;
    let font_name = if font.name().is_empty() {
        "EmbeddedFont".to_owned()
    } else {
        font.name().replace(' ', "-")
    };
    let raw_program = font.to_bytes().unwrap_or_else(|| bytes.as_ref().to_vec());

    let mut file_dict = Dict::new();
    let (file_key, subtype) = match font.format() {
        FontFormat::TrueType => {
            file_dict.set("Length1", raw_program.len() as i64);
            ("FontFile2", "TrueType")
        }
        FontFormat::OpenTypeCff => {
            file_dict.set("Subtype", Object::name("OpenType"));
            ("FontFile3", "TrueType")
        }
        FontFormat::Cff => {
            file_dict.set("Subtype", Object::name("Type1C"));
            ("FontFile3", "Type1")
        }
        FontFormat::Type1 => {
            file_dict.set("Length1", raw_program.len() as i64);
            ("FontFile", "Type1")
        }
        _ => ("FontFile2", "TrueType"),
    };
    let file_stream = if compress {
        file_dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(file_dict, encode_flate(&raw_program, 6))
    } else {
        Stream::new(file_dict, raw_program)
    };
    let file_ref = edit.add(file_stream);

    let bbox = font.bbox();
    let mut desc = Dict::new();
    desc.set("Type", Object::name("FontDescriptor"));
    desc.set("FontName", Object::name(&font_name));
    desc.set("Flags", 32_i64);
    desc.set(
        "FontBBox",
        vec![
            Object::Int((bbox.x0 * 1000.0).round() as i64),
            Object::Int((bbox.y0 * 1000.0).round() as i64),
            Object::Int((bbox.x1 * 1000.0).round() as i64),
            Object::Int((bbox.y1 * 1000.0).round() as i64),
        ],
    );
    desc.set("Ascent", (font.ascent() * 1000.0).round() as i64);
    desc.set("Descent", (font.descent() * 1000.0).round() as i64);
    desc.set("CapHeight", (font.ascent() * 900.0).round() as i64);
    desc.set("StemV", 80_i64);
    desc.set(file_key, file_ref);
    let desc_ref = edit.add(desc);

    let widths: Vec<Object> = (32_u8..=255_u8)
        .map(|code| {
            let adv = font
                .glyph_for_char(char::from(code))
                .map_or(500.0, |g| font.advance(g, WritingMode::Horizontal) * 1000.0);
            Object::Int(adv.round() as i64)
        })
        .collect();

    let mut font_dict = Dict::new();
    font_dict.set("Type", Object::name("Font"));
    font_dict.set("Subtype", Object::name(subtype));
    font_dict.set("BaseFont", Object::name(&font_name));
    font_dict.set("FirstChar", 32_i64);
    font_dict.set("LastChar", 255_i64);
    font_dict.set("Widths", widths);
    font_dict.set("Encoding", Object::name("WinAnsiEncoding"));
    font_dict.set("FontDescriptor", desc_ref);
    Ok(edit.add(font_dict))
}

fn add_cjk_font_object(edit: &mut Edit, ordering: &str, wmode: &str) -> ObjRef {
    let vertical = wmode.eq_ignore_ascii_case("v") || wmode.eq_ignore_ascii_case("vertical");
    let encoding = if vertical { "Identity-V" } else { "Identity-H" };
    let (base_font, cid_ordering, supplement) = match ordering.to_ascii_lowercase().as_str() {
        "ja" | "jp" | "japan" | "japan1" => ("HeiseiMin-W3", "Japan1", 6_i64),
        "ko" | "kr" | "korea" | "korea1" => ("HYGoThic-Medium", "Korea1", 2_i64),
        "zh-hant" | "cns" | "cns1" => ("MSung-Light", "CNS1", 6_i64),
        _ => ("STSong-Light", "GB1", 5_i64),
    };

    let mut csi = Dict::new();
    csi.set("Registry", PdfString::new(b"Adobe"));
    csi.set("Ordering", PdfString::new(cid_ordering.as_bytes()));
    csi.set("Supplement", supplement);

    let mut desc = Dict::new();
    desc.set("Type", Object::name("FontDescriptor"));
    desc.set("FontName", Object::name(base_font));
    desc.set("Flags", 4_i64);
    desc.set(
        "FontBBox",
        vec![
            Object::Int(-250),
            Object::Int(-250),
            Object::Int(1000),
            Object::Int(1000),
        ],
    );
    desc.set("Ascent", 880_i64);
    desc.set("Descent", -120_i64);
    desc.set("CapHeight", 750_i64);
    desc.set("StemV", 80_i64);
    let desc_ref = edit.add(desc);

    let mut cid_font = Dict::new();
    cid_font.set("Type", Object::name("Font"));
    cid_font.set("Subtype", Object::name("CIDFontType0"));
    cid_font.set("BaseFont", Object::name(base_font));
    cid_font.set("CIDSystemInfo", csi);
    cid_font.set("FontDescriptor", desc_ref);
    cid_font.set("DW", 1000_i64);
    let cid_ref = edit.add(cid_font);

    let mut type0 = Dict::new();
    type0.set("Type", Object::name("Font"));
    type0.set("Subtype", Object::name("Type0"));
    type0.set("BaseFont", Object::name(base_font));
    type0.set("Encoding", Object::name(encoding));
    type0.set("DescendantFonts", vec![Object::Reference(cid_ref)]);
    edit.add(type0)
}

fn add_image_object(edit: &mut Edit, bytes: &[u8], compress: bool) -> CliResult<ObjRef> {
    let format = detect(bytes);
    if matches!(format, Some(ImageFormat::Jpeg | ImageFormat::Jpeg2000)) {
        let meta = image_info(bytes)?;
        let cs = match meta.model {
            SampleModel::Gray => "DeviceGray",
            SampleModel::Cmyk => "DeviceCMYK",
            _ => "DeviceRGB",
        };
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Image"));
        dict.set("Width", i64::from(meta.width));
        dict.set("Height", i64::from(meta.height));
        dict.set("BitsPerComponent", i64::from(meta.bits_per_component));
        dict.set("ColorSpace", Object::name(cs));
        dict.set(
            "Filter",
            Object::name(if format == Some(ImageFormat::Jpeg) {
                "DCTDecode"
            } else {
                "JPXDecode"
            }),
        );
        return Ok(edit.add(Stream::new(dict, bytes.to_vec())));
    }

    let decoded = decode_image(
        bytes,
        &DecodeOptions {
            frame: 0,
            reduce: 0,
            limit: Limits::default().max_bitmap,
            color_transform: None,
        },
    )?;
    let comps = decoded.model.components();
    let has_alpha = decoded.alpha != AlphaMode::None;
    let cs = match decoded.model {
        SampleModel::Gray => "DeviceGray",
        SampleModel::Cmyk => "DeviceCMYK",
        _ => "DeviceRGB",
    };

    let mut color_samples =
        Vec::with_capacity((decoded.width as usize) * (decoded.height as usize) * comps);
    let mut alpha_samples = Vec::new();
    for y in 0..decoded.height {
        if let Some(row) = decoded.row(y) {
            if has_alpha {
                for px in row.chunks_exact(comps + 1) {
                    color_samples.extend_from_slice(&px[..comps]);
                    alpha_samples.push(px[comps]);
                }
            } else {
                color_samples.extend_from_slice(&row[..(decoded.width as usize) * comps]);
            }
        }
    }

    let smask_ref = if has_alpha {
        let mut sdict = Dict::new();
        sdict.set("Type", Object::name("XObject"));
        sdict.set("Subtype", Object::name("Image"));
        sdict.set("Width", i64::from(decoded.width));
        sdict.set("Height", i64::from(decoded.height));
        sdict.set("BitsPerComponent", 8_i64);
        sdict.set("ColorSpace", Object::name("DeviceGray"));
        let stream = if compress {
            sdict.set("Filter", Object::name("FlateDecode"));
            Stream::new(sdict, encode_flate(&alpha_samples, 6))
        } else {
            Stream::new(sdict, alpha_samples)
        };
        Some(edit.add(stream))
    } else {
        None
    };

    let mut dict = Dict::new();
    dict.set("Type", Object::name("XObject"));
    dict.set("Subtype", Object::name("Image"));
    dict.set("Width", i64::from(decoded.width));
    dict.set("Height", i64::from(decoded.height));
    dict.set("BitsPerComponent", 8_i64);
    dict.set("ColorSpace", Object::name(cs));
    if let Some(sm) = smask_ref {
        dict.set("SMask", sm);
    }
    let stream = if compress {
        dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(dict, encode_flate(&color_samples, 6))
    } else {
        Stream::new(dict, color_samples)
    };
    Ok(edit.add(stream))
}

fn write_help(io: &mut RunIo<'_>) -> CliResult<()> {
    writeln!(
        io.stdout,
        "Usage: {} create [options] <page1.txt> [page2.txt ...]\n\
         \n\
         Create a PDF document from text files containing raw PDF content operators and\n\
         resource directives (%%MediaBox, %%Rotate, %%Font, %%CJKFont, %%Image).\n\
         \n\
         Options:\n\
           -o <out.pdf>     Output PDF path (default out.pdf)\n\
           -d               Leave content/resource streams uncompressed\n\
           --deterministic  Produce byte-identical output\n\
           --json           Emit JSON summary",
        io.program
    )?;
    Ok(())
}
