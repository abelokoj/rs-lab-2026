//! PDF form scripting through `rupdf-js`: Acrobat `Doc`, `Field`, `Event`, `Annot`, `app`,
//! `util`, `color`, `console`, and `AF*` functions with Keystroke -> Validate -> Calculate ->
//! Format event ordering and document/page/annotation actions (ISO 32000-2, 12.6.3 and 12.6.4.16).

mod host;
mod objects;
mod state;

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use rupdf_core::number::format_real;
use rupdf_font::FontLibrary;
use rupdf_font::cmap::NoCMaps;
use rupdf_js::{Runtime, ScriptError, Value};

use crate::PdfDocument;
use crate::content::Action;
use crate::interactive::annotation::annotations;
use crate::interactive::appearance::Appearances;
use crate::interactive::error::InteractiveError;
use crate::interactive::form::{
    Field, FieldKind, FieldValue, Form, FormEdit, ResetScope, SubmitFlags, SubmitOptions,
    WritePolicy, draw_widget_with_display, submit_data,
};
use crate::interactive::read;
use crate::interactive::style::AnnotationFlags;
use crate::resource::LoaderOptions;
use crate::syntax::{Dict, Edit, File, FileSpec, ObjRef, Object, read_name_tree};

pub use host::{
    ActionEffect, FormScriptHost, MailRequest, PrintRequest, RefusingFormHost, ScriptConfig,
    ScriptMode, SubmitRequest,
};

use host::HostBridge;
use objects::{
    annot_class, doc_class, event_class, extend_app, field_class, field_value_to_js,
    js_to_field_value,
};
use state::{EngineState, EventData, JsDoc, JsEvent, MAX_CALC_DEPTH, text_to_js_value};

/// Maximum actions executed in one `/Next` chain.
const MAX_ACTION_CHAIN: usize = 256;

/// Document-level additional-action triggers (`/Root /AA`, ISO 32000-2, table 200).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DocActionKind {
    /// Before closing the document (`/WC`).
    WillClose,
    /// Before saving the document (`/WS`).
    WillSave,
    /// After saving the document (`/DS`).
    DidSave,
    /// Before printing the document (`/WP`).
    WillPrint,
    /// After printing the document (`/DP`).
    DidPrint,
}

impl DocActionKind {
    const fn pdf_key(self) -> &'static str {
        match self {
            Self::WillClose => "WC",
            Self::WillSave => "WS",
            Self::DidSave => "DS",
            Self::WillPrint => "WP",
            Self::DidPrint => "DP",
        }
    }

    const fn js_name(self) -> &'static str {
        match self {
            Self::WillClose => "WillClose",
            Self::WillSave => "WillSave",
            Self::DidSave => "DidSave",
            Self::WillPrint => "WillPrint",
            Self::DidPrint => "DidPrint",
        }
    }
}

/// Page-level additional-action triggers (`Page /AA`, ISO 32000-2, table 198).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageActionKind {
    /// When the page is opened (`/O`).
    Open,
    /// When the page is closed (`/C`).
    Close,
}

impl PageActionKind {
    const fn pdf_key(self) -> &'static str {
        match self {
            Self::Open => "O",
            Self::Close => "C",
        }
    }

    const fn widget_key(self) -> &'static str {
        match self {
            Self::Open => "PO",
            Self::Close => "PC",
        }
    }

    const fn js_name(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Close => "Close",
        }
    }
}

/// Annotation and widget additional-action triggers (`/AA`, ISO 32000-2, table 197).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotActionKind {
    /// Pointer enters the annotation area (`/E`).
    MouseEnter,
    /// Pointer leaves the annotation area (`/X`).
    MouseExit,
    /// Pointer button pressed inside the annotation (`/D`).
    MouseDown,
    /// Pointer button released inside the annotation (`/U`, plus primary `/A`).
    MouseUp,
    /// Annotation receives input focus (`/Fo`).
    Focus,
    /// Annotation loses input focus (`/Bl`).
    Blur,
    /// Page containing the annotation is opened (`/PO`).
    PageOpen,
    /// Page containing the annotation is closed (`/PC`).
    PageClose,
    /// Page containing the annotation becomes visible (`/PV`).
    PageVisible,
    /// Page containing the annotation becomes invisible (`/PI`).
    PageInvisible,
}

impl AnnotActionKind {
    const fn pdf_key(self) -> &'static str {
        match self {
            Self::MouseEnter => "E",
            Self::MouseExit => "X",
            Self::MouseDown => "D",
            Self::MouseUp => "U",
            Self::Focus => "Fo",
            Self::Blur => "Bl",
            Self::PageOpen => "PO",
            Self::PageClose => "PC",
            Self::PageVisible => "PV",
            Self::PageInvisible => "PI",
        }
    }

    const fn js_name(self) -> &'static str {
        match self {
            Self::MouseEnter => "Mouse Enter",
            Self::MouseExit => "Mouse Exit",
            Self::MouseDown => "Mouse Down",
            Self::MouseUp => "Mouse Up",
            Self::Focus => "Focus",
            Self::Blur => "Blur",
            Self::PageOpen => "Page Open",
            Self::PageClose => "Page Close",
            Self::PageVisible => "Page Visible",
            Self::PageInvisible => "Page Invisible",
        }
    }
}

/// Input to a field keystroke event (`/AA /K`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeystrokeInput {
    /// Current field text before this keystroke.
    pub current_value: String,
    /// Text being inserted or typed (empty on delete).
    pub change: String,
    /// Export value for choice-list selection keystrokes.
    pub change_ex: String,
    /// Selection start offset in UTF-16 code units (`-1` if none).
    pub sel_start: i32,
    /// Selection end offset in UTF-16 code units (`-1` if none).
    pub sel_end: i32,
    /// How the edit is being committed (`0` = typing, `1` = Enter, `2` = Tab, `3` = click).
    pub commit_key: i32,
    /// Whether this event originated from a keyboard press.
    pub key_down: bool,
    /// Whether Ctrl/Cmd was held.
    pub modifier: bool,
    /// Whether Shift was held.
    pub shift: bool,
    /// Whether the field is committing its final value.
    pub will_commit: bool,
}

/// Outcome of running a keystroke event (`/AA /K`).
#[derive(Debug, Clone, PartialEq)]
pub struct KeystrokeOutcome {
    /// Whether the keystroke was accepted (`event.rc`).
    pub accepted: bool,
    /// Resulting `event.value` (possibly rewritten by script).
    pub value: String,
    /// Resulting `event.change` (possibly rewritten by mask scripts such as `AFSpecial_KeystrokeEx`).
    pub change: String,
    /// Resulting selection start offset in UTF-16 code units.
    pub sel_start: i32,
    /// Resulting selection end offset in UTF-16 code units.
    pub sel_end: i32,
    /// Any viewer/document effects requested during the keystroke script.
    pub effects: Vec<ActionEffect>,
}

/// Outcome of committing a field value through the Keystroke -> Validate -> Calculate -> Format
/// pipeline.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitOutcome {
    /// `true` if keystroke and validation accepted the change; `false` if rejected.
    pub accepted: bool,
    /// Stored value of the field after commit (unchanged if rejected).
    pub value: FieldValue,
    /// Optional formatted display string produced by `/AA /F` (leaves `/V` intact).
    pub formatted: Option<String>,
    /// Full names of fields updated during the calculation pass.
    pub recalculated: Vec<String>,
    /// Any viewer/document effects requested by scripts during the commit pipeline.
    pub effects: Vec<ActionEffect>,
}

/// Stateful form script engine for one PDF document.
///
/// Scripts are disabled unless [`ScriptConfig::mode`] is [`ScriptMode::Enabled`]. All mutations
/// go through an internal [`Edit`] snapshot and are returned as a new [`File`] via [`Self::commit`]
/// or [`Self::snapshot`].
///
/// Because the underlying `JavaScript` engine is single-threaded, keep one `ScriptEngine` per
/// document on a dedicated thread with at least 8 MiB of stack.
pub struct ScriptEngine {
    config: ScriptConfig,
    state: Rc<RefCell<EngineState>>,
    runtime: Option<Runtime>,
}

impl fmt::Debug for ScriptEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptEngine")
            .field("mode", &self.config.mode)
            .field("has_runtime", &self.runtime.is_some())
            .finish_non_exhaustive()
    }
}

impl ScriptEngine {
    /// Creates a new form script engine over `file`.
    ///
    /// When `config.mode` is [`ScriptMode::Disabled`] (the default), no `JavaScript` runtime is
    /// started and scripts never execute.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::Script`] if `ScriptMode::Enabled` is requested and the
    /// `JavaScript` engine fails to initialize within `config.limits`.
    pub fn new(
        file: &File,
        appearances: Appearances,
        config: ScriptConfig,
        host: impl FormScriptHost + 'static,
    ) -> Result<Self, InteractiveError> {
        let host: Rc<dyn FormScriptHost> = Rc::new(host);
        let state = Rc::new(RefCell::new(EngineState::new(
            file,
            appearances,
            host.clone(),
        )));
        let runtime = if config.mode == ScriptMode::Enabled {
            let mut rt = Runtime::new(&config.limits, HostBridge(host))?;
            rt.set_cancel_token(config.cancel.clone());
            rt.install_acrobat()?;
            rt.register(&field_class())?;
            rt.register(&event_class())?;
            rt.register(&annot_class())?;
            rt.set_global_object(
                &doc_class(),
                JsDoc {
                    state: state.clone(),
                },
            )?;
            let state_for_app = state.clone();
            rt.enter(|scope| extend_app(scope, state_for_app))?;
            Some(rt)
        } else {
            None
        };
        Ok(Self {
            config,
            state,
            runtime,
        })
    }

    /// Returns whether `JavaScript` execution is enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        matches!(self.config.mode, ScriptMode::Enabled) && self.runtime.is_some()
    }

    /// Returns the current immutable [`File`] snapshot reflecting all changes made so far.
    #[must_use]
    pub fn snapshot(&self) -> File {
        self.state.borrow().file().clone()
    }

    /// Replaces the engine's working file snapshot with `file` (for example after an undo/redo or
    /// external edit).
    pub fn sync_file(&mut self, file: &File) {
        let mut st = self.state.borrow_mut();
        st.edit = Edit::new(file);
        st.dirty_widgets.clear();
        st.dirty_widget_refs.clear();
    }

    /// Flushes any deferred widget appearances, embeds pending subset fonts, and returns the new
    /// [`File`] snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if rebuilding an appearance or embedding a font fails.
    pub fn commit(&mut self) -> Result<File, InteractiveError> {
        self.state.borrow_mut().finish_fonts()?;
        Ok(self.state.borrow().file().clone())
    }

    /// Returns the cached formatted display string produced by a field's `/AA /F` script, if any.
    #[must_use]
    pub fn formatted_value(&self, field_id: ObjRef) -> Option<String> {
        self.state.borrow().formatted.get(&field_id.number).cloned()
    }

    /// Returns non-fatal `JavaScript` execution warnings recorded during event and action triggers.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        self.state.borrow().warnings.clone()
    }

    /// Drains and returns non-fatal `JavaScript` execution warnings recorded so far.
    pub fn take_warnings(&mut self) -> Vec<String> {
        self.state.borrow_mut().take_warnings()
    }

    /// Runs `work` with access to the current file snapshot and appearance builder.
    pub(super) fn with_appearances<R>(
        &mut self,
        work: impl FnOnce(&File, &mut Appearances) -> R,
    ) -> R {
        let mut st = self.state.borrow_mut();
        let file = st.edit.file().clone();
        work(&file, &mut st.appearances)
    }

    /// Evaluates an arbitrary script in the document's global context.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::Script`] with `NotAllowedError` if scripts are disabled, or any
    /// syntax/runtime/limit error from the engine.
    pub fn evaluate(&mut self, name: &str, source: &str) -> Result<Value, InteractiveError> {
        let Some(runtime) = &mut self.runtime else {
            return Err(InteractiveError::Script(ScriptError::not_allowed(
                "JavaScript execution",
            )));
        };
        {
            let mut st = self.state.borrow_mut();
            st.pending_recalc = false;
            st.script_changed_fields.clear();
        }
        let value = runtime.evaluate(name, source)?;
        self.handle_pending_recalc()?;
        self.state.borrow_mut().flush_appearances()?;
        Ok(value)
    }

    /// Runs document-level scripts (`/Root /Names /JavaScript`) and `/Root /OpenAction`, then
    /// formats fields that have `/AA /F` scripts.
    ///
    /// Does nothing and returns an empty list when scripts are disabled (except non-script
    /// `/OpenAction` navigation effects).
    ///
    /// # Errors
    ///
    /// Returns an error if a script fails or hits a configured limit.
    pub fn run_document_scripts(&mut self) -> Result<Vec<ActionEffect>, InteractiveError> {
        if self.is_enabled() {
            let scripts: Vec<(String, String)> = {
                let st = self.state.borrow();
                let file = st.file();
                let names = file.get(&file.root(), "Names");
                let js_tree = names
                    .as_dict()
                    .and_then(|d| d.get("JavaScript"))
                    .cloned()
                    .unwrap_or(Object::Null);
                read_name_tree(file, &js_tree)
                    .into_iter()
                    .filter_map(|(name, action)| {
                        let resolved = file.resolve(&action);
                        let dict = resolved.as_dict()?;
                        let code = script_text(file, dict)?;
                        Some((name.to_text(), code))
                    })
                    .collect()
            };
            for (name, source) in scripts {
                let event = EventData::new("Doc", "Open");
                let _ = self.run_script(&format!("doc:{name}"), &source, event)?;
            }
        }

        let open_action = self.state.borrow().file().root().get("OpenAction").cloned();
        if let Some(action) = open_action {
            let event = EventData::new("Doc", "Open");
            self.execute_action_object(&action, Some(event))?;
        }

        if self.is_enabled() {
            // Initial format pass so formatted fields display properly before first edit.
            let field_ids: Vec<ObjRef> = Form::new(self.state.borrow().file())
                .fields()
                .into_iter()
                .filter_map(|f| f.id())
                .collect();
            for fid in field_ids {
                let _ = self.format_field(fid)?;
            }
        }

        self.state.borrow_mut().finish_fonts()?;
        Ok(self.state.borrow_mut().take_effects())
    }

    /// Runs a document-level additional action (`/Root /AA`: `WC`, `WS`, `DS`, `WP`, `DP`).
    ///
    /// # Errors
    ///
    /// Returns an error if the action script fails or hits a configured limit.
    pub fn run_doc_action(
        &mut self,
        action: DocActionKind,
    ) -> Result<Vec<ActionEffect>, InteractiveError> {
        let entry = {
            let st = self.state.borrow();
            let file = st.file();
            let aa = read::dict(file, &file.root(), "AA");
            aa.get(action.pdf_key()).cloned()
        };
        if let Some(obj) = entry {
            let event = EventData::new("Doc", action.js_name());
            self.execute_action_object(&obj, Some(event))?;
        }
        self.state.borrow_mut().finish_fonts()?;
        Ok(self.state.borrow_mut().take_effects())
    }

    /// Runs a page-level additional action (`Page /AA`: `O`, `C`) and matching widget `PO`/`PC`
    /// actions on `page`.
    ///
    /// # Errors
    ///
    /// Returns an error if `page` does not exist or an action fails.
    pub fn run_page_action(
        &mut self,
        page: usize,
        action: PageActionKind,
    ) -> Result<Vec<ActionEffect>, InteractiveError> {
        if action == PageActionKind::Open {
            self.state.borrow_mut().current_page = page;
        }
        let page_action = {
            let st = self.state.borrow();
            let file = st.file();
            let p = file.page(page)?;
            let aa = read::dict(file, p.dict(), "AA");
            aa.get(action.pdf_key()).cloned()
        };
        if let Some(obj) = page_action {
            let event = EventData::new("Page", action.js_name());
            self.execute_action_object(&obj, Some(event))?;
        }
        // Trigger widget PO/PC actions on that page.
        let widget_actions: Vec<(ObjRef, Object)> = {
            let st = self.state.borrow();
            let file = st.file();
            annotations(file, page)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|annot| {
                    let id = annot.id()?;
                    let aa = read::dict(file, annot.dict(), "AA");
                    let act = aa.get(action.widget_key()).cloned()?;
                    Some((id, act))
                })
                .collect()
        };
        let widget_kind = match action {
            PageActionKind::Open => AnnotActionKind::PageOpen,
            PageActionKind::Close => AnnotActionKind::PageClose,
        };
        for (id, act) in widget_actions {
            let event = self.annot_event_data(id, widget_kind);
            self.execute_action_object(&act, Some(event))?;
        }
        self.state.borrow_mut().finish_fonts()?;
        Ok(self.state.borrow_mut().take_effects())
    }

    /// Runs an annotation or widget action (`/AA` entry, plus `/A` on [`AnnotActionKind::MouseUp`]).
    ///
    /// # Errors
    ///
    /// Returns an error if a script or form action fails.
    pub fn run_annot_action(
        &mut self,
        id: ObjRef,
        action: AnnotActionKind,
    ) -> Result<Vec<ActionEffect>, InteractiveError> {
        let (aa_action, primary_action) = {
            let st = self.state.borrow();
            let file = st.file();
            let dict = file.object(id).as_dict().cloned().unwrap_or_default();
            let aa = read::dict(file, &dict, "AA");
            let mut trig = aa.get(action.pdf_key()).cloned();
            // Also check parent field /AA when widget has none of its own.
            if trig.is_none()
                && let Some(parent_id) = read::reference(&dict, "Parent")
                && let Some(pdict) = file.object(parent_id).as_dict()
            {
                let paa = read::dict(file, pdict, "AA");
                trig = paa.get(action.pdf_key()).cloned();
            }
            let primary = (action == AnnotActionKind::MouseUp)
                .then(|| dict.get("A").cloned())
                .flatten();
            (trig, primary)
        };
        if let Some(obj) = aa_action {
            let event = self.annot_event_data(id, action);
            self.execute_action_object(&obj, Some(event))?;
        }
        if let Some(obj) = primary_action {
            let event = self.annot_event_data(id, action);
            self.execute_action_object(&obj, Some(event))?;
        }
        self.state.borrow_mut().finish_fonts()?;
        Ok(self.state.borrow_mut().take_effects())
    }

    /// Runs the keystroke script (`/AA /K`) for `field_id` while typing or committing.
    ///
    /// When scripts are disabled, accepts the input unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error if the keystroke script throws or hits a configured limit.
    pub fn keystroke(
        &mut self,
        field_id: ObjRef,
        input: &KeystrokeInput,
    ) -> Result<KeystrokeOutcome, InteractiveError> {
        let mut outcome = KeystrokeOutcome {
            accepted: true,
            value: input.current_value.clone(),
            change: input.change.clone(),
            sel_start: input.sel_start,
            sel_end: input.sel_end,
            effects: Vec::new(),
        };
        if !self.is_enabled() {
            return Ok(outcome);
        }
        let Some((field_name, action)) = self.field_aa(field_id, "K") else {
            return Ok(outcome);
        };
        let mut event = EventData::new("Field", "Keystroke");
        event.value = Value::String(input.current_value.clone());
        event.change = input.change.clone();
        event.change_ex = input.change_ex.clone();
        event.sel_start = input.sel_start;
        event.sel_end = input.sel_end;
        event.commit_key = input.commit_key;
        event.key_down = input.key_down;
        event.modifier = input.modifier;
        event.shift = input.shift;
        event.will_commit = input.will_commit;
        event.target_field = Some(field_name.clone());
        event.target_name = field_name;

        let finished = self.execute_action_with_event(&action, event)?;
        outcome.accepted = finished.rc;
        outcome.value = self.value_to_plain(&finished.value);
        outcome.change = finished.change;
        outcome.sel_start = finished.sel_start;
        outcome.sel_end = finished.sel_end;
        outcome.effects = self.state.borrow_mut().take_effects();
        Ok(outcome)
    }

    /// Commits a proposed value to `field_id` in strict Acrobat event order:
    ///
    /// 1. Keystroke (`/AA /K`, `willCommit = true`)
    /// 2. Validate (`/AA /V`)
    /// 3. Store validated value into `/V` / `/AS` / `/I`
    /// 4. Calculate cascade in `/AcroForm /CO` order (`/AA /C`)
    /// 5. Format (`/AA /F`) on the changed field and every recalculated field, updating appearances
    ///
    /// When scripts are disabled, validates and stores the value directly via [`FormEdit`].
    ///
    /// # Errors
    ///
    /// Returns an error if the field is missing, read-only under `policy`, fails structural form
    /// validation, or a script hits a limit or throws an uncaught exception.
    pub fn commit_field_value(
        &mut self,
        field_id: ObjRef,
        proposed: &FieldValue,
        policy: WritePolicy,
    ) -> Result<CommitOutcome, InteractiveError> {
        let field = Form::new(self.state.borrow().file())
            .find_by_id(field_id)
            .ok_or(InteractiveError::NotAField)?;
        let fid = field.id().ok_or(InteractiveError::NotAField)?;
        let field_name = field.full_name().to_owned();
        if policy == WritePolicy::EnforceReadOnly && field.is_read_only() {
            return Err(InteractiveError::ReadOnly(field_name));
        }

        let mut value = proposed.clone();

        if self.is_enabled() {
            // 1. Keystroke (willCommit = true).
            if let Some((_, k_action)) = self.field_aa(fid, "K") {
                let mut event = EventData::new("Field", "Keystroke");
                event.value = Value::String(value.to_plain_string());
                event.will_commit = true;
                event.commit_key = 1;
                event.target_field = Some(field_name.clone());
                event.target_name = field_name.clone();
                let finished = self.execute_action_with_event(&k_action, event)?;
                if !finished.rc {
                    return Ok(CommitOutcome {
                        accepted: false,
                        value: field.value(),
                        formatted: self.formatted_value(fid),
                        recalculated: Vec::new(),
                        effects: self.state.borrow_mut().take_effects(),
                    });
                }
                value = self.merge_js_into_field_value(&field, &finished.value, &value);
            }

            // 2. Validate (/AA /V).
            if let Some((_, v_action)) = self.field_aa(fid, "V") {
                let mut event = EventData::new("Field", "Validate");
                event.value = field_value_to_js(&value);
                event.will_commit = true;
                event.target_field = Some(field_name.clone());
                event.target_name = field_name.clone();
                let finished = self.execute_action_with_event(&v_action, event)?;
                if !finished.rc {
                    return Ok(CommitOutcome {
                        accepted: false,
                        value: field.value(),
                        formatted: self.formatted_value(fid),
                        recalculated: Vec::new(),
                        effects: self.state.borrow_mut().take_effects(),
                    });
                }
                value = self.merge_js_into_field_value(&field, &finished.value, &value);
            }
        }

        // 3. Store validated value via FormEdit.
        {
            let mut st = self.state.borrow_mut();
            let st_ref = &mut *st;
            FormEdit::new(&mut st_ref.edit).set_value(
                fid,
                &value,
                policy,
                &mut st_ref.appearances,
            )?;
            st_ref.formatted.remove(&fid.number);
            st_ref.dirty = true;
        }

        // 4. Calculate cascade in /CO order.
        let mut recalculated = Vec::new();
        if self.is_enabled() && self.state.borrow().calculate {
            recalculated = self.run_calculations(Some(&field_name))?;
        }

        // 5. Format changed field and every recalculated field.
        let mut formatted = None;
        if self.is_enabled() {
            formatted = self.format_field(fid)?;
            let form = Form::new(self.state.borrow().file());
            for name in &recalculated {
                if let Some(cid) = form.find(name).and_then(|f| f.id()) {
                    let _ = self.format_field(cid)?;
                }
            }
        }

        self.state.borrow_mut().finish_fonts()?;
        let stored = Form::new(self.state.borrow().file())
            .find_by_id(fid)
            .map_or(value, |f| f.value());
        Ok(CommitOutcome {
            accepted: true,
            value: stored,
            formatted,
            recalculated,
            effects: self.state.borrow_mut().take_effects(),
        })
    }

    /// Runs calculation scripts for all fields in `/AcroForm /CO` order and formats updated fields.
    ///
    /// # Errors
    ///
    /// Returns an error if a calculation or format script fails or hits a limit.
    pub fn calculate_all(&mut self) -> Result<Vec<String>, InteractiveError> {
        if !self.is_enabled() {
            return Ok(Vec::new());
        }
        let updated = self.run_calculations(None)?;
        let form = Form::new(self.state.borrow().file());
        for name in &updated {
            if let Some(cid) = form.find(name).and_then(|f| f.id()) {
                let _ = self.format_field(cid)?;
            }
        }
        self.state.borrow_mut().finish_fonts()?;
        Ok(updated)
    }

    /// Runs the format script (`/AA /F`) on `field_id`, caches the formatted display string, and
    /// redraws its widget appearances without altering `/V`.
    ///
    /// # Errors
    ///
    /// Returns an error if the format script throws or hits a limit.
    pub fn format_field(&mut self, field_id: ObjRef) -> Result<Option<String>, InteractiveError> {
        if !self.is_enabled() {
            return Ok(None);
        }
        let Some((field_name, f_action)) = self.field_aa(field_id, "F") else {
            return Ok(None);
        };
        let raw_value = Form::new(self.state.borrow().file())
            .find_by_id(field_id)
            .map(|f| f.value())
            .unwrap_or(FieldValue::None);
        let raw_text = raw_value.to_plain_string();
        let mut event = EventData::new("Field", "Format");
        event.value = text_to_js_value(&raw_text);
        event.target_field = Some(field_name.clone());
        event.target_name = field_name;

        let finished = self.execute_action_with_event(&f_action, event)?;
        let formatted = self.value_to_plain(&finished.value);
        {
            let mut st = self.state.borrow_mut();
            let st_ref = &mut *st;
            st_ref.formatted.insert(field_id.number, formatted.clone());
            if let Some(field) = Form::new(st_ref.file()).find_by_id(field_id) {
                for widget in field.widgets() {
                    if let Some(wid) = widget.id() {
                        draw_widget_with_display(
                            &mut st_ref.appearances,
                            &mut st_ref.edit,
                            wid,
                            Some(&formatted),
                        )?;
                    }
                }
            }
        }
        Ok(Some(formatted))
    }

    fn run_calculations(
        &mut self,
        source_field: Option<&str>,
    ) -> Result<Vec<String>, InteractiveError> {
        {
            let mut st = self.state.borrow_mut();
            if st.calc_depth >= MAX_CALC_DEPTH {
                return Ok(Vec::new());
            }
            st.calc_depth += 1;
            st.pending_recalc = false;
        }
        let result = self.run_calculations_inner(source_field);
        {
            let mut st = self.state.borrow_mut();
            st.calc_depth = st.calc_depth.saturating_sub(1);
        }
        result
    }

    fn run_calculations_inner(
        &mut self,
        source_field: Option<&str>,
    ) -> Result<Vec<String>, InteractiveError> {
        let co = Form::new(self.state.borrow().file()).calculation_order();
        let mut updated = Vec::new();
        for calc_id in co {
            let Some((calc_name, c_action)) = self.field_aa(calc_id, "C") else {
                continue;
            };
            let current = Form::new(self.state.borrow().file())
                .find_by_id(calc_id)
                .map(|f| f.value())
                .unwrap_or(FieldValue::None);
            let mut event = EventData::new("Field", "Calculate");
            event.value = field_value_to_js(&current);
            event.target_field = Some(calc_name.clone());
            event.target_name = calc_name.clone();
            event.source_field = source_field.map(str::to_owned);

            let finished = self.execute_action_with_event(&c_action, event)?;
            if !finished.rc {
                continue;
            }
            let Some(field) = Form::new(self.state.borrow().file()).find_by_id(calc_id) else {
                continue;
            };
            let next_val = self.merge_js_into_field_value(&field, &finished.value, &current);
            if next_val != current {
                let mut st = self.state.borrow_mut();
                let st_ref = &mut *st;
                let _ = FormEdit::new(&mut st_ref.edit).set_value(
                    calc_id,
                    &next_val,
                    WritePolicy::BypassReadOnly,
                    &mut st_ref.appearances,
                );
                st_ref.formatted.remove(&calc_id.number);
                st_ref.dirty = true;
                updated.push(calc_name);
            }
        }
        Ok(updated)
    }

    fn handle_pending_recalc(&mut self) -> Result<(), InteractiveError> {
        if !self.is_enabled() {
            return Ok(());
        }
        let (needs_recalc, changed) = {
            let mut st = self.state.borrow_mut();
            let pending = st.pending_recalc && st.calculate;
            st.pending_recalc = false;
            let changed = std::mem::take(&mut st.script_changed_fields);
            (pending, changed)
        };
        let mut to_format = changed;
        if needs_recalc {
            let updated = self.run_calculations(None)?;
            let form = Form::new(self.state.borrow().file());
            for name in updated {
                if let Some(cid) = form.find(&name).and_then(|f| f.id())
                    && !to_format.contains(&cid)
                {
                    to_format.push(cid);
                }
            }
        }
        for fid in to_format {
            let _ = self.format_field(fid)?;
        }
        Ok(())
    }

    fn execute_action_object(
        &mut self,
        action: &Object,
        event: Option<EventData>,
    ) -> Result<(), InteractiveError> {
        {
            let mut st = self.state.borrow_mut();
            st.pending_recalc = false;
            st.script_changed_fields.clear();
        }
        let mut seen = HashSet::new();
        let mut queue = vec![action.clone()];
        let mut count = 0;
        while let Some(current) = queue.pop() {
            if count >= MAX_ACTION_CHAIN {
                break;
            }
            if let Some(id) = current.as_reference()
                && !seen.insert(id.number)
            {
                continue;
            }
            let resolved = self.state.borrow().file().resolve(&current);
            match resolved {
                Object::Array(items) => {
                    for item in items.iter().take(MAX_ACTION_CHAIN).rev() {
                        queue.push(item.clone());
                    }
                }
                Object::Dict(dict) => {
                    count += 1;
                    let ev = event
                        .clone()
                        .unwrap_or_else(|| EventData::new("Doc", "Exec"));
                    let _ = self.execute_single_action(&dict, ev)?;
                    if let Some(next) = dict.get("Next").cloned() {
                        queue.push(next);
                    }
                }
                _ => {}
            }
        }
        self.handle_pending_recalc()?;
        Ok(())
    }

    fn execute_action_with_event(
        &mut self,
        action: &Object,
        mut event: EventData,
    ) -> Result<EventData, InteractiveError> {
        let mut seen = HashSet::new();
        let mut queue = vec![action.clone()];
        let mut count = 0;
        while let Some(current) = queue.pop() {
            if count >= MAX_ACTION_CHAIN {
                break;
            }
            if let Some(id) = current.as_reference()
                && !seen.insert(id.number)
            {
                continue;
            }
            let resolved = self.state.borrow().file().resolve(&current);
            match resolved {
                Object::Array(items) => {
                    for item in items.iter().take(MAX_ACTION_CHAIN).rev() {
                        queue.push(item.clone());
                    }
                }
                Object::Dict(dict) => {
                    count += 1;
                    event = self.execute_single_action(&dict, event)?;
                    if let Some(next) = dict.get("Next").cloned() {
                        queue.push(next);
                    }
                }
                _ => {}
            }
        }
        Ok(event)
    }

    fn execute_single_action(
        &mut self,
        dict: &Dict,
        event: EventData,
    ) -> Result<EventData, InteractiveError> {
        let file = self.state.borrow().file().clone();
        let Some(kind) = read::name(&file, dict, "S") else {
            return Ok(event);
        };
        match kind.as_bytes() {
            b"JavaScript" => {
                if self.is_enabled()
                    && let Some(source) = script_text(&file, dict)
                {
                    let name = format!("action:{}", event.name);
                    return self.run_script(&name, &source, event);
                }
                Ok(event)
            }
            b"ResetForm" => {
                let flags = file.get(dict, "Flags").as_int().unwrap_or(0);
                let exclude = flags & 1 != 0;
                let target_names = collect_action_field_names(&file, dict);
                {
                    let mut st = self.state.borrow_mut();
                    let st_ref = &mut *st;
                    let refs: Vec<&str> = target_names.iter().map(String::as_str).collect();
                    let scope = if refs.is_empty() {
                        ResetScope::All
                    } else if exclude {
                        ResetScope::Exclude(&refs)
                    } else {
                        ResetScope::Include(&refs)
                    };
                    let reset =
                        FormEdit::new(&mut st_ref.edit).reset(scope, &mut st_ref.appearances)?;
                    let form = Form::new(st_ref.file());
                    for name in &reset {
                        if let Some(fid) = form.find(name).and_then(|f| f.id()) {
                            st_ref.formatted.remove(&fid.number);
                            st_ref.script_changed_fields.push(fid);
                        }
                    }
                    st_ref.dirty = true;
                    if st_ref.calculate {
                        st_ref.pending_recalc = true;
                    }
                }
                Ok(event)
            }
            b"SubmitForm" => {
                let url = dict
                    .get("F")
                    .and_then(|spec| FileSpec::read(&file, spec))
                    .map(|spec| spec.name)
                    .unwrap_or_default();
                let flags =
                    SubmitFlags::from_bits(file.get(dict, "Flags").as_int().unwrap_or(0) as u32);
                let format = flags.format();
                let target_names = collect_action_field_names(&file, dict);
                let refs: Vec<&str> = target_names.iter().map(String::as_str).collect();
                let options = SubmitOptions {
                    format,
                    target_url: (!url.is_empty()).then_some(url.as_str()),
                    fields: (!refs.is_empty()).then_some(&refs),
                    flags,
                };
                let data = submit_data(&file, &options)?;
                let request = SubmitRequest { url, data };
                let host = self.state.borrow().host.clone();
                if host.submit_form(&request).is_ok() {
                    self.state
                        .borrow_mut()
                        .effects
                        .push(ActionEffect::Submit(request));
                }
                Ok(event)
            }
            b"Hide" => {
                let hide = read::bool(&file, dict, "H").unwrap_or(true);
                let targets = collect_hide_targets(&file, dict);
                apply_hide(&mut self.state.borrow_mut().edit, &targets, hide);
                self.state.borrow_mut().dirty = true;
                Ok(event)
            }
            _ => {
                // Delegate GoTo, GoToR, GoToE, URI, Launch, Named, SetOCGState to PdfDocument's
                // Action reader (with an empty FontLibrary so no system scan occurs).
                let empty_opts = LoaderOptions {
                    fonts: Arc::new(FontLibrary::new()),
                    cmaps: Arc::new(NoCMaps),
                };
                let doc = PdfDocument::new(file, empty_opts);
                let mut single = dict.clone();
                single.remove("Next");
                for parsed in doc.actions(&Object::from(single)) {
                    match parsed {
                        Action::Open(target) => {
                            self.state
                                .borrow_mut()
                                .effects
                                .push(ActionEffect::Open(target));
                        }
                        Action::SetLayers { changes, groups } => {
                            self.state
                                .borrow_mut()
                                .effects
                                .push(ActionEffect::SetLayers { changes, groups });
                        }
                        Action::Other { .. } => {}
                    }
                }
                Ok(event)
            }
        }
    }

    fn run_script(
        &mut self,
        name: &str,
        source: &str,
        event: EventData,
    ) -> Result<EventData, InteractiveError> {
        let Some(runtime) = &mut self.runtime else {
            return Ok(event);
        };
        let event_cell = Rc::new(RefCell::new(event));
        let js_event = JsEvent {
            state: self.state.clone(),
            data: event_cell.clone(),
        };
        let result = runtime.enter(|scope| {
            let obj = scope.create(js_event)?;
            let global = scope.global();
            scope.set(&global, "event", &Value::Object(obj))?;
            let _ = scope.evaluate(name, source)?;
            Ok::<(), ScriptError>(())
        });
        if let Err(err) = result {
            let warning = format!("{name}: {err}");
            let mut st = self.state.borrow_mut();
            st.file().diagnostics().warn(warning.clone());
            st.warnings.push(warning);
        }
        let final_event = event_cell.borrow().clone();
        Ok(final_event)
    }

    fn field_aa(&self, id: ObjRef, key: &str) -> Option<(String, Object)> {
        let st = self.state.borrow();
        let file = st.file();
        let field = Form::new(file).find_by_id(id)?;
        let aa = read::dict(file, field.dict(), "AA");
        if let Some(action) = aa.get(key).cloned() {
            return Some((field.full_name().to_owned(), action));
        }
        // Check widgets if action is placed on a child widget dictionary.
        for widget in field.widgets() {
            let waa = read::dict(file, widget.dict(), "AA");
            if let Some(action) = waa.get(key).cloned() {
                return Some((field.full_name().to_owned(), action));
            }
        }
        None
    }

    fn annot_event_data(&self, id: ObjRef, action: AnnotActionKind) -> EventData {
        let st = self.state.borrow();
        let form = Form::new(st.file());
        if let Some(field) = form.find_by_id(id) {
            let mut ev = EventData::new("Field", action.js_name());
            ev.value = field_value_to_js(&field.value());
            ev.target_field = Some(field.full_name().to_owned());
            ev.target_name = field.full_name().to_owned();
            ev
        } else {
            EventData::new("Annot", action.js_name())
        }
    }

    fn value_to_plain(&mut self, value: &Value) -> String {
        match value {
            Value::Undefined | Value::Null => String::new(),
            Value::String(text) => text.clone(),
            Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
            Value::Number(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{}", *n as i64)
                } else {
                    format_real(*n)
                }
            }
            other => self
                .runtime
                .as_mut()
                .and_then(|rt| rt.enter(|scope| scope.to_text(other)).ok())
                .unwrap_or_default(),
        }
    }

    fn merge_js_into_field_value(
        &mut self,
        field: &Field,
        js_value: &Value,
        fallback: &FieldValue,
    ) -> FieldValue {
        match field.kind() {
            Some(FieldKind::CheckBox | FieldKind::RadioGroup) => {
                let text = self.value_to_plain(js_value);
                if text.is_empty() {
                    FieldValue::Button("Off".to_owned())
                } else {
                    FieldValue::Button(text)
                }
            }
            Some(FieldKind::ListBox) => {
                if let Some(rt) = &mut self.runtime
                    && let Ok(parsed) = rt.enter(|scope| js_to_field_value(scope, js_value))
                {
                    return parsed;
                }
                fallback.clone()
            }
            Some(FieldKind::Text | FieldKind::ComboBox) => {
                let text = self.value_to_plain(js_value);
                if text.is_empty() {
                    FieldValue::None
                } else {
                    FieldValue::Text(text)
                }
            }
            _ => fallback.clone(),
        }
    }
}

/// Extracts the script text from a `/JavaScript` action dictionary (`/JS` string or stream).
#[must_use]
pub(super) fn script_text(file: &File, dict: &Dict) -> Option<String> {
    read::text(file, dict, "JS")
}

fn collect_action_field_names(file: &File, dict: &Dict) -> Vec<String> {
    let fields = file.get(dict, "Fields");
    let Some(items) = fields.as_array() else {
        return Vec::new();
    };
    let form = Form::new(file);
    let mut names = Vec::new();
    for item in items.iter().take(10_000) {
        if let Some(id) = item.as_reference() {
            if let Some(field) = form.find_by_id(id) {
                names.push(field.full_name().to_owned());
            }
        } else if let Some(name) = read::text_of(file, item) {
            names.push(name);
        }
    }
    names
}

enum HideTarget {
    Ref(ObjRef),
    Name(String),
}

fn collect_hide_targets(file: &File, dict: &Dict) -> Vec<HideTarget> {
    let Some(raw) = dict.get("T") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let push_one = |obj: &Object, out: &mut Vec<HideTarget>| {
        if let Some(id) = obj.as_reference() {
            out.push(HideTarget::Ref(id));
        } else if let Some(name) = read::text_of(file, obj) {
            out.push(HideTarget::Name(name));
        }
    };
    match file.resolve(raw) {
        Object::Array(items) => {
            for item in items.iter().take(10_000) {
                push_one(item, &mut out);
            }
        }
        _ => push_one(raw, &mut out),
    }
    out
}

fn apply_hide(edit: &mut Edit, targets: &[HideTarget], hide: bool) {
    let file = edit.file().clone();
    let form = Form::new(&file);
    let mut ids = Vec::new();
    for target in targets {
        match target {
            HideTarget::Ref(id) => {
                if let Some(field) = form.find_by_id(*id) {
                    for w in field.widgets() {
                        if let Some(wid) = w.id() {
                            ids.push(wid);
                        }
                    }
                } else {
                    ids.push(*id);
                }
            }
            HideTarget::Name(name) => {
                for field in form.fields_with_prefix(name) {
                    for w in field.widgets() {
                        if let Some(wid) = w.id() {
                            ids.push(wid);
                        }
                    }
                }
                for p in 0..file.page_count() {
                    if let Ok(list) = annotations(&file, p) {
                        for annot in list {
                            if annot.name().as_deref() == Some(name.as_str())
                                && let Some(aid) = annot.id()
                            {
                                ids.push(aid);
                            }
                        }
                    }
                }
            }
        }
    }
    for id in ids {
        let _ = edit.update_dict(id, |dict| {
            let flags = AnnotationFlags::read(&file.get(dict, "F"));
            let flags = if hide {
                flags.with(AnnotationFlags::HIDDEN)
            } else {
                flags.without(AnnotationFlags::HIDDEN)
            };
            dict.set("F", flags.write());
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rupdf_core::{Limits, Rect};
    use rupdf_js::{Alert, AlertAnswer};

    use super::*;
    use crate::interactive::form::{FieldKind, FieldValue, Form, FormEdit, WritePolicy};
    use crate::interactive::read;
    use crate::interactive::testing::{appearances, content_of, one_page};
    use crate::syntax::{Dict, Edit, Object};

    #[derive(Default)]
    struct TestHost {
        alerts: Mutex<Vec<String>>,
        submits: Mutex<Vec<SubmitRequest>>,
        pages: Mutex<Vec<usize>>,
    }

    impl FormScriptHost for TestHost {
        fn alert(&self, alert: &Alert) -> Result<AlertAnswer, ScriptError> {
            self.alerts
                .lock()
                .expect("lock")
                .push(alert.message.clone());
            Ok(AlertAnswer::Ok)
        }

        fn go_to_page(&self, page: usize) -> Result<(), ScriptError> {
            self.pages.lock().expect("lock").push(page);
            Ok(())
        }

        fn submit_form(&self, request: &SubmitRequest) -> Result<(), ScriptError> {
            self.submits.lock().expect("lock").push(request.clone());
            Ok(())
        }
    }

    fn js_action(code: &str) -> Dict {
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Action"));
        dict.set("S", Object::name("JavaScript"));
        dict.set("JS", read::text_object(code));
        dict
    }

    #[test]
    fn scripts_are_disabled_by_default_and_host_refuses_effects() {
        let file = one_page();
        let mut engine = ScriptEngine::new(
            &file,
            appearances(),
            ScriptConfig::default(),
            RefusingFormHost,
        )
        .expect("init");
        assert!(!engine.is_enabled());
        assert!(engine.evaluate("test", "1 + 1").is_err());

        // Enabled with RefusingFormHost: pure math works, external side effects throw.
        let enabled = ScriptConfig {
            mode: ScriptMode::Enabled,
            ..ScriptConfig::default()
        };
        let mut engine =
            ScriptEngine::new(&file, appearances(), enabled, RefusingFormHost).expect("init");
        assert_eq!(
            engine.evaluate("math", "2 + 3").expect("eval"),
            Value::Number(5.0)
        );
        assert!(engine.evaluate("alert", "app.alert('hi')").is_err());
        assert!(engine.evaluate("print", "this.print()").is_err());
        assert!(
            engine
                .evaluate("submit", "this.submitForm('https://example.invalid')")
                .is_err()
        );
    }

    #[test]
    fn keystroke_validate_calculate_format_order_and_af_functions() {
        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let r = |y: f32| Rect::new(10.0, y, 110.0, y + 20.0);

        let price = FormEdit::new(&mut edit)
            .create_field(0, "price", FieldKind::Text, r(10.0), &mut looks)
            .expect("price");
        let qty = FormEdit::new(&mut edit)
            .create_field(0, "qty", FieldKind::Text, r(40.0), &mut looks)
            .expect("qty");
        let total = FormEdit::new(&mut edit)
            .create_field(0, "total", FieldKind::Text, r(70.0), &mut looks)
            .expect("total");
        let _log = FormEdit::new(&mut edit)
            .create_field(0, "log", FieldKind::Text, r(100.0), &mut looks)
            .expect("log");

        // Attach K -> V -> F scripts on `price` that record execution order into `log`.
        let mut price_aa = Dict::new();
        price_aa.set(
            "K",
            js_action(
                "var l = this.getField('log'); l.value = l.valueAsString + 'K'; \
                 AFNumber_Keystroke(2, 0, 0, 0, '$', true);",
            ),
        );
        price_aa.set(
            "V",
            js_action(
                "var l = this.getField('log'); l.value = l.valueAsString + 'V'; \
                 AFRange_Validate(true, 0, true, 1000);",
            ),
        );
        price_aa.set(
            "F",
            js_action(
                "var l = this.getField('log'); l.value = l.valueAsString + 'F'; \
                 AFNumber_Format(2, 0, 0, 0, '$', true);",
            ),
        );
        edit.update_dict(price, |d| d.set("AA", price_aa))
            .expect("aa");

        // `total` calculates `price * qty` and records 'C', then formats with '$'.
        let mut total_aa = Dict::new();
        total_aa.set(
            "C",
            js_action(
                "var l = this.getField('log'); l.value = l.valueAsString + 'C'; \
                 AFSimple_Calculate('PRD', ['price', 'qty']);",
            ),
        );
        total_aa.set("F", js_action("AFNumber_Format(2, 0, 0, 0, '$', true);"));
        edit.update_dict(total, |d| d.set("AA", total_aa))
            .expect("aa");

        FormEdit::new(&mut edit)
            .set_value(
                qty,
                &FieldValue::Text("3".into()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("qty");
        FormEdit::new(&mut edit)
            .set_calculation_order(&[total])
            .expect("co");
        looks.finish(&mut edit).expect("fonts");
        let file = edit.commit();

        let config = ScriptConfig {
            mode: ScriptMode::Enabled,
            ..ScriptConfig::default()
        };
        let mut engine =
            ScriptEngine::new(&file, appearances(), config, TestHost::default()).expect("engine");

        // Typing a letter into a numeric field is rejected by AFNumber_Keystroke.
        let ks = engine
            .keystroke(
                price,
                &KeystrokeInput {
                    current_value: "1".into(),
                    change: "a".into(),
                    sel_start: 1,
                    sel_end: 1,
                    ..KeystrokeInput::default()
                },
            )
            .expect("keystroke");
        assert!(!ks.accepted);

        // Out-of-range commit is rejected by AFRange_Validate.
        let rejected = engine
            .commit_field_value(
                price,
                &FieldValue::Text("5000".into()),
                WritePolicy::EnforceReadOnly,
            )
            .expect("commit");
        assert!(!rejected.accepted);

        // Clear log and commit valid value "12.5": must run K -> V -> C -> F in exact order!
        engine
            .evaluate(
                "clear_log",
                "this.calculate = false; this.getField('log').value = ''; this.calculate = true;",
            )
            .expect("clear");
        let outcome = engine
            .commit_field_value(
                price,
                &FieldValue::Text("12.5".into()),
                WritePolicy::EnforceReadOnly,
            )
            .expect("commit");
        assert!(outcome.accepted);
        assert_eq!(outcome.value, FieldValue::Text("12.5".into()));
        assert_eq!(outcome.formatted.as_deref(), Some("$12.50"));
        assert_eq!(outcome.recalculated, ["total"]);

        let committed = engine.commit().expect("file");
        let form = Form::new(&committed);
        assert_eq!(
            form.find("log").expect("log").value(),
            FieldValue::Text("KVCF".into())
        );
        assert_eq!(
            form.find("total").expect("total").value(),
            FieldValue::Text("37.5".into())
        );
        assert_eq!(engine.formatted_value(total).as_deref(), Some("$37.50"));
        let check_edit = Edit::new(&committed);
        assert!(content_of(&check_edit, total).contains("$37.50"));
    }

    #[test]
    fn step_limit_stops_runaway_script() {
        let file = one_page();
        let mut limits = Limits::default();
        limits.max_script_steps = 1_000;
        let config = ScriptConfig {
            mode: ScriptMode::Enabled,
            limits,
            ..ScriptConfig::default()
        };
        let mut engine =
            ScriptEngine::new(&file, appearances(), config, RefusingFormHost).expect("init");
        let err = engine
            .evaluate("loop", "while (true) {}")
            .expect_err("must stop");
        assert_eq!(err, InteractiveError::Script(ScriptError::StepLimit));
    }

    #[test]
    fn throwing_open_and_field_event_scripts_record_warnings_and_submit_pdf_honors_flags() {
        use crate::interactive::annotation::AnnotationKind;
        use crate::interactive::annotation_edit::AnnotationEdit;
        use crate::interactive::form::HttpMethod;

        struct FixedClockHost(i64);
        impl FormScriptHost for FixedClockHost {
            fn now(&self) -> i64 {
                self.0
            }
        }

        // Default host clock uses real wall-clock time; custom hosts remain deterministic.
        assert!(RefusingFormHost.now() > 1_700_000_000_000);
        let clock_cfg = ScriptConfig {
            mode: ScriptMode::Enabled,
            ..ScriptConfig::default()
        };
        let mut clock_engine = ScriptEngine::new(
            &one_page(),
            appearances(),
            clock_cfg,
            FixedClockHost(42_000),
        )
        .expect("clock engine");
        assert_eq!(
            clock_engine.evaluate("clock", "Date.now()").expect("now"),
            Value::Number(42_000.0)
        );

        let mut edit = Edit::new(&one_page());
        let mut looks = appearances();
        let amount = FormEdit::new(&mut edit)
            .create_field(
                0,
                "amount",
                FieldKind::Text,
                Rect::new(10.0, 20.0, 110.0, 40.0),
                &mut looks,
            )
            .expect("amount");

        let mut field_aa = Dict::new();
        field_aa.set("V", js_action("missingValidationHelper();"));
        edit.update_dict(amount, |d| d.set("AA", field_aa))
            .expect("field aa");

        let open_js = js_action("throw new Error('open failure');");
        edit.update_root(|root| root.set("OpenAction", open_js));

        let submit_btn = AnnotationEdit::create(
            &mut edit,
            0,
            AnnotationKind::Link,
            Rect::new(10.0, 60.0, 80.0, 80.0),
        )
        .and_then(|a| a.finish(&mut looks))
        .expect("link");
        let mut submit_act = Dict::new();
        submit_act.set("Type", Object::name("Action"));
        submit_act.set("S", Object::name("SubmitForm"));
        submit_act.set("F", read::text_object("https://example.invalid/pdf"));
        // Bit 4 (GET_METHOD = 1 << 3) + Bit 9 (SUBMIT_PDF = 1 << 8): must force POST + full PDF.
        submit_act.set("Flags", Object::Int((1 << 3) | (1 << 8)));
        edit.update_dict(submit_btn, |d| d.set("A", submit_act))
            .expect("submit action");
        looks.finish(&mut edit).expect("fonts");
        let file = edit.commit();

        let config = ScriptConfig {
            mode: ScriptMode::Enabled,
            ..ScriptConfig::default()
        };
        let mut engine =
            ScriptEngine::new(&file, appearances(), config, TestHost::default()).expect("engine");

        let open_effects = engine
            .run_document_scripts()
            .expect("open script error must be non-fatal");
        assert!(open_effects.is_empty());
        assert!(engine.warnings().iter().any(|w| w.contains("open failure")));

        let commit = engine
            .commit_field_value(
                amount,
                &FieldValue::Text("75".into()),
                WritePolicy::EnforceReadOnly,
            )
            .expect("field event script error must be non-fatal");
        assert!(commit.accepted);
        assert_eq!(commit.value, FieldValue::Text("75".into()));
        let warnings = engine.take_warnings();
        assert_eq!(warnings.len(), 2);
        assert!(!engine.snapshot().diagnostics().take().is_empty());

        let effects = engine
            .run_annot_action(submit_btn, AnnotActionKind::MouseUp)
            .expect("submit action");
        assert_eq!(effects.len(), 1);
        match &effects[0] {
            ActionEffect::Submit(req) => {
                assert!(req.submit_pdf());
                assert_eq!(req.http_method(), HttpMethod::Post);
                assert_eq!(req.data.content_type, "application/pdf");
                assert!(req.data.payload.starts_with(b"%PDF-"));
            }
            other => panic!("expected Submit effect, got {other:?}"),
        }
    }
}
