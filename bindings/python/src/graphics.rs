//! Graphics, color, font, image, shading, display-list, device, and pixmap classes:
//! `ColorSpace`, `Path`, `StrokeState`, `Font`, `Image`, `Shade`, `Text`, `DisplayList`,
//! `Device`, `DrawDevice`, and `Pixmap`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyTuple};
use rupdf_codec::image::{AlphaMode, DecodeOptions, ImageData, SampleModel, decode_image, encode};
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind, Converter};
use rupdf_core::{
    CancelToken, ColorRgba8, IntRect, Limits, Matrix, Path, PathSegment, Point, Rect,
};
use rupdf_display::{
    BoundsDevice, ColorFunction, Device, DisplayList, DisplayListBuilder, Event, FillRule, Image,
    ImageKind, ImageRequest, ImageSource, ImageSourceError, LineCap, LineJoin, Paint, Raster,
    RasterSamples, ReplayOptions, Shading, ShadingKind, StrokeStyle, Text, TextFont, TextSpan,
    TraceDevice,
};
use rupdf_font::{Font, FontFormat, GlyphId, WritingMode};
use rupdf_render::{
    AlphaChannel, AntiAliasing, Background, Depth, PixelFormat, Pixmap, RasterDevice,
    RenderOptions, Renderer, Samples, autowarp, deskew,
};
use rupdf_stext::{StextOptions, TextPage};

use crate::document::PyCancelToken;
use crate::error::{
    map_codec_err, map_color_err, map_device_err, map_font_err, map_io_err, map_pixmap_err,
    map_render_err,
};
use crate::geometry::{PyIRect, PyMatrix, PyPoint, PyRect};
use crate::text::PyTextPage;

// =========================================================================
// ColorSpace
// =========================================================================

/// A color space definition (DeviceGray, DeviceRGB, DeviceBGR, DeviceCMYK, CIE Lab, CalGray,
/// CalRGB, or ICC profile).
#[pyclass(name = "ColorSpace", eq)]
#[derive(Debug, Clone, PartialEq)]
pub struct PyColorSpace {
    pub(crate) inner: ColorSpace,
}

impl From<ColorSpace> for PyColorSpace {
    fn from(inner: ColorSpace) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyColorSpace {
    /// Device gray (sRGB luminance, 1 component).
    #[staticmethod]
    fn gray() -> Self {
        Self {
            inner: ColorSpace::device_gray(),
        }
    }

    /// Device sRGB (3 components).
    #[staticmethod]
    fn rgb() -> Self {
        Self {
            inner: ColorSpace::device_rgb(),
        }
    }

    /// Device BGR (3 components, blue first).
    #[staticmethod]
    fn bgr() -> Self {
        Self {
            inner: ColorSpace::device_bgr(),
        }
    }

    /// Device CMYK (4 components).
    #[staticmethod]
    fn cmyk() -> Self {
        Self {
            inner: ColorSpace::device_cmyk(),
        }
    }

    /// CIE L*a*b* color space.
    #[staticmethod]
    #[pyo3(signature = (white = [0.9642, 1.0, 0.8249], black = [0.0, 0.0, 0.0], range = [-100.0, 100.0, -100.0, 100.0]))]
    fn lab(white: [f32; 3], black: [f32; 3], range: [f32; 4]) -> Self {
        Self {
            inner: ColorSpace::lab(white, black, range),
        }
    }

    /// CIE CalGray color space.
    #[staticmethod]
    #[pyo3(signature = (white = [0.9642, 1.0, 0.8249], black = [0.0, 0.0, 0.0], gamma = 1.0))]
    fn cal_gray(white: [f32; 3], black: [f32; 3], gamma: f32) -> Self {
        Self {
            inner: ColorSpace::cal_gray(white, black, gamma),
        }
    }

    /// CIE CalRGB color space.
    #[staticmethod]
    #[pyo3(signature = (white = [0.9642, 1.0, 0.8249], black = [0.0, 0.0, 0.0], gamma = [1.0, 1.0, 1.0], matrix = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]))]
    fn cal_rgb(white: [f32; 3], black: [f32; 3], gamma: [f32; 3], matrix: [f32; 9]) -> Self {
        Self {
            inner: ColorSpace::cal_rgb(white, black, gamma, matrix),
        }
    }

    /// Parses an ICC color profile expecting `components` channels.
    #[staticmethod]
    fn from_icc(profile: &[u8], components: usize) -> PyResult<Self> {
        ColorSpace::from_icc(profile, components)
            .map(|inner| Self { inner })
            .map_err(map_color_err)
    }

    #[getter]
    fn components(&self) -> usize {
        self.inner.components()
    }

    #[getter]
    fn n(&self) -> usize {
        self.inner.components()
    }

    #[getter]
    fn kind(&self) -> &'static str {
        color_space_kind_name(self.inner.kind())
    }

    #[getter]
    fn name(&self) -> &'static str {
        color_space_kind_name(self.inner.kind())
    }

    /// Converts a color vector from `self` into `target`.
    fn convert_color(&self, target: &Self, values: Vec<f32>) -> PyResult<Vec<f32>> {
        if values.len() != self.inner.components() {
            return Err(PyValueError::new_err(format!(
                "expected {} color components, got {}",
                self.inner.components(),
                values.len()
            )));
        }
        let converter = Converter::new(&self.inner, &target.inner, ColorParams::default())
            .map_err(map_color_err)?;
        let mut out = vec![0.0_f32; target.inner.components()];
        converter.convert(&values, &mut out);
        Ok(out)
    }

    fn __repr__(&self) -> String {
        format!(
            "ColorSpace(kind={:?}, components={})",
            self.kind(),
            self.components()
        )
    }
}

fn color_space_kind_name(kind: ColorSpaceKind) -> &'static str {
    match kind {
        ColorSpaceKind::Gray => "gray",
        ColorSpaceKind::Rgb => "rgb",
        ColorSpaceKind::Bgr => "bgr",
        ColorSpaceKind::Cmyk => "cmyk",
        ColorSpaceKind::Lab => "lab",
        ColorSpaceKind::CalGray => "cal_gray",
        ColorSpaceKind::CalRgb => "cal_rgb",
        ColorSpaceKind::Icc => "icc",
        ColorSpaceKind::Indexed => "indexed",
        ColorSpaceKind::Separation => "separation",
        ColorSpaceKind::DeviceN => "devicen",
        _ => "unknown",
    }
}

// =========================================================================
// Path
// =========================================================================

/// A 2D vector path composed of lines and cubic Bezier curves.
#[pyclass(name = "Path", eq)]
#[derive(Debug, Clone, PartialEq)]
pub struct PyPath {
    pub(crate) inner: Path,
}

#[pymethods]
impl PyPath {
    #[new]
    fn new() -> Self {
        Self { inner: Path::new() }
    }

    /// Starts a new subpath at `(x, y)`.
    fn move_to(&mut self, x: f32, y: f32) {
        self.inner.move_to(Point::new(x, y));
    }

    /// Draws a straight line to `(x, y)`.
    fn line_to(&mut self, x: f32, y: f32) {
        self.inner.line_to(Point::new(x, y));
    }

    /// Draws a cubic Bezier curve to `(ex, ey)`.
    fn curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, ex: f32, ey: f32) {
        self.inner.curve_to(
            Point::new(c1x, c1y),
            Point::new(c2x, c2y),
            Point::new(ex, ey),
        );
    }

    /// Draws a quadratic Bezier curve to `(ex, ey)`.
    fn quad_to(&mut self, cx: f32, cy: f32, ex: f32, ey: f32) {
        self.inner.quad_to(Point::new(cx, cy), Point::new(ex, ey));
    }

    /// Adds `rect` as a closed subpath.
    fn rect(&mut self, rect: &PyRect) {
        self.inner.rect(rect.inner);
    }

    /// Closes the current subpath.
    fn close(&mut self) {
        self.inner.close();
    }

    /// Appends every segment from `other`.
    fn append(&mut self, other: &Self) {
        self.inner.append(&other.inner);
    }

    /// Returns a transformed copy of this path.
    #[must_use]
    fn transformed(&self, matrix: &PyMatrix) -> Self {
        Self {
            inner: self.inner.transformed(matrix.inner),
        }
    }

    #[getter]
    fn bounds(&self) -> PyRect {
        PyRect {
            inner: self.inner.bounds(),
        }
    }

    #[getter]
    fn control_bounds(&self) -> PyRect {
        PyRect {
            inner: self.inner.control_bounds(),
        }
    }

    #[getter]
    fn current_point(&self) -> Option<PyPoint> {
        self.inner.current_point().map(PyPoint::from)
    }

    #[getter]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Returns the path segments as tuples: `("M", x, y)`, `("L", x, y)`,
    /// `("C", c1x, c1y, c2x, c2y, ex, ey)`, or `("Z",)`.
    fn segments<'py>(&self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyTuple>>> {
        let mut out = Vec::with_capacity(self.inner.segments().len());
        for seg in self.inner.segments() {
            let tup = match *seg {
                PathSegment::MoveTo(p) => ("M", p.x, p.y).into_pyobject(py)?,
                PathSegment::LineTo(p) => ("L", p.x, p.y).into_pyobject(py)?,
                PathSegment::CurveTo(a, b, c) => {
                    ("C", a.x, a.y, b.x, b.y, c.x, c.y).into_pyobject(py)?
                }
                PathSegment::Close => ("Z",).into_pyobject(py)?,
            };
            out.push(tup);
        }
        Ok(out)
    }

    fn __len__(&self) -> usize {
        self.inner.segments().len()
    }

    fn __repr__(&self) -> String {
        format!("Path(segments={})", self.inner.segments().len())
    }
}

// =========================================================================
// StrokeState
// =========================================================================

fn parse_line_cap(name: &str) -> PyResult<LineCap> {
    match name.trim().to_ascii_lowercase().as_str() {
        "butt" => Ok(LineCap::Butt),
        "round" => Ok(LineCap::Round),
        "square" => Ok(LineCap::Square),
        "triangle" => Ok(LineCap::Triangle),
        _ => Err(PyValueError::new_err(format!("unknown line cap: {name}"))),
    }
}

fn cap_name(cap: LineCap) -> &'static str {
    match cap {
        LineCap::Butt => "butt",
        LineCap::Round => "round",
        LineCap::Square => "square",
        LineCap::Triangle => "triangle",
    }
}

fn parse_line_join(name: &str) -> PyResult<LineJoin> {
    match name.trim().to_ascii_lowercase().as_str() {
        "miter" => Ok(LineJoin::Miter),
        "round" => Ok(LineJoin::Round),
        "bevel" => Ok(LineJoin::Bevel),
        "miter_clip" | "miterclip" => Ok(LineJoin::MiterClip),
        _ => Err(PyValueError::new_err(format!("unknown line join: {name}"))),
    }
}

fn join_name(join: LineJoin) -> &'static str {
    match join {
        LineJoin::Miter => "miter",
        LineJoin::Round => "round",
        LineJoin::Bevel => "bevel",
        LineJoin::MiterClip => "miter_clip",
    }
}

fn parse_fill_rule(name: &str) -> PyResult<FillRule> {
    match name.trim().to_ascii_lowercase().as_str() {
        "nonzero" | "non_zero" | "winding" => Ok(FillRule::NonZero),
        "evenodd" | "even_odd" => Ok(FillRule::EvenOdd),
        _ => Err(PyValueError::new_err(format!("unknown fill rule: {name}"))),
    }
}

/// Stroke style parameters for vector paths and text outlines.
#[pyclass(name = "StrokeState", eq)]
#[derive(Debug, Clone, PartialEq)]
pub struct PyStrokeState {
    pub(crate) inner: StrokeStyle,
}

#[pymethods]
impl PyStrokeState {
    #[new]
    #[pyo3(signature = (
        width = 1.0,
        start_cap = "butt",
        dash_cap = "butt",
        end_cap = "butt",
        join = "miter",
        miter_limit = 10.0,
        dash_phase = 0.0,
        dashes = None,
        adjust = false,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        width: f32,
        start_cap: &str,
        dash_cap: &str,
        end_cap: &str,
        join: &str,
        miter_limit: f32,
        dash_phase: f32,
        dashes: Option<Vec<f32>>,
        adjust: bool,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: StrokeStyle {
                width,
                start_cap: parse_line_cap(start_cap)?,
                dash_cap: parse_line_cap(dash_cap)?,
                end_cap: parse_line_cap(end_cap)?,
                join: parse_line_join(join)?,
                miter_limit,
                dash_phase,
                dashes: Arc::from(dashes.unwrap_or_default()),
                adjust,
            },
        })
    }

    #[getter]
    const fn width(&self) -> f32 {
        self.inner.width
    }

    #[getter]
    fn start_cap(&self) -> &'static str {
        cap_name(self.inner.start_cap)
    }

    #[getter]
    fn dash_cap(&self) -> &'static str {
        cap_name(self.inner.dash_cap)
    }

    #[getter]
    fn end_cap(&self) -> &'static str {
        cap_name(self.inner.end_cap)
    }

    #[getter]
    fn join(&self) -> &'static str {
        join_name(self.inner.join)
    }

    #[getter]
    const fn miter_limit(&self) -> f32 {
        self.inner.miter_limit
    }

    #[getter]
    const fn dash_phase(&self) -> f32 {
        self.inner.dash_phase
    }

    #[getter]
    fn dashes(&self) -> Vec<f32> {
        self.inner.dashes.to_vec()
    }

    #[getter]
    const fn adjust(&self) -> bool {
        self.inner.adjust
    }

    #[getter]
    fn reach(&self) -> f32 {
        self.inner.reach()
    }

    fn __repr__(&self) -> String {
        format!(
            "StrokeState(width={}, join={:?}, cap={:?})",
            self.inner.width,
            self.join(),
            self.start_cap()
        )
    }
}

// =========================================================================
// Font
// =========================================================================

/// A loaded TrueType, OpenType, WOFF/WOFF2, CFF, or Type 1 font face.
#[pyclass(name = "Font")]
#[derive(Clone)]
pub struct PyFont {
    pub(crate) inner: Font,
}

#[pymethods]
impl PyFont {
    /// Loads a font from raw bytes (`index` selects a face inside a TTC/OTC collection).
    #[staticmethod]
    #[pyo3(signature = (data, index = 0))]
    fn from_bytes(data: &[u8], index: u32) -> PyResult<Self> {
        let shared: Arc<[u8]> = Arc::from(data);
        Font::from_bytes(shared, index)
            .map(|inner| Self { inner })
            .map_err(map_font_err)
    }

    /// Loads a font from a filesystem path (`str` or `os.PathLike`).
    #[staticmethod]
    #[pyo3(signature = (path, index = 0))]
    fn from_file(path: PathBuf, index: u32) -> PyResult<Self> {
        let bytes = fs::read(path).map_err(map_io_err)?;
        Font::from_bytes(Arc::from(bytes), index)
            .map(|inner| Self { inner })
            .map_err(map_font_err)
    }

    #[getter]
    fn name(&self) -> &str {
        self.inner.name()
    }

    #[getter]
    fn family(&self) -> &str {
        self.inner.family()
    }

    #[getter]
    fn format(&self) -> &'static str {
        match self.inner.format() {
            FontFormat::TrueType => "truetype",
            FontFormat::OpenTypeCff => "opentype_cff",
            FontFormat::Cff => "cff",
            FontFormat::Type1 => "type1",
            _ => "unknown",
        }
    }

    #[getter]
    fn weight(&self) -> f32 {
        self.inner.weight()
    }

    #[getter]
    fn is_bold(&self) -> bool {
        self.inner.is_bold()
    }

    #[getter]
    fn is_italic(&self) -> bool {
        self.inner.is_italic()
    }

    #[getter]
    fn is_serif(&self) -> bool {
        self.inner.is_serif()
    }

    #[getter]
    fn is_monospace(&self) -> bool {
        self.inner.is_monospace()
    }

    #[getter]
    fn units_per_em(&self) -> f32 {
        self.inner.units_per_em()
    }

    #[getter]
    fn ascent(&self) -> f32 {
        self.inner.ascent()
    }

    #[getter]
    fn descent(&self) -> f32 {
        self.inner.descent()
    }

    #[getter]
    fn bbox(&self) -> PyRect {
        PyRect {
            inner: self.inner.bbox(),
        }
    }

    #[getter]
    fn glyph_count(&self) -> u32 {
        self.inner.glyph_count()
    }

    /// Maps a single Unicode character to its glyph ID, or `None`.
    fn glyph_for_char(&self, ch: &str) -> PyResult<Option<u32>> {
        let mut chars = ch.chars();
        let c = chars
            .next()
            .filter(|_| chars.next().is_none())
            .ok_or_else(|| PyValueError::new_err("expected a single character"))?;
        Ok(self.inner.glyph_for_char(c).map(|g| g.0))
    }

    /// Maps a glyph ID back to its Unicode character, or `None`.
    fn char_for_glyph(&self, glyph_id: u32) -> Option<String> {
        self.inner
            .char_for_glyph(GlyphId(glyph_id))
            .map(|c| c.to_string())
    }

    /// Looks up a glyph ID by its PostScript name.
    fn glyph_for_name(&self, name: &str) -> Option<u32> {
        self.inner.glyph_for_name(name).map(|g| g.0)
    }

    /// Returns the PostScript name of `glyph_id`, if present.
    fn glyph_name(&self, glyph_id: u32) -> Option<String> {
        self.inner.glyph_name(GlyphId(glyph_id))
    }

    /// Returns the advance width (or vertical advance when `vertical=True`) in em units.
    #[pyo3(signature = (glyph_id, vertical = false))]
    fn advance(&self, glyph_id: u32, vertical: bool) -> f32 {
        let mode = if vertical {
            WritingMode::Vertical
        } else {
            WritingMode::Horizontal
        };
        self.inner.advance(GlyphId(glyph_id), mode)
    }

    /// Returns the vector outline [`PyPath`] of `glyph_id` in em units, or `None`.
    fn outline(&self, glyph_id: u32) -> Option<PyPath> {
        self.inner
            .outline(GlyphId(glyph_id))
            .map(|inner| PyPath { inner })
    }

    /// Returns standalone embeddable font bytes (sfnt/CFF), or `None` for Type 1.
    fn to_bytes<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        self.inner.to_bytes().map(|b| PyBytes::new(py, &b))
    }

    fn __repr__(&self) -> String {
        format!(
            "Font(name={:?}, glyphs={})",
            self.inner.name(),
            self.inner.glyph_count()
        )
    }
}

// =========================================================================
// Image
// =========================================================================

struct StaticRasterSource {
    raster: Arc<Raster>,
}

impl ImageSource for StaticRasterSource {
    fn decode(
        &self,
        _request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        cancel.check()?;
        Ok(Arc::clone(&self.raster))
    }
}

fn image_data_to_display_image(img: ImageData) -> PyResult<Image> {
    let width = img.width;
    let height = img.height;
    let has_alpha = img.alpha != AlphaMode::None;

    let (space, components, samples): (ColorSpace, u8, Vec<u8>) = match &img.model {
        SampleModel::Gray => (
            ColorSpace::device_gray(),
            1,
            tight_8bit_samples(&img, 1, has_alpha),
        ),
        SampleModel::Rgb => (
            ColorSpace::device_rgb(),
            3,
            tight_8bit_samples(&img, 3, has_alpha),
        ),
        SampleModel::Cmyk => (
            ColorSpace::device_cmyk(),
            4,
            tight_8bit_samples(&img, 4, has_alpha),
        ),
        SampleModel::Lab => (
            ColorSpace::lab(
                [0.9642, 1.0, 0.8249],
                [0.0; 3],
                [-100.0, 100.0, -100.0, 100.0],
            ),
            3,
            tight_8bit_samples(&img, 3, has_alpha),
        ),
        SampleModel::Indexed { palette } => {
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for y in 0..height {
                if let Some(row) = img.row(y) {
                    let step = if has_alpha { 2 } else { 1 };
                    for chunk in row.chunks(step) {
                        let idx = usize::from(chunk[0]) * 3;
                        if idx + 2 < palette.len() {
                            rgb.extend_from_slice(&palette[idx..idx + 3]);
                        } else {
                            rgb.extend_from_slice(&[0, 0, 0]);
                        }
                    }
                }
            }
            let raster = Arc::new(Raster {
                width,
                height,
                components: 3,
                has_alpha: false,
                samples: RasterSamples::Eight(rgb),
            });
            return Ok(Image::new(
                (width, height),
                8,
                ImageKind::Color(ColorSpace::device_rgb()),
                Arc::new(StaticRasterSource { raster }),
            ));
        }
        _ => {
            return Err(PyValueError::new_err(
                "unsupported image sample model for display Image",
            ));
        }
    };

    let raster = Arc::new(Raster {
        width,
        height,
        components,
        has_alpha,
        samples: RasterSamples::Eight(samples),
    });
    Ok(Image::new(
        (width, height),
        8,
        ImageKind::Color(space),
        Arc::new(StaticRasterSource { raster }),
    ))
}

fn tight_8bit_samples(img: &ImageData, components: usize, has_alpha: bool) -> Vec<u8> {
    let spp = components + usize::from(has_alpha);
    let width = img.width as usize;
    let height = img.height as usize;
    let mut out = Vec::with_capacity(width * height * spp);
    match img.bits_per_component {
        8 => {
            let row_bytes = width * spp;
            for y in 0..img.height {
                if let Some(row) = img.row(y) {
                    out.extend_from_slice(&row[..row.len().min(row_bytes)]);
                }
            }
        }
        16 => {
            for y in 0..img.height {
                if let Some(row) = img.row(y) {
                    for pair in row.as_chunks::<2>().0.iter().take(width * spp) {
                        // ImageData 16-bit samples are big-endian; take high byte.
                        out.push(pair[0]);
                    }
                }
            }
        }
        1 => {
            for y in 0..img.height {
                if let Some(row) = img.row(y) {
                    for x in 0..width {
                        let byte = row.get(x / 8).copied().unwrap_or(0);
                        let bit = (byte >> (7 - (x % 8))) & 1;
                        out.push(if bit != 0 { 255 } else { 0 });
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// A decoded or page-referenced raster image.
#[pyclass(name = "Image")]
#[derive(Clone)]
pub struct PyImage {
    pub(crate) inner: Image,
}

#[pymethods]
impl PyImage {
    /// Decodes an image from PNG, JPEG, JPEG 2000, WebP, TIFF, GIF, BMP, PNM, JBIG2, PSD, JXL, or JXR bytes.
    #[staticmethod]
    fn from_bytes(py: Python<'_>, data: &[u8]) -> PyResult<Self> {
        let owned = data.to_vec();
        let img = py
            .allow_threads(move || decode_image(&owned, &DecodeOptions::default()))
            .map_err(map_codec_err)?;
        image_data_to_display_image(img).map(|inner| Self { inner })
    }

    /// Loads and decodes an image from a filesystem path (`str` or `os.PathLike`).
    #[staticmethod]
    fn from_file(py: Python<'_>, path: PathBuf) -> PyResult<Self> {
        let bytes = py
            .allow_threads(move || fs::read(path))
            .map_err(map_io_err)?;
        let img = py
            .allow_threads(move || decode_image(&bytes, &DecodeOptions::default()))
            .map_err(map_codec_err)?;
        image_data_to_display_image(img).map(|inner| Self { inner })
    }

    #[getter]
    fn width(&self) -> u32 {
        self.inner.width()
    }

    #[getter]
    fn height(&self) -> u32 {
        self.inner.height()
    }

    #[getter]
    fn bits_per_component(&self) -> u8 {
        self.inner.bits_per_component()
    }

    #[getter]
    fn is_stencil(&self) -> bool {
        matches!(self.inner.kind(), ImageKind::Stencil)
    }

    #[getter]
    fn colorspace(&self) -> Option<PyColorSpace> {
        self.inner.color_space().cloned().map(PyColorSpace::from)
    }

    /// Decodes this image into a [`PyPixmap`].
    fn to_pixmap(&self, py: Python<'_>) -> PyResult<PyPixmap> {
        let image = self.inner.clone();
        let pixmap = py
            .allow_threads(move || -> Result<Pixmap, rupdf::Error> {
                let req = ImageRequest {
                    reduce: 0,
                    limit: Limits::default().max_bitmap,
                };
                let raster = image
                    .decode(req, &CancelToken::new())
                    .map_err(|e| rupdf::Error::InvalidOption(e.to_string()))?;
                let space = image
                    .color_space()
                    .cloned()
                    .unwrap_or_else(ColorSpace::device_gray);
                let alpha = if raster.has_alpha {
                    AlphaChannel::Premultiplied
                } else {
                    AlphaChannel::None
                };
                let (depth, samples) = match &raster.samples {
                    RasterSamples::Eight(v) => (Depth::Eight, Samples::Eight(v.clone())),
                    RasterSamples::Sixteen(v) => (Depth::Sixteen, Samples::Sixteen(v.clone())),
                };
                let format = PixelFormat::new(space).with_alpha(alpha).with_depth(depth);
                let area = IntRect::new(0, 0, raster.width as i32, raster.height as i32);
                let stride = (raster.width as usize) * format.channels();
                Pixmap::from_samples(area, format, stride, samples).map_err(rupdf::Error::from)
            })
            .map_err(crate::error::map_rupdf_err)?;
        Ok(PyPixmap { inner: pixmap })
    }

    fn __repr__(&self) -> String {
        format!(
            "Image(width={}, height={}, bpc={})",
            self.width(),
            self.height(),
            self.bits_per_component()
        )
    }
}

// =========================================================================
// Shade
// =========================================================================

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

/// A smooth shading (axial, radial, function, or mesh gradient).
#[pyclass(name = "Shade")]
#[derive(Clone)]
pub struct PyShade {
    pub(crate) inner: Shading,
}

#[pymethods]
impl PyShade {
    /// Creates an axial (linear) gradient between `start` and `end`.
    #[staticmethod]
    #[pyo3(signature = (
        start,
        end,
        start_color,
        end_color,
        colorspace = None,
        extend_start = true,
        extend_end = true,
        bbox = None,
        matrix = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn axial(
        start: PyPoint,
        end: PyPoint,
        start_color: Vec<f32>,
        end_color: Vec<f32>,
        colorspace: Option<&PyColorSpace>,
        extend_start: bool,
        extend_end: bool,
        bbox: Option<PyRect>,
        matrix: Option<PyMatrix>,
    ) -> PyResult<Self> {
        let space = colorspace
            .map(|c| c.inner.clone())
            .unwrap_or_else(ColorSpace::device_rgb);
        if start_color.len() != space.components() || end_color.len() != space.components() {
            return Err(PyValueError::new_err(format!(
                "gradient colors must have {} components",
                space.components()
            )));
        }
        Ok(Self {
            inner: Shading {
                space,
                background: None,
                bbox: bbox.map(|b| b.inner),
                matrix: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
                kind: ShadingKind::Axial {
                    start: start.inner,
                    end: end.inner,
                    domain: [0.0, 1.0],
                    extend_start,
                    extend_end,
                    color: Arc::new(LinearColorFn {
                        start: start_color,
                        end: end_color,
                    }),
                },
            },
        })
    }

    /// Creates a radial gradient between two circles `(start, start_radius)` and `(end, end_radius)`.
    #[staticmethod]
    #[pyo3(signature = (
        start,
        start_radius,
        end,
        end_radius,
        start_color,
        end_color,
        colorspace = None,
        extend_start = true,
        extend_end = true,
        bbox = None,
        matrix = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn radial(
        start: PyPoint,
        start_radius: f32,
        end: PyPoint,
        end_radius: f32,
        start_color: Vec<f32>,
        end_color: Vec<f32>,
        colorspace: Option<&PyColorSpace>,
        extend_start: bool,
        extend_end: bool,
        bbox: Option<PyRect>,
        matrix: Option<PyMatrix>,
    ) -> PyResult<Self> {
        let space = colorspace
            .map(|c| c.inner.clone())
            .unwrap_or_else(ColorSpace::device_rgb);
        if start_color.len() != space.components() || end_color.len() != space.components() {
            return Err(PyValueError::new_err(format!(
                "gradient colors must have {} components",
                space.components()
            )));
        }
        Ok(Self {
            inner: Shading {
                space,
                background: None,
                bbox: bbox.map(|b| b.inner),
                matrix: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
                kind: ShadingKind::Radial {
                    start: start.inner,
                    start_radius,
                    end: end.inner,
                    end_radius,
                    domain: [0.0, 1.0],
                    extend_start,
                    extend_end,
                    color: Arc::new(LinearColorFn {
                        start: start_color,
                        end: end_color,
                    }),
                },
            },
        })
    }

    #[getter]
    fn kind(&self) -> &'static str {
        match &self.inner.kind {
            ShadingKind::Function { .. } => "function",
            ShadingKind::Axial { .. } => "axial",
            ShadingKind::Radial { .. } => "radial",
            ShadingKind::Mesh(_) => "mesh",
        }
    }

    #[getter]
    fn colorspace(&self) -> PyColorSpace {
        PyColorSpace::from(self.inner.space.clone())
    }

    #[getter]
    fn bounds(&self) -> PyRect {
        PyRect::from(self.inner.bounds())
    }

    #[getter]
    const fn matrix(&self) -> PyMatrix {
        PyMatrix {
            inner: self.inner.matrix,
        }
    }

    #[getter]
    fn bbox(&self) -> Option<PyRect> {
        self.inner.bbox.map(PyRect::from)
    }

    fn __repr__(&self) -> String {
        format!("Shade(kind={:?})", self.kind())
    }
}

// =========================================================================
// Text
// =========================================================================

/// Positioned vector text runs drawn onto a [`PyDevice`] or [`PyDrawDevice`].
#[pyclass(name = "Text")]
#[derive(Clone)]
pub struct PyText {
    pub(crate) inner: Text,
}

#[pymethods]
impl PyText {
    #[new]
    fn new() -> Self {
        Self {
            inner: Text::default(),
        }
    }

    /// Appends a positioned glyph span rendered with `font` at `origin` and `size` points.
    #[pyo3(signature = (font, text, origin = None, size = 12.0, vertical = false, language = None))]
    fn add_span(
        &mut self,
        font: &PyFont,
        text: &str,
        origin: Option<PyPoint>,
        size: f32,
        vertical: bool,
        language: Option<String>,
    ) {
        let mode = if vertical {
            WritingMode::Vertical
        } else {
            WritingMode::Horizontal
        };
        let matrix = Matrix::new(size, 0.0, 0.0, -size, 0.0, 0.0);
        let mut span = TextSpan::new(TextFont::Font(font.inner.clone()), matrix, mode);
        span.language = language.map(Arc::<str>::from);
        let mut cursor = origin.map_or(Point::new(0.0, 0.0), |p| p.inner);
        let mut buf = [0_u8; 4];
        for ch in text.chars() {
            let gid = font.inner.glyph_for_char(ch);
            let adv = gid.map_or(0.5, |id| font.inner.advance(id, mode));
            let s = ch.encode_utf8(&mut buf);
            span.push(gid, cursor, adv, u32::from(ch), s);
            if vertical {
                cursor.y += adv * size;
            } else {
                cursor.x += adv * size;
            }
        }
        self.inner.spans.push(span);
    }

    #[getter]
    fn bounds(&self) -> PyRect {
        PyRect::from(self.inner.bounds())
    }

    #[getter]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    #[getter]
    fn span_count(&self) -> usize {
        self.inner.spans.len()
    }

    #[getter]
    fn text(&self) -> String {
        self.inner
            .spans
            .iter()
            .map(TextSpan::text)
            .collect::<Vec<_>>()
            .join("")
    }

    fn __repr__(&self) -> String {
        format!("Text(spans={})", self.inner.spans.len())
    }
}

// =========================================================================
// DisplayList
// =========================================================================

/// Immutable recorded drawing events of one page (`Send + Sync`, thread-safe replay).
#[pyclass(name = "DisplayList")]
#[derive(Clone)]
pub struct PyDisplayList {
    pub(crate) inner: Arc<DisplayList>,
}

#[pymethods]
impl PyDisplayList {
    #[getter]
    fn bounds(&self) -> PyRect {
        PyRect::from(self.inner.bounds())
    }

    #[getter]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Rasterizes this display list into a [`PyPixmap`] (releases the GIL).
    #[pyo3(signature = (
        dpi = 72.0,
        rotation = 0.0,
        matrix = None,
        colorspace = None,
        alpha = false,
        clip = None,
        cancel = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn render(
        &self,
        py: Python<'_>,
        dpi: f32,
        rotation: f32,
        matrix: Option<PyMatrix>,
        colorspace: Option<&PyColorSpace>,
        alpha: bool,
        clip: Option<PyIRect>,
        cancel: Option<&PyCancelToken>,
    ) -> PyResult<PyPixmap> {
        let list = Arc::clone(&self.inner);
        let space = colorspace
            .map(|c| c.inner.clone())
            .unwrap_or_else(ColorSpace::device_rgb);
        let cancel_tok = cancel.map(|c| c.inner.clone()).unwrap_or_default();
        let pixmap = py
            .allow_threads(move || {
                let mut opts = RenderOptions::default();
                let eff_dpi = if dpi.is_finite() && dpi > 0.0 {
                    dpi
                } else {
                    72.0
                };
                opts.transform = matrix.map(|m| m.inner).unwrap_or_else(|| {
                    let s = eff_dpi / 72.0;
                    let base = Matrix::scale(s, s);
                    if rotation == 0.0 {
                        base
                    } else {
                        let rot = base.concat(Matrix::rotate(rotation));
                        let r = rot.transform_rect(list.bounds());
                        if r.is_valid() && !r.is_infinite() {
                            rot.concat(Matrix::translate(-r.x0, -r.y0))
                        } else {
                            rot
                        }
                    }
                });
                opts.area = clip.map(|c| c.inner);
                opts.space = space;
                opts.alpha = if alpha {
                    AlphaChannel::Premultiplied
                } else {
                    AlphaChannel::None
                };
                opts.resolution = (eff_dpi, eff_dpi);
                opts.cancel = cancel_tok;
                Renderer::new(opts).render(&list)
            })
            .map_err(map_render_err)?;
        Ok(PyPixmap { inner: pixmap })
    }

    /// Extracts structured text into a [`PyTextPage`] (releases the GIL).
    #[pyo3(signature = (preserve_whitespace = false, tables = true, cancel = None))]
    fn text(
        &self,
        py: Python<'_>,
        preserve_whitespace: bool,
        tables: bool,
        cancel: Option<&PyCancelToken>,
    ) -> PyResult<PyTextPage> {
        let list = Arc::clone(&self.inner);
        let cancel_tok = cancel.map(|c| c.inner.clone()).unwrap_or_default();
        let tp = py
            .allow_threads(move || {
                let mut opts = StextOptions::semantic();
                opts.preserve_whitespace = preserve_whitespace;
                opts.table_hunt = tables;
                TextPage::from_display_list(&list, &opts, &cancel_tok)
            })
            .map_err(map_device_err)?;
        Ok(PyTextPage {
            inner: tp,
            page_index: 0,
        })
    }

    /// Replays all recorded drawing events into an XML trace string (releases the GIL).
    fn trace(&self, py: Python<'_>) -> PyResult<String> {
        let list = Arc::clone(&self.inner);
        let bytes = py
            .allow_threads(move || -> Result<Vec<u8>, rupdf_display::DeviceError> {
                let mut dev = TraceDevice::new(Vec::new());
                list.replay(&mut dev, &ReplayOptions::default())?;
                dev.finish()?;
                Ok(dev.into_inner())
            })
            .map_err(map_device_err)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Computes the exact painted bounding box by replaying into a [`BoundsDevice`].
    fn painted_bounds(&self, py: Python<'_>) -> PyResult<PyRect> {
        let list = Arc::clone(&self.inner);
        let area = py
            .allow_threads(move || -> Result<Rect, rupdf_display::DeviceError> {
                let mut dev = BoundsDevice::new();
                list.replay(&mut dev, &ReplayOptions::default())?;
                dev.finish()?;
                Ok(dev.area())
            })
            .map_err(map_device_err)?;
        Ok(PyRect::from(area))
    }

    /// Replays this list into a [`PyDevice`] or [`PyDrawDevice`].
    #[pyo3(signature = (device, matrix = None, area = None, cancel = None))]
    fn replay(
        &self,
        py: Python<'_>,
        device: &Bound<'_, PyAny>,
        matrix: Option<PyMatrix>,
        area: Option<PyRect>,
        cancel: Option<&PyCancelToken>,
    ) -> PyResult<()> {
        let opts = ReplayOptions {
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            area: area.map(|r| r.inner),
            cancel: cancel.map(|c| c.inner.clone()).unwrap_or_default(),
        };
        if let Ok(mut dev) = device.extract::<PyRefMut<'_, PyDevice>>() {
            return dev.replay_from(&self.inner, &opts);
        }
        if let Ok(mut draw) = device.extract::<PyRefMut<'_, PyDrawDevice>>() {
            return draw.replay_from(py, &self.inner, opts);
        }
        Err(PyValueError::new_err(
            "DisplayList.replay expects a Device or DrawDevice",
        ))
    }

    fn __len__(&self) -> usize {
        self.inner.len()
    }

    fn __repr__(&self) -> String {
        format!("DisplayList(events={})", self.inner.len())
    }
}

// =========================================================================
// Device (recording / trace / bounds)
// =========================================================================

enum DeviceInner {
    Recorder(Option<DisplayListBuilder>),
    Tracer(TraceDevice<Vec<u8>>),
    Bounds(BoundsDevice),
}

fn build_paint(color: Vec<f32>, colorspace: Option<&PyColorSpace>, alpha: f32) -> PyResult<Paint> {
    let space = colorspace
        .map(|c| c.inner.clone())
        .unwrap_or_else(|| match color.len() {
            1 => ColorSpace::device_gray(),
            4 => ColorSpace::device_cmyk(),
            _ => ColorSpace::device_rgb(),
        });
    if color.len() != space.components() {
        return Err(PyValueError::new_err(format!(
            "color has {} components, expected {}",
            color.len(),
            space.components()
        )));
    }
    Ok(Paint::new(space, color).with_alpha(alpha))
}

/// Drawing event consumer: records into a [`PyDisplayList`], traces to XML, or computes painted
/// bounds.
#[pyclass(name = "Device")]
pub struct PyDevice {
    inner: DeviceInner,
}

impl PyDevice {
    fn send_event(&mut self, event: &Event) -> PyResult<()> {
        match &mut self.inner {
            DeviceInner::Recorder(Some(builder)) => builder.event(event).map_err(map_device_err),
            DeviceInner::Recorder(None) => Err(PyValueError::new_err(
                "recorder Device was already finished",
            )),
            DeviceInner::Tracer(dev) => dev.event(event).map_err(map_device_err),
            DeviceInner::Bounds(dev) => dev.event(event).map_err(map_device_err),
        }
    }

    pub(crate) fn replay_from(&mut self, list: &DisplayList, opts: &ReplayOptions) -> PyResult<()> {
        match &mut self.inner {
            DeviceInner::Recorder(Some(builder)) => {
                list.replay(builder, opts).map_err(map_device_err)
            }
            DeviceInner::Recorder(None) => Err(PyValueError::new_err(
                "recorder Device was already finished",
            )),
            DeviceInner::Tracer(dev) => list.replay(dev, opts).map_err(map_device_err),
            DeviceInner::Bounds(dev) => list.replay(dev, opts).map_err(map_device_err),
        }
    }
}

#[pymethods]
impl PyDevice {
    /// Creates a recording device targeting `bounds` (defaults to US Letter `612 x 792`).
    #[new]
    #[pyo3(signature = (bounds = None))]
    fn new(bounds: Option<PyRect>) -> Self {
        let r = bounds.map_or(Rect::new(0.0, 0.0, 612.0, 792.0), |b| b.inner);
        Self {
            inner: DeviceInner::Recorder(Some(DisplayList::builder(r))),
        }
    }

    /// Creates a recording device that builds a [`PyDisplayList`].
    #[staticmethod]
    fn recorder(bounds: PyRect) -> Self {
        Self {
            inner: DeviceInner::Recorder(Some(DisplayList::builder(bounds.inner))),
        }
    }

    /// Creates an XML trace device for inspecting drawing events.
    #[staticmethod]
    fn tracer() -> Self {
        Self {
            inner: DeviceInner::Tracer(TraceDevice::new(Vec::new())),
        }
    }

    /// Creates a bounding-box measurement device.
    #[staticmethod]
    fn bounds_device() -> Self {
        Self {
            inner: DeviceInner::Bounds(BoundsDevice::new()),
        }
    }

    /// Emits a filled vector path event.
    #[pyo3(signature = (path, color, rule = "nonzero", alpha = 1.0, matrix = None, colorspace = None))]
    fn fill_path(
        &mut self,
        path: &PyPath,
        color: Vec<f32>,
        rule: &str,
        alpha: f32,
        matrix: Option<PyMatrix>,
        colorspace: Option<&PyColorSpace>,
    ) -> PyResult<()> {
        let event = Event::FillPath {
            path: Arc::new(path.inner.clone()),
            rule: parse_fill_rule(rule)?,
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            paint: build_paint(color, colorspace, alpha)?,
        };
        self.send_event(&event)
    }

    /// Emits a stroked vector path event.
    #[pyo3(signature = (path, stroke, color, alpha = 1.0, matrix = None, colorspace = None))]
    fn stroke_path(
        &mut self,
        path: &PyPath,
        stroke: &PyStrokeState,
        color: Vec<f32>,
        alpha: f32,
        matrix: Option<PyMatrix>,
        colorspace: Option<&PyColorSpace>,
    ) -> PyResult<()> {
        let event = Event::StrokePath {
            path: Arc::new(path.inner.clone()),
            style: Arc::new(stroke.inner.clone()),
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            paint: build_paint(color, colorspace, alpha)?,
        };
        self.send_event(&event)
    }

    /// Pushes a vector clip path.
    #[pyo3(signature = (path, rule = "nonzero", matrix = None))]
    fn clip_path(&mut self, path: &PyPath, rule: &str, matrix: Option<PyMatrix>) -> PyResult<()> {
        let event = Event::ClipPath {
            path: Arc::new(path.inner.clone()),
            rule: parse_fill_rule(rule)?,
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
        };
        self.send_event(&event)
    }

    /// Pops the most recent clip path.
    fn pop_clip(&mut self) -> PyResult<()> {
        self.send_event(&Event::PopClip)
    }

    /// Emits a filled vector text event.
    #[pyo3(signature = (text, color, alpha = 1.0, matrix = None, colorspace = None))]
    fn fill_text(
        &mut self,
        text: &PyText,
        color: Vec<f32>,
        alpha: f32,
        matrix: Option<PyMatrix>,
        colorspace: Option<&PyColorSpace>,
    ) -> PyResult<()> {
        let event = Event::FillText {
            text: Arc::new(text.inner.clone()),
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            paint: build_paint(color, colorspace, alpha)?,
        };
        self.send_event(&event)
    }

    /// Emits a raster image event (the image occupies the unit square transformed by `matrix`).
    #[pyo3(signature = (image, matrix = None, alpha = 1.0))]
    fn fill_image(
        &mut self,
        image: &PyImage,
        matrix: Option<PyMatrix>,
        alpha: f32,
    ) -> PyResult<()> {
        let event = Event::FillImage {
            image: image.inner.clone(),
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            alpha,
            params: ColorParams::default(),
        };
        self.send_event(&event)
    }

    /// Emits a smooth shading event.
    #[pyo3(signature = (shade, matrix = None, alpha = 1.0))]
    fn fill_shading(
        &mut self,
        shade: &PyShade,
        matrix: Option<PyMatrix>,
        alpha: f32,
    ) -> PyResult<()> {
        let event = Event::FillShading {
            shading: Arc::new(shade.inner.clone()),
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            alpha,
            params: ColorParams::default(),
        };
        self.send_event(&event)
    }

    /// Finalizes the device: returns a `DisplayList` (recorder), XML `str` (tracer), or `Rect` (bounds).
    fn finish<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        match &mut self.inner {
            DeviceInner::Recorder(slot) => {
                let builder = slot
                    .take()
                    .ok_or_else(|| PyValueError::new_err("recorder Device was already finished"))?;
                let list = PyDisplayList {
                    inner: Arc::new(builder.finish()),
                };
                Ok(Py::new(py, list)?.into_bound(py).into_any())
            }
            DeviceInner::Tracer(dev) => {
                dev.finish().map_err(map_device_err)?;
                let mut empty = TraceDevice::new(Vec::new());
                std::mem::swap(dev, &mut empty);
                let xml = String::from_utf8_lossy(&empty.into_inner()).into_owned();
                Ok(xml.into_pyobject(py)?.into_any())
            }
            DeviceInner::Bounds(dev) => {
                dev.finish().map_err(map_device_err)?;
                let r = PyRect::from(dev.area());
                Ok(Py::new(py, r)?.into_bound(py).into_any())
            }
        }
    }

    /// Returns the measured bounds when using `Device.bounds_device()`.
    #[getter]
    fn painted_bounds(&self) -> PyResult<PyRect> {
        match &self.inner {
            DeviceInner::Bounds(dev) => Ok(PyRect::from(dev.area())),
            _ => Err(PyValueError::new_err("not a bounds Device")),
        }
    }

    fn __repr__(&self) -> &'static str {
        match &self.inner {
            DeviceInner::Recorder(_) => "Device(mode='recorder')",
            DeviceInner::Tracer(_) => "Device(mode='tracer')",
            DeviceInner::Bounds(_) => "Device(mode='bounds')",
        }
    }
}

// =========================================================================
// DrawDevice
// =========================================================================

/// Rasterizing drawing device backed by `rupdf_render::RasterDevice`.
#[pyclass(name = "DrawDevice")]
pub struct PyDrawDevice {
    inner: Option<RasterDevice>,
}

impl PyDrawDevice {
    pub(crate) fn replay_from(
        &mut self,
        py: Python<'_>,
        list: &DisplayList,
        opts: ReplayOptions,
    ) -> PyResult<()> {
        let mut dev = self
            .inner
            .take()
            .ok_or_else(|| PyValueError::new_err("DrawDevice was already finished"))?;
        let list_clone = list.clone();
        let res = py.allow_threads(move || {
            let outcome = list_clone.replay(&mut dev, &opts);
            (dev, outcome)
        });
        self.inner = Some(res.0);
        res.1.map_err(map_device_err)
    }
}

#[pymethods]
impl PyDrawDevice {
    /// Starts rasterizing on top of a copy of `pixmap`.
    #[new]
    #[pyo3(signature = (pixmap, anti_aliasing = 8))]
    fn new(pixmap: &PyPixmap, anti_aliasing: u8) -> PyResult<Self> {
        let mut opts = RenderOptions::default();
        let aa = if anti_aliasing == 0 {
            AntiAliasing::Off
        } else {
            AntiAliasing::Bits(anti_aliasing.min(8))
        };
        opts.anti_aliasing = aa;
        opts.text_anti_aliasing = aa;
        let dev = RasterDevice::new(pixmap.inner.clone(), opts).map_err(map_pixmap_err)?;
        Ok(Self { inner: Some(dev) })
    }

    /// Replays `display_list` onto this raster device (releases the GIL).
    #[pyo3(signature = (display_list, matrix = None, area = None, cancel = None))]
    fn run(
        &mut self,
        py: Python<'_>,
        display_list: &PyDisplayList,
        matrix: Option<PyMatrix>,
        area: Option<PyRect>,
        cancel: Option<&PyCancelToken>,
    ) -> PyResult<()> {
        let opts = ReplayOptions {
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            area: area.map(|r| r.inner),
            cancel: cancel.map(|c| c.inner.clone()).unwrap_or_default(),
        };
        self.replay_from(py, &display_list.inner, opts)
    }

    /// Fills a vector path directly onto the raster device.
    #[pyo3(signature = (path, color, rule = "nonzero", alpha = 1.0, matrix = None, colorspace = None))]
    fn fill_path(
        &mut self,
        path: &PyPath,
        color: Vec<f32>,
        rule: &str,
        alpha: f32,
        matrix: Option<PyMatrix>,
        colorspace: Option<&PyColorSpace>,
    ) -> PyResult<()> {
        let dev = self
            .inner
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DrawDevice was already finished"))?;
        let event = Event::FillPath {
            path: Arc::new(path.inner.clone()),
            rule: parse_fill_rule(rule)?,
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            paint: build_paint(color, colorspace, alpha)?,
        };
        dev.event(&event).map_err(map_device_err)
    }

    /// Strokes a vector path directly onto the raster device.
    #[pyo3(signature = (path, stroke, color, alpha = 1.0, matrix = None, colorspace = None))]
    fn stroke_path(
        &mut self,
        path: &PyPath,
        stroke: &PyStrokeState,
        color: Vec<f32>,
        alpha: f32,
        matrix: Option<PyMatrix>,
        colorspace: Option<&PyColorSpace>,
    ) -> PyResult<()> {
        let dev = self
            .inner
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DrawDevice was already finished"))?;
        let event = Event::StrokePath {
            path: Arc::new(path.inner.clone()),
            style: Arc::new(stroke.inner.clone()),
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            paint: build_paint(color, colorspace, alpha)?,
        };
        dev.event(&event).map_err(map_device_err)
    }

    /// Fills a shading gradient directly onto the raster device.
    #[pyo3(signature = (shade, matrix = None, alpha = 1.0))]
    fn fill_shading(
        &mut self,
        shade: &PyShade,
        matrix: Option<PyMatrix>,
        alpha: f32,
    ) -> PyResult<()> {
        let dev = self
            .inner
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DrawDevice was already finished"))?;
        let event = Event::FillShading {
            shading: Arc::new(shade.inner.clone()),
            transform: matrix.map_or(Matrix::IDENTITY, |m| m.inner),
            alpha,
            params: ColorParams::default(),
        };
        dev.event(&event).map_err(map_device_err)
    }

    /// Finalizes rendering and returns the finished [`PyPixmap`].
    fn finish(&mut self) -> PyResult<PyPixmap> {
        let mut dev = self
            .inner
            .take()
            .ok_or_else(|| PyValueError::new_err("DrawDevice was already finished"))?;
        dev.finish().map_err(map_device_err)?;
        Ok(PyPixmap {
            inner: dev.into_pixmap(),
        })
    }

    fn __repr__(&self) -> String {
        format!("DrawDevice(active={})", self.inner.is_some())
    }
}

// =========================================================================
// Pixmap
// =========================================================================

pub(crate) fn pixmap_to_image_data(pixmap: &Pixmap, drop_alpha: bool) -> PyResult<ImageData> {
    let mut work = if pixmap.format().depth == Depth::Sixteen {
        pixmap.to_depth(Depth::Eight).map_err(map_pixmap_err)?
    } else {
        pixmap.clone()
    };
    let needs_rgb = !matches!(
        work.color_space().kind(),
        ColorSpaceKind::Gray | ColorSpaceKind::Rgb
    ) || !work.format().spots.is_empty();
    if needs_rgb {
        work = work
            .convert(&ColorSpace::device_rgb(), ColorParams::default())
            .map_err(map_pixmap_err)?;
    }
    if drop_alpha && work.has_alpha() {
        work = work.to_opaque().map_err(map_pixmap_err)?;
    }

    let model = match work.color_space().kind() {
        ColorSpaceKind::Gray => SampleModel::Gray,
        _ => SampleModel::Rgb,
    };
    let alpha = if work.has_alpha() {
        AlphaMode::Premultiplied
    } else {
        AlphaMode::None
    };
    let channels = work.channels();
    let width = work.width();
    let height = work.height();
    let tight_stride = (width as usize).saturating_mul(channels);
    let mut data = Vec::with_capacity(tight_stride.saturating_mul(height as usize));
    let area = work.area();
    for y in area.y0..area.y1 {
        if let Some(row) = work.row_8(y) {
            data.extend_from_slice(row);
        }
    }

    Ok(ImageData {
        width,
        height,
        bits_per_component: 8,
        model,
        alpha,
        stride: tight_stride,
        data,
        icc: None,
        dpi: Some(work.resolution()),
        orientation: 1,
    })
}

/// Rendered pixel image with safe `bytes` / `memoryview` sample access and PNG/JPEG encoding.
#[pyclass(name = "Pixmap")]
#[derive(Clone)]
pub struct PyPixmap {
    pub(crate) inner: Pixmap,
}

#[pymethods]
impl PyPixmap {
    /// Allocates a new blank pixmap covering `irect`.
    #[new]
    #[pyo3(signature = (
        colorspace = None,
        irect = None,
        alpha = false,
        bits_per_sample = 8,
        clear_transparent = false,
    ))]
    fn new(
        colorspace: Option<&PyColorSpace>,
        irect: Option<PyIRect>,
        alpha: bool,
        bits_per_sample: u8,
        clear_transparent: bool,
    ) -> PyResult<Self> {
        let space = colorspace
            .map(|c| c.inner.clone())
            .unwrap_or_else(ColorSpace::device_rgb);
        let area = irect.map_or(IntRect::new(0, 0, 1, 1), |r| r.inner);
        let depth = match bits_per_sample {
            8 => Depth::Eight,
            16 => Depth::Sixteen,
            _ => {
                return Err(PyValueError::new_err("bits_per_sample must be 8 or 16"));
            }
        };
        let format = PixelFormat::new(space)
            .with_alpha(if alpha {
                AlphaChannel::Premultiplied
            } else {
                AlphaChannel::None
            })
            .with_depth(depth);
        let mut pixmap =
            Pixmap::new(area, format, Limits::default().max_bitmap).map_err(map_pixmap_err)?;
        pixmap.clear(if clear_transparent {
            Background::Transparent
        } else {
            Background::Paper
        });
        Ok(Self { inner: pixmap })
    }

    #[getter]
    fn width(&self) -> u32 {
        self.inner.width()
    }

    #[getter]
    fn height(&self) -> u32 {
        self.inner.height()
    }

    #[getter]
    fn x(&self) -> i32 {
        self.inner.area().x0
    }

    #[getter]
    fn y(&self) -> i32 {
        self.inner.area().y0
    }

    #[getter]
    fn irect(&self) -> PyIRect {
        PyIRect::from(self.inner.area())
    }

    #[getter]
    fn channels(&self) -> usize {
        self.inner.channels()
    }

    /// PyMuPDF-compatible alias for `channels`.
    #[getter]
    fn n(&self) -> usize {
        self.inner.channels()
    }

    #[getter]
    fn stride(&self) -> usize {
        self.inner.stride() * self.inner.format().depth.bytes()
    }

    #[getter]
    fn alpha(&self) -> bool {
        self.inner.has_alpha()
    }

    #[getter]
    fn has_alpha(&self) -> bool {
        self.inner.has_alpha()
    }

    #[getter]
    fn bits_per_sample(&self) -> u8 {
        match self.inner.format().depth {
            Depth::Eight => 8,
            Depth::Sixteen => 16,
        }
    }

    #[getter]
    fn colorspace(&self) -> PyColorSpace {
        PyColorSpace::from(self.inner.color_space().clone())
    }

    #[getter]
    fn xres(&self) -> f32 {
        self.inner.resolution().0
    }

    #[getter]
    fn yres(&self) -> f32 {
        self.inner.resolution().1
    }

    #[getter]
    fn resolution(&self) -> (f32, f32) {
        self.inner.resolution()
    }

    /// Returns the raw pixel bytes as a Python `bytes` object (implements the buffer protocol).
    #[getter]
    fn samples<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        match self.inner.samples() {
            Samples::Eight(v) => PyBytes::new(py, v),
            Samples::Sixteen(v) => {
                let bytes: Vec<u8> = v.iter().flat_map(|s| s.to_ne_bytes()).collect();
                PyBytes::new(py, &bytes)
            }
        }
    }

    /// Returns a `memoryview` over the raw sample buffer (compatible with `abi3-py39`).
    #[getter]
    fn samples_mv<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let bytes = self.samples(py);
        let builtins = py.import("builtins")?;
        builtins.getattr("memoryview")?.call1((bytes,))
    }

    /// Returns the normalized `[0.0, 1.0]` channel values of pixel `(x, y)` in page pixel coords.
    fn pixel(&self, x: i32, y: i32) -> PyResult<Vec<f32>> {
        self.inner
            .pixel(x, y)
            .ok_or_else(|| PyValueError::new_err(format!("pixel ({x}, {y}) outside pixmap bounds")))
    }

    /// Fills the pixmap with white paper (`transparent=False`) or transparent zero (`transparent=True`).
    #[pyo3(signature = (transparent = false))]
    fn clear(&mut self, transparent: bool) {
        self.inner.clear(if transparent {
            Background::Transparent
        } else {
            Background::Paper
        });
    }

    /// Inverts all color channels in place.
    fn invert(&mut self) {
        self.inner.invert();
    }

    /// Inverts luminance while preserving hue (useful for dark mode).
    fn invert_luminance(&mut self) -> PyResult<()> {
        self.inner.invert_luminance().map_err(map_pixmap_err)
    }

    /// Applies gamma correction in place.
    fn gamma(&mut self, gamma: f32) {
        self.inner.gamma(gamma);
    }

    /// Maps black to `black` and white to `white` (`(r, g, b, a)` 0..255).
    fn tint(&mut self, black: (u8, u8, u8, u8), white: (u8, u8, u8, u8)) -> PyResult<()> {
        self.inner
            .tint(
                ColorRgba8::rgba(black.0, black.1, black.2, black.3),
                ColorRgba8::rgba(white.0, white.1, white.2, white.3),
            )
            .map_err(map_pixmap_err)
    }

    /// Converts this pixmap to another [`PyColorSpace`] (releases the GIL).
    fn convert(&self, py: Python<'_>, colorspace: &PyColorSpace) -> PyResult<Self> {
        let src = self.inner.clone();
        let target = colorspace.inner.clone();
        let out = py
            .allow_threads(move || src.convert(&target, ColorParams::default()))
            .map_err(map_pixmap_err)?;
        Ok(Self { inner: out })
    }

    /// Flattens alpha onto white paper, returning an opaque pixmap (releases the GIL).
    fn to_opaque(&self, py: Python<'_>) -> PyResult<Self> {
        let src = self.inner.clone();
        let out = py
            .allow_threads(move || src.to_opaque())
            .map_err(map_pixmap_err)?;
        Ok(Self { inner: out })
    }

    /// Crops this pixmap to `irect`.
    fn crop(&self, irect: PyIRect) -> PyResult<Self> {
        self.inner
            .crop(irect.inner)
            .map(|inner| Self { inner })
            .map_err(map_pixmap_err)
    }

    /// Downsamples by averaging squares of `2^shift` pixels (releases the GIL).
    fn subsample(&self, py: Python<'_>, shift: u8) -> PyResult<Self> {
        let src = self.inner.clone();
        let out = py
            .allow_threads(move || src.subsample(shift))
            .map_err(map_pixmap_err)?;
        Ok(Self { inner: out })
    }

    /// Detects scan skew (up to 15 degrees) and returns a straightened pixmap (releases the GIL).
    fn deskew(&self, py: Python<'_>) -> PyResult<Self> {
        let src = self.inner.clone();
        let out = py
            .allow_threads(move || deskew(&src))
            .map_err(map_pixmap_err)?;
        Ok(Self { inner: out })
    }

    /// Detects a photographed page quadrilateral and perspective-rectifies it into a new pixmap,
    /// or returns `None` when no document quadrilateral is found (releases the GIL).
    fn autowarp(&self, py: Python<'_>) -> PyResult<Option<Self>> {
        let src = self.inner.clone();
        let out = py
            .allow_threads(move || autowarp(&src))
            .map_err(map_pixmap_err)?;
        Ok(out.map(|inner| Self { inner }))
    }

    /// Encodes this pixmap to PNG bytes (releases the GIL).
    fn to_png<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let img = pixmap_to_image_data(&self.inner, false)?;
        let encoded = py
            .allow_threads(move || encode::png(&img))
            .map_err(map_codec_err)?;
        Ok(PyBytes::new(py, &encoded))
    }

    /// Encodes this pixmap to JPEG bytes at `quality` (`1..=100`, releases the GIL).
    #[pyo3(signature = (quality = 85))]
    fn to_jpeg<'py>(&self, py: Python<'py>, quality: u8) -> PyResult<Bound<'py, PyBytes>> {
        let img = pixmap_to_image_data(&self.inner, true)?;
        let q = quality.clamp(1, 100);
        let encoded = py
            .allow_threads(move || encode::jpeg(&img, q))
            .map_err(map_codec_err)?;
        Ok(PyBytes::new(py, &encoded))
    }

    /// PyMuPDF-compatible helper encoding to `"png"` or `"jpeg"`/`"jpg"` bytes.
    #[pyo3(signature = (output = "png", quality = 85))]
    fn tobytes<'py>(
        &self,
        py: Python<'py>,
        output: &str,
        quality: u8,
    ) -> PyResult<Bound<'py, PyBytes>> {
        match output.trim().to_ascii_lowercase().as_str() {
            "png" => self.to_png(py),
            "jpg" | "jpeg" => self.to_jpeg(py, quality),
            other => Err(PyValueError::new_err(format!(
                "unsupported pixmap output format: {other}"
            ))),
        }
    }

    /// Saves this pixmap to `path` (`str` or `os.PathLike`), choosing PNG or JPEG by extension
    /// (releases the GIL).
    #[pyo3(signature = (path, quality = 85))]
    fn save(&self, py: Python<'_>, path: PathBuf, quality: u8) -> PyResult<()> {
        let is_jpeg = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg"));
        let img = pixmap_to_image_data(&self.inner, is_jpeg)?;
        let q = quality.clamp(1, 100);
        py.allow_threads(move || -> PyResult<()> {
            let bytes = if is_jpeg {
                encode::jpeg(&img, q).map_err(map_codec_err)?
            } else {
                encode::png(&img).map_err(map_codec_err)?
            };
            fs::write(path, bytes).map_err(map_io_err)
        })
    }

    fn __bytes__<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        self.samples(py)
    }

    fn __len__(&self) -> usize {
        self.inner.samples().len() * self.inner.format().depth.bytes()
    }

    fn __repr__(&self) -> String {
        format!(
            "Pixmap(width={}, height={}, channels={}, alpha={})",
            self.width(),
            self.height(),
            self.channels(),
            self.has_alpha()
        )
    }
}
