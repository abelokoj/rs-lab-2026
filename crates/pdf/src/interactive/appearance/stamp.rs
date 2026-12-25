//! Rubber stamps: the standard ones, and those with pictures or drawings.

use rupdf_core::{Matrix, Path, Rect};
use rupdf_display::BlendMode;

use super::Appearances;
use super::image::embed_image;
use super::text::draw_label;
use crate::interactive::annotation::Annotation;
use crate::interactive::canvas::{Canvas, Paint, layered, rounded, unwrap_layer};
use crate::interactive::error::InteractiveError;
use crate::interactive::layout::lay_out;
use crate::interactive::read;
use crate::interactive::rich::RichText;
use crate::interactive::style::{Color, TextAlign};
use crate::syntax::{Edit, ObjRef, Object};

names! {
    /// The stamps that every reader knows by name.
    StandardStamp {
        /// "APPROVED".
        Approved = "Approved",
        /// "EXPERIMENTAL".
        Experimental = "Experimental",
        /// "NOT APPROVED".
        NotApproved = "NotApproved",
        /// "AS IS".
        AsIs = "AsIs",
        /// "EXPIRED".
        Expired = "Expired",
        /// "NOT FOR PUBLIC RELEASE".
        NotForPublicRelease = "NotForPublicRelease",
        /// "CONFIDENTIAL".
        Confidential = "Confidential",
        /// "FINAL".
        Final = "Final",
        /// "SOLD".
        Sold = "Sold",
        /// "DEPARTMENTAL".
        Departmental = "Departmental",
        /// "FOR COMMENT".
        ForComment = "ForComment",
        /// "TOP SECRET".
        TopSecret = "TopSecret",
        /// "DRAFT".
        Draft = "Draft",
        /// "FOR PUBLIC RELEASE".
        ForPublicRelease = "ForPublicRelease",
    }
}

impl StandardStamp {
    /// Red warns, green allows, and blue informs.
    fn color(self) -> Color {
        match self {
            Self::NotApproved
            | Self::Expired
            | Self::NotForPublicRelease
            | Self::Confidential
            | Self::TopSecret => Color::Rgb([0.76, 0.12, 0.12]),
            Self::Approved | Self::Final | Self::Sold | Self::ForPublicRelease => {
                Color::Rgb([0.1, 0.48, 0.2])
            }
            Self::Experimental
            | Self::AsIs
            | Self::Departmental
            | Self::ForComment
            | Self::Draft => Color::Rgb([0.12, 0.3, 0.65]),
        }
    }
}

/// What a stamp shows.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum StampContent {
    /// A stamp with one of the standard texts.
    Standard(StandardStamp),
    /// An image file in any format that `RuPDF` reads.
    Image(Vec<u8>),
    /// A drawing, in units of its own, where y points up.
    Drawing(Vec<PaintedPath>),
    /// Text.
    Text(RichText),
    /// A form `XObject` that is already in the file.
    Form(ObjRef),
}

/// A path of a drawing with its colors.
#[derive(Debug, Clone, PartialEq)]
pub struct PaintedPath {
    /// The path.
    pub path: Path,
    /// The color inside.
    pub fill: Color,
    /// The color of the line.
    pub stroke: Color,
    /// The width of the line.
    pub width: f32,
}

impl StampContent {
    /// Adds a form with this content. The form's box has the shape of the content.
    pub(in crate::interactive) fn embed(
        &self,
        appearances: &mut Appearances,
        edit: &mut Edit,
    ) -> Result<ObjRef, InteractiveError> {
        let mut canvas = Canvas::new();
        let bbox = match self {
            Self::Standard(stamp) => {
                let rect = Rect::new(0.0, 0.0, 180.0, 50.0);
                draw_standard(
                    appearances,
                    edit,
                    &mut canvas,
                    stamp.name(),
                    rect,
                    stamp.color(),
                );
                rect
            }
            Self::Image(data) => {
                let picture = embed_image(edit, data)?;
                let rect = Rect::new(0.0, 0.0, picture.width, picture.height);
                canvas.concat(
                    picture
                        .turn
                        .concat(Matrix::scale(picture.width, picture.height)),
                );
                canvas.draw("Im", picture.id);
                rect
            }
            Self::Drawing(paths) => {
                let mut bounds = Rect::INVALID;
                for part in paths {
                    let reach = part.width.max(0.0) / 2.0;
                    bounds = bounds.enclose(part.path.bounds().inset(-reach, -reach));
                    canvas.fill_color(part.fill);
                    canvas.stroke_color(part.stroke);
                    canvas.op(&[part.width.max(0.0)], "w");
                    canvas.path(&part.path);
                    canvas.paint(Paint::of(part.fill, part.stroke, part.width));
                }
                bounds
            }
            Self::Text(text) => {
                let fonts = &mut appearances.fonts;
                let paragraphs = text.to_paragraphs(fonts, TextAlign::Center, 1.0);
                let layout = lay_out(fonts, &paragraphs, None);
                layout.draw(&mut canvas, fonts, edit, 0.0, layout.height);
                Rect::new(0.0, 0.0, layout.width, layout.height)
            }
            Self::Form(id) => {
                if edit.file().object(*id).as_stream().is_none() {
                    return Err(InteractiveError::InvalidData("the stamp is not a form"));
                }
                return Ok(*id);
            }
        };
        if !bbox.is_valid() || bbox.is_empty() {
            return Err(InteractiveError::InvalidData("the stamp is empty"));
        }
        Ok(edit.add(canvas.into_stream(bbox, Matrix::IDENTITY)))
    }

    /// Returns the name for the annotation.
    pub(in crate::interactive) const fn name(&self) -> &'static str {
        match self {
            Self::Standard(stamp) => stamp.name(),
            // Not one of the standard names, so nobody draws a standard stamp instead.
            _ => "Custom",
        }
    }
}

/// Draws a framed text. `name` has a capital letter at the start of each word.
fn draw_standard(
    appearances: &mut Appearances,
    edit: &mut Edit,
    canvas: &mut Canvas,
    name: &str,
    rect: Rect,
    color: Color,
) {
    let mut label = String::new();
    for character in name.chars() {
        if character.is_uppercase() && !label.is_empty() {
            label.push(' ');
        }
        label.extend(character.to_uppercase());
    }
    let unit = rect.height().min(rect.width()) / 50.0;
    canvas.stroke_color(color);
    canvas.fill_color(color.shaded(0.88));
    canvas.op(&[2.5 * unit], "w");
    let edge = rect.inset(1.5 * unit, 1.5 * unit);
    canvas.path(&rounded(edge, 9.0 * unit));
    canvas.paint(Paint::Both);
    canvas.op(&[0.8 * unit], "w");
    canvas.path(&rounded(edge.inset(3.2 * unit, 3.2 * unit), 6.5 * unit));
    canvas.paint(Paint::Stroke);
    let area = rect.inset(11.0 * unit, 9.0 * unit);
    draw_label(appearances, edit, canvas, &label, area, color);
}

/// Returns the form that shows a stamp, turned and mixed as the annotation says.
///
/// A stamp that has a look keeps it; only stamps without one are drawn from their name.
pub(super) fn stamp_form(
    appearances: &mut Appearances,
    edit: &mut Edit,
    annotation: &Annotation,
) -> ObjRef {
    let blend = BlendMode::Normal;
    let drawn = current_form(edit, annotation);
    let form = drawn.unwrap_or_else(|| {
        let name = annotation.icon().unwrap_or_else(|| "Draft".to_owned());
        let color = annotation.color().filter(|color| !color.is_transparent());
        let color = color.unwrap_or_else(|| {
            StandardStamp::from_name(&name)
                .unwrap_or(StandardStamp::Draft)
                .color()
        });
        let rect = unturned(annotation.rect(), annotation.rotation(), 3.6);
        let bbox = Rect::new(0.0, 0.0, rect.0.max(1.0), rect.1.max(1.0));
        let mut canvas = Canvas::new();
        draw_standard(appearances, edit, &mut canvas, &name, bbox, color);
        edit.add(canvas.into_stream(bbox, Matrix::IDENTITY))
    });
    let bbox = form_box(edit, form);
    let turn = Matrix::rotate(annotation.rotation());
    layered(edit, form, bbox, turn, annotation.opacity(), blend)
}

/// Returns the normal appearance of an annotation, without our turn and opacity around it.
pub(in crate::interactive) fn current_form(edit: &Edit, annotation: &Annotation) -> Option<ObjRef> {
    let file = edit.file();
    let appearances = read::dict(file, annotation.dict(), "AP");
    let form = read::reference(&appearances, "N")?;
    file.object(form).as_stream()?;
    Some(unwrap_layer(edit, form).unwrap_or(form))
}

/// Returns what a form covers, after its own matrix.
pub(in crate::interactive) fn form_box(edit: &Edit, form: ObjRef) -> Rect {
    let object: Object = edit.file().object(form);
    let Some(dict) = object.as_dict() else {
        return Rect::default();
    };
    let bbox = read::rect(edit.file(), dict, "BBox").unwrap_or_default();
    let matrix = read::matrix(edit.file(), dict, "Matrix").unwrap_or(Matrix::IDENTITY);
    matrix.transform_rect(bbox)
}

/// Returns the width and height of a box with this shape that touches the sides of `rect` when
/// it is turned.
pub(in crate::interactive) fn unturned(rect: Rect, degrees: f32, aspect: f32) -> (f32, f32) {
    if degrees % 180.0 == 0.0 {
        return (rect.width(), rect.height());
    }
    if degrees % 90.0 == 0.0 {
        return (rect.height(), rect.width());
    }
    let unit = Matrix::rotate(degrees).transform_rect(Rect::new(0.0, 0.0, aspect, 1.0));
    let scale = (rect.width() / unit.width()).min(rect.height() / unit.height());
    (aspect * scale, scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turned_box_is_found_again() {
        let box_ = Rect::new(0.0, 0.0, 36.0, 10.0);
        for degrees in [0.0, 30.0, 90.0, 200.0] {
            let rect = Matrix::rotate(degrees).transform_rect(box_);
            let (width, height) = unturned(rect, degrees, 3.6);
            assert!((width - 36.0).abs() < 0.01, "{degrees}: {width}");
            assert!((height - 10.0).abs() < 0.01, "{degrees}: {height}");
        }
    }
}
