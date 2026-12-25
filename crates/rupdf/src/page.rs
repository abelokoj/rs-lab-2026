//! High-level [`Page`] handle and [`RenderConfig`] for rendering, text extraction, and search.

use std::sync::{Arc, OnceLock};

use rupdf_color::{ColorSpace, Separations};
use rupdf_core::{CancelToken, Diagnostics, IntRect, Limits, Matrix, Rect};
use rupdf_display::{DisplayList, Link, PageOptions, PageParts, Usage};
use rupdf_pdf::content::{PageChange, Presentation, Transition as PdfTransition};
use rupdf_pdf::interactive::{Annotation, annotations as pdf_annotations};
use rupdf_render::{
    AlphaChannel, AntiAliasing, Background, Depth, Dithering, ImageFilter, OverprintMode, Pixmap,
    ProgressListener, RenderError, RenderOptions, Renderer, Splitting, SvgGlyphs,
};
use rupdf_stext::{SearchHit, SearchOptions, Searcher, StextOptions, TextPage};

use crate::document::Document;
use crate::error::Error;

/// Options controlling how a page's [`DisplayList`] is built (usage, parts, cancellation).
pub type DisplayOptions = PageOptions;

/// Options controlling structured text extraction from a [`Page`].
pub type TextOptions = StextOptions;

/// High-level rasterization settings passed to [`Page::render`], [`Page::render_bands`], and
/// [`Page::render_area`].
///
/// Start from [`RenderConfig::default`], [`RenderConfig::for_dpi`], or [`RenderConfig::for_scale`]
/// and customize individual fields.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RenderConfig {
    /// Target resolution in dots per inch (default `72.0`, i.e. 1 pixel = 1 point).
    pub dpi: f32,
    /// Additional clockwise rotation in degrees (default `0.0`).
    ///
    /// Ignored when [`Self::transform`] is explicitly set.
    pub rotation: f32,
    /// Explicit affine matrix mapping page space to pixel space.
    ///
    /// When `None`, the matrix is derived from [`Self::dpi`] and [`Self::rotation`] with rotated
    /// bounds shifted so the top-left pixel sits at `(0, 0)`.
    pub transform: Option<Matrix>,
    /// Optional pixel rectangle restricting output to a sub-area.
    pub area: Option<IntRect>,
    /// Output color space (default `sRGB`).
    pub space: ColorSpace,
    /// Optional proof color space (such as CMYK) drawn first before converting to [`Self::space`].
    pub proof_space: Option<ColorSpace>,
    /// Spot color handling.
    pub separations: Separations,
    /// Whether PDF overprint flags are honored.
    pub overprint: OverprintMode,
    /// Sample bit depth (8 or 16 bits per channel).
    pub depth: Depth,
    /// Whether an alpha channel is included in the output [`Pixmap`].
    pub alpha: AlphaChannel,
    /// Backdrop painted before page contents.
    pub background: Background,
    /// Anti-aliasing level for paths, clips, and images.
    pub anti_aliasing: AntiAliasing,
    /// Anti-aliasing level for text glyphs.
    pub text_anti_aliasing: AntiAliasing,
    /// Minimum stroke width in pixels (`0.0` draws hairlines as 1 pixel).
    pub min_line_width: f32,
    /// Curve flattening tolerance in pixels.
    pub flatness: f32,
    /// Resampling filter for enlarged images.
    pub image_filter: ImageFilter,
    /// Gradient dithering mode.
    pub dithering: Dithering,
    /// Tile-splitting and parallelism mode.
    pub splitting: Splitting,
    /// Rendering intent for optional content layers and annotations.
    pub usage: Usage,
    /// Which parts of the page to draw (contents, annotations, or both).
    pub parts: PageParts,
    /// Optional override for memory and nesting [`Limits`]; `None` inherits the document's limits.
    pub limits: Option<Limits>,
    /// Optional override for [`CancelToken`]; `None` inherits the document's token.
    pub cancel: Option<CancelToken>,
    /// Optional progress callback notified as tiles complete.
    pub progress: Option<ProgressListener>,
    /// Optional custom `OpenType` SVG glyph painter; `None` uses the document's built-in hook.
    pub svg_glyphs: Option<Arc<dyn SvgGlyphs>>,
}

impl Default for RenderConfig {
    fn default() -> Self {
        let defaults = RenderOptions::default();
        Self {
            dpi: 72.0,
            rotation: 0.0,
            transform: None,
            area: None,
            space: defaults.space,
            proof_space: defaults.proof_space,
            separations: defaults.separations,
            overprint: defaults.overprint,
            depth: defaults.depth,
            alpha: defaults.alpha,
            background: defaults.background,
            anti_aliasing: defaults.anti_aliasing,
            text_anti_aliasing: defaults.text_anti_aliasing,
            min_line_width: defaults.min_line_width,
            flatness: defaults.flatness,
            image_filter: defaults.image_filter,
            dithering: defaults.dithering,
            splitting: defaults.splitting,
            usage: Usage::View,
            parts: PageParts::All,
            limits: None,
            cancel: None,
            progress: None,
            svg_glyphs: None,
        }
    }
}

impl RenderConfig {
    /// Creates default render settings (72 DPI, opaque 8-bit `sRGB` on white paper).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates settings targeting `dpi` dots per inch.
    #[must_use]
    pub fn for_dpi(dpi: f32) -> Self {
        Self {
            dpi,
            ..Self::default()
        }
    }

    /// Creates settings targeting magnification `scale` (`1.0` = 72 DPI, `2.0` = 144 DPI).
    #[must_use]
    pub fn for_scale(scale: f32) -> Self {
        Self::for_dpi(scale * 72.0)
    }

    /// Sets the target resolution in dots per inch.
    #[must_use]
    pub const fn with_dpi(mut self, dpi: f32) -> Self {
        self.dpi = dpi;
        self
    }

    /// Sets additional clockwise rotation in degrees.
    #[must_use]
    pub const fn with_rotation(mut self, degrees: f32) -> Self {
        self.rotation = degrees;
        self
    }

    /// Sets an explicit page-to-pixel transform matrix.
    #[must_use]
    pub const fn with_transform(mut self, transform: Matrix) -> Self {
        self.transform = Some(transform);
        self
    }

    /// Restricts rendering to pixel rectangle `area`.
    #[must_use]
    pub const fn with_area(mut self, area: IntRect) -> Self {
        self.area = Some(area);
        self
    }

    /// Sets the target color space.
    #[must_use]
    pub fn with_color_space(mut self, space: ColorSpace) -> Self {
        self.space = space;
        self
    }

    /// Sets the alpha channel mode.
    #[must_use]
    pub const fn with_alpha(mut self, alpha: AlphaChannel) -> Self {
        self.alpha = alpha;
        self
    }

    /// Sets the background fill mode.
    #[must_use]
    pub const fn with_background(mut self, background: Background) -> Self {
        self.background = background;
        self
    }

    /// Sets the output sample bit depth.
    #[must_use]
    pub const fn with_depth(mut self, depth: Depth) -> Self {
        self.depth = depth;
        self
    }

    /// Sets anti-aliasing for both graphics and text.
    #[must_use]
    pub const fn with_anti_aliasing(mut self, level: AntiAliasing) -> Self {
        self.anti_aliasing = level;
        self.text_anti_aliasing = level;
        self
    }

    /// Selects which parts of the page to draw.
    #[must_use]
    pub const fn with_parts(mut self, parts: PageParts) -> Self {
        self.parts = parts;
        self
    }

    /// Selects the layer/annotation usage mode.
    #[must_use]
    pub const fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }

    /// Overrides the cancellation token for this render call.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Lowers this high-level configuration into [`RenderOptions`] for `rupdf-render`.
    pub(crate) fn to_render_options(
        &self,
        page_bounds: Rect,
        default_limits: Limits,
        cancel: &CancelToken,
        diagnostics: &Diagnostics,
        default_svg_glyphs: &Arc<dyn SvgGlyphs>,
    ) -> RenderOptions {
        let dpi = if self.dpi.is_finite() && self.dpi > 0.0 {
            self.dpi
        } else {
            72.0
        };
        let transform = self.transform.unwrap_or_else(|| {
            let scale = dpi / 72.0;
            let base = Matrix::scale(scale, scale);
            let turn = if self.rotation.is_finite() {
                self.rotation.rem_euclid(360.0)
            } else {
                0.0
            };
            if turn == 0.0 || turn == 360.0 {
                base
            } else {
                let rotated = base.concat(Matrix::rotate(turn));
                let rect = rotated.transform_rect(page_bounds);
                if rect.is_valid() && !rect.is_infinite() {
                    rotated.concat(Matrix::translate(-rect.x0, -rect.y0))
                } else {
                    rotated
                }
            }
        });

        let mut options = RenderOptions::default();
        options.transform = transform;
        options.area = self.area;
        options.space = self.space.clone();
        options.proof_space = self.proof_space.clone();
        options.separations = self.separations.clone();
        options.overprint = self.overprint;
        options.depth = self.depth;
        options.alpha = self.alpha;
        options.background = self.background;
        options.anti_aliasing = self.anti_aliasing;
        options.text_anti_aliasing = self.text_anti_aliasing;
        options.min_line_width = self.min_line_width;
        options.flatness = self.flatness;
        options.image_filter = self.image_filter;
        options.dithering = self.dithering;
        options.splitting = self.splitting;
        options.resolution = (dpi, dpi);
        options.limits = self.limits.unwrap_or(default_limits);
        options.cancel = cancel.clone();
        options.diagnostics = diagnostics.clone();
        options.progress = self.progress.clone();
        options.svg_glyphs = Some(
            self.svg_glyphs
                .clone()
                .unwrap_or_else(|| Arc::clone(default_svg_glyphs)),
        );
        options
    }
}

/// Handle to one numbered page of a [`Document`].
///
/// Cloning is cheap and pages may be shared safely across threads. The default [`DisplayList`] is
/// cached lazily on first use so consecutive rendering and text extraction avoid re-interpreting
/// the page.
#[derive(Debug, Clone)]
pub struct Page {
    document: Document,
    index: usize,
    bounds: Rect,
    cached_default_list: Arc<OnceLock<Arc<DisplayList>>>,
}

impl Page {
    pub(crate) fn new(document: Document, index: usize, bounds: Rect) -> Self {
        Self {
            document,
            index,
            bounds,
            cached_default_list: Arc::new(OnceLock::new()),
        }
    }

    /// Returns the 0-based page index within the parent [`Document`].
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Returns the page bounding box in points (origin at top-left, y pointing down).
    #[must_use]
    pub const fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Returns a reference to the parent [`Document`].
    #[must_use]
    pub const fn document(&self) -> &Document {
        &self.document
    }

    /// Returns the recorded [`DisplayList`] for this page using default [`DisplayOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if interpreting the page fails or is cancelled.
    pub fn display_list(&self) -> Result<Arc<DisplayList>, Error> {
        self.document.cancel_token().check()?;
        if let Some(cached) = self.cached_default_list.get() {
            return Ok(Arc::clone(cached));
        }
        let mut options = DisplayOptions::default();
        options.cancel = self.document.cancel_token().clone();
        let list = self.document.display_list_for(self.index, &options)?;
        let _ = self.cached_default_list.set(Arc::clone(&list));
        Ok(list)
    }

    /// Returns the recorded [`DisplayList`] for this page with custom [`DisplayOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if interpreting the page fails or is cancelled.
    pub fn display_list_with(&self, options: &DisplayOptions) -> Result<Arc<DisplayList>, Error> {
        options.cancel.check()?;
        let is_default_view = options.usage == Usage::View && options.parts == PageParts::All;
        if is_default_view && let Some(cached) = self.cached_default_list.get() {
            return Ok(Arc::clone(cached));
        }
        let list = self.document.display_list_for(self.index, options)?;
        if is_default_view {
            let _ = self.cached_default_list.set(Arc::clone(&list));
        }
        Ok(list)
    }

    /// Rasterizes this page into a [`Pixmap`] according to `config`.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the page exceeds memory limits, fails color conversion, or is
    /// cancelled.
    pub fn render(&self, config: &RenderConfig) -> Result<Pixmap, Error> {
        let (list, renderer) = self.prepare_renderer(config)?;
        Ok(renderer.render(&list)?)
    }

    /// Rasterizes this page in horizontal bands of `band_height` pixels, invoking `receive` for
    /// each band from top to bottom.
    ///
    /// Only one band is held in memory at a time, enabling arbitrarily tall pages at high DPI.
    ///
    /// # Errors
    ///
    /// Returns the first error from rendering or from `receive`.
    pub fn render_bands(
        &self,
        config: &RenderConfig,
        band_height: u32,
        mut receive: impl FnMut(Pixmap) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let (list, renderer) = self.prepare_renderer(config)?;
        let mut callback_error: Option<Error> = None;
        let result = renderer.render_bands(&list, band_height, |band| match receive(band) {
            Ok(()) => Ok(()),
            Err(err) => {
                callback_error = Some(err);
                Err(RenderError::Cancelled)
            }
        });
        if let Some(err) = callback_error {
            return Err(err);
        }
        result?;
        Ok(())
    }

    /// Rasterizes only the pixel rectangle `area` of this page.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if `area` is invalid, exceeds memory limits, or rendering is cancelled.
    pub fn render_area(&self, config: &RenderConfig, area: IntRect) -> Result<Pixmap, Error> {
        let mut sub_config = config.clone();
        sub_config.area = Some(area);
        self.render(&sub_config)
    }

    /// Extracts structured reading-order text, blocks, lines, and tables from this page.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if page interpretation or extraction is cancelled or fails.
    pub fn text(&self, options: &TextOptions) -> Result<TextPage, Error> {
        self.text_with(options, self.document.cancel_token())
    }

    /// Extracts structured text from this page with an explicit [`CancelToken`].
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if page interpretation or extraction is cancelled or fails.
    pub fn text_with(
        &self,
        options: &TextOptions,
        cancel: &CancelToken,
    ) -> Result<TextPage, Error> {
        let mut page_opts = DisplayOptions::default();
        page_opts.cancel = cancel.clone();
        let list = self.display_list_with(&page_opts)?;
        Ok(TextPage::from_display_list(&list, options, cancel)?)
    }

    /// Searches this page for any of `needles` using default text extraction options.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Search`] for empty needles or invalid regular expressions, or another
    /// [`Error`] if text extraction fails.
    pub fn search<S: AsRef<str>>(
        &self,
        needles: impl IntoIterator<Item = S>,
        options: &SearchOptions,
    ) -> Result<Vec<SearchHit>, Error> {
        self.search_with(
            needles,
            options,
            &TextOptions::default(),
            self.document.cancel_token(),
        )
    }

    /// Searches this page for any of `needles` with custom text extraction options and
    /// cancellation token.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Search`] for invalid needles or another [`Error`] if extraction fails.
    pub fn search_with<S: AsRef<str>>(
        &self,
        needles: impl IntoIterator<Item = S>,
        search_options: &SearchOptions,
        text_options: &TextOptions,
        cancel: &CancelToken,
    ) -> Result<Vec<SearchHit>, Error> {
        let searcher = Searcher::new(needles, search_options)?;
        let text = self.text_with(text_options, cancel)?;
        Ok(searcher.search_page(&text, self.index))
    }

    /// Returns all interactive links on this page in reading order (page-space coordinates).
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the page cannot be read.
    pub fn links(&self) -> Result<Vec<Link>, Error> {
        self.document.links_for(self.index)
    }

    /// Returns all PDF annotations on this page, or an empty vector for non-PDF documents.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if reading annotations from the PDF fails.
    pub fn annotations(&self) -> Result<Vec<Annotation>, Error> {
        match self.document.pdf_file() {
            Some(file) => Ok(pdf_annotations(file, self.index)?),
            None => Ok(Vec::new()),
        }
    }

    /// Returns the PDF presentation page transition for this page, if any.
    ///
    /// Non-PDF documents always return `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the page cannot be read.
    pub fn transition(&self) -> Result<Option<PdfTransition>, Error> {
        Ok(self.presentation()?.transition)
    }

    /// Returns the full PDF presentation metadata (display duration and transition) for this page.
    ///
    /// Non-PDF documents return [`Presentation::default`].
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the page cannot be read.
    pub fn presentation(&self) -> Result<Presentation, Error> {
        match self.document.as_pdf() {
            Some(pdf) => pdf
                .presentation(self.index)
                .map_err(|err| self.document.map_page_error(err)),
            None => Ok(Presentation::default()),
        }
    }

    /// Computes which areas of this page changed visually relative to `earlier`.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if either snapshot is locked or the page cannot be inspected.
    pub fn page_change_since(
        &self,
        earlier: &Document,
        options: &DisplayOptions,
    ) -> Result<PageChange, Error> {
        self.document
            .page_change_since(earlier, self.index, options)
    }

    fn prepare_renderer(
        &self,
        config: &RenderConfig,
    ) -> Result<(Arc<DisplayList>, Renderer), Error> {
        let cancel = config
            .cancel
            .clone()
            .unwrap_or_else(|| self.document.cancel_token().clone());
        let mut page_opts = DisplayOptions::default();
        page_opts.usage = config.usage;
        page_opts.parts = config.parts;
        page_opts.cancel = cancel.clone();
        let list = self.display_list_with(&page_opts)?;
        let render_opts = config.to_render_options(
            list.bounds(),
            self.document.limits(),
            &cancel,
            self.document.diagnostics(),
            self.document.svg_glyphs(),
        );
        Ok((list, Renderer::new(render_opts)))
    }
}
