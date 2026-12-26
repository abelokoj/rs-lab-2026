//! Encoding and decoding configuration options.

use rupdf_color::{ColorParams, ColorSpace, Converter};
use rupdf_core::{CancelToken, ColorRgba8, Diagnostics, Limits};
use rupdf_display::Paint;

use crate::BarcodeFormat;

/// Error correction strength for 2D symbologies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EccLevel {
    /// Symbology-defined default (e.g., `M` for QR/`rMQR`, ~23% for Aztec, auto for `PDF417`).
    #[default]
    Auto,
    /// Low recovery (~7% for QR/Micro QR).
    Low,
    /// Medium recovery (~15% for QR/Micro QR/`rMQR`).
    Medium,
    /// Quartile recovery (~25% for QR/Micro QR).
    Quartile,
    /// High recovery (~30% for QR/`rMQR`).
    High,
    /// Explicit numeric level (`0..=8` for `PDF417`, or percentage `5..=95` for Aztec).
    Level(u8),
}

/// Placement of human-readable interpretation (HRI) text on rendered symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HriMode {
    /// Do not render human-readable text.
    #[default]
    None,
    /// Render human-readable text centered below the bars or matrix.
    Below,
    /// Render human-readable text centered above the bars or matrix.
    Above,
}

/// Whether optional check digits are appended or verified (e.g., Code 39 Mod-43, ITF Mod-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChecksumMode {
    /// Follow the symbology's default rule.
    #[default]
    Auto,
    /// Emit or require the optional check digit.
    Include,
    /// Omit or do not strip the optional check digit.
    Omit,
}

/// Character-set interpretation for Code 39 and Code 93.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AsciiMode {
    /// Native 43/47-character alphabet.
    #[default]
    Standard,
    /// Full 7-bit ASCII encoding/decoding via shift sequences.
    FullAscii,
}

/// GS1 formatting mode for `Code128` (`GS1-128`), `DataMatrix`, `QrCode`, `Aztec`, and `DataBar`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Gs1Mode {
    /// Plain payload encoding.
    #[default]
    Standard,
    /// Emit leading FNC1 and interpret GS1 Application Identifier parentheses/FNC1 separators.
    Gs1,
}

/// Preferred layout family for Aztec Code symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AztecStyle {
    /// Choose Compact (1–4 layers) when the payload fits, otherwise Full-Range (1–32 layers).
    #[default]
    Auto,
    /// Force Compact bullseye (1–4 layers).
    Compact,
    /// Force Full-Range bullseye (1–32 layers).
    FullRange,
}

/// Preferred matrix shape for Data Matrix ECC 200 symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DataMatrixShape {
    /// Prefer square symbols (ISO/IEC 16022 default).
    #[default]
    Auto,
    /// Restrict to square symbols (`10x10` through `144x144`).
    Square,
    /// Prefer rectangular symbols (`8x18` through `16x48`) when the payload fits.
    Rectangular,
}

/// Operating mode for `MaxiCode` (ISO/IEC 16023).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MaxiCodeMode {
    /// Mode 2: Structured Carrier Message with numeric postal code.
    Mode2,
    /// Mode 3: Structured Carrier Message with alphanumeric postal code.
    Mode3,
    /// Mode 4: Standard general-purpose symbol with Standard Error Correction.
    #[default]
    Mode4,
    /// Mode 5: General-purpose symbol with Full Enhanced Error Correction.
    Mode5,
    /// Mode 6: Reader Programming mode.
    Mode6,
}

impl MaxiCodeMode {
    /// Returns the numeric mode value (2 through 6).
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::Mode2 => 2,
            Self::Mode3 => 3,
            Self::Mode4 => 4,
            Self::Mode5 => 5,
            Self::Mode6 => 6,
        }
    }

    /// Converts a numeric mode value (2 through 6) back into [`Self`].
    #[must_use]
    pub const fn from_number(value: u8) -> Option<Self> {
        match value {
            2 => Some(Self::Mode2),
            3 => Some(Self::Mode3),
            4 => Some(Self::Mode4),
            5 => Some(Self::Mode5),
            6 => Some(Self::Mode6),
            _ => None,
        }
    }
}

/// Row stacking mode for GS1 `DataBar` and `DataBarExpanded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StackedMode {
    /// Single linear row.
    #[default]
    SingleRow,
    /// Multi-row stacked layout separated by finder/separator tracks.
    Stacked,
}

/// Color specification for barcode foreground and background painting.
#[derive(Debug, Clone, PartialEq)]
pub struct BarcodeColor {
    /// Color space of `components`.
    pub space: ColorSpace,
    /// Component values in `[0.0, 1.0]` for `space`.
    pub components: Vec<f32>,
    /// Opacity in `[0.0, 1.0]`.
    pub alpha: f32,
}

impl BarcodeColor {
    /// Opaque black in device sRGB.
    #[must_use]
    pub fn black() -> Self {
        Self::rgb(0.0, 0.0, 0.0)
    }

    /// Opaque white in device sRGB.
    #[must_use]
    pub fn white() -> Self {
        Self::rgb(1.0, 1.0, 1.0)
    }

    /// Opaque device gray (`0.0` = black, `1.0` = white).
    #[must_use]
    pub fn gray(level: f32) -> Self {
        Self {
            space: ColorSpace::device_gray(),
            components: vec![level.clamp(0.0, 1.0)],
            alpha: 1.0,
        }
    }

    /// Opaque device sRGB color with components in `[0.0, 1.0]`.
    #[must_use]
    pub fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self {
            space: ColorSpace::device_rgb(),
            components: vec![r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)],
            alpha: 1.0,
        }
    }

    /// Opaque device CMYK color with ink amounts in `[0.0, 1.0]`.
    #[must_use]
    pub fn cmyk(c: f32, m: f32, y: f32, k: f32) -> Self {
        Self {
            space: ColorSpace::device_cmyk(),
            components: vec![
                c.clamp(0.0, 1.0),
                m.clamp(0.0, 1.0),
                y.clamp(0.0, 1.0),
                k.clamp(0.0, 1.0),
            ],
            alpha: 1.0,
        }
    }

    /// Creates a color from an 8-bit [`ColorRgba8`].
    #[must_use]
    pub fn from_rgba8(color: ColorRgba8) -> Self {
        Self {
            space: ColorSpace::device_rgb(),
            components: vec![
                f32::from(color.r) / 255.0,
                f32::from(color.g) / 255.0,
                f32::from(color.b) / 255.0,
            ],
            alpha: f32::from(color.a) / 255.0,
        }
    }

    /// Creates a color in an arbitrary [`ColorSpace`].
    #[must_use]
    pub fn new(space: ColorSpace, components: Vec<f32>) -> Self {
        Self {
            space,
            components,
            alpha: 1.0,
        }
    }

    /// Returns this color with the given opacity in `[0.0, 1.0]`.
    #[must_use]
    pub fn with_alpha(mut self, alpha: f32) -> Self {
        self.alpha = alpha.clamp(0.0, 1.0);
        self
    }

    /// Converts this color into a [`Paint`] for [`rupdf_display::DisplayList`] emission.
    #[must_use]
    pub fn to_paint(&self) -> Paint {
        Paint::new(self.space.clone(), self.components.clone()).with_alpha(self.alpha)
    }

    /// Converts this color to 8-bit sRGB [`ColorRgba8`].
    #[must_use]
    pub fn to_rgba8(&self) -> ColorRgba8 {
        let mut rgb = [0.0_f32; 3];
        if self.space == ColorSpace::device_rgb() && self.components.len() >= 3 {
            rgb.copy_from_slice(&self.components[..3]);
        } else if self.space == ColorSpace::device_gray() && !self.components.is_empty() {
            let g = self.components[0];
            rgb = [g, g, g];
        } else if let Ok(converter) = Converter::new(
            &self.space,
            &ColorSpace::device_rgb(),
            ColorParams::default(),
        ) {
            converter.convert(&self.components, &mut rgb);
        }
        let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        ColorRgba8::rgba(
            to_u8(rgb[0]),
            to_u8(rgb[1]),
            to_u8(rgb[2]),
            to_u8(self.alpha),
        )
    }
}

/// Configuration for encoding a barcode symbol.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct EncodeOptions {
    /// Error correction level for 2D symbologies.
    pub ecc: EccLevel,
    /// Quiet zone width in modules on all sides; `None` uses the symbology standard minimum.
    pub quiet_zone: Option<u32>,
    /// Default pixels per module when rasterizing with [`crate::BarcodeSymbol::to_pixmap`].
    pub module_size: u32,
    /// Height in modules for 1D linear barcodes.
    pub bar_height: u32,
    /// Human-readable interpretation text placement.
    pub hri: HriMode,
    /// Optional check-digit behavior (Code 39 Mod-43, ITF Mod-10).
    pub checksum: ChecksumMode,
    /// Standard vs. Full ASCII mode for Code 39 and Code 93.
    pub ascii: AsciiMode,
    /// Standard vs. GS1 mode (`GS1-128` FNC1 prefix).
    pub gs1: Gs1Mode,
    /// Foreground (dark module) color.
    pub foreground: BarcodeColor,
    /// Background (light module / quiet zone) color.
    pub background: BarcodeColor,
    /// Optional ECI (Extended Channel Interpretation) designator (`0..=999_999`).
    pub eci: Option<u32>,
    /// Optional 2-digit or 5-digit add-on supplement for `Ean13` and `UpcA`.
    pub addon: Option<String>,
    /// Compact vs. Full-Range preference for Aztec Code.
    pub aztec_style: AztecStyle,
    /// Square vs. rectangular preference for Data Matrix ECC 200.
    pub data_matrix_shape: DataMatrixShape,
    /// Operating mode (2–6) for `MaxiCode`.
    pub maxicode_mode: MaxiCodeMode,
    /// Optional data-column count (`1..=30` for `PDF417`, `1..=4` for `MicroPDF417`).
    pub pdf417_columns: Option<u8>,
    /// Single-row vs. stacked layout for GS1 `DataBar` and `DataBarExpanded`.
    pub stacked: StackedMode,
    /// Memory limits for rasterizing the encoded symbol.
    pub limits: Limits,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            ecc: EccLevel::Auto,
            quiet_zone: None,
            module_size: 4,
            bar_height: 30,
            hri: HriMode::None,
            checksum: ChecksumMode::Auto,
            ascii: AsciiMode::Standard,
            gs1: Gs1Mode::Standard,
            foreground: BarcodeColor::black(),
            background: BarcodeColor::white(),
            eci: None,
            addon: None,
            aztec_style: AztecStyle::Auto,
            data_matrix_shape: DataMatrixShape::Auto,
            maxicode_mode: MaxiCodeMode::Mode4,
            pdf417_columns: None,
            stacked: StackedMode::SingleRow,
            limits: Limits::default(),
        }
    }
}

impl EncodeOptions {
    /// Creates default encoding options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// How aggressively the decoder searches for symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ScanEffort {
    /// Quick scan using sparse scanlines and single binarizer.
    Fast,
    /// Balanced scan across both Otsu and adaptive binarization where needed.
    #[default]
    Normal,
    /// Exhaustive scanlines, multiple binarizers, inverted polarity, and sub-region probing.
    TryHarder,
}

/// Which orientations the decoder attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RotationMode {
    /// Only upright (0°) symbols.
    UprightOnly,
    /// Upright plus 90°, 180°, and 270° rotations.
    Cardinal,
    /// Cardinal rotations plus perspective/skew-tolerant 2D detection.
    #[default]
    Auto,
}

/// Image binarization strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BinarizerMode {
    /// Try global Otsu first, then local adaptive binarization if needed.
    #[default]
    Auto,
    /// Use only global Otsu thresholding.
    GlobalOtsu,
    /// Use only local adaptive block thresholding.
    LocalAdaptive,
}

/// Configuration for decoding barcodes from pixmaps, images, or display lists.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DecodeOptions {
    /// Formats to look for; empty means try all 14 supported ISO formats.
    pub formats: Vec<BarcodeFormat>,
    /// Effort level controlling scan density and fallback passes.
    pub effort: ScanEffort,
    /// Allowed symbol rotations and perspective handling.
    pub rotation: RotationMode,
    /// Thresholding algorithm used to binarize grayscale images.
    pub binarizer: BinarizerMode,
    /// Maximum number of barcodes returned per image or page.
    pub max_results: usize,
    /// Resolution (DPI) used when rasterizing a [`rupdf_display::DisplayList`] in [`crate::decode_page`].
    pub render_dpi: f32,
    /// Whether Code 39 and Code 93 decode Full ASCII shift sequences.
    pub ascii: AsciiMode,
    /// Whether Code 39 verifies and strips an optional Mod-43 check digit.
    pub verify_code39_checksum: ChecksumMode,
    /// Memory limits for intermediate grayscale/binary buffers and page rendering.
    pub limits: Limits,
    /// Cooperative cancellation token checked throughout scanning.
    pub cancel: CancelToken,
    /// Diagnostics sink for non-fatal warnings encountered during decoding.
    pub diagnostics: Diagnostics,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            formats: Vec::new(),
            effort: ScanEffort::Normal,
            rotation: RotationMode::Auto,
            binarizer: BinarizerMode::Auto,
            max_results: 32,
            render_dpi: 200.0,
            ascii: AsciiMode::Standard,
            verify_code39_checksum: ChecksumMode::Auto,
            limits: Limits::default(),
            cancel: CancelToken::new(),
            diagnostics: Diagnostics::new(),
        }
    }
}

impl DecodeOptions {
    /// Creates default decoding options (all 14 supported formats, normal effort, auto rotation).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when `format` is enabled by this filter.
    #[must_use]
    pub fn allows(&self, format: BarcodeFormat) -> bool {
        self.formats.is_empty() || self.formats.contains(&format)
    }
}
