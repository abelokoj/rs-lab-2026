//! UI-less interaction for PDF annotations and forms: hit testing, pointer enter/exit/press/
//! release, focus/blur, tab order (row, column, structure, widget), text editing sessions with
//! commit and cancel, and choice selection.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use rupdf_core::{Matrix, Point, Rect};

use super::annotation::{Annotation, AnnotationKind, annotations};
use super::appearance::{Appearances, turned};
use super::error::InteractiveError;
use super::form::{
    ChoiceOption, Field, FieldKind, FieldValue, Form, FormEdit, WritePolicy, form_resources,
    inner_box,
};
use super::layout::{Paragraph, TextLayout, TextStyle, lay_out};
use super::read;
use super::script::{ActionEffect, AnnotActionKind, KeystrokeInput, ScriptEngine};
use super::style::{AnnotationFlags, Color};
use crate::syntax::{Edit, File, ObjRef, Object};

/// Maximum structure tree nodes traversed while computing structure tab order.
const MAX_STRUCT_NODES: usize = 200_000;

/// Maximum nesting depth while traversing `/StructTreeRoot`.
const MAX_STRUCT_DEPTH: usize = 128;

/// An interactive annotation or form widget hit by a point or visited in tab order.
#[derive(Debug, Clone, PartialEq)]
pub struct HitTarget {
    /// 0-based page index.
    pub page: usize,
    /// Index in the page's `/Annots` array.
    pub index: usize,
    /// Object reference of the annotation, if indirect.
    pub id: Option<ObjRef>,
    /// Recognized PDF 2.0 annotation type.
    pub kind: Option<AnnotationKind>,
    /// Full form field name when this target is a widget.
    pub field_name: Option<String>,
    /// Form field kind when this target is a widget.
    pub field_kind: Option<FieldKind>,
    /// Bounding rectangle in page space (origin top-left, y pointing down).
    pub rect: Rect,
}

/// Tab-order policy for a page (ISO 32000-2, table 31 `/Tabs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TabOrder {
    /// Follow the page dictionary's `/Tabs` entry, defaulting to widget/annotation order.
    #[default]
    PageDefault,
    /// Top-to-bottom by row, left-to-right within each row (PDF `/R`).
    Row,
    /// Left-to-right by column, top-to-bottom within each column (PDF `/C`).
    Column,
    /// Document structure tree order (PDF `/S`), with unlisted items appended.
    Structure,
    /// Widget annotations in document order, followed by other focusable annotations (PDF `/W`/`/A`).
    Widget,
}

/// Direction to move when advancing focus with Tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TabDirection {
    /// Next focusable annotation (Tab).
    #[default]
    Forward,
    /// Previous focusable annotation (Shift+Tab).
    Backward,
}

/// Which annotations are eligible to receive focus in [`tab_order`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum FocusScope {
    /// Visible, non-read-only widgets and interactive links.
    #[default]
    Interactive,
    /// All visible widgets and links, including read-only ones.
    AllVisible,
}

/// Returns the topmost visible annotation or widget at `point` (in page space, y pointing down).
///
/// # Errors
///
/// Returns an error if `page` does not exist.
pub fn hit_test(
    file: &File,
    page: usize,
    point: Point,
) -> Result<Option<HitTarget>, InteractiveError> {
    Ok(hit_test_all(file, page, point)?.into_iter().next())
}

/// Lists all visible annotations at `point` (in page space, y pointing down), front to back.
///
/// # Errors
///
/// Returns an error if `page` does not exist.
pub fn hit_test_all(
    file: &File,
    page: usize,
    point: Point,
) -> Result<Vec<HitTarget>, InteractiveError> {
    let geometry = file.page(page)?.geometry(file);
    let pdf_point = geometry.to_pdf().transform_point(point);
    hit_test_user_space(file, page, pdf_point)
}

/// Lists all visible annotations at `pdf_point` (in PDF default user space, y pointing up), front
/// to back.
///
/// # Errors
///
/// Returns an error if `page` does not exist.
pub fn hit_test_user_space(
    file: &File,
    page: usize,
    pdf_point: Point,
) -> Result<Vec<HitTarget>, InteractiveError> {
    let geometry = file.page(page)?.geometry(file);
    let to_page = geometry.to_page();
    let list = annotations(file, page)?;
    let form = Form::new(file);
    let widget_fields = widget_field_index(&form);
    let mut hits = Vec::new();
    // Reverse order so frontmost annotations come first.
    for annot in list.into_iter().rev() {
        if !is_hittable(&annot) {
            continue;
        }
        if !contains_pdf_point(&annot, pdf_point) {
            continue;
        }
        hits.push(build_target(&annot, to_page, &widget_fields));
    }
    Ok(hits)
}

/// Returns focusable annotations on `page` sorted according to `order`.
///
/// # Errors
///
/// Returns an error if `page` does not exist.
pub fn tab_order(
    file: &File,
    page: usize,
    order: TabOrder,
    scope: FocusScope,
) -> Result<Vec<HitTarget>, InteractiveError> {
    let page_obj = file.page(page)?;
    let to_page = page_obj.geometry(file).to_page();
    let effective = match order {
        TabOrder::PageDefault => match read::name(file, page_obj.dict(), "Tabs")
            .as_ref()
            .map(|n| n.as_bytes())
        {
            Some(b"R") => TabOrder::Row,
            Some(b"C") => TabOrder::Column,
            Some(b"S") => TabOrder::Structure,
            _ => TabOrder::Widget,
        },
        explicit => explicit,
    };

    let form = Form::new(file);
    let widget_fields = widget_field_index(&form);
    let mut items: Vec<HitTarget> = annotations(file, page)?
        .into_iter()
        .filter(|annot| is_focusable(annot, &form, scope))
        .map(|annot| build_target(&annot, to_page, &widget_fields))
        .collect();

    match effective {
        TabOrder::Row => sort_by_row(&mut items),
        TabOrder::Column => sort_by_column(&mut items),
        TabOrder::Structure => sort_by_structure(file, page_obj.id(), &mut items),
        TabOrder::Widget | TabOrder::PageDefault => {
            items.sort_by_key(|item| {
                let is_widget = item.kind == Some(AnnotationKind::Widget);
                (usize::from(!is_widget), item.index)
            });
        }
    }
    Ok(items)
}

/// Returns the next (or previous) focusable annotation on `page` relative to `current`.
///
/// Wraps around at the ends of the page's tab order.
///
/// # Errors
///
/// Returns an error if `page` does not exist.
pub fn next_focusable(
    file: &File,
    page: usize,
    current: Option<ObjRef>,
    order: TabOrder,
    direction: TabDirection,
) -> Result<Option<HitTarget>, InteractiveError> {
    let ordered = tab_order(file, page, order, FocusScope::Interactive)?;
    if ordered.is_empty() {
        return Ok(None);
    }
    let Some(current) = current else {
        return Ok(match direction {
            TabDirection::Forward => ordered.into_iter().next(),
            TabDirection::Backward => ordered.into_iter().last(),
        });
    };
    let pos = ordered.iter().position(|item| item.id == Some(current));
    let next_index = match (pos, direction) {
        (Some(i), TabDirection::Forward) => (i + 1) % ordered.len(),
        (Some(0), TabDirection::Backward) => ordered.len() - 1,
        (Some(i), TabDirection::Backward) => i - 1,
        (None, TabDirection::Forward) => 0,
        (None, TabDirection::Backward) => ordered.len() - 1,
    };
    Ok(ordered.into_iter().nth(next_index))
}

/// Direction for moving the caret inside a [`TextSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaretDirection {
    /// One character left (previous character).
    Left,
    /// One character right (next character).
    Right,
    /// One visual line up.
    Up,
    /// One visual line down.
    Down,
    /// Start of the current visual line.
    LineStart,
    /// End of the current visual line.
    LineEnd,
    /// Start of the text.
    DocumentStart,
    /// End of the text.
    DocumentEnd,
    /// Start of the previous word.
    WordLeft,
    /// End of the next word.
    WordRight,
}

/// Whether caret movement collapses or extends the selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SelectionMode {
    /// Collapse the selection to the new caret position.
    #[default]
    Move,
    /// Keep the selection anchor fixed and move the caret.
    Extend,
}

/// UI-less text editing session for a text field or editable combo box, with commit and cancel.
#[derive(Debug, Clone)]
pub struct TextSession {
    field_id: ObjRef,
    widget_id: ObjRef,
    field_name: String,
    original: String,
    text: String,
    anchor: usize,
    caret: usize,
    multiline: bool,
    password: bool,
    max_len: Option<usize>,
    preferred_x: Option<f32>,
}

impl TextSession {
    /// Opens an editing session for `widget_id` (a text field or editable combo box).
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NotAField`], [`InteractiveError::ReadOnly`], or
    /// [`InteractiveError::WrongType`] if the widget does not accept typed text.
    pub fn open(file: &File, widget_id: ObjRef) -> Result<Self, InteractiveError> {
        let (field, _) = Form::new(file)
            .find_by_widget(widget_id)
            .ok_or(InteractiveError::NotAField)?;
        if field.is_read_only() {
            return Err(InteractiveError::ReadOnly(field.full_name().to_owned()));
        }
        let accepts_text = matches!(field.kind(), Some(FieldKind::Text))
            || (field.kind() == Some(FieldKind::ComboBox) && field.is_editable());
        if !accepts_text {
            return Err(InteractiveError::WrongType(
                "field does not accept text editing",
            ));
        }
        let field_id = field.id().ok_or(InteractiveError::NotAField)?;
        let original = field.value().to_plain_string();
        let len = original.len();
        Ok(Self {
            field_id,
            widget_id,
            field_name: field.full_name().to_owned(),
            text: original.clone(),
            original,
            anchor: 0,
            caret: len,
            multiline: field.kind() == Some(FieldKind::Text) && field.is_multiline(),
            password: field.kind() == Some(FieldKind::Text) && field.is_password(),
            max_len: field.max_len(),
            preferred_x: None,
        })
    }

    /// Returns the owning form field's object reference.
    #[must_use]
    pub const fn field_id(&self) -> ObjRef {
        self.field_id
    }

    /// Returns the active widget's object reference.
    #[must_use]
    pub const fn widget_id(&self) -> ObjRef {
        self.widget_id
    }

    /// Returns the full name of the edited field.
    #[must_use]
    pub fn field_name(&self) -> &str {
        &self.field_name
    }

    /// Returns the original text before editing began.
    #[must_use]
    pub fn original(&self) -> &str {
        &self.original
    }

    /// Returns the current un-committed buffer text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns the caret byte offset in [`Self::text`].
    #[must_use]
    pub const fn caret(&self) -> usize {
        self.caret
    }

    /// Returns the selection anchor byte offset in [`Self::text`].
    #[must_use]
    pub const fn anchor(&self) -> usize {
        self.anchor
    }

    /// Returns the selected byte range (`start..end`, empty when nothing is selected).
    #[must_use]
    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    /// Returns the currently selected slice of text.
    #[must_use]
    pub fn selected_text(&self) -> &str {
        self.text.get(self.selection()).unwrap_or_default()
    }

    /// Returns whether the buffer differs from [`Self::original`].
    #[must_use]
    pub fn is_modified(&self) -> bool {
        self.text != self.original
    }

    /// Returns whether the field accepts line breaks.
    #[must_use]
    pub const fn is_multiline(&self) -> bool {
        self.multiline
    }

    /// Returns whether characters are masked for display.
    #[must_use]
    pub const fn is_password(&self) -> bool {
        self.password
    }

    /// Returns the character limit (`/MaxLen`), if any.
    #[must_use]
    pub const fn max_len(&self) -> Option<usize> {
        self.max_len
    }

    /// Selects the entire text buffer.
    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.text.len();
        self.preferred_x = None;
    }

    /// Sets the selection anchor and caret, clamping both to valid UTF-8 character boundaries.
    pub fn set_selection(&mut self, anchor: usize, caret: usize) {
        self.anchor = clamp_boundary(&self.text, anchor);
        self.caret = clamp_boundary(&self.text, caret);
        self.preferred_x = None;
    }

    /// Returns UTF-16 code unit offsets `(sel_start, sel_end)` for Acrobat keystroke scripts.
    #[must_use]
    pub fn selection_utf16(&self) -> (i32, i32) {
        let range = self.selection();
        let start = utf16_offset(&self.text, range.start);
        let end = utf16_offset(&self.text, range.end);
        (start, end)
    }

    /// Replaces the current selection with `input`, respecting single-line and `max_len` constraints.
    ///
    /// Returns `true` if the buffer changed.
    pub fn insert(&mut self, input: &str) -> bool {
        let cleaned = if self.multiline {
            input.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            input.replace(['\r', '\n'], "")
        };
        let range = self.selection();
        if cleaned.is_empty() && range.is_empty() {
            return false;
        }
        let inserted = if let Some(limit) = self.max_len {
            let kept_chars =
                self.text[..range.start].chars().count() + self.text[range.end..].chars().count();
            let room = limit.saturating_sub(kept_chars);
            cleaned.chars().take(room).collect::<String>()
        } else {
            cleaned
        };
        if inserted.is_empty() && range.is_empty() {
            return false;
        }
        let new_caret = range.start + inserted.len();
        self.text.replace_range(range, &inserted);
        self.anchor = new_caret;
        self.caret = new_caret;
        self.preferred_x = None;
        true
    }

    /// Deletes the active selection, or the character before the caret (Backspace).
    ///
    /// Returns `true` if the buffer changed.
    pub fn delete_backward(&mut self) -> bool {
        let range = self.selection();
        if !range.is_empty() {
            self.text.replace_range(range.clone(), "");
            self.anchor = range.start;
            self.caret = range.start;
            self.preferred_x = None;
            return true;
        }
        let Some(prev) = prev_char_boundary(&self.text, self.caret) else {
            return false;
        };
        self.text.replace_range(prev..self.caret, "");
        self.anchor = prev;
        self.caret = prev;
        self.preferred_x = None;
        true
    }

    /// Deletes the active selection, or the character after the caret (Delete).
    ///
    /// Returns `true` if the buffer changed.
    pub fn delete_forward(&mut self) -> bool {
        let range = self.selection();
        if !range.is_empty() {
            self.text.replace_range(range.clone(), "");
            self.anchor = range.start;
            self.caret = range.start;
            self.preferred_x = None;
            return true;
        }
        let Some(next) = next_char_boundary(&self.text, self.caret) else {
            return false;
        };
        self.text.replace_range(self.caret..next, "");
        self.anchor = self.caret;
        self.preferred_x = None;
        true
    }

    /// Moves the caret in `direction`, collapsing or extending the selection according to `mode`.
    pub fn move_caret(
        &mut self,
        direction: CaretDirection,
        mode: SelectionMode,
        file: &File,
        appearances: &mut Appearances,
    ) {
        let keep_x = matches!(direction, CaretDirection::Up | CaretDirection::Down);
        let new_caret = match direction {
            CaretDirection::Left => {
                if mode == SelectionMode::Move && !self.selection().is_empty() {
                    self.selection().start
                } else {
                    prev_char_boundary(&self.text, self.caret).unwrap_or(self.caret)
                }
            }
            CaretDirection::Right => {
                if mode == SelectionMode::Move && !self.selection().is_empty() {
                    self.selection().end
                } else {
                    next_char_boundary(&self.text, self.caret).unwrap_or(self.caret)
                }
            }
            CaretDirection::DocumentStart => 0,
            CaretDirection::DocumentEnd => self.text.len(),
            CaretDirection::WordLeft => prev_word_boundary(&self.text, self.caret),
            CaretDirection::WordRight => next_word_boundary(&self.text, self.caret),
            CaretDirection::LineStart => {
                if let Some((layout, _, _)) = self.build_layout(file, appearances) {
                    layout.line_range(self.caret).start
                } else {
                    0
                }
            }
            CaretDirection::LineEnd => {
                if let Some((layout, _, _)) = self.build_layout(file, appearances) {
                    layout.line_range(self.caret).end
                } else {
                    self.text.len()
                }
            }
            CaretDirection::Up | CaretDirection::Down => {
                if let Some((layout, _, _)) = self.build_layout(file, appearances) {
                    let x = *self
                        .preferred_x
                        .get_or_insert_with(|| layout.caret(self.caret).x);
                    let delta = if direction == CaretDirection::Up {
                        -1
                    } else {
                        1
                    };
                    layout
                        .offset_beside(self.caret, delta, x)
                        .unwrap_or(if delta < 0 { 0 } else { self.text.len() })
                } else {
                    self.caret
                }
            }
        };
        if !keep_x {
            self.preferred_x = None;
        }
        self.caret = clamp_boundary(&self.text, new_caret);
        if mode == SelectionMode::Move {
            self.anchor = self.caret;
        }
    }

    /// Places the caret at the character nearest to `page_point` (in page space, y pointing down).
    pub fn click_at(
        &mut self,
        page_point: Point,
        mode: SelectionMode,
        file: &File,
        appearances: &mut Appearances,
    ) {
        let Some((layout, local_origin, to_local)) = self.build_layout(file, appearances) else {
            return;
        };
        let local = to_local.transform_point(page_point);
        let lx = local.x - local_origin.x;
        let ly = local_origin.y - local.y;
        let offset = layout.offset_at(lx, ly);
        self.caret = clamp_boundary(&self.text, offset);
        if mode == SelectionMode::Move {
            self.anchor = self.caret;
        }
        self.preferred_x = None;
    }

    /// Returns the caret rectangle in page space (y pointing down) for rendering a cursor.
    #[must_use]
    pub fn caret_rect(&self, file: &File, appearances: &mut Appearances) -> Option<Rect> {
        let (layout, origin, to_local) = self.build_layout(file, appearances)?;
        let from_local = to_local.invert()?;
        let place = layout.caret(self.caret);
        let local_rect = Rect::new(
            origin.x + place.x,
            origin.y - place.bottom,
            origin.x + place.x + 1.0,
            origin.y - place.top,
        );
        Some(from_local.transform_rect(local_rect))
    }

    /// Returns the selection highlight rectangles in page space (y pointing down).
    #[must_use]
    pub fn selection_rects(&self, file: &File, appearances: &mut Appearances) -> Vec<Rect> {
        let range = self.selection();
        if range.is_empty() {
            return Vec::new();
        }
        let Some((layout, origin, to_local)) = self.build_layout(file, appearances) else {
            return Vec::new();
        };
        let Some(from_local) = to_local.invert() else {
            return Vec::new();
        };
        layout
            .selection(&range)
            .into_iter()
            .map(|r| {
                let local_rect = Rect::new(
                    origin.x + r.x0,
                    origin.y - r.y1,
                    origin.x + r.x1,
                    origin.y - r.y0,
                );
                from_local.transform_rect(local_rect)
            })
            .collect()
    }

    /// Commits the edited text directly through [`FormEdit`] without running scripts, returning the
    /// committed string.
    ///
    /// # Errors
    ///
    /// Returns an error if storing the value or rebuilding the widget appearance fails.
    pub fn commit(
        self,
        edit: &mut Edit,
        appearances: &mut Appearances,
    ) -> Result<String, InteractiveError> {
        let value = if self.text.is_empty() {
            FieldValue::None
        } else {
            FieldValue::Text(self.text.clone())
        };
        FormEdit::new(edit).set_value(
            self.field_id,
            &value,
            WritePolicy::EnforceReadOnly,
            appearances,
        )?;
        Ok(self.text)
    }

    /// Cancels the editing session without changing the document, returning the original text.
    #[must_use]
    pub fn cancel(self) -> String {
        self.original
    }

    /// Builds a [`TextLayout`] for the current buffer along with its local `(left, top)` origin and
    /// the matrix mapping page space to the widget's rotated local coordinates.
    fn build_layout(
        &self,
        file: &File,
        appearances: &mut Appearances,
    ) -> Option<(TextLayout, Point, Matrix)> {
        let (field, widx) = Form::new(file).find_by_widget(self.widget_id)?;
        let widget = field.widgets().get(widx)?;
        let page = widget.page()?;
        let geometry = file.page(page).ok()?.geometry(file);
        let rect = widget.rect();
        if rect.is_empty() {
            return None;
        }
        let border = widget.border();
        let mk = widget.characteristics();
        let bbox = Rect::new(0.0, 0.0, rect.width(), rect.height());
        let (turn, bw, bh) = turned(bbox, mk.rotation as f32);
        let box_rect = Rect::new(0.0, 0.0, bw, bh);
        let inner = inner_box(box_rect, &border);
        let widget_to_pdf = turn.concat(Matrix::translate(rect.x0, rect.y0));
        let pdf_to_widget = widget_to_pdf.invert()?;
        let page_to_widget = geometry.to_pdf().concat(pdf_to_widget);

        let shown = if self.password {
            "*".repeat(self.text.chars().count())
        } else {
            self.text.clone()
        };
        let da = field.default_appearance();
        let form_res = form_resources(file);
        let face = appearances.fonts.named(file, &da.font, &[&form_res]);
        let size = if da.size > 0.0 {
            da.size
        } else {
            (inner.height() * 0.72).clamp(4.0, 12.0)
        };
        let style = TextStyle::new(face, size, Color::BLACK);
        let width = self.multiline.then_some(inner.width());
        let layout = lay_out(
            &mut appearances.fonts,
            &Paragraph::lines(&shown, &style, field.align()),
            width,
        );
        let top = if self.multiline {
            inner.y1
        } else {
            inner.y0.midpoint(inner.y1) + layout.height / 2.0
        };
        Some((layout, Point::new(inner.x0, top), page_to_widget))
    }
}

/// How an index selection updates a [`ChoiceSession`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ChoiceSelectionMode {
    /// Replace the current selection with the chosen index.
    #[default]
    Replace,
    /// Toggle the chosen index (multi-select list boxes only; acts like `Replace` otherwise).
    Toggle,
    /// Extend a contiguous range from the last chosen index (multi-select list boxes only).
    ExtendRange,
}

/// UI-less choice selection session for a combo box or list box, with commit and cancel.
#[derive(Debug, Clone)]
pub struct ChoiceSession {
    field_id: ObjRef,
    widget_id: ObjRef,
    field_name: String,
    options: Vec<ChoiceOption>,
    selected: Vec<usize>,
    anchor: Option<usize>,
    multi_select: bool,
    commits_on_change: bool,
}

impl ChoiceSession {
    /// Opens a choice selection session for a combo box or list box widget.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NotAField`], [`InteractiveError::ReadOnly`], or
    /// [`InteractiveError::WrongType`].
    pub fn open(file: &File, widget_id: ObjRef) -> Result<Self, InteractiveError> {
        let (field, _) = Form::new(file)
            .find_by_widget(widget_id)
            .ok_or(InteractiveError::NotAField)?;
        if field.is_read_only() {
            return Err(InteractiveError::ReadOnly(field.full_name().to_owned()));
        }
        if !matches!(field.kind(), Some(FieldKind::ComboBox | FieldKind::ListBox)) {
            return Err(InteractiveError::WrongType("not a choice field"));
        }
        let field_id = field.id().ok_or(InteractiveError::NotAField)?;
        let selected = field.selected_indices();
        let anchor = selected.first().copied();
        Ok(Self {
            field_id,
            widget_id,
            field_name: field.full_name().to_owned(),
            options: field.options(),
            selected,
            anchor,
            multi_select: field.is_multi_select(),
            commits_on_change: field.commits_on_change(),
        })
    }

    /// Returns the field's object reference.
    #[must_use]
    pub const fn field_id(&self) -> ObjRef {
        self.field_id
    }

    /// Returns the widget's object reference.
    #[must_use]
    pub const fn widget_id(&self) -> ObjRef {
        self.widget_id
    }

    /// Returns the field's full name.
    #[must_use]
    pub fn field_name(&self) -> &str {
        &self.field_name
    }

    /// Returns the available choice options.
    #[must_use]
    pub fn options(&self) -> &[ChoiceOption] {
        &self.options
    }

    /// Returns the currently selected 0-based option indices (sorted ascending).
    #[must_use]
    pub fn selected(&self) -> &[usize] {
        &self.selected
    }

    /// Returns whether multiple indices can be selected at once.
    #[must_use]
    pub const fn is_multi_select(&self) -> bool {
        self.multi_select
    }

    /// Returns whether a selection change should commit immediately.
    #[must_use]
    pub const fn commits_on_change(&self) -> bool {
        self.commits_on_change
    }

    /// Updates the selection with option `index` according to `mode`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidValue`] if `index` is out of range.
    pub fn select_index(
        &mut self,
        index: usize,
        mode: ChoiceSelectionMode,
    ) -> Result<(), InteractiveError> {
        if index >= self.options.len() {
            return Err(InteractiveError::InvalidValue {
                field: self.field_name.clone(),
                reason: "option index out of range",
            });
        }
        if !self.multi_select || mode == ChoiceSelectionMode::Replace {
            self.selected = vec![index];
            self.anchor = Some(index);
            return Ok(());
        }
        match mode {
            ChoiceSelectionMode::Toggle => {
                if let Some(pos) = self.selected.iter().position(|&i| i == index) {
                    self.selected.remove(pos);
                } else {
                    self.selected.push(index);
                    self.selected.sort_unstable();
                }
                self.anchor = Some(index);
            }
            ChoiceSelectionMode::ExtendRange => {
                let start = self.anchor.unwrap_or(index);
                let (lo, hi) = (start.min(index), start.max(index));
                self.selected = (lo..=hi).collect();
            }
            ChoiceSelectionMode::Replace => unreachable!(),
        }
        Ok(())
    }

    /// Selects the option matching `value` by export value or display label.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidValue`] if no option matches.
    pub fn select_value(&mut self, value: &str) -> Result<(), InteractiveError> {
        let index = self
            .options
            .iter()
            .position(|opt| opt.export == value || opt.label == value)
            .ok_or_else(|| InteractiveError::InvalidValue {
                field: self.field_name.clone(),
                reason: "no matching option",
            })?;
        self.select_index(index, ChoiceSelectionMode::Replace)
    }

    /// Clears all selected options.
    pub fn clear(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    /// Converts the current selection into a [`FieldValue`].
    #[must_use]
    pub fn to_field_value(&self) -> FieldValue {
        match self.selected.as_slice() {
            [] => FieldValue::None,
            [one] => self
                .options
                .get(*one)
                .map_or(FieldValue::None, |o| FieldValue::Text(o.export.clone())),
            many => FieldValue::Choices(
                many.iter()
                    .filter_map(|&i| self.options.get(i).map(|o| o.export.clone()))
                    .collect(),
            ),
        }
    }

    /// Commits the selection directly through [`FormEdit`] and returns the stored [`FieldValue`].
    ///
    /// # Errors
    ///
    /// Returns an error if updating the field or appearance fails.
    pub fn commit(
        self,
        edit: &mut Edit,
        appearances: &mut Appearances,
    ) -> Result<FieldValue, InteractiveError> {
        let value = self.to_field_value();
        FormEdit::new(edit).set_selected_indices(
            self.field_id,
            &self.selected,
            WritePolicy::EnforceReadOnly,
            appearances,
        )?;
        Ok(value)
    }

    /// Cancels the selection session without modifying the document.
    pub fn cancel(self) {}
}

/// Outcome of a UI-less pointer, keyboard, or focus event processed by [`Interaction`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InteractionOutcome {
    /// Whether the document's underlying snapshot changed.
    pub changed: bool,
    /// Annotation hit by a pointer event, if any.
    pub hit: Option<HitTarget>,
    /// Currently hovered `(page, id)` after the event.
    pub hovered: Option<(usize, ObjRef)>,
    /// Currently focused `(page, id)` after the event.
    pub focused: Option<(usize, ObjRef)>,
    /// Any viewer/document effects triggered by PDF actions or form scripts.
    pub effects: Vec<ActionEffect>,
}

/// UI-less interaction controller tracking hover, press, focus, and active text editing sessions.
///
/// Works with [`ScriptEngine`] in either [`ScriptMode::Disabled`](super::ScriptMode::Disabled) or
/// [`ScriptMode::Enabled`](super::ScriptMode::Enabled), so callers get full hit testing, hover,
/// press, release, focus, blur, tab navigation, text editing, and choice selection with or without
/// `JavaScript`.
#[derive(Debug, Clone, Default)]
pub struct Interaction {
    hovered: Option<(usize, ObjRef)>,
    pressed: Option<(usize, ObjRef)>,
    focused: Option<(usize, ObjRef)>,
    editing: Option<TextSession>,
}

impl Interaction {
    /// Creates an idle interaction controller with nothing hovered, pressed, or focused.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the currently hovered `(page, id)`, if any.
    #[must_use]
    pub const fn hovered(&self) -> Option<(usize, ObjRef)> {
        self.hovered
    }

    /// Returns the currently pressed `(page, id)`, if any.
    #[must_use]
    pub const fn pressed(&self) -> Option<(usize, ObjRef)> {
        self.pressed
    }

    /// Returns the currently focused `(page, id)`, if any.
    #[must_use]
    pub const fn focused(&self) -> Option<(usize, ObjRef)> {
        self.focused
    }

    /// Returns the active [`TextSession`] if a text field or editable combo box is being edited.
    #[must_use]
    pub const fn text_session(&self) -> Option<&TextSession> {
        self.editing.as_ref()
    }

    /// Returns a mutable reference to the active [`TextSession`], if any.
    #[must_use]
    pub const fn text_session_mut(&mut self) -> Option<&mut TextSession> {
        self.editing.as_mut()
    }

    /// Handles pointer movement at `point` (page space, y down), firing `MouseExit` and
    /// `MouseEnter` when the hovered annotation changes.
    ///
    /// # Errors
    ///
    /// Returns an error if `page` is invalid or an enter/exit action script fails.
    pub fn pointer_move(
        &mut self,
        engine: &mut ScriptEngine,
        page: usize,
        point: Point,
    ) -> Result<InteractionOutcome, InteractiveError> {
        let file = engine.snapshot();
        let hit = hit_test(&file, page, point)?;
        let next = hit.as_ref().and_then(|h| h.id.map(|id| (page, id)));
        let mut effects = Vec::new();
        if next != self.hovered {
            if let Some((_, prev_id)) = self.hovered {
                effects.extend(engine.run_annot_action(prev_id, AnnotActionKind::MouseExit)?);
            }
            self.hovered = next;
            if let Some((_, new_id)) = next {
                effects.extend(engine.run_annot_action(new_id, AnnotActionKind::MouseEnter)?);
            }
        }
        Ok(InteractionOutcome {
            changed: !effects.is_empty(),
            hit,
            hovered: self.hovered,
            focused: self.focused,
            effects,
        })
    }

    /// Handles pointer press at `point` (page space, y down): fires `MouseDown`, transfers focus,
    /// and opens a [`TextSession`] if a text field was pressed.
    ///
    /// # Errors
    ///
    /// Returns an error if `page` is invalid or an action/commit script fails.
    pub fn pointer_down(
        &mut self,
        engine: &mut ScriptEngine,
        page: usize,
        point: Point,
    ) -> Result<InteractionOutcome, InteractiveError> {
        let file = engine.snapshot();
        let hit = hit_test(&file, page, point)?;
        let target = hit.as_ref().and_then(|h| h.id.map(|id| (page, id)));
        let mut outcome = InteractionOutcome {
            hit,
            hovered: self.hovered,
            focused: self.focused,
            ..InteractionOutcome::default()
        };

        if target != self.focused {
            let blur_out = self.blur(engine)?;
            outcome.changed |= blur_out.changed;
            outcome.effects.extend(blur_out.effects);
            if let Some((p, id)) = target {
                let focus_out = self.focus(engine, p, id)?;
                outcome.changed |= focus_out.changed;
                outcome.effects.extend(focus_out.effects);
            }
        }

        self.pressed = target;
        if let Some(session) = &mut self.editing
            && target.is_some_and(|(_, id)| id == session.widget_id())
        {
            engine.with_appearances(|file, appearances| {
                session.click_at(point, SelectionMode::Move, file, appearances);
            });
        }
        if let Some((_, id)) = target {
            outcome
                .effects
                .extend(engine.run_annot_action(id, AnnotActionKind::MouseDown)?);
        }
        outcome.focused = self.focused;
        Ok(outcome)
    }

    /// Handles pointer release at `point` (page space, y down): fires `MouseUp` and activates
    /// clicked widgets (check boxes, radio buttons, push buttons, list box items, and links).
    ///
    /// # Errors
    ///
    /// Returns an error if `page` is invalid or an action/validation script fails.
    pub fn pointer_up(
        &mut self,
        engine: &mut ScriptEngine,
        page: usize,
        point: Point,
    ) -> Result<InteractionOutcome, InteractiveError> {
        let file = engine.snapshot();
        let hit = hit_test(&file, page, point)?;
        let target = hit.as_ref().and_then(|h| h.id.map(|id| (page, id)));
        let was_pressed = self.pressed.take();
        let mut outcome = InteractionOutcome {
            hit: hit.clone(),
            hovered: self.hovered,
            focused: self.focused,
            ..InteractionOutcome::default()
        };

        if let Some((p, id)) = target
            && was_pressed == Some((p, id))
        {
            if let Some((field, widx)) = Form::new(&file).find_by_widget(id)
                && !field.is_read_only()
            {
                match field.kind() {
                    Some(FieldKind::CheckBox) => {
                        let next = if field.is_checked() {
                            FieldValue::Button("Off".to_owned())
                        } else {
                            let on = field
                                .widgets()
                                .get(widx)
                                .map_or_else(|| "Yes".to_owned(), |w| w.on_state());
                            FieldValue::Button(on)
                        };
                        if let Some(fid) = field.id() {
                            let res = engine.commit_field_value(
                                fid,
                                &next,
                                WritePolicy::EnforceReadOnly,
                            )?;
                            outcome.changed |= res.accepted;
                            outcome.effects.extend(res.effects);
                        }
                    }
                    Some(FieldKind::RadioGroup) => {
                        let widget = field.widgets().get(widx);
                        if let Some(widget) = widget {
                            let on = widget.on_state();
                            let is_on = widget.appearance_state().as_deref() == Some(on.as_str());
                            let next = if is_on && !field.no_toggle_to_off() {
                                FieldValue::Button("Off".to_owned())
                            } else {
                                FieldValue::Button(on)
                            };
                            if let Some(fid) = field.id() {
                                let res = engine.commit_field_value(
                                    fid,
                                    &next,
                                    WritePolicy::EnforceReadOnly,
                                )?;
                                outcome.changed |= res.accepted;
                                outcome.effects.extend(res.effects);
                            }
                        }
                    }
                    Some(FieldKind::ListBox) => {
                        if let Some(index) = listbox_row_at(&file, &field, widx, page, point) {
                            let sel_out = self.select_choice(engine, id, &[index])?;
                            outcome.changed |= sel_out.changed;
                            outcome.effects.extend(sel_out.effects);
                        }
                    }
                    _ => {}
                }
            }
            outcome
                .effects
                .extend(engine.run_annot_action(id, AnnotActionKind::MouseUp)?);
        }
        outcome.focused = self.focused;
        Ok(outcome)
    }

    /// Moves focus to annotation or widget `id` on `page`, blurring any previously focused target
    /// and opening a [`TextSession`] if `id` is a text field or editable combo box.
    ///
    /// # Errors
    ///
    /// Returns an error if blurring or running focus actions fails.
    pub fn focus(
        &mut self,
        engine: &mut ScriptEngine,
        page: usize,
        id: ObjRef,
    ) -> Result<InteractionOutcome, InteractiveError> {
        let mut outcome = InteractionOutcome {
            hovered: self.hovered,
            ..InteractionOutcome::default()
        };
        if self.focused == Some((page, id)) {
            outcome.focused = self.focused;
            return Ok(outcome);
        }
        let blur_out = self.blur(engine)?;
        outcome.changed |= blur_out.changed;
        outcome.effects.extend(blur_out.effects);

        self.focused = Some((page, id));
        let file = engine.snapshot();
        if let Ok(session) = TextSession::open(&file, id) {
            self.editing = Some(session);
        }
        outcome
            .effects
            .extend(engine.run_annot_action(id, AnnotActionKind::Focus)?);
        outcome.focused = self.focused;
        Ok(outcome)
    }

    /// Removes focus from the current annotation, committing any active [`TextSession`] first and
    /// firing `Blur`.
    ///
    /// # Errors
    ///
    /// Returns an error if committing or running the blur script fails.
    pub fn blur(
        &mut self,
        engine: &mut ScriptEngine,
    ) -> Result<InteractionOutcome, InteractiveError> {
        let mut outcome = InteractionOutcome {
            hovered: self.hovered,
            ..InteractionOutcome::default()
        };
        if self.editing.is_some() {
            let commit_out = self.commit_edit(engine)?;
            outcome.changed |= commit_out.changed;
            outcome.effects.extend(commit_out.effects);
        }
        if let Some((_, prev_id)) = self.focused.take() {
            outcome
                .effects
                .extend(engine.run_annot_action(prev_id, AnnotActionKind::Blur)?);
        }
        outcome.focused = None;
        Ok(outcome)
    }

    /// Moves focus forward or backward in `page`'s tab order.
    ///
    /// # Errors
    ///
    /// Returns an error if `page` is invalid or blur/focus actions fail.
    pub fn tab(
        &mut self,
        engine: &mut ScriptEngine,
        page: usize,
        direction: TabDirection,
        order: TabOrder,
    ) -> Result<InteractionOutcome, InteractiveError> {
        let current = self.focused.and_then(|(p, id)| (p == page).then_some(id));
        let file = engine.snapshot();
        let next = next_focusable(&file, page, current, order, direction)?;
        let Some(target) = next.and_then(|t| t.id) else {
            return self.blur(engine);
        };
        self.focus(engine, page, target)
    }

    /// Types `input` into the active [`TextSession`], running `/AA /K` (keystroke) when scripts
    /// are enabled and rejecting the keystroke if `event.rc` becomes `false`.
    ///
    /// Returns `true` if the keystroke was accepted and applied to the editing buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the keystroke script throws or hits a limit.
    pub fn type_text(
        &mut self,
        engine: &mut ScriptEngine,
        input: &str,
    ) -> Result<bool, InteractiveError> {
        let Some(session) = &mut self.editing else {
            return Ok(false);
        };
        let (sel_start, sel_end) = session.selection_utf16();
        let ks = engine.keystroke(
            session.field_id(),
            &KeystrokeInput {
                current_value: session.text().to_owned(),
                change: input.to_owned(),
                sel_start,
                sel_end,
                key_down: true,
                will_commit: false,
                ..KeystrokeInput::default()
            },
        )?;
        if !ks.accepted {
            return Ok(false);
        }
        Ok(session.insert(&ks.change))
    }

    /// Commits the active [`TextSession`] through `engine` (running Keystroke -> Validate ->
    /// Calculate -> Format when scripts are enabled).
    ///
    /// If validation rejects the edit, the document keeps its previous value and the editing
    /// session is closed.
    ///
    /// # Errors
    ///
    /// Returns an error if a script or form update fails.
    pub fn commit_edit(
        &mut self,
        engine: &mut ScriptEngine,
    ) -> Result<InteractionOutcome, InteractiveError> {
        let Some(session) = self.editing.take() else {
            return Ok(InteractionOutcome {
                hovered: self.hovered,
                focused: self.focused,
                ..InteractionOutcome::default()
            });
        };
        if !session.is_modified() {
            return Ok(InteractionOutcome {
                hovered: self.hovered,
                focused: self.focused,
                ..InteractionOutcome::default()
            });
        }
        let proposed = if session.text().is_empty() {
            FieldValue::None
        } else {
            FieldValue::Text(session.text().to_owned())
        };
        let res = engine.commit_field_value(
            session.field_id(),
            &proposed,
            WritePolicy::EnforceReadOnly,
        )?;
        Ok(InteractionOutcome {
            changed: res.accepted,
            hit: None,
            hovered: self.hovered,
            focused: self.focused,
            effects: res.effects,
        })
    }

    /// Cancels the active [`TextSession`], discarding unsaved edits without changing the document.
    pub fn cancel_edit(&mut self) -> Option<String> {
        self.editing.take().map(TextSession::cancel)
    }

    /// Selects option `indices` in a combo box or list box widget and commits through `engine`.
    ///
    /// # Errors
    ///
    /// Returns an error if the widget is not a choice field, an index is invalid, or a script
    /// fails.
    pub fn select_choice(
        &mut self,
        engine: &mut ScriptEngine,
        widget_id: ObjRef,
        indices: &[usize],
    ) -> Result<InteractionOutcome, InteractiveError> {
        let file = engine.snapshot();
        let mut session = ChoiceSession::open(&file, widget_id)?;
        session.clear();
        for (pos, &idx) in indices.iter().enumerate() {
            let mode = if pos == 0 {
                ChoiceSelectionMode::Replace
            } else {
                ChoiceSelectionMode::Toggle
            };
            session.select_index(idx, mode)?;
        }
        let proposed = session.to_field_value();
        let res = engine.commit_field_value(
            session.field_id(),
            &proposed,
            WritePolicy::EnforceReadOnly,
        )?;
        Ok(InteractionOutcome {
            changed: res.accepted,
            hit: None,
            hovered: self.hovered,
            focused: self.focused,
            effects: res.effects,
        })
    }
}

// ----- Hit-test & tab-order helpers -----

fn widget_field_index(form: &Form) -> HashMap<u32, (String, Option<FieldKind>)> {
    let mut map = HashMap::new();
    for field in form.fields() {
        for widget in field.widgets() {
            if let Some(id) = widget.id() {
                map.insert(id.number, (field.full_name().to_owned(), field.kind()));
            }
        }
    }
    map
}

fn build_target(
    annot: &Annotation,
    to_page: Matrix,
    widget_fields: &HashMap<u32, (String, Option<FieldKind>)>,
) -> HitTarget {
    let (field_name, field_kind) = annot
        .id()
        .and_then(|id| widget_fields.get(&id.number))
        .map_or((None, None), |(name, kind)| (Some(name.clone()), *kind));
    HitTarget {
        page: annot.page(),
        index: annot.index(),
        id: annot.id(),
        kind: annot.kind(),
        field_name,
        field_kind,
        rect: to_page.transform_rect(annot.rect()),
    }
}

fn is_hittable(annot: &Annotation) -> bool {
    let flags = annot.flags();
    if flags.contains(AnnotationFlags::HIDDEN)
        || (flags.contains(AnnotationFlags::NO_VIEW)
            && !flags.contains(AnnotationFlags::TOGGLE_NO_VIEW))
    {
        return false;
    }
    annot.kind() != Some(AnnotationKind::Popup) && !annot.rect().is_empty()
}

fn is_focusable(annot: &Annotation, form: &Form, scope: FocusScope) -> bool {
    if !is_hittable(annot) {
        return false;
    }
    let flags = annot.flags();
    if scope == FocusScope::Interactive && flags.contains(AnnotationFlags::READ_ONLY) {
        return false;
    }
    match annot.kind() {
        Some(AnnotationKind::Widget) => {
            if scope == FocusScope::Interactive
                && let Some(id) = annot.id()
                && let Some((field, _)) = form.find_by_widget(id)
            {
                return !field.is_read_only();
            }
            true
        }
        Some(AnnotationKind::Link) => true,
        _ => false,
    }
}

fn contains_pdf_point(annot: &Annotation, point: Point) -> bool {
    match annot.kind() {
        Some(
            AnnotationKind::Highlight
            | AnnotationKind::Underline
            | AnnotationKind::Squiggly
            | AnnotationKind::StrikeOut
            | AnnotationKind::Link
            | AnnotationKind::Redact,
        ) => {
            let quads = annot.quads();
            if !quads.is_empty() {
                return quads.iter().any(|quad| quad.contains(point));
            }
            annot.rect().contains(point)
        }
        Some(AnnotationKind::Circle) => {
            let rect = annot.inner_rect();
            if rect.is_empty() {
                return false;
            }
            let rx = rect.width() / 2.0;
            let ry = rect.height() / 2.0;
            let dx = (point.x - rect.x0.midpoint(rect.x1)) / rx;
            let dy = (point.y - rect.y0.midpoint(rect.y1)) / ry;
            dx * dx + dy * dy <= 1.05
        }
        Some(AnnotationKind::Line) => {
            if let Some((a, b)) = annot.line() {
                let tol = (annot.border().width / 2.0).max(4.0);
                return point_segment_distance(point, a, b) <= tol;
            }
            annot.rect().contains(point)
        }
        Some(AnnotationKind::PolyLine) => {
            let verts = annot.vertices();
            if verts.len() >= 2 {
                let tol = (annot.border().width / 2.0).max(4.0);
                return verts
                    .windows(2)
                    .any(|w| point_segment_distance(point, w[0], w[1]) <= tol);
            }
            annot.rect().contains(point)
        }
        Some(AnnotationKind::Ink) => {
            let strokes = annot.ink();
            if !strokes.is_empty() {
                let tol = (annot.border().width / 2.0).max(4.0);
                return strokes.iter().any(|stroke| match stroke.as_slice() {
                    [] => false,
                    [single] => (point.x - single.x).hypot(point.y - single.y) <= tol,
                    many => many
                        .windows(2)
                        .any(|w| point_segment_distance(point, w[0], w[1]) <= tol),
                });
            }
            annot.rect().contains(point)
        }
        _ => annot.rect().contains(point),
    }
}

fn point_segment_distance(p: Point, a: Point, b: Point) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-6 {
        return (p.x - a.x).hypot(p.y - a.y);
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = a.x + t * dx;
    let proj_y = a.y + t * dy;
    (p.x - proj_x).hypot(p.y - proj_y)
}

fn sort_by_row(items: &mut Vec<HitTarget>) {
    items.sort_by(|a, b| {
        a.rect
            .y0
            .total_cmp(&b.rect.y0)
            .then(a.rect.x0.total_cmp(&b.rect.x0))
    });
    let mut rows: Vec<Vec<HitTarget>> = Vec::new();
    for item in items.drain(..) {
        let placed = rows.iter_mut().find(|row| {
            let ref_rect = row[0].rect;
            let mid_y = item.rect.y0.midpoint(item.rect.y1);
            let ref_mid = ref_rect.y0.midpoint(ref_rect.y1);
            let tol = (ref_rect.height().min(item.rect.height()) * 0.5).max(2.0);
            (mid_y - ref_mid).abs() <= tol
        });
        match placed {
            Some(row) => row.push(item),
            None => rows.push(vec![item]),
        }
    }
    for row in &mut rows {
        row.sort_by(|a, b| a.rect.x0.total_cmp(&b.rect.x0).then(a.index.cmp(&b.index)));
    }
    *items = rows.into_iter().flatten().collect();
}

fn sort_by_column(items: &mut Vec<HitTarget>) {
    items.sort_by(|a, b| {
        a.rect
            .x0
            .total_cmp(&b.rect.x0)
            .then(a.rect.y0.total_cmp(&b.rect.y0))
    });
    let mut cols: Vec<Vec<HitTarget>> = Vec::new();
    for item in items.drain(..) {
        let placed = cols.iter_mut().find(|col| {
            let ref_rect = col[0].rect;
            let mid_x = item.rect.x0.midpoint(item.rect.x1);
            let ref_mid = ref_rect.x0.midpoint(ref_rect.x1);
            let tol = (ref_rect.width().min(item.rect.width()) * 0.5).max(2.0);
            (mid_x - ref_mid).abs() <= tol
        });
        match placed {
            Some(col) => col.push(item),
            None => cols.push(vec![item]),
        }
    }
    for col in &mut cols {
        col.sort_by(|a, b| a.rect.y0.total_cmp(&b.rect.y0).then(a.index.cmp(&b.index)));
    }
    *items = cols.into_iter().flatten().collect();
}

fn sort_by_structure(file: &File, page_id: Option<ObjRef>, items: &mut [HitTarget]) {
    let root = file.get(&file.root(), "StructTreeRoot");
    let Some(root_dict) = root.as_dict() else {
        return;
    };
    let mut ranks: HashMap<u32, usize> = HashMap::new();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut stack: Vec<(Object, usize)> = Vec::new();
    if let Some(k) = root_dict.get("K") {
        stack.push((k.clone(), 0));
    }
    let mut nodes_seen = 0;
    while let Some((obj, depth)) = stack.pop() {
        if nodes_seen >= MAX_STRUCT_NODES || depth > MAX_STRUCT_DEPTH {
            break;
        }
        if let Some(id) = obj.as_reference()
            && !visited.insert(id.number)
        {
            continue;
        }
        nodes_seen += 1;
        match file.resolve(&obj) {
            Object::Array(kids) => {
                for kid in kids.iter().take(MAX_STRUCT_NODES).rev() {
                    stack.push((kid.clone(), depth + 1));
                }
            }
            Object::Dict(dict) => {
                if dict.is_type("OBJR") {
                    let on_page = match (page_id, read::reference(&dict, "Pg")) {
                        (Some(p), Some(pg)) => p.number == pg.number,
                        _ => true,
                    };
                    if on_page && let Some(target) = read::reference(&dict, "Obj") {
                        let next_rank = ranks.len();
                        ranks.entry(target.number).or_insert(next_rank);
                    }
                } else if let Some(k) = dict.get("K") {
                    stack.push((k.clone(), depth + 1));
                }
            }
            _ => {}
        }
    }
    items.sort_by_key(|item| {
        let rank = item
            .id
            .and_then(|id| ranks.get(&id.number).copied())
            .unwrap_or(usize::MAX);
        (rank, item.index)
    });
}

fn listbox_row_at(
    file: &File,
    field: &Field,
    widget_index: usize,
    page: usize,
    page_point: Point,
) -> Option<usize> {
    let widget = field.widgets().get(widget_index)?;
    let geometry = file.page(page).ok()?.geometry(file);
    let pdf_point = geometry.to_pdf().transform_point(page_point);
    let rect = widget.rect();
    let border = widget.border();
    let inner = inner_box(Rect::new(0.0, 0.0, rect.width(), rect.height()), &border);
    let local_y = pdf_point.y - rect.y0;
    if local_y < inner.y0 || local_y > inner.y1 {
        return None;
    }
    let da = field.default_appearance();
    let size = if da.size > 0.0 {
        da.size
    } else {
        10.0_f32.min((inner.height() * 0.7).max(4.0))
    };
    let row_height = (size * 1.25).max(1.0);
    let offset = ((inner.y1 - local_y) / row_height).floor() as usize;
    let index = field.top_index().saturating_add(offset);
    (index < field.options().len()).then_some(index)
}

// ----- UTF-8 / UTF-16 caret helpers -----

fn clamp_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn prev_char_boundary(text: &str, offset: usize) -> Option<usize> {
    if offset == 0 {
        return None;
    }
    let before = text.get(..clamp_boundary(text, offset))?;
    before.char_indices().next_back().map(|(i, _)| i)
}

fn next_char_boundary(text: &str, offset: usize) -> Option<usize> {
    let start = clamp_boundary(text, offset);
    let after = text.get(start..)?;
    let ch = after.chars().next()?;
    Some(start + ch.len_utf8())
}

fn prev_word_boundary(text: &str, offset: usize) -> usize {
    let before = &text[..clamp_boundary(text, offset)];
    let mut chars = before.char_indices().rev().peekable();
    while let Some(&(_, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else {
            break;
        }
    }
    let mut start = 0;
    for (idx, c) in chars {
        if c.is_whitespace() {
            break;
        }
        start = idx;
    }
    start
}

fn next_word_boundary(text: &str, offset: usize) -> usize {
    let base = clamp_boundary(text, offset);
    let after = &text[base..];
    let mut chars = after.char_indices().peekable();
    while let Some(&(_, c)) = chars.peek() {
        if !c.is_whitespace() {
            chars.next();
        } else {
            break;
        }
    }
    while let Some(&(_, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else {
            break;
        }
    }
    chars.peek().map_or(text.len(), |(i, _)| base + i)
}

fn utf16_offset(text: &str, byte_offset: usize) -> i32 {
    let prefix = &text[..clamp_boundary(text, byte_offset)];
    i32::try_from(prefix.encode_utf16().count()).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive::form::{
        ChoiceOption, FieldEdit, FieldKind, FieldValue, Form, FormEdit,
    };
    use crate::interactive::script::{RefusingFormHost, ScriptConfig, ScriptEngine, ScriptMode};
    use crate::interactive::testing::{appearances, one_page};
    use crate::syntax::{Dict, Edit, Object};

    #[test]
    fn hit_test_and_tab_orders_work_in_page_space() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        // Page is 200x200 (y up in PDF, y down in page space).
        // Top-left (y=150..170 in PDF => y=30..50 in page space)
        let tl = FormEdit::new(&mut edit)
            .create_field(
                0,
                "tl",
                FieldKind::Text,
                Rect::new(10.0, 150.0, 60.0, 170.0),
                &mut looks,
            )
            .expect("tl");
        // Bottom-left (y=20..40 in PDF => y=160..180 in page space)
        let bl = FormEdit::new(&mut edit)
            .create_field(
                0,
                "bl",
                FieldKind::Text,
                Rect::new(10.0, 20.0, 60.0, 40.0),
                &mut looks,
            )
            .expect("bl");
        // Top-right (y=150..170 in PDF => y=30..50 in page space)
        let tr = FormEdit::new(&mut edit)
            .create_field(
                0,
                "tr",
                FieldKind::Text,
                Rect::new(100.0, 150.0, 150.0, 170.0),
                &mut looks,
            )
            .expect("tr");

        // Structure tree ordering: tr, bl, tl.
        let page_id = edit.file().page(0).expect("page").id().expect("id");
        let make_objr = |target: ObjRef| {
            let mut d = Dict::new();
            d.set("Type", Object::name("OBJR"));
            d.set("Pg", page_id);
            d.set("Obj", target);
            Object::from(d)
        };
        let mut root = Dict::new();
        root.set("Type", Object::name("StructTreeRoot"));
        root.set("K", vec![make_objr(tr), make_objr(bl), make_objr(tl)]);
        let root_id = edit.add(root);
        edit.update_root(|c| c.set("StructTreeRoot", root_id));
        let file = edit.commit();

        // Hit test in page space (0, 0 top-left).
        let hit = hit_test(&file, 0, Point::new(25.0, 40.0))
            .expect("hit")
            .expect("tl hit");
        assert_eq!(hit.id, Some(tl));
        assert_eq!(hit.field_name.as_deref(), Some("tl"));

        let row_names: Vec<_> = tab_order(&file, 0, TabOrder::Row, FocusScope::Interactive)
            .expect("row")
            .into_iter()
            .filter_map(|t| t.field_name)
            .collect();
        assert_eq!(row_names, ["tl", "tr", "bl"]);

        let col_names: Vec<_> = tab_order(&file, 0, TabOrder::Column, FocusScope::Interactive)
            .expect("col")
            .into_iter()
            .filter_map(|t| t.field_name)
            .collect();
        assert_eq!(col_names, ["tl", "bl", "tr"]);

        let struct_names: Vec<_> =
            tab_order(&file, 0, TabOrder::Structure, FocusScope::Interactive)
                .expect("struct")
                .into_iter()
                .filter_map(|t| t.field_name)
                .collect();
        assert_eq!(struct_names, ["tr", "bl", "tl"]);

        let widget_names: Vec<_> = tab_order(&file, 0, TabOrder::Widget, FocusScope::Interactive)
            .expect("widget")
            .into_iter()
            .filter_map(|t| t.field_name)
            .collect();
        assert_eq!(widget_names, ["tl", "bl", "tr"]);
    }

    #[test]
    fn text_session_edit_commit_and_cancel() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let field = FormEdit::new(&mut edit)
            .create_field(
                0,
                "name",
                FieldKind::Text,
                Rect::new(10.0, 100.0, 150.0, 120.0),
                &mut looks,
            )
            .expect("field");
        let file = edit.commit();

        // Cancel discards changes.
        let mut session = TextSession::open(&file, field).expect("open");
        assert!(session.insert("Draft"));
        assert_eq!(session.text(), "Draft");
        assert_eq!(session.cancel(), "");

        // Commit stores text.
        let mut session = TextSession::open(&file, field).expect("open");
        session.insert("Ada");
        session.insert(" Lovelace");
        session.move_caret(
            CaretDirection::WordLeft,
            SelectionMode::Move,
            &file,
            &mut looks,
        );
        assert_eq!(session.caret(), 4);
        assert!(session.caret_rect(&file, &mut looks).is_some());
        session.select_all();
        assert_eq!(session.selection_rects(&file, &mut looks).len(), 1);

        let mut edit2 = Edit::new(&file);
        let committed = session.commit(&mut edit2, &mut looks).expect("commit");
        assert_eq!(committed, "Ada Lovelace");
        let updated = edit2.commit();
        assert_eq!(
            Form::new(&updated).find("name").expect("name").value(),
            FieldValue::Text("Ada Lovelace".into())
        );
    }

    #[test]
    fn interaction_controller_handles_pointer_focus_tab_typing_and_choices() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let text = FormEdit::new(&mut edit)
            .create_field(
                0,
                "first",
                FieldKind::Text,
                Rect::new(10.0, 150.0, 110.0, 170.0),
                &mut looks,
            )
            .expect("text");
        let chk = FormEdit::new(&mut edit)
            .create_field(
                0,
                "agree",
                FieldKind::CheckBox,
                Rect::new(10.0, 110.0, 30.0, 130.0),
                &mut looks,
            )
            .expect("chk");
        let list = FormEdit::new(&mut edit)
            .create_field(
                0,
                "pick",
                FieldKind::ListBox,
                Rect::new(10.0, 40.0, 110.0, 90.0),
                &mut looks,
            )
            .expect("list");
        let mut le = FieldEdit::new(&mut edit, list).expect("le");
        le.set_options(&[ChoiceOption::new("One"), ChoiceOption::new("Two")]);
        le.finish(&mut looks).expect("le finish");
        let file = edit.commit();

        let config = ScriptConfig {
            mode: ScriptMode::Disabled,
            ..ScriptConfig::default()
        };
        let mut engine =
            ScriptEngine::new(&file, appearances(), config, RefusingFormHost).expect("engine");
        let mut ui = Interaction::new();

        // Hover and click text box (PDF y=150..170 => page y=30..50).
        let mv = ui
            .pointer_move(&mut engine, 0, Point::new(20.0, 40.0))
            .expect("move");
        assert_eq!(mv.hovered, Some((0, text)));
        ui.pointer_down(&mut engine, 0, Point::new(20.0, 40.0))
            .expect("down");
        assert_eq!(ui.focused(), Some((0, text)));
        assert!(ui.type_text(&mut engine, "Hello").expect("type"));

        // Tabbing commits the text box and moves focus to checkbox.
        let tab = ui
            .tab(&mut engine, 0, TabDirection::Forward, TabOrder::Row)
            .expect("tab");
        assert!(tab.changed);
        assert_eq!(ui.focused(), Some((0, chk)));
        assert_eq!(
            Form::new(&engine.snapshot())
                .find("first")
                .expect("first")
                .value(),
            FieldValue::Text("Hello".into())
        );

        // Press and release checkbox (PDF y=110..130 => page y=70..90).
        ui.pointer_down(&mut engine, 0, Point::new(20.0, 80.0))
            .expect("down chk");
        let up = ui
            .pointer_up(&mut engine, 0, Point::new(20.0, 80.0))
            .expect("up chk");
        assert!(up.changed);
        assert!(
            Form::new(&engine.snapshot())
                .find("agree")
                .expect("agree")
                .is_checked()
        );

        // Select choice in list box.
        let ch = ui.select_choice(&mut engine, list, &[1]).expect("choice");
        assert!(ch.changed);
        assert_eq!(
            Form::new(&engine.snapshot())
                .find("pick")
                .expect("pick")
                .value(),
            FieldValue::Text("Two".into())
        );
    }
}
