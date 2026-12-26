//! Marshaling helpers between JNI types, geometry primitives, and JSON DTOs.

use jni::Env;
use jni::objects::{JByteArray, JFloatArray, JIntArray, JLongArray, JObjectArray, JString};
use jni::sys::{jfloat, jint, jlong};
use rupdf_color::{BlackPoint, ColorParams, ColorSpace, Overprint, RenderingIntent};
use rupdf_core::{IntRect, Matrix, Point, Quad, Rect};
use rupdf_display::{Destination, DestinationView, Link, LinkTarget, OutlineItem};
use serde::{Deserialize, Serialize};

use crate::error::{BindingResult, JniBindingError};

/// Reads a required non-null Java `String` into an owned Rust `String`.
///
/// # Errors
///
/// Returns [`JniBindingError::InvalidArgument`] if `value` is null, or a JNI error if decoding fails.
pub fn read_string(env: &Env<'_>, value: &JString<'_>, name: &str) -> BindingResult<String> {
    if value.is_null() {
        return Err(JniBindingError::InvalidArgument(format!(
            "{name} must not be null"
        )));
    }
    Ok(value.try_to_string(env)?)
}

/// Reads a nullable Java `String` into `Option<String>`.
///
/// # Errors
///
/// Returns a JNI error if reading a non-null string fails.
pub fn read_opt_string(env: &Env<'_>, value: &JString<'_>) -> BindingResult<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(value.try_to_string(env)?))
}

/// Allocates a Java `String` from a Rust `&str`.
///
/// # Errors
///
/// Returns a JNI error if string allocation fails.
pub fn new_jstring<'local>(env: &mut Env<'local>, text: &str) -> BindingResult<JString<'local>> {
    Ok(JString::from_str(env, text)?)
}

/// Serializes any [`Serialize`] value as JSON and returns it as a Java `String`.
///
/// # Errors
///
/// Returns a JSON or JNI error if serialization or allocation fails.
pub fn to_json_jstring<'local, T: Serialize>(
    env: &mut Env<'local>,
    value: &T,
) -> BindingResult<JString<'local>> {
    let json = serde_json::to_string(value)?;
    new_jstring(env, &json)
}

/// Reads a required Java `byte[]` into a `Vec<u8>`.
///
/// # Errors
///
/// Returns [`JniBindingError::InvalidArgument`] if null, or a JNI error on copy failure.
pub fn read_bytes(env: &Env<'_>, arr: &JByteArray<'_>, name: &str) -> BindingResult<Vec<u8>> {
    if arr.is_null() {
        return Err(JniBindingError::InvalidArgument(format!(
            "{name} must not be null"
        )));
    }
    Ok(env.convert_byte_array(arr)?)
}

/// Reads a required Java `float[]` into a `Vec<f32>`.
///
/// # Errors
///
/// Returns [`JniBindingError::InvalidArgument`] if null, or a JNI error on copy failure.
pub fn read_floats(env: &Env<'_>, arr: &JFloatArray<'_>, name: &str) -> BindingResult<Vec<f32>> {
    if arr.is_null() {
        return Err(JniBindingError::InvalidArgument(format!(
            "{name} must not be null"
        )));
    }
    let len = arr.len(env)?;
    let mut out = vec![0.0_f32; len];
    if !out.is_empty() {
        arr.get_region(env, 0, &mut out)?;
    }
    Ok(out)
}

/// Reads a required Java `int[]` into a `Vec<i32>`.
///
/// # Errors
///
/// Returns [`JniBindingError::InvalidArgument`] if null, or a JNI error on copy failure.
pub fn read_ints(env: &Env<'_>, arr: &JIntArray<'_>, name: &str) -> BindingResult<Vec<i32>> {
    if arr.is_null() {
        return Err(JniBindingError::InvalidArgument(format!(
            "{name} must not be null"
        )));
    }
    let len = arr.len(env)?;
    let mut out = vec![0_i32; len];
    if !out.is_empty() {
        arr.get_region(env, 0, &mut out)?;
    }
    Ok(out)
}

/// Allocates a Java `float[]` populated from `values`.
///
/// # Errors
///
/// Returns a JNI error if array creation or writing fails.
pub fn new_float_array<'local>(
    env: &mut Env<'local>,
    values: &[jfloat],
) -> BindingResult<JFloatArray<'local>> {
    let arr = JFloatArray::new(env, values.len())?;
    if !values.is_empty() {
        arr.set_region(env, 0, values)?;
    }
    Ok(arr)
}

/// Allocates a Java `int[]` populated from `values`.
///
/// # Errors
///
/// Returns a JNI error if array creation or writing fails.
pub fn new_int_array<'local>(
    env: &mut Env<'local>,
    values: &[jint],
) -> BindingResult<JIntArray<'local>> {
    let arr = JIntArray::new(env, values.len())?;
    if !values.is_empty() {
        arr.set_region(env, 0, values)?;
    }
    Ok(arr)
}

/// Allocates a Java `long[]` populated from `values`.
///
/// # Errors
///
/// Returns a JNI error if array creation or writing fails.
pub fn new_long_array<'local>(
    env: &mut Env<'local>,
    values: &[jlong],
) -> BindingResult<JLongArray<'local>> {
    let arr = JLongArray::new(env, values.len())?;
    if !values.is_empty() {
        arr.set_region(env, 0, values)?;
    }
    Ok(arr)
}

/// Allocates a Java `String[]` populated from `items`.
///
/// # Errors
///
/// Returns a JNI error if array creation or element setting fails.
pub fn new_string_array<'local, S: AsRef<str>>(
    env: &mut Env<'local>,
    items: &[S],
) -> BindingResult<JObjectArray<'local, JString<'local>>> {
    let empty = JString::from_str(env, "")?;
    let arr = JObjectArray::<JString>::new(env, items.len(), &empty)?;
    for (idx, item) in items.iter().enumerate() {
        let s = JString::from_str(env, item.as_ref())?;
        arr.set_element(env, idx, &s)?;
    }
    Ok(arr)
}

/// Allocates a Java `byte[]` populated from `bytes`.
///
/// # Errors
///
/// Returns a JNI error if array creation or writing fails.
pub fn new_byte_array<'local>(
    env: &mut Env<'local>,
    bytes: &[u8],
) -> BindingResult<JByteArray<'local>> {
    Ok(env.byte_array_from_slice(bytes)?)
}

/// Converts a `[x0, y0, x1, y1]` tuple into a [`Rect`].
#[must_use]
pub fn rect_from_coords(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
    Rect::new(x0, y0, x1, y1)
}

/// Converts a [`Rect`] into `[x0, y0, x1, y1]`.
#[must_use]
pub const fn rect_to_array(rect: Rect) -> [f32; 4] {
    [rect.x0, rect.y0, rect.x1, rect.y1]
}

/// Converts an [`IntRect`] into `[x0, y0, x1, y1]`.
#[must_use]
pub const fn irect_to_array(rect: IntRect) -> [i32; 4] {
    [rect.x0, rect.y0, rect.x1, rect.y1]
}

/// Converts six floats into a [`Matrix`].
#[must_use]
pub const fn matrix_from_coords(a: f32, b: f32, c: f32, d: f32, e: f32, f: f32) -> Matrix {
    Matrix::new(a, b, c, d, e, f)
}

/// Converts a [`Quad`] into `[ul_x, ul_y, ur_x, ur_y, ll_x, ll_y, lr_x, lr_y]`.
#[must_use]
pub const fn quad_to_array(q: Quad) -> [f32; 8] {
    [
        q.ul.x, q.ul.y, q.ur.x, q.ur.y, q.ll.x, q.ll.y, q.lr.x, q.lr.y,
    ]
}

/// Converts eight floats into a [`Quad`].
#[must_use]
pub const fn quad_from_slice(v: &[f32; 8]) -> Quad {
    Quad {
        ul: Point::new(v[0], v[1]),
        ur: Point::new(v[2], v[3]),
        ll: Point::new(v[4], v[5]),
        lr: Point::new(v[6], v[7]),
    }
}

/// Decodes integer color-space codes (`0`=Gray, `1`=RGB, `2`=BGR, `3`=CMYK) into a [`ColorSpace`].
#[must_use]
pub fn color_space_from_code(code: i32) -> ColorSpace {
    match code {
        0 => ColorSpace::device_gray(),
        2 => ColorSpace::device_bgr(),
        3 => ColorSpace::device_cmyk(),
        _ => ColorSpace::device_rgb(),
    }
}

/// Decodes integer color parameters into a [`ColorParams`].
#[must_use]
pub const fn color_params_from_codes(
    intent: i32,
    black_point: bool,
    overprint: i32,
) -> ColorParams {
    let intent = match intent {
        0 => RenderingIntent::Perceptual,
        2 => RenderingIntent::Saturation,
        3 => RenderingIntent::AbsoluteColorimetric,
        _ => RenderingIntent::RelativeColorimetric,
    };
    let black_point = if black_point {
        BlackPoint::On
    } else {
        BlackPoint::Off
    };
    let overprint = match overprint {
        1 => Overprint::On,
        2 => Overprint::OnPreserveZero,
        _ => Overprint::Off,
    };
    ColorParams {
        intent,
        black_point,
        overprint,
    }
}

/// Serializable DTO representing a [`LinkDestination`](rupdf_display::Destination) or target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkTargetDto {
    /// Target kind: `"internal"`, `"uri"`, `"file"`, `"attachment"`, `"named"`, `"command"`, `"launch"`, `"script"`.
    pub kind: String,
    /// Target URI or string payload if applicable.
    pub uri: Option<String>,
    /// 0-based target page if internal.
    pub page: Option<usize>,
    /// View mode for internal destinations.
    pub view: Option<String>,
    /// Optional x coordinate.
    pub x: Option<f32>,
    /// Optional y coordinate.
    pub y: Option<f32>,
    /// Optional zoom factor.
    pub zoom: Option<f32>,
    /// Optional fit rectangle `[x0, y0, x1, y1]`.
    pub area: Option<[f32; 4]>,
}

impl LinkTargetDto {
    /// Converts a [`Destination`] into a [`LinkTargetDto`].
    #[must_use]
    pub fn from_destination(dest: Destination) -> Self {
        let (view, x, y, zoom, area) = match dest.view {
            DestinationView::Position { x, y, zoom } => ("xyz".to_owned(), x, y, zoom, None),
            DestinationView::Fit => ("fit".to_owned(), None, None, None, None),
            DestinationView::FitWidth(top) => ("fith".to_owned(), None, top, None, None),
            DestinationView::FitHeight(left) => ("fitv".to_owned(), left, None, None, None),
            DestinationView::FitArea(rect) => (
                "fitr".to_owned(),
                None,
                None,
                None,
                Some(rect_to_array(rect)),
            ),
            _ => ("fit".to_owned(), None, None, None, None),
        };
        Self {
            kind: "internal".to_owned(),
            uri: Some(format!("#page={}", dest.page + 1)),
            page: Some(dest.page),
            view: Some(view),
            x,
            y,
            zoom,
            area,
        }
    }

    /// Converts a [`LinkTarget`] into a [`LinkTargetDto`].
    #[must_use]
    pub fn from_link_target(target: &LinkTarget) -> Self {
        match target {
            LinkTarget::Internal(dest) => Self::from_destination(*dest),
            LinkTarget::Uri(uri) => Self {
                kind: "uri".to_owned(),
                uri: Some(uri.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::File { path, .. } => Self {
                kind: "file".to_owned(),
                uri: Some(path.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Attachment { name, .. } => Self {
                kind: "attachment".to_owned(),
                uri: Some(name.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Named(name) => Self {
                kind: "named".to_owned(),
                uri: Some(name.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Command(cmd) => Self {
                kind: "command".to_owned(),
                uri: Some(cmd.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Launch(cmd) => Self {
                kind: "launch".to_owned(),
                uri: Some(cmd.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Script(src) => Self {
                kind: "script".to_owned(),
                uri: Some(src.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            _ => Self {
                kind: "unknown".to_owned(),
                uri: None,
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
        }
    }
    /// Converts this DTO back into a [`LinkTarget`].
    #[must_use]
    pub fn to_link_target(&self) -> Option<LinkTarget> {
        match self.kind.as_str() {
            "internal" => {
                let page = self.page?;
                let view = match self.view.as_deref().unwrap_or("fit") {
                    "xyz" => DestinationView::Position {
                        x: self.x,
                        y: self.y,
                        zoom: self.zoom,
                    },
                    "fith" | "fitbh" => DestinationView::FitWidth(self.y),
                    "fitv" | "fitbv" => DestinationView::FitHeight(self.x),
                    "fitr" => {
                        let a = self.area.unwrap_or([0.0, 0.0, 0.0, 0.0]);
                        DestinationView::FitArea(rect_from_coords(a[0], a[1], a[2], a[3]))
                    }
                    _ => DestinationView::Fit,
                };
                Some(LinkTarget::Internal(Destination { page, view }))
            }
            "uri" => self.uri.clone().map(LinkTarget::Uri),
            "named" => self.uri.clone().map(LinkTarget::Named),
            _ => self.uri.clone().map(LinkTarget::Uri),
        }
    }
}

/// Serializable DTO for a page [`Link`].
#[derive(Debug, Clone, Serialize)]
pub struct LinkDto {
    /// Combined bounding rectangle `[x0, y0, x1, y1]`.
    pub bounds: [f32; 4],
    /// Individual quadrilaterals for multi-line links.
    pub quads: Vec<[f32; 8]>,
    /// Resolved target.
    pub target: LinkTargetDto,
    /// Optional accessibility description.
    pub description: Option<String>,
}

impl LinkDto {
    /// Converts a [`Link`] into a [`LinkDto`].
    #[must_use]
    pub fn from_link(link: &Link) -> Self {
        let bounds = link
            .areas
            .iter()
            .fold(Rect::INVALID, |acc, q| acc.enclose(q.bounds()));
        let bounds = if bounds.is_valid() {
            rect_to_array(bounds)
        } else {
            [0.0; 4]
        };
        Self {
            bounds,
            quads: link.areas.iter().copied().map(quad_to_array).collect(),
            target: LinkTargetDto::from_link_target(&link.target),
            description: link.description.clone(),
        }
    }
}

/// Serializable DTO for a document [`OutlineItem`] tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutlineDto {
    /// Display title.
    pub title: String,
    /// Optional target.
    pub target: Option<LinkTargetDto>,
    /// Whether children are initially expanded.
    #[serde(default = "default_true")]
    pub open: bool,
    /// Bold flag.
    #[serde(default)]
    pub bold: bool,
    /// Italic flag.
    #[serde(default)]
    pub italic: bool,
    /// Optional RGB color `[r, g, b]`.
    #[serde(default)]
    pub color: Option<[f32; 3]>,
    /// Child outline items.
    #[serde(default)]
    pub children: Vec<Self>,
}

const fn default_true() -> bool {
    true
}

impl OutlineDto {
    /// Converts an [`OutlineItem`] into an [`OutlineDto`].
    #[must_use]
    pub fn from_item(item: &OutlineItem) -> Self {
        Self {
            title: item.title.clone(),
            target: item.target.as_ref().map(LinkTargetDto::from_link_target),
            open: item.open,
            bold: item.bold,
            italic: item.italic,
            color: item.color,
            children: item.children.iter().map(Self::from_item).collect(),
        }
    }

    /// Converts an [`OutlineDto`] back into an [`OutlineItem`].
    #[must_use]
    pub fn to_item(&self) -> OutlineItem {
        OutlineItem {
            title: self.title.clone(),
            target: self.target.as_ref().and_then(LinkTargetDto::to_link_target),
            open: self.open,
            bold: self.bold,
            italic: self.italic,
            color: self.color,
            children: self.children.iter().map(Self::to_item).collect(),
        }
    }
}

/// Converts a 0-based `i32` index from Java into `usize`, rejecting negative numbers.
///
/// # Errors
///
/// Returns [`JniBindingError::InvalidArgument`] if `value < 0`.
pub fn index_from_jint(value: jint, name: &str) -> BindingResult<usize> {
    usize::try_from(value)
        .map_err(|_| JniBindingError::InvalidArgument(format!("{name} must be non-negative")))
}

/// Converts a `usize` count into `jint`, saturating at `i32::MAX`.
#[must_use]
pub fn usize_to_jint(value: usize) -> jint {
    jint::try_from(value).unwrap_or(jint::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_space_and_params_decode_accurately() {
        assert_eq!(color_space_from_code(0).components(), 1);
        assert_eq!(color_space_from_code(1).components(), 3);
        assert_eq!(color_space_from_code(2).components(), 3);
        assert_eq!(color_space_from_code(3).components(), 4);

        let params = color_params_from_codes(0, false, 2);
        assert_eq!(params.intent, RenderingIntent::Perceptual);
        assert_eq!(params.black_point, BlackPoint::Off);
        assert_eq!(params.overprint, Overprint::OnPreserveZero);
    }

    #[test]
    fn geometry_round_trips() {
        let q = quad_from_slice(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        assert_eq!(quad_to_array(q), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        assert!(index_from_jint(-1, "page").is_err());
        assert_eq!(index_from_jint(5, "page").expect("valid"), 5);
    }
}
