//! Shared I/O channels, colorspace parsing, pixmap conversions, and JSON helpers.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_color::{ColorSpace, ColorSpaceKind, IccProfile};
use rupdf_core::{ColorRgba8, Limits};
use rupdf_display::Layout;
use rupdf_ocr::OcrOutputFormat;
use rupdf_output::OutputFormat;
use rupdf_render::{AlphaChannel, Pixmap, Samples};

use crate::error::{CliError, CliResult};

/// Output streams passed to every CLI command so tests can capture stdout/stderr without spawning
/// subprocesses.
pub struct RunIo<'a> {
    /// Standard output sink.
    pub stdout: &'a mut dyn Write,
    /// Standard error sink.
    pub stderr: &'a mut dyn Write,
    /// Program name reported in usage and error messages (`"rupdf"` or `"mutool"`).
    pub program: String,
    /// Global `--json` mode enabled before the subcommand.
    pub global_json: bool,
}

impl<'a> RunIo<'a> {
    /// Creates an I/O bundle targeting `stdout` and `stderr`.
    #[must_use]
    pub fn new(
        stdout: &'a mut dyn Write,
        stderr: &'a mut dyn Write,
        program: impl Into<String>,
    ) -> Self {
        Self {
            stdout,
            stderr,
            program: program.into(),
            global_json: false,
        }
    }

    /// Writes a pretty-printed JSON payload to `stdout` followed by a newline.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Json`] or [`CliError::Io`] if writing fails.
    pub fn write_json(&mut self, value: &serde_json::Value) -> CliResult<()> {
        let text = serde_json::to_string_pretty(value)?;
        writeln!(self.stdout, "{text}")?;
        Ok(())
    }
}

/// Parsed color space + alpha selection from `-c <name>`.
#[derive(Debug, Clone)]
pub(crate) struct ParsedColorSpace {
    /// Target color space.
    pub(crate) space: ColorSpace,
    /// Whether an alpha channel was requested.
    pub(crate) alpha: AlphaChannel,
    /// Whether 1-bit monochrome halftoning was requested (`-c mono`).
    pub(crate) mono: bool,
}

/// Parses a `MuPDF`-compatible `-c` colorspace string (`mono`, `gray`, `grayalpha`, `rgb`,
/// `rgbalpha`, `bgr`, `bgralpha`, `cmyk`, `cmykalpha`, or `icc:<path>`).
///
/// # Errors
///
/// Returns [`CliError::Usage`] for unrecognized names or unreadable ICC profiles.
pub(crate) fn parse_colorspace(spec: &str) -> CliResult<ParsedColorSpace> {
    let trimmed = spec.trim();
    if let Some(icc_path) = trimmed
        .strip_prefix("icc:")
        .or_else(|| trimmed.strip_prefix("ICC:"))
    {
        let bytes = fs::read(icc_path).map_err(|err| {
            CliError::runtime(format!("cannot read ICC profile {icc_path:?}: {err}"))
        })?;
        let profile = IccProfile::parse(&bytes)?;
        let space = ColorSpace::from_icc(&bytes, profile.components())?;
        return Ok(ParsedColorSpace {
            space,
            alpha: AlphaChannel::None,
            mono: false,
        });
    }

    match trimmed.to_ascii_lowercase().as_str() {
        "m" | "mono" => Ok(ParsedColorSpace {
            space: ColorSpace::device_gray(),
            alpha: AlphaChannel::None,
            mono: true,
        }),
        "g" | "gray" | "grey" => Ok(ParsedColorSpace {
            space: ColorSpace::device_gray(),
            alpha: AlphaChannel::None,
            mono: false,
        }),
        "ga" | "grayalpha" | "greyalpha" => Ok(ParsedColorSpace {
            space: ColorSpace::device_gray(),
            alpha: AlphaChannel::Premultiplied,
            mono: false,
        }),
        "rgb" => Ok(ParsedColorSpace {
            space: ColorSpace::device_rgb(),
            alpha: AlphaChannel::None,
            mono: false,
        }),
        "rgba" | "rgbalpha" => Ok(ParsedColorSpace {
            space: ColorSpace::device_rgb(),
            alpha: AlphaChannel::Premultiplied,
            mono: false,
        }),
        "bgr" => Ok(ParsedColorSpace {
            space: ColorSpace::device_bgr(),
            alpha: AlphaChannel::None,
            mono: false,
        }),
        "bgra" | "bgralpha" => Ok(ParsedColorSpace {
            space: ColorSpace::device_bgr(),
            alpha: AlphaChannel::Premultiplied,
            mono: false,
        }),
        "cmyk" => Ok(ParsedColorSpace {
            space: ColorSpace::device_cmyk(),
            alpha: AlphaChannel::None,
            mono: false,
        }),
        "cmyka" | "cmykalpha" => Ok(ParsedColorSpace {
            space: ColorSpace::device_cmyk(),
            alpha: AlphaChannel::Premultiplied,
            mono: false,
        }),
        _ => Err(CliError::usage(format!(
            "unknown colorspace {spec:?}; expected mono, gray, grayalpha, rgb, rgbalpha, bgr, \
             bgralpha, cmyk, cmykalpha, or icc:<path>"
        ))),
    }
}

/// Parses a human-friendly byte limit (`655360`, `64M`, `1G`, `512K`).
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the size string is malformed or overflows `usize`.
pub(crate) fn parse_byte_size(text: &str) -> CliResult<usize> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("empty byte size"));
    }
    let (digits, mult) = match trimmed.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&trimmed[..trimmed.len() - 1], 1024_usize),
        Some(b'm' | b'M') => (&trimmed[..trimmed.len() - 1], 1024 * 1024),
        Some(b'g' | b'G') => (&trimmed[..trimmed.len() - 1], 1024 * 1024 * 1024),
        _ => (trimmed, 1_usize),
    };
    let base: usize = digits
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid byte limit {text:?}")))?;
    base.checked_mul(mult)
        .ok_or_else(|| CliError::usage(format!("byte limit {text:?} overflows usize")))
}

/// Parses an RGB hex color like `#112233` or `112233`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `spec` is not 6 hex digits.
pub(crate) fn parse_hex_rgb(spec: &str) -> CliResult<ColorRgba8> {
    let hex = spec.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CliError::usage(format!(
            "expected 6-digit hex RGB color, got {spec:?}"
        )));
    }
    let r = u8::from_str_radix(&hex[0..2], 16)
        .map_err(|_| CliError::usage(format!("invalid hex color {spec:?}")))?;
    let g = u8::from_str_radix(&hex[2..4], 16)
        .map_err(|_| CliError::usage(format!("invalid hex color {spec:?}")))?;
    let b = u8::from_str_radix(&hex[4..6], 16)
        .map_err(|_| CliError::usage(format!("invalid hex color {spec:?}")))?;
    Ok(ColorRgba8::rgb(r, g, b))
}

/// Unified output target resolved from `-F <format>` and/or `-o <path>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetFormat {
    /// Standard document/image/print/text/office output format.
    Standard(OutputFormat),
    /// OCR output format (`ocr.txt`, `ocr.html`, `ocr.xhtml`, `ocr.stext`, `ocr.stext.json`,
    /// `ocr.trace`, `ocr.pdf`).
    Ocr(OcrOutputFormat),
}

impl TargetFormat {
    /// Resolves a target format from an explicit `-F` format name or inferred from an output path.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if neither identifies a known format.
    pub(crate) fn resolve(
        explicit: Option<&str>,
        output_path: Option<&str>,
        default: OutputFormat,
    ) -> CliResult<Self> {
        if let Some(name) = explicit {
            if let Ok(ocr) = OcrOutputFormat::from_name(name) {
                return Ok(Self::Ocr(ocr));
            }
            if let Ok(std_fmt) = OutputFormat::from_name(name) {
                return Ok(Self::Standard(std_fmt));
            }
            return Err(CliError::usage(format!("unknown output format {name:?}")));
        }
        if let Some(path) = output_path
            && path != "-"
        {
            if let Ok(ocr) = OcrOutputFormat::from_path(path) {
                return Ok(Self::Ocr(ocr));
            }
            if let Ok(std_fmt) = OutputFormat::from_path(path) {
                return Ok(Self::Standard(std_fmt));
            }
        }
        Ok(Self::Standard(default))
    }

    /// Returns the canonical format name.
    #[must_use]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Standard(fmt) => fmt.name(),
            Self::Ocr(fmt) => fmt.name(),
        }
    }
}

/// Formats a byte slice as lowercase hexadecimal.
#[must_use]
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0F)]));
    }
    out
}

/// Common CLI flags controlling document opening (`-p`, `-W`, `-H`, `-S`, `-U`, `-X`, `-L`, `-m`).
pub(crate) struct OpenOptionFlags<'a> {
    pub(crate) password: Option<&'a str>,
    pub(crate) width: Option<f32>,
    pub(crate) height: Option<f32>,
    pub(crate) font_size: Option<f32>,
    pub(crate) user_css_path: Option<&'a str>,
    pub(crate) disable_doc_css: bool,
    pub(crate) low_memory: bool,
    pub(crate) memory_limit: Option<usize>,
}

/// Builds a [`rupdf::OpenOptions`] from common CLI flags (`-p`, `-W`, `-H`, `-S`, `-U`, `-X`,
/// `-L`, `-m`).
///
/// # Errors
///
/// Returns [`CliError`] if a user CSS file cannot be read or numeric values are invalid.
pub(crate) fn build_open_options(flags: &OpenOptionFlags<'_>) -> CliResult<rupdf::OpenOptions> {
    let mut layout = Layout::default();
    if let Some(w) = flags.width {
        layout.width = w;
    }
    if let Some(h) = flags.height {
        layout.height = h;
    }
    if let Some(s) = flags.font_size {
        layout.font_size = s;
    }
    if let Some(css_path) = flags.user_css_path {
        layout.user_css = fs::read_to_string(css_path).map_err(|err| {
            CliError::runtime(format!("cannot read user CSS {css_path:?}: {err}"))
        })?;
    }
    if flags.disable_doc_css {
        layout.document_css = false;
    }

    let mut limits = Limits::default();
    if flags.low_memory {
        limits.max_cache = 8 << 20;
    }
    if let Some(mem) = flags.memory_limit {
        limits.max_bitmap = mem;
        limits.max_cache = limits.max_cache.min(mem);
    }

    let mut opts = rupdf::OpenOptions::default()
        .with_layout(layout)
        .with_limits(limits);
    if let Some(pw) = flags.password {
        opts = opts.with_password(pw);
    }
    Ok(opts)
}

/// Converts an 8-bit or 16-bit [`Pixmap`] into [`ImageData`] for image encoders.
///
/// # Errors
///
/// Returns [`CliError::Runtime`] if the pixmap color space cannot be represented directly.
pub(crate) fn pixmap_to_image_data(pixmap: &Pixmap) -> CliResult<ImageData> {
    let model = match pixmap.color_space().kind() {
        ColorSpaceKind::Gray | ColorSpaceKind::CalGray => SampleModel::Gray,
        ColorSpaceKind::Rgb | ColorSpaceKind::CalRgb => SampleModel::Rgb,
        ColorSpaceKind::Cmyk => SampleModel::Cmyk,
        ColorSpaceKind::Lab => SampleModel::Lab,
        _ => SampleModel::Other(pixmap.format().colorants().min(255) as u8),
    };
    let alpha = if pixmap.has_alpha() {
        AlphaMode::Premultiplied
    } else {
        AlphaMode::None
    };
    let width = pixmap.width();
    let height = pixmap.height();
    let channels = pixmap.channels();
    let area = pixmap.area();
    let (bits_per_component, stride, data) = match pixmap.samples() {
        Samples::Eight(_) => {
            let stride = (width as usize).saturating_mul(channels);
            let mut buf = Vec::with_capacity(stride.saturating_mul(height as usize));
            for y in area.y0..area.y1 {
                if let Some(row) = pixmap.row_8(y) {
                    buf.extend_from_slice(row);
                }
            }
            (8_u8, stride, buf)
        }
        Samples::Sixteen(_) => {
            let stride = (width as usize).saturating_mul(channels).saturating_mul(2);
            let mut buf = Vec::with_capacity(stride.saturating_mul(height as usize));
            for y in area.y0..area.y1 {
                if let Some(row) = pixmap.row_16(y) {
                    for &sample in row {
                        buf.extend_from_slice(&sample.to_be_bytes());
                    }
                }
            }
            (16_u8, stride, buf)
        }
    };

    Ok(ImageData {
        width,
        height,
        bits_per_component,
        model,
        alpha,
        stride,
        data,
        icc: None,
        dpi: Some(pixmap.resolution()),
        orientation: 1,
    })
}

/// Writes `bytes` to `path` (or to `io.stdout` when `path == "-"`).
///
/// # Errors
///
/// Returns [`CliError::Io`] on write failure.
pub(crate) fn write_output_bytes(
    io: &mut RunIo<'_>,
    path: Option<&str>,
    bytes: &[u8],
) -> CliResult<()> {
    match path {
        None | Some("-") => {
            io.stdout.write_all(bytes)?;
            io.stdout.flush()?;
            Ok(())
        }
        Some(dest) => {
            if let Some(parent) = Path::new(dest).parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            fs::write(dest, bytes)?;
            Ok(())
        }
    }
}

/// Checks whether `path` is a null discard sink (`/dev/null` or `NUL`).
#[must_use]
pub(crate) fn is_null_output(path: &str) -> bool {
    path == "/dev/null" || path.eq_ignore_ascii_case("nul") || path.eq_ignore_ascii_case("null:")
}

/// Writes an [`io::Write`] sink that discards all bytes.
#[derive(Debug, Default)]
pub(crate) struct NullSink;

impl Write for NullSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
