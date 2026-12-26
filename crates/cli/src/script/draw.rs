//! Graphics, typography, raster, shading, display-list, and device JS host classes:
//! `Path`, `StrokeState`, `Font`, `Text`, `Pixmap`, `Image`, `Shade`, `DisplayList`, `Device`,
//! `DrawDevice`, and `DisplayListDevice`.

use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use rupdf_codec::image::encode::{
    Jpeg2000Quality, jpeg, jpeg2000, pam, pbm, pkm, png, pnm, psd, tiff,
};
use rupdf_codec::image::{
    AlphaMode, DecodeOptions as ImgDecodeOptions, ImageData, SampleModel,
    decode_image as decode_raster_image,
};
use rupdf_color::{ColorParams, ColorSpace, DefaultColorSpaces};
use rupdf_core::{
    CancelToken, ColorRgba8, IntRect, Limits, Matrix, Path, PathSegment, Point, Rect,
};
use rupdf_display::{
    BoundsDevice, ColorFunction, Device, DisplayList, DisplayListBuilder, Event, FillRule, Group,
    Image, ImageKind, ImageRequest, ImageSource, ImageSourceError, Mask, MaskKind, Raster,
    RasterSamples, ReplayOptions, Shading, ShadingKind, StrokeStyle, Text, TextFont, TextSpan,
    Tile, TraceDevice,
};
use rupdf_font::{FallbackQuery, Font, GlyphId, WritingMode};
use rupdf_js::{Class, Object, Runtime, Scope, ScriptError, Value};
use rupdf_render::{
    AlphaChannel, Background, Depth, PixelFormat, Pixmap, RasterDevice, RenderOptions, Renderer,
    Samples, autowarp, deskew, detect_document, detect_skew, warp,
};
use rupdf_stext::{SearchOptions, Searcher, StextOptions, TextDevice, TextPage};

use crate::output_fmt::{hex_lower, pixmap_to_image_data};
use crate::script::geometry::{JsBuffer, JsColorSpace, JsDefaultColorSpaces, colorspace_name};
use crate::script::state::{
    SharedScriptState, arg, matrix_to_js_array, parse_line_cap, parse_line_join, quad_to_js_array,
    rect_to_js_array, set_fn, val_to_blend_mode, val_to_bool, val_to_bytes, val_to_color_vec,
    val_to_colorspace, val_to_f32, val_to_i32, val_to_matrix, val_to_paint, val_to_quad,
    val_to_rect, val_to_string, val_to_stroke_style, val_to_usize,
};
use crate::script::stext::{JsStructuredText, WriterCell};

/// Vector path exposed as `Path`.
#[derive(Debug, Clone)]
pub(crate) struct JsPath(pub(crate) RefCell<Path>);

impl JsPath {
    pub(crate) fn new(path: Path) -> Self {
        Self(RefCell::new(path))
    }
}

/// Stroke style exposed as `StrokeState`.
#[derive(Debug, Clone)]
pub(crate) struct JsStrokeState(pub(crate) RefCell<StrokeStyle>);

impl JsStrokeState {
    pub(crate) fn new(style: StrokeStyle) -> Self {
        Self(RefCell::new(style))
    }

    pub(crate) fn style(&self) -> Ref<'_, StrokeStyle> {
        self.0.borrow()
    }
}

/// Font face exposed as `Font`.
#[derive(Debug, Clone)]
pub(crate) struct JsFont(pub(crate) Font);

impl JsFont {
    pub(crate) const fn font(&self) -> &Font {
        &self.0
    }
}

/// Positioned glyph spans exposed as `Text`.
#[derive(Debug, Clone)]
pub(crate) struct JsText(pub(crate) RefCell<Text>);

impl JsText {
    pub(crate) fn new(text: Text) -> Self {
        Self(RefCell::new(text))
    }
}

/// Internal state of a [`JsPixmap`], transitioning cleanly between ready pixels and an active
/// [`RasterDevice`] attached by [`JsDrawDevice`].
#[derive(Debug)]
pub(crate) enum PixmapCell {
    Ready(Pixmap),
    Drawing(Box<RasterDevice>),
    Empty,
}

impl PixmapCell {
    pub(crate) fn finish_drawing(&mut self) -> Result<(), ScriptError> {
        if matches!(self, Self::Drawing(_)) {
            let state = std::mem::replace(self, Self::Empty);
            if let Self::Drawing(mut dev) = state {
                let finish_res = dev.finish();
                *self = Self::Ready(dev.into_pixmap());
                finish_res.map_err(|err| ScriptError::error(err.to_string()))?;
            }
        }
        Ok(())
    }

    pub(crate) fn as_pixmap(&mut self) -> Result<&Pixmap, ScriptError> {
        self.finish_drawing()?;
        match self {
            Self::Ready(pm) => Ok(pm),
            _ => Err(ScriptError::error("pixmap is unavailable")),
        }
    }

    pub(crate) fn as_pixmap_mut(&mut self) -> Result<&mut Pixmap, ScriptError> {
        self.finish_drawing()?;
        match self {
            Self::Ready(pm) => Ok(pm),
            _ => Err(ScriptError::error("pixmap is unavailable")),
        }
    }

    pub(crate) fn as_draw_device(&mut self) -> Result<&mut RasterDevice, ScriptError> {
        match self {
            Self::Drawing(dev) => Ok(dev),
            Self::Ready(_) => {
                let state = std::mem::replace(self, Self::Empty);
                let Self::Ready(pm) = state else {
                    unreachable!();
                };
                let dev = RasterDevice::new(pm, RenderOptions::default())
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                *self = Self::Drawing(Box::new(dev));
                match self {
                    Self::Drawing(dev) => Ok(dev),
                    _ => unreachable!(),
                }
            }
            Self::Empty => Err(ScriptError::error("pixmap is unavailable")),
        }
    }
}

/// Pixel image exposed as `Pixmap`.
#[derive(Debug, Clone)]
pub(crate) struct JsPixmap(pub(crate) Rc<RefCell<PixmapCell>>);

impl JsPixmap {
    pub(crate) fn new(pixmap: Pixmap) -> Self {
        Self(Rc::new(RefCell::new(PixmapCell::Ready(pixmap))))
    }

    pub(crate) fn snapshot(&self) -> Result<Pixmap, ScriptError> {
        Ok(self.0.borrow_mut().as_pixmap()?.clone())
    }
}

/// Decoded image source backing JS `Image` objects.
#[derive(Debug)]
struct OwnedRasterSource {
    raster: Arc<Raster>,
}

impl ImageSource for OwnedRasterSource {
    fn decode(
        &self,
        _request: ImageRequest,
        _cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        Ok(Arc::clone(&self.raster))
    }
}

/// Image exposed as `Image`.
#[derive(Debug, Clone)]
pub(crate) struct JsImage {
    pub(crate) image: Image,
    pub(crate) dpi: (f32, f32),
    pub(crate) interpolate: Cell<bool>,
}

impl JsImage {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, ScriptError> {
        let data = decode_raster_image(bytes, &ImgDecodeOptions::default())
            .map_err(|err| ScriptError::error(format!("cannot decode image: {err}")))?;
        Self::from_image_data(data)
    }

    pub(crate) fn from_image_data(data: ImageData) -> Result<Self, ScriptError> {
        let (space, components) = match &data.model {
            SampleModel::Gray => (ColorSpace::device_gray(), 1_u8),
            SampleModel::Cmyk => (ColorSpace::device_cmyk(), 4_u8),
            SampleModel::Rgb => (ColorSpace::device_rgb(), 3_u8),
            SampleModel::Indexed { palette } => {
                let entries = (palette.len() / 3).saturating_sub(1).min(255) as u8;
                (
                    ColorSpace::indexed(ColorSpace::device_rgb(), entries, Arc::clone(palette)),
                    1_u8,
                )
            }
            SampleModel::Other(n) => (ColorSpace::device_rgb(), (*n).max(1)),
            _ => (ColorSpace::device_rgb(), 3_u8),
        };
        let has_alpha = data.alpha != AlphaMode::None;
        let row_bytes = (data.width as usize) * usize::from(components + u8::from(has_alpha));
        let mut packed = Vec::with_capacity(row_bytes * (data.height as usize));
        for y in 0..(data.height as usize) {
            let start = y * data.stride;
            let end = (start + row_bytes).min(data.data.len());
            if start < data.data.len() {
                packed.extend_from_slice(&data.data[start..end]);
            }
        }
        let raster = Arc::new(Raster {
            width: data.width,
            height: data.height,
            components,
            has_alpha,
            samples: RasterSamples::Eight(packed),
        });
        let source = Arc::new(OwnedRasterSource { raster });
        let image = Image::new(
            (data.width, data.height),
            data.bits_per_component.max(8),
            ImageKind::Color(space),
            source,
        );
        Ok(Self {
            image,
            dpi: data.dpi.unwrap_or((72.0, 72.0)),
            interpolate: Cell::new(true),
        })
    }

    pub(crate) fn to_pixmap(&self) -> Result<Pixmap, ScriptError> {
        let raster = self
            .image
            .decode(
                ImageRequest {
                    reduce: 0,
                    limit: Limits::default().max_bitmap,
                },
                &CancelToken::new(),
            )
            .map_err(|err| ScriptError::error(err.to_string()))?;
        let space = self
            .image
            .color_space()
            .cloned()
            .unwrap_or_else(ColorSpace::device_gray);
        let alpha = if raster.has_alpha {
            AlphaChannel::Premultiplied
        } else {
            AlphaChannel::None
        };
        let fmt = PixelFormat::new(space).with_alpha(alpha);
        let area = IntRect::new(0, 0, raster.width as i32, raster.height as i32);
        let stride = (raster.width as usize) * fmt.channels();
        let samples = match &raster.samples {
            RasterSamples::Eight(v) => Samples::Eight(v.clone()),
            RasterSamples::Sixteen(v) => Samples::Sixteen(v.clone()),
        };
        let mut pm = Pixmap::from_samples(area, fmt, stride, samples)
            .map_err(|err| ScriptError::error(err.to_string()))?;
        pm.set_resolution(self.dpi);
        Ok(pm)
    }
}

/// Linear 2-stop color interpolation function used by `Shade.axial`.
struct LinearColorFn {
    start: Vec<f32>,
    end: Vec<f32>,
}

impl ColorFunction for LinearColorFn {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let t = input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
        for (i, slot) in output.iter_mut().enumerate() {
            let a = self.start.get(i).copied().unwrap_or(0.0);
            let b = self.end.get(i).copied().unwrap_or(a);
            *slot = a + (b - a) * t;
        }
    }
}

/// Smooth shading exposed as `Shade`.
#[derive(Debug, Clone)]
pub(crate) struct JsShade(pub(crate) Arc<Shading>);

/// Mutable or finalized [`DisplayList`] cell so `dl.toDevice()` records directly into `dl`.
#[derive(Debug)]
pub(crate) enum DisplayListCell {
    Built(Arc<DisplayList>),
    Recording(DisplayListBuilder),
}

impl DisplayListCell {
    pub(crate) fn finalize(&mut self) -> Arc<DisplayList> {
        if let Self::Built(list) = self {
            return Arc::clone(list);
        }
        let dummy = Self::Built(Arc::new(DisplayList::builder(Rect::default()).finish()));
        let prev = std::mem::replace(self, dummy);
        let Self::Recording(builder) = prev else {
            unreachable!();
        };
        let built = Arc::new(builder.finish());
        *self = Self::Built(Arc::clone(&built));
        built
    }

    pub(crate) fn push_event(&mut self, event: Event) {
        if let Self::Built(existing) = self {
            let mut builder = DisplayList::builder(existing.bounds());
            for ev in existing.events() {
                builder.push(ev.clone());
            }
            builder.push(event);
            *self = Self::Recording(builder);
        } else if let Self::Recording(builder) = self {
            builder.push(event);
        }
    }
}

/// Recorded page display list exposed as `DisplayList`.
#[derive(Debug, Clone)]
pub(crate) struct JsDisplayList(pub(crate) Rc<RefCell<DisplayListCell>>);

impl JsDisplayList {
    pub(crate) fn from_arc(list: Arc<DisplayList>) -> Self {
        Self(Rc::new(RefCell::new(DisplayListCell::Built(list))))
    }

    pub(crate) fn snapshot(&self) -> Arc<DisplayList> {
        self.0.borrow_mut().finalize()
    }
}

/// Backend of a JS `Device` handle.
pub(crate) enum DeviceBackend {
    Callbacks(Object),
    DisplayList(Rc<RefCell<DisplayListCell>>),
    StructuredText {
        target: Rc<RefCell<TextPage>>,
        builder: Option<Box<TextDevice>>,
    },
    WriterPage {
        writer: Rc<RefCell<WriterCell>>,
        builder: Option<Box<DisplayListBuilder>>,
    },
    Trace(Vec<u8>),
    BBox(BoundsDevice),
}

/// Generic drawing device exposed as `Device`.
#[derive(Clone)]
pub(crate) struct JsDevice {
    pub(crate) backend: Rc<RefCell<DeviceBackend>>,
}

impl JsDevice {
    pub(crate) fn new(backend: DeviceBackend) -> Self {
        Self {
            backend: Rc::new(RefCell::new(backend)),
        }
    }

    pub(crate) fn close_device(&self) -> Result<(), ScriptError> {
        let mut guard = self.backend.borrow_mut();
        match &mut *guard {
            DeviceBackend::StructuredText { target, builder } => {
                if let Some(dev) = builder.take() {
                    let page = (*dev)
                        .into_page()
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    *target.borrow_mut() = page;
                }
            }
            DeviceBackend::WriterPage { writer, builder } => {
                if let Some(b) = builder.take() {
                    let list = (*b).finish();
                    writer.borrow_mut().commit_page(&list)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn send_event(
        &self,
        scope: &mut Scope<'_>,
        event: &Event,
    ) -> Result<(), ScriptError> {
        let callbacks = match &*self.backend.borrow() {
            DeviceBackend::Callbacks(obj) => Some(obj.clone()),
            _ => None,
        };
        if let Some(obj) = callbacks {
            return dispatch_js_callback(scope, &obj, event);
        }

        let mut guard = self.backend.borrow_mut();
        match &mut *guard {
            DeviceBackend::Callbacks(_) => Ok(()),
            DeviceBackend::DisplayList(cell) => {
                cell.borrow_mut().push_event(event.clone());
                Ok(())
            }
            DeviceBackend::StructuredText { builder, .. } => {
                if let Some(dev) = builder.as_deref_mut() {
                    dev.event(event)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                }
                Ok(())
            }
            DeviceBackend::WriterPage { builder, .. } => {
                if let Some(b) = builder.as_deref_mut() {
                    b.push(event.clone());
                }
                Ok(())
            }
            DeviceBackend::Trace(buf) => {
                let mut trace = TraceDevice::new(buf);
                trace
                    .event(event)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                Ok(())
            }
            DeviceBackend::BBox(bbox) => {
                bbox.event(event)
                    .map_err(|err| ScriptError::error(err.to_string()))?;
                Ok(())
            }
        }
    }
}

/// Rasterizing device exposed as `DrawDevice`.
#[derive(Debug, Clone)]
pub(crate) struct JsDrawDevice {
    pub(crate) pixmap: Rc<RefCell<PixmapCell>>,
    pub(crate) ctm: Matrix,
}

impl JsDrawDevice {
    pub(crate) fn send_event(&self, event: &Event) -> Result<(), ScriptError> {
        let transformed = if self.ctm == Matrix::IDENTITY {
            event.clone()
        } else {
            event.transformed(self.ctm)
        };
        let mut cell = self.pixmap.borrow_mut();
        let dev = cell.as_draw_device()?;
        dev.event(&transformed)
            .map_err(|err| ScriptError::error(err.to_string()))
    }

    pub(crate) fn close_device(&self) -> Result<(), ScriptError> {
        self.pixmap.borrow_mut().finish_drawing()
    }
}

/// Display-list recording device exposed as `DisplayListDevice`.
#[derive(Debug, Clone)]
pub(crate) struct JsDisplayListDevice {
    pub(crate) list: Rc<RefCell<DisplayListCell>>,
}

impl JsDisplayListDevice {
    pub(crate) fn send_event(&self, event: Event) {
        self.list.borrow_mut().push_event(event);
    }

    pub(crate) fn close_device(&self) {
        let _ = self.list.borrow_mut().finalize();
    }
}

/// Replays a [`DisplayList`] into a JS `DrawDevice`, `DisplayListDevice`, `Device`, or plain callback object.
pub(crate) fn replay_list_to_js_device(
    scope: &mut Scope<'_>,
    list: &DisplayList,
    device_val: &Value,
    ctm: Matrix,
) -> Result<(), ScriptError> {
    let Value::Object(obj) = device_val else {
        return Err(ScriptError::type_error(
            "expected a Device, DrawDevice, or DisplayListDevice",
        ));
    };

    if let Some(draw_dev) = scope.host_value::<JsDrawDevice>(obj) {
        let combined = ctm.concat(draw_dev.ctm);
        let mut cell = draw_dev.pixmap.borrow_mut();
        let dev = cell.as_draw_device()?;
        let replay = ReplayOptions {
            transform: combined,
            ..ReplayOptions::default()
        };
        list.replay(dev, &replay)
            .map_err(|err| ScriptError::error(err.to_string()))?;
        return Ok(());
    }

    if let Some(dl_dev) = scope.host_value::<JsDisplayListDevice>(obj) {
        let mut moved_builder = DisplayList::builder(ctm.transform_rect(list.bounds()));
        let replay = ReplayOptions {
            transform: ctm,
            ..ReplayOptions::default()
        };
        list.replay(&mut moved_builder, &replay)
            .map_err(|err| ScriptError::error(err.to_string()))?;
        let transformed = moved_builder.finish();
        for event in transformed.events() {
            dl_dev.send_event(event.clone());
        }
        return Ok(());
    }

    if let Some(js_dev) = scope.host_value::<JsDevice>(obj) {
        let mut moved_builder = DisplayList::builder(ctm.transform_rect(list.bounds()));
        let replay = ReplayOptions {
            transform: ctm,
            ..ReplayOptions::default()
        };
        list.replay(&mut moved_builder, &replay)
            .map_err(|err| ScriptError::error(err.to_string()))?;
        let transformed = moved_builder.finish();
        for event in transformed.events() {
            js_dev.send_event(scope, event)?;
        }
        return Ok(());
    }

    // Plain JS object with callback methods (`fillPath`, `fillText`, etc.).
    let mut moved_builder = DisplayList::builder(ctm.transform_rect(list.bounds()));
    let replay = ReplayOptions {
        transform: ctm,
        ..ReplayOptions::default()
    };
    list.replay(&mut moved_builder, &replay)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let transformed = moved_builder.finish();
    for event in transformed.events() {
        dispatch_js_callback(scope, obj, event)?;
    }
    Ok(())
}

/// Dispatches one [`Event`] to the corresponding JS method on `target` if present.
fn dispatch_js_callback(
    scope: &mut Scope<'_>,
    target: &Object,
    event: &Event,
) -> Result<(), ScriptError> {
    let call_if =
        |scope: &mut Scope<'_>, method: &str, args: Vec<Value>| -> Result<(), ScriptError> {
            let prop = scope.get(target, method)?;
            if let Value::Object(func) = prop
                && scope.is_function(&func)
            {
                scope.call(&func, &Value::Object(target.clone()), &args)?;
            }
            Ok(())
        };

    match event {
        Event::FillPath {
            path,
            rule,
            transform,
            paint,
        } => {
            let p = Value::Object(scope.create(JsPath::new((**path).clone()))?);
            let cs = Value::Object(scope.create(JsColorSpace::new(paint.space.clone()))?);
            let col = Value::Array(
                paint
                    .components
                    .iter()
                    .map(|&v| Value::Number(f64::from(v)))
                    .collect(),
            );
            call_if(
                scope,
                "fillPath",
                vec![
                    p,
                    Value::Bool(*rule == FillRule::EvenOdd),
                    matrix_to_js_array(*transform),
                    cs,
                    col,
                    Value::Number(f64::from(paint.alpha)),
                ],
            )
        }
        Event::StrokePath {
            path,
            style,
            transform,
            paint,
        } => {
            let p = Value::Object(scope.create(JsPath::new((**path).clone()))?);
            let st = Value::Object(scope.create(JsStrokeState::new((**style).clone()))?);
            let cs = Value::Object(scope.create(JsColorSpace::new(paint.space.clone()))?);
            let col = Value::Array(
                paint
                    .components
                    .iter()
                    .map(|&v| Value::Number(f64::from(v)))
                    .collect(),
            );
            call_if(
                scope,
                "strokePath",
                vec![
                    p,
                    st,
                    matrix_to_js_array(*transform),
                    cs,
                    col,
                    Value::Number(f64::from(paint.alpha)),
                ],
            )
        }
        Event::ClipPath {
            path,
            rule,
            transform,
        } => {
            let p = Value::Object(scope.create(JsPath::new((**path).clone()))?);
            call_if(
                scope,
                "clipPath",
                vec![
                    p,
                    Value::Bool(*rule == FillRule::EvenOdd),
                    matrix_to_js_array(*transform),
                ],
            )
        }
        Event::ClipStrokePath {
            path,
            style,
            transform,
        } => {
            let p = Value::Object(scope.create(JsPath::new((**path).clone()))?);
            let st = Value::Object(scope.create(JsStrokeState::new((**style).clone()))?);
            call_if(
                scope,
                "clipStrokePath",
                vec![p, st, matrix_to_js_array(*transform)],
            )
        }
        Event::FillText {
            text,
            transform,
            paint,
        } => {
            let t = Value::Object(scope.create(JsText::new((**text).clone()))?);
            let cs = Value::Object(scope.create(JsColorSpace::new(paint.space.clone()))?);
            let col = Value::Array(
                paint
                    .components
                    .iter()
                    .map(|&v| Value::Number(f64::from(v)))
                    .collect(),
            );
            call_if(
                scope,
                "fillText",
                vec![
                    t,
                    matrix_to_js_array(*transform),
                    cs,
                    col,
                    Value::Number(f64::from(paint.alpha)),
                ],
            )
        }
        Event::StrokeText {
            text,
            style,
            transform,
            paint,
        } => {
            let t = Value::Object(scope.create(JsText::new((**text).clone()))?);
            let st = Value::Object(scope.create(JsStrokeState::new((**style).clone()))?);
            let cs = Value::Object(scope.create(JsColorSpace::new(paint.space.clone()))?);
            let col = Value::Array(
                paint
                    .components
                    .iter()
                    .map(|&v| Value::Number(f64::from(v)))
                    .collect(),
            );
            call_if(
                scope,
                "strokeText",
                vec![
                    t,
                    st,
                    matrix_to_js_array(*transform),
                    cs,
                    col,
                    Value::Number(f64::from(paint.alpha)),
                ],
            )
        }
        Event::ClipText { text, transform } => {
            let t = Value::Object(scope.create(JsText::new((**text).clone()))?);
            call_if(scope, "clipText", vec![t, matrix_to_js_array(*transform)])
        }
        Event::ClipStrokeText {
            text,
            style,
            transform,
        } => {
            let t = Value::Object(scope.create(JsText::new((**text).clone()))?);
            let st = Value::Object(scope.create(JsStrokeState::new((**style).clone()))?);
            call_if(
                scope,
                "clipStrokeText",
                vec![t, st, matrix_to_js_array(*transform)],
            )
        }
        Event::IgnoreText { text, transform } => {
            let t = Value::Object(scope.create(JsText::new((**text).clone()))?);
            call_if(scope, "ignoreText", vec![t, matrix_to_js_array(*transform)])
        }
        Event::FillShading {
            shading,
            transform,
            alpha,
            ..
        } => {
            let sh = Value::Object(scope.create(JsShade(Arc::clone(shading)))?);
            call_if(
                scope,
                "fillShade",
                vec![
                    sh,
                    matrix_to_js_array(*transform),
                    Value::Number(f64::from(*alpha)),
                ],
            )
        }
        Event::FillImage {
            image,
            transform,
            alpha,
            ..
        } => {
            let img = Value::Object(scope.create(JsImage {
                image: image.clone(),
                dpi: (72.0, 72.0),
                interpolate: Cell::new(true),
            })?);
            call_if(
                scope,
                "fillImage",
                vec![
                    img,
                    matrix_to_js_array(*transform),
                    Value::Number(f64::from(*alpha)),
                ],
            )
        }
        Event::FillStencil {
            image,
            transform,
            paint,
        } => {
            let img = Value::Object(scope.create(JsImage {
                image: image.clone(),
                dpi: (72.0, 72.0),
                interpolate: Cell::new(true),
            })?);
            let cs = Value::Object(scope.create(JsColorSpace::new(paint.space.clone()))?);
            let col = Value::Array(
                paint
                    .components
                    .iter()
                    .map(|&v| Value::Number(f64::from(v)))
                    .collect(),
            );
            call_if(
                scope,
                "fillImageMask",
                vec![
                    img,
                    matrix_to_js_array(*transform),
                    cs,
                    col,
                    Value::Number(f64::from(paint.alpha)),
                ],
            )
        }
        Event::ClipStencil { image, transform } => {
            let img = Value::Object(scope.create(JsImage {
                image: image.clone(),
                dpi: (72.0, 72.0),
                interpolate: Cell::new(true),
            })?);
            call_if(
                scope,
                "clipImageMask",
                vec![img, matrix_to_js_array(*transform)],
            )
        }
        Event::PopClip => call_if(scope, "popClip", Vec::new()),
        Event::BeginMask(mask) => {
            let lum = matches!(mask.kind, MaskKind::Luminosity(_));
            call_if(
                scope,
                "beginMask",
                vec![rect_to_js_array(mask.area), Value::Bool(lum)],
            )
        }
        Event::EndMask => call_if(scope, "endMask", Vec::new()),
        Event::BeginGroup(group) => call_if(
            scope,
            "beginGroup",
            vec![
                rect_to_js_array(group.area),
                Value::Bool(group.isolated),
                Value::Bool(group.knockout),
                Value::String(group.blend_mode.name().to_owned()),
                Value::Number(f64::from(group.alpha)),
            ],
        ),
        Event::EndGroup => call_if(scope, "endGroup", Vec::new()),
        Event::BeginTile(tile) => call_if(
            scope,
            "beginTile",
            vec![
                rect_to_js_array(tile.area),
                rect_to_js_array(tile.cell),
                Value::Number(f64::from(tile.x_step)),
                Value::Number(f64::from(tile.y_step)),
                matrix_to_js_array(tile.transform),
            ],
        ),
        Event::EndTile => call_if(scope, "endTile", Vec::new()),
        Event::BeginLayer(name) => {
            call_if(scope, "beginLayer", vec![Value::String(name.to_string())])
        }
        Event::EndLayer => call_if(scope, "endLayer", Vec::new()),
        Event::BeginStructure { name, index, .. } => call_if(
            scope,
            "beginStructure",
            vec![
                Value::String(name.to_string()),
                Value::Number(f64::from(*index)),
            ],
        ),
        Event::EndStructure => call_if(scope, "endStructure", Vec::new()),
        Event::SetDefaultColorSpaces(defaults) => {
            let dcs = Value::Object(scope.create(JsDefaultColorSpaces::new((**defaults).clone()))?);
            call_if(scope, "setDefaultColorSpaces", vec![dcs])
        }
        _ => Ok(()),
    }
}

/// Registers all graphics, font, text, pixmap, image, shading, display-list, and device classes.
pub(crate) fn register(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    register_path(runtime)?;
    register_stroke_state(runtime)?;
    register_font(runtime, Rc::clone(&state))?;
    register_text(runtime)?;
    register_pixmap(runtime, Rc::clone(&state))?;
    register_image(runtime, Rc::clone(&state))?;
    register_shade(runtime)?;
    register_display_list(runtime, Rc::clone(&state))?;
    register_device(runtime)?;
    register_draw_device(runtime)?;
    register_display_list_device(runtime)?;
    Ok(())
}

fn register_path(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsPath>::new("Path")
        .constructor(0, |_, _| Ok(JsPath::new(Path::new())))
        .method("moveTo", 2, |this, scope, args| {
            let x = val_to_f32(scope, arg(args, 0), 0.0)?;
            let y = val_to_f32(scope, arg(args, 1), 0.0)?;
            this.0.borrow_mut().move_to(Point::new(x, y));
            Ok(Value::Undefined)
        })
        .method("lineTo", 2, |this, scope, args| {
            let x = val_to_f32(scope, arg(args, 0), 0.0)?;
            let y = val_to_f32(scope, arg(args, 1), 0.0)?;
            this.0.borrow_mut().line_to(Point::new(x, y));
            Ok(Value::Undefined)
        })
        .method("curveTo", 6, |this, scope, args| {
            let p1 = Point::new(
                val_to_f32(scope, arg(args, 0), 0.0)?,
                val_to_f32(scope, arg(args, 1), 0.0)?,
            );
            let p2 = Point::new(
                val_to_f32(scope, arg(args, 2), 0.0)?,
                val_to_f32(scope, arg(args, 3), 0.0)?,
            );
            let p3 = Point::new(
                val_to_f32(scope, arg(args, 4), 0.0)?,
                val_to_f32(scope, arg(args, 5), 0.0)?,
            );
            this.0.borrow_mut().curve_to(p1, p2, p3);
            Ok(Value::Undefined)
        })
        .method("curveToV", 4, |this, scope, args| {
            let cur = this
                .0
                .borrow()
                .current_point()
                .unwrap_or(Point::new(0.0, 0.0));
            let p2 = Point::new(
                val_to_f32(scope, arg(args, 0), 0.0)?,
                val_to_f32(scope, arg(args, 1), 0.0)?,
            );
            let p3 = Point::new(
                val_to_f32(scope, arg(args, 2), 0.0)?,
                val_to_f32(scope, arg(args, 3), 0.0)?,
            );
            this.0.borrow_mut().curve_to(cur, p2, p3);
            Ok(Value::Undefined)
        })
        .method("curveToY", 4, |this, scope, args| {
            let p1 = Point::new(
                val_to_f32(scope, arg(args, 0), 0.0)?,
                val_to_f32(scope, arg(args, 1), 0.0)?,
            );
            let p3 = Point::new(
                val_to_f32(scope, arg(args, 2), 0.0)?,
                val_to_f32(scope, arg(args, 3), 0.0)?,
            );
            this.0.borrow_mut().curve_to(p1, p3, p3);
            Ok(Value::Undefined)
        })
        .method("quadTo", 4, |this, scope, args| {
            let ctrl = Point::new(
                val_to_f32(scope, arg(args, 0), 0.0)?,
                val_to_f32(scope, arg(args, 1), 0.0)?,
            );
            let end = Point::new(
                val_to_f32(scope, arg(args, 2), 0.0)?,
                val_to_f32(scope, arg(args, 3), 0.0)?,
            );
            this.0.borrow_mut().quad_to(ctrl, end);
            Ok(Value::Undefined)
        })
        .method("closePath", 0, |this, _, _| {
            this.0.borrow_mut().close();
            Ok(Value::Undefined)
        })
        .method("rect", 4, |this, scope, args| {
            let x = val_to_f32(scope, arg(args, 0), 0.0)?;
            let y = val_to_f32(scope, arg(args, 1), 0.0)?;
            let w = val_to_f32(scope, arg(args, 2), 0.0)?;
            let h = val_to_f32(scope, arg(args, 3), 0.0)?;
            this.0.borrow_mut().rect(Rect::new(x, y, x + w, y + h));
            Ok(Value::Undefined)
        })
        .method("oval", 4, |this, scope, args| {
            let x = val_to_f32(scope, arg(args, 0), 0.0)?;
            let y = val_to_f32(scope, arg(args, 1), 0.0)?;
            let w = val_to_f32(scope, arg(args, 2), 0.0)?;
            let h = val_to_f32(scope, arg(args, 3), 0.0)?;
            let rx = w * 0.5;
            let ry = h * 0.5;
            let cx = x + rx;
            let cy = y + ry;
            let k = 0.552_284_8_f32;
            let mut p = this.0.borrow_mut();
            p.move_to(Point::new(cx + rx, cy))
                .curve_to(
                    Point::new(cx + rx, cy + ry * k),
                    Point::new(cx + rx * k, cy + ry),
                    Point::new(cx, cy + ry),
                )
                .curve_to(
                    Point::new(cx - rx * k, cy + ry),
                    Point::new(cx - rx, cy + ry * k),
                    Point::new(cx - rx, cy),
                )
                .curve_to(
                    Point::new(cx - rx, cy - ry * k),
                    Point::new(cx - rx * k, cy - ry),
                    Point::new(cx, cy - ry),
                )
                .curve_to(
                    Point::new(cx + rx * k, cy - ry),
                    Point::new(cx + rx, cy - ry * k),
                    Point::new(cx + rx, cy),
                )
                .close();
            Ok(Value::Undefined)
        })
        .method("currentPoint", 0, |this, _, _| {
            Ok(match this.0.borrow().current_point() {
                Some(pt) => Value::Array(vec![
                    Value::Number(f64::from(pt.x)),
                    Value::Number(f64::from(pt.y)),
                ]),
                None => Value::Null,
            })
        })
        .method("getBounds", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let bounds = ctm.transform_rect(this.0.borrow().bounds());
            Ok(rect_to_js_array(bounds))
        })
        .method("transform", 1, |this, scope, args| {
            let m = val_to_matrix(scope, arg(args, 0))?;
            let transformed = this.0.borrow().transformed(m);
            *this.0.borrow_mut() = transformed;
            Ok(Value::Undefined)
        })
        .method("walk", 1, |this, scope, args| {
            let Value::Object(walker) = arg(args, 0) else {
                return Err(ScriptError::type_error("walk requires a walker object"));
            };
            let segments: Vec<PathSegment> = this.0.borrow().segments().to_vec();
            for seg in segments {
                match seg {
                    PathSegment::MoveTo(p) => {
                        call_opt(
                            scope,
                            walker,
                            "moveTo",
                            &[Value::Number(f64::from(p.x)), Value::Number(f64::from(p.y))],
                        )?;
                    }
                    PathSegment::LineTo(p) => {
                        call_opt(
                            scope,
                            walker,
                            "lineTo",
                            &[Value::Number(f64::from(p.x)), Value::Number(f64::from(p.y))],
                        )?;
                    }
                    PathSegment::CurveTo(a, b, c) => {
                        call_opt(
                            scope,
                            walker,
                            "curveTo",
                            &[
                                Value::Number(f64::from(a.x)),
                                Value::Number(f64::from(a.y)),
                                Value::Number(f64::from(b.x)),
                                Value::Number(f64::from(b.y)),
                                Value::Number(f64::from(c.x)),
                                Value::Number(f64::from(c.y)),
                            ],
                        )?;
                    }
                    PathSegment::Close => {
                        call_opt(scope, walker, "closePath", &[])?;
                    }
                }
            }
            Ok(Value::Undefined)
        })
        .method("clone", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsPath::new(this.0.borrow().clone()))?,
            ))
        })
        .method("isEmpty", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow().is_empty()))
        })
        .method("clone", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsText::new(this.0.borrow().clone()))?,
            ))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object Path({} segments)]",
                this.0.borrow().segments().len()
            )))
        });

    runtime.register(&class)
}

fn call_opt(
    scope: &mut Scope<'_>,
    target: &Object,
    name: &str,
    args: &[Value],
) -> Result<(), ScriptError> {
    let prop = scope.get(target, name)?;
    if let Value::Object(func) = prop
        && scope.is_function(&func)
    {
        scope.call(&func, &Value::Object(target.clone()), args)?;
    }
    Ok(())
}

fn register_stroke_state(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsStrokeState>::new("StrokeState")
        .constructor(8, |scope, args| {
            if args.len() == 1 && matches!(args[0], Value::Object(_)) {
                return Ok(JsStrokeState::new(val_to_stroke_style(scope, &args[0])?));
            }
            let mut style = StrokeStyle::default();
            if !arg(args, 0).is_nullish() {
                style.width = val_to_f32(scope, &args[0], 1.0)?;
            }
            if !arg(args, 1).is_nullish() {
                style.start_cap = parse_line_cap(scope, &args[1])?;
                style.dash_cap = style.start_cap;
                style.end_cap = style.start_cap;
            }
            if !arg(args, 2).is_nullish() {
                style.dash_cap = parse_line_cap(scope, &args[2])?;
            }
            if !arg(args, 3).is_nullish() {
                style.end_cap = parse_line_cap(scope, &args[3])?;
            }
            if !arg(args, 4).is_nullish() {
                style.join = parse_line_join(scope, &args[4])?;
            }
            if !arg(args, 5).is_nullish() {
                style.miter_limit = val_to_f32(scope, &args[5], 10.0)?;
            }
            if !arg(args, 6).is_nullish() {
                style.dash_phase = val_to_f32(scope, &args[6], 0.0)?;
            }
            if let Value::Array(items) = arg(args, 7) {
                let mut dashes = Vec::with_capacity(items.len());
                for item in items {
                    dashes.push(val_to_f32(scope, item, 0.0)?);
                }
                style.dashes = dashes.into();
            }
            Ok(JsStrokeState::new(style))
        })
        .method("getLineWidth", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.0.borrow().width)))
        })
        .method("setLineWidth", 1, |this, scope, args| {
            let w = val_to_f32(scope, arg(args, 0), 1.0)?.max(0.0);
            this.0.borrow_mut().width = w;
            Ok(Value::Undefined)
        })
        .method("getCap", 0, |this, _, _| {
            Ok(Value::String(format!("{:?}", this.0.borrow().start_cap)))
        })
        .method("getStartCap", 0, |this, _, _| {
            Ok(Value::String(format!("{:?}", this.0.borrow().start_cap)))
        })
        .method("getDashCap", 0, |this, _, _| {
            Ok(Value::String(format!("{:?}", this.0.borrow().dash_cap)))
        })
        .method("getEndCap", 0, |this, _, _| {
            Ok(Value::String(format!("{:?}", this.0.borrow().end_cap)))
        })
        .method("setLineCap", 1, |this, scope, args| {
            let cap = parse_line_cap(scope, arg(args, 0))?;
            let mut st = this.0.borrow_mut();
            st.start_cap = cap;
            st.dash_cap = cap;
            st.end_cap = cap;
            Ok(Value::Undefined)
        })
        .method("getLineJoin", 0, |this, _, _| {
            Ok(Value::String(format!("{:?}", this.0.borrow().join)))
        })
        .method("setLineJoin", 1, |this, scope, args| {
            let join = parse_line_join(scope, arg(args, 0))?;
            this.0.borrow_mut().join = join;
            Ok(Value::Undefined)
        })
        .method("getMiterLimit", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.0.borrow().miter_limit)))
        })
        .method("setMiterLimit", 1, |this, scope, args| {
            let m = val_to_f32(scope, arg(args, 0), 10.0)?.max(1.0);
            this.0.borrow_mut().miter_limit = m;
            Ok(Value::Undefined)
        })
        .method("getDashPhase", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.0.borrow().dash_phase)))
        })
        .method("setDashPhase", 1, |this, scope, args| {
            let p = val_to_f32(scope, arg(args, 0), 0.0)?;
            this.0.borrow_mut().dash_phase = p;
            Ok(Value::Undefined)
        })
        .method("getDashes", 0, |this, _, _| {
            Ok(Value::Array(
                this.0
                    .borrow()
                    .dashes
                    .iter()
                    .map(|&d| Value::Number(f64::from(d)))
                    .collect(),
            ))
        })
        .method("setDashes", 1, |this, scope, args| {
            let Value::Array(items) = arg(args, 0) else {
                this.0.borrow_mut().dashes = Arc::default();
                return Ok(Value::Undefined);
            };
            let mut dashes = Vec::with_capacity(items.len());
            for item in items {
                dashes.push(val_to_f32(scope, item, 0.0)?);
            }
            this.0.borrow_mut().dashes = dashes.into();
            Ok(Value::Undefined)
        })
        .method("clone", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsStrokeState::new(this.0.borrow().clone()))?,
            ))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object StrokeState(width={})]",
                this.0.borrow().width
            )))
        });

    runtime.register(&class)
}

fn register_font(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    let class = Class::<JsFont>::new("Font")
        .constructor(2, move |scope, args| {
            let idx = val_to_usize(scope, arg(args, 1), 0)? as u32;
            let first = arg(args, 0);
            if let Value::Object(obj) = first
                && let Some(buf) = scope.host_value::<JsBuffer>(obj)
            {
                let font = Font::from_bytes(buf.bytes().into(), idx)
                    .map_err(|err| ScriptError::error(format!("invalid font buffer: {err}")))?;
                return Ok(JsFont(font));
            }
            let spec = val_to_string(scope, first)?;
            let spec_or_default = if spec.is_empty() {
                "Helvetica".to_owned()
            } else {
                spec
            };
            // First try standard/system font by name, then custom load-font callback, then file path.
            let (lib, custom_cb) = {
                let st = state.borrow();
                (Arc::clone(&st.font_library), st.load_font_callback.clone())
            };
            if let Some(font) = lib
                .standard14(&spec_or_default)
                .or_else(|| lib.find(&spec_or_default, &FallbackQuery::default()))
            {
                return Ok(JsFont(font));
            }
            if let Some(cb) = custom_cb {
                let ret = scope.call(
                    &cb,
                    &Value::Undefined,
                    &[Value::String(spec_or_default.clone())],
                )?;
                if !ret.is_nullish() {
                    if let Value::Object(ret_obj) = &ret {
                        if let Some(existing_font) = scope.host_value::<JsFont>(ret_obj) {
                            return Ok(existing_font.clone());
                        }
                        if let Some(buf) = scope.host_value::<JsBuffer>(ret_obj) {
                            let font =
                                Font::from_bytes(buf.bytes().into(), idx).map_err(|err| {
                                    ScriptError::error(format!(
                                        "invalid font returned by loadFont callback: {err}"
                                    ))
                                })?;
                            return Ok(JsFont(font));
                        }
                    }
                    let cb_path = val_to_string(scope, &ret)?;
                    if !cb_path.is_empty() {
                        let bytes = state.borrow().read_file(&cb_path)?;
                        let font = Font::from_bytes(bytes.into(), idx).map_err(|err| {
                            ScriptError::error(format!("cannot load font {cb_path:?}: {err}"))
                        })?;
                        return Ok(JsFont(font));
                    }
                }
            }
            let bytes = state.borrow().read_file(&spec_or_default)?;
            let font = Font::from_bytes(bytes.into(), idx).map_err(|err| {
                ScriptError::error(format!("cannot load font {spec_or_default:?}: {err}"))
            })?;
            Ok(JsFont(font))
        })
        .method("getName", 0, |this, _, _| {
            Ok(Value::String(this.0.name().to_owned()))
        })
        .method("getFamily", 0, |this, _, _| {
            Ok(Value::String(this.0.family().to_owned()))
        })
        .method("isBold", 0, |this, _, _| Ok(Value::Bool(this.0.is_bold())))
        .method("isItalic", 0, |this, _, _| {
            Ok(Value::Bool(this.0.is_italic()))
        })
        .method("isSerif", 0, |this, _, _| {
            Ok(Value::Bool(this.0.is_serif()))
        })
        .method("isMonospace", 0, |this, _, _| {
            Ok(Value::Bool(this.0.is_monospace()))
        })
        .method("getAscent", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.0.ascent())))
        })
        .method("getDescent", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.0.descent())))
        })
        .method("getBBox", 0, |this, _, _| {
            Ok(rect_to_js_array(this.0.bbox()))
        })
        .method("getGlyphCount", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.0.glyph_count())))
        })
        .method("encodeCharacter", 1, |this, scope, args| {
            let ch = if let Some(s) = arg(args, 0).as_str() {
                s.chars().next()
            } else {
                let code = val_to_usize(scope, arg(args, 0), 0)? as u32;
                char::from_u32(code)
            };
            let gid = ch.and_then(|c| this.0.glyph_for_char(c)).map_or(0, |g| g.0);
            Ok(Value::Number(f64::from(gid)))
        })
        .method("encodeString", 1, |this, scope, args| {
            let s = val_to_string(scope, arg(args, 0))?;
            let gids: Vec<Value> = s
                .chars()
                .map(|c| {
                    let gid = this.0.glyph_for_char(c).map_or(0, |g| g.0);
                    Value::Number(f64::from(gid))
                })
                .collect();
            Ok(Value::Array(gids))
        })
        .method("advanceGlyph", 2, |this, scope, args| {
            let gid = GlyphId(val_to_usize(scope, arg(args, 0), 0)? as u32);
            let wmode = if val_to_bool(arg(args, 1), false) {
                WritingMode::Vertical
            } else {
                WritingMode::Horizontal
            };
            Ok(Value::Number(f64::from(this.0.advance(gid, wmode))))
        })
        .method("glyphName", 1, |this, scope, args| {
            let gid = GlyphId(val_to_usize(scope, arg(args, 0), 0)? as u32);
            Ok(this.0.glyph_name(gid).map_or(Value::Null, Value::String))
        })
        .method("getGlyphBounds", 1, |this, scope, args| {
            let gid = GlyphId(val_to_usize(scope, arg(args, 0), 0)? as u32);
            Ok(rect_to_js_array(this.0.glyph_bounds(gid)))
        })
        .method("measureText", 2, |this, scope, args| {
            let s = val_to_string(scope, arg(args, 0))?;
            let size = val_to_f32(scope, arg(args, 1), 12.0)?;
            let mut width = 0.0_f32;
            for ch in s.chars() {
                let adv = this
                    .0
                    .glyph_for_char(ch)
                    .map_or(0.5, |g| this.0.advance(g, WritingMode::Horizontal));
                width += adv * size;
            }
            Ok(Value::Number(f64::from(width)))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!("[object Font({})]", this.0.name())))
        });

    runtime.register(&class)
}

fn register_text(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsText>::new("Text")
        .constructor(0, |_, _| Ok(JsText::new(Text::default())))
        .method("showGlyph", 5, |this, scope, args| {
            let Value::Object(font_obj) = arg(args, 0) else {
                return Err(ScriptError::type_error("showGlyph requires a Font"));
            };
            let font = scope
                .host_value::<JsFont>(font_obj)
                .ok_or_else(|| ScriptError::type_error("first argument must be a Font"))?
                .font()
                .clone();
            let trm = val_to_matrix(scope, arg(args, 1))?;
            let gid = val_to_usize(scope, arg(args, 2), 0)? as u32;
            let ucs = val_to_usize(scope, arg(args, 3), 0)? as u32;
            let wmode = if val_to_bool(arg(args, 4), false) {
                WritingMode::Vertical
            } else {
                WritingMode::Horizontal
            };
            let origin = Point::new(trm.e, trm.f);
            let span_trm = Matrix::new(trm.a, trm.b, trm.c, trm.d, 0.0, 0.0);
            let mut span = TextSpan::new(TextFont::Font(font.clone()), span_trm, wmode);
            let adv = font.advance(GlyphId(gid), wmode);
            let text_s = char::from_u32(ucs).map_or_else(String::new, |c| c.to_string());
            span.push(Some(GlyphId(gid)), origin, adv, ucs, &text_s);
            this.0.borrow_mut().spans.push(span);
            Ok(Value::Undefined)
        })
        .method("showString", 4, |this, scope, args| {
            let Value::Object(font_obj) = arg(args, 0) else {
                return Err(ScriptError::type_error("showString requires a Font"));
            };
            let font = scope
                .host_value::<JsFont>(font_obj)
                .ok_or_else(|| ScriptError::type_error("first argument must be a Font"))?
                .font()
                .clone();
            let mut trm = val_to_matrix(scope, arg(args, 1))?;
            let text = val_to_string(scope, arg(args, 2))?;
            let wmode = if val_to_bool(arg(args, 3), false) {
                WritingMode::Vertical
            } else {
                WritingMode::Horizontal
            };
            // Pass the caller's text rendering matrix directly into the span.
            let span_trm = Matrix::new(trm.a, trm.b, trm.c, trm.d, 0.0, 0.0);
            let mut span = TextSpan::new(TextFont::Font(font.clone()), span_trm, wmode);
            let mut buf = [0_u8; 4];
            for ch in text.chars() {
                let gid = font.glyph_for_char(ch);
                let adv = gid.map_or(0.5, |g| font.advance(g, wmode));
                let s = ch.encode_utf8(&mut buf);
                span.push(gid, Point::new(trm.e, trm.f), adv, u32::from(ch), s);
                if wmode == WritingMode::Vertical {
                    trm.e += adv * trm.c;
                    trm.f += adv * trm.d;
                } else {
                    trm.e += adv * trm.a;
                    trm.f += adv * trm.b;
                }
            }
            this.0.borrow_mut().spans.push(span);
            Ok(matrix_to_js_array(trm))
        })
        .method("walk", 1, |this, scope, args| {
            let Value::Object(walker) = arg(args, 0) else {
                return Err(ScriptError::type_error("walk requires a walker object"));
            };
            let spans = this.0.borrow().spans.clone();
            for span in spans {
                let font_val = match &span.font {
                    TextFont::Font(f) => Value::Object(scope.create(JsFont(f.clone()))?),
                    TextFont::Program(_) => Value::Null,
                };
                for glyph in &span.glyphs {
                    let gtrm = span.glyph_matrix(glyph);
                    let ucs = span.glyph_text(glyph).chars().next().map_or(0, u32::from);
                    call_opt(
                        scope,
                        walker,
                        "showGlyph",
                        &[
                            font_val.clone(),
                            matrix_to_js_array(gtrm),
                            Value::Number(f64::from(glyph.id.map_or(0, |g| g.0))),
                            Value::Number(f64::from(ucs)),
                            Value::Bool(span.writing_mode == WritingMode::Vertical),
                        ],
                    )?;
                }
            }
            Ok(Value::Undefined)
        })
        .method("getBounds", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let bounds = ctm.transform_rect(this.0.borrow().bounds());
            Ok(rect_to_js_array(bounds))
        })
        .method("isEmpty", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow().is_empty()))
        })
        .method("clone", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsText::new(this.0.borrow().clone()))?,
            ))
        })
        .method("toString", 0, |this, _, _| {
            let text: String = this.0.borrow().spans.iter().map(TextSpan::text).collect();
            Ok(Value::String(text))
        });

    runtime.register(&class)
}

fn register_pixmap(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    let save_png_state = Rc::clone(&state);
    let save_jpg_state = Rc::clone(&state);
    let save_pnm_state = Rc::clone(&state);
    let save_pam_state = Rc::clone(&state);
    let save_psd_state = Rc::clone(&state);
    let save_tiff_state = Rc::clone(&state);
    let save_jp2_state = Rc::clone(&state);
    let save_pbm_state = Rc::clone(&state);
    let save_pkm_state = Rc::clone(&state);
    let ctor_state = Rc::clone(&state);

    let class = Class::<JsPixmap>::new("Pixmap")
        .constructor(3, move |scope, args| {
            let cs = val_to_colorspace(scope, arg(args, 0))?;
            let rect = val_to_rect(scope, arg(args, 1))?;
            let ir = rect.round_out();
            let alpha = if val_to_bool(arg(args, 2), false) {
                AlphaChannel::Premultiplied
            } else {
                AlphaChannel::None
            };
            let format = PixelFormat::new(cs).with_alpha(alpha);
            let limit = ctor_state.borrow().limits.max_bitmap;
            let mut pm = Pixmap::new(ir, format, limit)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            pm.clear(if alpha == AlphaChannel::Premultiplied {
                Background::Transparent
            } else {
                Background::Paper
            });
            Ok(JsPixmap::new(pm))
        })
        .method("clear", 1, |this, scope, args| {
            let mut cell = this.0.borrow_mut();
            let pm = cell.as_pixmap_mut()?;
            if args.is_empty() || args[0].is_nullish() {
                pm.clear(Background::Transparent);
            } else {
                let val = (val_to_f32(scope, &args[0], 255.0)? / 255.0).clamp(0.0, 1.0);
                let mut pixel = vec![val; pm.channels()];
                if pm.has_alpha()
                    && let Some(last) = pixel.last_mut()
                {
                    *last = 1.0;
                }
                pm.fill(&pixel);
            }
            Ok(Value::Undefined)
        })
        .method("fill", 1, |this, scope, args| {
            let comps = val_to_color_vec(scope, arg(args, 0))?;
            this.0.borrow_mut().as_pixmap_mut()?.fill(&comps);
            Ok(Value::Undefined)
        })
        .method("clearWithValue", 1, |this, scope, args| {
            let val = (val_to_f32(scope, arg(args, 0), 255.0)? / 255.0).clamp(0.0, 1.0);
            let mut cell = this.0.borrow_mut();
            let pm = cell.as_pixmap_mut()?;
            let mut pixel = vec![val; pm.channels()];
            if pm.has_alpha()
                && let Some(last) = pixel.last_mut()
            {
                *last = 1.0;
            }
            pm.fill(&pixel);
            Ok(Value::Undefined)
        })
        .method("copyPixmap", 1, |this, scope, args| {
            let Value::Object(src_obj) = arg(args, 0) else {
                return Err(ScriptError::type_error(
                    "copyPixmap requires a source Pixmap",
                ));
            };
            let src_pm = scope
                .host_value::<JsPixmap>(src_obj)
                .ok_or_else(|| ScriptError::type_error("copyPixmap requires a source Pixmap"))?
                .snapshot()?;
            this.0
                .borrow_mut()
                .as_pixmap_mut()?
                .copy_from(&src_pm)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Undefined)
        })
        .method("moveTo", 2, |this, scope, args| {
            let x = val_to_i32(scope, arg(args, 0), 0)?;
            let y = val_to_i32(scope, arg(args, 1), 0)?;
            this.0
                .borrow_mut()
                .as_pixmap_mut()?
                .move_to(x, y)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Undefined)
        })
        .method("unmultiply", 0, |this, scope, _| {
            let opaque = this
                .0
                .borrow_mut()
                .as_pixmap()?
                .to_opaque()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(opaque))?))
        })
        .method("toOpaque", 0, |this, scope, _| {
            let opaque = this
                .0
                .borrow_mut()
                .as_pixmap()?
                .to_opaque()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(opaque))?))
        })
        .method("getDepth", 0, |this, _, _| {
            let bits = match this.0.borrow_mut().as_pixmap()?.samples() {
                Samples::Eight(_) => 8.0,
                Samples::Sixteen(_) => 16.0,
            };
            Ok(Value::Number(bits))
        })
        .method("toDepth", 1, |this, scope, args| {
            let bits = val_to_usize(scope, arg(args, 0), 8)?;
            let depth = match bits {
                16 => Depth::Sixteen,
                _ => Depth::Eight,
            };
            let converted = this
                .0
                .borrow_mut()
                .as_pixmap()?
                .to_depth(depth)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(converted))?))
        })
        .method("getResolution", 0, |this, _, _| {
            let (rx, ry) = this.0.borrow_mut().as_pixmap()?.resolution();
            Ok(Value::Array(vec![
                Value::Number(f64::from(rx)),
                Value::Number(f64::from(ry)),
            ]))
        })
        .method("setSample", 4, |this, scope, args| {
            let x = val_to_i32(scope, arg(args, 0), 0)?;
            let y = val_to_i32(scope, arg(args, 1), 0)?;
            let k = val_to_usize(scope, arg(args, 2), 0)?;
            let v = val_to_f32(scope, arg(args, 3), 0.0)?.clamp(0.0, 255.0);
            mutate_pixmap_samples(this, |area, channels, stride, samples| {
                if x < 0
                    || y < 0
                    || x >= area.width() as i32
                    || y >= area.height() as i32
                    || k >= channels
                {
                    return;
                }
                let offset = (y as usize) * stride + (x as usize) * channels + k;
                match samples {
                    Samples::Eight(buf) => {
                        if let Some(slot) = buf.get_mut(offset) {
                            *slot = v.round() as u8;
                        }
                    }
                    Samples::Sixteen(buf) => {
                        if let Some(slot) = buf.get_mut(offset) {
                            *slot = ((v / 255.0) * 65535.0).round() as u16;
                        }
                    }
                }
            })?;
            Ok(Value::Undefined)
        })
        .method("setPixel", 3, |this, scope, args| {
            let x = val_to_i32(scope, arg(args, 0), 0)?;
            let y = val_to_i32(scope, arg(args, 1), 0)?;
            let comps = val_to_color_vec(scope, arg(args, 2))?;
            mutate_pixmap_samples(this, |area, channels, stride, samples| {
                if x < 0 || y < 0 || x >= area.width() as i32 || y >= area.height() as i32 {
                    return;
                }
                let base = (y as usize) * stride + (x as usize) * channels;
                for (k, &raw) in comps.iter().take(channels).enumerate() {
                    let norm = if raw > 1.0 {
                        (raw / 255.0).clamp(0.0, 1.0)
                    } else {
                        raw.clamp(0.0, 1.0)
                    };
                    match samples {
                        Samples::Eight(buf) => {
                            if let Some(slot) = buf.get_mut(base + k) {
                                *slot = (norm * 255.0).round() as u8;
                            }
                        }
                        Samples::Sixteen(buf) => {
                            if let Some(slot) = buf.get_mut(base + k) {
                                *slot = (norm * 65535.0).round() as u16;
                            }
                        }
                    }
                }
            })?;
            Ok(Value::Undefined)
        })
        .method("getWidth", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                this.0.borrow_mut().as_pixmap()?.width(),
            )))
        })
        .method("getHeight", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                this.0.borrow_mut().as_pixmap()?.height(),
            )))
        })
        .method("getX", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                this.0.borrow_mut().as_pixmap()?.area().x0,
            )))
        })
        .method("getY", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                this.0.borrow_mut().as_pixmap()?.area().y0,
            )))
        })
        .method("getBounds", 0, |this, _, _| {
            let a = this.0.borrow_mut().as_pixmap()?.area();
            Ok(Value::Array(vec![
                Value::Number(f64::from(a.x0)),
                Value::Number(f64::from(a.y0)),
                Value::Number(f64::from(a.x1)),
                Value::Number(f64::from(a.y1)),
            ]))
        })
        .method("getColorSpace", 0, |this, scope, _| {
            let cs = this.0.borrow_mut().as_pixmap()?.color_space().clone();
            Ok(Value::Object(scope.create(JsColorSpace::new(cs))?))
        })
        .method("getNumberOfComponents", 0, |this, _, _| {
            Ok(Value::Number(
                this.0.borrow_mut().as_pixmap()?.channels() as f64
            ))
        })
        .method("getAlpha", 0, |this, _, _| {
            Ok(Value::Bool(this.0.borrow_mut().as_pixmap()?.has_alpha()))
        })
        .method("getStride", 0, |this, _, _| {
            Ok(Value::Number(
                this.0.borrow_mut().as_pixmap()?.stride() as f64
            ))
        })
        .method("getSample", 3, |this, scope, args| {
            let x = val_to_i32(scope, arg(args, 0), 0)?;
            let y = val_to_i32(scope, arg(args, 1), 0)?;
            let k = val_to_usize(scope, arg(args, 2), 0)?;
            let cell = &mut *this.0.borrow_mut();
            let pm = cell.as_pixmap()?;
            let px = pm
                .pixel(pm.area().x0 + x, pm.area().y0 + y)
                .and_then(|v| v.get(k).copied())
                .map_or(0.0, |f| (f * 255.0).round());
            Ok(Value::Number(f64::from(px)))
        })
        .method("getPixel", 2, |this, scope, args| {
            let x = val_to_i32(scope, arg(args, 0), 0)?;
            let y = val_to_i32(scope, arg(args, 1), 0)?;
            let cell = &mut *this.0.borrow_mut();
            let pm = cell.as_pixmap()?;
            let Some(px) = pm.pixel(pm.area().x0 + x, pm.area().y0 + y) else {
                return Ok(Value::Null);
            };
            Ok(Value::Array(
                px.into_iter()
                    .map(|v| Value::Number(f64::from((v * 255.0).round())))
                    .collect(),
            ))
        })
        .method("getPixels", 0, |this, scope, _| {
            let cell = &mut *this.0.borrow_mut();
            let pm = cell.as_pixmap()?;
            match pm.samples() {
                Samples::Eight(bytes) => {
                    scope.charge(bytes.len().saturating_mul(8))?;
                    Ok(Value::Array(
                        bytes.iter().map(|&b| Value::Number(f64::from(b))).collect(),
                    ))
                }
                Samples::Sixteen(words) => {
                    scope.charge(words.len().saturating_mul(8))?;
                    Ok(Value::Array(
                        words
                            .iter()
                            .map(|&w| Value::Number(f64::from(w >> 8)))
                            .collect(),
                    ))
                }
            }
        })
        .method("getSamples", 0, |this, scope, _| {
            let cell = &mut *this.0.borrow_mut();
            let pm = cell.as_pixmap()?;
            let bytes = match pm.samples() {
                Samples::Eight(v) => v.clone(),
                Samples::Sixteen(v) => v.iter().map(|&w| (w >> 8) as u8).collect(),
            };
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("setResolution", 2, |this, scope, args| {
            let x = val_to_f32(scope, arg(args, 0), 72.0)?;
            let y = val_to_f32(scope, arg(args, 1), x)?;
            this.0.borrow_mut().as_pixmap_mut()?.set_resolution((x, y));
            Ok(Value::Undefined)
        })
        .method("getXResolution", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                this.0.borrow_mut().as_pixmap()?.resolution().0,
            )))
        })
        .method("getYResolution", 0, |this, _, _| {
            Ok(Value::Number(f64::from(
                this.0.borrow_mut().as_pixmap()?.resolution().1,
            )))
        })
        .method("gamma", 1, |this, scope, args| {
            let g = val_to_f32(scope, arg(args, 0), 1.0)?;
            this.0.borrow_mut().as_pixmap_mut()?.gamma(g);
            Ok(Value::Undefined)
        })
        .method("invert", 0, |this, _, _| {
            this.0.borrow_mut().as_pixmap_mut()?.invert();
            Ok(Value::Undefined)
        })
        .method("invertLuminance", 0, |this, _, _| {
            this.0
                .borrow_mut()
                .as_pixmap_mut()?
                .invert_luminance()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Undefined)
        })
        .method("tint", 2, |this, scope, args| {
            let b = val_to_i32(scope, arg(args, 0), 0)? as u32;
            let w = val_to_i32(scope, arg(args, 1), 0xFFFFFF)? as u32;
            let black = ColorRgba8::rgb(
                ((b >> 16) & 0xFF) as u8,
                ((b >> 8) & 0xFF) as u8,
                (b & 0xFF) as u8,
            );
            let white = ColorRgba8::rgb(
                ((w >> 16) & 0xFF) as u8,
                ((w >> 8) & 0xFF) as u8,
                (w & 0xFF) as u8,
            );
            this.0
                .borrow_mut()
                .as_pixmap_mut()?
                .tint(black, white)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Undefined)
        })
        .method("convertToColorSpace", 1, |this, scope, args| {
            let cs = val_to_colorspace(scope, arg(args, 0))?;
            let converted = this
                .0
                .borrow_mut()
                .as_pixmap()?
                .convert(&cs, ColorParams::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(converted))?))
        })
        .method("crop", 1, |this, scope, args| {
            let area = val_to_rect(scope, arg(args, 0))?.round_out();
            let cropped = this
                .0
                .borrow_mut()
                .as_pixmap()?
                .crop(area)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(cropped))?))
        })
        .method("subsample", 1, |this, scope, args| {
            let shift = val_to_usize(scope, arg(args, 0), 1)?.min(8) as u8;
            let shrunk = this
                .0
                .borrow_mut()
                .as_pixmap()?
                .subsample(shift)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(shrunk))?))
        })
        .method("shrink", 1, |this, scope, args| {
            let shift = val_to_usize(scope, arg(args, 0), 1)?.min(8) as u8;
            let shrunk = this
                .0
                .borrow_mut()
                .as_pixmap()?
                .subsample(shift)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            *this.0.borrow_mut() = PixmapCell::Ready(shrunk);
            Ok(Value::Undefined)
        })
        .method("warp", 3, |this, scope, args| {
            let quad = val_to_quad(scope, arg(args, 0))?;
            let w = val_to_usize(scope, arg(args, 1), 0)? as u32;
            let h = val_to_usize(scope, arg(args, 2), 0)? as u32;
            let pm = this.snapshot()?;
            let target_w = if w == 0 { pm.width() } else { w };
            let target_h = if h == 0 { pm.height() } else { h };
            let warped = warp(&pm, &quad, target_w, target_h)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(warped))?))
        })
        .method("autowarp", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let out = autowarp(&pm)
                .map_err(|err| ScriptError::error(err.to_string()))?
                .unwrap_or(pm);
            Ok(Value::Object(scope.create(JsPixmap::new(out))?))
        })
        .method("deskew", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let out = deskew(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(out))?))
        })
        .method("detectSkew", 0, |this, _, _| {
            let pm = this.snapshot()?;
            let deg = detect_skew(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Number(f64::from(deg)))
        })
        .method("detectDocument", 0, |this, _, _| {
            let pm = this.snapshot()?;
            let quad_opt =
                detect_document(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(quad_opt.map_or(Value::Null, quad_to_js_array))
        })
        .method("clone", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            Ok(Value::Object(scope.create(JsPixmap::new(pm))?))
        })
        .method("digest", 0, |this, _, _| {
            let hash = this.0.borrow_mut().as_pixmap()?.digest();
            Ok(Value::String(hex_lower(&hash)))
        })
        .method("asPNG", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let bytes = encode_pixmap_as_png(&pm)?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("asJPEG", 1, |this, scope, args| {
            let quality = val_to_usize(scope, arg(args, 0), 90)?.clamp(1, 100) as u8;
            let pm = this.snapshot()?;
            let bytes = encode_pixmap_as_jpeg(&pm, quality)?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("asPNM", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes = pnm(&img).map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("asPAM", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes = pam(&img).map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("saveAsPNG", 1, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let pm = this.snapshot()?;
            let bytes = encode_pixmap_as_png(&pm)?;
            save_png_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("saveAsJPEG", 2, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let quality = val_to_usize(scope, arg(args, 1), 90)?.clamp(1, 100) as u8;
            let pm = this.snapshot()?;
            let bytes = encode_pixmap_as_jpeg(&pm, quality)?;
            save_jpg_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("saveAsPNM", 1, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes = pnm(&img).map_err(|err| ScriptError::error(err.to_string()))?;
            save_pnm_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("saveAsPAM", 1, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes = pam(&img).map_err(|err| ScriptError::error(err.to_string()))?;
            save_pam_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("asPSD", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes = psd(&img).map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("saveAsPSD", 1, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes = psd(&img).map_err(|err| ScriptError::error(err.to_string()))?;
            save_psd_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("asTIFF", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes = tiff(&img).map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("saveAsTIFF", 1, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes = tiff(&img).map_err(|err| ScriptError::error(err.to_string()))?;
            save_tiff_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("asJP2", 1, |this, scope, args| {
            let quality = if args.is_empty() || args[0].is_nullish() {
                Jpeg2000Quality::Lossless
            } else {
                let q = val_to_usize(scope, &args[0], 90)?.clamp(1, 100) as u8;
                Jpeg2000Quality::Lossy(q)
            };
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes =
                jpeg2000(&img, quality).map_err(|err| ScriptError::error(err.to_string()))?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("saveAsJP2", 2, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let quality = if args.len() < 2 || args[1].is_nullish() {
                Jpeg2000Quality::Lossless
            } else {
                let q = val_to_usize(scope, &args[1], 90)?.clamp(1, 100) as u8;
                Jpeg2000Quality::Lossy(q)
            };
            let pm = this.snapshot()?;
            let img =
                pixmap_to_image_data(&pm).map_err(|err| ScriptError::error(err.to_string()))?;
            let bytes =
                jpeg2000(&img, quality).map_err(|err| ScriptError::error(err.to_string()))?;
            save_jp2_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("asPBM", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let bytes = encode_pixmap_as_pbm(&pm)?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("saveAsPBM", 1, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let pm = this.snapshot()?;
            let bytes = encode_pixmap_as_pbm(&pm)?;
            save_pbm_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("asPKM", 0, |this, scope, _| {
            let pm = this.snapshot()?;
            let bytes = encode_pixmap_as_pkm(&pm)?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("saveAsPKM", 1, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let pm = this.snapshot()?;
            let bytes = encode_pixmap_as_pkm(&pm)?;
            save_pkm_state.borrow().write_file(&path, &bytes)?;
            Ok(Value::Undefined)
        })
        .method("toString", 0, |this, _, _| {
            let cell = &mut *this.0.borrow_mut();
            let pm = cell.as_pixmap()?;
            Ok(Value::String(format!(
                "[object Pixmap({}x{} {})]",
                pm.width(),
                pm.height(),
                colorspace_name(pm.color_space())
            )))
        });

    runtime.register(&class)
}

fn encode_pixmap_as_png(pm: &Pixmap) -> Result<Vec<u8>, ScriptError> {
    let img = pixmap_to_image_data(pm).map_err(|err| ScriptError::error(err.to_string()))?;
    png(&img).map_err(|err| ScriptError::error(err.to_string()))
}

fn encode_pixmap_as_jpeg(pm: &Pixmap, quality: u8) -> Result<Vec<u8>, ScriptError> {
    let opaque = if pm.has_alpha() {
        pm.to_opaque()
            .map_err(|err| ScriptError::error(err.to_string()))?
    } else {
        pm.clone()
    };
    let img = pixmap_to_image_data(&opaque).map_err(|err| ScriptError::error(err.to_string()))?;
    jpeg(&img, quality).map_err(|err| ScriptError::error(err.to_string()))
}

fn encode_pixmap_as_pbm(pm: &Pixmap) -> Result<Vec<u8>, ScriptError> {
    let gray = pm
        .convert(&ColorSpace::device_gray(), ColorParams::default())
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let opaque = if gray.has_alpha() {
        gray.to_opaque()
            .map_err(|err| ScriptError::error(err.to_string()))?
    } else {
        gray
    };
    let img = pixmap_to_image_data(&opaque).map_err(|err| ScriptError::error(err.to_string()))?;
    pbm(&img).map_err(|err| ScriptError::error(err.to_string()))
}

fn encode_pixmap_as_pkm(pm: &Pixmap) -> Result<Vec<u8>, ScriptError> {
    let cmyk = pm
        .convert(&ColorSpace::device_cmyk(), ColorParams::default())
        .map_err(|err| ScriptError::error(err.to_string()))?;
    let opaque = if cmyk.has_alpha() {
        cmyk.to_opaque()
            .map_err(|err| ScriptError::error(err.to_string()))?
    } else {
        cmyk
    };
    let img = pixmap_to_image_data(&opaque).map_err(|err| ScriptError::error(err.to_string()))?;
    pkm(&img).map_err(|err| ScriptError::error(err.to_string()))
}

fn mutate_pixmap_samples(
    js_pm: &JsPixmap,
    edit: impl FnOnce(IntRect, usize, usize, &mut Samples),
) -> Result<(), ScriptError> {
    let mut cell = js_pm.0.borrow_mut();
    cell.finish_drawing()?;
    let state = std::mem::replace(&mut *cell, PixmapCell::Empty);
    let PixmapCell::Ready(pm) = state else {
        return Err(ScriptError::error("pixmap is unavailable"));
    };
    let area = pm.area();
    let fmt = pm.format().clone();
    let channels = pm.channels();
    let stride = pm.stride();
    let res = pm.resolution();
    let mut samples = pm.into_samples();
    edit(area, channels, stride, &mut samples);
    let mut rebuilt = Pixmap::from_samples(area, fmt, stride, samples)
        .map_err(|err| ScriptError::error(err.to_string()))?;
    rebuilt.set_resolution(res);
    *cell = PixmapCell::Ready(rebuilt);
    Ok(())
}

fn register_image(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    let class = Class::<JsImage>::new("Image")
        .constructor(1, move |scope, args| {
            let first = arg(args, 0);
            if let Value::Object(obj) = first {
                if let Some(buf) = scope.host_value::<JsBuffer>(obj) {
                    return JsImage::from_bytes(&buf.bytes());
                }
                if let Some(pm) = scope.host_value::<JsPixmap>(obj) {
                    let snap = pm.snapshot()?;
                    let data = pixmap_to_image_data(&snap)
                        .map_err(|err| ScriptError::error(err.to_string()))?;
                    return JsImage::from_image_data(data);
                }
            }
            let path = val_to_string(scope, first)?;
            let bytes = state.borrow().read_file(&path)?;
            JsImage::from_bytes(&bytes)
        })
        .method("getWidth", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.image.width())))
        })
        .method("getHeight", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.image.height())))
        })
        .method("getColorSpace", 0, |this, scope, _| {
            let cs = this
                .image
                .color_space()
                .cloned()
                .unwrap_or_else(ColorSpace::device_gray);
            Ok(Value::Object(scope.create(JsColorSpace::new(cs))?))
        })
        .method("getBitsPerComponent", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.image.bits_per_component())))
        })
        .method("getXResolution", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.dpi.0)))
        })
        .method("getYResolution", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.dpi.1)))
        })
        .method("getResolution", 0, |this, _, _| {
            Ok(Value::Array(vec![
                Value::Number(f64::from(this.dpi.0)),
                Value::Number(f64::from(this.dpi.1)),
            ]))
        })
        .method("getNumberOfComponents", 0, |this, _, _| {
            let n = this.image.color_space().map_or(1, ColorSpace::components);
            Ok(Value::Number(n as f64))
        })
        .method("isMask", 0, |this, _, _| {
            Ok(Value::Bool(matches!(this.image.kind(), ImageKind::Stencil)))
        })
        .method("getMask", 0, |_, _, _| Ok(Value::Null))
        .method("hasAlpha", 0, |this, _, _| {
            let pm = this.to_pixmap()?;
            Ok(Value::Bool(pm.has_alpha()))
        })
        .method("getInterpolate", 0, |this, _, _| {
            Ok(Value::Bool(this.interpolate.get()))
        })
        .method("setInterpolate", 1, |this, _, args| {
            this.interpolate.set(val_to_bool(arg(args, 0), true));
            Ok(Value::Undefined)
        })
        .method("toPixmap", 0, |this, scope, _| {
            let pm = this.to_pixmap()?;
            Ok(Value::Object(scope.create(JsPixmap::new(pm))?))
        })
        .method("asPNG", 0, |this, scope, _| {
            let pm = this.to_pixmap()?;
            let bytes = encode_pixmap_as_png(&pm)?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("toDataURL", 0, |this, scope, _| {
            let pm = this.to_pixmap()?;
            let bytes = encode_pixmap_as_png(&pm)?;
            let buf_obj = scope.create(JsBuffer::new(bytes))?;
            let global = scope.global();
            let buf_proto = if let Value::Object(ctor) = scope.get(&global, "Buffer")? {
                scope.get(&ctor, "prototype")?
            } else {
                Value::Undefined
            };
            let b64 = if let Value::Object(proto) = buf_proto
                && let Value::Object(as_b64) = scope.get(&proto, "asBase64")?
                && scope.is_function(&as_b64)
            {
                val_to_string(scope, &scope.call(&as_b64, &Value::Object(buf_obj), &[])?)?
            } else {
                String::new()
            };
            Ok(Value::String(format!("data:image/png;base64,{b64}")))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object Image({}x{})]",
                this.image.width(),
                this.image.height()
            )))
        });

    runtime.register(&class)
}

fn register_shade(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsShade>::new("Shade")
        .constructor(0, |_, _| {
            let shading = Shading {
                space: ColorSpace::device_rgb(),
                background: None,
                bbox: None,
                matrix: Matrix::IDENTITY,
                kind: ShadingKind::Axial {
                    start: Point::new(0.0, 0.0),
                    end: Point::new(1.0, 0.0),
                    domain: [0.0, 1.0],
                    extend_start: true,
                    extend_end: true,
                    color: Arc::new(LinearColorFn {
                        start: vec![0.0, 0.0, 0.0],
                        end: vec![1.0, 1.0, 1.0],
                    }),
                },
            };
            Ok(JsShade(Arc::new(shading)))
        })
        .method("getBounds", 1, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 0))?;
            Ok(rect_to_js_array(ctm.transform_rect(this.0.bounds())))
        })
        .method("getColorSpace", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsColorSpace::new(this.0.space.clone()))?,
            ))
        })
        .method("toString", 0, |_, _, _| {
            Ok(Value::String("[object Shade]".to_owned()))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "Shade")? else {
            return Ok(());
        };
        set_fn(scope, &ctor, "axial", 7, |scope, args| {
            let cs = val_to_colorspace(scope, arg(args, 0))?;
            let x0 = val_to_f32(scope, arg(args, 1), 0.0)?;
            let y0 = val_to_f32(scope, arg(args, 2), 0.0)?;
            let x1 = val_to_f32(scope, arg(args, 3), 100.0)?;
            let y1 = val_to_f32(scope, arg(args, 4), 0.0)?;
            let c0 = val_to_color_vec(scope, arg(args, 5))?;
            let c1 = val_to_color_vec(scope, arg(args, 6))?;
            let shading = Shading {
                space: cs,
                background: None,
                bbox: None,
                matrix: Matrix::IDENTITY,
                kind: ShadingKind::Axial {
                    start: Point::new(x0, y0),
                    end: Point::new(x1, y1),
                    domain: [0.0, 1.0],
                    extend_start: true,
                    extend_end: true,
                    color: Arc::new(LinearColorFn { start: c0, end: c1 }),
                },
            };
            Ok(Value::Object(scope.create(JsShade(Arc::new(shading)))?))
        })?;
        Ok(())
    })
}

fn register_display_list(
    runtime: &mut Runtime,
    state: SharedScriptState,
) -> Result<(), ScriptError> {
    let pix_state = Rc::clone(&state);
    let class = Class::<JsDisplayList>::new("DisplayList")
        .constructor(1, |scope, args| {
            let rect = val_to_rect(scope, arg(args, 0))?;
            let bounds = if rect.is_empty() {
                Rect::new(0.0, 0.0, 612.0, 792.0)
            } else {
                rect
            };
            Ok(JsDisplayList(Rc::new(RefCell::new(
                DisplayListCell::Recording(DisplayList::builder(bounds)),
            ))))
        })
        .method("run", 2, |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 1))?;
            let list = this.snapshot();
            replay_list_to_js_device(scope, &list, arg(args, 0), ctm)?;
            Ok(Value::Undefined)
        })
        .method("toDevice", 0, |this, scope, _| {
            Ok(Value::Object(scope.create(JsDevice::new(
                DeviceBackend::DisplayList(Rc::clone(&this.0)),
            ))?))
        })
        .method("toPixmap", 3, move |this, scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 0))?;
            let cs = val_to_colorspace(scope, arg(args, 1))?;
            let alpha = val_to_bool(arg(args, 2), false);
            let list = this.snapshot();
            let (gaa, taa) = {
                let st = pix_state.borrow();
                (st.graphics_aa, st.text_aa)
            };
            let mut opts = RenderOptions::default();
            opts.transform = ctm;
            opts.space = cs;
            opts.anti_aliasing = gaa;
            opts.text_anti_aliasing = taa;
            opts.alpha = if alpha {
                AlphaChannel::Premultiplied
            } else {
                AlphaChannel::None
            };
            opts.background = if alpha {
                Background::Transparent
            } else {
                Background::Paper
            };
            let renderer = Renderer::new(opts);
            let pm = renderer
                .render(&list)
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsPixmap::new(pm))?))
        })
        .method("toStructuredText", 1, |this, scope, args| {
            let opts = parse_stext_options(scope, arg(args, 0))?;
            let list = this.snapshot();
            let page = TextPage::from_display_list(&list, &opts, &CancelToken::new())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::Object(scope.create(JsStructuredText::new(page))?))
        })
        .method("search", 1, |this, scope, args| {
            let needle = val_to_string(scope, arg(args, 0))?;
            let list = this.snapshot();
            let page =
                TextPage::from_display_list(&list, &StextOptions::default(), &CancelToken::new())
                    .map_err(|err| ScriptError::error(err.to_string()))?;
            let searcher = Searcher::new([needle.as_str()], &SearchOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            let hits = searcher.search_page(&page, 0);
            let out: Vec<Value> = hits
                .into_iter()
                .map(|h| Value::Array(h.quads.into_iter().map(quad_to_js_array).collect()))
                .collect();
            Ok(Value::Array(out))
        })
        .method("getBounds", 0, |this, _, _| {
            Ok(rect_to_js_array(this.snapshot().bounds()))
        })
        .method("getEventCount", 0, |this, _, _| {
            Ok(Value::Number(this.snapshot().len() as f64))
        })
        .method("toTrace", 0, |this, _, _| {
            let list = this.snapshot();
            let mut buf = Vec::new();
            let mut trace = TraceDevice::new(&mut buf);
            list.replay(&mut trace, &ReplayOptions::default())
                .map_err(|err| ScriptError::error(err.to_string()))?;
            trace
                .finish()
                .map_err(|err| ScriptError::error(err.to_string()))?;
            Ok(Value::String(String::from_utf8_lossy(&buf).into_owned()))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(format!(
                "[object DisplayList({} events)]",
                this.snapshot().len()
            )))
        });

    runtime.register(&class)
}

fn register_device(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsDevice>::new("Device")
        .constructor(1, |scope, args| {
            let target = match arg(args, 0) {
                Value::Object(obj) => obj.clone(),
                _ => scope.object()?,
            };
            Ok(JsDevice::new(DeviceBackend::Callbacks(target)))
        })
        .method("fillPath", 6, |this, scope, args| {
            let event = build_fill_path(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("strokePath", 6, |this, scope, args| {
            let event = build_stroke_path(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("clipPath", 3, |this, scope, args| {
            let event = build_clip_path(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("clipStrokePath", 3, |this, scope, args| {
            let event = build_clip_stroke_path(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("fillText", 5, |this, scope, args| {
            let event = build_fill_text(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("strokeText", 6, |this, scope, args| {
            let event = build_stroke_text(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("clipText", 2, |this, scope, args| {
            let event = build_clip_text(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("clipStrokeText", 3, |this, scope, args| {
            let event = build_clip_stroke_text(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("ignoreText", 2, |this, scope, args| {
            let event = build_ignore_text(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("fillShade", 3, |this, scope, args| {
            let event = build_fill_shade(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("fillImage", 3, |this, scope, args| {
            let event = build_fill_image(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("fillImageMask", 5, |this, scope, args| {
            let event = build_fill_stencil(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("clipImageMask", 2, |this, scope, args| {
            let event = build_clip_stencil(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("popClip", 0, |this, scope, _| {
            this.send_event(scope, &Event::PopClip)?;
            Ok(Value::Undefined)
        })
        .method("beginMask", 2, |this, scope, args| {
            let event = build_begin_mask(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("endMask", 0, |this, scope, _| {
            this.send_event(scope, &Event::EndMask)?;
            Ok(Value::Undefined)
        })
        .method("beginGroup", 5, |this, scope, args| {
            let event = build_begin_group(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("endGroup", 0, |this, scope, _| {
            this.send_event(scope, &Event::EndGroup)?;
            Ok(Value::Undefined)
        })
        .method("beginTile", 5, |this, scope, args| {
            let event = build_begin_tile(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("endTile", 0, |this, scope, _| {
            this.send_event(scope, &Event::EndTile)?;
            Ok(Value::Undefined)
        })
        .method("beginLayer", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            this.send_event(scope, &Event::BeginLayer(Arc::from(name)))?;
            Ok(Value::Undefined)
        })
        .method("endLayer", 0, |this, scope, _| {
            this.send_event(scope, &Event::EndLayer)?;
            Ok(Value::Undefined)
        })
        .method("beginStructure", 2, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let index = val_to_usize(scope, arg(args, 1), 0)? as u32;
            this.send_event(
                scope,
                &Event::BeginStructure {
                    role: None,
                    name: Arc::from(name),
                    index,
                },
            )?;
            Ok(Value::Undefined)
        })
        .method("endStructure", 0, |this, scope, _| {
            this.send_event(scope, &Event::EndStructure)?;
            Ok(Value::Undefined)
        })
        .method("beginMetatext", 2, |_, _, _| Ok(Value::Undefined))
        .method("endMetatext", 0, |_, _, _| Ok(Value::Undefined))
        .method("renderFlags", 2, |_, _, _| Ok(Value::Undefined))
        .method("setDefaultColorSpaces", 1, |this, scope, args| {
            let event = build_set_default_colorspaces(scope, args)?;
            this.send_event(scope, &event)?;
            Ok(Value::Undefined)
        })
        .method("close", 0, |this, _, _| {
            this.close_device()?;
            Ok(Value::Undefined)
        })
        .method("getTrace", 0, |this, _, _| match &*this.backend.borrow() {
            DeviceBackend::Trace(buf) => {
                Ok(Value::String(String::from_utf8_lossy(buf).into_owned()))
            }
            _ => Ok(Value::String(String::new())),
        })
        .method("getBounds", 0, |this, _, _| match &*this.backend.borrow() {
            DeviceBackend::BBox(bbox) => Ok(rect_to_js_array(bbox.area())),
            _ => Ok(rect_to_js_array(Rect::default())),
        })
        .method("toString", 0, |_, _, _| {
            Ok(Value::String("[object Device]".to_owned()))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "Device")? else {
            return Ok(());
        };
        set_fn(scope, &ctor, "trace", 0, |scope, _| {
            Ok(Value::Object(
                scope.create(JsDevice::new(DeviceBackend::Trace(Vec::new())))?,
            ))
        })?;
        set_fn(scope, &ctor, "bbox", 0, |scope, _| {
            Ok(Value::Object(scope.create(JsDevice::new(
                DeviceBackend::BBox(BoundsDevice::new()),
            ))?))
        })?;
        Ok(())
    })
}

fn register_draw_device(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsDrawDevice>::new("DrawDevice")
        .constructor(2, |scope, args| {
            let ctm = val_to_matrix(scope, arg(args, 0))?;
            let Value::Object(pm_obj) = arg(args, 1) else {
                return Err(ScriptError::type_error(
                    "new DrawDevice(ctm, pixmap) requires a Pixmap",
                ));
            };
            let pm = scope
                .host_value::<JsPixmap>(pm_obj)
                .ok_or_else(|| ScriptError::type_error("second argument must be a Pixmap"))?;
            Ok(JsDrawDevice {
                pixmap: Rc::clone(&pm.0),
                ctm,
            })
        })
        .method("fillPath", 6, |this, scope, args| {
            this.send_event(&build_fill_path(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("strokePath", 6, |this, scope, args| {
            this.send_event(&build_stroke_path(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("clipPath", 3, |this, scope, args| {
            this.send_event(&build_clip_path(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("clipStrokePath", 3, |this, scope, args| {
            this.send_event(&build_clip_stroke_path(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("fillText", 5, |this, scope, args| {
            this.send_event(&build_fill_text(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("strokeText", 6, |this, scope, args| {
            this.send_event(&build_stroke_text(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("clipText", 2, |this, scope, args| {
            this.send_event(&build_clip_text(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("clipStrokeText", 3, |this, scope, args| {
            this.send_event(&build_clip_stroke_text(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("ignoreText", 2, |this, scope, args| {
            this.send_event(&build_ignore_text(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("fillShade", 3, |this, scope, args| {
            this.send_event(&build_fill_shade(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("fillImage", 3, |this, scope, args| {
            this.send_event(&build_fill_image(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("fillImageMask", 5, |this, scope, args| {
            this.send_event(&build_fill_stencil(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("clipImageMask", 2, |this, scope, args| {
            this.send_event(&build_clip_stencil(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("popClip", 0, |this, _, _| {
            this.send_event(&Event::PopClip)?;
            Ok(Value::Undefined)
        })
        .method("beginMask", 2, |this, scope, args| {
            this.send_event(&build_begin_mask(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("endMask", 0, |this, _, _| {
            this.send_event(&Event::EndMask)?;
            Ok(Value::Undefined)
        })
        .method("beginGroup", 5, |this, scope, args| {
            this.send_event(&build_begin_group(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("endGroup", 0, |this, _, _| {
            this.send_event(&Event::EndGroup)?;
            Ok(Value::Undefined)
        })
        .method("beginTile", 5, |this, scope, args| {
            this.send_event(&build_begin_tile(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("endTile", 0, |this, _, _| {
            this.send_event(&Event::EndTile)?;
            Ok(Value::Undefined)
        })
        .method("beginLayer", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            this.send_event(&Event::BeginLayer(Arc::from(name)))?;
            Ok(Value::Undefined)
        })
        .method("endLayer", 0, |this, _, _| {
            this.send_event(&Event::EndLayer)?;
            Ok(Value::Undefined)
        })
        .method("beginStructure", 2, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let index = val_to_usize(scope, arg(args, 1), 0)? as u32;
            this.send_event(&Event::BeginStructure {
                role: None,
                name: Arc::from(name),
                index,
            })?;
            Ok(Value::Undefined)
        })
        .method("endStructure", 0, |this, _, _| {
            this.send_event(&Event::EndStructure)?;
            Ok(Value::Undefined)
        })
        .method("beginMetatext", 2, |_, _, _| Ok(Value::Undefined))
        .method("endMetatext", 0, |_, _, _| Ok(Value::Undefined))
        .method("renderFlags", 2, |_, _, _| Ok(Value::Undefined))
        .method("setDefaultColorSpaces", 1, |this, scope, args| {
            this.send_event(&build_set_default_colorspaces(scope, args)?)?;
            Ok(Value::Undefined)
        })
        .method("close", 0, |this, _, _| {
            this.close_device()?;
            Ok(Value::Undefined)
        })
        .method("getPixmap", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsPixmap(Rc::clone(&this.pixmap)))?,
            ))
        })
        .method("toString", 0, |_, _, _| {
            Ok(Value::String("[object DrawDevice]".to_owned()))
        });

    runtime.register(&class)
}

fn register_display_list_device(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsDisplayListDevice>::new("DisplayListDevice")
        .constructor(1, |scope, args| {
            let first = arg(args, 0);
            if let Value::Object(obj) = first
                && let Some(dl) = scope.host_value::<JsDisplayList>(obj)
            {
                return Ok(JsDisplayListDevice {
                    list: Rc::clone(&dl.0),
                });
            }
            let rect = val_to_rect(scope, first)?;
            let bounds = if rect.is_empty() {
                Rect::new(0.0, 0.0, 612.0, 792.0)
            } else {
                rect
            };
            Ok(JsDisplayListDevice {
                list: Rc::new(RefCell::new(DisplayListCell::Recording(
                    DisplayList::builder(bounds),
                ))),
            })
        })
        .method("fillPath", 6, |this, scope, args| {
            this.send_event(build_fill_path(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("strokePath", 6, |this, scope, args| {
            this.send_event(build_stroke_path(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("clipPath", 3, |this, scope, args| {
            this.send_event(build_clip_path(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("clipStrokePath", 3, |this, scope, args| {
            this.send_event(build_clip_stroke_path(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("fillText", 5, |this, scope, args| {
            this.send_event(build_fill_text(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("strokeText", 6, |this, scope, args| {
            this.send_event(build_stroke_text(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("clipText", 2, |this, scope, args| {
            this.send_event(build_clip_text(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("clipStrokeText", 3, |this, scope, args| {
            this.send_event(build_clip_stroke_text(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("ignoreText", 2, |this, scope, args| {
            this.send_event(build_ignore_text(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("fillShade", 3, |this, scope, args| {
            this.send_event(build_fill_shade(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("fillImage", 3, |this, scope, args| {
            this.send_event(build_fill_image(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("fillImageMask", 5, |this, scope, args| {
            this.send_event(build_fill_stencil(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("clipImageMask", 2, |this, scope, args| {
            this.send_event(build_clip_stencil(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("popClip", 0, |this, _, _| {
            this.send_event(Event::PopClip);
            Ok(Value::Undefined)
        })
        .method("beginMask", 2, |this, scope, args| {
            this.send_event(build_begin_mask(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("endMask", 0, |this, _, _| {
            this.send_event(Event::EndMask);
            Ok(Value::Undefined)
        })
        .method("beginGroup", 5, |this, scope, args| {
            this.send_event(build_begin_group(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("endGroup", 0, |this, _, _| {
            this.send_event(Event::EndGroup);
            Ok(Value::Undefined)
        })
        .method("beginTile", 5, |this, scope, args| {
            this.send_event(build_begin_tile(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("endTile", 0, |this, _, _| {
            this.send_event(Event::EndTile);
            Ok(Value::Undefined)
        })
        .method("beginLayer", 1, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            this.send_event(Event::BeginLayer(Arc::from(name)));
            Ok(Value::Undefined)
        })
        .method("endLayer", 0, |this, _, _| {
            this.send_event(Event::EndLayer);
            Ok(Value::Undefined)
        })
        .method("beginStructure", 2, |this, scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            let index = val_to_usize(scope, arg(args, 1), 0)? as u32;
            this.send_event(Event::BeginStructure {
                role: None,
                name: Arc::from(name),
                index,
            });
            Ok(Value::Undefined)
        })
        .method("endStructure", 0, |this, _, _| {
            this.send_event(Event::EndStructure);
            Ok(Value::Undefined)
        })
        .method("beginMetatext", 2, |_, _, _| Ok(Value::Undefined))
        .method("endMetatext", 0, |_, _, _| Ok(Value::Undefined))
        .method("renderFlags", 2, |_, _, _| Ok(Value::Undefined))
        .method("setDefaultColorSpaces", 1, |this, scope, args| {
            this.send_event(build_set_default_colorspaces(scope, args)?);
            Ok(Value::Undefined)
        })
        .method("close", 0, |this, _, _| {
            this.close_device();
            Ok(Value::Undefined)
        })
        .method("getDisplayList", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsDisplayList(Rc::clone(&this.list)))?,
            ))
        })
        .method("toString", 0, |_, _, _| {
            Ok(Value::String("[object DisplayListDevice]".to_owned()))
        });

    runtime.register(&class)
}

fn build_set_default_colorspaces(scope: &Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    if let Value::Object(obj) = arg(args, 0)
        && let Some(dcs) = scope.host_value::<JsDefaultColorSpaces>(obj)
    {
        return Ok(Event::SetDefaultColorSpaces(Arc::new(dcs.snapshot())));
    }
    Ok(Event::SetDefaultColorSpaces(Arc::new(
        DefaultColorSpaces::default(),
    )))
}

fn extract_path(scope: &Scope<'_>, v: &Value) -> Result<Arc<Path>, ScriptError> {
    let Value::Object(obj) = v else {
        return Err(ScriptError::type_error("expected a Path"));
    };
    let p = scope
        .host_value::<JsPath>(obj)
        .ok_or_else(|| ScriptError::type_error("expected a Path"))?;
    Ok(Arc::new(p.0.borrow().clone()))
}

fn extract_text(scope: &Scope<'_>, v: &Value) -> Result<Arc<Text>, ScriptError> {
    let Value::Object(obj) = v else {
        return Err(ScriptError::type_error("expected a Text"));
    };
    let t = scope
        .host_value::<JsText>(obj)
        .ok_or_else(|| ScriptError::type_error("expected a Text"))?;
    Ok(Arc::new(t.0.borrow().clone()))
}

fn extract_image(scope: &Scope<'_>, v: &Value) -> Result<Image, ScriptError> {
    let Value::Object(obj) = v else {
        return Err(ScriptError::type_error("expected an Image"));
    };
    let img = scope
        .host_value::<JsImage>(obj)
        .ok_or_else(|| ScriptError::type_error("expected an Image"))?;
    Ok(img.image.clone())
}

fn build_fill_path(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let path = extract_path(scope, arg(args, 0))?;
    let rule = if val_to_bool(arg(args, 1), false) {
        FillRule::EvenOdd
    } else {
        FillRule::NonZero
    };
    let transform = val_to_matrix(scope, arg(args, 2))?;
    let paint = val_to_paint(scope, arg(args, 3), arg(args, 4), arg(args, 5))?;
    Ok(Event::FillPath {
        path,
        rule,
        transform,
        paint,
    })
}

fn build_stroke_path(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let path = extract_path(scope, arg(args, 0))?;
    let style = Arc::new(val_to_stroke_style(scope, arg(args, 1))?);
    let transform = val_to_matrix(scope, arg(args, 2))?;
    let paint = val_to_paint(scope, arg(args, 3), arg(args, 4), arg(args, 5))?;
    Ok(Event::StrokePath {
        path,
        style,
        transform,
        paint,
    })
}

fn build_clip_path(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let path = extract_path(scope, arg(args, 0))?;
    let rule = if val_to_bool(arg(args, 1), false) {
        FillRule::EvenOdd
    } else {
        FillRule::NonZero
    };
    let transform = val_to_matrix(scope, arg(args, 2))?;
    Ok(Event::ClipPath {
        path,
        rule,
        transform,
    })
}

fn build_clip_stroke_path(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let path = extract_path(scope, arg(args, 0))?;
    let style = Arc::new(val_to_stroke_style(scope, arg(args, 1))?);
    let transform = val_to_matrix(scope, arg(args, 2))?;
    Ok(Event::ClipStrokePath {
        path,
        style,
        transform,
    })
}

fn build_fill_text(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let text = extract_text(scope, arg(args, 0))?;
    let transform = val_to_matrix(scope, arg(args, 1))?;
    let paint = val_to_paint(scope, arg(args, 2), arg(args, 3), arg(args, 4))?;
    Ok(Event::FillText {
        text,
        transform,
        paint,
    })
}

fn build_stroke_text(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let text = extract_text(scope, arg(args, 0))?;
    let style = Arc::new(val_to_stroke_style(scope, arg(args, 1))?);
    let transform = val_to_matrix(scope, arg(args, 2))?;
    let paint = val_to_paint(scope, arg(args, 3), arg(args, 4), arg(args, 5))?;
    Ok(Event::StrokeText {
        text,
        style,
        transform,
        paint,
    })
}

fn build_clip_text(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let text = extract_text(scope, arg(args, 0))?;
    let transform = val_to_matrix(scope, arg(args, 1))?;
    Ok(Event::ClipText { text, transform })
}

fn build_clip_stroke_text(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let text = extract_text(scope, arg(args, 0))?;
    let style = Arc::new(val_to_stroke_style(scope, arg(args, 1))?);
    let transform = val_to_matrix(scope, arg(args, 2))?;
    Ok(Event::ClipStrokeText {
        text,
        style,
        transform,
    })
}

fn build_ignore_text(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let text = extract_text(scope, arg(args, 0))?;
    let transform = val_to_matrix(scope, arg(args, 1))?;
    Ok(Event::IgnoreText { text, transform })
}

fn build_fill_shade(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let Value::Object(obj) = arg(args, 0) else {
        return Err(ScriptError::type_error("expected a Shade"));
    };
    let shading = scope
        .host_value::<JsShade>(obj)
        .ok_or_else(|| ScriptError::type_error("expected a Shade"))?
        .0
        .clone();
    let transform = val_to_matrix(scope, arg(args, 1))?;
    let alpha = val_to_f32(scope, arg(args, 2), 1.0)?.clamp(0.0, 1.0);
    Ok(Event::FillShading {
        shading,
        transform,
        alpha,
        params: ColorParams::default(),
    })
}

fn build_fill_image(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let image = extract_image(scope, arg(args, 0))?;
    let transform = val_to_matrix(scope, arg(args, 1))?;
    let alpha = val_to_f32(scope, arg(args, 2), 1.0)?.clamp(0.0, 1.0);
    Ok(Event::FillImage {
        image,
        transform,
        alpha,
        params: ColorParams::default(),
    })
}

fn build_fill_stencil(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let image = extract_image(scope, arg(args, 0))?;
    let transform = val_to_matrix(scope, arg(args, 1))?;
    let paint = val_to_paint(scope, arg(args, 2), arg(args, 3), arg(args, 4))?;
    Ok(Event::FillStencil {
        image,
        transform,
        paint,
    })
}

fn build_clip_stencil(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let image = extract_image(scope, arg(args, 0))?;
    let transform = val_to_matrix(scope, arg(args, 1))?;
    Ok(Event::ClipStencil { image, transform })
}

fn build_begin_mask(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let area = val_to_rect(scope, arg(args, 0))?;
    let lum = val_to_bool(arg(args, 1), false);
    Ok(Event::BeginMask(Arc::new(Mask {
        area,
        transform: Matrix::IDENTITY,
        kind: if lum {
            MaskKind::Luminosity(None)
        } else {
            MaskKind::Alpha
        },
        transfer: None,
    })))
}

fn build_begin_group(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let area = val_to_rect(scope, arg(args, 0))?;
    let isolated = val_to_bool(arg(args, 1), false);
    let knockout = val_to_bool(arg(args, 2), false);
    let blend_mode = val_to_blend_mode(scope, arg(args, 3))?;
    let alpha = val_to_f32(scope, arg(args, 4), 1.0)?.clamp(0.0, 1.0);
    Ok(Event::BeginGroup(Arc::new(Group {
        area,
        transform: Matrix::IDENTITY,
        space: None,
        isolated,
        knockout,
        blend_mode,
        alpha,
    })))
}

fn build_begin_tile(scope: &mut Scope<'_>, args: &[Value]) -> Result<Event, ScriptError> {
    let area = val_to_rect(scope, arg(args, 0))?;
    let cell = val_to_rect(scope, arg(args, 1))?;
    let x_step = val_to_f32(scope, arg(args, 2), cell.width().max(1.0))?;
    let y_step = val_to_f32(scope, arg(args, 3), cell.height().max(1.0))?;
    let transform = val_to_matrix(scope, arg(args, 4))?;
    Ok(Event::BeginTile(Arc::new(Tile {
        area,
        cell,
        x_step,
        y_step,
        transform,
        id: 0,
    })))
}

/// Parses `MuPDF`-style `toStructuredText(options)` comma string into [`StextOptions`].
pub(crate) fn parse_stext_options(
    scope: &mut Scope<'_>,
    v: &Value,
) -> Result<StextOptions, ScriptError> {
    let mut opts = StextOptions::default();
    let text = val_to_string(scope, v)?;
    for token in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match token.to_ascii_lowercase().as_str() {
            "preserve-images" => opts.preserve_images = true,
            "preserve-ligatures" => opts.preserve_ligatures = true,
            "preserve-whitespace" => opts.preserve_whitespace = true,
            "preserve-spans" => opts.preserve_spans = true,
            "inhibit-spaces" => opts.inhibit_spaces = true,
            "dehyphenate" => opts.dehyphenate = true,
            "mediabox-clip" => opts.clip = true,
            "segment" => opts.segment = true,
            "recover-text" => opts.recover_text = true,
            _ => {}
        }
    }
    Ok(opts)
}
