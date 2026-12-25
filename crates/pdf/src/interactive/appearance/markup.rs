//! Marked text, carets, and marks for redaction.

use rupdf_core::{Path, Point, Quad, Rect};
use rupdf_display::BlendMode;
use rupdf_font::FallbackQuery;

use super::text::fitting;
use super::{Appearances, Look};
use crate::interactive::annotation::{Annotation, AnnotationKind, upright_quad};
use crate::interactive::canvas::{Canvas, Paint, polyline};
use crate::interactive::layout::{Paragraph, TextStyle, lay_out};
use crate::interactive::style::{Border, Color};
use crate::syntax::Edit;

/// Teeth in the jagged line below one area.
const MAX_TEETH: f32 = 5000.0;

/// Copies of a repeated overlay text in one area.
const MAX_COPIES: usize = 10_000;

/// Returns the point at a fraction of the width and height of an area.
fn inside(quad: &Quad, x: f32, y: f32) -> Point {
    let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let low = Point::new(mix(quad.ll.x, quad.lr.x, x), mix(quad.ll.y, quad.lr.y, x));
    let high = Point::new(mix(quad.ul.x, quad.ur.x, x), mix(quad.ul.y, quad.ur.y, x));
    Point::new(mix(low.x, high.x, y), mix(low.y, high.y, y))
}

/// Returns the length of the left side and of the lower side.
fn size(quad: &Quad) -> (f32, f32) {
    let height = (quad.ul.x - quad.ll.x).hypot(quad.ul.y - quad.ll.y);
    let width = (quad.lr.x - quad.ll.x).hypot(quad.lr.y - quad.ll.y);
    (height, width)
}

/// Returns the marked areas; without any, the whole annotation is one.
fn areas(annotation: &Annotation) -> Vec<Quad> {
    let mut quads = annotation.quads();
    if quads.is_empty() {
        quads.push(upright_quad(annotation.rect()));
    }
    quads
}

fn outline(quad: &Quad) -> Path {
    let mut path = polyline(&[quad.ll, quad.lr, quad.ur, quad.ul]);
    path.close();
    path
}

/// Draws highlighted, underlined, or struck-out text.
pub(super) fn draw_text_markup(annotation: &Annotation, kind: AnnotationKind) -> Look {
    let quads = areas(annotation);
    let mut canvas = Canvas::new();
    let mut bounds = Rect::INVALID;
    if kind == AnnotationKind::Highlight {
        let color = annotation.color().unwrap_or(Color::Rgb([1.0, 1.0, 0.0]));
        canvas.fill_color(color);
        for quad in &quads {
            canvas.path(&outline(quad));
            bounds = bounds.enclose(quad.bounds());
        }
        canvas.paint(if color.is_transparent() {
            Paint::Nothing
        } else {
            Paint::Fill
        });
        return Look {
            // The text below stays readable. An annotation can state another mode.
            blend: if annotation.blend_mode().is_some() {
                BlendMode::Normal
            } else {
                BlendMode::Multiply
            },
            ..Look::new(canvas, bounds)
        };
    }
    let color = annotation.color().unwrap_or(Color::BLACK);
    canvas.stroke_color(color);
    for quad in &quads {
        let (height, width) = size(quad);
        let mut line = (height / 16.0).max(0.25);
        let path = match kind {
            AnnotationKind::StrikeOut => {
                polyline(&[inside(quad, 0.0, 0.42), inside(quad, 1.0, 0.42)])
            }
            AnnotationKind::Squiggly => {
                line *= 0.75;
                let tooth = (height / 10.0).max(0.5);
                let teeth = (width / tooth).ceil().clamp(1.0, MAX_TEETH);
                let points: Vec<Point> = (0..=teeth as u16)
                    .map(|index| {
                        let y = if index % 2 == 0 { 0.03 } else { 0.11 };
                        inside(quad, f32::from(index) / teeth, y)
                    })
                    .collect();
                canvas.raw("1 j");
                polyline(&points)
            }
            _ => polyline(&[inside(quad, 0.0, 0.08), inside(quad, 1.0, 0.08)]),
        };
        canvas.op(&[line], "w");
        canvas.path(&path);
        canvas.paint(if color.is_transparent() {
            Paint::Nothing
        } else {
            Paint::Stroke
        });
        bounds = bounds
            .enclose(quad.bounds())
            .enclose(path.bounds().inset(-line, -line));
    }
    Look::new(canvas, bounds)
}

/// Draws a mark where text is to be added.
pub(super) fn draw_caret(annotation: &Annotation) -> Look {
    let inner = annotation.inner_rect();
    let middle = inner.x0.midpoint(inner.x1);
    let bend = inner.y0 + inner.height() * 0.35;
    let mut path = Path::new();
    path.move_to(Point::new(inner.x0, inner.y0))
        .curve_to(
            Point::new(inner.x0.midpoint(middle), inner.y0),
            Point::new(middle, bend),
            Point::new(middle, inner.y1),
        )
        .curve_to(
            Point::new(middle, bend),
            Point::new(middle.midpoint(inner.x1), inner.y0),
            Point::new(inner.x1, inner.y0),
        )
        .close();
    let mut canvas = Canvas::new();
    let color = annotation.color().unwrap_or(Color::Rgb([0.0, 0.0, 1.0]));
    canvas.fill_color(color);
    canvas.path(&path);
    canvas.paint(Paint::of(color, Color::Transparent, 0.0));
    Look {
        inner: Some(inner),
        ..Look::new(canvas, annotation.rect())
    }
}

/// Draws the outlines of areas to redact, and what will cover them as the look under the pointer.
pub(super) fn draw_redaction(
    appearances: &mut Appearances,
    edit: &mut Edit,
    annotation: &Annotation,
) -> Look {
    let quads = areas(annotation);
    let line = annotation.color().unwrap_or(Color::Rgb([1.0, 0.0, 0.0]));
    let border = if annotation.dict().contains_key("BS") {
        annotation.border()
    } else {
        Border::solid(1.0)
    };
    let mut canvas = Canvas::new();
    canvas.stroke_color(line);
    canvas.line_style(&border);
    let mut bounds = Rect::INVALID;
    for quad in &quads {
        canvas.path(&outline(quad));
        bounds = bounds.enclose(quad.bounds());
    }
    canvas.paint(Paint::of(Color::Transparent, line, border.width));
    let reach = border.width * 1.5;
    let rollover = draw_redacted(appearances, edit, annotation);
    Look {
        rollover: Some(rollover),
        ..Look::new(canvas, bounds.inset(-reach, -reach))
    }
}

/// Draws what covers redacted content: the interior color and the overlay text.
pub(super) fn draw_redacted(
    appearances: &mut Appearances,
    edit: &mut Edit,
    annotation: &Annotation,
) -> Canvas {
    let quads = areas(annotation);
    let fill = annotation.interior_color().unwrap_or(Color::Transparent);
    let mut canvas = Canvas::new();
    if !fill.is_transparent() {
        canvas.fill_color(fill);
        for quad in &quads {
            canvas.path(&outline(quad));
        }
        canvas.paint(Paint::Fill);
    }
    let Some(text) = annotation.overlay_text().filter(|text| !text.is_empty()) else {
        return canvas;
    };
    let appearance = annotation.default_appearance();
    let face = if annotation.dict().contains_key("DA") {
        let form = crate::interactive::form::form_resources(edit.file());
        let file = edit.file().clone();
        appearances.fonts.named(&file, &appearance.font, &[&form])
    } else {
        appearances
            .fonts
            .find("Helvetica", &FallbackQuery::default())
    };
    let color = if annotation.dict().contains_key("DA") {
        appearance.color
    } else {
        fill.contrast()
    };
    let align = annotation.align();
    for quad in &quads {
        let area = quad.bounds();
        if area.is_empty() {
            continue;
        }
        let mut style = TextStyle::new(face.clone(), appearance.size, color);
        let is_repeated = annotation.repeats_overlay();
        if style.size <= 0.0 {
            style.size = if is_repeated {
                (area.height() * 0.8).clamp(4.0, 10.0)
            } else {
                fitting(&mut appearances.fonts, &text, &style, align, area, 12.0)
            };
        }
        let mut shown = text.clone();
        if is_repeated {
            let one = Paragraph::lines(&(text.clone() + " "), &style, align);
            let one = lay_out(&mut appearances.fonts, &one, None);
            let rows = (area.height() / one.height.max(1.0)).ceil();
            let copies = (area.width() / one.width.max(1.0)).ceil() * rows;
            let copies = (copies as usize).clamp(1, MAX_COPIES);
            shown = vec![text.as_str(); copies].join(" ");
        }
        let paragraphs = Paragraph::lines(&shown, &style, align);
        let layout = lay_out(&mut appearances.fonts, &paragraphs, Some(area.width()));
        canvas.save();
        canvas.clip(area);
        layout.draw(&mut canvas, &mut appearances.fonts, edit, area.x0, area.y1);
        canvas.restore();
    }
    canvas
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_inside_turned_areas() {
        // Text that runs upwards: its lower left corner is at the lower right of the area.
        let quad = Quad {
            ll: Point::new(10.0, 0.0),
            lr: Point::new(10.0, 40.0),
            ul: Point::new(0.0, 0.0),
            ur: Point::new(0.0, 40.0),
        };
        assert_eq!(inside(&quad, 0.5, 0.1), Point::new(9.0, 20.0));
        assert_eq!(size(&quad), (10.0, 40.0));
    }
}
