//! Drawing the appearance streams of annotations (ISO 32000-2, 12.5.5).

use std::sync::Arc;

use rupdf_core::{Matrix, Rect};
use rupdf_display::{BlendMode, Event, Group, Usage};

use super::interpret::{Frame, Interpreter};
use super::read;
use super::state::GraphicsState;
use crate::syntax::{Dict, File, Name, ObjRef, Object, Page, Stream};

/// Annotations looked at on one page.
pub(super) const MAX_ANNOTATIONS: usize = 100_000;

const INVISIBLE: i64 = 1;
const HIDDEN: i64 = 1 << 1;
const PRINT: i64 = 1 << 2;
const NO_ZOOM: i64 = 1 << 3;
const NO_ROTATE: i64 = 1 << 4;
const NO_VIEW: i64 = 1 << 5;

/// The annotation types of PDF 2.0.
const SUBTYPES: [&str; 28] = [
    "Text",
    "Link",
    "FreeText",
    "Line",
    "Square",
    "Circle",
    "Polygon",
    "PolyLine",
    "Highlight",
    "Underline",
    "Squiggly",
    "StrikeOut",
    "Caret",
    "Stamp",
    "Ink",
    "Popup",
    "FileAttachment",
    "Sound",
    "Movie",
    "Screen",
    "Widget",
    "PrinterMark",
    "TrapNet",
    "Watermark",
    "3D",
    "Redact",
    "Projection",
    "RichMedia",
];

/// An annotation that is about to be drawn.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct AppearanceRequest<'a> {
    /// The document.
    pub file: &'a File,
    /// The page the annotation is on.
    pub page: &'a Page,
    /// The annotation dictionary.
    pub annotation: &'a Dict,
    /// The object of the annotation, unless it is stored inside the page.
    pub id: Option<ObjRef>,
    /// The appearance the document has for the current state of the annotation.
    pub existing: Option<&'a Arc<Stream>>,
}

/// Makes appearances for annotations that have none, or an outdated one.
pub trait AppearanceBuilder: Send + Sync {
    /// Returns a form to draw instead of the existing appearance, or `None` to keep that.
    ///
    /// Like an appearance in a file, the form needs a `BBox`, which is fitted to the `Rect` of
    /// the annotation.
    fn build(&self, request: &AppearanceRequest<'_>) -> Option<Arc<Stream>>;
}

/// Returns the annotations of a page with their objects.
pub(super) fn annotations(file: &File, page: &Page) -> Vec<(Option<ObjRef>, Arc<Dict>)> {
    let annotations = file.get(page.dict(), "Annots");
    let annotations = annotations.as_array().unwrap_or_default();
    annotations
        .iter()
        .take(MAX_ANNOTATIONS)
        .filter_map(|annotation| match file.resolve(annotation) {
            Object::Dict(dict) => Some((annotation.as_reference(), dict)),
            _ => None,
        })
        .collect()
}

/// Returns whether an annotation is shown at all for this use of the page.
pub(super) fn is_shown(file: &File, annotation: &Dict, usage: Usage) -> bool {
    let flags = file.get(annotation, "F").as_int().unwrap_or(0);
    let subtype = read::name(file, annotation, "Subtype");
    let is_known = subtype
        .as_ref()
        .is_some_and(|subtype| SUBTYPES.iter().any(|known| subtype == known));
    let is_allowed = match usage {
        Usage::Print => flags & PRINT != 0,
        Usage::View | Usage::Export => flags & NO_VIEW == 0,
    };
    is_allowed
        && flags & HIDDEN == 0
        && (is_known || flags & INVISIBLE == 0)
        && subtype.is_none_or(|subtype| subtype != "Popup")
}

/// Returns the normal appearance for the current state of an annotation.
pub(super) fn normal_appearance(file: &File, annotation: &Dict) -> Option<Arc<Stream>> {
    let appearances = file.get(annotation, "AP");
    match file.get(appearances.as_dict()?, "N") {
        Object::Stream(stream) => Some(stream),
        Object::Dict(states) => {
            let state = read::name(file, annotation, "AS")?;
            match file.resolve(states.get_bytes(state.as_bytes())?) {
                Object::Stream(stream) => Some(stream),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Returns the matrix that places an appearance into its annotation rectangle.
pub(super) fn fit(file: &File, appearance: &Stream, rect: Rect) -> Option<Matrix> {
    fit_with_flags(file, appearance, rect, false, 1.0)
}

/// Returns the matrix that places an appearance into its annotation rectangle. When `no_zoom` is
/// set, keeps the appearance at its natural 1:1 point dimensions (independent of `rect` stretching
/// and `user_unit` scaling) anchored to the upper-left corner `(rect.x0, rect.y1)`.
pub(super) fn fit_with_flags(
    file: &File,
    appearance: &Stream,
    rect: Rect,
    no_zoom: bool,
    user_unit: f32,
) -> Option<Matrix> {
    let bbox = read::rect(file, &appearance.dict, "BBox")?;
    let matrix = read::matrix(file, &appearance.dict, "Matrix").unwrap_or_default();
    let shown = matrix.transform_rect(bbox);
    let fitted = if no_zoom {
        let s = if user_unit > 0.0 && (user_unit - 1.0).abs() > 1e-6 {
            1.0 / user_unit
        } else {
            1.0
        };
        Matrix::translate(-shown.x0, -shown.y1)
            .concat(Matrix::scale(s, s))
            .concat(Matrix::translate(rect.x0, rect.y1))
    } else {
        let scale = |wanted: f32, own: f32| if own > 0.0 { wanted / own } else { 1.0 };
        let (sx, sy) = (
            scale(rect.width(), shown.width()),
            scale(rect.height(), shown.height()),
        );
        Matrix::translate(-shown.x0, -shown.y0)
            .concat(Matrix::scale(sx, sy))
            .concat(Matrix::translate(rect.x0, rect.y0))
    };
    fitted.is_finite().then_some(fitted)
}

impl Interpreter<'_> {
    /// Draws the annotations of a page. `to_page` maps the default user space to page space.
    pub(super) fn draw_annotations(
        &mut self,
        page: &Page,
        to_page: Matrix,
        resources: &Arc<Dict>,
        usage: Usage,
        builder: Option<&dyn AppearanceBuilder>,
    ) {
        let file = self.file();
        let geometry = page.geometry(file);
        let rotation = geometry.rotation();
        let user_unit = geometry.user_unit();
        for (id, annotation) in annotations(file, page) {
            if self.stopped.is_some() {
                return;
            }
            if !is_shown(file, &annotation, usage) {
                continue;
            }
            let existing = normal_appearance(file, &annotation);
            let built = builder.and_then(|builder| {
                builder.build(&AppearanceRequest {
                    file,
                    page,
                    annotation: &annotation,
                    id,
                    existing: existing.as_ref(),
                })
            });
            if let Some(built) = &built {
                self.keep(Arc::clone(built));
            }
            let Some(appearance) = built.or(existing) else {
                continue;
            };
            let Some(rect) = read::rect(file, &annotation, "Rect") else {
                self.warn("an annotation has no rectangle");
                continue;
            };
            let flags = file.get(&annotation, "F").as_int().unwrap_or(0);
            let no_zoom = flags & NO_ZOOM != 0;
            let Some(mut placement) = fit_with_flags(file, &appearance, rect, no_zoom, user_unit)
            else {
                self.warn("the appearance of an annotation has no usable bounding box");
                continue;
            };
            if flags & NO_ROTATE != 0 && rotation != 0 {
                // The upper left corner stays, and the page turns under the annotation.
                placement = placement
                    .concat(Matrix::translate(-rect.x0, -rect.y1))
                    .concat(Matrix::rotate(rotation as f32))
                    .concat(Matrix::translate(rect.x0, rect.y1));
            }
            let state = GraphicsState::new(placement.concat(to_page));
            let mode = file.get(&annotation, "BM");
            let mode = mode.as_name().map(Name::to_text);
            let mode = mode.and_then(|mode| BlendMode::from_name(&mode));
            self.draw_appearance(&annotation, &appearance, state, resources, mode);
        }
    }

    fn draw_appearance(
        &mut self,
        annotation: &Dict,
        appearance: &Stream,
        state: GraphicsState,
        resources: &Arc<Dict>,
        mode: Option<BlendMode>,
    ) {
        self.frame = Frame::new(state, Arc::clone(resources));
        let depth = self.tags.depth();
        self.begin_object(annotation);
        let mode = mode.filter(|mode| *mode != BlendMode::Normal);
        if let Some(blend_mode) = mode {
            self.sync_tags();
            self.begin_group(Group {
                area: self.visible,
                transform: Matrix::IDENTITY,
                space: None,
                isolated: true,
                knockout: false,
                blend_mode,
                alpha: 1.0,
            });
        }
        self.draw_form(appearance);
        if mode.is_some() {
            self.emit(Event::EndGroup);
        }
        self.end_marks(depth);
        self.sync_tags();
    }
}
