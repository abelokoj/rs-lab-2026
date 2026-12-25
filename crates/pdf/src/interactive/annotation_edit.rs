//! Creates, changes, and deletes annotations.

use rupdf_core::{Matrix, Path, PathSegment, Point, Quad, Rect};
use rupdf_display::BlendMode;

use super::annotation::{
    Annotation, AnnotationKind, CaptionPosition, LineDetails, ReplyType, ReviewState, Sound,
    annotations, quad_array,
};
use super::appearance::{Appearances, ICON_SIZE, StampContent, current_form, form_box, unturned};
use super::error::InteractiveError;
use super::rich::{RichStyle, RichText};
use super::style::{AnnotationFlags, Border, Color, DefaultAppearance, LineEnding, TextAlign};
use super::{form, read};
use crate::syntax::{Dict, Edit, FileSpec, ObjRef, Object, PdfDate, Stream};

/// Whether a note or its window is open at first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopupState {
    /// It is open.
    Open,
    /// It is closed.
    Closed,
}

/// How often the overlay text of a redaction is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OverlayFill {
    /// Once.
    Once,
    /// As often as the area allows.
    Repeated,
}

/// What an edit has changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    Nothing,
    /// Entries that are not drawn.
    Entries,
    /// Entries that are drawn.
    Look,
}

/// Changes to one annotation.
///
/// Nothing is written before [`finish`](Self::finish), which draws the annotation again if
/// something visible changed. Dropping the value drops the changes; a new annotation then is not
/// on any page. Coordinates are in the default user space of the page.
#[derive(Debug)]
#[must_use = "changes are written by `finish`"]
pub struct AnnotationEdit<'a> {
    edit: &'a mut Edit,
    id: ObjRef,
    /// The page to add a new annotation to.
    page: Option<usize>,
    dict: Dict,
    change: Change,
    /// Whether the caller brings the look, so that none is drawn.
    has_own_look: bool,
}

/// Changes the list of annotations of a page.
pub(super) fn update_list(
    edit: &mut Edit,
    page: usize,
    change: impl FnOnce(&mut Vec<Object>),
) -> Result<(), InteractiveError> {
    let page = edit.file().page(page)?;
    let id = page.id().ok_or(InteractiveError::PageWithoutObject)?;
    let list = edit.file().get(page.dict(), "Annots");
    let mut items = list.as_array().unwrap_or_default().to_vec();
    change(&mut items);
    match page.dict().get("Annots").and_then(Object::as_reference) {
        Some(list) if !items.is_empty() => edit.set(list, items),
        _ => edit.update_dict(id, |dict| {
            if items.is_empty() {
                dict.remove("Annots");
            } else {
                dict.set("Annots", items);
            }
        })?,
    }
    Ok(())
}

/// Returns the object of an annotation, and gives it one if it is stored inside the page.
///
/// # Errors
///
/// Returns an error if the page has no such annotation, or no object of its own.
pub fn make_editable(
    edit: &mut Edit,
    page: usize,
    index: usize,
) -> Result<ObjRef, InteractiveError> {
    let found = annotations(edit.file(), page)?;
    let found = found
        .into_iter()
        .find(|annotation| annotation.index() == index)
        .ok_or(InteractiveError::NotAnAnnotation)?;
    if let Some(id) = found.id() {
        return Ok(id);
    }
    let id = edit.add(found.dict().clone());
    update_list(edit, page, |items| {
        if let Some(item) = items.get_mut(index) {
            *item = id.into();
        }
    })?;
    Ok(id)
}

/// Deletes an annotation with its popup window and all replies to it.
///
/// Annotations grouped with it stay. A widget is also taken from its form field, which is
/// deleted when this was its last widget.
///
/// # Errors
///
/// Returns an error if the page does not list the annotation.
pub fn delete_annotation(edit: &mut Edit, page: usize, id: ObjRef) -> Result<(), InteractiveError> {
    let all = annotations(edit.file(), page)?;
    let target = all
        .iter()
        .find(|annotation| annotation.id() == Some(id))
        .ok_or(InteractiveError::NotAnAnnotation)?;
    if target.kind() == Some(AnnotationKind::Widget) {
        form::detach_widget(edit, id)?;
    }
    let mut gone = vec![id];
    let mut at = 0;
    while let Some(current) = gone.get(at).copied() {
        at += 1;
        for annotation in &all {
            let Some(own) = annotation.id() else {
                continue;
            };
            let is_window = annotation.kind() == Some(AnnotationKind::Popup)
                && annotation.parent() == Some(current);
            match annotation.reply_to() {
                Some((target, ReplyType::Group)) if target == current => {
                    edit.update_dict(own, |dict| {
                        dict.remove("IRT");
                        dict.remove("RT");
                    })?;
                }
                Some((target, ReplyType::Reply)) if target == current && !gone.contains(&own) => {
                    gone.push(own);
                }
                _ if is_window && !gone.contains(&own) => gone.push(own),
                _ => {}
            }
        }
    }
    // The owner of a deleted window must not point at it.
    if let Some(parent) = target
        .parent()
        .filter(|_| target.kind() == Some(AnnotationKind::Popup))
    {
        // The parent may be missing in a damaged file.
        let _ = edit.update_dict(parent, |dict| {
            dict.remove("Popup");
        });
    }
    update_list(edit, page, |items| {
        items.retain(|item| item.as_reference().is_none_or(|item| !gone.contains(&item)));
    })?;
    for id in gone {
        edit.delete(id);
    }
    Ok(())
}

impl<'a> AnnotationEdit<'a> {
    /// Starts a new annotation at the front of a page.
    ///
    /// Shapes with points of their own, such as lines and ink, take their rectangle from them.
    /// Fields and their widgets are created with [`FormEdit`](super::FormEdit) instead.
    ///
    /// # Errors
    ///
    /// Returns an error for widgets, and if there is no such page or it cannot be changed.
    pub fn create(
        edit: &'a mut Edit,
        page: usize,
        kind: AnnotationKind,
        rect: Rect,
    ) -> Result<Self, InteractiveError> {
        if kind == AnnotationKind::Widget {
            return Err(InteractiveError::WrongType("widgets belong to form fields"));
        }
        let page_id = edit
            .file()
            .page(page)?
            .id()
            .ok_or(InteractiveError::PageWithoutObject)?;
        let mut flags = AnnotationFlags::PRINT;
        if matches!(kind, AnnotationKind::Text | AnnotationKind::Popup) {
            flags = flags
                .with(AnnotationFlags::NO_ZOOM)
                .with(AnnotationFlags::NO_ROTATE);
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Annot"));
        dict.set("Subtype", Object::name(kind.name()));
        dict.set("Rect", read::rect_array(rect));
        dict.set("P", page_id);
        dict.set("F", flags.write());
        Ok(Self {
            id: edit.allocate(),
            edit,
            page: Some(page),
            dict,
            change: Change::Look,
            has_own_look: false,
        })
    }

    /// Starts an answer to an annotation: a hidden note, as other readers write them.
    ///
    /// # Errors
    ///
    /// Returns an error if `target` is on no page.
    pub fn reply(
        edit: &'a mut Edit,
        target: ObjRef,
        contents: &str,
    ) -> Result<Self, InteractiveError> {
        let parent = Annotation::find(edit.file(), target)?;
        let corner = parent.rect();
        let rect = Rect::new(
            corner.x0,
            corner.y1 - ICON_SIZE,
            corner.x0 + ICON_SIZE,
            corner.y1,
        );
        let mut reply = Self::create(edit, parent.page(), AnnotationKind::Text, rect)?;
        let flags = AnnotationFlags::read(&reply.edit.file().get(&reply.dict, "F"));
        reply
            .set_flags(flags.with(AnnotationFlags::HIDDEN))
            .set_reply_to(Some((target, ReplyType::Reply)))
            .set_contents(contents);
        Ok(reply)
    }

    /// Starts a note that sets a reviewer's state for an annotation.
    ///
    /// # Errors
    ///
    /// Returns an error if `target` is on no page.
    pub fn review(
        edit: &'a mut Edit,
        target: ObjRef,
        author: &str,
        state: ReviewState,
    ) -> Result<Self, InteractiveError> {
        let contents = format!("{} set by {author}", state.name());
        let mut review = Self::reply(edit, target, &contents)?;
        review.set_author(author);
        review.dict.set("State", read::text_object(state.name()));
        review
            .dict
            .set("StateModel", read::text_object(state.model()));
        Ok(review)
    }

    /// Starts to change an annotation.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is no annotation.
    pub fn new(edit: &'a mut Edit, id: ObjRef) -> Result<Self, InteractiveError> {
        let object = edit.file().object(id);
        let dict = object
            .as_dict()
            .filter(|dict| dict.contains_key("Subtype"))
            .ok_or(InteractiveError::NotAnAnnotation)?
            .clone();
        Ok(Self {
            edit,
            id,
            page: None,
            dict,
            change: Change::Nothing,
            has_own_look: false,
        })
    }

    /// Returns the object that the annotation has or will have.
    #[must_use]
    pub const fn id(&self) -> ObjRef {
        self.id
    }

    /// Returns the annotation with the changes so far. Its page is not known.
    #[must_use]
    pub fn current(&self) -> Annotation {
        Annotation::from_dict(self.edit.file(), Some(self.id), self.dict.clone())
    }

    fn change(&mut self, key: &str, value: Option<Object>, change: Change) -> &mut Self {
        let old = self.dict.get(key).cloned().unwrap_or(Object::Null);
        let old = self.edit.file().resolve(&old);
        if read::same(&old, value.as_ref().unwrap_or(&Object::Null)) {
            return self;
        }
        match value {
            Some(value) => self.dict.set(key, value),
            None => {
                self.dict.remove(key);
            }
        }
        self.change = self.change.max(change);
        self
    }

    fn look(&mut self, key: &str, value: impl Into<Object>) -> &mut Self {
        self.change(key, Some(value.into()), Change::Look)
    }

    fn look_or_none(&mut self, key: &str, value: Option<Object>) -> &mut Self {
        self.change(key, value, Change::Look)
    }

    fn text(&mut self, key: &str, value: &str) -> &mut Self {
        let value = (!value.is_empty()).then(|| read::text_object(value));
        self.change(key, value, Change::Entries)
    }

    /// Sets any entry, or removes it. This is the way to change what has no method here.
    ///
    /// The annotation is drawn again.
    pub fn set_entry(&mut self, key: &str, value: Option<Object>) -> &mut Self {
        self.look_or_none(key, value)
    }

    /// Moves and resizes the annotation, with all points, areas, and strokes it has.
    pub fn set_rect(&mut self, rect: Rect) -> &mut Self {
        let old = self.current().rect();
        let is_moved_only = (old.width() - rect.width()).abs() < 1e-3
            && (old.height() - rect.height()).abs() < 1e-3;
        let ratio = |new: f32, old: f32| if old > 0.0 { new / old } else { 1.0 };
        let place = Matrix::translate(-old.x0, -old.y0)
            .concat(Matrix::scale(
                ratio(rect.width(), old.width()),
                ratio(rect.height(), old.height()),
            ))
            .concat(Matrix::translate(rect.x0, rect.y0));
        let file = self.edit.file().clone();
        let moved = |object: &Object| {
            let points = read::points(&read::numbers(&file, object));
            let points: Vec<Point> = points.iter().map(|p| place.transform_point(*p)).collect();
            read::point_array(&points)
        };
        for key in ["L", "CL", "Vertices", "QuadPoints"] {
            if let Some(object) = self.dict.get(key) {
                let object = moved(object);
                self.dict.set(key, object);
            }
        }
        for key in ["InkList", "Path"] {
            let list = file.get(&self.dict, key);
            if let Some(list) = list.as_array() {
                let list: Vec<Object> = list.iter().map(moved).collect();
                self.dict.set(key, list);
            }
        }
        // An appearance follows its rectangle, and a stamp is stretched as a whole.
        let is_stamp = self.current().kind() == Some(AnnotationKind::Stamp);
        let change = if is_moved_only || is_stamp {
            Change::Entries
        } else {
            Change::Look
        };
        self.change("Rect", Some(read::rect_array(rect)), change)
    }

    /// Sets the text, and drops the rich text, which would no longer fit.
    pub fn set_contents(&mut self, contents: &str) -> &mut Self {
        let kind = self.current().kind();
        // For the other types, the text is only shown in a window.
        let is_drawn = matches!(
            kind,
            Some(AnnotationKind::FreeText | AnnotationKind::Line | AnnotationKind::Watermark)
        );
        let change = if is_drawn {
            Change::Look
        } else {
            Change::Entries
        };
        self.change("Contents", Some(read::text_object(contents)), change)
            .change("RC", None, change)
    }

    /// Sets the text with styles, and the plain text with it.
    pub fn set_rich_text(&mut self, text: &RichText) -> &mut Self {
        self.set_contents(&text.plain_text())
            .look("RC", read::text_object(&text.to_xhtml()))
    }

    /// Sets the flags.
    pub fn set_flags(&mut self, flags: AnnotationFlags) -> &mut Self {
        self.change("F", Some(flags.write()), Change::Entries)
    }

    /// Sets the main color; `None` leaves the choice to the reader.
    pub fn set_color(&mut self, color: Option<Color>) -> &mut Self {
        self.look_or_none("C", color.map(Color::write))
    }

    /// Sets the color inside shapes and line endings; `None` for no color.
    pub fn set_interior_color(&mut self, color: Option<Color>) -> &mut Self {
        self.look_or_none("IC", color.map(Color::write))
    }

    /// Sets the opacity, from 0 to 1.
    pub fn set_opacity(&mut self, opacity: f32) -> &mut Self {
        let opacity = opacity.clamp(0.0, 1.0);
        let value = (opacity < 1.0).then(|| read::num(opacity));
        self.look_or_none("CA", value.clone())
            .look_or_none("ca", value)
    }

    /// Sets how the colors mix with the page.
    pub fn set_blend_mode(&mut self, mode: Option<BlendMode>) -> &mut Self {
        self.look_or_none("BM", mode.map(|mode| Object::name(mode.name())))
    }

    /// Sets the border.
    pub fn set_border(&mut self, border: &Border) -> &mut Self {
        let (style, effect) = border.write();
        self.look_or_none("Border", None)
            .look("BS", style)
            .look_or_none("BE", effect)
    }

    /// Sets the end points of a line.
    pub fn set_line(&mut self, from: Point, to: Point) -> &mut Self {
        self.look("L", read::point_array(&[from, to]))
    }

    /// Sets the ends of a line or polyline. A callout uses the first only.
    pub fn set_line_endings(&mut self, start: LineEnding, end: LineEnding) -> &mut Self {
        if self.current().kind() == Some(AnnotationKind::FreeText) {
            return self.look("LE", Object::name(start.name()));
        }
        self.look(
            "LE",
            vec![Object::name(start.name()), Object::name(end.name())],
        )
    }

    /// Sets the leader lines and caption of a line.
    pub fn set_line_details(&mut self, details: &LineDetails) -> &mut Self {
        for (key, length) in [
            ("LL", details.leader),
            ("LLE", details.leader_extension),
            ("LLO", details.leader_offset),
        ] {
            self.look_or_none(key, (length != 0.0).then(|| read::num(length)));
        }
        let position = details.caption.map(|position| match position {
            CaptionPosition::Inline => Object::name("Inline"),
            CaptionPosition::Top => Object::name("Top"),
        });
        let (along, up) = details.caption_offset;
        let is_moved = along != 0.0 || up != 0.0;
        self.look_or_none("Cap", position.is_some().then_some(Object::Bool(true)))
            .look_or_none("CP", position)
            .look_or_none("CO", is_moved.then(|| read::array([along, up])))
    }

    /// Sets the points of a callout line: what it points at, a bend if there is one, and where it
    /// meets the text. No points remove it.
    pub fn set_callout(&mut self, points: &[Point]) -> &mut Self {
        let line =
            (points.len() >= 2).then(|| read::point_array(points.get(..3).unwrap_or(points)));
        let intent = line.is_some().then(|| Object::name("FreeTextCallout"));
        self.look_or_none("CL", line)
            .change("IT", intent, Change::Entries)
    }

    /// Sets the marked areas of text markup, links, and redactions.
    pub fn set_quads(&mut self, quads: &[Quad]) -> &mut Self {
        if !quads.is_empty() {
            let bounds = quads
                .iter()
                .fold(Rect::INVALID, |bounds, quad| bounds.enclose(quad.bounds()));
            self.look("Rect", read::rect_array(bounds));
        }
        self.look_or_none("QuadPoints", (!quads.is_empty()).then(|| quad_array(quads)))
    }

    /// Sets the strokes of an ink annotation.
    pub fn set_ink(&mut self, strokes: &[Vec<Point>]) -> &mut Self {
        let strokes: Vec<Object> = strokes
            .iter()
            .map(|points| read::point_array(points))
            .collect();
        self.look("InkList", strokes)
    }

    /// Sets the corners of a polygon or polyline.
    pub fn set_vertices(&mut self, points: &[Point]) -> &mut Self {
        self.look("Vertices", read::point_array(points))
    }

    /// Sets an outline with curves for a polygon, polyline, or ink annotation (PDF 2.0).
    ///
    /// Only the first part of the path counts, up to where it is closed or starts anew.
    pub fn set_path(&mut self, path: Option<&Path>) -> &mut Self {
        let parts = path.map(|path| {
            let mut parts: Vec<Object> = Vec::new();
            for (index, segment) in path.segments().iter().enumerate() {
                parts.push(match *segment {
                    PathSegment::MoveTo(point) if index == 0 => read::point_array(&[point]),
                    PathSegment::LineTo(point) => read::point_array(&[point]),
                    PathSegment::CurveTo(a, b, end) => read::point_array(&[a, b, end]),
                    PathSegment::MoveTo(_) | PathSegment::Close => break,
                });
            }
            Object::from(parts)
        });
        self.look_or_none("Path", parts)
    }

    /// Sets the icon of a note, file, or sound by its name, or the kind of stamp.
    ///
    /// A stamp loses its picture; see [`set_stamp`](Self::set_stamp).
    pub fn set_icon(&mut self, name: &str) -> &mut Self {
        if self.current().kind() == Some(AnnotationKind::Stamp)
            && self.current().icon().as_deref() != Some(name)
        {
            self.dict.remove("AP");
        }
        self.look("Name", Object::name(name))
    }

    /// Sets what a stamp or watermark shows. The rectangle keeps its center and width, and gets
    /// the shape of the content.
    ///
    /// # Errors
    ///
    /// Returns an error if an image cannot be read, or the content is empty.
    pub fn set_stamp(
        &mut self,
        content: &StampContent,
        appearances: &mut Appearances,
    ) -> Result<&mut Self, InteractiveError> {
        let form = content.embed(appearances, self.edit)?;
        let shape = form_box(self.edit, form);
        let annotation = self.current();
        let rect = annotation.rect();
        let mut look = Dict::new();
        look.set("N", form);
        self.dict.set("AP", look);
        self.dict.remove("AS");
        if annotation.kind() == Some(AnnotationKind::Stamp) {
            self.dict.set("Name", Object::name(content.name()));
            self.change = Change::Look;
        } else {
            self.dict.remove("RC");
            self.change = self.change.max(Change::Entries);
            self.has_own_look = true;
        }
        if shape.width() > 0.0 && rect.width() > 0.0 {
            let turn = Matrix::rotate(annotation.rotation());
            let turned = turn.transform_rect(shape);
            let scale = rect.width() / turned.width();
            self.dict.set(
                "Rect",
                centered(rect, rect.width(), turned.height() * scale),
            );
        }
        Ok(self)
    }

    /// Turns free text (by quarters) or a stamp (freely) counterclockwise around its center.
    pub fn set_rotation(&mut self, degrees: f32) -> &mut Self {
        let annotation = self.current();
        let degrees = degrees.rem_euclid(360.0);
        if annotation.kind() == Some(AnnotationKind::Stamp) {
            let shape = current_form(self.edit, &annotation).map(|form| form_box(self.edit, form));
            let aspect = shape
                .filter(|shape| !shape.is_empty())
                .map_or(3.6, |shape| shape.width() / shape.height());
            let rect = annotation.rect();
            let (width, height) = unturned(rect, annotation.rotation(), aspect);
            let turn = Matrix::rotate(degrees);
            let turned = turn.transform_rect(Rect::new(0.0, 0.0, width, height));
            self.dict
                .set("Rect", centered(rect, turned.width(), turned.height()));
        }
        self.look_or_none("Rotate", (degrees != 0.0).then(|| read::num(degrees)))
    }

    /// Sets the name that identifies the annotation. No two on a page may have the same.
    pub fn set_name(&mut self, name: &str) -> &mut Self {
        self.text("NM", name)
    }

    /// Sets when the annotation was last changed. The library never reads the clock itself.
    pub fn set_modified(&mut self, date: &PdfDate) -> &mut Self {
        self.text("M", &date.to_string())
    }

    /// Sets when the annotation was created.
    pub fn set_created(&mut self, date: &PdfDate) -> &mut Self {
        self.text("CreationDate", &date.to_string())
    }

    /// Sets the author.
    pub fn set_author(&mut self, author: &str) -> &mut Self {
        self.text("T", author)
    }

    /// Sets the subject.
    pub fn set_subject(&mut self, subject: &str) -> &mut Self {
        self.text("Subj", subject)
    }

    /// Sets what the annotation is meant for, such as `LineArrow`.
    pub fn set_intent(&mut self, intent: Option<&str>) -> &mut Self {
        self.change("IT", intent.map(Object::name), Change::Entries)
    }

    /// Sets the language of the text, such as `en-US`.
    pub fn set_language(&mut self, language: &str) -> &mut Self {
        self.text("Lang", language)
    }

    /// Sets the font, size, and color of free text, a watermark, or a redaction's overlay.
    pub fn set_default_appearance(&mut self, appearance: &DefaultAppearance) -> &mut Self {
        self.look("DA", appearance.write()).look_or_none("DS", None)
    }

    /// Sets the style of free text that states none itself.
    pub fn set_default_style(&mut self, style: &RichStyle) -> &mut Self {
        self.look("DS", read::text_object(&style.css()))
    }

    /// Sets the alignment of free text or a redaction's overlay.
    pub fn set_align(&mut self, align: TextAlign) -> &mut Self {
        self.look("Q", align.quadding())
    }

    /// Sets the text that covers redacted content; `None` for no text.
    pub fn set_overlay(&mut self, text: Option<&str>, fill: OverlayFill) -> &mut Self {
        let is_repeated = fill == OverlayFill::Repeated;
        self.look_or_none("OverlayText", text.map(read::text_object))
            .look_or_none("Repeat", is_repeated.then_some(Object::Bool(true)))
    }

    /// Fixes a watermark at a place of the printed page: `matrix` places it, and `across` and `up`
    /// add parts of the page's width and height, from 0 to 1.
    pub fn set_fixed_print(&mut self, matrix: Matrix, across: f32, up: f32) -> &mut Self {
        let mut place = Dict::new();
        place.set("Type", Object::name("FixedPrint"));
        let parts = [matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f];
        place.set("Matrix", read::array(parts));
        place.set("H", read::num(across));
        place.set("V", read::num(up));
        self.change("FixedPrint", Some(place.into()), Change::Entries)
    }

    /// Makes this an answer to another annotation, or a part of it.
    pub fn set_reply_to(&mut self, target: Option<(ObjRef, ReplyType)>) -> &mut Self {
        let kind = target.map(|(_, kind)| match kind {
            ReplyType::Reply => Object::name("R"),
            ReplyType::Group => Object::name("Group"),
        });
        // A reference is compared as such, not what it leads to.
        match target {
            Some((id, _)) => self.dict.set("IRT", id),
            None => {
                self.dict.remove("IRT");
            }
        }
        self.change = self.change.max(Change::Entries);
        self.change("RT", kind, Change::Entries)
    }

    /// Puts the annotation on a layer, or on none.
    pub fn set_layer(&mut self, layer: Option<ObjRef>) -> &mut Self {
        match layer {
            Some(layer) => self.dict.set("OC", layer),
            None => {
                self.dict.remove("OC");
            }
        }
        self.change = self.change.max(Change::Entries);
        self
    }

    /// Sets whether a note or popup window is open at first.
    pub fn set_open(&mut self, state: PopupState) -> &mut Self {
        let is_open = state == PopupState::Open;
        self.change("Open", Some(Object::Bool(is_open)), Change::Entries)
    }

    /// Embeds a file for a file attachment annotation.
    pub fn set_attachment(&mut self, spec: &FileSpec, data: &[u8]) -> &mut Self {
        let id = self.edit.embed_file(spec, data);
        self.dict.set("FS", id);
        self.change = self.change.max(Change::Entries);
        self
    }

    /// Sets the recording of a sound annotation.
    pub fn set_sound(&mut self, sound: &Sound) -> &mut Self {
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Sound"));
        dict.set("R", read::num(sound.rate));
        dict.set("C", sound.channels);
        dict.set("B", sound.bits);
        dict.set("E", Object::name(&sound.encoding));
        let id = self.edit.add(Stream::new(dict, sound.data.clone()));
        self.dict.set("Sound", id);
        self.change = self.change.max(Change::Entries);
        self
    }

    /// Sets a look that the caller made: a form `XObject`. It is not drawn over.
    pub fn set_appearance(&mut self, form: ObjRef) -> &mut Self {
        let mut look = Dict::new();
        look.set("N", form);
        self.dict.set("AP", look);
        self.dict.remove("AS");
        self.change = self.change.max(Change::Entries);
        self.has_own_look = true;
        self
    }

    /// Writes the changes, and returns the object of the annotation.
    ///
    /// Call [`Appearances::finish`] after the last change of the edit.
    ///
    /// # Errors
    ///
    /// Returns an error if the page of a new annotation cannot be changed.
    pub fn finish(self, appearances: &mut Appearances) -> Result<ObjRef, InteractiveError> {
        let Self {
            edit,
            id,
            page,
            dict,
            change,
            has_own_look,
        } = self;
        if change == Change::Nothing {
            return Ok(id);
        }
        edit.set(id, dict);
        if let Some(page) = page {
            update_list(edit, page, |items| items.push(id.into()))?;
        }
        if change == Change::Look && !has_own_look {
            appearances.update(edit, id)?;
        }
        Ok(id)
    }
}

/// Gives an annotation a popup window, or moves the one it has.
///
/// # Errors
///
/// Returns an error if the annotation is on no page.
pub fn set_popup(
    edit: &mut Edit,
    id: ObjRef,
    rect: Rect,
    state: PopupState,
) -> Result<ObjRef, InteractiveError> {
    let owner = Annotation::find(edit.file(), id)?;
    let window = match owner.popup() {
        Some(window) if edit.file().object(window).as_dict().is_some() => {
            let mut change = AnnotationEdit::new(edit, window)?;
            change.set_rect(rect).set_open(state);
            change
        }
        _ => {
            let kind = AnnotationKind::Popup;
            let mut change = AnnotationEdit::create(edit, owner.page(), kind, rect)?;
            change.dict.set("Parent", id);
            change.set_open(state);
            change
        }
    };
    let AnnotationEdit {
        page,
        dict,
        id: window,
        ..
    } = window;
    edit.set(window, dict);
    if let Some(page) = page {
        update_list(edit, page, |items| items.push(window.into()))?;
    }
    edit.update_dict(id, |dict| dict.set("Popup", window))?;
    Ok(window)
}

/// Makes a rectangle of this size around the center of another.
fn centered(rect: Rect, width: f32, height: f32) -> Object {
    let (x, y) = (rect.x0.midpoint(rect.x1), rect.y0.midpoint(rect.y1));
    let (width, height) = (width / 2.0, height / 2.0);
    read::rect_array(Rect::new(x - width, y - height, x + width, y + height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive::testing::{appearances, content_of, one_page};

    fn only(edit: &Edit) -> Annotation {
        let mut found = annotations(edit.file(), 0).expect("a page");
        assert_eq!(found.len(), 1);
        found.remove(0)
    }

    #[test]
    fn every_drawn_type_gets_a_look() {
        for kind in AnnotationKind::ALL.iter().copied() {
            let mut edit = Edit::new(&one_page());
            let mut looks = appearances();
            let rect = Rect::new(10.0, 10.0, 90.0, 50.0);
            let Ok(mut annotation) = AnnotationEdit::create(&mut edit, 0, kind, rect) else {
                assert_eq!(kind, AnnotationKind::Widget);
                continue;
            };
            let points = [(10.0, 10.0), (50.0, 50.0), (90.0, 10.0)].map(|(x, y)| Point::new(x, y));
            annotation
                .set_contents("Hello")
                .set_line(points[0], points[1])
                .set_vertices(&points)
                .set_ink(&[points.to_vec()])
                .set_opacity(0.5);
            annotation.finish(&mut looks).expect("written");
            looks.finish(&mut edit).expect("fonts");
            let found = only(&edit);
            let is_drawn = kind.is_markup() && kind != AnnotationKind::Projection
                || kind == AnnotationKind::Watermark;
            assert_eq!(found.has_appearance(), is_drawn, "{kind:?}");
            assert_eq!(found.opacity(), 0.5);
            assert!(!found.rect().is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn only_visible_changes_draw_again() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let rect = Rect::new(10.0, 10.0, 90.0, 50.0);
        let square = AnnotationEdit::create(&mut edit, 0, AnnotationKind::Square, rect)
            .and_then(|square| square.finish(&mut looks))
            .expect("created");
        let look = only(&edit).dict().get("AP").cloned();
        let mut change = AnnotationEdit::new(&mut edit, square).expect("an annotation");
        change.set_author("A").set_rect(rect.translate(5.0, 5.0));
        change.finish(&mut looks).expect("written");
        assert_eq!(only(&edit).dict().get("AP").cloned(), look);
        assert_eq!(only(&edit).rect(), rect.translate(5.0, 5.0));
        let mut change = AnnotationEdit::new(&mut edit, square).expect("an annotation");
        change.set_color(Some(Color::Rgb([1.0, 0.0, 0.0])));
        change.finish(&mut looks).expect("written");
        assert_ne!(only(&edit).dict().get("AP").cloned(), look);
        assert!(content_of(&edit, square).contains("1 0 0 RG"));
    }

    #[test]
    fn moving_takes_all_points_along() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let rect = Rect::new(0.0, 0.0, 10.0, 10.0);
        let mut ink = AnnotationEdit::create(&mut edit, 0, AnnotationKind::Ink, rect).expect("ink");
        ink.set_ink(&[vec![Point::new(0.0, 0.0), Point::new(10.0, 10.0)]])
            .set_rect(Rect::new(20.0, 0.0, 40.0, 10.0));
        ink.finish(&mut looks).expect("written");
        assert_eq!(
            only(&edit).ink(),
            [[Point::new(20.0, 0.0), Point::new(40.0, 10.0)]]
        );
    }

    #[test]
    fn a_stamp_keeps_its_picture_when_turned() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let rect = Rect::new(0.0, 0.0, 40.0, 40.0);
        let mut stamp =
            AnnotationEdit::create(&mut edit, 0, AnnotationKind::Stamp, rect).expect("ok");
        let picture = StampContent::Image(b"P5 2 1 255\n\x00\xff".to_vec());
        stamp.set_stamp(&picture, &mut looks).expect("an image");
        let id = stamp.finish(&mut looks).expect("written");
        assert_eq!(only(&edit).rect(), Rect::new(0.0, 10.0, 40.0, 30.0));
        let form = current_form(&edit, &only(&edit));
        let mut change = AnnotationEdit::new(&mut edit, id).expect("a stamp");
        change.set_rotation(90.0).set_opacity(0.5);
        change.finish(&mut looks).expect("written");
        let turned = only(&edit);
        assert_eq!(current_form(&edit, &turned), form);
        assert!((turned.rect().height() - 40.0).abs() < 0.01);
        assert!((turned.rect().width() - 20.0).abs() < 0.01);
    }

    #[test]
    fn replies_and_reviews_go_with_their_annotation() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let note = AnnotationEdit::create(&mut edit, 0, AnnotationKind::Text, rect)
            .and_then(|note| note.finish(&mut looks))
            .expect("a note");
        set_popup(&mut edit, note, rect, PopupState::Open).expect("a window");
        let reply = AnnotationEdit::reply(&mut edit, note, "yes").expect("a reply");
        reply.finish(&mut looks).expect("written");
        for state in [ReviewState::Rejected, ReviewState::Accepted] {
            let review = AnnotationEdit::review(&mut edit, note, "A", state).expect("a review");
            review.finish(&mut looks).expect("written");
        }
        let owner = Annotation::find(edit.file(), note).expect("the note");
        assert_eq!(owner.replies().expect("a page").len(), 1);
        let reviews = owner.reviews("Review").expect("a page");
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].state, ReviewState::Accepted);
        delete_annotation(&mut edit, 0, note).expect("deleted");
        assert!(annotations(edit.file(), 0).expect("a page").is_empty());
    }
}
