//! Small readers and writers for values inside dictionaries.

use rupdf_core::{Matrix, Point, Rect};

use crate::syntax::{Dict, File, Name, ObjRef, Object, PdfString};

/// Coordinates beyond this are damage; the largest page is 14,400 units of 75,000 user units.
const MAX_COORDINATE: f64 = 1e7;

/// Numbers read from one array. A long ink stroke has some thousands.
const MAX_NUMBERS: usize = 1 << 20;

/// Returns the value of a number, limited to what coordinates may be.
pub(super) fn real(object: &Object) -> Option<f32> {
    let value = object.as_f64().filter(|value| value.is_finite())?;
    Some(value.clamp(-MAX_COORDINATE, MAX_COORDINATE) as f32)
}

pub(super) fn number(file: &File, dict: &Dict, key: &str) -> Option<f32> {
    real(&file.get(dict, key))
}

/// Returns the numbers of an array, with 0 for everything else.
pub(super) fn numbers(file: &File, object: &Object) -> Vec<f32> {
    let array = file.resolve(object);
    let items = array.as_array().unwrap_or_default().iter();
    items
        .take(MAX_NUMBERS)
        .map(|item| real(&file.resolve(item)).unwrap_or(0.0))
        .collect()
}

pub(super) fn points(numbers: &[f32]) -> Vec<Point> {
    let (pairs, _) = numbers.as_chunks::<2>();
    pairs.iter().map(|&[x, y]| Point::new(x, y)).collect()
}

/// Returns the rectangle at `key`, which may have no area.
pub(super) fn rect(file: &File, dict: &Dict, key: &str) -> Option<Rect> {
    let numbers = numbers(file, dict.get(key)?);
    let [x0, y0, x1, y1] = *numbers.first_chunk::<4>()?;
    Some(Rect::new(x0, y0, x1, y1))
}

pub(super) fn matrix(file: &File, dict: &Dict, key: &str) -> Option<Matrix> {
    let numbers = numbers(file, dict.get(key)?);
    let [a, b, c, d, e, f] = *numbers.first_chunk::<6>()?;
    Some(Matrix::new(a, b, c, d, e, f))
}

/// Returns a text string, or a text stream.
pub(super) fn text(file: &File, dict: &Dict, key: &str) -> Option<String> {
    text_of(file, dict.get(key)?)
}

pub(super) fn text_of(file: &File, object: &Object) -> Option<String> {
    match file.resolve(object) {
        Object::String(text) => Some(text.to_text()),
        Object::Stream(stream) => Some(PdfString::new(file.stream_bytes(&stream).data).to_text()),
        _ => None,
    }
}

pub(super) fn name(file: &File, dict: &Dict, key: &str) -> Option<Name> {
    file.get(dict, key).as_name().cloned()
}

pub(super) fn name_text(file: &File, dict: &Dict, key: &str) -> Option<String> {
    name(file, dict, key).map(|name| name.to_text().into_owned())
}

pub(super) fn bool(file: &File, dict: &Dict, key: &str) -> Option<bool> {
    file.get(dict, key).as_bool()
}

/// Returns a dictionary value, or an empty one.
pub(super) fn dict(file: &File, dict: &Dict, key: &str) -> Dict {
    let value = file.get(dict, key);
    value.as_dict().cloned().unwrap_or_default()
}

pub(super) fn reference(dict: &Dict, key: &str) -> Option<ObjRef> {
    dict.get(key).and_then(Object::as_reference)
}

/// Writes a coordinate with four decimals at most, which hides the noise of `f32`.
pub(super) fn num(value: f32) -> Object {
    const PRECISION: f64 = 1e4;
    if !value.is_finite() {
        return Object::Int(0);
    }
    let value = f64::from(value).clamp(-MAX_COORDINATE, MAX_COORDINATE);
    let value = (value * PRECISION).round() / PRECISION;
    if value.fract() == 0.0 {
        Object::Int(value as i64)
    } else {
        Object::from(value)
    }
}

pub(super) fn array(values: impl IntoIterator<Item = f32>) -> Object {
    values.into_iter().map(num).collect::<Vec<_>>().into()
}

pub(super) fn point_array(points: &[Point]) -> Object {
    array(points.iter().flat_map(|point| [point.x, point.y]))
}

pub(super) fn rect_array(rect: Rect) -> Object {
    array([rect.x0, rect.y0, rect.x1, rect.y1])
}

pub(super) fn text_object(text: &str) -> Object {
    PdfString::from_text(text).into()
}

/// Returns whether two values are the same to a reader; numbers may differ by rounding.
pub(super) fn same(a: &Object, b: &Object) -> bool {
    match (a, b) {
        (Object::Array(a), Object::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same(a, b))
        }
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() <= 1e-4,
            _ => a == b,
        },
    }
}
