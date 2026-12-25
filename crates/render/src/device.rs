//! The device that draws events into a pixmap.

use std::collections::HashSet;
use std::mem;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use rupdf_color::{
    ColorParams, ColorSpace, ComponentMask, Converter, DefaultColorSpaces, Overprint, Separations,
};
use rupdf_core::{IntRect, Matrix, Path, Rect};
use rupdf_display::{
    BlendMode, Device, DeviceError, DisplayList, Event, FillRule, Group, Image, ImageFit,
    ImageSourceError, Mask, MaskKind, Paint, RenderHints, ReplayOptions, Shading, ShadingKind,
    StrokeStyle,
};

use crate::cache::{FontKey, RenderCache};
use crate::clip::{Brush, Clip, Placed, Source};
use crate::coverage::Coverage;
use crate::error::device_error;
use crate::geom::{Affine, corners, path_rect, pixel_bounds};
use crate::image::{Conversion, Loader, Placement, UNIT_SQUARE};
use crate::inks::{Inks, Link, Solid, can_draw_in};
use crate::layer::{GroupKind, GroupRows, Layer, MaskSource, Mixing};
use crate::options::{OverprintMode, RenderOptions};
use crate::pattern::Recording;
use crate::raster::{AntiAliasing, Rasterizer};
use crate::sample::Sample;
use crate::shading::{ColorPipe, ShadingRows};
use crate::stroke::{StrokeSettings, stroke_path};
use crate::text::Glyphs;
use crate::{Depth, Pixmap, PixmapError};

/// Different warnings remembered, so that each is reported once.
const MAX_WARNINGS: usize = 1000;
/// How far a border may lie from a whole pixel and still count as being on it.
const ON_PIXEL: f32 = 1.0 / 4096.0;

/// What all devices that draw one page have in common.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) options: RenderOptions,
    pub(crate) cache: RenderCache,
    warnings: Mutex<HashSet<String>>,
}

impl Shared {
    pub(crate) fn new(options: RenderOptions) -> Self {
        let cache = RenderCache::new(options.limits.max_cache);
        Self {
            options,
            cache,
            warnings: Mutex::default(),
        }
    }

    /// Reports something that was left out. The same message is sent only once.
    pub(crate) fn warn(&self, message: impl Into<String>) {
        let message = message.into();
        let mut warnings = self.warnings.lock().unwrap_or_else(PoisonError::into_inner);
        if warnings.len() < MAX_WARNINGS && !warnings.contains(&message) {
            warnings.insert(message.clone());
            drop(warnings);
            self.options.diagnostics.warn(message);
        }
    }

    /// Colorants for drawing a mask in `space`.
    pub(crate) fn mask_inks(&self, space: &ColorSpace) -> Result<Arc<Inks>, DeviceError> {
        Inks::new(space, Separations::new())
            .map(Arc::new)
            .map_err(device_error)
    }
}

/// What ends when a scope ends.
#[derive(Debug)]
enum Scope {
    /// Holds the clip to return to.
    Clip(Clip),
    /// The mask is `None` when it lies outside the drawing.
    Mask(Clip, Option<Arc<Mask>>),
    /// The group is `None` when its content goes straight to the layer below.
    Group(Clip, Option<Arc<Group>>),
}

/// Draws page events into a [`Pixmap`].
///
/// Events must use the pixels of the pixmap as page space. Use [`Renderer`](crate::Renderer) to
/// scale a [`DisplayList`] and to draw it in parts.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
///
/// use rupdf_color::ColorSpace;
/// use rupdf_core::{IntRect, Matrix, Path, Rect};
/// use rupdf_display::{Device, Event, FillRule, Paint};
/// use rupdf_render::{Background, PixelFormat, Pixmap, RasterDevice, RenderOptions};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
/// let format = PixelFormat::new(ColorSpace::device_gray());
/// let mut pixmap = Pixmap::new(IntRect::new(0, 0, 4, 1), format, 1024)?;
/// pixmap.clear(Background::Paper);
/// let mut device = RasterDevice::new(pixmap, RenderOptions::default())?;
/// let mut path = Path::new();
/// path.rect(Rect::new(0.5, 0.0, 3.0, 1.0));
/// device.event(&Event::FillPath {
///     path: Arc::new(path),
///     rule: FillRule::NonZero,
///     transform: Matrix::IDENTITY,
///     paint: Paint::gray(0.0),
/// })?;
/// device.finish()?;
/// let pixmap = device.into_pixmap();
/// assert_eq!(pixmap.row_8(0), Some(&[127, 0, 0, 255][..]));
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct RasterDevice {
    pub(crate) shared: Arc<Shared>,
    /// The layer that receives paint now.
    pub(crate) layer: Layer,
    /// Layers under it, the page first.
    below: Vec<Layer>,
    pub(crate) clip: Clip,
    scopes: Vec<Scope>,
    pub(crate) hints: RenderHints,
    pub(crate) defaults: Option<Arc<DefaultColorSpaces>>,
    brush: Brush,
    recording: Option<Recording>,
    /// Glyph programs being drawn, outermost first.
    pub(crate) programs: Vec<(FontKey, u32)>,
    /// Set when a glyph program was left out; shared by everything drawn for one glyph.
    pub(crate) is_cut: Arc<AtomicBool>,
    /// Pattern cells around this drawing.
    pub(crate) nesting: usize,
}

impl RasterDevice {
    /// Starts drawing on top of what `pixmap` already shows.
    ///
    /// The options for the area, format, background, transform, and splitting have no effect here.
    ///
    /// # Errors
    ///
    /// Fails if pages cannot be drawn in the color space of the pixmap, or if its spot colors are
    /// not those of `options.separations` that have a channel.
    pub fn new(pixmap: Pixmap, options: RenderOptions) -> Result<Self, PixmapError> {
        let inks = Inks::new(pixmap.color_space(), options.separations.clone())?;
        let format = pixmap.format();
        if inks.format(format.alpha, format.depth) != *format {
            return Err(PixmapError::FormatMismatch);
        }
        let layer = Layer::page(pixmap, Arc::new(inks));
        Ok(Self::with_layer(Arc::new(Shared::new(options)), layer))
    }

    pub(crate) fn with_layer(shared: Arc<Shared>, layer: Layer) -> Self {
        Self {
            shared,
            clip: Clip::new(layer.area()),
            layer,
            below: Vec::new(),
            scopes: Vec::new(),
            hints: RenderHints::default(),
            defaults: None,
            brush: Brush::new(),
            recording: None,
            programs: Vec::new(),
            is_cut: Arc::default(),
            nesting: 0,
        }
    }

    /// A device for a separate layer that is drawn with the same settings.
    pub(crate) fn child(&self, layer: Layer) -> Self {
        Self {
            hints: self.hints,
            defaults: self.defaults.clone(),
            programs: self.programs.clone(),
            is_cut: Arc::clone(&self.is_cut),
            nesting: self.nesting,
            ..Self::with_layer(Arc::clone(&self.shared), layer)
        }
    }

    /// Returns the drawing. Groups that are still open are left out unless
    /// [`Device::finish`] was called.
    #[must_use]
    pub fn into_pixmap(mut self) -> Pixmap {
        if self.below.is_empty() {
            self.layer.pixmap
        } else {
            self.below.swap_remove(0).pixmap
        }
    }

    /// Closes everything and returns the finished layer.
    pub(crate) fn into_layer(mut self) -> Result<Layer, DeviceError> {
        self.close()?;
        Ok(self.layer)
    }

    /// Ends all open scopes.
    fn close(&mut self) -> Result<(), DeviceError> {
        self.recording = None;
        while let Some(scope) = self.scopes.last() {
            let end = match scope {
                Scope::Clip(_) => Event::PopClip,
                Scope::Mask(..) => Event::EndMask,
                Scope::Group(..) => Event::EndGroup,
            };
            self.draw(&end)?;
        }
        Ok(())
    }

    /// Draws a whole list, leaving out what cannot touch `area`.
    pub(crate) fn replay(
        &mut self,
        list: &DisplayList,
        transform: Matrix,
        area: Option<Rect>,
    ) -> Result<(), DeviceError> {
        let options = ReplayOptions {
            transform,
            area,
            cancel: self.shared.options.cancel.clone(),
        };
        list.replay(self, &options)
    }

    /// Bytes that new layers may take. The page itself does not count.
    pub(crate) fn layer_limit(&self) -> usize {
        let layers = self.below.iter().chain([&self.layer]).skip(1);
        let used = layers.map(Layer::bytes).sum();
        self.shared.options.limits.max_bitmap.saturating_sub(used)
    }

    pub(crate) fn all_colorants(&self) -> ComponentMask {
        ComponentMask::first(self.layer.inks.colorants())
    }

    /// Replaces device color spaces by the defaults of the page.
    pub(crate) fn resolve(&self, space: &ColorSpace) -> ColorSpace {
        match &self.defaults {
            Some(defaults) => defaults.resolve(space),
            None => space.clone(),
        }
    }

    fn params(&self, params: ColorParams) -> ColorParams {
        match self.shared.options.overprint {
            OverprintMode::Follow => params,
            OverprintMode::Ignore => ColorParams {
                overprint: Overprint::Off,
                ..params
            },
        }
    }

    /// Converts a paint, or returns `None` when it would not be visible.
    pub(crate) fn solid(&self, paint: &Paint) -> Option<Solid> {
        if self.clip.area.is_empty() || paint.alpha <= 0.0 {
            return None;
        }
        let space = self.resolve(&paint.space);
        let params = self.params(paint.params);
        let mut components = paint.components.to_vec();
        components.resize(space.components(), 0.0);
        let depth = self.layer.depth();
        let solid = self
            .layer
            .inks
            .solid(&space, &components, paint.alpha, params, depth);
        match solid {
            Ok(solid) => (!solid.is_invisible()).then_some(solid),
            Err(error) => {
                self.shared.warn(format!("object left out: {error}"));
                None
            }
        }
    }

    pub(crate) fn paint(
        &mut self,
        object: Option<Placed<'_>>,
        area: IntRect,
        source: &mut Source<'_>,
        mixing: Mixing,
    ) {
        self.brush
            .paint(&mut self.layer, &self.clip, object, area, source, mixing);
    }

    pub(crate) fn paint_solid(&mut self, solid: &Solid, object: Option<Placed<'_>>, area: IntRect) {
        let mixing = Mixing {
            mode: BlendMode::Normal,
            written: solid.written,
        };
        self.paint(object, area, &mut Source::Solid(solid), mixing);
    }

    pub(crate) fn rasterizer(&self, window: IntRect, mode: AntiAliasing) -> Rasterizer {
        let options = &self.shared.options;
        Rasterizer::new(window, mode, options.tolerance(), options.limits.max_bitmap)
    }

    pub(crate) fn stroke_settings(&self) -> StrokeSettings {
        let options = &self.shared.options;
        StrokeSettings {
            min_width: f64::from(options.min_line_width.max(0.0)),
            tolerance: options.tolerance(),
        }
    }

    /// The pixels of a rectangle whose sides lie between pixels.
    fn whole_pixels(&self, path: &Path, transform: Matrix) -> Option<IntRect> {
        if !transform.is_rectilinear() {
            return None;
        }
        let rect = transform.transform_rect(path_rect(path)?);
        let sides = [rect.x0, rect.y0, rect.x1, rect.y1];
        if !sides.iter().all(|v| (v - v.round()).abs() < ON_PIXEL) {
            return None;
        }
        let [x0, y0, x1, y1] = sides.map(|v| v.round() as i32);
        // Empty rectangles still touch pixels in the mode for any part of a pixel.
        (x0 < x1 && y0 < y1).then_some(IntRect { x0, y0, x1, y1 })
    }

    fn path_shape(
        &self,
        path: &Path,
        rule: FillRule,
        transform: Matrix,
    ) -> Result<Coverage, DeviceError> {
        let mode = self.shared.options.anti_aliasing;
        let mut rasterizer = self.rasterizer(self.clip.area, mode);
        rasterizer.path(path, &Affine::from(transform));
        rasterizer.finish(rule)
    }

    fn stroke_shape(
        &self,
        path: &Path,
        style: &StrokeStyle,
        transform: Matrix,
    ) -> Result<Coverage, DeviceError> {
        let mode = self.shared.options.anti_aliasing;
        let mut rasterizer = self.rasterizer(self.clip.area, mode);
        let matrix = Affine::from(transform);
        stroke_path(
            &mut rasterizer,
            path,
            style,
            &matrix,
            self.stroke_settings(),
        );
        rasterizer.finish(FillRule::NonZero)
    }

    /// The pixels of a transformed rectangle.
    fn rect_shape(
        &self,
        rect: Rect,
        matrix: &Affine,
        mode: AntiAliasing,
    ) -> Result<Coverage, DeviceError> {
        let mut rasterizer = self.rasterizer(self.clip.area, mode);
        rasterizer.polygon(&corners(rect, matrix));
        rasterizer.finish(FillRule::NonZero)
    }

    /// Starts a clip that lasts until its `PopClip`.
    fn clip_to(
        &mut self,
        shape: impl FnOnce(&Self) -> Result<Coverage, DeviceError>,
    ) -> Result<(), DeviceError> {
        let saved = self.clip.clone();
        if !self.clip.area.is_empty() {
            let shape = shape(self)?;
            self.clip.intersect_shape(shape);
        }
        self.scopes.push(Scope::Clip(saved));
        Ok(())
    }

    fn fill_path(
        &mut self,
        path: &Path,
        rule: FillRule,
        transform: Matrix,
        paint: &Paint,
    ) -> Result<(), DeviceError> {
        let Some(solid) = self.solid(paint) else {
            return Ok(());
        };
        if let Some(area) = self.whole_pixels(path, transform) {
            self.paint_solid(&solid, None, area);
            return Ok(());
        }
        let shape = self.path_shape(path, rule, transform)?;
        self.paint_solid(&solid, Some(Placed::new(&shape)), shape.area());
        Ok(())
    }

    /// Where images go, or `None` when they are not visible.
    fn placement(&self, transform: Matrix, fit: Option<ImageFit>) -> Option<Placement> {
        // Images may grow by a pixel to fill whole ones.
        let clip = self.clip.area;
        let near = IntRect {
            x0: clip.x0.saturating_sub(1),
            y0: clip.y0.saturating_sub(1),
            x1: clip.x1.saturating_add(1),
            y1: clip.y1.saturating_add(1),
        };
        if clip.is_empty() || !transform.is_finite() {
            return None;
        }
        let bounds = transform.transform_rect(UNIT_SQUARE).round_out();
        let touches = bounds.x0 <= near.x1
            && bounds.x1 >= near.x0
            && bounds.y0 <= near.y1
            && bounds.y1 >= near.y0;
        if !touches {
            return None;
        }
        Placement::new(transform, fit)
            .filter(|placement| placement.rect.is_none_or(|r| !r.intersect(clip).is_empty()))
    }

    /// The pixels of an image that does not fill whole ones.
    fn image_shape(
        &self,
        placement: &Placement,
        transform: Matrix,
        fit: Option<ImageFit>,
    ) -> Result<Option<Coverage>, DeviceError> {
        if placement.rect.is_some() {
            return Ok(None);
        }
        let mode = match fit {
            // Neighbors must not both cover part of a pixel.
            Some(ImageFit::Tiled) => AntiAliasing::CenterOfPixel,
            _ => self.shared.options.anti_aliasing,
        };
        self.rect_shape(UNIT_SQUARE, &Affine::from(transform), mode)
            .map(Some)
    }

    /// The way images are placed now. Images in glyphs keep their exact place.
    fn image_fit(&self) -> Option<ImageFit> {
        self.programs.is_empty().then_some(self.hints.image_fit)
    }

    /// Passes on what must stop the drawing, and reports anything else as a warning.
    fn skip_image(&self, error: ImageSourceError) -> Result<(), DeviceError> {
        match error {
            ImageSourceError::Cancelled => Err(DeviceError::Cancelled),
            error => {
                self.shared.warn(format!("image left out: {error}"));
                Ok(())
            }
        }
    }

    pub(crate) fn draw_image(
        &mut self,
        image: &Image,
        transform: Matrix,
        fit: Option<ImageFit>,
        alpha: f32,
        params: ColorParams,
    ) -> Result<(), DeviceError> {
        let Some(placement) = self.placement(transform, fit) else {
            return Ok(());
        };
        let Some(space) = image.color_space() else {
            self.shared.warn("image left out: a stencil needs a color");
            return Ok(());
        };
        if alpha <= 0.0 {
            return Ok(());
        }
        let source = self.resolve(space);
        let params = self.params(params);
        let inks = Arc::clone(&self.layer.inks);
        let link = match inks.link(&source, params) {
            Ok(link) => link,
            Err(error) => {
                self.shared.warn(format!("image left out: {error}"));
                return Ok(());
            }
        };
        let written = inks.written_by_samples(&link, &source, params.overprint);
        if written.is_empty() {
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let loader = Loader {
            options: &shared.options,
            cache: &shared.cache,
            depth: self.layer.depth(),
        };
        let conversion = Conversion {
            inks: &inks,
            source,
            params,
            link,
        };
        let mut rows = match loader.colors(image, &placement, alpha, &conversion) {
            Ok(Some(rows)) => rows,
            Ok(None) => return Ok(()),
            Err(error) => return self.skip_image(error),
        };
        let shape = self.image_shape(&placement, transform, fit)?;
        let mixing = Mixing {
            mode: BlendMode::Normal,
            written,
        };
        self.paint(
            shape.as_ref().map(Placed::new),
            placement.rect.unwrap_or(self.clip.area),
            &mut Source::Rows(&mut rows),
            mixing,
        );
        Ok(())
    }

    /// The coverage of a stencil, which is empty when it cannot be read.
    fn stencil_shape(&self, image: &Image, transform: Matrix) -> Result<Coverage, DeviceError> {
        let fit = self.image_fit();
        let Some(placement) = self.placement(transform, fit) else {
            return Ok(Coverage::default());
        };
        let loader = Loader {
            options: &self.shared.options,
            cache: &self.shared.cache,
            depth: Depth::Eight,
        };
        let edge = self.image_shape(&placement, transform, fit)?;
        let window = edge.as_ref().map_or(self.clip.area, Coverage::area);
        let stencil = match loader.stencil(image, &placement, window) {
            Ok(stencil) => stencil,
            Err(error) => {
                self.skip_image(error)?;
                return Ok(Coverage::default());
            }
        };
        Ok(match edge {
            Some(edge) => stencil.intersect(&edge),
            None => stencil,
        })
    }

    fn fill_shading(
        &mut self,
        shading: &Shading,
        transform: Matrix,
        alpha: f32,
        params: ColorParams,
    ) -> Result<(), DeviceError> {
        let matrix = shading.matrix.concat(transform);
        let area = pixel_bounds(shading.bounds(), transform, self.clip.area);
        if area.is_empty() || alpha <= 0.0 || !matrix.is_finite() {
            return Ok(());
        }
        let source = self.resolve(&shading.space);
        let params = self.params(params);
        let inks = Arc::clone(&self.layer.inks);
        let link = match inks.link(&source, params) {
            Ok(link) => link,
            Err(error) => {
                self.shared.warn(format!("shading left out: {error}"));
                return Ok(());
            }
        };
        let written = inks.written_by_samples(&link, &source, params.overprint);
        if written.is_empty() {
            return Ok(());
        }
        let matrix = Affine::from(matrix);
        let mode = self.shared.options.anti_aliasing;
        let mut shape = match shading.bbox {
            Some(bbox) => Some(self.rect_shape(bbox, &matrix, mode)?),
            None => None,
        };
        // The domain of a function has straight edges, which are cut like those of any path.
        if let (
            ShadingKind::Function {
                domain,
                matrix: own,
                ..
            },
            None,
        ) = (&shading.kind, &shading.background)
        {
            let edge = self.rect_shape(*domain, &Affine::from(*own).then(&matrix), mode)?;
            shape = Some(match shape {
                Some(shape) => shape.intersect(&edge),
                None => edge,
            });
        }
        let area = shape
            .as_ref()
            .map_or(area, |shape| area.intersect(shape.area()));
        if area.is_empty() {
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let pipe = ColorPipe {
            space: &source,
            link: &link,
            colorants: inks.colorants(),
        };
        let alpha = alpha.min(1.0);
        let rows = ShadingRows::new(shading, &matrix, pipe, alpha, area, &shared.options)?;
        if let Some(mut rows) = rows {
            let mixing = Mixing {
                mode: BlendMode::Normal,
                written,
            };
            let object = shape.as_ref().map(Placed::new);
            self.paint(object, area, &mut Source::Rows(&mut rows), mixing);
        }
        Ok(())
    }

    /// Makes `layer` the one that receives paint.
    fn push_layer(&mut self, layer: Layer) {
        self.below.push(mem::replace(&mut self.layer, layer));
    }

    /// Returns to the layer below and gives back the finished one.
    fn pop_layer(&mut self) -> Option<Layer> {
        let below = self.below.pop()?;
        Some(mem::replace(&mut self.layer, below))
    }

    fn begin_mask(&mut self, mask: &Arc<Mask>) -> Result<(), DeviceError> {
        let area = pixel_bounds(mask.area, mask.transform, self.clip.area);
        let saved = mem::replace(&mut self.clip, Clip::new(area));
        if area.is_empty() {
            self.scopes.push(Scope::Mask(saved, None));
            return Ok(());
        }
        let gray = ColorSpace::device_gray();
        let backdrop = match &mask.kind {
            MaskKind::Luminosity(backdrop) => backdrop.as_ref(),
            MaskKind::Alpha => None,
        };
        let space = backdrop
            .map(|backdrop| &backdrop.space)
            .filter(|space| can_draw_in(space))
            .unwrap_or(&gray);
        let inks = self.shared.mask_inks(space)?;
        let colorants = inks.colorants();
        let mut layer =
            Layer::transparent(area, Arc::clone(&inks), Depth::Eight, self.layer_limit())
                .map_err(device_error)?;
        if matches!(mask.kind, MaskKind::Luminosity(_)) {
            let mut pixel = vec![0.0; colorants + 1];
            pixel[colorants] = 1.0;
            let (from, color) = match backdrop {
                Some(backdrop) => (&backdrop.space, &backdrop.components[..]),
                None => (&gray, &[0.0][..]),
            };
            match inks.link(from, ColorParams::default()) {
                Ok(link) => link.convert(color, &mut pixel[..colorants]),
                Err(error) => self.shared.warn(format!("mask backdrop ignored: {error}")),
            }
            layer.pixmap.fill(&pixel);
        }
        self.push_layer(layer);
        self.scopes.push(Scope::Mask(saved, Some(Arc::clone(mask))));
        Ok(())
    }

    fn end_mask(&mut self, saved: Clip, mask: Option<&Mask>) {
        // Until its `PopClip`, a mask is a clip like any other.
        self.scopes.push(Scope::Clip(saved.clone()));
        let Some(mask) = mask else {
            self.clip = Clip::new(IntRect::default());
            return;
        };
        self.clip = saved;
        let Some(layer) = self.pop_layer() else {
            return;
        };
        let source = match mask.kind {
            MaskKind::Alpha => MaskSource::Alpha,
            MaskKind::Luminosity(_) => MaskSource::Luminosity,
        };
        let table: Option<[u8; 256]> = mask.transfer.as_ref().map(|transfer| {
            std::array::from_fn(|index| {
                let mut value = [0.0];
                transfer.eval(&[index as f32 / 255.0], &mut value);
                u8::from_unit(value[0])
            })
        });
        self.clip
            .intersect_opacity(layer.to_mask(source, table.as_ref()));
    }

    fn begin_group(&mut self, group: &Arc<Group>) -> Result<(), DeviceError> {
        let saved = self.clip.clone();
        let area = pixel_bounds(group.area, group.transform, saved.area);
        // The result is the same without a layer of its own.
        let is_plain = !group.isolated
            && !group.knockout
            && group.blend_mode == BlendMode::Normal
            && group.alpha >= 1.0
            && !self.layer.is_knockout();
        let is_deep = self.below.len() >= self.shared.options.limits.max_depth;
        if is_deep && !is_plain {
            self.shared
                .warn("transparency group ignored: groups are nested too deeply");
        }
        if area.is_empty() || is_plain || is_deep {
            self.clip.intersect_area(area);
            self.scopes.push(Scope::Group(saved, None));
            return Ok(());
        }
        let own = &self.layer.inks;
        let inks = match &group.space {
            // Only isolated groups can have a space of their own.
            Some(space) if group.isolated && *space != own.space && can_draw_in(space) => {
                match own.with_space(space) {
                    Ok(inks) => Arc::new(inks),
                    Err(error) => {
                        self.shared
                            .warn(format!("group color space ignored: {error}"));
                        Arc::clone(own)
                    }
                }
            }
            _ => Arc::clone(own),
        };
        let kind = GroupKind {
            isolated: group.isolated,
            knockout: group.knockout,
        };
        // A group can need up to three bitmaps of the same size.
        let layer = self
            .layer
            .group(area, inks, kind, self.layer_limit() / 3)
            .map_err(device_error)?;
        self.push_layer(layer);
        self.clip = Clip::new(area);
        self.scopes
            .push(Scope::Group(saved, Some(Arc::clone(group))));
        Ok(())
    }

    fn end_group(&mut self, saved: Clip, group: Option<&Group>) {
        self.clip = saved;
        let Some(group) = group else {
            return;
        };
        if let Some(layer) = self.pop_layer() {
            self.composite(&layer, group.alpha, group.blend_mode);
        }
    }

    /// Paints a finished layer on the current one.
    pub(crate) fn composite(&mut self, group: &Layer, alpha: f32, mode: BlendMode) {
        let link = if group.inks.space == self.layer.inks.space {
            None
        } else {
            let (from, to) = (&group.inks.space, &self.layer.inks.space);
            match Converter::new(from, to, ColorParams::default()) {
                Ok(converter) => Some(Link::Process(converter)),
                Err(error) => {
                    self.shared.warn(format!("group left out: {error}"));
                    return;
                }
            }
        };
        let mut rows = GroupRows {
            group,
            alpha: if alpha.is_nan() {
                1.0
            } else {
                alpha.clamp(0.0, 1.0)
            },
            link,
            colorants: self.layer.inks.colorants(),
        };
        let mixing = Mixing {
            mode,
            written: self.all_colorants(),
        };
        self.paint(None, group.area(), &mut Source::Rows(&mut rows), mixing);
    }

    /// Ends the most recent scope if `event` fits it. Other ends have no matching start.
    fn end_scope(&mut self, event: &Event) {
        let fits = matches!(
            (self.scopes.last(), event),
            (Some(Scope::Clip(_)), Event::PopClip)
                | (Some(Scope::Mask(..)), Event::EndMask)
                | (Some(Scope::Group(..)), Event::EndGroup)
        );
        if !fits {
            self.shared
                .warn("end of a clip, mask, or group without a start");
            return;
        }
        match self.scopes.pop() {
            Some(Scope::Clip(saved)) => self.clip = saved,
            Some(Scope::Mask(saved, mask)) => self.end_mask(saved, mask.as_deref()),
            Some(Scope::Group(saved, group)) => self.end_group(saved, group.as_deref()),
            None => {}
        }
    }

    /// Draws one event.
    pub(crate) fn draw(&mut self, event: &Event) -> Result<(), DeviceError> {
        if let Some(recording) = &mut self.recording {
            if recording.push(event)
                && let Some(recording) = self.recording.take()
            {
                self.paint_pattern(&recording)?;
            }
            return Ok(());
        }
        match event {
            Event::FillPath {
                path,
                rule,
                transform,
                paint,
            } => self.fill_path(path, *rule, *transform, paint)?,
            Event::StrokePath {
                path,
                style,
                transform,
                paint,
            } => {
                if let Some(solid) = self.solid(paint) {
                    let shape = self.stroke_shape(path, style, *transform)?;
                    self.paint_solid(&solid, Some(Placed::new(&shape)), shape.area());
                }
            }
            Event::ClipPath {
                path,
                rule,
                transform,
            } => {
                if let Some(area) = self.whole_pixels(path, *transform) {
                    self.scopes.push(Scope::Clip(self.clip.clone()));
                    self.clip.intersect_area(area);
                } else {
                    self.clip_to(|device| device.path_shape(path, *rule, *transform))?;
                }
            }
            Event::ClipStrokePath {
                path,
                style,
                transform,
            } => self.clip_to(|device| device.stroke_shape(path, style, *transform))?,
            Event::FillText {
                text,
                transform,
                paint,
            } => self.fill_text(text, *transform, paint)?,
            Event::StrokeText {
                text,
                style,
                transform,
                paint,
            } => self.stroke_text(text, style, *transform, paint)?,
            Event::ClipText { text, transform } => {
                self.clip_to(|device| device.text_shape(text, *transform, None, Glyphs::All))?;
            }
            Event::ClipStrokeText {
                text,
                style,
                transform,
            } => self
                .clip_to(|device| device.text_shape(text, *transform, Some(style), Glyphs::All))?,
            Event::FillShading {
                shading,
                transform,
                alpha,
                params,
            } => self.fill_shading(shading, *transform, *alpha, *params)?,
            Event::FillImage {
                image,
                transform,
                alpha,
                params,
            } => {
                let fit = self.image_fit();
                self.draw_image(image, *transform, fit, *alpha, *params)?;
            }
            Event::FillStencil {
                image,
                transform,
                paint,
            } => {
                if let Some(solid) = self.solid(paint) {
                    let shape = self.stencil_shape(image, *transform)?;
                    self.paint_solid(&solid, Some(Placed::new(&shape)), shape.area());
                }
            }
            Event::ClipStencil { image, transform } => {
                self.clip_to(|device| device.stencil_shape(image, *transform))?;
            }
            Event::PopClip | Event::EndMask | Event::EndGroup => self.end_scope(event),
            Event::BeginMask(mask) => self.begin_mask(mask)?,
            Event::BeginGroup(group) => self.begin_group(group)?,
            Event::BeginTile(tile) => self.recording = Some(Recording::new(Arc::clone(tile))),
            Event::SetHints(hints) => self.hints = *hints,
            Event::SetDefaultColorSpaces(defaults) => self.defaults = Some(Arc::clone(defaults)),
            // Invisible text, and marks that say what the content means.
            _ => {}
        }
        Ok(())
    }
}

impl Device for RasterDevice {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        self.shared.options.cancel.check()?;
        self.draw(event)
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        self.close()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Weak;

    use rupdf_core::{CancelToken, Point};
    use rupdf_display::{
        Backdrop, GlyphDrawing, GlyphProgram, ImageKind, ImageRequest, ImageSource, Raster,
        RasterSamples, Text, TextFont, TextSpan, Tile,
    };
    use rupdf_font::{GlyphId, WritingMode};

    use super::*;
    use crate::{Background, PixelFormat};

    fn rect(x0: f32, x1: f32) -> Arc<Path> {
        let mut path = Path::new();
        path.rect(Rect::new(x0, 0.0, x1, 1.0));
        Arc::new(path)
    }

    fn fill(x0: f32, x1: f32, paint: Paint) -> Event {
        Event::FillPath {
            path: rect(x0, x1),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint,
        }
    }

    /// Draws on one row of four white pixels.
    fn draw_with(options: RenderOptions, space: ColorSpace, events: &[Event]) -> Pixmap {
        let area = IntRect::new(0, 0, 4, 1);
        let mut pixmap = Pixmap::new(area, PixelFormat::new(space), 1024).expect("small");
        pixmap.clear(Background::Paper);
        let mut device = RasterDevice::new(pixmap, options).expect("same format");
        for event in events {
            device.event(event).expect("within limits");
        }
        device.finish().expect("within limits");
        device.into_pixmap()
    }

    fn draw(events: &[Event]) -> Vec<u8> {
        let gray = ColorSpace::device_gray();
        let pixmap = draw_with(RenderOptions::default(), gray, events);
        pixmap.row_8(0).expect("one row").to_vec()
    }

    fn group(alpha: f32, isolated: bool, blend_mode: BlendMode) -> Event {
        Event::BeginGroup(Arc::new(Group {
            area: Rect::new(0.0, 0.0, 3.0, 1.0),
            transform: Matrix::IDENTITY,
            space: None,
            isolated,
            knockout: false,
            blend_mode,
            alpha,
        }))
    }

    #[test]
    fn clips_end_where_they_should() {
        let clip = |x0, x1| Event::ClipPath {
            path: rect(x0, x1),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
        };
        let black = fill(0.0, 4.0, Paint::gray(0.0));
        let got = draw(&[
            clip(1.0, 4.0),
            clip(0.0, 2.5),
            black,
            Event::PopClip,
            Event::PopClip,
            // One end too many changes nothing.
            Event::PopClip,
            fill(3.0, 4.0, Paint::gray(0.5)),
        ]);
        assert_eq!(got, [255, 0, 127, 128]);
    }

    #[test]
    fn groups_are_blended_as_one_object() {
        let black = || Paint::gray(0.0);
        let got = draw(&[
            group(0.5, true, BlendMode::Normal),
            fill(0.0, 2.0, black()),
            fill(1.0, 4.0, black()),
            Event::EndGroup,
        ]);
        assert_eq!(got, [127, 127, 127, 255]);
        // The end of the page also ends groups.
        let gray = fill(0.0, 4.0, Paint::gray(0.5));
        let got = draw(&[
            gray.clone(),
            group(1.0, true, BlendMode::Multiply),
            gray.clone(),
        ]);
        assert_eq!(got, [64, 64, 64, 128]);
        let got = draw(&[
            gray,
            group(1.0, false, BlendMode::Normal),
            fill(0.0, 1.0, Paint::gray(0.0)),
            Event::EndGroup,
        ]);
        assert_eq!(got, [0, 128, 128, 128]);
    }

    #[test]
    fn groups_nested_too_deeply_are_flattened() {
        let mut options = RenderOptions::default();
        options.limits.max_depth = 2;
        let diagnostics = options.diagnostics.clone();
        let mut events = vec![group(1.0, true, BlendMode::Normal); 9];
        events.push(fill(0.0, 4.0, Paint::gray(0.0)));
        let pixmap = draw_with(options, ColorSpace::device_gray(), &events);
        assert_eq!(pixmap.row_8(0), Some(&[0, 0, 0, 255][..]));
        assert_eq!(diagnostics.take().len(), 1);
    }

    #[test]
    fn masks_hide_what_follows() {
        let mask = |kind| {
            Event::BeginMask(Arc::new(Mask {
                area: Rect::new(0.0, 0.0, 4.0, 1.0),
                transform: Matrix::IDENTITY,
                kind,
                transfer: None,
            }))
        };
        let content = [
            fill(0.0, 1.0, Paint::gray(1.0)),
            fill(1.0, 2.0, Paint::gray(0.5)),
            fill(2.0, 3.0, Paint::gray(1.0).with_alpha(0.5)),
        ];
        let draw_masked = |kind| {
            let mut events = vec![mask(kind)];
            events.extend(content.clone());
            events.extend([
                Event::EndMask,
                fill(0.0, 4.0, Paint::gray(0.0)),
                Event::PopClip,
            ]);
            draw(&events)
        };
        assert_eq!(draw_masked(MaskKind::Luminosity(None)), [0, 127, 127, 255]);
        assert_eq!(draw_masked(MaskKind::Alpha), [0, 0, 127, 255]);
        let white = Backdrop {
            space: ColorSpace::device_gray(),
            components: Arc::new([1.0]),
        };
        assert_eq!(
            draw_masked(MaskKind::Luminosity(Some(white))),
            [0, 127, 0, 0]
        );
    }

    #[test]
    fn overprinted_inks_stay() {
        let cmyk = |components: [f32; 4], overprint| {
            let mut paint = Paint::new(ColorSpace::device_cmyk(), components);
            paint.params.overprint = overprint;
            fill(0.0, 4.0, paint)
        };
        let events = [
            cmyk([1.0, 0.0, 0.0, 0.0], Overprint::Off),
            cmyk([0.0, 1.0, 0.0, 0.0], Overprint::OnPreserveZero),
        ];
        let first = |overprint| {
            let options = RenderOptions {
                overprint,
                ..RenderOptions::default()
            };
            let pixmap = draw_with(options, ColorSpace::device_cmyk(), &events);
            pixmap.row_8(0).map(|row| row[..4].to_vec())
        };
        assert_eq!(first(OverprintMode::Follow), Some(vec![255, 255, 0, 0]));
        assert_eq!(first(OverprintMode::Ignore), Some(vec![0, 255, 0, 0]));
    }

    #[test]
    fn small_patterns_repeat() {
        let tile = |x_step| {
            Event::BeginTile(Arc::new(Tile {
                area: Rect::new(0.0, 0.0, 4.0, 1.0),
                cell: Rect::new(0.0, 0.0, 2.0, 1.0),
                x_step,
                y_step: 1.0,
                transform: Matrix::IDENTITY,
                id: 7,
            }))
        };
        let black = || fill(0.0, 1.0, Paint::gray(0.0));
        assert_eq!(
            draw(&[tile(2.0), black(), Event::EndTile]),
            [0, 255, 0, 255]
        );
        // The content is cut at the cell, and cells may overlap.
        let wide = fill(0.0, 9.0, Paint::gray(0.0));
        assert_eq!(draw(&[tile(3.0), wide, Event::EndTile]), [0, 0, 255, 0]);
        assert_eq!(draw(&[tile(1.0), black(), Event::EndTile]), [0; 4]);
    }

    struct Stored(Result<Vec<u8>, &'static str>);

    impl ImageSource for Stored {
        fn decode(
            &self,
            _: ImageRequest,
            _: &CancelToken,
        ) -> Result<Arc<Raster>, ImageSourceError> {
            let samples = self.0.clone().map_err(ImageSourceError::Invalid)?;
            Ok(Arc::new(Raster {
                width: 4,
                height: 1,
                components: 1,
                has_alpha: false,
                samples: RasterSamples::Eight(samples),
            }))
        }
    }

    /// The unit square on the whole row.
    const ROW: Matrix = Matrix::new(4.0, 0.0, 0.0, -1.0, 0.0, 1.0);

    #[test]
    fn stencils_paint_and_clip() {
        let source = Arc::new(Stored(Ok(vec![255, 0, 128, 255])));
        let image = Image::new((4, 1), 8, ImageKind::Stencil, source);
        let painted = draw(&[Event::FillStencil {
            image: image.clone(),
            transform: ROW,
            paint: Paint::gray(0.0),
        }]);
        assert_eq!(painted, [0, 255, 127, 0]);
        let clipped = draw(&[
            Event::ClipStencil {
                image,
                transform: ROW,
            },
            fill(0.0, 3.0, Paint::gray(0.0)),
        ]);
        assert_eq!(clipped, [0, 255, 127, 255]);
    }

    #[test]
    fn broken_images_are_left_out_with_a_warning() {
        let kind = ImageKind::Color(ColorSpace::device_gray());
        let image = Image::new((4, 1), 8, kind, Arc::new(Stored(Err("no data"))));
        let options = RenderOptions::default();
        let diagnostics = options.diagnostics.clone();
        let event = Event::FillImage {
            image,
            transform: ROW,
            alpha: 1.0,
            params: ColorParams::default(),
        };
        let events = [event.clone(), event];
        let pixmap = draw_with(options, ColorSpace::device_gray(), &events);
        assert_eq!(pixmap.row_8(0), Some(&[255; 4][..]));
        // The same message is sent once.
        assert_eq!(diagnostics.take().len(), 1);
    }

    /// A font whose glyph draws a box, and then itself one em further.
    struct Endless {
        me: Weak<Self>,
        is_colored: bool,
    }

    impl GlyphProgram for Endless {
        fn name(&self) -> &str {
            "Endless"
        }

        fn glyph_bounds(&self, _: GlyphId) -> Rect {
            Rect::new(0.0, 0.0, 2.0, 1.0)
        }

        fn glyph(&self, _: GlyphId) -> Option<GlyphDrawing> {
            let mut list = DisplayList::builder(Rect::new(0.0, 0.0, 2.0, 1.0));
            list.push(fill(0.0, 1.0, Paint::gray(0.5)));
            list.push(text(self.me.upgrade()?, 1.0));
            let list = Arc::new(list.finish());
            Some(if self.is_colored {
                GlyphDrawing::Colored(list)
            } else {
                GlyphDrawing::Shape(list)
            })
        }
    }

    fn text(font: Arc<Endless>, x: f32) -> Event {
        let font = TextFont::Program(font);
        let mut span = TextSpan::new(font, Matrix::IDENTITY, WritingMode::Horizontal);
        span.push(Some(GlyphId(1)), Point::new(x, 0.0), 1.0, 0, "a");
        Event::FillText {
            text: Arc::new(Text { spans: vec![span] }),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        }
    }

    #[test]
    fn glyph_programs_that_draw_themselves_stop() {
        for (is_colored, level) in [(false, 0), (true, 128)] {
            let font = Arc::new_cyclic(|me| Endless {
                me: Weak::clone(me),
                is_colored,
            });
            let options = RenderOptions::default();
            let diagnostics = options.diagnostics.clone();
            let pixmap = draw_with(options, ColorSpace::device_gray(), &[text(font, 1.0)]);
            assert_eq!(pixmap.row_8(0), Some(&[255, level, 255, 255][..]));
            assert_eq!(diagnostics.take().len(), 1);
        }
    }
}
