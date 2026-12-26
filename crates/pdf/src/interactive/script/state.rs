//! Interior state shared between the Rust form engine and registered `JavaScript` host objects.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rupdf_js::{Scope, ScriptError, Value};

use super::host::{ActionEffect, FormScriptHost};
use crate::interactive::appearance::Appearances;
use crate::interactive::error::InteractiveError;
use crate::interactive::form::{Form, draw_widget_with_display};
use crate::interactive::style::Color;
use crate::syntax::{Edit, File, ObjRef};

/// Maximum nested calculation passes to prevent infinite calculation loops.
pub(super) const MAX_CALC_DEPTH: usize = 16;

/// Shared mutable state manipulated by `JavaScript` `Doc`, `Field`, `Event`, and `Annot` objects.
pub(super) struct EngineState {
    pub(super) edit: Edit,
    pub(super) appearances: Appearances,
    pub(super) host: Rc<dyn FormScriptHost>,
    /// Formatted display text per field object number (set by `/AA /F` without mutating `/V`).
    pub(super) formatted: HashMap<u32, String>,
    /// Widgets/fields needing appearance regeneration once `delay` is false.
    pub(super) dirty_widgets: HashSet<u32>,
    pub(super) dirty_widget_refs: Vec<ObjRef>,
    /// Mirrors Acrobat `doc.calculate`.
    pub(super) calculate: bool,
    /// Mirrors Acrobat `doc.delay`.
    pub(super) delay: bool,
    /// Mirrors Acrobat `doc.dirty`.
    pub(super) dirty: bool,
    /// Mirrors Acrobat `doc.pageNum` (0-based).
    pub(super) current_page: usize,
    /// Current recursion depth of calculation cascades.
    pub(super) calc_depth: usize,
    /// Non-mutating effects accumulated during the current operation.
    pub(super) effects: Vec<ActionEffect>,
    /// Non-fatal script execution errors captured as warnings during event triggers.
    pub(super) warnings: Vec<String>,
    /// Whether a script requested `calculateNow()` or triggered recalculation.
    pub(super) pending_recalc: bool,
    /// Fields whose raw value was mutated directly by script (`field.value = ...`).
    pub(super) script_changed_fields: Vec<ObjRef>,
}

impl EngineState {
    pub(super) fn new(file: &File, appearances: Appearances, host: Rc<dyn FormScriptHost>) -> Self {
        Self {
            edit: Edit::new(file),
            appearances,
            host,
            formatted: HashMap::new(),
            dirty_widgets: HashSet::new(),
            dirty_widget_refs: Vec::new(),
            calculate: true,
            delay: false,
            dirty: false,
            current_page: 0,
            calc_depth: 0,
            effects: Vec::new(),
            warnings: Vec::new(),
            pending_recalc: false,
            script_changed_fields: Vec::new(),
        }
    }

    pub(super) fn file(&self) -> &File {
        self.edit.file()
    }

    /// Marks all widgets of `field_id` as needing an appearance rebuild.
    pub(super) fn mark_field_dirty(&mut self, field_id: ObjRef) {
        let form = Form::new(self.edit.file());
        if let Some(field) = form.find_by_id(field_id) {
            for widget in field.widgets() {
                if let Some(wid) = widget.id()
                    && self.dirty_widgets.insert(wid.number)
                {
                    self.dirty_widget_refs.push(wid);
                }
            }
        } else if self.dirty_widgets.insert(field_id.number) {
            self.dirty_widget_refs.push(field_id);
        }
    }

    /// Rebuilds all queued dirty widget appearances unless `self.delay` is enabled.
    pub(super) fn flush_appearances(&mut self) -> Result<(), InteractiveError> {
        if self.delay || self.dirty_widget_refs.is_empty() {
            return Ok(());
        }
        let refs = std::mem::take(&mut self.dirty_widget_refs);
        self.dirty_widgets.clear();
        for wid in refs {
            let formatted = Form::new(self.edit.file())
                .find_by_widget(wid)
                .and_then(|(field, _)| field.id())
                .and_then(|fid| self.formatted.get(&fid.number).cloned());
            draw_widget_with_display(
                &mut self.appearances,
                &mut self.edit,
                wid,
                formatted.as_deref(),
            )?;
        }
        Ok(())
    }

    /// Embeds any pending subset fonts into `self.edit`.
    pub(super) fn finish_fonts(&mut self) -> Result<(), InteractiveError> {
        self.flush_appearances()?;
        self.appearances.finish(&mut self.edit)
    }

    pub(super) fn take_effects(&mut self) -> Vec<ActionEffect> {
        std::mem::take(&mut self.effects)
    }

    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }
}

/// Backing data for Acrobat's global `event` object.
#[derive(Debug, Clone)]
pub(super) struct EventData {
    pub(super) name: String,
    pub(super) kind: String,
    pub(super) value: Value,
    pub(super) change: String,
    pub(super) change_ex: String,
    pub(super) commit_key: i32,
    pub(super) field_full: bool,
    pub(super) key_down: bool,
    pub(super) modifier: bool,
    pub(super) shift: bool,
    pub(super) rc: bool,
    pub(super) sel_start: i32,
    pub(super) sel_end: i32,
    pub(super) will_commit: bool,
    pub(super) target_field: Option<String>,
    pub(super) source_field: Option<String>,
    pub(super) target_name: String,
}

impl EventData {
    pub(super) fn new(kind: &str, name: &str) -> Self {
        Self {
            name: name.to_owned(),
            kind: kind.to_owned(),
            value: Value::String(String::new()),
            change: String::new(),
            change_ex: String::new(),
            commit_key: 0,
            field_full: false,
            key_down: false,
            modifier: false,
            shift: false,
            rc: true,
            sel_start: -1,
            sel_end: -1,
            will_commit: false,
            target_field: None,
            source_field: None,
            target_name: String::new(),
        }
    }
}

/// Rust host object behind the global `Doc` object (`this`).
#[derive(Clone)]
pub(super) struct JsDoc {
    pub(super) state: Rc<RefCell<EngineState>>,
}

/// Rust host object behind an Acrobat `Field` object.
#[derive(Clone)]
pub(super) struct JsField {
    pub(super) state: Rc<RefCell<EngineState>>,
    /// Fully qualified field name (or prefix for a group).
    pub(super) name: String,
    /// Optional per-field appearance delay flag.
    pub(super) delay: Rc<RefCell<bool>>,
}

/// Rust host object behind the global `event` object.
#[derive(Clone)]
pub(super) struct JsEvent {
    pub(super) state: Rc<RefCell<EngineState>>,
    pub(super) data: Rc<RefCell<EventData>>,
}

/// Rust host object behind an Acrobat `Annot` object.
#[derive(Clone)]
pub(super) struct JsAnnot {
    pub(super) state: Rc<RefCell<EngineState>>,
    pub(super) page: usize,
    pub(super) id: ObjRef,
}

/// Converts an interactive [`Color`] into an Acrobat `JavaScript` color array.
pub(super) fn color_to_js(color: Color) -> Value {
    match color {
        Color::Transparent => Value::Array(vec![Value::from("T")]),
        Color::Gray(g) => Value::Array(vec![Value::from("G"), Value::Number(f64::from(g))]),
        Color::Rgb([r, g, b]) => Value::Array(vec![
            Value::from("RGB"),
            Value::Number(f64::from(r)),
            Value::Number(f64::from(g)),
            Value::Number(f64::from(b)),
        ]),
        Color::Cmyk([c, m, y, k]) => Value::Array(vec![
            Value::from("CMYK"),
            Value::Number(f64::from(c)),
            Value::Number(f64::from(m)),
            Value::Number(f64::from(y)),
            Value::Number(f64::from(k)),
        ]),
    }
}

/// Parses an Acrobat `JavaScript` color array (`["T"]`, `["G", g]`, `["RGB", r, g, b]`,
/// `["CMYK", c, m, y, k]`) into a [`Color`].
pub(super) fn color_from_js(scope: &mut Scope<'_>, value: &Value) -> Result<Color, ScriptError> {
    let Value::Array(items) = value else {
        return Err(ScriptError::type_error("expected a color array"));
    };
    let space = match items.first() {
        Some(v) => scope.to_text(v)?,
        None => return Ok(Color::Transparent),
    };
    let mut parts = Vec::with_capacity(items.len().saturating_sub(1));
    for item in items.iter().skip(1).take(4) {
        let n = scope.to_number(item)?;
        parts.push((n as f32).clamp(0.0, 1.0));
    }
    Ok(match (space.as_str(), parts.as_slice()) {
        ("T", _) => Color::Transparent,
        ("G", &[g, ..]) => Color::Gray(g),
        ("RGB", &[r, g, b, ..]) => Color::Rgb([r, g, b]),
        ("CMYK", &[c, m, y, k, ..]) => Color::Cmyk([c, m, y, k]),
        _ => Color::BLACK,
    })
}

/// Converts a PDF string value into an Acrobat `field.value` (numbers become JS numbers when
/// lossless, matching Acrobat's `event.value` / `field.value` semantics, except leading-zero
/// strings like zip codes stay strings!).
pub(super) fn text_to_js_value(text: &str) -> Value {
    if text.is_empty() {
        return Value::String(String::new());
    }
    let trimmed = text.trim();
    // Preserve strings with leading zeros (e.g. "01234"), plus signs, or whitespace.
    let preserve_string = trimmed != text
        || trimmed.starts_with('+')
        || (trimmed.starts_with('0') && trimmed.len() > 1 && !trimmed.starts_with("0."));
    if !preserve_string
        && let Ok(num) = trimmed.parse::<f64>()
        && num.is_finite()
    {
        return Value::Number(num);
    }
    Value::String(text.to_owned())
}

/// Converts a `JavaScript` value back into a plain string (`null`/`undefined` become `""`).
pub(super) fn js_value_to_string(
    scope: &mut Scope<'_>,
    value: &Value,
) -> Result<String, ScriptError> {
    if value.is_nullish() {
        Ok(String::new())
    } else {
        scope.to_text(value)
    }
}
