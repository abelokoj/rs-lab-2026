//! Paint, blend modes, and stroke styles.

use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace};

/// Winding rule that decides which points are inside a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FillRule {
    /// Non-zero winding rule (`f` and `W` in PDF).
    #[default]
    NonZero,
    /// Even-odd winding rule (`f*` and `W*` in PDF).
    EvenOdd,
}

/// The 16 PDF blend modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BlendMode {
    /// The source replaces the backdrop.
    #[default]
    Normal,
    /// Multiplies source and backdrop.
    Multiply,
    /// Multiplies the complements, then complements the result.
    Screen,
    /// `HardLight` with source and backdrop swapped.
    Overlay,
    /// Keeps the darker color.
    Darken,
    /// Keeps the lighter color.
    Lighten,
    /// Brightens the backdrop to reflect the source.
    ColorDodge,
    /// Darkens the backdrop to reflect the source.
    ColorBurn,
    /// Multiplies or screens, depending on the source.
    HardLight,
    /// Darkens or lightens softly, depending on the source.
    SoftLight,
    /// Subtracts the darker color from the lighter one.
    Difference,
    /// Like `Difference`, with lower contrast.
    Exclusion,
    /// Hue of the source, saturation and luminosity of the backdrop.
    Hue,
    /// Saturation of the source, hue and luminosity of the backdrop.
    Saturation,
    /// Hue and saturation of the source, luminosity of the backdrop.
    Color,
    /// Luminosity of the source, hue and saturation of the backdrop.
    Luminosity,
}

impl BlendMode {
    /// Every blend mode with its PDF name.
    const NAMES: [(&'static str, Self); 16] = [
        ("Normal", Self::Normal),
        ("Multiply", Self::Multiply),
        ("Screen", Self::Screen),
        ("Overlay", Self::Overlay),
        ("Darken", Self::Darken),
        ("Lighten", Self::Lighten),
        ("ColorDodge", Self::ColorDodge),
        ("ColorBurn", Self::ColorBurn),
        ("HardLight", Self::HardLight),
        ("SoftLight", Self::SoftLight),
        ("Difference", Self::Difference),
        ("Exclusion", Self::Exclusion),
        ("Hue", Self::Hue),
        ("Saturation", Self::Saturation),
        ("Color", Self::Color),
        ("Luminosity", Self::Luminosity),
    ];

    /// Returns the PDF name of this mode.
    #[must_use]
    pub fn name(self) -> &'static str {
        Self::NAMES
            .iter()
            .find(|(_, mode)| *mode == self)
            .map_or("Normal", |(name, _)| name)
    }

    /// Finds a mode by its PDF name. `Compatible` is an old name for `Normal`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        if name == "Compatible" {
            return Some(Self::Normal);
        }
        Self::NAMES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, mode)| *mode)
    }

    /// Returns `true` when each color component blends on its own.
    #[must_use]
    pub const fn is_separable(self) -> bool {
        !matches!(
            self,
            Self::Hue | Self::Saturation | Self::Color | Self::Luminosity
        )
    }
}

/// A solid color with opacity and color-conversion settings.
#[derive(Debug, Clone)]
pub struct Paint {
    /// Color space of `components`.
    pub space: ColorSpace,
    /// One value per component of `space`.
    pub components: Arc<[f32]>,
    /// Opacity from 0 to 1.
    pub alpha: f32,
    /// Rendering intent, black point, and overprint.
    pub params: ColorParams,
}

impl Paint {
    /// Creates an opaque paint with default color settings.
    #[must_use]
    pub fn new(space: ColorSpace, components: impl Into<Arc<[f32]>>) -> Self {
        Self {
            space,
            components: components.into(),
            alpha: 1.0,
            params: ColorParams::default(),
        }
    }

    /// Creates an opaque device gray paint, from 0 (black) to 1 (white).
    #[must_use]
    pub fn gray(level: f32) -> Self {
        Self::new(ColorSpace::device_gray(), [level])
    }

    /// Creates an opaque device RGB paint with components from 0 to 1.
    #[must_use]
    pub fn rgb(red: f32, green: f32, blue: f32) -> Self {
        Self::new(ColorSpace::device_rgb(), [red, green, blue])
    }

    /// Creates an opaque device CMYK paint with components from 0 to 1.
    #[must_use]
    pub fn cmyk(cyan: f32, magenta: f32, yellow: f32, black: f32) -> Self {
        Self::new(ColorSpace::device_cmyk(), [cyan, magenta, yellow, black])
    }

    /// Returns this paint with the given opacity.
    #[must_use]
    pub fn with_alpha(mut self, alpha: f32) -> Self {
        self.alpha = alpha;
        self
    }
}

/// Shape at the ends of open lines and dashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LineCap {
    /// Stops at the end point.
    #[default]
    Butt,
    /// Adds a half circle.
    Round,
    /// Adds half a square.
    Square,
    /// Adds a triangle (XPS).
    Triangle,
}

/// Shape where two line segments meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LineJoin {
    /// Extends the outer edges to a point; becomes `Bevel` past the miter limit.
    #[default]
    Miter,
    /// Adds a circular arc.
    Round,
    /// Cuts the corner off.
    Bevel,
    /// Like `Miter`, but past the limit the point is cut at the limit (XPS).
    MiterClip,
}

/// How a path is stroked.
#[derive(Debug, Clone, PartialEq)]
pub struct StrokeStyle {
    /// Line width; 0 means the thinnest visible line.
    pub width: f32,
    /// Cap at the start of open subpaths.
    pub start_cap: LineCap,
    /// Cap at both ends of inner dashes.
    pub dash_cap: LineCap,
    /// Cap at the end of open subpaths.
    pub end_cap: LineCap,
    /// Join between segments.
    pub join: LineJoin,
    /// Greatest ratio of miter length to line width.
    pub miter_limit: f32,
    /// Distance into the dash pattern at which each subpath starts.
    pub dash_phase: f32,
    /// Alternating dash and gap lengths; empty for a solid line.
    pub dashes: Arc<[f32]>,
    /// Whether thin lines are moved to pixel edges for even width.
    pub adjust: bool,
}

impl Default for StrokeStyle {
    fn default() -> Self {
        Self {
            width: 1.0,
            start_cap: LineCap::Butt,
            dash_cap: LineCap::Butt,
            end_cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 10.0,
            dash_phase: 0.0,
            dashes: Arc::new([]),
            adjust: false,
        }
    }
}

impl StrokeStyle {
    /// Returns the farthest distance the stroke can reach from the path.
    #[must_use]
    pub fn reach(&self) -> f32 {
        let half = self.width.abs() * 0.5;
        let join = match self.join {
            LineJoin::Miter | LineJoin::MiterClip => self.miter_limit.max(1.0),
            LineJoin::Round | LineJoin::Bevel => 1.0,
        };
        half * join.max(std::f32::consts::SQRT_2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_mode_names_round_trip() {
        for (name, mode) in BlendMode::NAMES {
            assert_eq!(BlendMode::from_name(name), Some(mode));
            assert_eq!(mode.name(), name);
        }
        assert_eq!(BlendMode::from_name("Compatible"), Some(BlendMode::Normal));
        assert_eq!(BlendMode::from_name("Nope"), None);
    }

    #[test]
    fn stroke_reach_covers_square_caps_and_miters() {
        let bevel = StrokeStyle {
            width: 2.0,
            join: LineJoin::Bevel,
            ..StrokeStyle::default()
        };
        assert!(bevel.reach() >= std::f32::consts::SQRT_2);
        assert!((StrokeStyle::default().reach() - 5.0).abs() < 1e-6);
    }
}
