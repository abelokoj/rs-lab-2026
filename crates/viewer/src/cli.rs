//! Command-line argument parsing and startup configuration (`ViewerConfig`).
//!
//! Covers every `mupdf-gl` 1.28.7 and `mupdf-curl` flag plus `RuPDF` superset options
//! (`--dark-mode`, `--ui-scale`, `--keymap`, `--tabs`).

use std::fmt;
use std::path::PathBuf;

use rupdf_core::{ColorRgba8, Limits};
use rupdf_display::Layout;
use rupdf_render::AntiAliasing;

use crate::error::ViewerError;

/// Default black-end tint color matching `mupdf-gl` (`#303030`).
pub const DEFAULT_BLACK_TINT: ColorRgba8 = ColorRgba8::rgb(0x30, 0x30, 0x30);

/// Default white-end tint color matching `mupdf-gl` (`#FFFFF0`, warm ivory).
pub const DEFAULT_WHITE_TINT: ColorRgba8 = ColorRgba8::rgb(0xFF, 0xFF, 0xF0);

/// Default rendering resolution in DPI.
pub const DEFAULT_DPI: f32 = 72.0;

/// Minimum allowed zoom resolution in DPI.
pub const MIN_DPI: f32 = 18.0;

/// Maximum allowed zoom resolution in DPI.
pub const MAX_DPI: f32 = 1200.0;

/// Display color transformation mode applied when presenting pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorFilterMode {
    /// Natural document colors.
    #[default]
    Normal,
    /// Full channel inversion (`I` / `-I`).
    Invert,
    /// Photo-preserving dark mode: dark paper with high-contrast light text/vectors while
    /// preserving raster photographs in their natural hues (`Y` / `--dark-mode`).
    DarkPhotoPreserving,
    /// Dual-tone tint mapping black to `black_tint` and white to `white_tint` (`C` / `-B` / `-C`).
    Tint,
}

/// Initial zoom behavior selected from the command line (`-r` or `-Z`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InitialZoomMode {
    /// Explicit resolution in DPI (default `72.0`).
    Dpi(f32),
    /// Fit page width to window (`-Z W` / `-Z fit-width`).
    FitWidth,
    /// Fit page height to window (`-Z H` / `-Z fit-height`).
    FitHeight,
    /// Fit whole page to window (`-Z Z` / `-Z fit-page`).
    FitPage,
}

impl Default for InitialZoomMode {
    fn default() -> Self {
        Self::Dpi(DEFAULT_DPI)
    }
}

/// Source target to open in a viewer tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentTarget {
    /// Local filesystem path.
    LocalPath(PathBuf),
    /// Remote HTTP or HTTPS URL for progressive byte-range loading.
    HttpUrl(String),
}

impl DocumentTarget {
    /// Classifies `raw` into a [`Self::HttpUrl`] or [`Self::LocalPath`], returning any optional
    /// trailing `#<page>` fragment (1-based page number).
    #[must_use]
    pub fn parse(raw: &str) -> (Self, Option<usize>) {
        let lower = raw.to_ascii_lowercase();
        let is_http = lower.starts_with("http://") || lower.starts_with("https://");
        if let Some((base, frag)) = raw.rsplit_once('#')
            && let Ok(page) = frag.parse::<usize>()
            && page > 0
            && !base.is_empty()
        {
            let target = if is_http {
                Self::HttpUrl(base.to_owned())
            } else {
                Self::LocalPath(PathBuf::from(base))
            };
            return (target, Some(page));
        }
        let target = if is_http {
            Self::HttpUrl(raw.to_owned())
        } else {
            Self::LocalPath(PathBuf::from(raw))
        };
        (target, None)
    }

    /// Returns a human-readable short title suitable for a window or tab header.
    #[must_use]
    pub fn display_name(&self) -> String {
        match self {
            Self::LocalPath(path) => path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned()),
            Self::HttpUrl(url) => url
                .rsplit('/')
                .find(|seg| !seg.is_empty())
                .unwrap_or(url.as_str())
                .to_owned(),
        }
    }
}

/// One document open request parsed from CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTarget {
    /// Local path or HTTP(S) URL.
    pub target: DocumentTarget,
    /// Optional 1-based initial page number.
    pub initial_page: Option<usize>,
}

/// Complete viewer startup configuration parsed from command-line flags.
#[derive(Clone)]
pub struct ViewerConfig {
    /// Documents to open (first tab is active; `--tabs` may add more).
    pub targets: Vec<OpenTarget>,
    /// Optional password for encrypted PDF files (`-p`). Redacted in `Debug` output.
    pub password: Option<String>,
    /// Optional display ICC profile path (`-c`).
    pub icc_profile: Option<PathBuf>,
    /// Initial zoom resolution or fit mode (`-r` / `-Z`).
    pub initial_zoom: InitialZoomMode,
    /// Layout parameters for reflowable formats (`-W`, `-H`, `-S`, `-U`, `-X`).
    pub layout: Layout,
    /// Optional path to user CSS stylesheet (`-U`), read into `layout.user_css` on startup.
    pub user_css_path: Option<PathBuf>,
    /// Whether PDF `JavaScript` execution is explicitly disabled via `-J`.
    pub disable_javascript: bool,
    /// Anti-aliasing level (`-A`).
    pub anti_aliasing: AntiAliasing,
    /// Initial display color transformation (`-I`, `-C`, `--dark-mode`).
    pub color_mode: ColorFilterMode,
    /// Black-end tint color (`-B <RRGGBB>`).
    pub black_tint: ColorRgba8,
    /// White-end tint color (`-C <RRGGBB>`).
    pub white_tint: ColorRgba8,
    /// Display gamma exponent (`-G <gamma>`, default `1.0`).
    pub gamma: f32,
    /// Optional explicit UI scaling factor (`-Y <factor>` or `--ui-scale <factor>`).
    /// When `None`, the viewer follows the display's native DPI scale factor.
    pub ui_scale: Option<f32>,
    /// Whether to start directly in fullscreen presentation mode (`-T`).
    pub start_presentation: bool,
    /// Optional path to a custom JSON keybinding file (`--keymap <file>`).
    pub keymap_path: Option<PathBuf>,
    /// Resource limits enforced on document loading, rasterization, and scripting.
    pub limits: Limits,
    /// Whether `-h` / `--help` was requested.
    pub show_help: bool,
    /// Whether `-V` / `--version` was requested.
    pub show_version: bool,
}

impl Default for ViewerConfig {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            password: None,
            icc_profile: None,
            initial_zoom: InitialZoomMode::default(),
            layout: Layout::default(),
            user_css_path: None,
            disable_javascript: false,
            anti_aliasing: AntiAliasing::Full,
            color_mode: ColorFilterMode::Normal,
            black_tint: DEFAULT_BLACK_TINT,
            white_tint: DEFAULT_WHITE_TINT,
            gamma: 1.0,
            ui_scale: None,
            start_presentation: false,
            keymap_path: None,
            limits: Limits::default(),
            show_help: false,
            show_version: false,
        }
    }
}

impl fmt::Debug for ViewerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViewerConfig")
            .field("targets", &self.targets)
            .field("has_password", &self.password.is_some())
            .field("icc_profile", &self.icc_profile)
            .field("initial_zoom", &self.initial_zoom)
            .field("layout", &self.layout)
            .field("user_css_path", &self.user_css_path)
            .field("disable_javascript", &self.disable_javascript)
            .field("anti_aliasing", &self.anti_aliasing)
            .field("color_mode", &self.color_mode)
            .field("black_tint", &self.black_tint)
            .field("white_tint", &self.white_tint)
            .field("gamma", &self.gamma)
            .field("ui_scale", &self.ui_scale)
            .field("start_presentation", &self.start_presentation)
            .field("keymap_path", &self.keymap_path)
            .field("limits", &self.limits)
            .field("show_help", &self.show_help)
            .field("show_version", &self.show_version)
            .finish()
    }
}

impl ViewerConfig {
    /// Parses command-line arguments (excluding `argv[0]`).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Cli`] if an unknown flag is given, a required option value is
    /// missing, or a numeric/hex parameter is malformed.
    pub fn parse_args<S: AsRef<str>>(
        args: impl IntoIterator<Item = S>,
    ) -> Result<Self, ViewerError> {
        let items: Vec<String> = args
            .into_iter()
            .map(|item| item.as_ref().to_owned())
            .collect();
        let mut config = Self::default();
        let mut positionals: Vec<String> = Vec::new();
        let mut index = 0;
        let mut after_double_dash = false;

        while let Some(arg) = items.get(index) {
            if after_double_dash {
                positionals.push(arg.clone());
                index += 1;
                continue;
            }
            if arg == "--" {
                after_double_dash = true;
                index += 1;
                continue;
            }
            match arg.as_str() {
                "-h" | "--help" => {
                    config.show_help = true;
                    index += 1;
                }
                "-V" | "--version" => {
                    config.show_version = true;
                    index += 1;
                }
                "-p" => {
                    let value = take_value(&items, &mut index, "-p")?;
                    config.password = Some(value);
                }
                "-c" => {
                    let value = take_value(&items, &mut index, "-c")?;
                    config.icc_profile = Some(PathBuf::from(value));
                }
                "-r" => {
                    let value = take_value(&items, &mut index, "-r")?;
                    let dpi = parse_positive_f32("-r", &value)?;
                    config.initial_zoom = InitialZoomMode::Dpi(dpi.clamp(MIN_DPI, MAX_DPI));
                }
                "-W" => {
                    let value = take_value(&items, &mut index, "-W")?;
                    config.layout.width = parse_positive_f32("-W", &value)?;
                }
                "-H" => {
                    let value = take_value(&items, &mut index, "-H")?;
                    config.layout.height = parse_non_negative_f32("-H", &value)?;
                }
                "-S" => {
                    let value = take_value(&items, &mut index, "-S")?;
                    config.layout.font_size = parse_positive_f32("-S", &value)?;
                }
                "-U" => {
                    let value = take_value(&items, &mut index, "-U")?;
                    config.user_css_path = Some(PathBuf::from(value));
                }
                "-X" => {
                    config.layout.document_css = false;
                    index += 1;
                }
                "-J" => {
                    config.disable_javascript = true;
                    index += 1;
                }
                "-A" => {
                    let value = take_value(&items, &mut index, "-A")?;
                    config.anti_aliasing = parse_anti_aliasing(&value)?;
                }
                "-I" => {
                    config.color_mode = ColorFilterMode::Invert;
                    index += 1;
                }
                "-B" => {
                    let value = take_value(&items, &mut index, "-B")?;
                    config.black_tint = parse_hex_rgb("-B", &value)?;
                }
                "-C" => {
                    let value = take_value(&items, &mut index, "-C")?;
                    config.white_tint = parse_hex_rgb("-C", &value)?;
                    config.color_mode = ColorFilterMode::Tint;
                }
                "-G" => {
                    let value = take_value(&items, &mut index, "-G")?;
                    config.gamma = parse_positive_f32("-G", &value)?;
                }
                "-T" => {
                    config.start_presentation = true;
                    index += 1;
                }
                "-Z" => {
                    let value = take_value(&items, &mut index, "-Z")?;
                    config.initial_zoom = parse_zoom_mode(&value)?;
                }
                "-Y" => {
                    // `-Y <factor>` sets UI scale (`mupdf-gl`); bare `-Y` enables photo-preserving
                    // dark mode (invert luminance).
                    if let Some(next) = items.get(index + 1)
                        && let Ok(factor) = next.parse::<f32>()
                        && factor.is_finite()
                        && factor > 0.0
                    {
                        config.ui_scale = Some(factor.clamp(0.5, 4.0));
                        index += 2;
                    } else {
                        config.color_mode = ColorFilterMode::DarkPhotoPreserving;
                        index += 1;
                    }
                }
                "--ui-scale" => {
                    let value = take_value(&items, &mut index, "--ui-scale")?;
                    let factor = parse_positive_f32("--ui-scale", &value)?;
                    config.ui_scale = Some(factor.clamp(0.5, 4.0));
                }
                "--dark-mode" | "--invert-luminance" => {
                    config.color_mode = ColorFilterMode::DarkPhotoPreserving;
                    index += 1;
                }
                "--keymap" => {
                    let value = take_value(&items, &mut index, "--keymap")?;
                    config.keymap_path = Some(PathBuf::from(value));
                }
                "--tabs" => {
                    index += 1;
                    let mut added = 0usize;
                    while let Some(next) = items.get(index) {
                        if next.starts_with('-') {
                            break;
                        }
                        let (target, initial_page) = DocumentTarget::parse(next);
                        config.targets.push(OpenTarget {
                            target,
                            initial_page,
                        });
                        added += 1;
                        index += 1;
                    }
                    if added == 0 {
                        return Err(ViewerError::Cli(
                            "--tabs requires at least one document path or URL".to_owned(),
                        ));
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return Err(ViewerError::Cli(format!("unknown option `{other}`")));
                }
                _ => {
                    positionals.push(arg.clone());
                    index += 1;
                }
            }
        }

        // Handle positional arguments: `<document> [page]` or multiple document targets.
        let mut pos_iter = positionals.into_iter().peekable();
        while let Some(raw) = pos_iter.next() {
            let (target, mut initial_page) = DocumentTarget::parse(&raw);
            if initial_page.is_none()
                && let Some(next) = pos_iter.peek()
                && let Ok(page_num) = next.parse::<usize>()
                && page_num > 0
                && !PathBuf::from(next).exists()
            {
                initial_page = Some(page_num);
                let _ = pos_iter.next();
            }
            config.targets.push(OpenTarget {
                target,
                initial_page,
            });
        }

        Ok(config)
    }

    /// Formats the command-line usage message.
    #[must_use]
    pub fn help_text() -> &'static str {
        concat!(
            "rupdf-viewer - Cross-platform pure-Rust document viewer\n\n",
            "USAGE:\n",
            "  rupdf-viewer [OPTIONS] <document | http(s)://url>[#page] [page]\n",
            "  rupdf-viewer [OPTIONS] --tabs <doc1> <doc2> ...\n\n",
            "OPTIONS:\n",
            "  -p <password>      Password for encrypted PDF documents\n",
            "  -c <profile.icc>   Display ICC profile (defaults to sRGB)\n",
            "  -r <dpi>           Initial zoom resolution in DPI (default 72)\n",
            "  -Z <mode>          Zoom mode: W|fit-width, H|fit-height, Z|fit-page, or DPI\n",
            "  -W <width>         Reflowable page width in points (default 420)\n",
            "  -H <height>        Reflowable page height in points (default 595)\n",
            "  -S <size>          Reflowable base font size in points (default 12)\n",
            "  -U <style.css>     User CSS stylesheet for reflowable documents\n",
            "  -X                 Disable publisher/document CSS styles\n",
            "  -J                 Disable PDF JavaScript execution\n",
            "  -A <level>         Anti-aliasing: 0 off, 1..8 bits, 9 center, 10 any-part\n",
            "  -I                 Start in inverted color mode\n",
            "  -B <RRGGBB>        Black tint color for tint mode (default 303030)\n",
            "  -C <RRGGBB>        White tint color and start in tint mode (default FFFFF0)\n",
            "  -G <gamma>         Display gamma correction (default 1.0)\n",
            "  -T                 Start in fullscreen presentation mode\n",
            "  -Y [factor]        UI scaling factor (or photo-preserving dark mode if bare)\n",
            "  --ui-scale <f>     Explicit UI scaling factor (0.5..4.0)\n",
            "  --dark-mode        Start in photo-preserving dark mode\n",
            "  --keymap <file>    Load custom JSON keybinding configuration\n",
            "  --tabs <files...>  Open multiple documents as tabs in one window\n",
            "  -h, --help         Print this help message\n",
            "  -V, --version      Print version information\n"
        )
    }
}

/// Formats the command-line usage text for `--help` and CLI error output.
#[must_use]
pub fn usage_text() -> &'static str {
    ViewerConfig::help_text()
}

fn take_value(items: &[String], index: &mut usize, flag: &str) -> Result<String, ViewerError> {
    let value = items
        .get(*index + 1)
        .ok_or_else(|| ViewerError::Cli(format!("option `{flag}` requires a value")))?
        .clone();
    *index += 2;
    Ok(value)
}

fn parse_positive_f32(flag: &str, value: &str) -> Result<f32, ViewerError> {
    let parsed: f32 = value
        .parse()
        .map_err(|_| ViewerError::Cli(format!("invalid number for `{flag}`: `{value}`")))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return Err(ViewerError::Cli(format!(
            "`{flag}` must be a positive finite number, got `{value}`"
        )));
    }
    Ok(parsed)
}

fn parse_non_negative_f32(flag: &str, value: &str) -> Result<f32, ViewerError> {
    let parsed: f32 = value
        .parse()
        .map_err(|_| ViewerError::Cli(format!("invalid number for `{flag}`: `{value}`")))?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(ViewerError::Cli(format!(
            "`{flag}` must be a non-negative finite number, got `{value}`"
        )));
    }
    Ok(parsed)
}

/// Parses a `mupdf-gl` `-A <level>` anti-aliasing specification.
///
/// # Errors
///
/// Returns [`ViewerError::Cli`] if `value` is not an integer in `0..=10`.
pub fn parse_anti_aliasing(value: &str) -> Result<AntiAliasing, ViewerError> {
    let level: u8 = value.parse().map_err(|_| {
        ViewerError::Cli(format!(
            "invalid anti-aliasing level `{value}` (expected 0..=10)"
        ))
    })?;
    match level {
        0 => Ok(AntiAliasing::Off),
        1..=7 => Ok(AntiAliasing::Bits(level)),
        8 => Ok(AntiAliasing::Full),
        9 => Ok(AntiAliasing::CenterOfPixel),
        10 => Ok(AntiAliasing::AnyPartOfPixel),
        _ => Err(ViewerError::Cli(format!(
            "anti-aliasing level `{level}` out of range 0..=10"
        ))),
    }
}

/// Parses a 6-digit hexadecimal RGB color (with optional leading `#`).
///
/// # Errors
///
/// Returns [`ViewerError::Cli`] if `value` is not 6 ASCII hexadecimal digits.
pub fn parse_hex_rgb(flag: &str, value: &str) -> Result<ColorRgba8, ViewerError> {
    let hex = value.strip_prefix('#').unwrap_or(value);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ViewerError::Cli(format!(
            "`{flag}` expects 6 hex digits RRGGBB, got `{value}`"
        )));
    }
    let r = u8::from_str_radix(&hex[0..2], 16)
        .map_err(|_| ViewerError::Cli(format!("invalid red channel in `{value}`")))?;
    let g = u8::from_str_radix(&hex[2..4], 16)
        .map_err(|_| ViewerError::Cli(format!("invalid green channel in `{value}`")))?;
    let b = u8::from_str_radix(&hex[4..6], 16)
        .map_err(|_| ViewerError::Cli(format!("invalid blue channel in `{value}`")))?;
    Ok(ColorRgba8::rgb(r, g, b))
}

/// Parses a `-Z <mode>` zoom specification (`W`/`fit-width`, `H`/`fit-height`, `Z`/`fit-page`,
/// `actual`, or a positive DPI value).
///
/// # Errors
///
/// Returns [`ViewerError::Cli`] if `value` is unrecognized.
pub fn parse_zoom_mode(value: &str) -> Result<InitialZoomMode, ViewerError> {
    match value.trim() {
        "W" | "w" | "fit-width" | "width" => Ok(InitialZoomMode::FitWidth),
        "H" | "h" | "fit-height" | "height" => Ok(InitialZoomMode::FitHeight),
        "Z" | "z" | "fit-page" | "page" | "auto" => Ok(InitialZoomMode::FitPage),
        "actual" | "100%" => Ok(InitialZoomMode::Dpi(DEFAULT_DPI)),
        other => {
            let dpi = parse_positive_f32("-Z", other)?;
            Ok(InitialZoomMode::Dpi(dpi.clamp(MIN_DPI, MAX_DPI)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_mupdf_and_superset_flags() {
        let cfg = ViewerConfig::parse_args([
            "-p",
            "secret",
            "-c",
            "display.icc",
            "-r",
            "150",
            "-W",
            "500",
            "-H",
            "700",
            "-S",
            "14",
            "-U",
            "user.css",
            "-X",
            "-J",
            "-A",
            "9",
            "-B",
            "102030",
            "-C",
            "#FAF0E6",
            "-G",
            "1.2",
            "-T",
            "-Y",
            "1.5",
            "--keymap",
            "keys.json",
            "https://example.com/manual.pdf#4",
        ])
        .expect("parses cleanly");

        assert_eq!(cfg.password.as_deref(), Some("secret"));
        assert_eq!(cfg.icc_profile, Some(PathBuf::from("display.icc")));
        assert_eq!(cfg.initial_zoom, InitialZoomMode::Dpi(150.0));
        assert_eq!(cfg.layout.width, 500.0);
        assert_eq!(cfg.layout.height, 700.0);
        assert_eq!(cfg.layout.font_size, 14.0);
        assert_eq!(cfg.user_css_path, Some(PathBuf::from("user.css")));
        assert!(!cfg.layout.document_css);
        assert!(cfg.disable_javascript);
        assert_eq!(cfg.anti_aliasing, AntiAliasing::CenterOfPixel);
        assert_eq!(cfg.black_tint, ColorRgba8::rgb(0x10, 0x20, 0x30));
        assert_eq!(cfg.white_tint, ColorRgba8::rgb(0xFA, 0xF0, 0xE6));
        assert_eq!(cfg.color_mode, ColorFilterMode::Tint);
        assert_eq!(cfg.gamma, 1.2);
        assert!(cfg.start_presentation);
        assert_eq!(cfg.ui_scale, Some(1.5));
        assert_eq!(cfg.keymap_path, Some(PathBuf::from("keys.json")));
        assert_eq!(cfg.targets.len(), 1);
        assert_eq!(
            cfg.targets[0].target,
            DocumentTarget::HttpUrl("https://example.com/manual.pdf".to_owned())
        );
        assert_eq!(cfg.targets[0].initial_page, Some(4));
    }

    #[test]
    fn supports_bare_y_dark_mode_and_tabs_and_page_positional() {
        let cfg = ViewerConfig::parse_args(["-Y", "report.pdf", "7"]).expect("parses");
        assert_eq!(cfg.color_mode, ColorFilterMode::DarkPhotoPreserving);
        assert_eq!(cfg.targets.len(), 1);
        assert_eq!(cfg.targets[0].initial_page, Some(7));

        let tabs =
            ViewerConfig::parse_args(["--dark-mode", "--tabs", "a.pdf", "b.epub"]).expect("tabs");
        assert_eq!(tabs.color_mode, ColorFilterMode::DarkPhotoPreserving);
        assert_eq!(tabs.targets.len(), 2);
    }

    #[test]
    fn redacts_password_in_debug() {
        let cfg = ViewerConfig::parse_args(["-p", "top-secret-pw", "doc.pdf"]).expect("parses");
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("top-secret-pw"));
        assert!(debug.contains("has_password: true"));
    }

    #[test]
    fn rejects_invalid_flags_and_hex() {
        assert!(ViewerConfig::parse_args(["--bogus"]).is_err());
        assert!(ViewerConfig::parse_args(["-A", "11"]).is_err());
        assert!(ViewerConfig::parse_args(["-C", "ZZZZZZ"]).is_err());
        assert!(ViewerConfig::parse_args(["-r", "-5"]).is_err());
    }
}
