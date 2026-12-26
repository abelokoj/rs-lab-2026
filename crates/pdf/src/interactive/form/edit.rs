//! Creating, editing, deleting, renaming, grouping, validating, resetting, exporting, and
//! importing PDF form fields (ISO 32000-2, clause 12.7).

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use rupdf_core::Rect;
use rupdf_core::xml::{Document as XmlDocument, Node, NodeKind, escape_attribute, escape_text};

use super::model::{
    AppearanceCharacteristics, ChoiceOption, Field, FieldKind, FieldValue, Form, MAX_FIELDS,
};
use crate::interactive::annotation_edit::update_list;
use crate::interactive::appearance::{Appearances, StampContent};
use crate::interactive::canvas::write_object;
use crate::interactive::error::InteractiveError;
use crate::interactive::read;
use crate::interactive::rich::{RichStyle, RichText};
use crate::interactive::style::{
    AnnotationFlags, Border, BorderStyle, Color, DefaultAppearance, FieldFlags, Highlight,
    TextAlign,
};
use crate::syntax::{Dict, Edit, File, Name, ObjRef, Object, PdfString};

/// Whether [`FormEdit::set_value`] enforces [`FieldFlags::READ_ONLY`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WritePolicy {
    /// Reject writes to read-only fields with [`InteractiveError::ReadOnly`].
    #[default]
    EnforceReadOnly,
    /// Allow programmatic or script writes even when the field is marked read-only.
    BypassReadOnly,
}

/// Whether `/AcroForm /NeedAppearances` should be enabled or cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NeedAppearances {
    /// Request that conforming readers regenerate widget appearances.
    Needed,
    /// Clear `/NeedAppearances` because appearances have been generated.
    Generated,
}

/// Which button icon slot of `/MK` to update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ButtonIconSlot {
    /// Normal icon (`/MK /I`).
    Normal,
    /// Rollover icon (`/MK /RI`).
    Rollover,
    /// Down / alternate icon (`/MK /IX`).
    Down,
}

/// Which fields to reset in [`FormEdit::reset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetScope<'a> {
    /// Reset every field in the form.
    All,
    /// Reset only fields whose full name (or ancestor group name) is listed.
    Include(&'a [&'a str]),
    /// Reset every field except those whose full name (or ancestor group name) is listed.
    Exclude(&'a [&'a str]),
}

/// Which fields to include when exporting values with [`export_values`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExportFilter {
    /// Respect [`FieldFlags::NO_EXPORT`] and omit fields with no value.
    #[default]
    Exportable,
    /// Include all terminal fields, even those marked `NoExport` or empty.
    All,
}

/// HTTP request method used for a `/SubmitForm` action (ISO 32000-2, table 241).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HttpMethod {
    /// HTTP `GET` (used when [`SubmitFlags::GET_METHOD`] is set and not submitting a full PDF).
    Get,
    /// HTTP `POST` (default, and always used when [`SubmitFlags::SUBMIT_PDF`] is set).
    #[default]
    Post,
}

impl HttpMethod {
    /// Returns the uppercase HTTP verb (`"GET"` or `"POST"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

impl std::fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Output format produced by [`submit_data`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SubmitFormat {
    /// HTML form URL-encoded key-value pairs (`application/x-www-form-urlencoded`).
    #[default]
    UrlEncoded,
    /// Forms Data Format (PDF-syntax FDF payload, `application/vnd.fdf`).
    Fdf,
    /// XML Forms Data Format (`application/vnd.adobe.xfdf`).
    Xfdf,
    /// JSON object mapping field names to values (`application/json`).
    Json,
    /// Entire PDF document (`application/pdf`, when [`SubmitFlags::SUBMIT_PDF`] is set).
    Pdf,
}

flags! {
    /// Submission flags from ISO 32000-2, table 241 (`/SubmitForm /Flags`).
    SubmitFlags {
        /// When set, the field list excludes the listed fields instead of including only them.
        INCLUDE_EXCLUDE = 1,
        /// Include fields that have no value.
        INCLUDE_NO_VALUE_FIELDS = 2,
        /// Submit in HTML form format (`application/x-www-form-urlencoded`).
        EXPORT_FORMAT = 3,
        /// Use HTTP GET instead of POST when submitting HTML form data.
        GET_METHOD = 4,
        /// Include pointer click coordinates.
        SUBMIT_COORDINATES = 5,
        /// Submit as XFDF instead of FDF.
        XFDF = 6,
        /// Include incremental save updates in FDF.
        INCLUDE_APPEND_SAVES = 7,
        /// Include markup annotations in FDF/XFDF.
        INCLUDE_ANNOTATIONS = 8,
        /// Submit the entire PDF document.
        SUBMIT_PDF = 9,
        /// Convert dates to canonical format.
        CANONICAL_FORMAT = 10,
        /// Exclude non-user annotations.
        EXCL_NON_USER_ANNOTS = 11,
        /// Exclude the `/F` file entry in FDF.
        EXCL_F_KEY = 12,
        /// Embed the PDF form inside FDF.
        EMBED_FORM = 14,
    }
}

impl SubmitFlags {
    /// Returns whether [`Self::SUBMIT_PDF`] (bit 9, `1 << 8`) is set.
    #[must_use]
    pub const fn submit_pdf(self) -> bool {
        self.contains(Self::SUBMIT_PDF)
    }

    /// Returns the HTTP request method implied by these flags: [`HttpMethod::Get`] when
    /// [`Self::GET_METHOD`] (bit 4, `1 << 3`) is set and [`Self::SUBMIT_PDF`] is not set,
    /// otherwise [`HttpMethod::Post`].
    #[must_use]
    pub const fn http_method(self) -> HttpMethod {
        if self.contains(Self::GET_METHOD) && !self.contains(Self::SUBMIT_PDF) {
            HttpMethod::Get
        } else {
            HttpMethod::Post
        }
    }

    /// Returns the submission payload format implied by these flags.
    #[must_use]
    pub const fn format(self) -> SubmitFormat {
        if self.contains(Self::SUBMIT_PDF) {
            SubmitFormat::Pdf
        } else if self.contains(Self::XFDF) {
            SubmitFormat::Xfdf
        } else if self.contains(Self::EXPORT_FORMAT) {
            SubmitFormat::UrlEncoded
        } else {
            SubmitFormat::Fdf
        }
    }
}

/// Options for [`submit_data`]. Data is returned to the caller and never sent over a network.
#[derive(Debug, Clone, Default)]
pub struct SubmitOptions<'a> {
    /// Desired payload encoding.
    pub format: SubmitFormat,
    /// Optional target URL (recorded in [`SubmittedData::target_url`], never contacted).
    pub target_url: Option<&'a str>,
    /// Optional subset of field names (full names or parent group names).
    pub fields: Option<&'a [&'a str]>,
    /// Submission flags controlling inclusion and behavior.
    pub flags: SubmitFlags,
}

/// Form submission data produced for the caller to inspect or transmit itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmittedData {
    /// Target URL from the action or options, if any.
    pub target_url: Option<String>,
    /// HTTP request method (`GET` or `POST`).
    pub http_method: HttpMethod,
    /// Whether this submission transmits the entire PDF document (`SubmitPDF`).
    pub submit_pdf: bool,
    /// MIME content type for `payload`.
    pub content_type: &'static str,
    /// Encoded payload bytes.
    pub payload: Vec<u8>,
    /// Structured values included in the submission (keyed by mapping or full name).
    pub values: BTreeMap<String, FieldValue>,
}

/// Edits to a PDF document's interactive form (`/AcroForm`).
///
/// Every mutation operates on an [`Edit`] snapshot so undo and redo work cleanly.
#[derive(Debug)]
pub struct FormEdit<'a> {
    edit: &'a mut Edit,
}

impl<'a> FormEdit<'a> {
    /// Starts editing the form of `edit`.
    #[must_use]
    pub fn new(edit: &'a mut Edit) -> Self {
        Self { edit }
    }

    /// Returns a shared reference to the underlying [`Edit`].
    #[must_use]
    pub fn edit(&self) -> &Edit {
        self.edit
    }

    /// Returns a mutable reference to the underlying [`Edit`].
    #[must_use]
    pub fn edit_mut(&mut self) -> &mut Edit {
        self.edit
    }

    /// Ensures `/AcroForm` exists in the catalog as an indirect or direct dictionary and updates it.
    fn update_acroform(&mut self, change: impl FnOnce(&mut Dict)) {
        let root = self.edit.file().root();
        match root.get("AcroForm").and_then(Object::as_reference) {
            Some(form_ref) if self.edit.file().object(form_ref).as_dict().is_some() => {
                let _ = self.edit.update_dict(form_ref, change);
            }
            _ => {
                let mut form = self
                    .edit
                    .file()
                    .get(&root, "AcroForm")
                    .as_dict()
                    .cloned()
                    .unwrap_or_default();
                change(&mut form);
                let form_ref = self.edit.add(form);
                self.edit.update_root(|catalog| {
                    catalog.set("AcroForm", form_ref);
                });
            }
        }
    }

    /// Sets or clears `/AcroForm /NeedAppearances`.
    pub fn set_need_appearances(&mut self, mode: NeedAppearances) -> &mut Self {
        self.update_acroform(|form| match mode {
            NeedAppearances::Needed => form.set("NeedAppearances", true),
            NeedAppearances::Generated => {
                form.remove("NeedAppearances");
            }
        });
        self
    }

    /// Sets `/AcroForm /DA` (form-wide default appearance).
    pub fn set_default_appearance(&mut self, appearance: &DefaultAppearance) -> &mut Self {
        self.update_acroform(|form| {
            form.set("DA", appearance.write());
        });
        self
    }

    /// Sets `/AcroForm /Q` (form-wide default text alignment).
    pub fn set_default_align(&mut self, align: TextAlign) -> &mut Self {
        self.update_acroform(|form| {
            form.set("Q", align.quadding());
        });
        self
    }

    /// Sets the calculation order (`/AcroForm /CO`).
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NotAField`] if any reference in `fields` does not point to a
    /// dictionary.
    pub fn set_calculation_order(
        &mut self,
        fields: &[ObjRef],
    ) -> Result<&mut Self, InteractiveError> {
        for &id in fields {
            if self.edit.file().object(id).as_dict().is_none() {
                return Err(InteractiveError::NotAField);
            }
        }
        let list: Vec<Object> = fields.iter().copied().map(Object::from).collect();
        self.update_acroform(|form| {
            if list.is_empty() {
                form.remove("CO");
            } else {
                form.set("CO", list);
            }
        });
        Ok(self)
    }

    /// Creates a non-terminal field group node (including any missing dot-separated ancestors) and
    /// returns its object reference.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidName`] if `name` or any dot-separated segment is empty,
    /// or [`InteractiveError::NameTaken`] if a terminal field already has that name.
    pub fn create_group(&mut self, name: &str) -> Result<ObjRef, InteractiveError> {
        let segments = split_field_name(name)?;
        self.ensure_parent_chain(&segments)
    }

    /// Creates a new form field with one widget on `page` and returns the field's object reference.
    ///
    /// Dotted names such as `"address.city"` automatically create or reuse parent group nodes.
    /// For [`FieldKind::RadioGroup`], a separate parent field and child widget are created so
    /// additional buttons can be attached with [`Self::add_widget`].
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is invalid or already taken by an existing field, or if `page`
    /// does not exist or has no object of its own.
    pub fn create_field(
        &mut self,
        page: usize,
        name: &str,
        kind: FieldKind,
        rect: Rect,
        appearances: &mut Appearances,
    ) -> Result<ObjRef, InteractiveError> {
        let segments = split_field_name(name)?;
        if Form::new(self.edit.file()).find(name).is_some() {
            return Err(InteractiveError::NameTaken(name.to_owned()));
        }
        let page_id = self
            .edit
            .file()
            .page(page)?
            .id()
            .ok_or(InteractiveError::PageWithoutObject)?;
        let (parent_segments, leaf_name) = segments.split_at(segments.len() - 1);
        let parent_id = if parent_segments.is_empty() {
            None
        } else {
            Some(self.ensure_parent_chain(parent_segments)?)
        };
        let partial = leaf_name[0];

        if kind == FieldKind::RadioGroup {
            let mut field_dict = Dict::new();
            field_dict.set("FT", Object::name(kind.pdf_type()));
            field_dict.set("T", read::text_object(partial));
            field_dict.set("Ff", kind.required_flags().write());
            field_dict.set("V", Object::name("Off"));
            if let Some(parent) = parent_id {
                field_dict.set("Parent", parent);
            }
            let field_id = self.edit.add(field_dict);
            self.register_child(parent_id, field_id)?;
            let _widget_id = self.add_widget(field_id, page, rect, Some("Option1"), appearances)?;
            return Ok(field_id);
        }

        // Single-widget merged field + widget annotation dictionary.
        let mut dict = default_widget_dict(page_id, rect, kind);
        dict.set("FT", Object::name(kind.pdf_type()));
        dict.set("T", read::text_object(partial));
        let flags = kind.required_flags();
        if flags != FieldFlags::NONE {
            dict.set("Ff", flags.write());
        }
        if let Some(parent) = parent_id {
            dict.set("Parent", parent);
        }
        match kind {
            FieldKind::CheckBox => {
                dict.set("V", Object::name("Off"));
                dict.set("AS", Object::name("Off"));
            }
            FieldKind::Text | FieldKind::ComboBox | FieldKind::ListBox => {
                let da = Form::new(self.edit.file()).default_appearance();
                dict.set("DA", da.write());
            }
            FieldKind::PushButton => {
                let da = Form::new(self.edit.file()).default_appearance();
                dict.set("DA", da.write());
                dict.set("H", Object::name(Highlight::Push.name()));
            }
            FieldKind::Signature | FieldKind::RadioGroup => {}
        }
        let field_id = self.edit.add(dict);
        self.register_child(parent_id, field_id)?;
        update_list(self.edit, page, |items| items.push(field_id.into()))?;
        appearances.update(self.edit, field_id)?;
        Ok(field_id)
    }

    /// Adds a new widget annotation to an existing field `field_id` on `page`.
    ///
    /// If `field_id` was previously a merged single-widget field, it is automatically split into a
    /// parent field dictionary and two child widget annotations. `on_state` sets the widget's on
    /// state name for check boxes and radio buttons (for example `"Choice2"`).
    ///
    /// # Errors
    ///
    /// Returns an error if `field_id` is not a field or `page` cannot be edited.
    pub fn add_widget(
        &mut self,
        field_id: ObjRef,
        page: usize,
        rect: Rect,
        on_state: Option<&str>,
        appearances: &mut Appearances,
    ) -> Result<ObjRef, InteractiveError> {
        let field = Form::new(self.edit.file())
            .find_by_id(field_id)
            .ok_or(InteractiveError::NotAField)?;
        let field_id = field.id().ok_or(InteractiveError::NotAField)?;
        let kind = field.kind().ok_or(InteractiveError::WrongType(
            "cannot attach a widget to a group without a field type",
        ))?;
        let page_id = self
            .edit
            .file()
            .page(page)?
            .id()
            .ok_or(InteractiveError::PageWithoutObject)?;

        // Split merged field+widget into parent field + first child widget if needed.
        let is_merged = field.dict().contains_key("Rect") && !field.dict().contains_key("Kids");
        if is_merged {
            self.split_merged_field(field_id)?;
        }

        let mut widget_dict = default_widget_dict(page_id, rect, kind);
        widget_dict.set("Parent", field_id);
        if matches!(kind, FieldKind::CheckBox | FieldKind::RadioGroup) {
            let state = on_state.unwrap_or("Yes");
            // Seed a tiny placeholder /AP /N key so `Widget::on_state()` knows the desired name
            // when `appearances.update` draws it.
            let mut normal = Dict::new();
            normal.set(state, Object::Null);
            normal.set("Off", Object::Null);
            let mut ap = Dict::new();
            ap.set("N", normal);
            widget_dict.set("AP", ap);
            widget_dict.set("AS", Object::name("Off"));
        }
        let widget_id = self.edit.add(widget_dict);
        let file = self.edit.file().clone();
        self.edit.update_dict(field_id, |dict| {
            let mut kids = dict
                .get("Kids")
                .and_then(|o| file.resolve(o).as_array().map(<[Object]>::to_vec))
                .unwrap_or_default();
            kids.push(widget_id.into());
            dict.set("Kids", kids);
        })?;
        update_list(self.edit, page, |items| items.push(widget_id.into()))?;
        appearances.update(self.edit, widget_id)?;
        Ok(widget_id)
    }

    /// Moves existing fields under a group node named `group_name`, creating the group if needed.
    ///
    /// # Errors
    ///
    /// Returns an error if `group_name` is invalid, any field does not exist, or moving would
    /// create a cycle or duplicate name.
    pub fn group_fields(
        &mut self,
        group_name: &str,
        field_ids: &[ObjRef],
    ) -> Result<ObjRef, InteractiveError> {
        split_field_name(group_name)?;
        {
            let form = Form::new(self.edit.file());
            for &id in field_ids {
                let field = form.find_by_id(id).ok_or(InteractiveError::NotAField)?;
                let full = field.full_name();
                if group_name == full || group_name.starts_with(&format!("{full}.")) {
                    return Err(InteractiveError::InvalidName(group_name.to_owned()));
                }
            }
        }
        let group_id = self.create_group(group_name)?;
        for &id in field_ids {
            let field = Form::new(self.edit.file())
                .find_by_id(id)
                .ok_or(InteractiveError::NotAField)?;
            let id = field.id().ok_or(InteractiveError::NotAField)?;
            if id == group_id {
                return Err(InteractiveError::InvalidName(group_name.to_owned()));
            }
            let partial = field.partial_name().to_owned();
            let target_full = format!("{group_name}.{partial}");
            if field.full_name() == target_full {
                continue;
            }
            if Form::new(self.edit.file()).find(&target_full).is_some() {
                return Err(InteractiveError::NameTaken(target_full));
            }
            self.reparent_field(id, field.parent(), Some(group_id))?;
        }
        Ok(group_id)
    }

    /// Renames a non-terminal field group `from` to `to` (reparenting it if `to` has a different
    /// dot-separated prefix).
    ///
    /// Rejects renaming a group to itself (`to == from`) or under any of its own descendants
    /// (`to.starts_with("{from}.")`).
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidName`] if `from` or `to` is invalid or `to` equals or is
    /// nested under `from`, [`InteractiveError::NoSuchField`] if `from` does not exist,
    /// [`InteractiveError::WrongType`] if `from` is a terminal widget field, or
    /// [`InteractiveError::NameTaken`] if `to` already exists.
    pub fn rename_group(&mut self, from: &str, to: &str) -> Result<(), InteractiveError> {
        split_field_name(from)?;
        let segments = split_field_name(to)?;
        if to == from || to.starts_with(&format!("{from}.")) {
            return Err(InteractiveError::InvalidName(to.to_owned()));
        }
        let form = Form::new(self.edit.file());
        let group = form
            .find(from)
            .ok_or_else(|| InteractiveError::NoSuchField(from.to_owned()))?;
        if group.is_terminal() && !group.widgets().is_empty() {
            return Err(InteractiveError::WrongType("not a field group"));
        }
        let group_id = group.id().ok_or(InteractiveError::NotAField)?;
        if form.find(to).is_some() {
            return Err(InteractiveError::NameTaken(to.to_owned()));
        }
        let (parent_segments, leaf_name) = segments.split_at(segments.len() - 1);
        let new_parent = if parent_segments.is_empty() {
            None
        } else {
            Some(self.ensure_parent_chain(parent_segments)?)
        };
        if new_parent == Some(group_id) {
            return Err(InteractiveError::InvalidName(to.to_owned()));
        }
        if new_parent != group.parent() {
            self.reparent_field(group_id, group.parent(), new_parent)?;
        }
        self.edit.update_dict(group_id, |dict| {
            dict.set("T", read::text_object(leaf_name[0]));
        })?;
        Ok(())
    }

    /// Renames a field (or moves it to a different dot-separated group path).
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NotAField`] if `id` is not a field,
    /// [`InteractiveError::InvalidName`] if `new_name` is invalid or under `id`'s own subtree, or
    /// [`InteractiveError::NameTaken`] if another field already has `new_name`.
    pub fn rename_field(&mut self, id: ObjRef, new_name: &str) -> Result<(), InteractiveError> {
        let segments = split_field_name(new_name)?;
        let form = Form::new(self.edit.file());
        let field = form.find_by_id(id).ok_or(InteractiveError::NotAField)?;
        let field_id = field.id().ok_or(InteractiveError::NotAField)?;
        if field.full_name() == new_name {
            return Ok(());
        }
        if new_name.starts_with(&format!("{}.", field.full_name())) {
            return Err(InteractiveError::InvalidName(new_name.to_owned()));
        }
        if form.find(new_name).is_some() {
            return Err(InteractiveError::NameTaken(new_name.to_owned()));
        }
        let (parent_segments, leaf_name) = segments.split_at(segments.len() - 1);
        let new_parent = if parent_segments.is_empty() {
            None
        } else {
            Some(self.ensure_parent_chain(parent_segments)?)
        };
        if new_parent == Some(field_id) {
            return Err(InteractiveError::InvalidName(new_name.to_owned()));
        }
        if new_parent != field.parent() {
            self.reparent_field(field_id, field.parent(), new_parent)?;
        }
        self.edit.update_dict(field_id, |dict| {
            dict.set("T", read::text_object(leaf_name[0]));
        })?;
        Ok(())
    }

    /// Deletes a field (or field group) together with all descendant fields and widget annotations.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NotAField`] if `id` is not in the form.
    pub fn delete_field(&mut self, id: ObjRef) -> Result<(), InteractiveError> {
        let form = Form::new(self.edit.file());
        let target = form.find_by_id(id).ok_or(InteractiveError::NotAField)?;
        let root_id = target.id().ok_or(InteractiveError::NotAField)?;
        let parent_id = target.parent();

        // Collect the entire subtree rooted at `root_id`.
        let mut to_delete = Vec::new();
        let mut widgets_to_remove: Vec<(Option<usize>, ObjRef)> = Vec::new();
        let mut queue = vec![root_id];
        let mut seen = HashSet::new();
        let all_nodes = form.nodes();
        while let Some(current) = queue.pop() {
            if !seen.insert(current.number) {
                continue;
            }
            to_delete.push(current);
            if let Some(node) = all_nodes.iter().find(|n| n.id() == Some(current)) {
                for &child in node.child_ids() {
                    queue.push(child);
                }
                for widget in node.widgets() {
                    if let Some(wid) = widget.id() {
                        widgets_to_remove.push((widget.page(), wid));
                        if seen.insert(wid.number) {
                            to_delete.push(wid);
                        }
                    }
                }
            }
        }

        // Remove root_id from its parent /Kids or /AcroForm /Fields.
        self.unregister_child(parent_id, root_id)?;

        // Remove all deleted field ids from /AcroForm /CO.
        let deleted_nums: HashSet<u32> = to_delete.iter().map(|r| r.number).collect();
        let co = Form::new(self.edit.file()).calculation_order();
        if co.iter().any(|r| deleted_nums.contains(&r.number)) {
            let kept: Vec<Object> = co
                .into_iter()
                .filter(|r| !deleted_nums.contains(&r.number))
                .map(Object::from)
                .collect();
            self.update_acroform(|dict| {
                if kept.is_empty() {
                    dict.remove("CO");
                } else {
                    dict.set("CO", kept);
                }
            });
        }

        // Remove widgets from page /Annots arrays.
        for (page, wid) in widgets_to_remove {
            if let Some(page) = page {
                let _ = update_list(self.edit, page, |items| {
                    items.retain(|item| item.as_reference().is_none_or(|r| r.number != wid.number));
                });
            }
        }
        for obj in to_delete {
            self.edit.delete(obj);
        }
        Ok(())
    }

    /// Opens a builder for changing properties of a field or widget `id`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NotAField`] if `id` is not a field or widget dictionary.
    pub fn field(&mut self, id: ObjRef) -> Result<FieldEdit<'_>, InteractiveError> {
        FieldEdit::new(self.edit, id)
    }

    /// Sets the value of field `id`, validating it against the field type, flags, options, and
    /// maximum length, then updates its widget appearances.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NotAField`], [`InteractiveError::ReadOnly`],
    /// [`InteractiveError::WrongType`], or [`InteractiveError::InvalidValue`].
    pub fn set_value(
        &mut self,
        id: ObjRef,
        value: &FieldValue,
        policy: WritePolicy,
        appearances: &mut Appearances,
    ) -> Result<(), InteractiveError> {
        let field = Form::new(self.edit.file())
            .find_by_id(id)
            .ok_or(InteractiveError::NotAField)?;
        self.write_field_value(&field, value, policy, appearances)
    }

    /// Sets the value of the field named `full_name`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NoSuchField`] or the same errors as [`Self::set_value`].
    pub fn set_value_by_name(
        &mut self,
        full_name: &str,
        value: &FieldValue,
        policy: WritePolicy,
        appearances: &mut Appearances,
    ) -> Result<(), InteractiveError> {
        let field = Form::new(self.edit.file())
            .find(full_name)
            .ok_or_else(|| InteractiveError::NoSuchField(full_name.to_owned()))?;
        self.write_field_value(&field, value, policy, appearances)
    }

    /// Sets a rich text value (`/RV` and plain `/V`) on a rich-text field.
    ///
    /// # Errors
    ///
    /// Returns an error if the field is not a text field, is read-only under `policy`, or exceeds
    /// `/MaxLen`.
    pub fn set_rich_value(
        &mut self,
        id: ObjRef,
        rich: &RichText,
        policy: WritePolicy,
        appearances: &mut Appearances,
    ) -> Result<(), InteractiveError> {
        let field = Form::new(self.edit.file())
            .find_by_id(id)
            .ok_or(InteractiveError::NotAField)?;
        if field.kind() != Some(FieldKind::Text) {
            return Err(InteractiveError::WrongType(
                "only text fields hold rich text",
            ));
        }
        if policy == WritePolicy::EnforceReadOnly && field.is_read_only() {
            return Err(InteractiveError::ReadOnly(field.full_name().to_owned()));
        }
        let plain = rich.plain_text();
        if let Some(max_len) = field.max_len()
            && plain.chars().count() > max_len
        {
            return Err(InteractiveError::InvalidValue {
                field: field.full_name().to_owned(),
                reason: "text exceeds MaxLen",
            });
        }
        let field_id = field.id().ok_or(InteractiveError::NotAField)?;
        let xhtml = rich.to_xhtml();
        self.edit.update_dict(field_id, |dict| {
            dict.set("V", read::text_object(&plain));
            dict.set("RV", read::text_object(&xhtml));
        })?;
        self.redraw_field_widgets(&field, appearances)
    }

    /// Sets the selected option indices on a combo box or list box.
    ///
    /// # Errors
    ///
    /// Returns an error if `id` is not a choice field, is read-only under `policy`, any index is
    /// out of range, or multiple indices are given for a single-select field.
    pub fn set_selected_indices(
        &mut self,
        id: ObjRef,
        indices: &[usize],
        policy: WritePolicy,
        appearances: &mut Appearances,
    ) -> Result<(), InteractiveError> {
        let field = Form::new(self.edit.file())
            .find_by_id(id)
            .ok_or(InteractiveError::NotAField)?;
        let kind = field.kind().ok_or(InteractiveError::NotAField)?;
        if !matches!(kind, FieldKind::ComboBox | FieldKind::ListBox) {
            return Err(InteractiveError::WrongType("not a choice field"));
        }
        if policy == WritePolicy::EnforceReadOnly && field.is_read_only() {
            return Err(InteractiveError::ReadOnly(field.full_name().to_owned()));
        }
        let options = field.options();
        if indices.len() > 1 && !field.is_multi_select() {
            return Err(InteractiveError::InvalidValue {
                field: field.full_name().to_owned(),
                reason: "field does not allow multiple selections",
            });
        }
        let mut sorted: Vec<usize> = Vec::with_capacity(indices.len());
        for &idx in indices {
            if idx >= options.len() {
                return Err(InteractiveError::InvalidValue {
                    field: field.full_name().to_owned(),
                    reason: "option index out of range",
                });
            }
            sorted.push(idx);
        }
        sorted.sort_unstable();
        sorted.dedup();
        let field_id = field.id().ok_or(InteractiveError::NotAField)?;
        self.edit.update_dict(field_id, |dict| {
            if sorted.is_empty() {
                dict.remove("V");
                dict.remove("I");
            } else if sorted.len() == 1 {
                let opt = &options[sorted[0]];
                dict.set("V", read::text_object(&opt.export));
                dict.set("I", vec![Object::Int(sorted[0] as i64)]);
            } else {
                let values: Vec<Object> = sorted
                    .iter()
                    .map(|&i| read::text_object(&options[i].export))
                    .collect();
                let idx_objs: Vec<Object> = sorted.iter().map(|&i| Object::Int(i as i64)).collect();
                dict.set("V", values);
                dict.set("I", idx_objs);
            }
        })?;
        self.redraw_field_widgets(&field, appearances)
    }

    /// Activates (clicks) a check box or radio button widget, updating `/V` and `/AS` according to
    /// `NO_TOGGLE_TO_OFF` and `RADIOS_IN_UNISON`.
    ///
    /// # Errors
    ///
    /// Returns an error if `widget_id` does not belong to a check box or radio group, or the field
    /// is read-only under `policy`.
    pub fn toggle_button(
        &mut self,
        widget_id: ObjRef,
        policy: WritePolicy,
        appearances: &mut Appearances,
    ) -> Result<FieldValue, InteractiveError> {
        let (field, widget_index) = Form::new(self.edit.file())
            .find_by_widget(widget_id)
            .ok_or(InteractiveError::NotAField)?;
        if policy == WritePolicy::EnforceReadOnly && field.is_read_only() {
            return Err(InteractiveError::ReadOnly(field.full_name().to_owned()));
        }
        let kind = field.kind().ok_or(InteractiveError::NotAField)?;
        let widget = field
            .widgets()
            .get(widget_index)
            .ok_or(InteractiveError::NotAnAnnotation)?;
        let on_state = widget.on_state();
        match kind {
            FieldKind::CheckBox => {
                let is_this_on = if field.widgets().len() > 1 {
                    widget.appearance_state().as_deref() == Some(on_state.as_str())
                } else {
                    field.is_checked()
                };
                let next = if is_this_on {
                    FieldValue::Button("Off".to_owned())
                } else {
                    FieldValue::Button(on_state)
                };
                self.write_field_value(&field, &next, policy, appearances)?;
                Ok(next)
            }
            FieldKind::RadioGroup => {
                let is_this_on = widget.appearance_state().as_deref() == Some(on_state.as_str());
                let next_state = if is_this_on {
                    if field.no_toggle_to_off() {
                        return Ok(field.value());
                    }
                    "Off".to_owned()
                } else {
                    on_state.clone()
                };
                let field_id = field.id().ok_or(InteractiveError::NotAField)?;
                self.edit.update_dict(field_id, |dict| {
                    dict.set("V", Object::Name(Name::new(&next_state)));
                })?;
                let unison = field.radios_in_unison();
                for (index, other) in field.widgets().iter().enumerate() {
                    let Some(oid) = other.id() else {
                        continue;
                    };
                    let state = if next_state == "Off" {
                        "Off".to_owned()
                    } else if index == widget_index || (unison && other.on_state() == next_state) {
                        other.on_state()
                    } else {
                        "Off".to_owned()
                    };
                    let _ = self.edit.update_dict(oid, |dict| {
                        dict.set("AS", Object::Name(Name::new(&state)));
                    });
                }
                self.redraw_field_widgets(&field, appearances)?;
                Ok(FieldValue::Button(next_state))
            }
            _ => Err(InteractiveError::WrongType(
                "not a check box or radio button",
            )),
        }
    }

    /// Resets fields selected by `scope` back to their default value (`/DV`), or empty/`"Off"` if
    /// no default value is set, and rebuilds their appearances.
    ///
    /// # Errors
    ///
    /// Returns an error if updating a field or appearance fails.
    pub fn reset(
        &mut self,
        scope: ResetScope<'_>,
        appearances: &mut Appearances,
    ) -> Result<Vec<String>, InteractiveError> {
        let fields = Form::new(self.edit.file()).fields();
        let mut reset_names = Vec::new();
        for field in fields {
            let matches = match scope {
                ResetScope::All => true,
                ResetScope::Include(names) => matches_any_field(field.full_name(), names),
                ResetScope::Exclude(names) => !matches_any_field(field.full_name(), names),
            };
            if !matches {
                continue;
            }
            let Some(kind) = field.kind() else {
                continue;
            };
            if matches!(kind, FieldKind::PushButton | FieldKind::Signature) {
                continue;
            }
            let default = field.default_value();
            let value = match (&default, kind) {
                (FieldValue::None, FieldKind::CheckBox | FieldKind::RadioGroup) => {
                    FieldValue::Button("Off".to_owned())
                }
                _ => default,
            };
            let _ =
                self.write_field_value(&field, &value, WritePolicy::BypassReadOnly, appearances);
            if let Some(fid) = field.id() {
                let _ = self.edit.update_dict(fid, |dict| {
                    dict.remove("RV");
                });
            }
            reset_names.push(field.full_name().to_owned());
        }
        Ok(reset_names)
    }

    /// Imports values into matching form fields (matched by full name or mapping name `/TM`),
    /// returning the full names of fields that were updated.
    ///
    /// # Errors
    ///
    /// Returns an error if any matched value is invalid for its field.
    pub fn import_values(
        &mut self,
        values: &BTreeMap<String, FieldValue>,
        policy: WritePolicy,
        appearances: &mut Appearances,
    ) -> Result<Vec<String>, InteractiveError> {
        let fields = Form::new(self.edit.file()).fields();
        let mut updated = Vec::new();
        for field in fields {
            let incoming = values.get(field.full_name()).or_else(|| {
                field
                    .mapping_name()
                    .as_deref()
                    .and_then(|tm| values.get(tm))
            });
            let Some(value) = incoming else {
                continue;
            };
            if matches!(
                field.kind(),
                Some(FieldKind::PushButton | FieldKind::Signature) | None
            ) {
                continue;
            }
            self.write_field_value(&field, value, policy, appearances)?;
            updated.push(field.full_name().to_owned());
        }
        Ok(updated)
    }

    /// Rebuilds the appearance streams of every widget in the form and clears `/NeedAppearances`.
    ///
    /// # Errors
    ///
    /// Returns an error if any widget appearance cannot be built.
    pub fn rebuild_appearances(
        &mut self,
        appearances: &mut Appearances,
    ) -> Result<(), InteractiveError> {
        let fields = Form::new(self.edit.file()).fields();
        for field in fields {
            self.redraw_field_widgets(&field, appearances)?;
        }
        self.set_need_appearances(NeedAppearances::Generated);
        Ok(())
    }

    fn write_field_value(
        &mut self,
        field: &Field,
        value: &FieldValue,
        policy: WritePolicy,
        appearances: &mut Appearances,
    ) -> Result<(), InteractiveError> {
        let kind = field.kind().ok_or(InteractiveError::NotAField)?;
        if policy == WritePolicy::EnforceReadOnly && field.is_read_only() {
            return Err(InteractiveError::ReadOnly(field.full_name().to_owned()));
        }
        let field_id = field.id().ok_or(InteractiveError::NotAField)?;
        match kind {
            FieldKind::PushButton => {
                return Err(InteractiveError::WrongType("push buttons have no value"));
            }
            FieldKind::Signature => {
                return Err(InteractiveError::WrongType(
                    "signature fields cannot be given a plain value",
                ));
            }
            FieldKind::Text => {
                let text = match value {
                    FieldValue::None => String::new(),
                    FieldValue::Text(text) => text.clone(),
                    _ => {
                        return Err(InteractiveError::InvalidValue {
                            field: field.full_name().to_owned(),
                            reason: "text field requires a text value",
                        });
                    }
                };
                let normalized = if field.is_multiline() {
                    text
                } else {
                    text.replace(['\r', '\n'], " ")
                };
                if let Some(max_len) = field.max_len()
                    && normalized.chars().count() > max_len
                {
                    return Err(InteractiveError::InvalidValue {
                        field: field.full_name().to_owned(),
                        reason: "text exceeds MaxLen",
                    });
                }
                self.edit.update_dict(field_id, |dict| {
                    if normalized.is_empty() {
                        dict.remove("V");
                    } else {
                        dict.set("V", read::text_object(&normalized));
                    }
                    dict.remove("RV");
                })?;
            }
            FieldKind::CheckBox => {
                let state = match value {
                    FieldValue::None => "Off".to_owned(),
                    FieldValue::Button(s) | FieldValue::Text(s) => {
                        if s.is_empty() {
                            "Off".to_owned()
                        } else {
                            s.clone()
                        }
                    }
                    FieldValue::Choices(_) => {
                        return Err(InteractiveError::InvalidValue {
                            field: field.full_name().to_owned(),
                            reason: "check box requires a button state",
                        });
                    }
                };
                self.edit.update_dict(field_id, |dict| {
                    dict.set("V", Object::Name(Name::new(&state)));
                })?;
                let exports = field.export_values();
                for (index, widget) in field.widgets().iter().enumerate() {
                    if let Some(wid) = widget.id() {
                        let on_state = widget.on_state();
                        let export_matches = exports.get(index).is_some_and(|exp| exp == &state);
                        let widget_state =
                            if state != "Off" && (on_state == state || export_matches) {
                                on_state
                            } else {
                                "Off".to_owned()
                            };
                        let _ = self.edit.update_dict(wid, |dict| {
                            dict.set("AS", Object::Name(Name::new(&widget_state)));
                        });
                    }
                }
            }
            FieldKind::RadioGroup => {
                let state = match value {
                    FieldValue::None => "Off".to_owned(),
                    FieldValue::Button(s) | FieldValue::Text(s) => {
                        if s.is_empty() {
                            "Off".to_owned()
                        } else {
                            s.clone()
                        }
                    }
                    FieldValue::Choices(_) => {
                        return Err(InteractiveError::InvalidValue {
                            field: field.full_name().to_owned(),
                            reason: "radio group requires a single button state",
                        });
                    }
                };
                if state == "Off"
                    && field.no_toggle_to_off()
                    && field.is_checked()
                    && policy == WritePolicy::EnforceReadOnly
                {
                    return Err(InteractiveError::InvalidValue {
                        field: field.full_name().to_owned(),
                        reason: "radio group cannot be toggled off",
                    });
                }
                let exports = field.export_values();
                if state != "Off"
                    && !exports.is_empty()
                    && !exports.iter().any(|e| e == &state)
                    && !field.widgets().iter().any(|w| w.on_state() == state)
                {
                    return Err(InteractiveError::InvalidValue {
                        field: field.full_name().to_owned(),
                        reason: "unknown radio button state",
                    });
                }
                self.edit.update_dict(field_id, |dict| {
                    dict.set("V", Object::Name(Name::new(&state)));
                })?;
                let unison = field.radios_in_unison();
                let mut matched_one = false;
                for (index, widget) in field.widgets().iter().enumerate() {
                    let Some(wid) = widget.id() else {
                        continue;
                    };
                    let widget_export = exports
                        .get(index)
                        .cloned()
                        .unwrap_or_else(|| widget.on_state());
                    let is_match =
                        state != "Off" && (widget_export == state || widget.on_state() == state);
                    let active = is_match && (unison || !matched_one);
                    if active {
                        matched_one = true;
                    }
                    let widget_state = if active {
                        widget.on_state()
                    } else {
                        "Off".to_owned()
                    };
                    let _ = self.edit.update_dict(wid, |dict| {
                        dict.set("AS", Object::Name(Name::new(&widget_state)));
                    });
                }
            }
            FieldKind::ComboBox => {
                let options = field.options();
                let text = match value {
                    FieldValue::None => String::new(),
                    FieldValue::Text(t) | FieldValue::Button(t) => t.clone(),
                    FieldValue::Choices(list) if list.len() <= 1 => {
                        list.first().cloned().unwrap_or_default()
                    }
                    FieldValue::Choices(_) => {
                        return Err(InteractiveError::InvalidValue {
                            field: field.full_name().to_owned(),
                            reason: "combo box accepts a single value",
                        });
                    }
                };
                if text.is_empty() {
                    self.edit.update_dict(field_id, |dict| {
                        dict.remove("V");
                        dict.remove("I");
                    })?;
                } else {
                    let found = options
                        .iter()
                        .position(|opt| opt.export == text || opt.label == text);
                    if found.is_none() && !field.is_editable() {
                        return Err(InteractiveError::InvalidValue {
                            field: field.full_name().to_owned(),
                            reason: "value is not one of the combo box options",
                        });
                    }
                    let stored = found.map_or(text, |i| options[i].export.clone());
                    self.edit.update_dict(field_id, |dict| {
                        dict.set("V", read::text_object(&stored));
                        match found {
                            Some(index) => dict.set("I", vec![Object::Int(index as i64)]),
                            None => {
                                dict.remove("I");
                            }
                        }
                    })?;
                }
            }
            FieldKind::ListBox => {
                let options = field.options();
                let chosen: Vec<String> = match value {
                    FieldValue::None => Vec::new(),
                    FieldValue::Text(t) | FieldValue::Button(t) => {
                        if t.is_empty() {
                            Vec::new()
                        } else {
                            vec![t.clone()]
                        }
                    }
                    FieldValue::Choices(items) => items.clone(),
                };
                if chosen.len() > 1 && !field.is_multi_select() {
                    return Err(InteractiveError::InvalidValue {
                        field: field.full_name().to_owned(),
                        reason: "list box does not allow multiple selections",
                    });
                }
                let mut indices = Vec::with_capacity(chosen.len());
                let mut exports = Vec::with_capacity(chosen.len());
                for item in &chosen {
                    let Some(idx) = options
                        .iter()
                        .position(|opt| &opt.export == item || &opt.label == item)
                    else {
                        return Err(InteractiveError::InvalidValue {
                            field: field.full_name().to_owned(),
                            reason: "value is not one of the list box options",
                        });
                    };
                    if !indices.contains(&idx) {
                        indices.push(idx);
                        exports.push(options[idx].export.clone());
                    }
                }
                indices.sort_unstable();
                self.edit.update_dict(field_id, |dict| {
                    if exports.is_empty() {
                        dict.remove("V");
                        dict.remove("I");
                    } else if exports.len() == 1 {
                        dict.set("V", read::text_object(&exports[0]));
                        dict.set("I", vec![Object::Int(indices[0] as i64)]);
                    } else {
                        dict.set(
                            "V",
                            exports
                                .iter()
                                .map(|s| read::text_object(s))
                                .collect::<Vec<_>>(),
                        );
                        dict.set(
                            "I",
                            indices
                                .iter()
                                .map(|&i| Object::Int(i as i64))
                                .collect::<Vec<_>>(),
                        );
                    }
                })?;
            }
        }
        self.redraw_field_widgets(field, appearances)
    }

    fn redraw_field_widgets(
        &mut self,
        field: &Field,
        appearances: &mut Appearances,
    ) -> Result<(), InteractiveError> {
        for widget in field.widgets() {
            if let Some(wid) = widget.id() {
                appearances.update(self.edit, wid)?;
            }
        }
        Ok(())
    }

    fn ensure_parent_chain(&mut self, segments: &[&str]) -> Result<ObjRef, InteractiveError> {
        let mut parent_id = None;
        let mut prefix = String::new();
        for &segment in segments {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(segment);
            let existing = Form::new(self.edit.file()).find(&prefix);
            if let Some(node) = existing {
                if node.is_terminal() && !node.widgets().is_empty() {
                    return Err(InteractiveError::NameTaken(prefix));
                }
                parent_id = Some(node.id().ok_or(InteractiveError::NotAField)?);
            } else {
                let mut dict = Dict::new();
                dict.set("T", read::text_object(segment));
                dict.set("Kids", Vec::<Object>::new());
                if let Some(parent) = parent_id {
                    dict.set("Parent", parent);
                }
                let id = self.edit.add(dict);
                self.register_child(parent_id, id)?;
                parent_id = Some(id);
            }
        }
        parent_id.ok_or_else(|| InteractiveError::InvalidName(String::new()))
    }

    fn register_child(
        &mut self,
        parent: Option<ObjRef>,
        child: ObjRef,
    ) -> Result<(), InteractiveError> {
        match parent {
            Some(parent_id) => {
                let file = self.edit.file().clone();
                self.edit.update_dict(parent_id, |dict| {
                    let mut kids = file
                        .get(dict, "Kids")
                        .as_array()
                        .unwrap_or_default()
                        .to_vec();
                    if !kids.iter().any(|k| k.as_reference() == Some(child)) {
                        kids.push(child.into());
                    }
                    dict.set("Kids", kids);
                })?;
            }
            None => {
                let file = self.edit.file().clone();
                self.update_acroform(|form| {
                    let mut fields = file
                        .get(form, "Fields")
                        .as_array()
                        .unwrap_or_default()
                        .to_vec();
                    if !fields.iter().any(|f| f.as_reference() == Some(child)) {
                        fields.push(child.into());
                    }
                    form.set("Fields", fields);
                });
            }
        }
        Ok(())
    }

    fn unregister_child(
        &mut self,
        parent: Option<ObjRef>,
        child: ObjRef,
    ) -> Result<(), InteractiveError> {
        match parent {
            Some(parent_id) => {
                let file = self.edit.file().clone();
                self.edit.update_dict(parent_id, |dict| {
                    let mut kids = file
                        .get(dict, "Kids")
                        .as_array()
                        .unwrap_or_default()
                        .to_vec();
                    kids.retain(|k| k.as_reference().is_none_or(|r| r.number != child.number));
                    dict.set("Kids", kids);
                })?;
            }
            None => {
                let file = self.edit.file().clone();
                self.update_acroform(|form| {
                    let mut fields = file
                        .get(form, "Fields")
                        .as_array()
                        .unwrap_or_default()
                        .to_vec();
                    fields.retain(|f| f.as_reference().is_none_or(|r| r.number != child.number));
                    form.set("Fields", fields);
                });
            }
        }
        Ok(())
    }

    fn reparent_field(
        &mut self,
        field_id: ObjRef,
        old_parent: Option<ObjRef>,
        new_parent: Option<ObjRef>,
    ) -> Result<(), InteractiveError> {
        self.unregister_child(old_parent, field_id)?;
        self.register_child(new_parent, field_id)?;
        self.edit.update_dict(field_id, |dict| match new_parent {
            Some(parent) => dict.set("Parent", parent),
            None => {
                dict.remove("Parent");
            }
        })?;
        Ok(())
    }

    /// Splits a merged single-widget field into a parent field dictionary + child widget annotation.
    fn split_merged_field(&mut self, field_id: ObjRef) -> Result<(), InteractiveError> {
        const WIDGET_KEYS: [&str; 14] = [
            "Type", "Subtype", "Rect", "P", "F", "BS", "Border", "BE", "MK", "H", "AP", "AS", "C",
            "OC",
        ];
        let old = self
            .edit
            .file()
            .object(field_id)
            .as_dict()
            .cloned()
            .ok_or(InteractiveError::NotAField)?;
        let mut widget_dict = Dict::new();
        widget_dict.set("Type", Object::name("Annot"));
        widget_dict.set("Subtype", Object::name("Widget"));
        widget_dict.set("Parent", field_id);
        for key in WIDGET_KEYS {
            if let Some(value) = old.get(key) {
                widget_dict.set(key, value.clone());
            }
        }
        let page_index = (0..self.edit.file().page_count()).find(|&p| {
            self.edit.file().page(p).ok().is_some_and(|page| {
                self.edit
                    .file()
                    .get(page.dict(), "Annots")
                    .as_array()
                    .unwrap_or_default()
                    .iter()
                    .any(|item| item.as_reference() == Some(field_id))
            })
        });
        let widget_id = self.edit.add(widget_dict);
        self.edit.update_dict(field_id, |dict| {
            for key in WIDGET_KEYS {
                dict.remove(key);
            }
            dict.set("Kids", vec![Object::from(widget_id)]);
        })?;
        if let Some(page) = page_index {
            update_list(self.edit, page, |items| {
                for item in items.iter_mut() {
                    if item.as_reference() == Some(field_id) {
                        *item = widget_id.into();
                    }
                }
            })?;
        }
        Ok(())
    }
}

/// Builder for editing the properties of one form field or widget.
///
/// Changes are written and appearances rebuilt when [`finish`](Self::finish) is called.
#[derive(Debug)]
#[must_use = "changes are written by `finish`"]
pub struct FieldEdit<'a> {
    edit: &'a mut Edit,
    id: ObjRef,
    dict: Dict,
    dirty: bool,
    redraw: bool,
}

impl<'a> FieldEdit<'a> {
    /// Starts editing field or widget `id`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::NotAField`] if `id` is not a dictionary.
    pub fn new(edit: &'a mut Edit, id: ObjRef) -> Result<Self, InteractiveError> {
        let dict = edit
            .file()
            .object(id)
            .as_dict()
            .cloned()
            .ok_or(InteractiveError::NotAField)?;
        Ok(Self {
            edit,
            id,
            dict,
            dirty: false,
            redraw: false,
        })
    }

    /// Returns the object reference being edited.
    #[must_use]
    pub const fn id(&self) -> ObjRef {
        self.id
    }

    /// Sets the field flags (`/Ff`).
    pub fn set_flags(&mut self, flags: FieldFlags) -> &mut Self {
        self.dict.set("Ff", flags.write());
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the default appearance (`/DA`).
    pub fn set_default_appearance(&mut self, appearance: &DefaultAppearance) -> &mut Self {
        self.dict.set("DA", appearance.write());
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the default rich-text style (`/DS`).
    pub fn set_default_style(&mut self, style: &RichStyle) -> &mut Self {
        self.dict.set("DS", read::text_object(&style.css()));
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the text alignment / quadding (`/Q`).
    pub fn set_align(&mut self, align: TextAlign) -> &mut Self {
        self.dict.set("Q", align.quadding());
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets or removes the maximum text length (`/MaxLen`).
    pub fn set_max_len(&mut self, max_len: Option<usize>) -> &mut Self {
        match max_len {
            Some(n) => self
                .dict
                .set("MaxLen", i64::try_from(n).unwrap_or(i64::MAX)),
            None => {
                self.dict.remove("MaxLen");
            }
        }
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the choice options (`/Opt`). If [`FieldFlags::SORT`] is set on this field, options are
    /// sorted alphabetically by label.
    pub fn set_options(&mut self, options: &[ChoiceOption]) -> &mut Self {
        let mut list = options.to_vec();
        let flags = FieldFlags::read(&self.edit.file().get(&self.dict, "Ff"));
        if flags.contains(FieldFlags::SORT) {
            list.sort_by_key(|a| a.label.to_lowercase());
        }
        let encoded: Vec<Object> = list
            .into_iter()
            .map(|opt| {
                if opt.export == opt.label {
                    read::text_object(&opt.label)
                } else {
                    vec![
                        read::text_object(&opt.export),
                        read::text_object(&opt.label),
                    ]
                    .into()
                }
            })
            .collect();
        self.dict.set("Opt", encoded);
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the button export values (`/Opt`) for a check box or radio group.
    pub fn set_export_values(&mut self, values: &[&str]) -> &mut Self {
        let encoded: Vec<Object> = values.iter().map(|s| read::text_object(s)).collect();
        if encoded.is_empty() {
            self.dict.remove("Opt");
        } else {
            self.dict.set("Opt", encoded);
        }
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the tooltip / alternate user name (`/TU`).
    pub fn set_alternate_name(&mut self, name: &str) -> &mut Self {
        if name.is_empty() {
            self.dict.remove("TU");
        } else {
            self.dict.set("TU", read::text_object(name));
        }
        self.dirty = true;
        self
    }

    /// Sets the export mapping name (`/TM`).
    pub fn set_mapping_name(&mut self, name: &str) -> &mut Self {
        if name.is_empty() {
            self.dict.remove("TM");
        } else {
            self.dict.set("TM", read::text_object(name));
        }
        self.dirty = true;
        self
    }

    /// Sets the default value (`/DV`) used by [`FormEdit::reset`].
    pub fn set_default_value(&mut self, value: &FieldValue) -> &mut Self {
        match value {
            FieldValue::None => {
                self.dict.remove("DV");
            }
            FieldValue::Text(text) => self.dict.set("DV", read::text_object(text)),
            FieldValue::Button(state) => self.dict.set("DV", Object::Name(Name::new(state))),
            FieldValue::Choices(items) => {
                let list: Vec<Object> = items.iter().map(|s| read::text_object(s)).collect();
                self.dict.set("DV", list);
            }
        }
        self.dirty = true;
        self
    }

    /// Sets the top visible index (`/TI`) of a list box.
    pub fn set_top_index(&mut self, index: usize) -> &mut Self {
        self.dict
            .set("TI", i64::try_from(index).unwrap_or(i64::MAX));
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the widget rectangle (`/Rect`).
    pub fn set_rect(&mut self, rect: Rect) -> &mut Self {
        self.dict.set("Rect", read::rect_array(rect));
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the widget annotation flags (`/F`).
    pub fn set_annotation_flags(&mut self, flags: AnnotationFlags) -> &mut Self {
        self.dict.set("F", flags.write());
        self.dirty = true;
        self
    }

    /// Sets the widget border (`/BS` and `/BE`).
    pub fn set_border(&mut self, border: &Border) -> &mut Self {
        let (bs, be) = border.write();
        self.dict.remove("Border");
        self.dict.set("BS", bs);
        match be {
            Some(be) => self.dict.set("BE", be),
            None => {
                self.dict.remove("BE");
            }
        }
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the widget highlight mode (`/H`).
    pub fn set_highlight(&mut self, highlight: Highlight) -> &mut Self {
        self.dict.set("H", Object::name(highlight.name()));
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Sets the widget appearance characteristics (`/MK`).
    pub fn set_characteristics(&mut self, mk: &AppearanceCharacteristics) -> &mut Self {
        let written = mk.write();
        if written.is_empty() {
            self.dict.remove("MK");
        } else {
            self.dict.set("MK", written);
        }
        self.dirty = true;
        self.redraw = true;
        self
    }

    /// Embeds `content` as a button icon in `/MK` (`I`, `RI`, or `IX`).
    ///
    /// # Errors
    ///
    /// Returns an error if an image or drawing in `content` cannot be embedded.
    pub fn set_icon(
        &mut self,
        slot: ButtonIconSlot,
        content: &StampContent,
        appearances: &mut Appearances,
    ) -> Result<&mut Self, InteractiveError> {
        let form_ref = content.embed(appearances, self.edit)?;
        let mut mk = AppearanceCharacteristics::read(self.edit.file(), &self.dict);
        match slot {
            ButtonIconSlot::Normal => mk.normal_icon = Some(form_ref),
            ButtonIconSlot::Rollover => mk.rollover_icon = Some(form_ref),
            ButtonIconSlot::Down => mk.down_icon = Some(form_ref),
        }
        self.set_characteristics(&mk);
        Ok(self)
    }

    /// Commits the changes to the [`Edit`] and rebuilds affected widget appearances.
    ///
    /// # Errors
    ///
    /// Returns an error if updating appearances fails.
    pub fn finish(self, appearances: &mut Appearances) -> Result<ObjRef, InteractiveError> {
        let Self {
            edit,
            id,
            dict,
            dirty,
            redraw,
        } = self;
        if !dirty {
            return Ok(id);
        }
        edit.set(id, dict);
        if redraw {
            let form = Form::new(edit.file());
            if let Some(field) = form.find_by_id(id) {
                let is_toggle = matches!(
                    field.kind(),
                    Some(FieldKind::CheckBox | FieldKind::RadioGroup)
                );
                for widget in field.widgets() {
                    if let Some(wid) = widget.id() {
                        if is_toggle {
                            invalidate_toggle_ap_streams(edit, wid);
                        }
                        appearances.update(edit, wid)?;
                    }
                }
            } else if edit
                .file()
                .object(id)
                .as_dict()
                .is_some_and(|d| d.contains_key("Subtype"))
            {
                invalidate_toggle_ap_streams(edit, id);
                appearances.update(edit, id)?;
            }
        }
        Ok(id)
    }
}

fn invalidate_toggle_ap_streams(edit: &mut Edit, widget_id: ObjRef) {
    let file = edit.file().clone();
    let Some(wdict) = file.object(widget_id).as_dict().cloned() else {
        return;
    };
    let ap = read::dict(&file, &wdict, "AP");
    let normal = file.get(&ap, "N");
    let Some(states) = normal.as_dict() else {
        return;
    };
    let mut nulled = Dict::new();
    for (key, _) in states.iter() {
        nulled.insert(key.clone(), Object::Null);
    }
    let mut next_ap = Dict::new();
    next_ap.set("N", nulled);
    let _ = edit.update_dict(widget_id, |dict| {
        dict.set("AP", next_ap);
    });
}

/// Removes a deleted widget annotation from its owning form field. If that was the field's last
/// widget (or the widget was a merged field+widget), removes the field from `/AcroForm` too.
pub(in crate::interactive) fn detach_widget(
    edit: &mut Edit,
    widget_id: ObjRef,
) -> Result<(), InteractiveError> {
    let form = Form::new(edit.file());
    let Some((field, _)) = form.find_by_widget(widget_id) else {
        return Ok(());
    };
    let Some(field_id) = field.id() else {
        return Ok(());
    };
    if field_id == widget_id || field.widgets().len() <= 1 {
        let mut form_edit = FormEdit::new(edit);
        form_edit.unregister_child(field.parent(), field_id)?;
        // Remove from /CO if listed.
        let co = Form::new(form_edit.edit.file()).calculation_order();
        if co.iter().any(|r| r.number == field_id.number) {
            let kept: Vec<Object> = co
                .into_iter()
                .filter(|r| r.number != field_id.number)
                .map(Object::from)
                .collect();
            form_edit.update_acroform(|dict| {
                if kept.is_empty() {
                    dict.remove("CO");
                } else {
                    dict.set("CO", kept);
                }
            });
        }
        if field_id != widget_id {
            form_edit.edit.delete(field_id);
        }
        return Ok(());
    }
    let file = edit.file().clone();
    edit.update_dict(field_id, |dict| {
        let mut kids = file
            .get(dict, "Kids")
            .as_array()
            .unwrap_or_default()
            .to_vec();
        kids.retain(|k| {
            k.as_reference()
                .is_none_or(|r| r.number != widget_id.number)
        });
        dict.set("Kids", kids);
    })?;
    Ok(())
}

/// Exports the values of all form fields in `file` as a map from field name (using `/TM` when
/// present, else the full dot-separated name) to [`FieldValue`].
#[must_use]
pub fn export_values(file: &File, filter: ExportFilter) -> BTreeMap<String, FieldValue> {
    let mut out = BTreeMap::new();
    for field in Form::new(file).fields() {
        let Some(kind) = field.kind() else {
            continue;
        };
        if matches!(kind, FieldKind::PushButton | FieldKind::Signature) {
            continue;
        }
        if filter == ExportFilter::Exportable && field.is_no_export() {
            continue;
        }
        let value = field.value();
        if filter == ExportFilter::Exportable && value.is_empty() {
            continue;
        }
        let key = field
            .mapping_name()
            .filter(|tm| !tm.is_empty())
            .unwrap_or_else(|| field.full_name().to_owned());
        out.insert(key, value);
    }
    out
}

/// Builds a form submission payload according to `options` and returns it as data to the caller.
///
/// This function never performs network I/O.
///
/// # Errors
///
/// Returns [`InteractiveError::InvalidValue`] if a required included field is empty.
pub fn submit_data(
    file: &File,
    options: &SubmitOptions<'_>,
) -> Result<SubmittedData, InteractiveError> {
    let include_empty = options.flags.contains(SubmitFlags::INCLUDE_NO_VALUE_FIELDS);
    let exclude_listed = options.flags.contains(SubmitFlags::INCLUDE_EXCLUDE);
    let mut values = BTreeMap::new();
    for field in Form::new(file).fields() {
        let Some(kind) = field.kind() else {
            continue;
        };
        if matches!(kind, FieldKind::PushButton | FieldKind::Signature) {
            continue;
        }
        if field.is_no_export() {
            continue;
        }
        if let Some(list) = options.fields {
            let listed = matches_any_field(field.full_name(), list);
            if exclude_listed == listed {
                continue;
            }
        }
        let value = field.value();
        if field.is_required() && value.is_empty() {
            return Err(InteractiveError::InvalidValue {
                field: field.full_name().to_owned(),
                reason: "required field has no value",
            });
        }
        if value.is_empty() && !include_empty {
            continue;
        }
        let key = field
            .mapping_name()
            .filter(|tm| !tm.is_empty())
            .unwrap_or_else(|| field.full_name().to_owned());
        values.insert(key, value);
    }

    let submit_pdf = options.flags.submit_pdf() || options.format == SubmitFormat::Pdf;
    let effective_format = if submit_pdf {
        SubmitFormat::Pdf
    } else {
        options.format
    };
    let http_method = if submit_pdf {
        HttpMethod::Post
    } else {
        options.flags.http_method()
    };

    let (content_type, payload) = match effective_format {
        SubmitFormat::UrlEncoded => (
            "application/x-www-form-urlencoded",
            encode_url_form(&values).into_bytes(),
        ),
        SubmitFormat::Xfdf => (
            "application/vnd.adobe.xfdf",
            encode_xfdf(&values).into_bytes(),
        ),
        SubmitFormat::Fdf => ("application/vnd.fdf", encode_fdf(&values)),
        SubmitFormat::Json => ("application/json", encode_json(&values).into_bytes()),
        SubmitFormat::Pdf => (
            "application/pdf",
            crate::syntax::write::write(file, &crate::syntax::write::WriteOptions::default())?,
        ),
    };

    Ok(SubmittedData {
        target_url: options.target_url.map(str::to_owned),
        http_method,
        submit_pdf,
        content_type,
        payload,
        values,
    })
}

/// Parses field values from an XFDF XML document into a map suitable for [`FormEdit::import_values`].
///
/// # Errors
///
/// Returns [`InteractiveError::InvalidData`] if the XML contains no `<fields>` element.
pub fn parse_xfdf_values(xml: &[u8]) -> Result<BTreeMap<String, FieldValue>, InteractiveError> {
    let document = XmlDocument::parse_lenient(xml);
    let mut out = BTreeMap::new();
    let mut found_fields = false;
    for node in document.document_node().children() {
        collect_xfdf_fields(node, "", &mut found_fields, &mut out, 0);
    }
    if !found_fields {
        return Err(InteractiveError::InvalidData(
            "XFDF has no <fields> element",
        ));
    }
    Ok(out)
}

fn collect_xfdf_fields(
    node: Node<'_>,
    prefix: &str,
    found_fields: &mut bool,
    out: &mut BTreeMap<String, FieldValue>,
    depth: usize,
) {
    if depth > 64 || node.kind() != NodeKind::Element {
        return;
    }
    match node.local_name() {
        "fields" => {
            *found_fields = true;
            for child in node.children() {
                collect_xfdf_fields(child, prefix, found_fields, out, depth + 1);
            }
        }
        "field" => {
            let Some(name) = node.attr("name") else {
                return;
            };
            let full = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}.{name}")
            };
            let mut values = Vec::new();
            let mut has_child_fields = false;
            for child in node.children() {
                if child.kind() != NodeKind::Element {
                    continue;
                }
                match child.local_name() {
                    "value" => values.push(child.text()),
                    "field" => {
                        has_child_fields = true;
                        collect_xfdf_fields(child, &full, found_fields, out, depth + 1);
                    }
                    _ => {}
                }
            }
            if !has_child_fields {
                let value = match values.len() {
                    0 => FieldValue::None,
                    1 => FieldValue::Text(values.remove(0)),
                    _ => FieldValue::Choices(values),
                };
                out.insert(full, value);
            }
        }
        _ => {
            for child in node.children() {
                collect_xfdf_fields(child, prefix, found_fields, out, depth + 1);
            }
        }
    }
}

/// Parses URL-encoded form data (`application/x-www-form-urlencoded`) into a field value map.
#[must_use]
pub fn parse_url_encoded_values(query: &[u8]) -> BTreeMap<String, FieldValue> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pair in query.split(|&b| b == b'&') {
        if pair.is_empty() {
            continue;
        }
        let (key, val) = match pair.iter().position(|&b| b == b'=') {
            Some(eq) => (&pair[..eq], &pair[eq + 1..]),
            None => (pair, &[][..]),
        };
        let key = percent_decode(key);
        let val = percent_decode(val);
        grouped.entry(key).or_default().push(val);
    }
    grouped
        .into_iter()
        .map(|(k, mut vals)| {
            let value = match vals.len() {
                0 => FieldValue::None,
                1 => FieldValue::Text(vals.remove(0)),
                _ => FieldValue::Choices(vals),
            };
            (k, value)
        })
        .collect()
}

fn encode_url_form(values: &BTreeMap<String, FieldValue>) -> String {
    let mut out = String::new();
    let mut push_pair = |key: &str, value: &str| {
        if !out.is_empty() {
            out.push('&');
        }
        percent_encode(&mut out, key);
        out.push('=');
        percent_encode(&mut out, value);
    };
    for (key, value) in values {
        match value {
            FieldValue::None => push_pair(key, ""),
            FieldValue::Text(s) | FieldValue::Button(s) => push_pair(key, s),
            FieldValue::Choices(items) => {
                for item in items {
                    push_pair(key, item);
                }
            }
        }
    }
    out
}

fn percent_encode(out: &mut String, text: &str) {
    for &byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
}

fn percent_decode(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'+' {
            out.push(b' ');
            i += 1;
        } else if b == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(hi), Some(lo)) = (hex_nibble(hi), hex_nibble(lo))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[derive(Default)]
struct FieldExportNode<'a> {
    value: Option<&'a FieldValue>,
    kids: BTreeMap<&'a str, Self>,
}

impl<'a> FieldExportNode<'a> {
    fn from_values(values: &'a BTreeMap<String, FieldValue>) -> Self {
        let mut root = Self::default();
        for (name, value) in values {
            let mut node = &mut root;
            for segment in name.split('.') {
                node = node.kids.entry(segment).or_default();
            }
            node.value = Some(value);
        }
        root
    }

    fn write_xfdf_children(&self, out: &mut String) {
        for (name, child) in &self.kids {
            let _ = write!(out, "<field name=\"{}\">", escape_attribute(name));
            if let Some(value) = child.value {
                match value {
                    FieldValue::None => {}
                    FieldValue::Text(s) | FieldValue::Button(s) => {
                        let _ = write!(out, "<value>{}</value>", escape_text(s));
                    }
                    FieldValue::Choices(items) => {
                        for item in items {
                            let _ = write!(out, "<value>{}</value>", escape_text(item));
                        }
                    }
                }
            }
            child.write_xfdf_children(out);
            out.push_str("</field>\n");
        }
    }

    fn write_fdf_children(&self, out: &mut Vec<u8>) {
        for (name, child) in &self.kids {
            out.extend_from_slice(b"<< /T ");
            write_object(out, &Object::String(PdfString::from_text(name)));
            if let Some(value) = child.value {
                match value {
                    FieldValue::None => {}
                    FieldValue::Text(s) => {
                        out.extend_from_slice(b" /V ");
                        write_object(out, &Object::String(PdfString::from_text(s)));
                    }
                    FieldValue::Button(s) => {
                        out.extend_from_slice(b" /V ");
                        write_object(out, &Object::Name(Name::new(s)));
                    }
                    FieldValue::Choices(items) => {
                        out.extend_from_slice(b" /V [");
                        for item in items {
                            write_object(out, &Object::String(PdfString::from_text(item)));
                        }
                        out.push(b']');
                    }
                }
            }
            if !child.kids.is_empty() {
                out.extend_from_slice(b" /Kids [");
                child.write_fdf_children(out);
                out.push(b']');
            }
            out.extend_from_slice(b" >>\n");
        }
    }
}

fn encode_xfdf(values: &BTreeMap<String, FieldValue>) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <xfdf xmlns=\"http://ns.adobe.com/xfdf/\" xml:space=\"preserve\">\n\
         <fields>\n",
    );
    let tree = FieldExportNode::from_values(values);
    tree.write_xfdf_children(&mut out);
    out.push_str("</fields>\n</xfdf>\n");
    out
}

fn encode_fdf(values: &BTreeMap<String, FieldValue>) -> Vec<u8> {
    let mut out = Vec::from(&b"%FDF-1.2\n1 0 obj\n<< /FDF << /Fields [\n"[..]);
    let tree = FieldExportNode::from_values(values);
    tree.write_fdf_children(&mut out);
    out.extend_from_slice(b"] >> >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
    out
}

fn encode_json(values: &BTreeMap<String, FieldValue>) -> String {
    let mut out = String::from("{");
    for (index, (name, value)) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        push_json_string(&mut out, name);
        out.push(':');
        match value {
            FieldValue::None => out.push_str("null"),
            FieldValue::Text(s) | FieldValue::Button(s) => push_json_string(&mut out, s),
            FieldValue::Choices(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    push_json_string(&mut out, item);
                }
                out.push(']');
            }
        }
    }
    out.push('}');
    out
}

fn push_json_string(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn split_field_name(name: &str) -> Result<Vec<&str>, InteractiveError> {
    if name.is_empty() {
        return Err(InteractiveError::InvalidName(name.to_owned()));
    }
    let parts: Vec<&str> = name.split('.').collect();
    if parts.len() > MAX_FIELDS || parts.iter().any(|part| part.is_empty()) {
        return Err(InteractiveError::InvalidName(name.to_owned()));
    }
    Ok(parts)
}

fn matches_any_field(full_name: &str, targets: &[&str]) -> bool {
    targets.iter().any(|&target| {
        full_name == target
            || full_name
                .strip_prefix(target)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

fn default_widget_dict(page_id: ObjRef, rect: Rect, kind: FieldKind) -> Dict {
    let mut dict = Dict::new();
    dict.set("Type", Object::name("Annot"));
    dict.set("Subtype", Object::name("Widget"));
    dict.set("Rect", read::rect_array(rect));
    dict.set("P", page_id);
    dict.set("F", AnnotationFlags::PRINT.write());
    let border = Border::solid(1.0);
    let (bs, _) = border.write();
    dict.set("BS", bs);
    let mut mk = AppearanceCharacteristics {
        border_color: Some(Color::Gray(0.4)),
        ..AppearanceCharacteristics::default()
    };
    if kind == FieldKind::PushButton {
        mk.background_color = Some(Color::Gray(0.9));
        let mut bevel = Border::solid(1.0);
        bevel.style = BorderStyle::Beveled;
        let (bs, _) = bevel.write();
        dict.set("BS", bs);
    } else if matches!(
        kind,
        FieldKind::Text
            | FieldKind::ComboBox
            | FieldKind::ListBox
            | FieldKind::CheckBox
            | FieldKind::RadioGroup
    ) {
        mk.background_color = Some(Color::WHITE);
    }
    let mk_dict = mk.write();
    if !mk_dict.is_empty() {
        dict.set("MK", mk_dict);
    }
    dict
}

#[cfg(test)]
mod tests {
    use rupdf_core::Rect;

    use super::*;
    use crate::interactive::testing::{appearances, one_page};
    use crate::protect::xfdf::{ImportOptions, import_fdf};
    use crate::syntax::Stream;

    fn custom_form_stream(edit: &mut Edit, content: &[u8]) -> ObjRef {
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Form"));
        dict.set(
            "BBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(20),
                Object::Int(20),
            ],
        );
        edit.add(Stream::new(dict, content.to_vec()))
    }

    #[test]
    fn multi_widget_buttons_preserve_existing_ap_and_set_per_widget_as() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let chk = FormEdit::new(&mut edit)
            .create_field(
                0,
                "prefs",
                FieldKind::CheckBox,
                Rect::new(10.0, 10.0, 30.0, 30.0),
                &mut looks,
            )
            .expect("checkbox");
        let w1 = FormEdit::new(&mut edit)
            .add_widget(
                chk,
                0,
                Rect::new(40.0, 10.0, 60.0, 30.0),
                Some("Sms"),
                &mut looks,
            )
            .expect("second checkbox widget");
        let field = Form::new(edit.file()).find_by_id(chk).expect("field");
        let w0 = field.widgets()[0].id().expect("w0");

        // Install custom appearance streams on both widgets (/Email + /Off and /Sms + /Off).
        let s_email = custom_form_stream(&mut edit, b"0 1 0 rg 0 0 20 20 re f");
        let s_off0 = custom_form_stream(&mut edit, b"0.9 g 0 0 20 20 re f");
        let s_sms = custom_form_stream(&mut edit, b"0 0 1 rg 0 0 20 20 re f");
        let s_off1 = custom_form_stream(&mut edit, b"0.8 g 0 0 20 20 re f");

        let set_ap =
            |edit: &mut Edit, wid: ObjRef, on_key: &str, on_ref: ObjRef, off_ref: ObjRef| {
                let mut n = Dict::new();
                n.set(on_key, on_ref);
                n.set("Off", off_ref);
                let mut ap = Dict::new();
                ap.set("N", n);
                edit.update_dict(wid, |d| {
                    d.set("AP", ap);
                    d.set("AS", Object::name("Off"));
                })
                .expect("set custom ap");
            };
        set_ap(&mut edit, w0, "Email", s_email, s_off0);
        set_ap(&mut edit, w1, "Sms", s_sms, s_off1);

        // Selecting "Sms" must set w0 to /Off, w1 to /Sms, and preserve custom /AP streams.
        FormEdit::new(&mut edit)
            .set_value(
                chk,
                &FieldValue::Button("Sms".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("select Sms");
        let updated = Form::new(edit.file()).find("prefs").expect("prefs");
        assert_eq!(
            updated.widgets()[0].appearance_state().as_deref(),
            Some("Off")
        );
        assert_eq!(
            updated.widgets()[1].appearance_state().as_deref(),
            Some("Sms")
        );

        let check_ap_refs =
            |file: &File, wid: ObjRef, on_key: &str, want_on: ObjRef, want_off: ObjRef| {
                let dict = file.object(wid).as_dict().cloned().expect("widget dict");
                let ap = read::dict(file, &dict, "AP");
                let n = read::dict(file, &ap, "N");
                assert_eq!(n.get(on_key).and_then(Object::as_reference), Some(want_on));
                assert_eq!(n.get("Off").and_then(Object::as_reference), Some(want_off));
            };
        check_ap_refs(edit.file(), w0, "Email", s_email, s_off0);
        check_ap_refs(edit.file(), w1, "Sms", s_sms, s_off1);

        // Importing XFDF value "Email" flips w0 to /Email and w1 to /Off while preserving /AP.
        let xfdf =
            b"<xfdf><fields><field name=\"prefs\"><value>Email</value></field></fields></xfdf>";
        let imported_vals = parse_xfdf_values(xfdf).expect("xfdf values");
        FormEdit::new(&mut edit)
            .import_values(&imported_vals, WritePolicy::EnforceReadOnly, &mut looks)
            .expect("import xfdf");
        let after_import = Form::new(edit.file()).find("prefs").expect("prefs");
        assert_eq!(
            after_import.widgets()[0].appearance_state().as_deref(),
            Some("Email")
        );
        assert_eq!(
            after_import.widgets()[1].appearance_state().as_deref(),
            Some("Off")
        );
        check_ap_refs(edit.file(), w0, "Email", s_email, s_off0);
        check_ap_refs(edit.file(), w1, "Sms", s_sms, s_off1);

        // If /AP /N lacks /Off when switching to /Off, /AP is regenerated with valid streams.
        edit.update_dict(w0, |d| {
            let mut n = Dict::new();
            n.set("Email", s_email);
            let mut ap = Dict::new();
            ap.set("N", n);
            d.set("AP", ap);
        })
        .expect("strip Off");
        FormEdit::new(&mut edit)
            .set_value(
                chk,
                &FieldValue::Button("Off".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("set Off");
        let w0_dict = edit.file().object(w0).as_dict().cloned().expect("w0 dict");
        let ap = read::dict(edit.file(), &w0_dict, "AP");
        let n = read::dict(edit.file(), &ap, "N");
        assert!(
            n.get("Off")
                .is_some_and(|o| edit.file().resolve(o).as_stream().is_some())
        );
    }

    #[test]
    fn submit_form_exposes_submit_pdf_http_method_and_hierarchical_fdf() {
        assert_eq!(SubmitFlags::GET_METHOD.bits(), 1 << 3);
        assert_eq!(SubmitFlags::SUBMIT_PDF.bits(), 1 << 8);
        assert_eq!(SubmitFlags::NONE.http_method(), HttpMethod::Post);
        assert_eq!(SubmitFlags::GET_METHOD.http_method(), HttpMethod::Get);
        assert_eq!(
            SubmitFlags::GET_METHOD
                .with(SubmitFlags::SUBMIT_PDF)
                .http_method(),
            HttpMethod::Post
        );
        assert!(SubmitFlags::SUBMIT_PDF.submit_pdf());

        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let first = FormEdit::new(&mut edit)
            .create_field(
                0,
                "person.first",
                FieldKind::Text,
                Rect::new(10.0, 10.0, 100.0, 30.0),
                &mut looks,
            )
            .expect("first");
        let last = FormEdit::new(&mut edit)
            .create_field(
                0,
                "person.last",
                FieldKind::Text,
                Rect::new(10.0, 40.0, 100.0, 60.0),
                &mut looks,
            )
            .expect("last");
        FormEdit::new(&mut edit)
            .set_value(
                first,
                &FieldValue::Text("Ada".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("set first");
        FormEdit::new(&mut edit)
            .set_value(
                last,
                &FieldValue::Text("Lovelace".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("set last");
        let file = edit.commit();

        let fdf = submit_data(
            &file,
            &SubmitOptions {
                format: SubmitFormat::Fdf,
                ..SubmitOptions::default()
            },
        )
        .expect("fdf");
        assert_eq!(fdf.http_method, HttpMethod::Post);
        assert!(!fdf.submit_pdf);
        let fdf_text = String::from_utf8_lossy(&fdf.payload);
        assert!(fdf_text.contains("/T (person) /Kids ["));
        assert!(!fdf_text.contains("/T (person.first)"));

        // Hierarchical FDF round-trips into a fresh form with empty values.
        let mut target_edit = Edit::new(&file);
        FormEdit::new(&mut target_edit)
            .reset(ResetScope::All, &mut looks)
            .expect("reset");
        let blank_file = target_edit.commit();
        let (reimported, report) =
            import_fdf(&blank_file, &fdf.payload, &ImportOptions::default()).expect("import fdf");
        assert_eq!(report.fields_updated, 2);
        assert_eq!(
            Form::new(&reimported)
                .find("person.first")
                .expect("first")
                .value(),
            FieldValue::Text("Ada".into())
        );

        let get_html = submit_data(
            &file,
            &SubmitOptions {
                format: SubmitFormat::UrlEncoded,
                flags: SubmitFlags::EXPORT_FORMAT.with(SubmitFlags::GET_METHOD),
                ..SubmitOptions::default()
            },
        )
        .expect("get html");
        assert_eq!(get_html.http_method, HttpMethod::Get);
        assert!(!get_html.submit_pdf);

        let full_pdf = submit_data(
            &file,
            &SubmitOptions {
                flags: SubmitFlags::GET_METHOD.with(SubmitFlags::SUBMIT_PDF),
                ..SubmitOptions::default()
            },
        )
        .expect("submit pdf");
        assert_eq!(full_pdf.http_method, HttpMethod::Post);
        assert!(full_pdf.submit_pdf);
        assert_eq!(full_pdf.content_type, "application/pdf");
        assert!(full_pdf.payload.starts_with(b"%PDF-"));
    }

    #[test]
    fn rename_group_rejects_self_and_descendants_and_form_index_resolves() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let member = FormEdit::new(&mut edit)
            .create_field(
                0,
                "org.team.member",
                FieldKind::Text,
                Rect::new(10.0, 10.0, 100.0, 30.0),
                &mut looks,
            )
            .expect("member");

        let form = Form::new(edit.file());
        assert_eq!(form.widget_page(member), Some(0));
        assert_eq!(
            form.find_by_widget(member)
                .map(|(f, idx)| (f.full_name().to_owned(), idx)),
            Some(("org.team.member".to_owned(), 0))
        );
        let org_id = form.find("org").and_then(|g| g.id()).expect("org group");

        assert!(FormEdit::new(&mut edit).rename_group("org", "org").is_err());
        assert!(
            FormEdit::new(&mut edit)
                .rename_group("org", "org.team")
                .is_err()
        );
        assert!(
            FormEdit::new(&mut edit)
                .rename_group("org", "org.team.sub")
                .is_err()
        );
        assert!(
            FormEdit::new(&mut edit)
                .rename_field(org_id, "org.team.sub")
                .is_err()
        );
        assert!(
            FormEdit::new(&mut edit)
                .group_fields("org.team.sub", &[org_id])
                .is_err()
        );

        // Group and descendant field remain attached after rejected cycle renames.
        let form_after = Form::new(edit.file());
        assert!(form_after.find("org").is_some());
        assert!(form_after.find("org.team.member").is_some());

        // Valid group rename moves descendants cleanly.
        FormEdit::new(&mut edit)
            .rename_group("org.team", "dept.unit")
            .expect("valid rename_group");
        let renamed_form = Form::new(edit.file());
        assert!(renamed_form.find("org.team.member").is_none());
        assert!(renamed_form.find("dept.unit.member").is_some());
    }
}
