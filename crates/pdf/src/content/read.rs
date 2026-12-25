//! Small readers for values inside PDF dictionaries.

use rupdf_core::{Matrix, Rect};

use super::operation::real;
use crate::syntax::{Dict, File, Name, Object};

/// Returns a named resource as it is listed, which is usually a reference.
pub(super) fn lookup(file: &File, resources: &Dict, kind: &str, name: &Name) -> Option<Object> {
    let kind = file.get(resources, kind);
    let object = kind.as_dict()?.get_bytes(name.as_bytes())?;
    (!object.is_null()).then(|| object.clone())
}

/// Returns the numbers of an array, leaving out everything else.
pub(super) fn numbers(file: &File, array: &[Object]) -> Vec<f32> {
    array
        .iter()
        .filter_map(|item| real(&file.resolve(item)))
        .collect()
}

/// Returns the numbers of an array entry of a dictionary.
pub(super) fn number_array(file: &File, dict: &Dict, key: &str) -> Option<Vec<f32>> {
    file.get(dict, key)
        .as_array()
        .map(|array| numbers(file, array))
}

/// Returns the number at `key`.
pub(super) fn number(file: &File, dict: &Dict, key: &str) -> Option<f32> {
    real(&file.get(dict, key))
}

/// Returns the matrix at `key`.
pub(super) fn matrix(file: &File, dict: &Dict, key: &str) -> Option<Matrix> {
    let [a, b, c, d, e, f] = *number_array(file, dict, key)?.first_chunk::<6>()?;
    Some(Matrix::new(a, b, c, d, e, f))
}

/// Returns the rectangle at `key`, which may have no area.
pub(super) fn rect(file: &File, dict: &Dict, key: &str) -> Option<Rect> {
    let [x0, y0, x1, y1] = *number_array(file, dict, key)?.first_chunk::<4>()?;
    Some(Rect::new(x0, y0, x1, y1))
}

/// Returns the text at `key`.
pub(super) fn text(file: &File, dict: &Dict, key: &str) -> Option<String> {
    let value = file.get(dict, key);
    value.as_string().map(|text| text.to_text())
}

/// Returns the name at `key`.
pub(super) fn name(file: &File, dict: &Dict, key: &str) -> Option<Name> {
    file.get(dict, key).as_name().cloned()
}
