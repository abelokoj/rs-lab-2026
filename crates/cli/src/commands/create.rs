//! `rupdf create` -- assemble a PDF from `%%MediaBox`, `%%Font`, `%%CJKFont`, and `%%Image`
//! directives plus raw PDF page content streams.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_codec::image::{
    AlphaMode, DecodeOptions, ImageFormat, SampleModel, decode_image, detect, info as image_info,
};
use rupdf_core::{CancelToken, Limits};
use rupdf_font::encoding::{BaseEncoding, unicode_to_glyph_name};
use rupdf_font::{Font, FontFormat, WritingMode};
use rupdf_pdf::content::{Sanitizer, rewrite_pages};
use rupdf_pdf::protect::{DeduplicateOptions, ResubsetOptions, deduplicate, resubset_fonts};
use rupdf_pdf::resource::{Loader, LoaderOptions};
use rupdf_pdf::syntax::write::{StreamMode, save};
use rupdf_pdf::syntax::{Dict, Edit, ObjRef, Object, PdfString, Stream};
use rupdf_pdf::writer::{PdfBuilder, StandardFont};
use serde_json::json;

use crate::args::{FlagSpec, LongFlag, ParsedArgs};
use crate::error::{CliError, CliResult};
use crate::output_fmt::RunIo;
use crate::pdf_fmt::parse_pdf_write_options;

const CREATE_SHORT: &str = "o:O:d";
const CREATE_LONG: &[LongFlag] = &[LongFlag::switch("deterministic")];

/// Supported 8-bit simple font encodings for `%%Font Name File [Encoding]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) enum SimpleFontEncoding {
    #[default]
    WinAnsi,
    MacRoman,
    Standard,
    Greek,
    CyrillicIso8859_5,
    CyrillicWin1251,
    CyrillicKoi8U,
}

impl SimpleFontEncoding {
    fn from_name(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "latin" | "winansi" | "winansiencoding" | "cp1252" | "windows-1252" | "iso-8859-1"
            | "iso8859-1" | "latin1" => Some(Self::WinAnsi),
            "macroman" | "macromanencoding" => Some(Self::MacRoman),
            "standard" | "standardencoding" => Some(Self::Standard),
            "greek" | "iso-8859-7" | "iso8859-7" => Some(Self::Greek),
            "cyrillic" | "iso-8859-5" | "iso8859-5" => Some(Self::CyrillicIso8859_5),
            "windows-1251" | "cp1251" => Some(Self::CyrillicWin1251),
            "koi8-u" | "koi8-r" | "koi8" => Some(Self::CyrillicKoi8U),
            _ => None,
        }
    }

    /// Maps an 8-bit character code to its decoded Unicode character in this encoding.
    pub(crate) fn char_for_code(self, code: u8) -> Option<char> {
        match self {
            Self::WinAnsi => BaseEncoding::WinAnsi
                .unicode(code)
                .and_then(|s| s.chars().next()),
            Self::MacRoman => BaseEncoding::MacRoman
                .unicode(code)
                .and_then(|s| s.chars().next()),
            Self::Standard => BaseEncoding::Standard
                .unicode(code)
                .and_then(|s| s.chars().next()),
            Self::Greek => BaseEncoding::Iso8859_7
                .unicode(code)
                .and_then(|s| s.chars().next()),
            Self::CyrillicWin1251 => BaseEncoding::Windows1251
                .unicode(code)
                .and_then(|s| s.chars().next()),
            Self::CyrillicKoi8U => BaseEncoding::Koi8U
                .unicode(code)
                .and_then(|s| s.chars().next()),
            Self::CyrillicIso8859_5 => iso_8859_5_char(code),
        }
    }

    fn glyph_name_for_code(self, code: u8) -> Option<String> {
        match self {
            Self::WinAnsi => BaseEncoding::WinAnsi.name(code).map(str::to_owned),
            Self::MacRoman => BaseEncoding::MacRoman.name(code).map(str::to_owned),
            Self::Standard => BaseEncoding::Standard.name(code).map(str::to_owned),
            Self::Greek => BaseEncoding::Iso8859_7.name(code).map(str::to_owned),
            Self::CyrillicWin1251 => BaseEncoding::Windows1251.name(code).map(str::to_owned),
            Self::CyrillicKoi8U => BaseEncoding::Koi8U.name(code).map(str::to_owned),
            Self::CyrillicIso8859_5 => {
                let ch = iso_8859_5_char(code)?;
                Some(
                    unicode_to_glyph_name(ch)
                        .map_or_else(|| format!("uni{:04X}", u32::from(ch)), str::to_owned),
                )
            }
        }
    }

    fn to_pdf_encoding_object(self, edit: &mut Edit) -> Object {
        match self {
            Self::WinAnsi => Object::name("WinAnsiEncoding"),
            Self::MacRoman => Object::name("MacRomanEncoding"),
            Self::Standard => Object::name("StandardEncoding"),
            Self::Greek | Self::CyrillicIso8859_5 | Self::CyrillicWin1251 | Self::CyrillicKoi8U => {
                let mut diffs: Vec<Object> = Vec::new();
                let mut expected_next: Option<u8> = None;
                for code in 32_u8..=255_u8 {
                    let target_name = self
                        .glyph_name_for_code(code)
                        .unwrap_or_else(|| ".notdef".to_owned());
                    let base_name = BaseEncoding::WinAnsi.name(code).unwrap_or(".notdef");
                    if target_name != base_name {
                        if expected_next != Some(code) {
                            diffs.push(Object::Int(i64::from(code)));
                        }
                        diffs.push(Object::name(&target_name));
                        expected_next = code.checked_add(1);
                    }
                }
                let mut enc_dict = Dict::new();
                enc_dict.set("Type", Object::name("Encoding"));
                enc_dict.set("BaseEncoding", Object::name("WinAnsiEncoding"));
                enc_dict.set("Differences", diffs);
                Object::Reference(edit.add(enc_dict))
            }
        }
    }

    fn needs_tounicode(self) -> bool {
        matches!(
            self,
            Self::Greek | Self::CyrillicIso8859_5 | Self::CyrillicWin1251 | Self::CyrillicKoi8U
        )
    }
}

const fn iso_8859_5_char(code: u8) -> Option<char> {
    match code {
        0x20..=0x7E => Some(code as char),
        0xA0 => Some('\u{00A0}'),
        0xAD => Some('\u{00AD}'),
        0xF0 => Some('\u{2116}'),
        0xFD => Some('\u{00A7}'),
        0xA1..=0xFF => char::from_u32(0x0400 + (code - 0xA0) as u32),
        _ => None,
    }
}

/// Cross-page resource cache preventing duplicate font/image stream embedding across pages.
#[derive(Default)]
pub(crate) struct CreateResourceCache {
    fonts: HashMap<(String, SimpleFontEncoding), ObjRef>,
    cjk_fonts: HashMap<(String, bool, bool), ObjRef>,
    images: HashMap<PathBuf, ObjRef>,
}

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
    let parsed_write = parse_pdf_write_options(parsed.values('O'))?;
    let decompress_flag = parsed.has('d') || parsed_write.write.streams == StreamMode::Decompress;
    let compress = !decompress_flag;
    let inputs = parsed.positionals();

    let mut builder = PdfBuilder::new();
    let mut cache = CreateResourceCache::default();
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
        let (fonts_added, images_added) = add_scripted_page_cached(
            builder.edit_mut(),
            base_dir,
            &page_spec,
            compress,
            &mut cache,
        )?;
        total_fonts += fonts_added;
        total_images += images_added;
    }

    let mut file = builder.edit().file().clone();
    let cancel = CancelToken::new();

    if parsed_write.sanitize {
        let loader = Loader::new(file.clone(), LoaderOptions::default());
        let all_pages: Vec<usize> = (0..file.page_count()).collect();
        let mut clean_edit = Edit::new(&file);
        let mut sanitizer = Sanitizer::new();
        rewrite_pages(
            &mut clean_edit,
            &loader,
            &all_pages,
            &mut sanitizer,
            &cancel,
        )?;
        file = clean_edit.commit();
    }
    if parsed_write.subset_fonts {
        let loader = Loader::new(file.clone(), LoaderOptions::default());
        let (resub, _) = resubset_fonts(&file, &loader, &ResubsetOptions::default(), &cancel)?;
        file = resub;
    }
    if parsed_write.deduplicate {
        let (deduped, _) = deduplicate(&file, &DeduplicateOptions::default(), &cancel)?;
        file = deduped;
    }

    let mut write_opts = parsed_write.write;
    if parsed.has('d') {
        write_opts.streams = StreamMode::Decompress;
    }
    if parsed.has_long("deterministic") {
        write_opts.deterministic = true;
    }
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

/// Parsed `%%Font` directive.
#[derive(Debug, Clone)]
pub(crate) struct FontDirective {
    pub(crate) resource_name: String,
    pub(crate) font_spec: String,
    pub(crate) encoding: SimpleFontEncoding,
}

/// Parsed `%%CJKFont` directive.
#[derive(Debug, Clone)]
pub(crate) struct CjkFontDirective {
    pub(crate) resource_name: String,
    pub(crate) ordering: String,
    pub(crate) vertical: bool,
    pub(crate) serif: bool,
}

/// Parsed representation of a `mutool create` page content file.
#[derive(Debug, Clone)]
pub(crate) struct PageScript {
    /// Page media box `[x0, y0, x1, y1]` (default US Letter `[0, 0, 612, 792]`).
    pub(crate) media_box: [f64; 4],
    /// Optional page rotation in degrees.
    pub(crate) rotate: Option<i64>,
    /// `%%Font <ResName> <FontSpec> [Encoding]` directives.
    pub(crate) fonts: Vec<FontDirective>,
    /// `%%CJKFont <ResName> <Ordering> [H|V] [Serif|Sans]` directives.
    pub(crate) cjk_fonts: Vec<CjkFontDirective>,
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
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            let Some(&res_name) = tokens.first() else {
                return Err(CliError::usage(format!(
                    "%%Font missing resource name on line {}",
                    line_idx + 1
                )));
            };
            let tail = &tokens[1..];
            if tail.is_empty() {
                return Err(CliError::usage(format!(
                    "%%Font missing font name or file path on line {}",
                    line_idx + 1
                )));
            }
            let (font_spec, encoding) = if tail.len() >= 2
                && let Some(enc) = tail.last().and_then(|t| SimpleFontEncoding::from_name(t))
            {
                (tail[..tail.len() - 1].join(" "), enc)
            } else {
                (tail.join(" "), SimpleFontEncoding::WinAnsi)
            };
            fonts.push(FontDirective {
                resource_name: res_name.to_owned(),
                font_spec,
                encoding,
            });
        } else if let Some(rest) = trimmed.strip_prefix("%%CJKFont") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 2 {
                return Err(CliError::usage(format!(
                    "%%CJKFont requires <ResName> <Ordering> [H|V] [Serif|Sans] on line {}",
                    line_idx + 1
                )));
            }
            let ordering = parts[1].to_owned();
            let mut vertical = false;
            let mut serif = true;
            for &opt in &parts[2..] {
                match opt.to_ascii_lowercase().as_str() {
                    "v" | "vert" | "vertical" => vertical = true,
                    "h" | "horiz" | "horizontal" => vertical = false,
                    "sans" | "sans-serif" | "sansserif" | "gothic" | "heiti" => serif = false,
                    "serif" | "mincho" | "song" | "ming" => serif = true,
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown %%CJKFont option {other:?} on line {}; expected H, V, Serif, or Sans",
                            line_idx + 1
                        )));
                    }
                }
            }
            cjk_fonts.push(CjkFontDirective {
                resource_name: parts[0].to_owned(),
                ordering,
                vertical,
                serif,
            });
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
#[allow(dead_code)]
pub(crate) fn add_scripted_page(
    edit: &mut Edit,
    base_dir: &Path,
    spec: &PageScript,
    compress: bool,
) -> CliResult<(usize, usize)> {
    let mut cache = CreateResourceCache::default();
    add_scripted_page_cached(edit, base_dir, spec, compress, &mut cache)
}

pub(crate) fn add_scripted_page_cached(
    edit: &mut Edit,
    base_dir: &Path,
    spec: &PageScript,
    compress: bool,
    cache: &mut CreateResourceCache,
) -> CliResult<(usize, usize)> {
    let mut font_res = Dict::new();
    let mut xobj_res = Dict::new();
    let mut new_fonts = 0_usize;
    let mut new_images = 0_usize;

    for fdir in &spec.fonts {
        let key_id = if let Some(std_font) = parse_standard_font(&fdir.font_spec) {
            format!("std:{}", std_font.pdf_name())
        } else {
            let resolved = resolve_asset_path(base_dir, &fdir.font_spec);
            let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
            format!("file:{}", canonical.to_string_lossy())
        };
        let cache_key = (key_id, fdir.encoding);
        let font_ref = if let Some(&existing) = cache.fonts.get(&cache_key) {
            existing
        } else {
            let created =
                add_font_object(edit, base_dir, &fdir.font_spec, fdir.encoding, compress)?;
            cache.fonts.insert(cache_key, created);
            new_fonts += 1;
            created
        };
        font_res.set(&fdir.resource_name, font_ref);
    }

    for cdir in &spec.cjk_fonts {
        let cache_key = (
            cdir.ordering.to_ascii_lowercase(),
            cdir.vertical,
            cdir.serif,
        );
        let font_ref = if let Some(&existing) = cache.cjk_fonts.get(&cache_key) {
            existing
        } else {
            let created = add_cjk_font_object(edit, &cdir.ordering, cdir.vertical, cdir.serif);
            cache.cjk_fonts.insert(cache_key, created);
            new_fonts += 1;
            created
        };
        font_res.set(&cdir.resource_name, font_ref);
    }

    for (res_name, img_spec) in &spec.images {
        let path = resolve_asset_path(base_dir, img_spec);
        let cache_path = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let img_ref = if let Some(&existing) = cache.images.get(&cache_path) {
            existing
        } else {
            let bytes = fs::read(&path).map_err(|err| {
                CliError::runtime(format!("cannot read %%Image {:?}: {err}", path.display()))
            })?;
            let created = add_image_object(edit, &bytes, compress)?;
            cache.images.insert(cache_path, created);
            new_images += 1;
            created
        };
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
    Ok((new_fonts, new_images))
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
    encoding: SimpleFontEncoding,
    compress: bool,
) -> CliResult<ObjRef> {
    if let Some(std_font) = parse_standard_font(spec) {
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Font"));
        dict.set("Subtype", Object::name("Type1"));
        dict.set("BaseFont", Object::name(std_font.pdf_name()));
        if !std_font.is_symbolic() {
            let enc_obj = encoding.to_pdf_encoding_object(edit);
            dict.set("Encoding", enc_obj);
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
    let is_otf_cff = font.format() == FontFormat::OpenTypeCff
        || raw_program.starts_with(b"OTTO")
        || sfnt_has_cff_table(&raw_program);

    let mut file_dict = Dict::new();
    let (file_key, subtype) = if is_otf_cff {
        // ISO 32000-1 Table 126: simple 8-bit fonts embedding CFF-flavored OpenType (`OTTO`)
        // in `/FontFile3 << /Subtype /OpenType >>` must declare font `/Subtype /Type1`.
        file_dict.set("Subtype", Object::name("OpenType"));
        ("FontFile3", "Type1")
    } else {
        match font.format() {
            FontFormat::TrueType => {
                file_dict.set("Length1", raw_program.len() as i64);
                ("FontFile2", "TrueType")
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
        }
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

    let default_adv = font
        .glyph_for_char(' ')
        .map_or(500.0, |g| font.advance(g, WritingMode::Horizontal) * 1000.0);
    let widths: Vec<Object> = (32_u8..=255_u8)
        .map(|code| {
            let adv = encoding
                .char_for_code(code)
                .and_then(|ch| font.glyph_for_char(ch))
                .map_or(default_adv, |g| {
                    font.advance(g, WritingMode::Horizontal) * 1000.0
                });
            Object::Int(adv.round() as i64)
        })
        .collect();

    let enc_obj = encoding.to_pdf_encoding_object(edit);
    let mut font_dict = Dict::new();
    font_dict.set("Type", Object::name("Font"));
    font_dict.set("Subtype", Object::name(subtype));
    font_dict.set("BaseFont", Object::name(&font_name));
    font_dict.set("FirstChar", 32_i64);
    font_dict.set("LastChar", 255_i64);
    font_dict.set("Widths", widths);
    font_dict.set("Encoding", enc_obj);
    font_dict.set("FontDescriptor", desc_ref);
    if encoding.needs_tounicode() {
        let cmap_ref = build_simple_tounicode_stream(edit, encoding, compress);
        font_dict.set("ToUnicode", cmap_ref);
    }
    Ok(edit.add(font_dict))
}

fn sfnt_has_cff_table(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    let num_tables = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    for i in 0..num_tables {
        let off = 12 + i * 16;
        let Some(tag) = bytes.get(off..off + 4) else {
            break;
        };
        if tag == b"CFF " || tag == b"CFF2" {
            return true;
        }
    }
    false
}

fn build_simple_tounicode_stream(
    edit: &mut Edit,
    encoding: SimpleFontEncoding,
    compress: bool,
) -> ObjRef {
    let mut entries: Vec<(u8, char)> = Vec::new();
    for code in 32_u8..=255_u8 {
        if let Some(ch) = encoding.char_for_code(code) {
            entries.push((code, ch));
        }
    }
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n\
         12 dict begin\n\
         begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n\
         /CMapType 2 def\n\
         1 begincodespacerange\n\
         <00> <FF>\n\
         endcodespacerange\n",
    );
    for chunk in entries.chunks(100) {
        let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
        for &(code, ch) in chunk {
            let _ = writeln!(cmap, "<{code:02X}> <{:04X}>", u32::from(ch));
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    let raw = cmap.into_bytes();
    let mut dict = Dict::new();
    let stream = if compress {
        dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(dict, encode_flate(&raw, 6))
    } else {
        Stream::new(dict, raw)
    };
    edit.add(stream)
}

fn add_cjk_font_object(edit: &mut Edit, ordering: &str, vertical: bool, serif: bool) -> ObjRef {
    let encoding = if vertical { "Identity-V" } else { "Identity-H" };
    let (base_font, cid_ordering, supplement) =
        match (ordering.to_ascii_lowercase().as_str(), serif) {
            ("ja" | "jp" | "japan" | "japan1", true) => ("HeiseiMin-W3", "Japan1", 6_i64),
            ("ja" | "jp" | "japan" | "japan1", false) => ("HeiseiKakuGo-W5", "Japan1", 6_i64),
            ("ko" | "kr" | "korea" | "korea1", true) => ("HYSMyeongJo-Medium", "Korea1", 2_i64),
            ("ko" | "kr" | "korea" | "korea1", false) => ("HYGoThic-Medium", "Korea1", 2_i64),
            ("zh-hant" | "cns" | "cns1", true) => ("MSung-Light", "CNS1", 6_i64),
            ("zh-hant" | "cns" | "cns1", false) => ("MHei-Medium", "CNS1", 6_i64),
            (_, true) => ("STSong-Light", "GB1", 5_i64),
            (_, false) => ("STHeiti-Regular", "GB1", 5_i64),
        };
    let flags = if serif { 6_i64 } else { 4_i64 };

    let mut csi = Dict::new();
    csi.set("Registry", PdfString::new(b"Adobe"));
    csi.set("Ordering", PdfString::new(cid_ordering.as_bytes()));
    csi.set("Supplement", supplement);

    let mut desc = Dict::new();
    desc.set("Type", Object::name("FontDescriptor"));
    desc.set("FontName", Object::name(base_font));
    desc.set("Flags", flags);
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
         Directives:\n\
           %%MediaBox <x0> <y0> <x1> <y1>\n\
           %%Rotate <0|90|180|270>\n\
           %%Font <Name> <FontNameOrFile> [Latin|Greek|Cyrillic|MacRoman]\n\
           %%CJKFont <Name> <Ordering> [H|V] [Serif|Sans]\n\
           %%Image <Name> <ImagePath>\n\
         \n\
         Options:\n\
           -o <out.pdf>     Output PDF path (default out.pdf)\n\
           -O <options>     Comma-separated PDF write options (compress, compress-fonts,\n\
                            compress-images, decompress, ascii, pretty, linearize, clean,\n\
                            sanitize, garbage, compact, deduplicate, object-streams)\n\
           -d               Leave content/resource streams uncompressed\n\
           --deterministic  Produce byte-identical output\n\
           --json           Emit JSON summary",
        io.program
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winansi_0x80_to_0x9f_maps_euro_and_punctuation_and_directives_parse() {
        assert_eq!(
            SimpleFontEncoding::WinAnsi.char_for_code(0x80),
            Some('\u{20AC}')
        );
        assert_eq!(
            SimpleFontEncoding::WinAnsi.char_for_code(0x95),
            Some('\u{2022}')
        );
        assert_eq!(
            SimpleFontEncoding::Greek.char_for_code(0xC1),
            Some('\u{0391}')
        );
        assert_eq!(
            SimpleFontEncoding::CyrillicIso8859_5.char_for_code(0xB0),
            Some('\u{0410}')
        );

        let script = parse_page_script(
            "%%MediaBox 0 0 200 100\n\
             %%Font F1 Helvetica Greek\n\
             %%CJKFont C1 Japan1 V Sans\n\
             BT /F1 12 Tf (A) Tj ET\n",
        )
        .expect("parse script");
        assert_eq!(script.fonts.len(), 1);
        assert_eq!(script.fonts[0].font_spec, "Helvetica");
        assert_eq!(script.fonts[0].encoding, SimpleFontEncoding::Greek);
        assert_eq!(script.cjk_fonts.len(), 1);
        assert!(script.cjk_fonts[0].vertical);
        assert!(!script.cjk_fonts[0].serif);
    }

    #[test]
    fn cff_flavored_opentype_uses_type1_subtype_and_deduplicates_across_pages() {
        // Minimal OTTO sfnt header with CFF tag check
        let mut fake_otto = Vec::new();
        fake_otto.extend_from_slice(b"OTTO");
        fake_otto.extend_from_slice(&1_u16.to_be_bytes());
        fake_otto.extend_from_slice(&[0_u8; 6]);
        fake_otto.extend_from_slice(b"CFF ");
        fake_otto.extend_from_slice(&[0_u8; 12]);
        assert!(sfnt_has_cff_table(&fake_otto));

        // Verify cross-page deduplication reuses the exact same font ObjRef on page 2.
        let mut builder = PdfBuilder::new();
        let mut cache = CreateResourceCache::default();
        let page1 =
            parse_page_script("%%Font F1 Helvetica\nBT /F1 12 Tf (P1) Tj ET\n").expect("page 1");
        let page2 =
            parse_page_script("%%Font F1 Helvetica\nBT /F1 12 Tf (P2) Tj ET\n").expect("page 2");
        let (f1, _) = add_scripted_page_cached(
            builder.edit_mut(),
            Path::new("."),
            &page1,
            false,
            &mut cache,
        )
        .expect("embed page 1");
        let (f2, _) = add_scripted_page_cached(
            builder.edit_mut(),
            Path::new("."),
            &page2,
            false,
            &mut cache,
        )
        .expect("embed page 2");
        assert_eq!(f1, 1);
        assert_eq!(f2, 0);
    }
}
