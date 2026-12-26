//! WebAssembly bindings for `RuPDF` graphics primitives and devices: `ColorParams`, `ColorSpace`,
//! `Pixmap`, `Font`, `Image`, `Shade`, `Path`, `StrokeState`, `Text`, `Device`, `DrawDevice`,
//! `DisplayListDevice`, and `BBoxDevice`.

use std::sync::{Arc, Mutex};

use rupdf_codec::image::encode::{
    jpeg as encode_jpeg, pam as encode_pam, png as encode_png, pnm as encode_pnm,
};
use rupdf_codec::image::{AlphaMode, DecodeOptions, ImageData, SampleModel, decode_image};
use rupdf_color::{
    BlackPoint, ColorParams as CoreColorParams, ColorSpace as CoreColorSpace, ColorSpaceKind,
    Overprint, RenderingIntent,
};
use rupdf_core::{
    CancelToken, ColorRgba8, IntRect, Limits, Matrix, Path as CorePath, PathSegment, Point, Quad,
    Rect,
};
use rupdf_display::{
    Backdrop, BlendMode, BoundsDevice, ColorFunction, Device as CoreDevice,
    DisplayList as CoreDisplayList, DisplayListBuilder, Event, FillRule, Group, Image as CoreImage,
    ImageKind, ImageRequest, ImageSource, ImageSourceError, LineCap, LineJoin, Mask, MaskKind,
    Paint, Raster, RasterSamples, Shading, ShadingKind, StrokeStyle, StructureRole,
    Text as CoreText, TextFont, TextSpan, Tile,
};
use rupdf_font::{Font as CoreFont, FontLibrary, GlyphId, WritingMode};
use rupdf_output::{DocumentWriter as CoreDocumentWriter, OutputError, PageExtras};
use rupdf_render::{
    AlphaChannel, Background, Depth, PixelFormat, Pixmap as CorePixmap, RasterDevice,
    RenderOptions, Samples, autowarp as render_autowarp, deskew as render_deskew,
    warp as render_warp,
};
use serde::Serialize;
use wasm_bindgen::prelude::*;

use crate::document::DisplayList;
use crate::error::{WasmError, WasmResult, to_js_error};
use crate::history::{matrix_from_slice, rect_from_slice, rect_to_array};

/// Static [`ImageSource`] backed by an already decoded [`Raster`].
struct StaticRasterSource {
    raster: Arc<Raster>,
}

impl ImageSource for StaticRasterSource {
    fn decode(
        &self,
        _request: ImageRequest,
        _cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        Ok(Arc::clone(&self.raster))
    }
}

/// Linear two-stop gradient [`ColorFunction`] for WASM-constructed shadings.
struct LinearGradientFn {
    start_color: Vec<f32>,
    end_color: Vec<f32>,
}

impl ColorFunction for LinearGradientFn {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let t = input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
        for (idx, slot) in output.iter_mut().enumerate() {
            let a = self.start_color.get(idx).copied().unwrap_or(0.0);
            let b = self.end_color.get(idx).copied().unwrap_or(a);
            *slot = a + (b - a) * t;
        }
    }
}

/// Shared callback sink invoked when a `DocumentWriter` page device finishes.
pub(crate) type WriterFlushFn = Box<dyn FnOnce(CoreDisplayList) -> Result<(), OutputError> + Send>;

/// Polymorphic native device state shared between `Device`, `DrawDevice`, `DisplayListDevice`,
/// `BBoxDevice`, and `DocumentWriter` page devices.
pub(crate) enum WasmDeviceKind {
    Draw {
        device: Option<Box<RasterDevice>>,
        target_pixmap: Arc<Mutex<CorePixmap>>,
    },
    DisplayList {
        builder: Option<DisplayListBuilder>,
        finished: Option<Arc<CoreDisplayList>>,
    },
    Bounds(BoundsDevice),
    WriterPage {
        builder: Option<DisplayListBuilder>,
        on_finish: Option<WriterFlushFn>,
    },
}

impl WasmDeviceKind {
    pub(crate) fn send_event(&mut self, event: &Event) -> WasmResult<()> {
        match self {
            Self::Draw { device, .. } => {
                let dev = device.as_deref_mut().ok_or_else(|| {
                    WasmError::InvalidArgument("DrawDevice already closed".into())
                })?;
                dev.event(event)?;
                Ok(())
            }
            Self::DisplayList { builder, .. } | Self::WriterPage { builder, .. } => {
                let b = builder.as_mut().ok_or_else(|| {
                    WasmError::InvalidArgument("recording device already closed".into())
                })?;
                b.push(event.clone());
                Ok(())
            }
            Self::Bounds(bounds) => {
                bounds.event(event)?;
                Ok(())
            }
        }
    }

    pub(crate) fn finish_device(&mut self) -> WasmResult<()> {
        match self {
            Self::Draw {
                device,
                target_pixmap,
            } => {
                if let Some(mut raster) = device.take() {
                    raster.finish()?;
                    let pixmap = (*raster).into_pixmap();
                    *target_pixmap.lock().expect("pixmap lock poisoned") = pixmap;
                }
            }
            Self::DisplayList { builder, finished } => {
                if let Some(b) = builder.take() {
                    *finished = Some(Arc::new(b.finish()));
                }
            }
            Self::WriterPage { builder, on_finish } => {
                if let Some(b) = builder.take() {
                    let list = b.finish();
                    if let Some(cb) = on_finish.take() {
                        cb(list)?;
                    }
                }
            }
            Self::Bounds(_) => {}
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ColorParams
// ---------------------------------------------------------------------------

/// ICC color management parameters (rendering intent, black-point compensation, overprint).
#[wasm_bindgen]
#[derive(Debug, Clone, Copy)]
pub struct ColorParams {
    inner: CoreColorParams,
}

#[wasm_bindgen]
impl ColorParams {
    /// Creates `ColorParams` from rendering intent (`0`=Perceptual, `1`=`RelativeColorimetric`,
    /// `2`=Saturation, `3`=`AbsoluteColorimetric`), black-point compensation, and overprint mode.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(rendering_intent: i32, black_point: bool, overprint: i32) -> Self {
        let intent = match rendering_intent {
            0 => RenderingIntent::Perceptual,
            2 => RenderingIntent::Saturation,
            3 => RenderingIntent::AbsoluteColorimetric,
            _ => RenderingIntent::RelativeColorimetric,
        };
        let bp = if black_point {
            BlackPoint::On
        } else {
            BlackPoint::Off
        };
        let op = match overprint {
            1 => Overprint::On,
            2 => Overprint::OnPreserveZero,
            _ => Overprint::Off,
        };
        Self {
            inner: CoreColorParams {
                intent,
                black_point: bp,
                overprint: op,
            },
        }
    }

    /// Returns the rendering intent code (`0..=3`).
    #[wasm_bindgen(js_name = renderingIntent)]
    #[must_use]
    pub fn rendering_intent(&self) -> i32 {
        match self.inner.intent {
            RenderingIntent::Perceptual => 0,
            RenderingIntent::RelativeColorimetric => 1,
            RenderingIntent::Saturation => 2,
            RenderingIntent::AbsoluteColorimetric => 3,
        }
    }

    /// Returns whether black-point compensation is enabled.
    #[wasm_bindgen(js_name = blackPoint)]
    #[must_use]
    pub fn black_point(&self) -> bool {
        matches!(self.inner.black_point, BlackPoint::On)
    }

    /// Returns the overprint mode (`0`=Off, `1`=On, `2`=`OnPreserveZero`).
    #[must_use]
    pub fn overprint(&self) -> i32 {
        match self.inner.overprint {
            Overprint::Off => 0,
            Overprint::On => 1,
            Overprint::OnPreserveZero => 2,
        }
    }
}

impl ColorParams {
    pub(crate) const fn inner(&self) -> CoreColorParams {
        self.inner
    }
}

// ---------------------------------------------------------------------------
// ColorSpace
// ---------------------------------------------------------------------------

/// Color space descriptor (`DeviceGray`, `DeviceRGB`, `DeviceBGR`, `DeviceCMYK`, or ICC-based).
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct ColorSpace {
    inner: CoreColorSpace,
}

#[wasm_bindgen]
impl ColorSpace {
    /// Returns `DeviceGray`.
    #[wasm_bindgen(js_name = deviceGray)]
    #[must_use]
    pub fn device_gray() -> Self {
        Self {
            inner: CoreColorSpace::device_gray(),
        }
    }

    /// Returns `DeviceRGB`.
    #[wasm_bindgen(js_name = deviceRGB)]
    #[must_use]
    pub fn device_rgb() -> Self {
        Self {
            inner: CoreColorSpace::device_rgb(),
        }
    }

    /// Returns `DeviceBGR`.
    #[wasm_bindgen(js_name = deviceBGR)]
    #[must_use]
    pub fn device_bgr() -> Self {
        Self {
            inner: CoreColorSpace::device_bgr(),
        }
    }

    /// Returns `DeviceCMYK`.
    #[wasm_bindgen(js_name = deviceCMYK)]
    #[must_use]
    pub fn device_cmyk() -> Self {
        Self {
            inner: CoreColorSpace::device_cmyk(),
        }
    }

    /// Creates an ICC-based `ColorSpace` from raw ICC profile bytes and component count.
    #[wasm_bindgen(js_name = fromIcc)]
    pub fn from_icc(profile: &[u8], components: usize) -> Result<Self, JsError> {
        Self::from_icc_inner(profile, components).map_err(to_js_error)
    }

    /// Returns the number of color components.
    #[wasm_bindgen(js_name = getNumberOfComponents)]
    #[must_use]
    pub fn number_of_components(&self) -> usize {
        self.inner.components()
    }

    /// Returns the color space family name.
    #[wasm_bindgen(js_name = getName)]
    #[must_use]
    pub fn name(&self) -> String {
        match self.inner.kind() {
            ColorSpaceKind::Gray => "DeviceGray",
            ColorSpaceKind::Rgb => "DeviceRGB",
            ColorSpaceKind::Bgr => "DeviceBGR",
            ColorSpaceKind::Cmyk => "DeviceCMYK",
            ColorSpaceKind::Lab => "Lab",
            ColorSpaceKind::CalGray => "CalGray",
            ColorSpaceKind::CalRgb => "CalRGB",
            ColorSpaceKind::Icc => "ICCBased",
            ColorSpaceKind::Indexed => "Indexed",
            ColorSpaceKind::Separation => "Separation",
            ColorSpaceKind::DeviceN => "DeviceN",
            _ => "Unknown",
        }
        .to_owned()
    }
}

impl ColorSpace {
    /// Pure-Rust ICC constructor testable on non-wasm hosts.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Color`] if the ICC profile is invalid.
    pub fn from_icc_inner(profile: &[u8], components: usize) -> WasmResult<Self> {
        Ok(Self {
            inner: CoreColorSpace::from_icc(profile, components)?,
        })
    }

    pub(crate) fn core_space(&self) -> CoreColorSpace {
        self.inner.clone()
    }
}

// ---------------------------------------------------------------------------
// Pixmap
// ---------------------------------------------------------------------------

/// Raster pixel buffer backed by [`rupdf_render::Pixmap`].
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct Pixmap {
    inner: Arc<Mutex<CorePixmap>>,
    rgba_cache: Vec<u8>,
}

#[wasm_bindgen]
impl Pixmap {
    /// Allocates a new `Pixmap` with origin `(x, y)`, dimensions `(w, h)`, color space, and alpha flag.
    #[wasm_bindgen(constructor)]
    pub fn new(
        color_space: &ColorSpace,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        alpha: bool,
    ) -> Result<Self, JsError> {
        Self::new_inner(&color_space.core_space(), x, y, w, h, alpha).map_err(to_js_error)
    }

    /// Clears the pixmap to paper white (`255`), gray `0..254`, or transparent (`< 0`).
    pub fn clear(&mut self, value: i32) {
        let mut guard = self.inner.lock().expect("pixmap lock poisoned");
        if value < 0 {
            guard.clear(Background::Transparent);
        } else if value >= 255 {
            guard.clear(Background::Paper);
        } else {
            let unit = (value as f32 / 255.0).clamp(0.0, 1.0);
            let channels = guard.channels();
            let mut fill = vec![unit; channels];
            if guard.has_alpha()
                && let Some(a) = fill.last_mut()
            {
                *a = 1.0;
            }
            guard.fill(&fill);
        }
        self.rgba_cache.clear();
    }

    /// Returns the left pixel origin `x`.
    #[wasm_bindgen(js_name = getX)]
    #[must_use]
    pub fn x(&self) -> i32 {
        self.inner.lock().expect("pixmap lock poisoned").area().x0
    }

    /// Returns the top pixel origin `y`.
    #[wasm_bindgen(js_name = getY)]
    #[must_use]
    pub fn y(&self) -> i32 {
        self.inner.lock().expect("pixmap lock poisoned").area().y0
    }

    /// Returns pixel width.
    #[wasm_bindgen(js_name = getWidth)]
    #[must_use]
    pub fn width(&self) -> u32 {
        self.inner.lock().expect("pixmap lock poisoned").width()
    }

    /// Returns pixel height.
    #[wasm_bindgen(js_name = getHeight)]
    #[must_use]
    pub fn height(&self) -> u32 {
        self.inner.lock().expect("pixmap lock poisoned").height()
    }

    /// Returns total channels per pixel (colorants + optional alpha).
    #[wasm_bindgen(js_name = getNumberOfComponents)]
    #[must_use]
    pub fn number_of_components(&self) -> usize {
        self.inner.lock().expect("pixmap lock poisoned").channels()
    }

    /// Returns whether this pixmap includes an alpha channel.
    #[wasm_bindgen(js_name = getAlpha)]
    #[must_use]
    pub fn alpha(&self) -> bool {
        self.inner.lock().expect("pixmap lock poisoned").has_alpha()
    }

    /// Returns row stride in bytes.
    #[wasm_bindgen(js_name = getStride)]
    #[must_use]
    pub fn stride(&self) -> usize {
        self.inner.lock().expect("pixmap lock poisoned").stride()
    }

    /// Returns `[x0, y0, x1, y1]` integer pixel bounds.
    #[wasm_bindgen(js_name = getBounds)]
    #[must_use]
    pub fn bounds(&self) -> Vec<i32> {
        let a = self.inner.lock().expect("pixmap lock poisoned").area();
        vec![a.x0, a.y0, a.x1, a.y1]
    }

    /// Returns contiguous 8-bit sample bytes in the pixmap's native color space (`Uint8Array`).
    #[wasm_bindgen(js_name = getPixels)]
    pub fn pixels(&self) -> Result<Vec<u8>, JsError> {
        self.pixels_inner().map_err(to_js_error)
    }

    /// Returns tightly packed 8-bit RGBA bytes (`R, G, B, A`) suitable for HTML `<canvas>` `ImageData`.
    #[wasm_bindgen(js_name = asRgbaBytes)]
    pub fn as_rgba_bytes(&self) -> Result<Vec<u8>, JsError> {
        self.rgba_bytes_inner().map_err(to_js_error)
    }

    /// Materializes the RGBA cache inside linear WASM memory and returns its byte offset so
    /// JavaScript can construct a zero-copy `Uint8Array(wasm.memory.buffer, ptr, len)` view.
    #[wasm_bindgen(js_name = prepareRgbaView)]
    pub fn prepare_rgba_view(&mut self) -> Result<usize, JsError> {
        self.rgba_cache = self.rgba_bytes_inner().map_err(to_js_error)?;
        Ok(self.rgba_cache.as_ptr() as usize)
    }

    /// Returns the byte length of the prepared linear-memory RGBA view.
    #[wasm_bindgen(js_name = rgbaViewLength)]
    #[must_use]
    pub fn rgba_view_length(&self) -> usize {
        self.rgba_cache.len()
    }

    /// Applies gamma correction in place.
    pub fn gamma(&mut self, gamma: f32) {
        self.inner
            .lock()
            .expect("pixmap lock poisoned")
            .gamma(gamma);
        self.rgba_cache.clear();
    }

    /// Inverts pixel colors in place.
    pub fn invert(&mut self) {
        self.inner.lock().expect("pixmap lock poisoned").invert();
        self.rgba_cache.clear();
    }

    /// Inverts luminance while preserving hue.
    #[wasm_bindgen(js_name = invertLuminance)]
    pub fn invert_luminance(&mut self) -> Result<(), JsError> {
        self.inner
            .lock()
            .expect("pixmap lock poisoned")
            .invert_luminance()
            .map_err(|e| to_js_error(e.into()))?;
        self.rgba_cache.clear();
        Ok(())
    }

    /// Tints black to `black_rgb` (`0xRRGGBB`) and white to `white_rgb`.
    pub fn tint(&mut self, black_rgb: u32, white_rgb: u32) -> Result<(), JsError> {
        let unpack = |bits: u32| {
            ColorRgba8::rgba(
                ((bits >> 16) & 0xFF) as u8,
                ((bits >> 8) & 0xFF) as u8,
                (bits & 0xFF) as u8,
                255,
            )
        };
        self.inner
            .lock()
            .expect("pixmap lock poisoned")
            .tint(unpack(black_rgb), unpack(white_rgb))
            .map_err(|e| to_js_error(e.into()))?;
        self.rgba_cache.clear();
        Ok(())
    }

    /// Sets DPI resolution `(xres, yres)`.
    #[wasm_bindgen(js_name = setResolution)]
    pub fn set_resolution(&mut self, xres: f32, yres: f32) {
        self.inner
            .lock()
            .expect("pixmap lock poisoned")
            .set_resolution((xres, yres));
    }

    /// Encodes the pixmap as PNG bytes (`Uint8Array`).
    #[wasm_bindgen(js_name = asPNG)]
    pub fn as_png(&self) -> Result<Vec<u8>, JsError> {
        self.as_png_inner().map_err(to_js_error)
    }

    /// Encodes the pixmap as JPEG bytes (`Uint8Array`) with quality `1..=100`.
    #[wasm_bindgen(js_name = asJPEG)]
    pub fn as_jpeg(&self, quality: u8) -> Result<Vec<u8>, JsError> {
        self.as_jpeg_inner(quality).map_err(to_js_error)
    }

    /// Encodes the pixmap as PAM (`P7`) bytes (`Uint8Array`).
    #[wasm_bindgen(js_name = asPAM)]
    pub fn as_pam(&self) -> Result<Vec<u8>, JsError> {
        self.as_pam_inner().map_err(to_js_error)
    }

    /// Encodes the pixmap as PNM (`P5` gray or `P6` RGB) bytes (`Uint8Array`).
    #[wasm_bindgen(js_name = asPNM)]
    pub fn as_pnm(&self) -> Result<Vec<u8>, JsError> {
        self.as_pnm_inner().map_err(to_js_error)
    }

    /// Clears the pixmap with an explicit 8-bit gray value (`0..=255`).
    #[wasm_bindgen(js_name = clearWithValue)]
    pub fn clear_with_value(&mut self, value: i32) {
        self.clear(value.clamp(0, 255));
    }

    /// Returns the `ColorSpace` of this pixmap.
    #[wasm_bindgen(js_name = getColorSpace)]
    #[must_use]
    pub fn color_space(&self) -> ColorSpace {
        let space = self
            .inner
            .lock()
            .expect("pixmap lock poisoned")
            .color_space()
            .clone();
        ColorSpace { inner: space }
    }

    /// Returns horizontal DPI resolution.
    #[wasm_bindgen(js_name = getXResolution)]
    #[must_use]
    pub fn x_resolution(&self) -> f32 {
        self.inner
            .lock()
            .expect("pixmap lock poisoned")
            .resolution()
            .0
    }

    /// Returns vertical DPI resolution.
    #[wasm_bindgen(js_name = getYResolution)]
    #[must_use]
    pub fn y_resolution(&self) -> f32 {
        self.inner
            .lock()
            .expect("pixmap lock poisoned")
            .resolution()
            .1
    }

    /// Returns `[xres, yres]` DPI resolution.
    #[wasm_bindgen(js_name = getResolution)]
    #[must_use]
    pub fn resolution(&self) -> Vec<f32> {
        let (rx, ry) = self
            .inner
            .lock()
            .expect("pixmap lock poisoned")
            .resolution();
        vec![rx, ry]
    }

    /// Reads one 8-bit sample at `(x, y)` (relative to `(0, 0)` of the pixmap) and `channel`.
    #[wasm_bindgen(js_name = getSample)]
    pub fn get_sample(&self, x: i32, y: i32, channel: usize) -> Result<u8, JsError> {
        self.get_sample_inner(x, y, channel).map_err(to_js_error)
    }

    /// Sets one 8-bit sample at `(x, y)` (relative to `(0, 0)` of the pixmap) and `channel`.
    #[wasm_bindgen(js_name = setSample)]
    pub fn set_sample(&mut self, x: i32, y: i32, channel: usize, value: u8) -> Result<(), JsError> {
        self.set_sample_inner(x, y, channel, value)
            .map_err(to_js_error)
    }

    /// Reads all 8-bit channel values of pixel `(x, y)` (relative to `(0, 0)` of the pixmap).
    #[wasm_bindgen(js_name = getPixel)]
    #[must_use]
    pub fn get_pixel(&self, x: i32, y: i32) -> Vec<u8> {
        self.get_pixel_inner(x, y)
    }

    /// Detects text-line skew up to 15 degrees and returns a straightened `Pixmap`.
    pub fn deskew(&self) -> Result<Self, JsError> {
        self.deskew_inner().map_err(to_js_error)
    }

    /// Detects a photographed page quad and perspective-rectifies it into a flat `Pixmap`, or
    /// returns `None` (`undefined` in JS) when no page quad is detected.
    pub fn autowarp(&self) -> Result<Option<Self>, JsError> {
        self.autowarp_inner().map_err(to_js_error)
    }

    /// Resamples this pixmap to `(dst_width, dst_height)` pixels.
    pub fn scale(&self, dst_width: u32, dst_height: u32) -> Result<Self, JsError> {
        self.scale_inner(dst_width, dst_height).map_err(to_js_error)
    }

    /// Shrinks this pixmap by averaging `2^shift x 2^shift` pixel blocks.
    pub fn subsample(&self, shift: u8) -> Result<Self, JsError> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        Ok(Self::from_core(
            guard.subsample(shift).map_err(|e| to_js_error(e.into()))?,
        ))
    }

    /// Crops this pixmap to integer rectangle `[x0, y0, x1, y1]`.
    pub fn crop(&self, x0: i32, y0: i32, x1: i32, y1: i32) -> Result<Self, JsError> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        Ok(Self::from_core(
            guard
                .crop(IntRect::new(x0, y0, x1, y1))
                .map_err(|e| to_js_error(e.into()))?,
        ))
    }

    /// Returns an opaque copy of this pixmap composited over white paper without alpha.
    #[wasm_bindgen(js_name = toOpaque)]
    pub fn to_opaque(&self) -> Result<Self, JsError> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        Ok(Self::from_core(
            guard.to_opaque().map_err(|e| to_js_error(e.into()))?,
        ))
    }

    /// Converts this pixmap to `color_space` with optional `alpha` channel.
    #[wasm_bindgen(js_name = convertToColorSpace)]
    pub fn convert_to_color_space(
        &self,
        color_space: &ColorSpace,
        alpha: bool,
    ) -> Result<Self, JsError> {
        self.convert_to_color_space_inner(color_space, alpha)
            .map_err(to_js_error)
    }
}

impl Pixmap {
    pub(crate) fn from_core(pixmap: CorePixmap) -> Self {
        Self {
            inner: Arc::new(Mutex::new(pixmap)),
            rgba_cache: Vec::new(),
        }
    }

    pub(crate) fn inner_arc(&self) -> Arc<Mutex<CorePixmap>> {
        Arc::clone(&self.inner)
    }

    /// Pure-Rust constructor testable on host targets.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if dimensions are non-positive or exceed memory limits.
    pub fn new_inner(
        space: &CoreColorSpace,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        alpha: bool,
    ) -> WasmResult<Self> {
        if w <= 0 || h <= 0 {
            return Err(WasmError::InvalidArgument(
                "pixmap width and height must be positive".into(),
            ));
        }
        let format = PixelFormat::new(space.clone()).with_alpha(if alpha {
            AlphaChannel::Premultiplied
        } else {
            AlphaChannel::None
        });
        let area = IntRect::new(x, y, x.saturating_add(w), y.saturating_add(h));
        let pix = CorePixmap::new(area, format, Limits::default().max_bitmap)?;
        Ok(Self::from_core(pix))
    }

    /// Extracts raw 8-bit sample bytes in the native color space.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Pixmap`] if depth conversion fails.
    pub fn pixels_inner(&self) -> WasmResult<Vec<u8>> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        pixmap_to_u8_bytes(&guard)
    }

    /// Extracts tightly packed 8-bit RGBA bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Pixmap`] if color conversion fails.
    pub fn rgba_bytes_inner(&self) -> WasmResult<Vec<u8>> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        pixmap_to_rgba8(&guard)
    }

    /// Encodes the pixmap as PNG bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if encoding fails.
    pub fn as_png_inner(&self) -> WasmResult<Vec<u8>> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        let img = pixmap_to_image_data(&guard)?;
        Ok(encode_png(&img)?)
    }

    /// Encodes the pixmap as JPEG bytes with quality `1..=100`.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if encoding fails.
    pub fn as_jpeg_inner(&self, quality: u8) -> WasmResult<Vec<u8>> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        let opaque = if guard.has_alpha() {
            guard.to_opaque()?
        } else {
            guard.clone()
        };
        let img = pixmap_to_image_data(&opaque)?;
        Ok(encode_jpeg(&img, quality.clamp(1, 100))?)
    }

    /// Encodes the pixmap as PAM (`P7`) bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if encoding fails.
    pub fn as_pam_inner(&self) -> WasmResult<Vec<u8>> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        let img = pixmap_to_image_data(&guard)?;
        Ok(encode_pam(&img)?)
    }

    /// Encodes the pixmap as PNM (`P5` or `P6`) bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if encoding fails.
    pub fn as_pnm_inner(&self) -> WasmResult<Vec<u8>> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        let base = if matches!(
            guard.color_space().kind(),
            ColorSpaceKind::Gray | ColorSpaceKind::Rgb
        ) {
            guard.clone()
        } else {
            guard.convert(&CoreColorSpace::device_rgb(), CoreColorParams::default())?
        };
        let opaque = if base.has_alpha() {
            base.to_opaque()?
        } else {
            base
        };
        let img = pixmap_to_image_data(&opaque)?;
        Ok(encode_pnm(&img)?)
    }

    /// Reads one 8-bit sample at `(x, y)` (0-based within width/height) and `channel`.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::InvalidArgument`] if `(x, y, channel)` is out of bounds.
    pub fn get_sample_inner(&self, x: i32, y: i32, channel: usize) -> WasmResult<u8> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        let area = guard.area();
        if x < 0 || y < 0 || (x as u32) >= guard.width() || (y as u32) >= guard.height() {
            return Err(WasmError::InvalidArgument(format!(
                "pixel ({x}, {y}) out of bounds ({}x{})",
                guard.width(),
                guard.height()
            )));
        }
        let channels = guard.channels();
        if channel >= channels {
            return Err(WasmError::InvalidArgument(format!(
                "channel {channel} out of range (channels={channels})"
            )));
        }
        let col = (x as usize) * channels + channel;
        let abs_y = area.y0 + y;
        if let Some(row) = guard.row_8(abs_y) {
            return Ok(row[col]);
        }
        if let Some(row) = guard.row_16(abs_y) {
            return Ok((row[col] >> 8) as u8);
        }
        Err(WasmError::InvalidArgument(
            "unable to read pixmap row".into(),
        ))
    }

    /// Mutates one 8-bit sample at `(x, y)` (0-based within width/height) and `channel`.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if `(x, y, channel)` is out of bounds.
    pub fn set_sample_inner(
        &mut self,
        x: i32,
        y: i32,
        channel: usize,
        value: u8,
    ) -> WasmResult<()> {
        let mut guard = self.inner.lock().expect("pixmap lock poisoned");
        if x < 0 || y < 0 || (x as u32) >= guard.width() || (y as u32) >= guard.height() {
            return Err(WasmError::InvalidArgument(format!(
                "pixel ({x}, {y}) out of bounds ({}x{})",
                guard.width(),
                guard.height()
            )));
        }
        let channels = guard.channels();
        if channel >= channels {
            return Err(WasmError::InvalidArgument(format!(
                "channel {channel} out of range (channels={channels})"
            )));
        }
        let eight = if guard.format().depth == Depth::Eight {
            guard.clone()
        } else {
            guard.to_depth(Depth::Eight)?
        };
        let area = eight.area();
        let format = eight.format().clone();
        let stride = eight.stride();
        let res = eight.resolution();
        let idx = (y as usize) * stride + (x as usize) * channels + channel;
        let Samples::Eight(mut buf) = eight.into_samples() else {
            return Err(WasmError::InvalidArgument("expected 8-bit samples".into()));
        };
        if let Some(slot) = buf.get_mut(idx) {
            *slot = value;
        }
        let mut updated = CorePixmap::from_samples(area, format, stride, Samples::Eight(buf))?;
        updated.set_resolution(res);
        *guard = updated;
        self.rgba_cache.clear();
        Ok(())
    }

    /// Reads all 8-bit channels of pixel `(x, y)` (0-based within width/height).
    #[must_use]
    pub fn get_pixel_inner(&self, x: i32, y: i32) -> Vec<u8> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        if x < 0 || y < 0 || (x as u32) >= guard.width() || (y as u32) >= guard.height() {
            return Vec::new();
        }
        let channels = guard.channels();
        let start = (x as usize) * channels;
        let abs_y = guard.area().y0 + y;
        if let Some(row) = guard.row_8(abs_y) {
            return row
                .get(start..start + channels)
                .unwrap_or_default()
                .to_vec();
        }
        if let Some(row) = guard.row_16(abs_y) {
            return row
                .get(start..start + channels)
                .unwrap_or_default()
                .iter()
                .map(|v| (v >> 8) as u8)
                .collect();
        }
        Vec::new()
    }

    /// Pure-Rust deskew helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if deskewing fails.
    pub fn deskew_inner(&self) -> WasmResult<Self> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        Ok(Self::from_core(render_deskew(&guard)?))
    }

    /// Pure-Rust autowarp helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if detection or perspective rectification fails.
    pub fn autowarp_inner(&self) -> WasmResult<Option<Self>> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        Ok(render_autowarp(&guard)?.map(Self::from_core))
    }

    /// Pure-Rust scaling helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if dimensions are zero or exceed memory limits.
    pub fn scale_inner(&self, dst_width: u32, dst_height: u32) -> WasmResult<Self> {
        if dst_width == 0 || dst_height == 0 {
            return Err(WasmError::InvalidArgument(
                "scaled pixmap width and height must be positive".into(),
            ));
        }
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        let a = guard.area();
        let quad = Quad {
            ul: Point::new(a.x0 as f32, a.y0 as f32),
            ur: Point::new(a.x1 as f32, a.y0 as f32),
            ll: Point::new(a.x0 as f32, a.y1 as f32),
            lr: Point::new(a.x1 as f32, a.y1 as f32),
        };
        Ok(Self::from_core(render_warp(
            &guard, &quad, dst_width, dst_height,
        )?))
    }

    /// Pure-Rust color-space conversion helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if conversion fails.
    pub fn convert_to_color_space_inner(
        &self,
        color_space: &ColorSpace,
        alpha: bool,
    ) -> WasmResult<Self> {
        let guard = self.inner.lock().expect("pixmap lock poisoned");
        let converted = guard.convert(&color_space.core_space(), CoreColorParams::default())?;
        if !alpha && converted.has_alpha() {
            return Ok(Self::from_core(converted.to_opaque()?));
        }
        if alpha && !converted.has_alpha() {
            let eight = if converted.format().depth == Depth::Eight {
                converted
            } else {
                converted.to_depth(Depth::Eight)?
            };
            let src_ch = eight.channels();
            let dst_ch = src_ch + 1;
            let w = eight.width() as usize;
            let h = eight.height() as usize;
            let mut out = Vec::with_capacity(w * h * dst_ch);
            for y in eight.area().y0..eight.area().y1 {
                if let Some(row) = eight.row_8(y) {
                    for px in row.chunks_exact(src_ch) {
                        out.extend_from_slice(px);
                        out.push(255);
                    }
                }
            }
            let fmt = eight
                .format()
                .clone()
                .with_alpha(AlphaChannel::Premultiplied);
            let mut with_alpha =
                CorePixmap::from_samples(eight.area(), fmt, w * dst_ch, Samples::Eight(out))?;
            with_alpha.set_resolution(eight.resolution());
            return Ok(Self::from_core(with_alpha));
        }
        Ok(Self::from_core(converted))
    }
}

// ---------------------------------------------------------------------------
// Font
// ---------------------------------------------------------------------------

/// Loaded font face (TTF, OTF, CFF, Type 1, WOFF, WOFF2, or Standard 14).
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct Font {
    inner: CoreFont,
}

#[wasm_bindgen]
impl Font {
    /// Loads a `Font` from in-memory font bytes and face index.
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: &[u8], index: u32) -> Result<Self, JsError> {
        Self::from_bytes_inner(bytes, index).map_err(to_js_error)
    }

    /// Looks up a built-in Standard 14 or system font by name.
    #[wasm_bindgen(js_name = fromName)]
    pub fn from_name(name: &str) -> Result<Self, JsError> {
        Self::from_name_inner(name).map_err(to_js_error)
    }

    /// Returns the PostScript/family font name.
    #[wasm_bindgen(js_name = getName)]
    #[must_use]
    pub fn name(&self) -> String {
        self.inner.name().to_owned()
    }

    /// Returns whether this font is bold.
    #[wasm_bindgen(js_name = isBold)]
    #[must_use]
    pub fn is_bold(&self) -> bool {
        self.inner.is_bold()
    }

    /// Returns whether this font is italic.
    #[wasm_bindgen(js_name = isItalic)]
    #[must_use]
    pub fn is_italic(&self) -> bool {
        self.inner.is_italic()
    }

    /// Returns whether this font has serifs.
    #[wasm_bindgen(js_name = isSerif)]
    #[must_use]
    pub fn is_serif(&self) -> bool {
        self.inner.is_serif()
    }

    /// Returns whether this font is monospace.
    #[wasm_bindgen(js_name = isMonospace)]
    #[must_use]
    pub fn is_monospace(&self) -> bool {
        self.inner.is_monospace()
    }

    /// Returns total glyph count.
    #[wasm_bindgen(js_name = getGlyphCount)]
    #[must_use]
    pub fn glyph_count(&self) -> u32 {
        self.inner.glyph_count()
    }

    /// Returns `[x0, y0, x1, y1]` font bounding box in em units.
    #[wasm_bindgen(js_name = getBBox)]
    #[must_use]
    pub fn bbox(&self) -> Vec<f32> {
        rect_to_array(self.inner.bbox()).to_vec()
    }

    /// Maps a Unicode code point to a glyph ID, or `-1` if missing.
    #[wasm_bindgen(js_name = encodeCharacter)]
    #[must_use]
    pub fn encode_character(&self, unicode: u32) -> i32 {
        char::from_u32(unicode)
            .and_then(|ch| self.inner.glyph_for_char(ch))
            .map_or(-1, |gid| i32::try_from(gid.0).unwrap_or(-1))
    }

    /// Returns advance width in em units for `glyph_id`.
    #[wasm_bindgen(js_name = advanceGlyph)]
    #[must_use]
    pub fn advance_glyph(&self, glyph_id: u32, vertical: bool) -> f32 {
        let mode = if vertical {
            WritingMode::Vertical
        } else {
            WritingMode::Horizontal
        };
        self.inner.advance(GlyphId(glyph_id), mode)
    }

    /// Measures the total horizontal advance of `text` at `font_size` points.
    #[wasm_bindgen(js_name = measureText)]
    #[must_use]
    pub fn measure_text(&self, text: &str, font_size: f32) -> f32 {
        let mut total = 0.0_f32;
        for ch in text.chars() {
            let adv = self
                .inner
                .glyph_for_char(ch)
                .map_or(0.5, |gid| self.inner.advance(gid, WritingMode::Horizontal));
            total += adv * font_size;
        }
        total
    }
}

impl Font {
    /// Pure-Rust font loader from bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Font`] if parsing fails.
    pub fn from_bytes_inner(bytes: &[u8], index: u32) -> WasmResult<Self> {
        Ok(Self {
            inner: CoreFont::from_bytes(Arc::from(bytes.to_vec()), index)?,
        })
    }

    /// Pure-Rust font lookup by Standard 14 / system name.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::InvalidArgument`] if no matching font is found.
    pub fn from_name_inner(name: &str) -> WasmResult<Self> {
        let lib = FontLibrary::bundled().with_system_fonts();
        let font = lib
            .standard14(name)
            .ok_or_else(|| WasmError::InvalidArgument(format!("font not found: {name}")))?;
        Ok(Self { inner: font })
    }

    pub(crate) fn core_font(&self) -> CoreFont {
        self.inner.clone()
    }
}

// ---------------------------------------------------------------------------
// Image & Shade
// ---------------------------------------------------------------------------

/// Drawable raster image decoded from encoded image bytes or a [`Pixmap`].
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct Image {
    inner: CoreImage,
}

#[wasm_bindgen]
impl Image {
    /// Decodes an `Image` from PNG, JPEG, WebP, TIFF, BMP, GIF, JP2, or JXL bytes.
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: &[u8]) -> Result<Self, JsError> {
        Self::from_bytes_inner(bytes).map_err(to_js_error)
    }

    /// Wraps an existing [`Pixmap`] as a drawable `Image`.
    #[wasm_bindgen(js_name = fromPixmap)]
    pub fn from_pixmap(pixmap: &Pixmap) -> Result<Self, JsError> {
        Self::from_pixmap_inner(pixmap).map_err(to_js_error)
    }

    /// Returns image width in pixels.
    #[wasm_bindgen(js_name = getWidth)]
    #[must_use]
    pub fn width(&self) -> u32 {
        self.inner.width()
    }

    /// Returns image height in pixels.
    #[wasm_bindgen(js_name = getHeight)]
    #[must_use]
    pub fn height(&self) -> u32 {
        self.inner.height()
    }

    /// Returns bits per sample component.
    #[wasm_bindgen(js_name = getBitsPerComponent)]
    #[must_use]
    pub fn bits_per_component(&self) -> u8 {
        self.inner.bits_per_component()
    }

    /// Decodes this image into a new [`Pixmap`].
    #[wasm_bindgen(js_name = toPixmap)]
    pub fn to_pixmap(&self) -> Result<Pixmap, JsError> {
        self.to_pixmap_inner().map_err(to_js_error)
    }

    /// Returns the number of color components in this image.
    #[wasm_bindgen(js_name = getNumberOfComponents)]
    #[must_use]
    pub fn number_of_components(&self) -> usize {
        self.inner
            .color_space()
            .map_or(1, CoreColorSpace::components)
    }

    /// Returns the `ColorSpace` of this image, defaulting to `DeviceGray` for stencil masks.
    #[wasm_bindgen(js_name = getColorSpace)]
    #[must_use]
    pub fn color_space(&self) -> ColorSpace {
        ColorSpace {
            inner: self
                .inner
                .color_space()
                .cloned()
                .unwrap_or_else(CoreColorSpace::device_gray),
        }
    }

    /// Returns whether this image is a stencil mask.
    #[wasm_bindgen(js_name = getMask)]
    #[must_use]
    pub fn is_mask(&self) -> bool {
        self.inner.color_space().is_none()
    }
}

impl Image {
    /// Pure-Rust decoder from encoded image bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if decoding fails.
    pub fn from_bytes_inner(bytes: &[u8]) -> WasmResult<Self> {
        let decoded = decode_image(bytes, &DecodeOptions::default())?;
        Ok(Self {
            inner: image_from_image_data(&decoded),
        })
    }

    /// Pure-Rust image creation from a [`Pixmap`].
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if sample conversion fails.
    pub fn from_pixmap_inner(pixmap: &Pixmap) -> WasmResult<Self> {
        let guard = pixmap.inner.lock().expect("pixmap lock poisoned");
        let data = pixmap_to_image_data(&guard)?;
        Ok(Self {
            inner: image_from_image_data(&data),
        })
    }

    /// Pure-Rust decode to [`Pixmap`].
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if rasterization fails.
    pub fn to_pixmap_inner(&self) -> WasmResult<Pixmap> {
        let req = ImageRequest {
            reduce: 0,
            limit: Limits::default().max_bitmap,
        };
        let raster = self
            .inner
            .decode(req, &CancelToken::new())
            .map_err(|e| WasmError::InvalidArgument(e.to_string()))?;
        let space = self
            .inner
            .color_space()
            .cloned()
            .unwrap_or_else(CoreColorSpace::device_gray);
        let alpha = if raster.has_alpha {
            AlphaChannel::Premultiplied
        } else {
            AlphaChannel::None
        };
        let format = PixelFormat::new(space).with_alpha(alpha);
        let stride = (raster.width as usize) * format.channels();
        let samples = match &raster.samples {
            RasterSamples::Eight(v) => Samples::Eight(v.clone()),
            RasterSamples::Sixteen(v) => Samples::Sixteen(v.clone()),
        };
        let area = IntRect::new(0, 0, raster.width as i32, raster.height as i32);
        let pix = CorePixmap::from_samples(area, format, stride, samples)?;
        Ok(Pixmap::from_core(pix))
    }

    pub(crate) fn core_image(&self) -> CoreImage {
        self.inner.clone()
    }
}

/// Smooth gradient shading backed by [`rupdf_display::Shading`].
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct Shade {
    inner: Arc<Shading>,
}

#[wasm_bindgen]
impl Shade {
    /// Creates an axial two-stop linear gradient between `(x0, y0)` and `(x1, y1)`.
    #[wasm_bindgen(js_name = createAxial)]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "matches WASM Shade.createAxial JS signature"
    )]
    pub fn create_axial(
        color_space: &ColorSpace,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        start_color: &[f32],
        end_color: &[f32],
        extend_start: bool,
        extend_end: bool,
    ) -> Self {
        let shade = Shading {
            space: color_space.core_space(),
            background: None,
            bbox: None,
            matrix: Matrix::IDENTITY,
            kind: ShadingKind::Axial {
                start: Point::new(x0, y0),
                end: Point::new(x1, y1),
                domain: [0.0, 1.0],
                extend_start,
                extend_end,
                color: Arc::new(LinearGradientFn {
                    start_color: start_color.to_vec(),
                    end_color: end_color.to_vec(),
                }),
            },
        };
        Self {
            inner: Arc::new(shade),
        }
    }

    /// Returns `[x0, y0, x1, y1]` bounds of the shading.
    #[wasm_bindgen(js_name = getBounds)]
    #[must_use]
    pub fn bounds(&self) -> Vec<f32> {
        rect_to_array(self.inner.bounds()).to_vec()
    }
}

impl Shade {
    pub(crate) fn core_shading(&self) -> Arc<Shading> {
        Arc::clone(&self.inner)
    }
}

// ---------------------------------------------------------------------------
// Path, StrokeState, Text
// ---------------------------------------------------------------------------

/// Mutable 2D vector path.
#[wasm_bindgen]
#[derive(Debug, Clone, Default)]
pub struct Path {
    inner: CorePath,
}

#[wasm_bindgen]
impl Path {
    /// Creates an empty vector path.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: CorePath::new(),
        }
    }

    /// Starts a new subpath at `(x, y)`.
    #[wasm_bindgen(js_name = moveTo)]
    pub fn move_to(&mut self, x: f32, y: f32) {
        self.inner.move_to(Point::new(x, y));
    }

    /// Appends a line segment to `(x, y)`.
    #[wasm_bindgen(js_name = lineTo)]
    pub fn line_to(&mut self, x: f32, y: f32) {
        self.inner.line_to(Point::new(x, y));
    }

    /// Appends a cubic Bezier segment.
    #[wasm_bindgen(js_name = curveTo)]
    pub fn curve_to(&mut self, cx1: f32, cy1: f32, cx2: f32, cy2: f32, ex: f32, ey: f32) {
        self.inner.curve_to(
            Point::new(cx1, cy1),
            Point::new(cx2, cy2),
            Point::new(ex, ey),
        );
    }

    /// Appends a quadratic Bezier segment.
    #[wasm_bindgen(js_name = quadTo)]
    pub fn quad_to(&mut self, cx: f32, cy: f32, ex: f32, ey: f32) {
        self.inner.quad_to(Point::new(cx, cy), Point::new(ex, ey));
    }

    /// Appends an axis-aligned rectangle `[x0, y0, x1, y1]`.
    pub fn rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) {
        self.inner.rect(Rect::new(x0, y0, x1, y1));
    }

    /// Closes the current subpath.
    #[wasm_bindgen(js_name = closePath)]
    pub fn close_path(&mut self) {
        self.inner.close();
    }

    /// Transforms this path in place by `[a, b, c, d, e, f]`.
    pub fn transform(&mut self, matrix: &[f32]) {
        self.inner = self.inner.transformed(matrix_from_slice(matrix));
    }

    /// Returns `[x0, y0, x1, y1]` bounds of the path.
    #[wasm_bindgen(js_name = getBounds)]
    #[must_use]
    pub fn bounds(&self) -> Vec<f32> {
        rect_to_array(self.inner.bounds()).to_vec()
    }

    /// Returns `[x0, y0, x1, y1]` stroked bounds using `stroke`.
    #[wasm_bindgen(js_name = getStrokedBounds)]
    #[must_use]
    pub fn stroked_bounds(&self, stroke: &StrokeState) -> Vec<f32> {
        let reach = stroke.inner.reach();
        rect_to_array(self.inner.bounds().inset(-reach, -reach)).to_vec()
    }

    /// Serializes all path segments as JSON (`[{op:"M"|"L"|"C"|"Z", coords:[...]}]`).
    #[wasm_bindgen(js_name = segmentsJson)]
    pub fn segments_json(&self) -> Result<String, JsError> {
        self.segments_json_inner().map_err(to_js_error)
    }
}

impl Path {
    /// Serializes path segments as JSON (host-testable).
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Json`] if serialization fails.
    pub fn segments_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct SegDto {
            op: &'static str,
            coords: Vec<f32>,
        }
        let segs: Vec<SegDto> = self
            .inner
            .segments()
            .iter()
            .map(|seg| match *seg {
                PathSegment::MoveTo(p) => SegDto {
                    op: "M",
                    coords: vec![p.x, p.y],
                },
                PathSegment::LineTo(p) => SegDto {
                    op: "L",
                    coords: vec![p.x, p.y],
                },
                PathSegment::CurveTo(p1, p2, p3) => SegDto {
                    op: "C",
                    coords: vec![p1.x, p1.y, p2.x, p2.y, p3.x, p3.y],
                },
                PathSegment::Close => SegDto {
                    op: "Z",
                    coords: Vec::new(),
                },
            })
            .collect();
        Ok(serde_json::to_string(&segs)?)
    }

    pub(crate) fn core_path(&self) -> CorePath {
        self.inner.clone()
    }
}

/// Stroke style parameters for stroking paths.
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct StrokeState {
    inner: Arc<StrokeStyle>,
}

#[wasm_bindgen]
impl StrokeState {
    /// Creates a `StrokeState` (`cap`: `0`=Butt, `1`=Round, `2`=Square, `3`=Triangle;
    /// `join`: `0`=Miter, `1`=Round, `2`=Bevel, `3`=`MiterClip`).
    #[wasm_bindgen(constructor)]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "matches WASM StrokeState JS constructor signature"
    )]
    pub fn new(
        start_cap: i32,
        dash_cap: i32,
        end_cap: i32,
        line_join: i32,
        line_width: f32,
        miter_limit: f32,
        dash_phase: f32,
        dashes: &[f32],
    ) -> Self {
        let cap = |c: i32| match c {
            1 => LineCap::Round,
            2 => LineCap::Square,
            3 => LineCap::Triangle,
            _ => LineCap::Butt,
        };
        let join = match line_join {
            1 => LineJoin::Round,
            2 => LineJoin::Bevel,
            3 => LineJoin::MiterClip,
            _ => LineJoin::Miter,
        };
        Self {
            inner: Arc::new(StrokeStyle {
                width: line_width,
                start_cap: cap(start_cap),
                dash_cap: cap(dash_cap),
                end_cap: cap(end_cap),
                join,
                miter_limit,
                dash_phase,
                dashes: Arc::from(dashes.to_vec()),
                adjust: false,
            }),
        }
    }

    /// Returns line width in points.
    #[wasm_bindgen(js_name = getLineWidth)]
    #[must_use]
    pub fn line_width(&self) -> f32 {
        self.inner.width
    }

    /// Returns start line-cap code (`0`=Butt, `1`=Round, `2`=Square, `3`=Triangle).
    #[wasm_bindgen(js_name = getStartCap)]
    #[must_use]
    pub fn start_cap(&self) -> i32 {
        line_cap_to_code(self.inner.start_cap)
    }

    /// Returns dash line-cap code (`0`=Butt, `1`=Round, `2`=Square, `3`=Triangle).
    #[wasm_bindgen(js_name = getDashCap)]
    #[must_use]
    pub fn dash_cap(&self) -> i32 {
        line_cap_to_code(self.inner.dash_cap)
    }

    /// Returns end line-cap code (`0`=Butt, `1`=Round, `2`=Square, `3`=Triangle).
    #[wasm_bindgen(js_name = getEndCap)]
    #[must_use]
    pub fn end_cap(&self) -> i32 {
        line_cap_to_code(self.inner.end_cap)
    }

    /// Returns line-join code (`0`=Miter, `1`=Round, `2`=Bevel, `3`=`MiterClip`).
    #[wasm_bindgen(js_name = getLineJoin)]
    #[must_use]
    pub fn line_join(&self) -> i32 {
        match self.inner.join {
            LineJoin::Miter => 0,
            LineJoin::Round => 1,
            LineJoin::Bevel => 2,
            LineJoin::MiterClip => 3,
        }
    }

    /// Returns miter limit.
    #[wasm_bindgen(js_name = getMiterLimit)]
    #[must_use]
    pub fn miter_limit(&self) -> f32 {
        self.inner.miter_limit
    }

    /// Returns dash phase offset in points.
    #[wasm_bindgen(js_name = getDashPhase)]
    #[must_use]
    pub fn dash_phase(&self) -> f32 {
        self.inner.dash_phase
    }

    /// Returns dash array pattern.
    #[wasm_bindgen(js_name = getDashes)]
    #[must_use]
    pub fn dashes(&self) -> Vec<f32> {
        self.inner.dashes.to_vec()
    }
}

impl StrokeState {
    pub(crate) fn core_style(&self) -> Arc<StrokeStyle> {
        Arc::clone(&self.inner)
    }
}

/// Positioned glyph runs ready to paint on a [`Device`].
#[wasm_bindgen]
#[derive(Debug, Clone, Default)]
pub struct Text {
    inner: CoreText,
}

#[wasm_bindgen]
impl Text {
    /// Creates an empty `Text` object.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: CoreText::default(),
        }
    }

    /// Appends a shaped string using `font` and text matrix `[a, b, c, d, e, f]`.
    #[wasm_bindgen(js_name = showString)]
    pub fn show_string(&mut self, font: &Font, matrix: &[f32], content: &str, vertical: bool) {
        let m = matrix_from_slice(matrix);
        let core_font = font.core_font();
        let mode = if vertical {
            WritingMode::Vertical
        } else {
            WritingMode::Horizontal
        };
        let glyph_mat = Matrix::new(m.a, m.b, m.c, m.d, 0.0, 0.0);
        let mut span = TextSpan::new(TextFont::Font(core_font.clone()), glyph_mat, mode);
        let mut x = m.e;
        let y = m.f;
        for ch in content.chars() {
            let gid = core_font.glyph_for_char(ch);
            let adv = gid.map_or(0.5, |g| core_font.advance(g, mode));
            let mut buf = [0_u8; 4];
            let slice = ch.encode_utf8(&mut buf);
            span.push(gid, Point::new(x, y), adv, u32::from(ch), slice);
            x += adv * m.a;
        }
        self.inner.spans.push(span);
    }

    /// Returns `[x0, y0, x1, y1]` bounds of all glyph runs.
    #[wasm_bindgen(js_name = getBounds)]
    #[must_use]
    pub fn bounds(&self) -> Vec<f32> {
        rect_to_array(self.inner.bounds()).to_vec()
    }

    /// Serializes positioned glyphs as JSON for JS/TS walking.
    #[wasm_bindgen(js_name = walkJson)]
    pub fn walk_json(&self) -> Result<String, JsError> {
        self.walk_json_inner().map_err(to_js_error)
    }
}

impl Text {
    /// Pure-Rust glyph walker serialization.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Json`] on serialization error.
    pub fn walk_json_inner(&self) -> WasmResult<String> {
        #[derive(Serialize)]
        struct GlyphDto {
            font_name: String,
            matrix: [f32; 6],
            glyph: i32,
            unicode: u32,
            wmode: i32,
        }
        let mut out = Vec::new();
        for span in &self.inner.spans {
            let font_name = span.font.name().to_owned();
            let wmode = i32::from(span.writing_mode == WritingMode::Vertical);
            for g in &span.glyphs {
                let m = span.glyph_matrix(g);
                out.push(GlyphDto {
                    font_name: font_name.clone(),
                    matrix: [m.a, m.b, m.c, m.d, m.e, m.f],
                    glyph: g.id.map_or(-1, |id| i32::try_from(id.0).unwrap_or(-1)),
                    unicode: g.code,
                    wmode,
                });
            }
        }
        Ok(serde_json::to_string(&out)?)
    }

    pub(crate) fn core_text(&self) -> CoreText {
        self.inner.clone()
    }
}

// ---------------------------------------------------------------------------
// Device, DrawDevice, DisplayListDevice, BBoxDevice
// ---------------------------------------------------------------------------

/// Polymorphic drawing sink accepting graphics operations, page replays, and story draws.
#[wasm_bindgen]
#[derive(Clone)]
pub struct Device {
    inner: Arc<Mutex<WasmDeviceKind>>,
}

#[wasm_bindgen]
impl Device {
    /// Fills a vector `path`.
    #[wasm_bindgen(js_name = fillPath)]
    pub fn fill_path(
        &self,
        path: &Path,
        even_odd: bool,
        ctm: &[f32],
        color_space: &ColorSpace,
        color: &[f32],
        alpha: f32,
    ) -> Result<(), JsError> {
        let paint = Paint::new(color_space.core_space(), color.to_vec()).with_alpha(alpha);
        let event = Event::FillPath {
            path: Arc::new(path.core_path()),
            rule: if even_odd {
                FillRule::EvenOdd
            } else {
                FillRule::NonZero
            },
            transform: matrix_from_slice(ctm),
            paint,
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Strokes a vector `path`.
    #[wasm_bindgen(js_name = strokePath)]
    pub fn stroke_path(
        &self,
        path: &Path,
        stroke: &StrokeState,
        ctm: &[f32],
        color_space: &ColorSpace,
        color: &[f32],
        alpha: f32,
    ) -> Result<(), JsError> {
        let paint = Paint::new(color_space.core_space(), color.to_vec()).with_alpha(alpha);
        let event = Event::StrokePath {
            path: Arc::new(path.core_path()),
            style: stroke.core_style(),
            transform: matrix_from_slice(ctm),
            paint,
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Fills positioned `text`.
    #[wasm_bindgen(js_name = fillText)]
    pub fn fill_text(
        &self,
        text: &Text,
        ctm: &[f32],
        color_space: &ColorSpace,
        color: &[f32],
        alpha: f32,
    ) -> Result<(), JsError> {
        let paint = Paint::new(color_space.core_space(), color.to_vec()).with_alpha(alpha);
        let event = Event::FillText {
            text: Arc::new(text.core_text()),
            transform: matrix_from_slice(ctm),
            paint,
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Draws an `Image`.
    #[wasm_bindgen(js_name = fillImage)]
    pub fn fill_image(
        &self,
        image: &Image,
        ctm: &[f32],
        alpha: f32,
        color_params: &ColorParams,
    ) -> Result<(), JsError> {
        let event = Event::FillImage {
            image: image.core_image(),
            transform: matrix_from_slice(ctm),
            alpha,
            params: color_params.inner(),
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Paints a smooth `Shade`.
    #[wasm_bindgen(js_name = fillShade)]
    pub fn fill_shade(
        &self,
        shade: &Shade,
        ctm: &[f32],
        alpha: f32,
        color_params: &ColorParams,
    ) -> Result<(), JsError> {
        let event = Event::FillShading {
            shading: shade.core_shading(),
            transform: matrix_from_slice(ctm),
            alpha,
            params: color_params.inner(),
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Pops the top clipping region.
    #[wasm_bindgen(js_name = popClip)]
    pub fn pop_clip(&self) -> Result<(), JsError> {
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&Event::PopClip)
            .map_err(to_js_error)
    }

    /// Begins a transparency group.
    #[wasm_bindgen(js_name = beginGroup)]
    pub fn begin_group(
        &self,
        area: &[f32],
        isolated: bool,
        knockout: bool,
        blend_mode: i32,
        alpha: f32,
    ) -> Result<(), JsError> {
        let event = Event::BeginGroup(Arc::new(Group {
            area: rect_from_slice(area),
            transform: Matrix::IDENTITY,
            space: None,
            isolated,
            knockout,
            blend_mode: blend_mode_from_code(blend_mode),
            alpha,
        }));
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Ends the current transparency group.
    #[wasm_bindgen(js_name = endGroup)]
    pub fn end_group(&self) -> Result<(), JsError> {
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&Event::EndGroup)
            .map_err(to_js_error)
    }

    /// Pushes a path clipping region onto the clip stack (balanced by [`Self::pop_clip`]).
    #[wasm_bindgen(js_name = clipPath)]
    pub fn clip_path(&self, path: &Path, even_odd: bool, ctm: &[f32]) -> Result<(), JsError> {
        let event = Event::ClipPath {
            path: Arc::new(path.core_path()),
            rule: if even_odd {
                FillRule::EvenOdd
            } else {
                FillRule::NonZero
            },
            transform: matrix_from_slice(ctm),
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Pushes a stroked-path clipping region onto the clip stack (balanced by [`Self::pop_clip`]).
    #[wasm_bindgen(js_name = clipStrokePath)]
    pub fn clip_stroke_path(
        &self,
        path: &Path,
        stroke: &StrokeState,
        ctm: &[f32],
    ) -> Result<(), JsError> {
        let event = Event::ClipStrokePath {
            path: Arc::new(path.core_path()),
            style: stroke.core_style(),
            transform: matrix_from_slice(ctm),
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Strokes positioned glyph outlines.
    #[wasm_bindgen(js_name = strokeText)]
    pub fn stroke_text(
        &self,
        text: &Text,
        stroke: &StrokeState,
        ctm: &[f32],
        color_space: &ColorSpace,
        color: &[f32],
        alpha: f32,
    ) -> Result<(), JsError> {
        let paint = Paint::new(color_space.core_space(), color.to_vec()).with_alpha(alpha);
        let event = Event::StrokeText {
            text: Arc::new(text.core_text()),
            style: stroke.core_style(),
            transform: matrix_from_slice(ctm),
            paint,
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Clips to filled glyph outlines (balanced by [`Self::pop_clip`]).
    #[wasm_bindgen(js_name = clipText)]
    pub fn clip_text(&self, text: &Text, ctm: &[f32]) -> Result<(), JsError> {
        let event = Event::ClipText {
            text: Arc::new(text.core_text()),
            transform: matrix_from_slice(ctm),
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Clips to stroked glyph outlines (balanced by [`Self::pop_clip`]).
    #[wasm_bindgen(js_name = clipStrokeText)]
    pub fn clip_stroke_text(
        &self,
        text: &Text,
        stroke: &StrokeState,
        ctm: &[f32],
    ) -> Result<(), JsError> {
        let event = Event::ClipStrokeText {
            text: Arc::new(text.core_text()),
            style: stroke.core_style(),
            transform: matrix_from_slice(ctm),
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Emits invisible searchable text (`Tr = 3`).
    #[wasm_bindgen(js_name = ignoreText)]
    pub fn ignore_text(&self, text: &Text, ctm: &[f32]) -> Result<(), JsError> {
        let event = Event::IgnoreText {
            text: Arc::new(text.core_text()),
            transform: matrix_from_slice(ctm),
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Paints a solid color through an image mask / stencil.
    #[wasm_bindgen(js_name = fillImageMask)]
    pub fn fill_image_mask(
        &self,
        image: &Image,
        ctm: &[f32],
        color_space: &ColorSpace,
        color: &[f32],
        alpha: f32,
    ) -> Result<(), JsError> {
        let paint = Paint::new(color_space.core_space(), color.to_vec()).with_alpha(alpha);
        let event = Event::FillStencil {
            image: image.core_image(),
            transform: matrix_from_slice(ctm),
            paint,
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Clips to an image mask / stencil (balanced by [`Self::pop_clip`]).
    #[wasm_bindgen(js_name = clipImageMask)]
    pub fn clip_image_mask(&self, image: &Image, ctm: &[f32]) -> Result<(), JsError> {
        let event = Event::ClipStencil {
            image: image.core_image(),
            transform: matrix_from_slice(ctm),
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Begins recording a soft mask (finished by [`Self::end_mask`] and popped by [`Self::pop_clip`]).
    #[wasm_bindgen(js_name = beginMask)]
    pub fn begin_mask(
        &self,
        area: &[f32],
        luminosity: bool,
        color_space: Option<ColorSpace>,
        background: &[f32],
    ) -> Result<(), JsError> {
        let kind = if luminosity {
            let backdrop = color_space.map(|cs| Backdrop {
                space: cs.core_space(),
                components: Arc::from(background.to_vec()),
            });
            MaskKind::Luminosity(backdrop)
        } else {
            MaskKind::Alpha
        };
        let event = Event::BeginMask(Arc::new(Mask {
            area: rect_from_slice(area),
            transform: Matrix::IDENTITY,
            kind,
            transfer: None,
        }));
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Finishes recording the soft mask and activates it as a clip.
    #[wasm_bindgen(js_name = endMask)]
    pub fn end_mask(&self) -> Result<(), JsError> {
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&Event::EndMask)
            .map_err(to_js_error)
    }

    /// Begins recording a repeating tiling pattern cell.
    #[wasm_bindgen(js_name = beginTile)]
    #[expect(
        clippy::too_many_arguments,
        reason = "matches WASM Device.beginTile JS signature"
    )]
    pub fn begin_tile(
        &self,
        view: &[f32],
        bbox: &[f32],
        xstep: f32,
        ystep: f32,
        ctm: &[f32],
        id: u32,
    ) -> Result<(), JsError> {
        let event = Event::BeginTile(Arc::new(Tile {
            area: rect_from_slice(view),
            cell: rect_from_slice(bbox),
            x_step: xstep,
            y_step: ystep,
            transform: matrix_from_slice(ctm),
            id: u64::from(id),
        }));
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Finishes and tiles the active pattern cell.
    #[wasm_bindgen(js_name = endTile)]
    pub fn end_tile(&self) -> Result<(), JsError> {
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&Event::EndTile)
            .map_err(to_js_error)
    }

    /// Begins an optional-content layer span.
    #[wasm_bindgen(js_name = beginLayer)]
    pub fn begin_layer(&self, name: &str) -> Result<(), JsError> {
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&Event::BeginLayer(Arc::from(name)))
            .map_err(to_js_error)
    }

    /// Ends the most recent optional-content layer span.
    #[wasm_bindgen(js_name = endLayer)]
    pub fn end_layer(&self) -> Result<(), JsError> {
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&Event::EndLayer)
            .map_err(to_js_error)
    }

    /// Begins a tagged structure element (`standard` role name, `raw` tag name, sibling `index`).
    #[wasm_bindgen(js_name = beginStructure)]
    pub fn begin_structure(&self, standard: &str, raw: &str, index: u32) -> Result<(), JsError> {
        let role = StructureRole::from_name(standard).or_else(|| StructureRole::from_name(raw));
        let tag_name = if raw.is_empty() { standard } else { raw };
        let event = Event::BeginStructure {
            role,
            name: Arc::from(tag_name),
            index,
        };
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&event)
            .map_err(to_js_error)
    }

    /// Ends the most recent tagged structure element.
    #[wasm_bindgen(js_name = endStructure)]
    pub fn end_structure(&self) -> Result<(), JsError> {
        self.inner
            .lock()
            .expect("device lock poisoned")
            .send_event(&Event::EndStructure)
            .map_err(to_js_error)
    }

    /// Flushes and finalizes this device.
    pub fn close(&self) -> Result<(), JsError> {
        self.close_inner().map_err(to_js_error)
    }
}

impl Device {
    pub(crate) fn from_kind(kind: Arc<Mutex<WasmDeviceKind>>) -> Self {
        Self { inner: kind }
    }

    pub(crate) fn kind_arc(&self) -> Arc<Mutex<WasmDeviceKind>> {
        Arc::clone(&self.inner)
    }

    /// Pure-Rust device flush.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if flushing fails.
    pub fn close_inner(&self) -> WasmResult<()> {
        self.inner
            .lock()
            .expect("device lock poisoned")
            .finish_device()
    }
}

/// Software rasterizer device writing into a target [`Pixmap`].
#[wasm_bindgen]
pub struct DrawDevice {
    inner: Arc<Mutex<WasmDeviceKind>>,
}

#[wasm_bindgen]
impl DrawDevice {
    /// Creates a `DrawDevice` targeting `pixmap`.
    #[wasm_bindgen(constructor)]
    pub fn new(pixmap: &Pixmap) -> Result<Self, JsError> {
        Self::new_inner(pixmap).map_err(to_js_error)
    }

    /// Returns a [`Device`] view for passing to `Page.run`, `DisplayList.run`, or `Story.draw`.
    #[wasm_bindgen(js_name = asDevice)]
    #[must_use]
    pub fn as_device(&self) -> Device {
        Device::from_kind(Arc::clone(&self.inner))
    }

    /// Flushes rendered pixels back into the target [`Pixmap`].
    pub fn close(&self) -> Result<(), JsError> {
        self.as_device().close()
    }
}

impl DrawDevice {
    /// Pure-Rust constructor testable on host targets.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Render`] if raster device creation fails.
    pub fn new_inner(pixmap: &Pixmap) -> WasmResult<Self> {
        let target = pixmap.inner_arc();
        let snapshot = target.lock().expect("pixmap lock poisoned").clone();
        let raster = RasterDevice::new(snapshot, RenderOptions::default())?;
        Ok(Self {
            inner: Arc::new(Mutex::new(WasmDeviceKind::Draw {
                device: Some(Box::new(raster)),
                target_pixmap: target,
            })),
        })
    }
}

/// Recording device capturing drawing events into a [`DisplayList`].
#[wasm_bindgen]
pub struct DisplayListDevice {
    inner: Arc<Mutex<WasmDeviceKind>>,
}

#[wasm_bindgen]
impl DisplayListDevice {
    /// Creates a `DisplayListDevice` with optional bounds `[x0, y0, x1, y1]`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(bounds: &[f32]) -> Self {
        let rect = if bounds.len() >= 4 {
            rect_from_slice(bounds)
        } else {
            Rect::INFINITE
        };
        Self {
            inner: Arc::new(Mutex::new(WasmDeviceKind::DisplayList {
                builder: Some(CoreDisplayList::builder(rect)),
                finished: None,
            })),
        }
    }

    /// Returns a [`Device`] view for passing to `Page.run`, `DisplayList.run`, or `Story.draw`.
    #[wasm_bindgen(js_name = asDevice)]
    #[must_use]
    pub fn as_device(&self) -> Device {
        Device::from_kind(Arc::clone(&self.inner))
    }

    /// Finishes recording and returns the resulting [`DisplayList`].
    pub fn finish(&self) -> DisplayList {
        let mut guard = self.inner.lock().expect("device lock poisoned");
        let arc = match &mut *guard {
            WasmDeviceKind::DisplayList { builder, finished } => {
                if let Some(b) = builder.take() {
                    let built = Arc::new(b.finish());
                    *finished = Some(Arc::clone(&built));
                    built
                } else if let Some(existing) = finished.as_ref() {
                    Arc::clone(existing)
                } else {
                    Arc::new(CoreDisplayList::builder(Rect::INVALID).finish())
                }
            }
            _ => Arc::new(CoreDisplayList::builder(Rect::INVALID).finish()),
        };
        DisplayList::from_arc(arc)
    }
}

/// Bounding-box measurement device computing the tight painted rectangle.
#[wasm_bindgen]
pub struct BBoxDevice {
    inner: Arc<Mutex<WasmDeviceKind>>,
}

#[wasm_bindgen]
impl BBoxDevice {
    /// Creates a new `BBoxDevice`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(WasmDeviceKind::Bounds(BoundsDevice::new()))),
        }
    }

    /// Returns a [`Device`] view for passing to `Page.run` or `DisplayList.run`.
    #[wasm_bindgen(js_name = asDevice)]
    #[must_use]
    pub fn as_device(&self) -> Device {
        Device::from_kind(Arc::clone(&self.inner))
    }

    /// Returns `[x0, y0, x1, y1]` accumulated bounding box.
    #[wasm_bindgen(js_name = getRect)]
    #[must_use]
    pub fn rect(&self) -> Vec<f32> {
        let guard = self.inner.lock().expect("device lock poisoned");
        match &*guard {
            WasmDeviceKind::Bounds(b) => {
                let area = b.area();
                if area.is_valid() {
                    rect_to_array(area).to_vec()
                } else {
                    vec![0.0, 0.0, 0.0, 0.0]
                }
            }
            _ => vec![0.0, 0.0, 0.0, 0.0],
        }
    }
}

impl Default for BBoxDevice {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn writer_page_device(
    bounds: Rect,
    writer: Arc<Mutex<Option<Box<dyn CoreDocumentWriter>>>>,
) -> Device {
    let on_finish: WriterFlushFn = Box::new(move |list| {
        let mut guard = writer.lock().expect("writer lock poisoned");
        if let Some(w) = guard.as_mut() {
            w.add_page_with(&list, &PageExtras::default())?;
        }
        Ok(())
    });
    Device::from_kind(Arc::new(Mutex::new(WasmDeviceKind::WriterPage {
        builder: Some(CoreDisplayList::builder(bounds)),
        on_finish: Some(on_finish),
    })))
}

const fn line_cap_to_code(cap: LineCap) -> i32 {
    match cap {
        LineCap::Butt => 0,
        LineCap::Round => 1,
        LineCap::Square => 2,
        LineCap::Triangle => 3,
    }
}

fn blend_mode_from_code(code: i32) -> BlendMode {
    match code {
        1 => BlendMode::Multiply,
        2 => BlendMode::Screen,
        3 => BlendMode::Overlay,
        4 => BlendMode::Darken,
        5 => BlendMode::Lighten,
        6 => BlendMode::ColorDodge,
        7 => BlendMode::ColorBurn,
        8 => BlendMode::HardLight,
        9 => BlendMode::SoftLight,
        10 => BlendMode::Difference,
        11 => BlendMode::Exclusion,
        12 => BlendMode::Hue,
        13 => BlendMode::Saturation,
        14 => BlendMode::Color,
        15 => BlendMode::Luminosity,
        _ => BlendMode::Normal,
    }
}

pub(crate) fn pixmap_to_u8_bytes(pixmap: &CorePixmap) -> WasmResult<Vec<u8>> {
    let owned;
    let src = match pixmap.samples() {
        Samples::Eight(_) => pixmap,
        Samples::Sixteen(_) => {
            owned = pixmap.to_depth(Depth::Eight)?;
            &owned
        }
    };
    let row_len = (src.width() as usize) * src.channels();
    let mut out = Vec::with_capacity(row_len * src.height() as usize);
    for y in src.area().y0..src.area().y1 {
        if let Some(row) = src.row_8(y) {
            out.extend_from_slice(row);
        }
    }
    Ok(out)
}

pub(crate) fn pixmap_to_rgba8(pixmap: &CorePixmap) -> WasmResult<Vec<u8>> {
    let rgb_pix = if pixmap.color_space().kind() == ColorSpaceKind::Rgb
        && pixmap.format().depth == Depth::Eight
        && pixmap.format().spots.is_empty()
    {
        pixmap.clone()
    } else {
        pixmap
            .to_depth(Depth::Eight)?
            .convert(&CoreColorSpace::device_rgb(), CoreColorParams::default())?
    };
    let w = rgb_pix.width() as usize;
    let h = rgb_pix.height() as usize;
    let channels = rgb_pix.channels();
    let has_alpha = rgb_pix.has_alpha();
    let mut out = Vec::with_capacity(w * h * 4);
    for y in rgb_pix.area().y0..rgb_pix.area().y1 {
        let Some(row) = rgb_pix.row_8(y) else {
            continue;
        };
        for px in row.chunks_exact(channels) {
            let (r, g, b) = (px[0], px[1], px[2]);
            let a = if has_alpha { px[channels - 1] } else { 255 };
            out.extend_from_slice(&[r, g, b, a]);
        }
    }
    Ok(out)
}

pub(crate) fn pixmap_to_image_data(pixmap: &CorePixmap) -> WasmResult<ImageData> {
    let owned;
    let src = match pixmap.samples() {
        Samples::Eight(_) => pixmap,
        Samples::Sixteen(_) => {
            owned = pixmap.to_depth(Depth::Eight)?;
            &owned
        }
    };
    let model = match src.color_space().kind() {
        ColorSpaceKind::Gray => SampleModel::Gray,
        ColorSpaceKind::Rgb => SampleModel::Rgb,
        ColorSpaceKind::Cmyk => SampleModel::Cmyk,
        _ => {
            let converted =
                src.convert(&CoreColorSpace::device_rgb(), CoreColorParams::default())?;
            return pixmap_to_image_data(&converted);
        }
    };
    let data = pixmap_to_u8_bytes(src)?;
    let stride = (src.width() as usize) * src.channels();
    Ok(ImageData {
        width: src.width(),
        height: src.height(),
        bits_per_component: 8,
        model,
        alpha: if src.has_alpha() {
            AlphaMode::Premultiplied
        } else {
            AlphaMode::None
        },
        stride,
        data,
        icc: None,
        dpi: Some(src.resolution()),
        orientation: 1,
    })
}

fn image_from_image_data(data: &ImageData) -> CoreImage {
    let (space, components) = match &data.model {
        SampleModel::Gray => (CoreColorSpace::device_gray(), 1_u8),
        SampleModel::Rgb => (CoreColorSpace::device_rgb(), 3_u8),
        SampleModel::Cmyk => (CoreColorSpace::device_cmyk(), 4_u8),
        _ => (CoreColorSpace::device_rgb(), 3_u8),
    };
    let has_alpha = data.alpha != AlphaMode::None;
    let row_bytes = data.row_bytes();
    let mut packed = Vec::with_capacity(row_bytes * data.height as usize);
    for y in 0..data.height {
        if let Some(row) = data.row(y) {
            packed.extend_from_slice(row);
        }
    }
    let raster = Arc::new(Raster {
        width: data.width,
        height: data.height,
        components,
        has_alpha,
        samples: RasterSamples::Eight(packed),
    });
    CoreImage::new(
        (data.width, data.height),
        8,
        ImageKind::Color(space),
        Arc::new(StaticRasterSource { raster }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixmap_rgba_and_png_encoding_work_on_host() {
        let mut pix =
            Pixmap::new_inner(&CoreColorSpace::device_rgb(), 0, 0, 4, 4, true).expect("alloc");
        pix.clear(255);
        let rgba = pix.rgba_bytes_inner().expect("rgba");
        assert_eq!(rgba.len(), 64);
        assert_eq!(&rgba[..4], &[255, 255, 255, 255]);
        let png = pix.as_png_inner().expect("png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let pam = pix.as_pam_inner().expect("pam");
        assert!(pam.starts_with(b"P7\n"));
        let pnm = pix.as_pnm_inner().expect("pnm");
        assert!(pnm.starts_with(b"P6\n"));
        assert!(pix.autowarp_inner().expect("uniform autowarp").is_none());

        pix.set_sample_inner(1, 2, 0, 42).expect("set sample");
        assert_eq!(pix.get_sample_inner(1, 2, 0).expect("get sample"), 42);

        let scaled = pix.scale_inner(8, 8).expect("scale");
        assert_eq!((scaled.width(), scaled.height()), (8, 8));
        let deskewed = pix.deskew_inner().expect("deskew");
        assert_eq!((deskewed.width(), deskewed.height()), (4, 4));
        let _ = pix.autowarp_inner().expect("autowarp");
        let gray = pix
            .convert_to_color_space_inner(&ColorSpace::device_gray(), false)
            .expect("convert");
        assert_eq!(gray.number_of_components(), 1);
    }

    #[test]
    fn path_and_bbox_device_record_and_measure_geometry() {
        let mut path = Path::new();
        path.rect(10.0, 20.0, 110.0, 70.0);
        assert_eq!(path.bounds(), vec![10.0, 20.0, 110.0, 70.0]);
        let segs = path.segments_json_inner().expect("json");
        assert!(segs.contains("\"op\":\"M\""));
        assert!(segs.contains("\"op\":\"Z\""));

        let bbox = BBoxDevice::new();
        let dev = bbox.as_device();
        let event = Event::FillPath {
            path: Arc::new(path.core_path()),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::new(CoreColorSpace::device_rgb(), vec![0.0, 0.0, 0.0]),
        };
        dev.kind_arc()
            .lock()
            .expect("lock")
            .send_event(&event)
            .expect("fill");
        assert_eq!(bbox.rect(), vec![10.0, 20.0, 110.0, 70.0]);
    }
}
