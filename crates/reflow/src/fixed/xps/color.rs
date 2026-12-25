//! The color syntax of XPS.

use rupdf_color::{ColorParams, ColorSpace, Converter};
use rupdf_display::Paint;

use super::assets::Assets;
use crate::fixed::geometry::numbers;
use crate::fixed::gradient::to_srgb;
use crate::fixed::uri;

impl Assets {
    /// Reads a color as sRGB, as `scRGB`, or with a color profile.
    ///
    /// Unusable colors are reported and leave nothing to paint.
    pub(super) fn color(&self, text: &str, base: &str) -> Option<Paint> {
        let text = text.trim();
        let paint = if let Some(digits) = text.strip_prefix('#') {
            hex(digits)
        } else if let Some(values) = text.strip_prefix("sc#") {
            sc_rgb(&numbers(values))
        } else if let Some(values) = text.strip_prefix("ContextColor") {
            self.context_color(values.trim_start(), base)
        } else {
            None
        };
        if paint.is_none() {
            self.diagnostics
                .warn(format!("{base}: color {text:?} is not usable"));
        }
        paint
    }

    fn context_color(&self, text: &str, base: &str) -> Option<Paint> {
        let (profile, values) = text.split_once(char::is_whitespace)?;
        let values = numbers(values);
        let (&alpha, components) = values.split_first()?;
        if components.is_empty() {
            return None;
        }
        let part = uri::resolve(base, profile)?;
        let space = self.color_space(&part, components.len())?;
        let ranges = (0..components.len()).map(|index| space.component_range(index));
        // Values run from 0 to 1 whatever the profile measures.
        let components: Vec<f32> = components
            .iter()
            .zip(ranges)
            .map(|(value, (low, high))| low + value.clamp(0.0, 1.0) * (high - low))
            .collect();
        Some(Paint::new(space, components).with_alpha(alpha.clamp(0.0, 1.0)))
    }
}

/// Converts a paint for use in a gradient.
pub(super) fn to_rgb(paint: &Paint) -> [f32; 3] {
    let mut color = [0.0; 3];
    // A profile that was accepted can also be converted from; black stands for the impossible.
    if let Ok(converter) = Converter::new(
        &paint.space,
        &ColorSpace::device_rgb(),
        ColorParams::default(),
    ) {
        converter.convert(&paint.components, &mut color);
    }
    color
}

fn hex(digits: &str) -> Option<Paint> {
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    let [alpha, red, green, blue] = value.to_be_bytes().map(|byte| f32::from(byte) / 255.0);
    let paint = Paint::rgb(red, green, blue);
    match digits.len() {
        6 => Some(paint),
        8 => Some(paint.with_alpha(alpha)),
        _ => None,
    }
}

fn sc_rgb(values: &[f32]) -> Option<Paint> {
    let (alpha, colors) = match *values {
        [red, green, blue] => (1.0, [red, green, blue]),
        [alpha, red, green, blue] => (alpha, [red, green, blue]),
        _ => return None,
    };
    let [red, green, blue] = colors.map(|light| to_srgb(light.clamp(0.0, 1.0)));
    Some(Paint::rgb(red, green, blue).with_alpha(alpha.clamp(0.0, 1.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_are_read() {
        let read =
            |paint: Option<Paint>| paint.map(|paint| (paint.components.to_vec(), paint.alpha));
        assert_eq!(read(hex("FF0000")), Some((vec![1.0, 0.0, 0.0], 1.0)));
        assert_eq!(read(hex("0000ff00")), Some((vec![0.0, 1.0, 0.0], 0.0)));
        assert_eq!(read(hex("+f0000")), None);
        assert_eq!(read(hex("fff")), None);
        assert_eq!(
            read(sc_rgb(&[0.5, 1.0, -1.0, 2.0])),
            Some((vec![1.0, 0.0, 1.0], 0.5))
        );
        assert_eq!(read(sc_rgb(&[1.0])), None);
    }
}
