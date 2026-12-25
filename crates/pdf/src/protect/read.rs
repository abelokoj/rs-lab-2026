//! Small readers for values inside PDF dictionaries, and writers for the same values.

use std::sync::Arc;

use rupdf_core::{Matrix, Rect};

use super::ProtectError;
use crate::syntax::{Dict, File, Object, Page, SyntaxError};

/// Reads a finite number.
pub(super) fn real(object: &Object) -> Option<f32> {
    let value = object.as_f64()? as f32;
    value.is_finite().then_some(value)
}

/// Returns the numbers of an array entry, leaving out everything else.
pub(super) fn numbers(file: &File, dict: &Dict, key: &str) -> Vec<f32> {
    let array = file.get(dict, key);
    let array = array.as_array().unwrap_or_default();
    array
        .iter()
        .filter_map(|item| real(&file.resolve(item)))
        .collect()
}

/// Returns the rectangle at `key`, which may have no area.
pub(super) fn rect(file: &File, dict: &Dict, key: &str) -> Option<Rect> {
    let [x0, y0, x1, y1] = *numbers(file, dict, key).first_chunk::<4>()?;
    Some(Rect::new(x0, y0, x1, y1))
}

/// Returns the matrix at `key`, or the identity.
pub(super) fn matrix(file: &File, dict: &Dict, key: &str) -> Matrix {
    match numbers(file, dict, key)[..] {
        [a, b, c, d, e, f, ..] => Matrix::new(a, b, c, d, e, f),
        _ => Matrix::IDENTITY,
    }
}

/// Returns the text at `key`.
pub(super) fn text(file: &File, dict: &Dict, key: &str) -> Option<String> {
    let value = file.get(dict, key);
    value.as_string().map(|text| text.to_text())
}

/// Returns the name at `key` as text.
pub(super) fn name(file: &File, dict: &Dict, key: &str) -> Option<String> {
    let value = file.get(dict, key);
    value.as_name().map(|name| name.to_text().into_owned())
}

/// Returns the integer at `key`.
pub(super) fn int(file: &File, dict: &Dict, key: &str) -> Option<i64> {
    file.get(dict, key).as_int()
}

/// Returns a copy of the dictionary at `key`, or an empty one.
pub(super) fn dict(file: &File, dict: &Dict, key: &str) -> Dict {
    let value = file.get(dict, key);
    value.as_dict().cloned().unwrap_or_default()
}

/// Returns the items of the array at `key` as stored.
pub(super) fn array(file: &File, dict: &Dict, key: &str) -> Vec<Object> {
    match file.get(dict, key) {
        Object::Array(items) => Vec::clone(&items),
        _ => Vec::new(),
    }
}

/// Makes an array of numbers, writing whole ones as integers.
pub(super) fn number_array(numbers: impl IntoIterator<Item = f32>) -> Object {
    let numbers = numbers.into_iter().map(number);
    Object::from(numbers.collect::<Vec<Object>>())
}

/// Makes a number, writing a whole one as an integer.
pub(super) fn number(number: f32) -> Object {
    // Whole numbers of this size are exact in both types.
    if number.fract() == 0.0 && number.abs() < 8_000_000.0 {
        Object::from(number as i64)
    } else {
        // Through text, so that 0.1 does not become 0.10000000149011612.
        let shortest = number.to_string().parse::<f64>();
        Object::from(shortest.unwrap_or_else(|_| f64::from(number)))
    }
}

pub(super) fn rect_object(rect: Rect) -> Object {
    number_array([rect.x0, rect.y0, rect.x1, rect.y1])
}

/// Converts a length or count to the integer PDF stores.
pub(super) fn count(count: usize) -> Object {
    Object::from(i64::try_from(count).unwrap_or(i64::MAX))
}

/// Returns the resources of a page, which may be inherited.
pub(super) fn page_resources(file: &File, page: &Page) -> Arc<Dict> {
    let resources = page.attribute("Resources");
    match resources.map(|resources| file.resolve(resources)) {
        Some(Object::Dict(resources)) => resources,
        _ => Arc::default(),
    }
}

/// Returns the decoded content of a page.
pub(super) fn page_content(file: &File, page: &Page) -> Result<Vec<u8>, ProtectError> {
    let contents = file.get(page.dict(), "Contents");
    let parts = match &contents {
        Object::Array(parts) => parts.as_slice(),
        single => std::slice::from_ref(single),
    };
    let mut content = Vec::new();
    for part in parts {
        if let Object::Stream(stream) = file.resolve(part) {
            let data = file.stream_bytes(&stream).data;
            if content.len() + data.len() > file.limits().max_decoded_stream {
                return Err(ProtectError::LimitExceeded("page content"));
            }
            content.extend_from_slice(&data);
            content.push(b'\n');
        }
    }
    Ok(content)
}

/// Returns the pages to work on: those asked for, or all.
pub(super) fn page_list(file: &File, pages: Option<&[usize]>) -> Result<Vec<usize>, ProtectError> {
    let count = file.page_count();
    let pages = pages.map_or_else(|| (0..count).collect(), <[usize]>::to_vec);
    match pages.iter().find(|index| **index >= count) {
        Some(&index) => Err(SyntaxError::PageOutOfRange { index, count }.into()),
        None => Ok(pages),
    }
}
