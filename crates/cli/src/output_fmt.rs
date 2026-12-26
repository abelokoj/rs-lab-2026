//! Shared I/O channels, colorspace parsing, pixmap conversions, and JSON helpers.

use std::borrow::Cow;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rupdf::{NotesPlacement, OfficeOptions, TrackedChanges};
use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_color::{ColorSpace, ColorSpaceKind, IccProfile};
use rupdf_core::{ColorRgba8, Limits};
use rupdf_display::Layout;
use rupdf_font::cmap::{BundledCMaps, CMapSource};
use rupdf_font::{Font, FontLibrary};
use rupdf_ocr::OcrOutputFormat;
use rupdf_output::OutputFormat;
use rupdf_pdf::resource::LoaderOptions;
use rupdf_render::{AlphaChannel, Pixmap, Samples};

use crate::args::ParsedArgs;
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

/// Environment variable supplying external font search directories.
pub(crate) const ENV_FONT_DIR: &str = "RUPDF_FONT_DIR";
/// Environment variable supplying external `CMap` search directories.
pub(crate) const ENV_CMAP_DIR: &str = "RUPDF_CMAP_DIR";

/// Directory-backed [`CMapSource`] resolving named `CMap` files and `usecmap` dependencies across
/// configured search directories.
#[derive(Debug, Clone)]
pub(crate) struct DirCMapSource {
    /// Ordered list of directories searched for named `CMap` files.
    pub(crate) dirs: Vec<PathBuf>,
}

impl DirCMapSource {
    /// Creates a new directory-backed `CMap` source.
    #[must_use]
    pub(crate) fn new(dirs: Vec<PathBuf>) -> Self {
        Self { dirs }
    }
}

impl CMapSource for DirCMapSource {
    fn cmap(&self, name: &str) -> Option<Cow<'_, [u8]>> {
        if name.is_empty() || name.contains(['/', '\\', '\0']) || name.contains("..") {
            return None;
        }
        for dir in &self.dirs {
            let candidate = dir.join(name);
            if let Ok(bytes) = fs::read(&candidate) {
                return Some(Cow::Owned(bytes));
            }
            let with_ext = dir.join(format!("{name}.cmap"));
            if let Ok(bytes) = fs::read(&with_ext) {
                return Some(Cow::Owned(bytes));
            }
        }
        BundledCMaps.cmap(name)
    }
}

/// Collects validated explicit CLI directories followed by any existing directories from `env_var`.
pub(crate) fn resolve_search_dirs(
    explicit: &[String],
    env_var: &str,
    label: &str,
) -> CliResult<Vec<PathBuf>> {
    resolve_search_dirs_with_env(explicit, env::var_os(env_var).as_deref(), label)
}

/// Testable implementation of [`resolve_search_dirs`] accepting an explicit environment value.
pub(crate) fn resolve_search_dirs_with_env(
    explicit: &[String],
    env_val: Option<&std::ffi::OsStr>,
    label: &str,
) -> CliResult<Vec<PathBuf>> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for raw in explicit {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let meta = fs::metadata(trimmed).map_err(|err| {
            CliError::runtime(format!("cannot read {label} directory {trimmed:?}: {err}"))
        })?;
        if !meta.is_dir() {
            return Err(CliError::runtime(format!(
                "{label} path {trimmed:?} is not a directory"
            )));
        }
        let pb = PathBuf::from(trimmed);
        if !dirs.contains(&pb) {
            dirs.push(pb);
        }
    }
    if let Some(os_val) = env_val
        && !os_val.is_empty()
    {
        for path in env::split_paths(os_val) {
            if !path.as_os_str().is_empty() && path.is_dir() && !dirs.contains(&path) {
                dirs.push(path);
            }
        }
    }
    Ok(dirs)
}

/// Loads all readable font faces from `dirs` into a [`FontLibrary`] backed by bundled and system fonts.
pub(crate) fn build_font_library(dirs: &[PathBuf]) -> CliResult<Arc<FontLibrary>> {
    let library = FontLibrary::bundled().with_system_fonts();
    for dir in dirs {
        load_fonts_in_dir(&library, dir)?;
    }
    Ok(Arc::new(library))
}

fn load_fonts_in_dir(library: &FontLibrary, dir: &Path) -> CliResult<()> {
    let entries = fs::read_dir(dir).map_err(|err| {
        CliError::runtime(format!(
            "cannot read font directory {:?}: {err}",
            dir.display()
        ))
    })?;
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    paths.sort();

    for path in paths {
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        let shared: Arc<[u8]> = raw.into();
        for face_index in 0..64_u32 {
            match Font::from_bytes(Arc::clone(&shared), face_index) {
                Ok(font) => library.add(font),
                Err(_) => break,
            }
        }
    }
    Ok(())
}

/// Applies `--font-dir`, `--cmap-dir`, `RUPDF_FONT_DIR`, and `RUPDF_CMAP_DIR` to [`rupdf::OpenOptions`].
pub(crate) fn apply_resource_dirs(
    mut opts: rupdf::OpenOptions,
    font_dirs: &[String],
    cmap_dirs: &[String],
) -> CliResult<rupdf::OpenOptions> {
    let resolved_fonts = resolve_search_dirs(font_dirs, ENV_FONT_DIR, "font")?;
    if !resolved_fonts.is_empty() {
        opts = opts.with_fonts(build_font_library(&resolved_fonts)?);
    }
    let resolved_cmaps = resolve_search_dirs(cmap_dirs, ENV_CMAP_DIR, "CMap")?;
    if !resolved_cmaps.is_empty() {
        opts.cmaps = Some(Arc::new(DirCMapSource::new(resolved_cmaps)));
    }
    Ok(opts)
}

/// Applies `--font-dir` and `--cmap-dir` from `parsed` (plus env vars) to `opts`.
pub(crate) fn apply_parsed_resource_dirs(
    opts: rupdf::OpenOptions,
    parsed: &ParsedArgs,
) -> CliResult<rupdf::OpenOptions> {
    apply_resource_dirs(
        opts,
        parsed.long_values("font-dir"),
        parsed.long_values("cmap-dir"),
    )
}

/// Builds [`LoaderOptions`] configured with `--font-dir`, `--cmap-dir`, and environment variables.
pub(crate) fn build_loader_options(parsed: &ParsedArgs) -> CliResult<LoaderOptions> {
    static DEFAULT_FONTS: LazyLock<Arc<FontLibrary>> =
        LazyLock::new(|| Arc::new(FontLibrary::bundled().with_system_fonts()));
    let mut opts = LoaderOptions::default();
    let resolved_fonts = resolve_search_dirs(parsed.long_values("font-dir"), ENV_FONT_DIR, "font")?;
    if !resolved_fonts.is_empty() {
        opts.fonts = build_font_library(&resolved_fonts)?;
    } else {
        opts.fonts = Arc::clone(&DEFAULT_FONTS);
    }
    let resolved_cmaps = resolve_search_dirs(parsed.long_values("cmap-dir"), ENV_CMAP_DIR, "CMap")?;
    if !resolved_cmaps.is_empty() {
        opts.cmaps = Arc::new(DirCMapSource::new(resolved_cmaps));
    }
    Ok(opts)
}

/// Common CLI flags controlling document opening (`-p`, `-W`, `-H`, `-S`, `-U`, `-X`, `-L`, `-m`,
/// `--font-dir`, `--cmap-dir`, `--notes`, `--tracked-changes`, `--include-comments`,
/// `--include-hidden`).
#[derive(Default)]
pub(crate) struct OpenOptionFlags<'a> {
    pub(crate) password: Option<&'a str>,
    pub(crate) width: Option<f32>,
    pub(crate) height: Option<f32>,
    pub(crate) font_size: Option<f32>,
    pub(crate) user_css_path: Option<&'a str>,
    pub(crate) disable_doc_css: bool,
    pub(crate) low_memory: bool,
    pub(crate) memory_limit: Option<usize>,
    pub(crate) font_dirs: &'a [String],
    pub(crate) cmap_dirs: &'a [String],
    pub(crate) notes: Option<&'a str>,
    pub(crate) tracked_changes: Option<&'a str>,
    pub(crate) include_comments: bool,
    pub(crate) include_hidden: bool,
}

/// Parses `--notes`, `--tracked-changes`, `--include-comments`, and `--include-hidden` into
/// [`OfficeOptions`].
pub(crate) fn parse_office_options(flags: &OpenOptionFlags<'_>) -> CliResult<OfficeOptions> {
    let mut office = OfficeOptions::default();
    if let Some(notes_raw) = flags.notes {
        office.notes = match notes_raw.trim().to_ascii_lowercase().as_str() {
            "after" | "end" => NotesPlacement::AfterPresentation,
            "slide" | "below" | "inline" => NotesPlacement::AfterEachSlide,
            "omit" | "none" | "off" | "no" => NotesPlacement::Omit,
            other => {
                return Err(CliError::usage(format!(
                    "invalid --notes {other:?}; expected after, slide, or omit"
                )));
            }
        };
    }
    if let Some(tc_raw) = flags.tracked_changes {
        office.tracked_changes = match tc_raw.trim().to_ascii_lowercase().as_str() {
            "accept" | "accepted" | "final" => TrackedChanges::Accept,
            "reject" | "rejected" | "original" => TrackedChanges::Reject,
            "markup" | "all" | "show" => TrackedChanges::ShowMarkup,
            other => {
                return Err(CliError::usage(format!(
                    "invalid --tracked-changes {other:?}; expected accept, reject, or markup"
                )));
            }
        };
    }
    office.include_comments = flags.include_comments;
    office.include_hidden = flags.include_hidden;
    Ok(office)
}

/// Builds a [`rupdf::OpenOptions`] from common CLI flags (`-p`, `-W`, `-H`, `-S`, `-U`, `-X`,
/// `-L`, `-m`, `--font-dir`, `--cmap-dir`, `--notes`, `--tracked-changes`, `--include-comments`,
/// `--include-hidden`) and `RUPDF_FONT_DIR` / `RUPDF_CMAP_DIR`.
///
/// # Errors
///
/// Returns [`CliError`] if a user CSS file, Office option, or resource directory is invalid.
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

    let office = parse_office_options(flags)?;
    let mut opts = rupdf::OpenOptions::default()
        .with_layout(layout)
        .with_limits(limits)
        .with_office(office);
    if let Some(pw) = flags.password {
        opts = opts.with_password(pw);
    }
    apply_resource_dirs(opts, flags.font_dirs, flags.cmap_dirs)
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
