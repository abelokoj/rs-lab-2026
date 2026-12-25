//! Draws probe shape scripts through `rupdf-display`, `rupdf-render`, `rupdf-color`, and
//! `rupdf-font`.
//!
//! `tools/oracle/probe.c` reads the same script format with `MuPDF` and writes a PAM image. This
//! module builds a [`DisplayList`], renders it with [`Renderer`], and encodes PAM (the default,
//! matching `probe.c`), PNM, PNG, plain extracted text, or XML event trace output.

use std::collections::BTreeSet;
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf_codec::CodecError;
use rupdf_codec::image::{self, AlphaMode, DecodeOptions, ImageData, SampleModel};
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind, Converter, ExtraChannels};
use rupdf_core::{CancelToken, Matrix, Path as VectorPath, Point, Rect};
use rupdf_display::{
    BlendMode, DisplayList, Event, FillRule, Group, Image, ImageKind, ImageRequest, ImageSource,
    ImageSourceError, LineCap, LineJoin, Paint, Raster, RasterSamples, ReplayOptions, StrokeStyle,
    Text, TextFont, TextSpan, TraceDevice,
};
use rupdf_font::{Font, FontLibrary, ShapeOptions, WritingMode, shape};
use rupdf_render::{AlphaChannel, Background, Depth, Pixmap, RenderOptions, Renderer, Samples};
use rupdf_stext::{OutputFormat, OutputOptions, StextOptions, TextPage};

/// Maximum pixel memory allowed for a single probe draw invocation (256 MiB).
const PROBE_IMAGE_LIMIT: usize = 256 << 20;

/// White point used for L*a*b* images (CIE D50).
const D50: [f32; 3] = [0.9642, 1.0, 0.8249];

/// Standard 8-bit `ICCLab` a* and b* bounds.
const LAB_RANGE: [f32; 4] = [-128.0, 127.0, -128.0, 127.0];

/// Output format written by `probe draw`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeOutputFormat {
    /// Netpbm PAM (`P7`), matching `tools/oracle/probe.c`.
    Pam,
    /// Netpbm PGM/PPM (`P5`/`P6`).
    Pnm,
    /// Portable Network Graphics.
    Png,
    /// Extracted plain text via `rupdf-stext`.
    Text,
    /// XML event trace via `rupdf-display::TraceDevice`.
    Trace,
}

impl ProbeOutputFormat {
    /// Parses an explicit `--format` value.
    fn from_flag(name: &str) -> Result<Self, String> {
        match name.to_ascii_lowercase().as_str() {
            "pam" => Ok(Self::Pam),
            "pnm" | "pgm" | "ppm" => Ok(Self::Pnm),
            "png" => Ok(Self::Png),
            "txt" | "text" => Ok(Self::Text),
            "trace" | "xml" => Ok(Self::Trace),
            _ => Err(format!(
                "unknown probe draw format '{name}'; expected pam, pnm, png, txt, or trace"
            )),
        }
    }

    /// Infers the format from the output file extension, defaulting to PAM like `probe.c`.
    fn from_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("pnm" | "pgm" | "ppm") => Self::Pnm,
            Some("png") => Self::Png,
            Some("txt") => Self::Text,
            Some("trace" | "xml") => Self::Trace,
            _ => Self::Pam,
        }
    }
}

/// Options parsed for `rupdf-parity probe draw`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProbeDrawOptions {
    /// Output format to encode.
    pub(crate) format: ProbeOutputFormat,
    /// Rendering resolution in dots per inch (default 72, matching `probe.c`).
    pub(crate) dpi: f32,
}

impl Default for ProbeDrawOptions {
    fn default() -> Self {
        Self {
            format: ProbeOutputFormat::Pam,
            dpi: 72.0,
        }
    }
}

/// Executes `rupdf-parity probe draw [--format FMT] [--dpi N] <script> <output>`.
pub(crate) fn draw(words: &[&str]) -> Result<(), String> {
    let (script_path, output_path, options) = parse_args(words)?;
    let script = fs::read_to_string(script_path)
        .map_err(|error| format!("cannot read {script_path}: {error}"))?;
    let base_dir = Path::new(script_path).parent();
    let list = build_display_list(&script, base_dir)?;
    let bytes = render_output(&list, &options)?;
    fs::write(output_path, bytes).map_err(|error| format!("cannot write {output_path}: {error}"))
}

fn parse_args<'a>(words: &[&'a str]) -> Result<(&'a str, &'a str, ProbeDrawOptions), String> {
    let mut index = 0;
    let mut explicit_format = None;
    let mut dpi = 72.0_f32;
    let mut positional = Vec::new();
    while let Some(&word) = words.get(index) {
        match word {
            "--format" | "-F" => {
                let value = words
                    .get(index + 1)
                    .ok_or_else(|| format!("{word} needs a format name"))?;
                explicit_format = Some(ProbeOutputFormat::from_flag(value)?);
                index += 2;
            }
            "--dpi" | "-r" => {
                let value = words
                    .get(index + 1)
                    .ok_or_else(|| format!("{word} needs a resolution"))?;
                let parsed: f32 = value
                    .parse()
                    .map_err(|_| format!("'{value}' is not a valid dpi"))?;
                if !parsed.is_finite() || !(1.0..=2400.0).contains(&parsed) {
                    return Err(format!("dpi {parsed} must be between 1 and 2400"));
                }
                dpi = parsed;
                index += 2;
            }
            _ if word.starts_with('-') => {
                return Err(format!("unknown probe draw option '{word}'"));
            }
            _ => {
                positional.push(word);
                index += 1;
            }
        }
    }
    let [script_path, output_path] = positional.as_slice() else {
        return Err(
            "usage: rupdf-parity probe draw [--format pam|pnm|png|txt|trace] [--dpi N] <file> <output>"
                .to_owned(),
        );
    };
    let format =
        explicit_format.unwrap_or_else(|| ProbeOutputFormat::from_path(Path::new(output_path)));
    Ok((script_path, output_path, ProbeDrawOptions { format, dpi }))
}

/// Parses a probe draw script into a balanced [`DisplayList`].
pub(crate) fn build_display_list(
    script: &str,
    base_dir: Option<&Path>,
) -> Result<DisplayList, String> {
    let mut area = Rect::default();
    let mut ctm = Matrix::IDENTITY;
    let mut paint = Paint::rgb(0.0, 0.0, 0.0);
    let mut stroke = StrokeStyle::default();
    let mut path = VectorPath::new();
    let mut current_font: Option<Font> = None;
    let mut font_library: Option<FontLibrary> = None;
    let mut events = Vec::new();

    for (line_number, raw_line) in script.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some((&cmd, args)) = words.split_first() else {
            continue;
        };
        let at = |error: String| format!("line {}: {cmd}: {error}", line_number + 1);
        match cmd {
            "page" => {
                let [w, h] = parse_floats(args).map_err(at)?;
                if w <= 0.0 || h <= 0.0 || !w.is_finite() || !h.is_finite() {
                    return Err(at(
                        "page dimensions must be positive finite numbers".to_owned()
                    ));
                }
                area = Rect::new(0.0, 0.0, w, h);
            }
            "matrix" => {
                let [a, b, c, d, e, f] = parse_floats(args).map_err(at)?;
                ctm = Matrix::new(a, b, c, d, e, f);
            }
            "color" => {
                let [r, g, b, alpha] = parse_floats(args).map_err(at)?;
                paint = Paint::rgb(r, g, b).with_alpha(alpha);
            }
            "gray" => {
                let [g, alpha] = parse_floats(args).map_err(at)?;
                paint = Paint::gray(g).with_alpha(alpha);
            }
            "cmyk" => {
                let [c, m, y, k, alpha] = parse_floats(args).map_err(at)?;
                paint = Paint::new(ColorSpace::device_cmyk(), [c, m, y, k]).with_alpha(alpha);
            }
            "stroke" => {
                let [width, cap_num, join_num, miter_limit] = parse_floats(args).map_err(at)?;
                let cap = line_cap(cap_num).map_err(at)?;
                let join = line_join(join_num).map_err(at)?;
                stroke = StrokeStyle {
                    width,
                    start_cap: cap,
                    dash_cap: cap,
                    end_cap: cap,
                    join,
                    miter_limit,
                    ..StrokeStyle::default()
                };
            }
            "m" => {
                let [x, y] = parse_floats(args).map_err(at)?;
                path.move_to(Point::new(x, y));
            }
            "l" => {
                let [x, y] = parse_floats(args).map_err(at)?;
                path.line_to(Point::new(x, y));
            }
            "c" => {
                let [x1, y1, x2, y2, x3, y3] = parse_floats(args).map_err(at)?;
                path.curve_to(Point::new(x1, y1), Point::new(x2, y2), Point::new(x3, y3));
            }
            "h" => {
                if !args.is_empty() {
                    return Err(at("expected no arguments".to_owned()));
                }
                path.close();
            }
            "fill" | "eofill" => {
                if !args.is_empty() {
                    return Err(at("expected no arguments".to_owned()));
                }
                let rule = if cmd == "eofill" {
                    FillRule::EvenOdd
                } else {
                    FillRule::NonZero
                };
                events.push(Event::FillPath {
                    path: Arc::new(mem::take(&mut path)),
                    rule,
                    transform: ctm,
                    paint: paint.clone(),
                });
            }
            "line" => {
                if !args.is_empty() {
                    return Err(at("expected no arguments".to_owned()));
                }
                events.push(Event::StrokePath {
                    path: Arc::new(mem::take(&mut path)),
                    style: Arc::new(stroke.clone()),
                    transform: ctm,
                    paint: paint.clone(),
                });
            }
            "clip" => {
                if !args.is_empty() {
                    return Err(at("expected no arguments".to_owned()));
                }
                events.push(Event::ClipPath {
                    path: Arc::new(mem::take(&mut path)),
                    rule: FillRule::NonZero,
                    transform: ctm,
                });
            }
            "unclip" => {
                if !args.is_empty() {
                    return Err(at("expected no arguments".to_owned()));
                }
                events.push(Event::PopClip);
            }
            "group" => {
                let [mode_name, alpha_text] = args else {
                    return Err(at("expected MODE ALPHA".to_owned()));
                };
                let blend_mode = BlendMode::from_name(mode_name)
                    .ok_or_else(|| at(format!("unknown blend mode '{mode_name}'")))?;
                let alpha: f32 = alpha_text
                    .parse()
                    .map_err(|_| at(format!("'{alpha_text}' is not a number")))?;
                events.push(Event::BeginGroup(Arc::new(Group {
                    area,
                    transform: Matrix::IDENTITY,
                    space: None,
                    isolated: true,
                    knockout: false,
                    blend_mode,
                    alpha,
                })));
            }
            "ungroup" => {
                if !args.is_empty() {
                    return Err(at("expected no arguments".to_owned()));
                }
                events.push(Event::EndGroup);
            }
            "image" => {
                let [image_arg] = args else {
                    return Err(at("expected FILE".to_owned()));
                };
                let image = load_probe_image(image_arg, base_dir).map_err(at)?;
                events.push(Event::FillImage {
                    image,
                    transform: ctm,
                    alpha: paint.alpha,
                    params: ColorParams::default(),
                });
            }
            "font" => {
                let font = load_probe_font(args, base_dir, &mut font_library).map_err(at)?;
                current_font = Some(font);
            }
            "text" => {
                let Some(font) = &current_font else {
                    return Err(at("no font selected; add a `font` line first".to_owned()));
                };
                let event = build_text_event(line, font, ctm, &paint).map_err(at)?;
                events.push(event);
            }
            _ => return Err(at("unknown shape command".to_owned())),
        }
    }

    if area.is_empty() {
        return Err("no page size (missing `page W H` command)".to_owned());
    }
    let mut builder = DisplayList::builder(area);
    for event in events {
        builder.push(event);
    }
    Ok(builder.finish())
}

/// Renders a built [`DisplayList`] into the requested output format bytes.
pub(crate) fn render_output(
    list: &DisplayList,
    options: &ProbeDrawOptions,
) -> Result<Vec<u8>, String> {
    match options.format {
        ProbeOutputFormat::Text => {
            let page =
                TextPage::from_display_list(list, &StextOptions::default(), &CancelToken::new())
                    .map_err(|error| format!("text extraction failed: {error}"))?;
            let mut out = Vec::new();
            page.write_to(&mut out, OutputFormat::Text, 0, &OutputOptions::default())
                .map_err(|error| format!("cannot format extracted text: {error}"))?;
            Ok(out)
        }
        ProbeOutputFormat::Trace => {
            let mut device = TraceDevice::new(Vec::new());
            list.replay(&mut device, &ReplayOptions::default())
                .map_err(|error| format!("trace failed: {error}"))?;
            Ok(device.into_inner())
        }
        ProbeOutputFormat::Pam | ProbeOutputFormat::Pnm | ProbeOutputFormat::Png => {
            let mut render_options = RenderOptions::for_resolution(options.dpi);
            render_options.space = ColorSpace::device_rgb();
            render_options.alpha = AlphaChannel::None;
            render_options.background = Background::Paper;
            render_options.depth = Depth::Eight;
            let renderer = Renderer::new(render_options);
            let pixmap = renderer
                .render(list)
                .map_err(|error| format!("render failed: {error}"))?;
            encode_pixmap(&pixmap, options.format)
        }
    }
}

/// Encodes an 8-bit [`Pixmap`] to PAM, PNM, or PNG via `rupdf-codec`.
fn encode_pixmap(pixmap: &Pixmap, format: ProbeOutputFormat) -> Result<Vec<u8>, String> {
    let model = match pixmap.color_space().kind() {
        ColorSpaceKind::Gray => SampleModel::Gray,
        ColorSpaceKind::Rgb => SampleModel::Rgb,
        ColorSpaceKind::Cmyk => SampleModel::Cmyk,
        _ => SampleModel::Other(
            u8::try_from(pixmap.format().colorants()).map_err(|_| "too many colorants")?,
        ),
    };
    let alpha = match pixmap.format().alpha {
        AlphaChannel::None => AlphaMode::None,
        AlphaChannel::Premultiplied => AlphaMode::Premultiplied,
    };
    let Samples::Eight(raw) = pixmap.samples() else {
        return Err("probe draw expects 8-bit samples".to_owned());
    };
    let image = ImageData {
        width: pixmap.width(),
        height: pixmap.height(),
        bits_per_component: 8,
        model,
        alpha,
        stride: pixmap.stride(),
        data: raw.clone(),
        icc: None,
        dpi: Some(pixmap.resolution()),
        orientation: 1,
    };
    let encoded = match format {
        ProbeOutputFormat::Pam => image::encode::pam(&image),
        ProbeOutputFormat::Pnm => image::encode::pnm(&image),
        ProbeOutputFormat::Png => image::encode::png(&image),
        ProbeOutputFormat::Text | ProbeOutputFormat::Trace => {
            return Err("non-raster format passed to raster encoder".to_owned());
        }
    };
    encoded.map_err(|error| format!("image encoding failed: {error}"))
}

fn parse_floats<const N: usize>(words: &[&str]) -> Result<[f32; N], String> {
    let values = words
        .iter()
        .map(|word| {
            word.parse::<f32>()
                .map_err(|_| format!("'{word}' is not a number"))
        })
        .collect::<Result<Vec<f32>, String>>()?;
    <[f32; N]>::try_from(values).map_err(|values| format!("{} numbers, expected {N}", values.len()))
}

fn line_cap(value: f32) -> Result<LineCap, String> {
    match value as i32 {
        0 => Ok(LineCap::Butt),
        1 => Ok(LineCap::Round),
        2 => Ok(LineCap::Square),
        3 => Ok(LineCap::Triangle),
        other => Err(format!("unknown line cap '{other}'")),
    }
}

fn line_join(value: f32) -> Result<LineJoin, String> {
    match value as i32 {
        0 => Ok(LineJoin::Miter),
        1 => Ok(LineJoin::Round),
        2 => Ok(LineJoin::Bevel),
        3 => Ok(LineJoin::MiterClip),
        other => Err(format!("unknown line join '{other}'")),
    }
}

fn resolve_asset_path(spec: &str, base_dir: Option<&Path>) -> PathBuf {
    let path = Path::new(spec);
    if path.is_absolute() || path.is_file() {
        return path.to_path_buf();
    }
    if let Some(dir) = base_dir {
        let candidate = dir.join(path);
        if candidate.is_file() {
            return candidate;
        }
    }
    path.to_path_buf()
}

fn load_probe_font(
    args: &[&str],
    base_dir: Option<&Path>,
    library: &mut Option<FontLibrary>,
) -> Result<Font, String> {
    match args {
        ["standard", name] => {
            let lib = library.get_or_insert_with(|| FontLibrary::new().with_system_fonts());
            lib.standard14(name)
                .ok_or_else(|| format!("standard font '{name}' is not available"))
        }
        [path_spec] => {
            let resolved = resolve_asset_path(path_spec, base_dir);
            let bytes = fs::read(&resolved)
                .map_err(|error| format!("cannot read font {}: {error}", resolved.display()))?;
            Font::from_bytes(Arc::from(bytes), 0)
                .map_err(|error| format!("cannot parse font {}: {error}", resolved.display()))
        }
        _ => Err("expected FILE or `standard NAME`".to_owned()),
    }
}

fn build_text_event(line: &str, font: &Font, ctm: Matrix, paint: &Paint) -> Result<Event, String> {
    // Format: `text X Y SIZE <rest of line as UTF-8 text>`
    let mut parts = line.splitn(5, |ch: char| ch.is_ascii_whitespace());
    let _cmd = parts.next();
    let x: f32 = parts
        .next()
        .ok_or_else(|| "missing x coordinate".to_owned())?
        .parse()
        .map_err(|_| "invalid x coordinate".to_owned())?;
    let y: f32 = parts
        .next()
        .ok_or_else(|| "missing y coordinate".to_owned())?
        .parse()
        .map_err(|_| "invalid y coordinate".to_owned())?;
    let size: f32 = parts
        .next()
        .ok_or_else(|| "missing font size".to_owned())?
        .parse()
        .map_err(|_| "invalid font size".to_owned())?;
    if !size.is_finite() || size <= 0.0 {
        return Err("font size must be positive".to_owned());
    }
    let content = parts
        .next()
        .map(str::trim_start)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "missing text string".to_owned())?;

    let shaped = shape(font, content, &ShapeOptions::default());
    // Glyph space is 1 em with y pointing up; page space has y pointing down.
    let mut span = TextSpan::new(
        TextFont::Font(font.clone()),
        Matrix::new(size, 0.0, 0.0, -size, 0.0, 0.0),
        WritingMode::Horizontal,
    );
    let mut cluster_starts: Vec<usize> = shaped.iter().map(|glyph| glyph.cluster).collect();
    cluster_starts.sort_unstable();
    cluster_starts.dedup();

    let mut pen_x = x;
    let mut pen_y = y;
    let mut emitted_clusters = BTreeSet::new();
    for glyph in &shaped {
        let slice = if emitted_clusters.insert(glyph.cluster) {
            let start = glyph.cluster.min(content.len());
            let next_pos = cluster_starts.partition_point(|&pos| pos <= start);
            let end = cluster_starts
                .get(next_pos)
                .copied()
                .unwrap_or(content.len())
                .min(content.len());
            content.get(start..end).unwrap_or("")
        } else {
            ""
        };
        let origin = Point::new(pen_x + glyph.x_offset * size, pen_y - glyph.y_offset * size);
        span.push(
            Some(glyph.glyph),
            origin,
            glyph.x_advance,
            glyph.glyph.0,
            slice,
        );
        pen_x += glyph.x_advance * size;
        pen_y -= glyph.y_advance * size;
    }
    Ok(Event::FillText {
        text: Arc::new(Text { spans: vec![span] }),
        transform: ctm,
        paint: paint.clone(),
    })
}

/// Decoded image source for `probe draw` `image FILE` lines.
struct ProbeImageSource {
    data: Arc<[u8]>,
    space: ColorSpace,
}

impl ImageSource for ProbeImageSource {
    fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        cancel.check()?;
        let options = DecodeOptions {
            frame: 0,
            reduce: request.reduce,
            limit: request.limit.min(PROBE_IMAGE_LIMIT),
            color_transform: None,
        };
        let decoded = image::decode_image(&self.data, &options)?;
        cancel.check()?;
        let from = sample_model_space(&decoded.model, decoded.icc.as_deref())
            .ok_or(CodecError::Unsupported("image color space"))?;
        let raster = image_data_to_raster(&decoded, &from, &self.space, request.limit)?;
        Ok(Arc::new(raster))
    }
}

fn load_probe_image(spec: &str, base_dir: Option<&Path>) -> Result<Image, String> {
    let resolved = resolve_asset_path(spec, base_dir);
    let bytes: Arc<[u8]> = Arc::from(
        fs::read(&resolved)
            .map_err(|error| format!("cannot read image {}: {error}", resolved.display()))?,
    );
    let info = image::info(&bytes)
        .map_err(|error| format!("cannot inspect image {}: {error}", resolved.display()))?;
    let space = sample_model_space(&info.model, None).unwrap_or_else(ColorSpace::device_rgb);
    let source = ProbeImageSource {
        data: bytes,
        space: space.clone(),
    };
    Ok(Image::new(
        (info.width, info.height),
        info.bits_per_component,
        ImageKind::Color(space),
        Arc::new(source),
    ))
}

fn sample_model_space(model: &SampleModel, icc: Option<&[u8]>) -> Option<ColorSpace> {
    let (fallback, components) = match model {
        SampleModel::Gray => (Some(ColorSpace::device_gray()), 1),
        SampleModel::Rgb | SampleModel::Indexed { .. } => (Some(ColorSpace::device_rgb()), 3),
        SampleModel::Cmyk => (Some(ColorSpace::device_cmyk()), 4),
        SampleModel::Lab => return Some(ColorSpace::lab(D50, [0.0; 3], LAB_RANGE)),
        other => (None, other.components()),
    };
    icc.and_then(|profile| ColorSpace::from_icc(profile, components).ok())
        .or(fallback)
}

fn image_data_to_raster(
    image: &ImageData,
    from: &ColorSpace,
    to: &ColorSpace,
    limit: usize,
) -> Result<Raster, ImageSourceError> {
    let has_alpha = image.alpha != AlphaMode::None;
    let colors = from.components();
    let bytes_per_sample = if image.bits_per_component == 16 { 2 } else { 1 };
    let pixels = (image.width as usize).saturating_mul(image.height as usize);
    let max_channels = colors.max(to.components()) + usize::from(has_alpha);
    if pixels.saturating_mul(max_channels * bytes_per_sample) > limit {
        return Err(CodecError::LimitExceeded.into());
    }
    let converter = if from == to {
        None
    } else {
        Some(
            Converter::new(from, to, ColorParams::default())
                .map_err(|_| ImageSourceError::Invalid("color conversion"))?,
        )
    };
    let extra = ExtraChannels {
        source: usize::from(has_alpha),
        destination: usize::from(has_alpha),
    };
    let out_len = pixels * (to.components() + extra.destination);
    let rows = (0..image.height).filter_map(|y| image.row(y));
    let samples = if bytes_per_sample == 2 {
        let mut buf: Vec<u16> = rows
            .flat_map(|row| row.as_chunks::<2>().0)
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        if image.alpha == AlphaMode::Premultiplied {
            for pixel in buf.chunks_exact_mut(colors + 1) {
                unpremultiply_u16(pixel, colors);
            }
        }
        RasterSamples::Sixteen(match converter {
            Some(conv) => {
                let mut converted = vec![0; out_len];
                conv.convert_pixels_16(&buf, &mut converted, extra);
                converted
            }
            None => buf,
        })
    } else {
        let mut buf = Vec::with_capacity(pixels * (colors + extra.source));
        for row in rows {
            expand_row_8(image, row, &mut buf);
        }
        if image.alpha == AlphaMode::Premultiplied {
            for pixel in buf.chunks_exact_mut(colors + 1) {
                unpremultiply_u8(pixel, colors);
            }
        }
        RasterSamples::Eight(match converter {
            Some(conv) => {
                let mut converted = vec![0; out_len];
                conv.convert_pixels_8(&buf, &mut converted, extra);
                converted
            }
            None => buf,
        })
    };
    Ok(Raster {
        width: image.width,
        height: image.height,
        components: u8::try_from(to.components())
            .map_err(|_| ImageSourceError::Invalid("too many color components"))?,
        has_alpha,
        samples,
    })
}

fn expand_row_8(image: &ImageData, row: &[u8], out: &mut Vec<u8>) {
    match &image.model {
        SampleModel::Indexed { palette } => {
            for pixel in row.chunks_exact(image.samples_per_pixel()) {
                let (index, alpha) = pixel.split_at(1);
                let entry = usize::from(index[0]) * 3;
                out.extend_from_slice(palette.get(entry..entry + 3).unwrap_or(&[0; 3]));
                out.extend_from_slice(alpha);
            }
        }
        _ if image.bits_per_component == 1 => {
            for x in 0..image.width as usize {
                let byte = row.get(x / 8).copied().unwrap_or(0);
                out.push(if byte & (0x80 >> (x % 8)) != 0 {
                    255
                } else {
                    0
                });
            }
        }
        _ => out.extend_from_slice(row),
    }
}

fn unpremultiply_u8(pixel: &mut [u8], colors: usize) {
    let alpha = u32::from(pixel[colors]);
    if alpha == 0 || alpha == 255 {
        return;
    }
    for sample in &mut pixel[..colors] {
        *sample = ((u32::from(*sample) * 255 + alpha / 2) / alpha).min(255) as u8;
    }
}

fn unpremultiply_u16(pixel: &mut [u16], colors: usize) {
    let alpha = u32::from(pixel[colors]);
    if alpha == 0 || alpha == 65_535 {
        return;
    }
    for sample in &mut pixel[..colors] {
        *sample = ((u32::from(*sample) * 65_535 + alpha / 2) / alpha).min(65_535) as u16;
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ProbeOutputFormat>();
    assert_send_sync::<ProbeDrawOptions>();
    assert_send_sync::<ProbeImageSource>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pnm::Pages;

    #[test]
    fn parses_repository_shapes_script_and_renders_pam_pnm_png_and_trace() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../parity/probe/shapes.txt");
        let script = fs::read_to_string(&path).expect("shapes.txt exists");
        let list = build_display_list(&script, path.parent()).expect("valid shapes script");
        assert_eq!(list.bounds(), Rect::new(0.0, 0.0, 200.0, 200.0));
        assert!(!list.is_empty());

        let pam = render_output(&list, &ProbeDrawOptions::default()).expect("pam render");
        assert!(pam.starts_with(b"P7\n"));
        let decoded = Pages::new(&pam)
            .next()
            .expect("one page")
            .expect("valid pam");
        assert_eq!(
            (decoded.width, decoded.height, decoded.channels),
            (200, 200, 3)
        );

        let pnm = render_output(
            &list,
            &ProbeDrawOptions {
                format: ProbeOutputFormat::Pnm,
                dpi: 72.0,
            },
        )
        .expect("pnm render");
        assert!(pnm.starts_with(b"P6\n"));

        let png = render_output(
            &list,
            &ProbeDrawOptions {
                format: ProbeOutputFormat::Png,
                dpi: 72.0,
            },
        )
        .expect("png render");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let trace = render_output(
            &list,
            &ProbeDrawOptions {
                format: ProbeOutputFormat::Trace,
                dpi: 72.0,
            },
        )
        .expect("trace render");
        let trace_text = String::from_utf8(trace).expect("utf-8 trace");
        assert!(trace_text.contains("<fill_path"));
        assert!(trace_text.contains("<stroke_path"));
        assert!(trace_text.contains("<group"));
    }

    #[test]
    fn dpi_scales_output_dimensions() {
        let script =
            "page 100 50\ncolor 0.2 0.4 0.8 1\nm 0 0\nl 100 0\nl 100 50\nl 0 50\nh\nfill\n";
        let list = build_display_list(script, None).expect("valid rect script");
        let pam = render_output(
            &list,
            &ProbeDrawOptions {
                format: ProbeOutputFormat::Pam,
                dpi: 144.0,
            },
        )
        .expect("144 dpi render");
        let page = Pages::new(&pam)
            .next()
            .expect("one page")
            .expect("valid pam");
        assert_eq!((page.width, page.height), (200, 100));
    }

    #[test]
    fn rejects_missing_page_and_unknown_commands() {
        assert!(build_display_list("color 1 0 0 1\n", None).is_err());
        assert!(build_display_list("page 10 10\nunknown_op 1 2\n", None).is_err());
        assert!(build_display_list("page 10 10\ngroup BadBlend 0.5\n", None).is_err());
        assert!(parse_args(&["--dpi", "0", "a.txt", "b.pam"]).is_err());
        assert!(parse_args(&["--format", "bmp", "a.txt", "b.out"]).is_err());
    }

    #[test]
    fn infers_output_format_from_extension_with_pam_default() {
        assert_eq!(
            ProbeOutputFormat::from_path(Path::new("out.pam")),
            ProbeOutputFormat::Pam
        );
        assert_eq!(
            ProbeOutputFormat::from_path(Path::new("rupdf.out")),
            ProbeOutputFormat::Pam
        );
        assert_eq!(
            ProbeOutputFormat::from_path(Path::new("page.ppm")),
            ProbeOutputFormat::Pnm
        );
        assert_eq!(
            ProbeOutputFormat::from_path(Path::new("page.png")),
            ProbeOutputFormat::Png
        );
        assert_eq!(
            ProbeOutputFormat::from_path(Path::new("page.txt")),
            ProbeOutputFormat::Text
        );
        assert_eq!(
            ProbeOutputFormat::from_path(Path::new("page.trace")),
            ProbeOutputFormat::Trace
        );
    }
}
