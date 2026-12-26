//! Reading interactive forms, field hierarchies, widgets, appearance characteristics, and XFA
//! (ISO 32000-2, clause 12.7).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rupdf_core::Rect;
use rupdf_core::xml::Document as XmlDocument;

use crate::interactive::annotation::Annotation;
use crate::interactive::read;
use crate::interactive::rich::{Block, RichStyle, RichText};
use crate::interactive::style::{
    AnnotationFlags, Border, Color, DefaultAppearance, FieldFlags, Highlight, TextAlign,
};
use crate::syntax::{Dict, File, Name, ObjRef, Object, PdfString};

/// Maximum depth of the field hierarchy. Real forms rarely exceed ten levels.
const MAX_TREE_DEPTH: usize = 64;

/// Maximum fields read from one document.
pub(super) const MAX_FIELDS: usize = 100_000;

/// Maximum choice options or export entries read from one field.
const MAX_OPTIONS: usize = 100_000;

/// Maximum packets in an XFA array.
const MAX_XFA_PACKETS: usize = 256;

flags! {
    /// Document-level signature flags in `/AcroForm /SigFlags` (ISO 32000-2, table 225).
    SignatureFlags {
        /// The document contains at least one digital signature field.
        SIGNATURES_EXIST = 1,
        /// The document contains signatures that may be invalidated if saved without incremental
        /// updates.
        APPEND_ONLY = 2,
    }
}

/// The seven interactive form field types (ISO 32000-2, 12.7.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldKind {
    /// A push button, which has no persistent value.
    PushButton,
    /// A check box, toggling between off and an on state.
    CheckBox,
    /// A group of mutually exclusive radio buttons.
    RadioGroup,
    /// A text entry field (single-line, multiline, password, comb, file, or rich text).
    Text,
    /// A drop-down combo box, optionally editable.
    ComboBox,
    /// A scrollable list box, optionally multi-select.
    ListBox,
    /// A digital signature placeholder or signed field.
    Signature,
}

impl FieldKind {
    /// Returns the PDF `/FT` name for this field kind.
    #[must_use]
    pub const fn pdf_type(self) -> &'static str {
        match self {
            Self::PushButton | Self::CheckBox | Self::RadioGroup => "Btn",
            Self::Text => "Tx",
            Self::ComboBox | Self::ListBox => "Ch",
            Self::Signature => "Sig",
        }
    }

    /// Returns the `/Ff` bits required to distinguish this kind within its `/FT` category.
    #[must_use]
    pub const fn required_flags(self) -> FieldFlags {
        match self {
            Self::PushButton => FieldFlags::PUSH_BUTTON,
            Self::RadioGroup => FieldFlags::RADIO,
            Self::ComboBox => FieldFlags::COMBO,
            Self::CheckBox | Self::Text | Self::ListBox | Self::Signature => FieldFlags::NONE,
        }
    }

    /// Returns the Acrobat `JavaScript` `field.type` string.
    #[must_use]
    pub const fn js_name(self) -> &'static str {
        match self {
            Self::PushButton => "button",
            Self::CheckBox => "checkbox",
            Self::RadioGroup => "radiobutton",
            Self::Text => "text",
            Self::ComboBox => "combobox",
            Self::ListBox => "listbox",
            Self::Signature => "signature",
        }
    }

    /// Determines the field kind from `/FT` and `/Ff`.
    #[must_use]
    pub(super) fn from_pdf(ft: &Name, flags: FieldFlags) -> Option<Self> {
        match ft.as_bytes() {
            b"Btn" => {
                if flags.contains(FieldFlags::PUSH_BUTTON) {
                    Some(Self::PushButton)
                } else if flags.contains(FieldFlags::RADIO) {
                    Some(Self::RadioGroup)
                } else {
                    Some(Self::CheckBox)
                }
            }
            b"Tx" => Some(Self::Text),
            b"Ch" => {
                if flags.contains(FieldFlags::COMBO) {
                    Some(Self::ComboBox)
                } else {
                    Some(Self::ListBox)
                }
            }
            b"Sig" => Some(Self::Signature),
            _ => None,
        }
    }
}

/// The value held by a form field.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FieldValue {
    /// Unset, empty, push button, or unsigned signature.
    #[default]
    None,
    /// Plain text value (text field or single-selection choice field).
    Text(String),
    /// Multiple selected values (multi-select list box).
    Choices(Vec<String>),
    /// Button appearance/export state name (such as `"Yes"` or `"Off"`).
    Button(String),
}

impl FieldValue {
    /// Returns whether the value is absent, empty, or `"Off"`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::None => true,
            Self::Text(text) => text.is_empty(),
            Self::Choices(items) => items.is_empty(),
            Self::Button(state) => state.is_empty() || state == "Off",
        }
    }

    /// Returns the text if this is [`Self::Text`] or [`Self::Button`].
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) | Self::Button(text) => Some(text),
            Self::None | Self::Choices(_) => None,
        }
    }

    /// Formats the value as a single string suitable for display or script conversion.
    #[must_use]
    pub fn to_plain_string(&self) -> String {
        match self {
            Self::None => String::new(),
            Self::Text(text) => text.clone(),
            Self::Button(state) => state.clone(),
            Self::Choices(items) => items.first().cloned().unwrap_or_default(),
        }
    }
}

/// One option of a combo box or list box (`/Opt`, ISO 32000-2, table 234).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChoiceOption {
    /// The export value submitted or stored when the option is chosen.
    pub export: String,
    /// The human-readable label displayed in the widget.
    pub label: String,
}

impl ChoiceOption {
    /// Creates an option whose export value equals its displayed label.
    #[must_use]
    pub fn new(label: impl Into<String>) -> Self {
        let label = label.into();
        Self {
            export: label.clone(),
            label,
        }
    }

    /// Creates an option with separate export and display strings.
    #[must_use]
    pub fn with_export(export: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            export: export.into(),
            label: label.into(),
        }
    }
}

names! {
    /// When a button icon is scaled to fit its annotation rectangle (`/IF /SW`).
    #[derive(Default)]
    IconScaleWhen {
        /// Always scale to fit.
        #[default]
        Always = "A",
        /// Scale only when the icon is bigger than the annotation rectangle.
        Bigger = "B",
        /// Scale only when the icon is smaller than the annotation rectangle.
        Smaller = "S",
        /// Never scale.
        Never = "N",
    }
}

names! {
    /// How a button icon is scaled (`/IF /S`).
    #[derive(Default)]
    IconScaleType {
        /// Scale independently horizontally and vertically to fill the rectangle.
        Anamorphic = "A",
        /// Preserve the aspect ratio of the icon.
        #[default]
        Proportional = "P",
    }
}

/// How a button's icon fits inside its rectangle (`/MK /IF`, ISO 32000-2, table 250).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IconFit {
    /// Circumstances under which the icon is scaled.
    pub scale_when: IconScaleWhen,
    /// Whether aspect ratio is preserved when scaling.
    pub scale_type: IconScaleType,
    /// Alignment fraction from 0.0 to 1.0 horizontally and vertically (default 0.5, 0.5).
    pub align: (f32, f32),
    /// If `true`, fit to the full annotation bounds ignoring the border width.
    pub fit_bounds: bool,
}

impl Default for IconFit {
    fn default() -> Self {
        Self {
            scale_when: IconScaleWhen::Always,
            scale_type: IconScaleType::Proportional,
            align: (0.5, 0.5),
            fit_bounds: false,
        }
    }
}

impl IconFit {
    pub(super) fn read(file: &File, dict: &Dict) -> Self {
        let mut fit = Self::default();
        if let Some(when) =
            read::name_text(file, dict, "SW").and_then(|name| IconScaleWhen::from_name(&name))
        {
            fit.scale_when = when;
        }
        if let Some(kind) =
            read::name_text(file, dict, "S").and_then(|name| IconScaleType::from_name(&name))
        {
            fit.scale_type = kind;
        }
        if let Some(align) = dict.get("A") {
            let values = read::numbers(file, align);
            if let [x, y, ..] = values.as_slice() {
                fit.align = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
            }
        }
        fit.fit_bounds = read::bool(file, dict, "FB") == Some(true);
        fit
    }

    pub(super) fn write(&self) -> Dict {
        let mut dict = Dict::new();
        if self.scale_when != IconScaleWhen::Always {
            dict.set("SW", Object::name(self.scale_when.name()));
        }
        if self.scale_type != IconScaleType::Proportional {
            dict.set("S", Object::name(self.scale_type.name()));
        }
        if (self.align.0 - 0.5).abs() > 1e-4 || (self.align.1 - 0.5).abs() > 1e-4 {
            dict.set(
                "A",
                read::array([self.align.0.clamp(0.0, 1.0), self.align.1.clamp(0.0, 1.0)]),
            );
        }
        if self.fit_bounds {
            dict.set("FB", true);
        }
        dict
    }
}

/// Relative position of a button's caption and icon (`/MK /TP`, ISO 32000-2, table 192).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CaptionLayout {
    /// Caption only; no icon (0).
    #[default]
    CaptionOnly,
    /// Icon only; no caption (1).
    IconOnly,
    /// Caption below the icon (2).
    CaptionBelowIcon,
    /// Caption above the icon (3).
    CaptionAboveIcon,
    /// Caption overlaid directly on the icon (4).
    CaptionOverIcon,
    /// Caption to the left of the icon (5).
    CaptionLeftOfIcon,
    /// Caption to the right of the icon (6).
    CaptionRightOfIcon,
}

impl CaptionLayout {
    /// Converts from the PDF `/TP` integer code.
    #[must_use]
    pub const fn from_code(code: i64) -> Self {
        match code {
            1 => Self::IconOnly,
            2 => Self::CaptionBelowIcon,
            3 => Self::CaptionAboveIcon,
            4 => Self::CaptionOverIcon,
            5 => Self::CaptionLeftOfIcon,
            6 => Self::CaptionRightOfIcon,
            _ => Self::CaptionOnly,
        }
    }

    /// Returns the PDF `/TP` integer code.
    #[must_use]
    pub const fn code(self) -> i32 {
        match self {
            Self::CaptionOnly => 0,
            Self::IconOnly => 1,
            Self::CaptionBelowIcon => 2,
            Self::CaptionAboveIcon => 3,
            Self::CaptionOverIcon => 4,
            Self::CaptionLeftOfIcon => 5,
            Self::CaptionRightOfIcon => 6,
        }
    }
}

/// Visual characteristics of a widget annotation (`/MK`, ISO 32000-2, table 192).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AppearanceCharacteristics {
    /// Counterclockwise rotation in multiples of 90 degrees (`0`, `90`, `180`, `270`).
    pub rotation: i32,
    /// Border color (`/BC`).
    pub border_color: Option<Color>,
    /// Background color (`/BG`).
    pub background_color: Option<Color>,
    /// Normal caption (`/CA`), or check/radio mark style in `ZapfDingbats`.
    pub normal_caption: Option<String>,
    /// Rollover caption (`/RC`) for push buttons.
    pub rollover_caption: Option<String>,
    /// Alternate (down) caption (`/AC`) for push buttons.
    pub down_caption: Option<String>,
    /// Normal icon form `XObject` (`/I`).
    pub normal_icon: Option<ObjRef>,
    /// Rollover icon form `XObject` (`/RI`).
    pub rollover_icon: Option<ObjRef>,
    /// Alternate (down) icon form `XObject` (`/IX`).
    pub down_icon: Option<ObjRef>,
    /// How icons scale and align inside the widget (`/IF`).
    pub icon_fit: IconFit,
    /// Layout of caption relative to icon (`/TP`).
    pub caption_layout: CaptionLayout,
}

impl AppearanceCharacteristics {
    pub(crate) fn read(file: &File, widget: &Dict) -> Self {
        let mk = read::dict(file, widget, "MK");
        if mk.is_empty() {
            return Self::default();
        }
        let rotation = file
            .get(&mk, "R")
            .as_int()
            .map_or(0, |deg| (deg.rem_euclid(360) / 90 * 90) as i32);
        let icon_fit_dict = read::dict(file, &mk, "IF");
        let icon_fit = if icon_fit_dict.is_empty() {
            IconFit::default()
        } else {
            IconFit::read(file, &icon_fit_dict)
        };
        let caption_layout = file
            .get(&mk, "TP")
            .as_int()
            .map_or(CaptionLayout::CaptionOnly, CaptionLayout::from_code);
        Self {
            rotation,
            border_color: mk.get("BC").and_then(|c| Color::read(file, c)),
            background_color: mk.get("BG").and_then(|c| Color::read(file, c)),
            normal_caption: read::text(file, &mk, "CA"),
            rollover_caption: read::text(file, &mk, "RC"),
            down_caption: read::text(file, &mk, "AC"),
            normal_icon: read::reference(&mk, "I"),
            rollover_icon: read::reference(&mk, "RI"),
            down_icon: read::reference(&mk, "IX"),
            icon_fit,
            caption_layout,
        }
    }

    pub(crate) fn write(&self) -> Dict {
        let mut dict = Dict::new();
        let rotation = self.rotation.rem_euclid(360) / 90 * 90;
        if rotation != 0 {
            dict.set("R", rotation);
        }
        if let Some(color) = self.border_color {
            dict.set("BC", color.write());
        }
        if let Some(color) = self.background_color {
            dict.set("BG", color.write());
        }
        if let Some(caption) = &self.normal_caption {
            dict.set("CA", read::text_object(caption));
        }
        if let Some(caption) = &self.rollover_caption {
            dict.set("RC", read::text_object(caption));
        }
        if let Some(caption) = &self.down_caption {
            dict.set("AC", read::text_object(caption));
        }
        if let Some(icon) = self.normal_icon {
            dict.set("I", icon);
        }
        if let Some(icon) = self.rollover_icon {
            dict.set("RI", icon);
        }
        if let Some(icon) = self.down_icon {
            dict.set("IX", icon);
        }
        let fit = self.icon_fit.write();
        if !fit.is_empty() {
            dict.set("IF", fit);
        }
        if self.caption_layout != CaptionLayout::CaptionOnly {
            dict.set("TP", self.caption_layout.code());
        }
        dict
    }
}

/// One XML packet of an XFA form (`/AcroForm /XFA`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XfaPacket {
    /// Packet name (such as `"template"` or `"datasets"`), or `"xdp"` for a single-stream XFA.
    pub name: String,
    /// Decoded XML text of the packet.
    pub xml: String,
}

/// A visual widget annotation representing a form field on a page.
#[derive(Debug, Clone)]
pub struct Widget {
    file: File,
    id: Option<ObjRef>,
    page: Option<usize>,
    dict: Dict,
    on_state_hint: Option<String>,
}

impl Widget {
    /// Returns the object reference of the widget, or `None` if stored directly.
    #[must_use]
    pub const fn id(&self) -> Option<ObjRef> {
        self.id
    }

    /// Returns the 0-based page index where this widget appears, if known.
    #[must_use]
    pub const fn page(&self) -> Option<usize> {
        self.page
    }

    /// Returns the widget dictionary.
    #[must_use]
    pub const fn dict(&self) -> &Dict {
        &self.dict
    }

    /// Returns the annotation rectangle in PDF default user space.
    #[must_use]
    pub fn rect(&self) -> Rect {
        read::rect(&self.file, &self.dict, "Rect").unwrap_or_default()
    }

    /// Returns the annotation flags (`/F`).
    #[must_use]
    pub fn flags(&self) -> AnnotationFlags {
        AnnotationFlags::read(&self.file.get(&self.dict, "F"))
    }

    /// Returns the widget border (`/BS` or `/Border`, plus `/BE`).
    #[must_use]
    pub fn border(&self) -> Border {
        Border::read(&self.file, &self.dict)
    }

    /// Returns the highlight mode (`/H`, default [`Highlight::Invert`]).
    #[must_use]
    pub fn highlight(&self) -> Highlight {
        read::name_text(&self.file, &self.dict, "H")
            .and_then(|name| Highlight::from_name(&name))
            .unwrap_or(Highlight::Invert)
    }

    /// Returns the current appearance state name (`/AS`), such as `"Yes"` or `"Off"`.
    #[must_use]
    pub fn appearance_state(&self) -> Option<String> {
        read::name_text(&self.file, &self.dict, "AS")
    }

    /// Lists all state names present in the widget's `/AP /N` subdictionary.
    #[must_use]
    pub fn appearance_states(&self) -> Vec<String> {
        let ap = read::dict(&self.file, &self.dict, "AP");
        let normal = self.file.get(&ap, "N");
        let Some(states) = normal.as_dict() else {
            return Vec::new();
        };
        states
            .iter()
            .map(|(name, _)| name.to_text().into_owned())
            .collect()
    }

    /// Returns the "on" appearance state name for a check box or radio button widget.
    ///
    /// Checks `/AP /N` keys other than `"Off"`, then the parent field's `/Opt` entry for this
    /// widget, falling back to `"Yes"`.
    #[must_use]
    pub fn on_state(&self) -> String {
        if let Some(state) = self
            .appearance_states()
            .into_iter()
            .find(|state| state != "Off")
        {
            return state;
        }
        if let Some(hint) = &self.on_state_hint {
            return hint.clone();
        }
        if let Some(current) = self.appearance_state().filter(|state| state != "Off") {
            return current;
        }
        "Yes".to_owned()
    }

    /// Returns the visual appearance characteristics (`/MK`).
    #[must_use]
    pub fn characteristics(&self) -> AppearanceCharacteristics {
        AppearanceCharacteristics::read(&self.file, &self.dict)
    }

    /// Returns whether this widget already has a normal appearance (`/AP /N`).
    #[must_use]
    pub fn has_appearance(&self) -> bool {
        let ap = read::dict(&self.file, &self.dict, "AP");
        !self.file.get(&ap, "N").is_null()
    }

    /// Returns a read-only [`Annotation`] view of this widget.
    #[must_use]
    pub fn annotation(&self) -> Annotation {
        Annotation::from_dict(&self.file, self.id, self.dict.clone())
    }
}

/// Attributes inherited down the field tree (ISO 32000-2, table 226).
#[derive(Debug, Clone, Default)]
struct Inherited {
    ft: Option<Name>,
    flags: Option<FieldFlags>,
    value: Option<Object>,
    default_value: Option<Object>,
    da: Option<String>,
    quadding: Option<TextAlign>,
    ds: Option<String>,
    rv: Option<String>,
    max_len: Option<usize>,
    opt: Option<Object>,
    ti: Option<usize>,
    indices: Option<Vec<usize>>,
}

impl Inherited {
    fn merge(&self, file: &File, dict: &Dict) -> Self {
        let ft = read::name(file, dict, "FT").or_else(|| self.ft.clone());
        let flags = dict
            .get("Ff")
            .map(|_| FieldFlags::read(&file.get(dict, "Ff")))
            .or(self.flags);
        let value = dict.get("V").cloned().or_else(|| self.value.clone());
        let default_value = dict
            .get("DV")
            .cloned()
            .or_else(|| self.default_value.clone());
        let da = read::text(file, dict, "DA").or_else(|| self.da.clone());
        let quadding = dict
            .get("Q")
            .map(|_| TextAlign::from_quadding(&file.get(dict, "Q")))
            .or(self.quadding);
        let ds = read::text(file, dict, "DS").or_else(|| self.ds.clone());
        let rv = read::text(file, dict, "RV").or_else(|| self.rv.clone());
        let max_len = dict
            .get("MaxLen")
            .and_then(|_| file.get(dict, "MaxLen").as_int())
            .and_then(|n| usize::try_from(n).ok())
            .or(self.max_len);
        let opt = dict.get("Opt").cloned().or_else(|| self.opt.clone());
        let ti = dict
            .get("TI")
            .and_then(|_| file.get(dict, "TI").as_int())
            .and_then(|n| usize::try_from(n).ok())
            .or(self.ti);
        let indices = dict
            .get("I")
            .map(|obj| {
                let resolved = file.resolve(obj);
                resolved
                    .as_array()
                    .unwrap_or_default()
                    .iter()
                    .take(MAX_OPTIONS)
                    .filter_map(|item| {
                        file.resolve(item)
                            .as_int()
                            .and_then(|n| usize::try_from(n).ok())
                    })
                    .collect()
            })
            .or_else(|| self.indices.clone());
        Self {
            ft,
            flags,
            value,
            default_value,
            da,
            quadding,
            ds,
            rv,
            max_len,
            opt,
            ti,
            indices,
        }
    }
}

/// A field in an interactive PDF form, with all inherited properties resolved.
#[derive(Debug, Clone)]
pub struct Field {
    file: File,
    id: Option<ObjRef>,
    parent: Option<ObjRef>,
    partial_name: String,
    full_name: String,
    dict: Dict,
    inherited: Inherited,
    widgets: Vec<Widget>,
    is_terminal: bool,
    child_ids: Vec<ObjRef>,
}

impl Field {
    /// Returns the object reference of the field dictionary, or `None` if stored directly.
    #[must_use]
    pub const fn id(&self) -> Option<ObjRef> {
        self.id
    }

    /// Returns the parent field's object reference, or `None` for root fields.
    #[must_use]
    pub const fn parent(&self) -> Option<ObjRef> {
        self.parent
    }

    /// Returns the partial field name (`/T`).
    #[must_use]
    pub fn partial_name(&self) -> &str {
        &self.partial_name
    }

    /// Returns the fully qualified dot-separated field name.
    #[must_use]
    pub fn full_name(&self) -> &str {
        &self.full_name
    }

    /// Returns the alternate user-facing name / tooltip (`/TU`).
    #[must_use]
    pub fn alternate_name(&self) -> Option<String> {
        read::text(&self.file, &self.dict, "TU")
    }

    /// Returns the mapping name used for export (`/TM`).
    #[must_use]
    pub fn mapping_name(&self) -> Option<String> {
        read::text(&self.file, &self.dict, "TM")
    }

    /// Returns the field's raw dictionary.
    #[must_use]
    pub const fn dict(&self) -> &Dict {
        &self.dict
    }

    /// Returns whether this is a terminal (value-bearing) field rather than a pure grouping node.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        self.is_terminal
    }

    /// Returns the object references of child fields for a non-terminal group node.
    #[must_use]
    pub fn child_ids(&self) -> &[ObjRef] {
        &self.child_ids
    }

    /// Returns the resolved field type, or `None` for a group node without an `/FT`.
    #[must_use]
    pub fn kind(&self) -> Option<FieldKind> {
        let ft = self.inherited.ft.as_ref()?;
        FieldKind::from_pdf(ft, self.flags())
    }

    /// Returns the resolved field flags (`/Ff`).
    #[must_use]
    pub fn flags(&self) -> FieldFlags {
        self.inherited.flags.unwrap_or(FieldFlags::NONE)
    }

    /// Returns whether the field is read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.flags().contains(FieldFlags::READ_ONLY)
    }

    /// Returns whether a value is required before submission.
    #[must_use]
    pub fn is_required(&self) -> bool {
        self.flags().contains(FieldFlags::REQUIRED)
    }

    /// Returns whether the field is omitted on submission.
    #[must_use]
    pub fn is_no_export(&self) -> bool {
        self.flags().contains(FieldFlags::NO_EXPORT)
    }

    /// Returns whether a text field allows multiple lines.
    #[must_use]
    pub fn is_multiline(&self) -> bool {
        self.flags().contains(FieldFlags::MULTILINE)
    }

    /// Returns whether a text field masks characters as a password.
    #[must_use]
    pub fn is_password(&self) -> bool {
        self.flags().contains(FieldFlags::PASSWORD)
    }

    /// Returns whether a text field divides its width into equal character cells.
    #[must_use]
    pub fn is_comb(&self) -> bool {
        let flags = self.flags();
        flags.contains(FieldFlags::COMB)
            && self.max_len().is_some_and(|len| len > 0)
            && !flags.contains(FieldFlags::MULTILINE)
            && !flags.contains(FieldFlags::PASSWORD)
            && !flags.contains(FieldFlags::FILE_SELECT)
    }

    /// Returns whether a text field represents a file path.
    #[must_use]
    pub fn is_file_select(&self) -> bool {
        self.flags().contains(FieldFlags::FILE_SELECT)
    }

    /// Returns whether a text field holds rich text.
    #[must_use]
    pub fn is_rich_text(&self) -> bool {
        self.kind() == Some(FieldKind::Text) && self.flags().contains(FieldFlags::RICH_TEXT)
    }

    /// Returns whether a combo box accepts typed values outside its option list.
    #[must_use]
    pub fn is_editable(&self) -> bool {
        self.kind() == Some(FieldKind::ComboBox) && self.flags().contains(FieldFlags::EDIT)
    }

    /// Returns whether a list box allows selecting more than one item.
    #[must_use]
    pub fn is_multi_select(&self) -> bool {
        self.kind() == Some(FieldKind::ListBox) && self.flags().contains(FieldFlags::MULTI_SELECT)
    }

    /// Returns whether choice options should be kept sorted alphabetically.
    #[must_use]
    pub fn is_sorted(&self) -> bool {
        self.flags().contains(FieldFlags::SORT)
    }

    /// Returns whether a choice change commits immediately upon selection.
    #[must_use]
    pub fn commits_on_change(&self) -> bool {
        self.flags().contains(FieldFlags::COMMIT_ON_CHANGE)
    }

    /// Returns whether a radio group prevents deselecting all buttons.
    #[must_use]
    pub fn no_toggle_to_off(&self) -> bool {
        self.flags().contains(FieldFlags::NO_TOGGLE_TO_OFF)
    }

    /// Returns whether radio buttons sharing the same on-state toggle in unison.
    #[must_use]
    pub fn radios_in_unison(&self) -> bool {
        self.kind() == Some(FieldKind::RadioGroup)
            && self.flags().contains(FieldFlags::RADIOS_IN_UNISON)
    }

    /// Returns the maximum character count (`/MaxLen`) for a text field.
    #[must_use]
    pub const fn max_len(&self) -> Option<usize> {
        self.inherited.max_len
    }

    /// Returns the top visible option index (`/TI`) for a list box.
    #[must_use]
    pub fn top_index(&self) -> usize {
        self.inherited.ti.unwrap_or(0)
    }

    /// Returns the current field value (`/V`).
    #[must_use]
    pub fn value(&self) -> FieldValue {
        self.read_value(self.inherited.value.as_ref())
    }

    /// Returns the default field value (`/DV`).
    #[must_use]
    pub fn default_value(&self) -> FieldValue {
        self.read_value(self.inherited.default_value.as_ref())
    }

    fn read_value(&self, object: Option<&Object>) -> FieldValue {
        let kind = self.kind();
        let Some(object) = object else {
            if matches!(kind, Some(FieldKind::CheckBox | FieldKind::RadioGroup)) {
                // Fall back to widget /AS if /V is missing.
                if let Some(state) = self
                    .widgets
                    .iter()
                    .find_map(Widget::appearance_state)
                    .filter(|s| s != "Off")
                {
                    return FieldValue::Button(state);
                }
                return FieldValue::Button("Off".to_owned());
            }
            return FieldValue::None;
        };
        let resolved = self.file.resolve(object);
        match kind {
            Some(FieldKind::PushButton | FieldKind::Signature) => FieldValue::None,
            Some(FieldKind::CheckBox | FieldKind::RadioGroup) => match resolved {
                Object::Name(name) => FieldValue::Button(name.to_text().into_owned()),
                Object::String(text) => FieldValue::Button(text.to_text()),
                Object::Null => FieldValue::Button("Off".to_owned()),
                _ => FieldValue::Button("Off".to_owned()),
            },
            Some(FieldKind::ListBox) => match resolved {
                Object::Array(items) => {
                    let values: Vec<String> = items
                        .iter()
                        .take(MAX_OPTIONS)
                        .filter_map(|item| read::text_of(&self.file, item))
                        .collect();
                    if values.is_empty() {
                        FieldValue::None
                    } else if self.is_multi_select() || values.len() > 1 {
                        FieldValue::Choices(values)
                    } else {
                        FieldValue::Text(values.into_iter().next().unwrap_or_default())
                    }
                }
                other => match read::text_of(&self.file, &other) {
                    Some(text) => FieldValue::Text(text),
                    None => FieldValue::None,
                },
            },
            _ => match read::text_of(&self.file, &resolved) {
                Some(text) => FieldValue::Text(text),
                None => FieldValue::None,
            },
        }
    }

    /// Returns whether a check box or radio group currently has a non-`"Off"` state selected.
    #[must_use]
    pub fn is_checked(&self) -> bool {
        match self.value() {
            FieldValue::Button(state) => !state.is_empty() && state != "Off",
            _ => false,
        }
    }

    /// Returns whether a signature field already holds a signature dictionary.
    #[must_use]
    pub fn is_signed(&self) -> bool {
        if self.kind() != Some(FieldKind::Signature) {
            return false;
        }
        self.inherited.value.as_ref().is_some_and(|v| {
            let resolved = self.file.resolve(v);
            resolved
                .as_dict()
                .is_some_and(|d| d.is_type("Sig") || d.contains_key("Contents"))
        })
    }

    /// Returns the raw rich-text value (`/RV`) of a rich-text field.
    #[must_use]
    pub fn rich_value(&self) -> Option<&str> {
        self.inherited.rv.as_deref()
    }

    /// Returns the parsed [`RichText`] of a rich-text field, styled with its `/DA` and `/DS`.
    #[must_use]
    pub fn rich_text(&self) -> Option<RichText> {
        let rv = self.rich_value()?;
        Some(RichText::parse(rv, &self.default_style().0))
    }

    /// Returns the choice options (`/Opt`) for a combo box or list box.
    #[must_use]
    pub fn options(&self) -> Vec<ChoiceOption> {
        let Some(opt) = &self.inherited.opt else {
            return Vec::new();
        };
        let resolved = self.file.resolve(opt);
        let Some(items) = resolved.as_array() else {
            return Vec::new();
        };
        items
            .iter()
            .take(MAX_OPTIONS)
            .filter_map(|item| match self.file.resolve(item) {
                Object::Array(pair) => {
                    let export = read::text_of(&self.file, pair.first()?)?;
                    let label = pair
                        .get(1)
                        .and_then(|obj| read::text_of(&self.file, obj))
                        .unwrap_or_else(|| export.clone());
                    Some(ChoiceOption { export, label })
                }
                other => {
                    let text = read::text_of(&self.file, &other)?;
                    Some(ChoiceOption::new(text))
                }
            })
            .collect()
    }

    /// Returns the button export values for a check box or radio group.
    ///
    /// Uses `/Opt` when present, otherwise each widget's non-`"Off"` appearance state.
    #[must_use]
    pub fn export_values(&self) -> Vec<String> {
        let opt_values: Vec<String> = self
            .inherited
            .opt
            .as_ref()
            .and_then(|opt| {
                let resolved = self.file.resolve(opt);
                let items = resolved.as_array()?;
                Some(
                    items
                        .iter()
                        .take(MAX_OPTIONS)
                        .filter_map(|item| read::text_of(&self.file, item))
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default();
        if !opt_values.is_empty() {
            return opt_values;
        }
        self.widgets.iter().map(Widget::on_state).collect()
    }

    /// Returns the 0-based selected option indices for a combo box or list box.
    #[must_use]
    pub fn selected_indices(&self) -> Vec<usize> {
        let options = self.options();
        if let Some(indices) = &self.inherited.indices {
            let valid: Vec<usize> = indices
                .iter()
                .copied()
                .filter(|&i| i < options.len())
                .collect();
            if !valid.is_empty() {
                return valid;
            }
        }
        match self.value() {
            FieldValue::Text(text) => options
                .iter()
                .position(|opt| opt.export == text || opt.label == text)
                .into_iter()
                .collect(),
            FieldValue::Choices(selected) => options
                .iter()
                .enumerate()
                .filter(|(_, opt)| {
                    selected
                        .iter()
                        .any(|value| value == &opt.export || value == &opt.label)
                })
                .map(|(index, _)| index)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Returns the resolved default appearance (`/DA`), falling back to `/AcroForm /DA`.
    #[must_use]
    pub fn default_appearance(&self) -> DefaultAppearance {
        if let Some(da) = &self.inherited.da {
            return DefaultAppearance::parse(da.as_bytes());
        }
        acroform_default_appearance(&self.file)
    }

    /// Returns the resolved default rich style (`/DA` + `/DS`) and optional paragraph alignment.
    #[must_use]
    pub(super) fn default_style(&self) -> (RichStyle, Option<TextAlign>) {
        let appearance = self.default_appearance();
        let mut style = RichStyle {
            family: match appearance.font.as_str() {
                "Helv" | "HeBo" => "Helvetica".to_owned(),
                "TiRo" => "Times".to_owned(),
                "Cour" => "Courier".to_owned(),
                other => other.to_owned(),
            },
            size: if appearance.size > 0.0 {
                appearance.size
            } else {
                12.0
            },
            color: appearance.color,
            ..RichStyle::default()
        };
        let mut block = Block::default();
        if let Some(ds) = &self.inherited.ds {
            style.apply(ds, &mut block);
        }
        (style, block.align)
    }

    /// Returns the text alignment (`/Q`), falling back to `/AcroForm /Q`.
    #[must_use]
    pub fn align(&self) -> TextAlign {
        self.inherited
            .quadding
            .unwrap_or_else(|| acroform_default_align(&self.file))
    }

    /// Returns the widget annotations of this field.
    #[must_use]
    pub fn widgets(&self) -> &[Widget] {
        &self.widgets
    }

    /// Returns the display label for the currently selected value of a combo box.
    #[must_use]
    pub(super) fn display_value(&self) -> String {
        match self.kind() {
            Some(FieldKind::ComboBox) => {
                let options = self.options();
                if let Some(index) = self.selected_indices().first().copied()
                    && let Some(option) = options.get(index)
                {
                    return option.label.clone();
                }
                self.value().to_plain_string()
            }
            Some(FieldKind::Text) => {
                let raw = self.value().to_plain_string();
                if self.is_password() {
                    "*".repeat(raw.chars().count())
                } else {
                    raw
                }
            }
            _ => self.value().to_plain_string(),
        }
    }
}

/// Precomputed lookup tables for O(1) field and widget queries on [`Form`].
#[derive(Debug)]
struct FormIndex {
    nodes: Vec<Field>,
    by_name: HashMap<String, usize>,
    by_id: HashMap<ObjRef, usize>,
    by_widget: HashMap<ObjRef, (usize, usize)>,
    widget_pages: HashMap<ObjRef, usize>,
}

/// Read-only view of a PDF document's interactive form (`/AcroForm`, ISO 32000-2, 12.7).
#[derive(Debug, Clone)]
pub struct Form {
    file: File,
    index: Arc<FormIndex>,
}

impl Form {
    /// Opens a form view over `file`, precomputing field-name and widget-page indexes.
    #[must_use]
    pub fn new(file: &File) -> Self {
        let index = Arc::new(build_form_index(file));
        Self {
            file: file.clone(),
            index,
        }
    }

    /// Returns the underlying file snapshot.
    #[must_use]
    pub const fn file(&self) -> &File {
        &self.file
    }

    /// Returns whether the catalog contains an `/AcroForm` dictionary.
    #[must_use]
    pub fn has_form(&self) -> bool {
        self.file
            .get(&self.file.root(), "AcroForm")
            .as_dict()
            .is_some()
    }

    /// Returns the `/AcroForm` dictionary, or an empty dictionary if absent.
    #[must_use]
    pub fn dict(&self) -> Dict {
        let form = self.file.get(&self.file.root(), "AcroForm");
        form.as_dict().cloned().unwrap_or_default()
    }

    /// Returns whether `/NeedAppearances` is set to `true`.
    #[must_use]
    pub fn need_appearances(&self) -> bool {
        form_need_appearances(&self.file)
    }

    /// Returns the document-level signature flags (`/SigFlags`).
    #[must_use]
    pub fn signature_flags(&self) -> SignatureFlags {
        SignatureFlags::read(&self.file.get(&self.dict(), "SigFlags"))
    }

    /// Returns the form-wide default appearance (`/AcroForm /DA`).
    #[must_use]
    pub fn default_appearance(&self) -> DefaultAppearance {
        acroform_default_appearance(&self.file)
    }

    /// Returns the form-wide default text alignment (`/AcroForm /Q`).
    #[must_use]
    pub fn default_align(&self) -> TextAlign {
        acroform_default_align(&self.file)
    }

    /// Returns the form-wide default resources (`/AcroForm /DR`).
    #[must_use]
    pub fn default_resources(&self) -> Dict {
        form_resources(&self.file)
    }

    /// Returns the calculation order (`/AcroForm /CO`) as field object references.
    #[must_use]
    pub fn calculation_order(&self) -> Vec<ObjRef> {
        let dict = self.dict();
        let list = self.file.get(&dict, "CO");
        list.as_array()
            .unwrap_or_default()
            .iter()
            .take(MAX_FIELDS)
            .filter_map(Object::as_reference)
            .collect()
    }

    /// Returns whether this document carries an XFA form (`/AcroForm /XFA`).
    #[must_use]
    pub fn has_xfa(&self) -> bool {
        let dict = self.dict();
        !self.file.get(&dict, "XFA").is_null()
    }

    /// Reads the XFA packets from `/AcroForm /XFA` as XML text.
    ///
    /// Supports both a single XFA stream and the array of `(name, stream)` pairs defined by the
    /// XFA specification.
    #[must_use]
    pub fn xfa_packets(&self) -> Vec<XfaPacket> {
        let dict = self.dict();
        match self.file.get(&dict, "XFA") {
            Object::Stream(stream) => {
                let bytes = self.file.stream_bytes(&stream).data;
                vec![XfaPacket {
                    name: "xdp".to_owned(),
                    xml: decode_xml_bytes(&bytes),
                }]
            }
            Object::Array(items) => {
                let mut packets = Vec::new();
                for pair in items.as_chunks::<2>().0.iter().take(MAX_XFA_PACKETS) {
                    let Some(name) = read::text_of(&self.file, &pair[0]) else {
                        continue;
                    };
                    let Object::Stream(stream) = self.file.resolve(&pair[1]) else {
                        continue;
                    };
                    let bytes = self.file.stream_bytes(&stream).data;
                    packets.push(XfaPacket {
                        name,
                        xml: decode_xml_bytes(&bytes),
                    });
                }
                packets
            }
            _ => Vec::new(),
        }
    }

    /// Returns the concatenated XFA XML document if `/AcroForm /XFA` is present.
    #[must_use]
    pub fn xfa_xml(&self) -> Option<String> {
        let packets = self.xfa_packets();
        if packets.is_empty() {
            return None;
        }
        let mut combined = String::new();
        for packet in packets {
            combined.push_str(&packet.xml);
        }
        Some(combined)
    }

    /// Parses the XFA XML data into a read-only XML tree, if an XFA form is present.
    #[must_use]
    pub fn xfa_document(&self) -> Option<XmlDocument> {
        let xml = self.xfa_xml()?;
        Some(XmlDocument::parse_lenient(xml.as_bytes()))
    }

    /// Lists all terminal form fields in document order.
    #[must_use]
    pub fn fields(&self) -> Vec<Field> {
        self.index
            .nodes
            .iter()
            .filter(|field| field.is_terminal)
            .cloned()
            .collect()
    }

    /// Lists all nodes in the field tree (both non-terminal groups and terminal fields).
    #[must_use]
    pub fn nodes(&self) -> Vec<Field> {
        self.index.nodes.clone()
    }

    /// Finds a field or group node by its fully qualified dot-separated name in O(1) time.
    #[must_use]
    pub fn find(&self, full_name: &str) -> Option<Field> {
        self.index
            .by_name
            .get(full_name)
            .and_then(|&idx| self.index.nodes.get(idx))
            .cloned()
    }

    /// Finds a field or group node by its object reference (or any of its widgets' references)
    /// in O(1) time.
    #[must_use]
    pub fn find_by_id(&self, id: ObjRef) -> Option<Field> {
        self.index
            .by_id
            .get(&id)
            .and_then(|&idx| self.index.nodes.get(idx))
            .cloned()
    }

    /// Finds the terminal field owning `widget_id`, along with the widget's index within that
    /// field, in O(1) time.
    #[must_use]
    pub fn find_by_widget(&self, widget_id: ObjRef) -> Option<(Field, usize)> {
        self.index
            .by_widget
            .get(&widget_id)
            .and_then(|&(node_idx, widget_idx)| {
                Some((self.index.nodes.get(node_idx)?.clone(), widget_idx))
            })
    }

    /// Returns the 0-based page index of `widget_id` in O(1) time, if known.
    #[must_use]
    pub fn widget_page(&self, widget_id: ObjRef) -> Option<usize> {
        self.index.widget_pages.get(&widget_id).copied()
    }

    /// Returns all terminal fields whose full name equals `prefix` or starts with `"{prefix}."`.
    #[must_use]
    pub fn fields_with_prefix(&self, prefix: &str) -> Vec<Field> {
        let dotted = format!("{prefix}.");
        self.index
            .nodes
            .iter()
            .filter(|field| {
                field.is_terminal
                    && (field.full_name == prefix || field.full_name.starts_with(&dotted))
            })
            .cloned()
            .collect()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive field tree traversal state"
)]
fn walk_node(
    file: &File,
    object: &Object,
    parent: Option<ObjRef>,
    prefix: &str,
    above: &Inherited,
    depth: usize,
    annot_pages: &HashMap<ObjRef, usize>,
    page_ids: &HashMap<ObjRef, usize>,
    visited: &mut HashSet<u32>,
    out: &mut Vec<Field>,
) {
    if depth > MAX_TREE_DEPTH || out.len() >= MAX_FIELDS {
        return;
    }
    let id = object.as_reference();
    if let Some(id) = id
        && !visited.insert(id.number)
    {
        return;
    }
    let resolved = file.resolve(object);
    let Some(dict) = resolved.as_dict() else {
        return;
    };
    let partial_name = read::text(file, dict, "T").unwrap_or_default();
    let full_name = if prefix.is_empty() {
        partial_name.clone()
    } else if partial_name.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}.{partial_name}")
    };
    let inherited = above.merge(file, dict);
    let kids_obj = file.get(dict, "Kids");
    let kids = kids_obj.as_array().unwrap_or_default();
    let mut child_fields = Vec::new();
    let mut widget_objs = Vec::new();
    for kid in kids.iter().take(MAX_FIELDS) {
        let kid_resolved = file.resolve(kid);
        let Some(kid_dict) = kid_resolved.as_dict() else {
            continue;
        };
        // A kid with its own /T or nested /Kids is a child field rather than a pure widget.
        if kid_dict.contains_key("T") || kid_dict.contains_key("Kids") {
            child_fields.push(kid.clone());
        } else {
            widget_objs.push((kid.as_reference(), kid_dict.clone()));
        }
    }
    let is_terminal = child_fields.is_empty();
    let opt_hints: Vec<String> = inherited
        .opt
        .as_ref()
        .and_then(|opt| {
            let resolved = file.resolve(opt);
            Some(
                resolved
                    .as_array()?
                    .iter()
                    .take(MAX_OPTIONS)
                    .filter_map(|item| read::text_of(file, item))
                    .collect(),
            )
        })
        .unwrap_or_default();
    let mut widgets = Vec::new();
    if is_terminal {
        if !widget_objs.is_empty() {
            for (index, (wid, wdict)) in widget_objs.into_iter().enumerate() {
                let page = resolve_widget_page(wid, &wdict, annot_pages, page_ids);
                widgets.push(Widget {
                    file: file.clone(),
                    id: wid,
                    page,
                    dict: wdict,
                    on_state_hint: opt_hints.get(index).cloned(),
                });
            }
        } else if dict.contains_key("Rect")
            || read::name(file, dict, "Subtype").is_some_and(|s| s == "Widget")
        {
            let page = resolve_widget_page(id, dict, annot_pages, page_ids);
            widgets.push(Widget {
                file: file.clone(),
                id,
                page,
                dict: dict.clone(),
                on_state_hint: opt_hints.first().cloned(),
            });
        }
    }
    let child_ids: Vec<ObjRef> = child_fields
        .iter()
        .filter_map(Object::as_reference)
        .collect();
    out.push(Field {
        file: file.clone(),
        id,
        parent,
        partial_name,
        full_name: full_name.clone(),
        dict: dict.clone(),
        inherited: inherited.clone(),
        widgets,
        is_terminal,
        child_ids,
    });
    for child in &child_fields {
        walk_node(
            file,
            child,
            id,
            &full_name,
            &inherited,
            depth + 1,
            annot_pages,
            page_ids,
            visited,
            out,
        );
    }
}

fn build_form_index(file: &File) -> FormIndex {
    let acro = file.get(&file.root(), "AcroForm");
    let Some(acro_dict) = acro.as_dict() else {
        return FormIndex {
            nodes: Vec::new(),
            by_name: HashMap::new(),
            by_id: HashMap::new(),
            by_widget: HashMap::new(),
            widget_pages: HashMap::new(),
        };
    };
    let roots_obj = file.get(acro_dict, "Fields");
    let roots = roots_obj.as_array().unwrap_or_default();
    if roots.is_empty() {
        return FormIndex {
            nodes: Vec::new(),
            by_name: HashMap::new(),
            by_id: HashMap::new(),
            by_widget: HashMap::new(),
            widget_pages: HashMap::new(),
        };
    }

    let (mut widget_pages, page_ids) = scan_page_annots(file);
    let mut nodes = Vec::new();
    let mut visited = HashSet::new();
    for root in roots.iter().take(MAX_FIELDS) {
        walk_node(
            file,
            root,
            None,
            "",
            &Inherited::default(),
            0,
            &widget_pages,
            &page_ids,
            &mut visited,
            &mut nodes,
        );
    }

    let mut by_name = HashMap::with_capacity(nodes.len());
    let mut by_id = HashMap::with_capacity(nodes.len());
    let mut by_widget = HashMap::with_capacity(nodes.len());
    for (node_idx, node) in nodes.iter().enumerate() {
        by_name.entry(node.full_name.clone()).or_insert(node_idx);
        if let Some(fid) = node.id {
            by_id.entry(fid).or_insert(node_idx);
        }
        for (widget_idx, widget) in node.widgets.iter().enumerate() {
            if let Some(wid) = widget.id {
                by_id.entry(wid).or_insert(node_idx);
                if node.is_terminal {
                    by_widget.entry(wid).or_insert((node_idx, widget_idx));
                }
                if let Some(page) = widget.page {
                    widget_pages.entry(wid).or_insert(page);
                }
            }
        }
    }

    FormIndex {
        nodes,
        by_name,
        by_id,
        by_widget,
        widget_pages,
    }
}

pub(super) fn form_need_appearances(file: &File) -> bool {
    let form = file.get(&file.root(), "AcroForm");
    form.as_dict()
        .is_some_and(|dict| read::bool(file, dict, "NeedAppearances") == Some(true))
}

fn acroform_default_appearance(file: &File) -> DefaultAppearance {
    let form = file.get(&file.root(), "AcroForm");
    form.as_dict()
        .and_then(|dict| read::text(file, dict, "DA"))
        .map_or_else(DefaultAppearance::default, |da| {
            DefaultAppearance::parse(da.as_bytes())
        })
}

fn acroform_default_align(file: &File) -> TextAlign {
    let form = file.get(&file.root(), "AcroForm");
    form.as_dict().map_or(TextAlign::Left, |dict| {
        TextAlign::from_quadding(&file.get(dict, "Q"))
    })
}

/// Returns the form-wide default resources dictionary (`/AcroForm /DR`), or an empty one.
pub(in crate::interactive) fn form_resources(file: &File) -> Dict {
    let form = file.get(&file.root(), "AcroForm");
    let Some(form) = form.as_dict() else {
        return Dict::new();
    };
    read::dict(file, form, "DR")
}

/// Maps annotation `ObjRef`s and page `ObjRef`s to their 0-based page index in a single pass.
fn scan_page_annots(file: &File) -> (HashMap<ObjRef, usize>, HashMap<ObjRef, usize>) {
    let mut annot_pages = HashMap::new();
    let mut page_ids = HashMap::new();
    for page_index in 0..file.page_count() {
        let Ok(page) = file.page(page_index) else {
            continue;
        };
        if let Some(pid) = page.id() {
            page_ids.entry(pid).or_insert(page_index);
        }
        let annots = file.get(page.dict(), "Annots");
        for item in annots
            .as_array()
            .unwrap_or_default()
            .iter()
            .take(MAX_FIELDS)
        {
            if let Some(id) = item.as_reference() {
                annot_pages.entry(id).or_insert(page_index);
            }
        }
    }
    (annot_pages, page_ids)
}

fn resolve_widget_page(
    id: Option<ObjRef>,
    dict: &Dict,
    annot_pages: &HashMap<ObjRef, usize>,
    page_ids: &HashMap<ObjRef, usize>,
) -> Option<usize> {
    if let Some(id) = id
        && let Some(&page) = annot_pages.get(&id)
    {
        return Some(page);
    }
    let page_ref = read::reference(dict, "P")?;
    page_ids.get(&page_ref).copied()
}

/// Decodes raw XML stream bytes (UTF-8, UTF-16BE/LE, or `PDFDoc` fallback).
fn decode_xml_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) || bytes.starts_with(&[0xFF, 0xFE]) {
        return PdfString::new(bytes).to_text();
    }
    let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(stripped).into_owned()
}
