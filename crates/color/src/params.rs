//! Options that steer a color conversion.

/// How colors outside the destination's range are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RenderingIntent {
    /// Compresses the whole range, for photographs.
    Perceptual,
    /// Keeps colors relative to the paper white; clips the rest.
    #[default]
    RelativeColorimetric,
    /// Prefers vivid colors, for charts.
    Saturation,
    /// Keeps colors exactly, including the tint of the source paper.
    AbsoluteColorimetric,
}

impl RenderingIntent {
    /// Reads a PDF intent name; unknown names mean relative colorimetric, as PDF requires.
    #[must_use]
    pub fn from_pdf_name(name: &str) -> Self {
        match name {
            "Perceptual" => Self::Perceptual,
            "Saturation" => Self::Saturation,
            "AbsoluteColorimetric" => Self::AbsoluteColorimetric,
            _ => Self::RelativeColorimetric,
        }
    }
}

/// Whether the darkest source color is mapped to the darkest destination color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BlackPoint {
    /// Map black to black.
    #[default]
    On,
    /// Leave dark colors alone, clipping what cannot be shown.
    Off,
}

/// The overprint setting of the graphics state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Overprint {
    /// Painting replaces every colorant.
    #[default]
    Off,
    /// Painting leaves unnamed colorants alone (`OPM` 0).
    On,
    /// As `On`, and a zero `DeviceCMYK` component also leaves its ink alone (`OPM` 1).
    OnPreserveZero,
}

/// Everything that affects a conversion besides its two color spaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ColorParams {
    /// How out-of-range colors are handled.
    pub intent: RenderingIntent,
    /// Black-point compensation. Ignored for the absolute intent.
    pub black_point: BlackPoint,
    /// Overprinting. It selects written components and never changes converted values.
    pub overprint: Overprint,
}
