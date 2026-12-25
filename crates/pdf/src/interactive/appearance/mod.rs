//! Draws how annotations look, for those types whose look follows from their entries.

mod icons;
mod image;
mod markup;
mod shapes;
mod stamp;
mod text;

use rupdf_core::{Matrix, Rect};
use rupdf_display::BlendMode;

pub use self::icons::{AttachmentIcon, SoundIcon, TextIcon};
pub use self::stamp::{PaintedPath, StampContent, StandardStamp};
pub(super) use self::stamp::{current_form, form_box, unturned};
pub(super) use self::text::{fitting, turned};
use super::annotation::{Annotation, AnnotationKind};
use super::canvas::Canvas;
use super::error::InteractiveError;
use super::fonts::Fonts;
use super::form;
use super::read;
use crate::resource::LoaderOptions;
use crate::syntax::{Dict, Edit, ObjRef, Object};

/// The side of an icon that has no size yet.
pub(super) const ICON_SIZE: f32 = icons::SIZE;

/// Builds the appearances of annotations and form fields, and embeds the fonts they use.
///
/// Fonts are shared by everything that one value of this type draws, so use one for all changes
/// of an edit, and call [`finish`](Self::finish) at the end.
///
/// ```
/// use rupdf_core::Rect;
/// use rupdf_pdf::interactive::{AnnotationEdit, AnnotationKind, Appearances, annotations};
/// use rupdf_pdf::resource::LoaderOptions;
/// use rupdf_pdf::syntax::{Dict, Edit, File};
///
/// let mut edit = Edit::new(&File::empty());
/// edit.insert_page(0, Dict::new())?;
/// let mut appearances = Appearances::new(LoaderOptions::default());
/// let rect = Rect::new(20.0, 20.0, 120.0, 60.0);
/// AnnotationEdit::create(&mut edit, 0, AnnotationKind::Square, rect)?.finish(&mut appearances)?;
/// appearances.finish(&mut edit)?;
/// let file = edit.commit();
/// assert!(annotations(&file, 0)?[0].has_appearance());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct Appearances {
    pub(super) fonts: Fonts,
}

/// The look of an annotation. All coordinates are those of the page.
struct Look {
    canvas: Canvas,
    /// What the annotation covers; becomes its rectangle.
    bbox: Rect,
    /// The rectangle without the space for borders and callout lines.
    inner: Option<Rect>,
    blend: BlendMode,
    /// The look while the pointer is over the annotation.
    rollover: Option<Canvas>,
}

impl Look {
    fn new(canvas: Canvas, bbox: Rect) -> Self {
        Self {
            canvas,
            bbox,
            inner: None,
            blend: BlendMode::Normal,
            rollover: None,
        }
    }
}

impl Appearances {
    /// Creates a builder that finds fonts with these options.
    #[must_use]
    pub fn new(options: LoaderOptions) -> Self {
        Self {
            fonts: Fonts::new(options),
        }
    }

    /// Draws an annotation or widget again, whatever it looked like before.
    ///
    /// Types whose look does not follow from their entries stay as they are: links, popups,
    /// media, and marks for the printer. Stamps keep their picture.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is no annotation.
    pub fn update(&mut self, edit: &mut Edit, id: ObjRef) -> Result<(), InteractiveError> {
        let file = edit.file().clone();
        let object = file.object(id);
        let dict = object
            .as_dict()
            .filter(|dict| dict.contains_key("Subtype"))
            .ok_or(InteractiveError::NotAnAnnotation)?;
        let annotation = Annotation::from_dict(&file, Some(id), dict.clone());
        let Some(kind) = annotation.kind() else {
            return Ok(());
        };
        if kind == AnnotationKind::Widget {
            return form::draw_widget(self, edit, id);
        }
        if kind == AnnotationKind::Stamp {
            let form = stamp::stamp_form(self, edit, &annotation);
            return set_look(edit, id, form, None);
        }
        let Some(look) = self.draw(edit, &annotation, kind) else {
            return Ok(());
        };
        let bbox = look.bbox;
        let opacity = annotation.opacity();
        let place = Matrix::IDENTITY;
        let form = look
            .canvas
            .into_form(edit, bbox, place, opacity, look.blend);
        let rollover = look
            .rollover
            .map(|canvas| canvas.into_form(edit, bbox, place, 1.0, BlendMode::Normal));
        set_look(edit, id, form, rollover)?;
        edit.update_dict(id, |dict| {
            dict.set("Rect", read::rect_array(bbox));
            if let Some(inner) = look.inner {
                let spaces = [
                    inner.x0 - bbox.x0,
                    inner.y0 - bbox.y0,
                    bbox.x1 - inner.x1,
                    bbox.y1 - inner.y1,
                ];
                if spaces.iter().any(|space| *space > 0.001) {
                    dict.set("RD", read::array(spaces.map(|space| space.max(0.0))));
                } else {
                    dict.remove("RD");
                }
            }
        })?;
        Ok(())
    }

    fn draw(
        &mut self,
        edit: &mut Edit,
        annotation: &Annotation,
        kind: AnnotationKind,
    ) -> Option<Look> {
        Some(match kind {
            AnnotationKind::Text | AnnotationKind::FileAttachment | AnnotationKind::Sound => {
                icons::draw_icon(annotation, kind)
            }
            AnnotationKind::FreeText => text::draw_free_text(self, edit, annotation),
            AnnotationKind::Line => return shapes::draw_line(self, edit, annotation),
            AnnotationKind::Square | AnnotationKind::Circle => shapes::draw_box(annotation, kind),
            AnnotationKind::Polygon | AnnotationKind::PolyLine => {
                return shapes::draw_polygon(annotation, kind);
            }
            AnnotationKind::Highlight
            | AnnotationKind::Underline
            | AnnotationKind::Squiggly
            | AnnotationKind::StrikeOut => markup::draw_text_markup(annotation, kind),
            AnnotationKind::Caret => markup::draw_caret(annotation),
            AnnotationKind::Ink => return shapes::draw_ink(annotation),
            AnnotationKind::Redact => markup::draw_redaction(self, edit, annotation),
            AnnotationKind::Watermark => return text::draw_watermark(self, edit, annotation),
            _ => return None,
        })
    }

    /// Embeds the fonts of everything drawn since the last call.
    ///
    /// # Errors
    ///
    /// Returns an error if a font cannot be embedded.
    pub fn finish(&mut self, edit: &mut Edit) -> Result<(), InteractiveError> {
        self.fonts.write(edit)
    }
}

/// Sets the appearance streams. Those for other states would no longer fit, so they go.
pub(super) fn set_look(
    edit: &mut Edit,
    id: ObjRef,
    normal: ObjRef,
    rollover: Option<ObjRef>,
) -> Result<(), InteractiveError> {
    let mut appearances = Dict::new();
    appearances.set("N", normal);
    if let Some(rollover) = rollover {
        appearances.set("R", rollover);
    }
    edit.update_dict(id, |dict| {
        dict.set("AP", Object::from(appearances));
        dict.remove("AS");
    })?;
    Ok(())
}
