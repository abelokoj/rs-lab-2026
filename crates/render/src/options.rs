//! Settings for drawing pages.

use std::fmt;
use std::sync::Arc;

use rupdf_color::{ColorSpace, Separations};
use rupdf_core::{CancelToken, Diagnostics, IntRect, Limits, Matrix};
use rupdf_display::DisplayList;
use rupdf_font::{Font, GlyphId};

use crate::inks::can_draw_in;
use crate::{AlphaChannel, AntiAliasing, Background, Depth};

/// How enlarged images are smoothed when the image itself does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ImageFilter {
    /// Sharp pixel edges.
    Nearest,
    /// Straight lines between pixels.
    #[default]
    Linear,
    /// Smooth curves between pixels, sharper than `Linear`.
    Cubic,
}

/// Whether gradients are dithered to hide the steps between 8-bit colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Dithering {
    /// Each color is rounded to the nearest step.
    #[default]
    Off,
    /// A fixed pattern mixes neighboring steps.
    On,
}

/// Whether overprint settings of the page are followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OverprintMode {
    /// Paint leaves the colorants alone that it does not name.
    #[default]
    Follow,
    /// Paint always replaces every colorant.
    Ignore,
}

/// How a page is split up while it is drawn. The result is always the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Splitting {
    /// In one piece, on the calling thread.
    Whole,
    /// In square tiles of this many pixels, on the threads of the current `rayon` pool.
    Tiles(u32),
    /// In tiles of a size that suits most pages.
    #[default]
    Automatic,
}

/// How much of the work is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Finished steps.
    pub done: usize,
    /// All steps.
    pub total: usize,
}

/// Receives [`Progress`], possibly from several threads and out of order.
#[derive(Clone)]
pub struct ProgressListener(Arc<dyn Fn(Progress) + Send + Sync>);

impl ProgressListener {
    /// Wraps a function that is called after each step. It should return quickly.
    #[must_use]
    pub fn new(listener: impl Fn(Progress) + Send + Sync + 'static) -> Self {
        Self(Arc::new(listener))
    }

    pub(crate) fn report(&self, progress: Progress) {
        (self.0)(progress);
    }
}

impl fmt::Debug for ProgressListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProgressListener")
    }
}

/// Draws glyphs that fonts store as SVG documents, which this crate cannot read.
pub trait SvgGlyphs: Send + Sync {
    /// Returns the drawing of a glyph in em with y up, or `None` to draw its plain outline.
    ///
    /// `svg` is the document from the font; see
    /// [`ColorGlyph::Svg`](rupdf_font::ColorGlyph::Svg).
    fn draw(&self, font: &Font, glyph: GlyphId, svg: &[u8]) -> Option<Arc<DisplayList>>;
}

impl fmt::Debug for dyn SvgGlyphs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SvgGlyphs")
    }
}

/// Everything that decides what a rendered page looks like.
///
/// More settings may be added later, so start from the defaults and change fields.
///
/// # Examples
///
/// ```
/// use rupdf_render::RenderOptions;
///
/// let mut options = RenderOptions::for_resolution(144.0);
/// options.min_line_width = 0.5;
/// assert_eq!(options.transform.a, 2.0);
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RenderOptions {
    /// Maps page space to pixels.
    pub transform: Matrix,
    /// The pixels to draw; `None` for all that the page touches.
    pub area: Option<IntRect>,
    /// Color space of the result.
    pub space: ColorSpace,
    /// Space in which the page is drawn before it is converted to `space`.
    ///
    /// Set this to a CMYK space to show on a screen what overprinting and spot colors do in print.
    pub proof_space: Option<ColorSpace>,
    /// What happens to each spot color.
    ///
    /// Those with a channel stay in the result, unless `proof_space` is set or `space` is not one
    /// that pages can be drawn in. They are then shown with process colors.
    pub separations: Separations,
    /// Whether paint can leave some colorants alone.
    pub overprint: OverprintMode,
    /// Bits per sample of the result.
    pub depth: Depth,
    /// Whether the result has alpha.
    pub alpha: AlphaChannel,
    /// What lies below the page.
    pub background: Background,
    /// Edges of paths, clips, and images.
    pub anti_aliasing: AntiAliasing,
    /// Edges of glyphs.
    pub text_anti_aliasing: AntiAliasing,
    /// Thinnest line in pixels. Lines of width 0 are one pixel wide.
    pub min_line_width: f32,
    /// Greatest distance in pixels between a curve and the lines that draw it.
    pub flatness: f32,
    /// Smoothing of enlarged images.
    pub image_filter: ImageFilter,
    /// Dithering of gradients.
    pub dithering: Dithering,
    /// Threads and memory use.
    pub splitting: Splitting,
    /// Pixels per inch stored in the result.
    pub resolution: (f32, f32),
    /// Memory and nesting limits.
    pub limits: Limits,
    /// Stops the work early.
    pub cancel: CancelToken,
    /// Receives warnings about content that was left out.
    pub diagnostics: Diagnostics,
    /// Told about finished work.
    pub progress: Option<ProgressListener>,
    /// Draws SVG glyphs.
    pub svg_glyphs: Option<Arc<dyn SvgGlyphs>>,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            transform: Matrix::IDENTITY,
            area: None,
            space: ColorSpace::device_rgb(),
            proof_space: None,
            separations: Separations::new(),
            overprint: OverprintMode::Follow,
            depth: Depth::Eight,
            alpha: AlphaChannel::None,
            background: Background::Paper,
            anti_aliasing: AntiAliasing::Full,
            text_anti_aliasing: AntiAliasing::Full,
            min_line_width: 0.0,
            flatness: 0.05,
            image_filter: ImageFilter::Linear,
            dithering: Dithering::Off,
            splitting: Splitting::Automatic,
            resolution: (72.0, 72.0),
            limits: Limits::default(),
            cancel: CancelToken::new(),
            diagnostics: Diagnostics::new(),
            progress: None,
            svg_glyphs: None,
        }
    }
}

impl RenderOptions {
    /// Returns the defaults for a page drawn at this many pixels per inch.
    #[must_use]
    pub fn for_resolution(dots_per_inch: f32) -> Self {
        let scale = dots_per_inch / 72.0;
        Self {
            transform: Matrix::scale(scale, scale),
            resolution: (dots_per_inch, dots_per_inch),
            ..Self::default()
        }
    }

    /// The space in which pages are drawn.
    pub(crate) fn drawing_space(&self) -> ColorSpace {
        match &self.proof_space {
            Some(space) => space.clone(),
            None if can_draw_in(&self.space) => self.space.clone(),
            None => ColorSpace::device_rgb(),
        }
    }

    pub(crate) fn tolerance(&self) -> f64 {
        // Below this, curves would only cost time; above it, circles would show corners.
        let flatness = f64::from(self.flatness);
        if flatness.is_nan() {
            0.05
        } else {
            flatness.clamp(0.001, 2.0)
        }
    }
}
