//! Free text and watermarks.

use rupdf_core::{Matrix, Rect};
use rupdf_font::FallbackQuery;

use super::shapes::{box_path, draw_callout, fit_inset};
use super::{Appearances, Look};
use crate::interactive::annotation::Annotation;
use crate::interactive::canvas::{Canvas, Paint};
use crate::interactive::fonts::Fonts;
use crate::interactive::form::form_resources;
use crate::interactive::layout::{Paragraph, TextLayout, TextStyle, lay_out};
use crate::interactive::style::{Color, TextAlign};
use crate::syntax::Edit;

/// The space between the border and the text.
const PADDING: f32 = 2.0;

/// The smallest size that text is shrunk to.
const MIN_SIZE: f32 = 2.0;

/// Returns the largest size up to `max` at which text fits an area.
pub(in crate::interactive) fn fitting(
    fonts: &mut Fonts,
    text: &str,
    style: &TextStyle,
    align: TextAlign,
    area: Rect,
    max: f32,
) -> f32 {
    let mut fits = |size: f32| {
        let style = TextStyle {
            size,
            ..style.clone()
        };
        let layout = lay_out(
            fonts,
            &Paragraph::lines(text, &style, align),
            Some(area.width()),
        );
        layout.height <= area.height() + 0.01 && layout.width <= area.width() + 0.01
    };
    if max <= MIN_SIZE || fits(max) {
        return max;
    }
    let (mut low, mut high) = (MIN_SIZE, max);
    while high - low > 0.25 {
        let middle = low.midpoint(high);
        if fits(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}

/// Turns an area by quarters. Returns the matrix from the turned box, which starts at the origin,
/// and the width and height of the box.
pub(in crate::interactive) fn turned(area: Rect, degrees: f32) -> (Matrix, f32, f32) {
    let (width, height) = (area.width(), area.height());
    match (degrees / 90.0).round().rem_euclid(4.0) as u8 {
        1 => (
            Matrix::new(0.0, 1.0, -1.0, 0.0, area.x1, area.y0),
            height,
            width,
        ),
        2 => (
            Matrix::new(-1.0, 0.0, 0.0, -1.0, area.x1, area.y1),
            width,
            height,
        ),
        3 => (
            Matrix::new(0.0, -1.0, 1.0, 0.0, area.x0, area.y1),
            height,
            width,
        ),
        _ => (Matrix::translate(area.x0, area.y0), width, height),
    }
}

/// Lays out the text of an annotation, rich or plain.
fn lay_out_contents(
    appearances: &mut Appearances,
    edit: &Edit,
    annotation: &Annotation,
    width: Option<f32>,
    scale: f32,
) -> TextLayout {
    let fonts = &mut appearances.fonts;
    let (style, align) = annotation.default_style();
    let align = align.unwrap_or_else(|| annotation.align());
    let paragraphs = if let Some(text) = annotation.rich_text() {
        text.to_paragraphs(fonts, align, scale)
    } else {
        let mut look = style.to_text_style(fonts, scale);
        if annotation.dict().contains_key("DA") && !annotation.dict().contains_key("DS") {
            // The name may be that of a font in the form's resources.
            let font = annotation.default_appearance().font;
            let form = form_resources(edit.file());
            look.face = fonts.named(&edit.file().clone(), &font, &[&form]);
        }
        let contents = annotation
            .contents()
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        Paragraph::lines(&contents, &look, align)
    };
    lay_out(fonts, &paragraphs, width)
}

/// Draws text in a box, with a callout line if there is one.
pub(super) fn draw_free_text(
    appearances: &mut Appearances,
    edit: &mut Edit,
    annotation: &Annotation,
) -> Look {
    let inner = annotation.inner_rect();
    let border = annotation.border();
    // Acrobat draws the border in the color of the default appearance, and so do we.
    let line = annotation.default_appearance().color;
    let fill = annotation.color().unwrap_or(Color::Transparent);
    let half = border.width / 2.0;
    let mut canvas = Canvas::new();
    let mut bounds = inner;
    let callout = draw_callout(&mut canvas, annotation, &border, line);
    if callout.is_valid() {
        bounds = bounds.enclose(callout);
    }
    let paint = Paint::of(fill, line, border.width);
    if paint != Paint::Nothing {
        let path = box_path(&border, fit_inset(inner, half));
        canvas.fill_color(fill);
        canvas.stroke_color(line);
        canvas.line_style(&border);
        canvas.path(&path);
        canvas.paint(paint);
        bounds = bounds.enclose(path.bounds().inset(-half, -half));
    }
    let area = fit_inset(inner, border.width + PADDING);
    let (place, width, height) = turned(area, annotation.rotation());
    let layout = lay_out_contents(appearances, edit, annotation, Some(width), 1.0);
    canvas.save();
    canvas.clip(area);
    canvas.concat(place);
    layout.draw(&mut canvas, &mut appearances.fonts, edit, 0.0, height);
    canvas.restore();
    Look {
        inner: Some(inner),
        ..Look::new(canvas, bounds)
    }
}

/// Draws the contents of a watermark across its rectangle. Without contents, returns `None`.
pub(super) fn draw_watermark(
    appearances: &mut Appearances,
    edit: &mut Edit,
    annotation: &Annotation,
) -> Option<Look> {
    if annotation.contents().is_empty() && annotation.rich_contents().is_none() {
        return None;
    }
    let rect = annotation.rect();
    let mut scale = 1.0;
    let layout = lay_out_contents(appearances, edit, annotation, None, scale);
    let turn = Matrix::rotate(annotation.rotation());
    let covered = turn.transform_rect(Rect::new(0.0, 0.0, layout.width, layout.height));
    if annotation.default_appearance().size <= 0.0 {
        // Without a stated size, the text fills the rectangle.
        let (x, y) = (
            rect.width() / covered.width(),
            rect.height() / covered.height(),
        );
        scale = x.min(y);
        if !scale.is_finite() || scale <= 0.0 {
            scale = 1.0;
        }
    }
    let layout = lay_out_contents(appearances, edit, annotation, None, scale);
    let mut canvas = Canvas::new();
    let center = Matrix::translate(rect.x0.midpoint(rect.x1), rect.y0.midpoint(rect.y1));
    canvas.clip(rect);
    canvas.concat(turn.concat(center));
    let (left, top) = (-layout.width / 2.0, layout.height / 2.0);
    layout.draw(&mut canvas, &mut appearances.fonts, edit, left, top);
    Some(Look::new(canvas, rect))
}

/// Draws one line of bold text that fills an area.
pub(super) fn draw_label(
    appearances: &mut Appearances,
    edit: &mut Edit,
    canvas: &mut Canvas,
    text: &str,
    area: Rect,
    color: Color,
) {
    let query = FallbackQuery {
        weight: 700,
        ..FallbackQuery::default()
    };
    let fonts = &mut appearances.fonts;
    let mut style = TextStyle::new(fonts.find("Helvetica", &query), 10.0, color);
    let layout = lay_out(
        fonts,
        &Paragraph::lines(text, &style, TextAlign::Center),
        None,
    );
    let scale = (area.width() / layout.width).min(area.height() / layout.height);
    if !scale.is_finite() || scale <= 0.0 {
        return;
    }
    style.size *= scale;
    let layout = lay_out(
        fonts,
        &Paragraph::lines(text, &style, TextAlign::Center),
        None,
    );
    let left = area.x0.midpoint(area.x1) - layout.width / 2.0;
    let top = area.y0.midpoint(area.y1) + layout.height / 2.0;
    layout.draw(canvas, fonts, edit, left, top);
}

#[cfg(test)]
mod tests {
    use rupdf_core::Point;

    use super::*;

    #[test]
    fn turned_boxes_cover_their_area() {
        let area = Rect::new(10.0, 20.0, 40.0, 100.0);
        for degrees in [0.0, 90.0, 180.0, 270.0, -90.0] {
            let (matrix, width, height) = turned(area, degrees);
            let covered = matrix.transform_rect(Rect::new(0.0, 0.0, width, height));
            assert_eq!(covered, area, "{degrees}");
        }
        // At 90 degrees the text runs up along the right side of its lines.
        let (matrix, ..) = turned(area, 90.0);
        assert_eq!(
            matrix.transform_point(Point::new(5.0, 0.0)),
            Point::new(40.0, 25.0)
        );
    }
}
