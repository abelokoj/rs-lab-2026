//! Host trait, configuration, and side-effect types for PDF form scripting.

use std::rc::Rc;

use rupdf_core::{CancelToken, Limits};
use rupdf_display::LinkTarget;
use rupdf_js::{Alert, AlertAnswer, ConsoleAction, Question, ScriptError, ScriptHost};

use crate::content::{LayerSwitch, RadioGroups};
use crate::interactive::form::{HttpMethod, SubmittedData};
use crate::syntax::ObjRef;

/// Whether PDF form `JavaScript` execution is enabled.
///
/// Scripts are disabled by default and must be explicitly turned on by the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ScriptMode {
    /// Scripts never run and the `JavaScript` engine is not initialized.
    #[default]
    Disabled,
    /// Scripts run within the configured step, memory, and recursion limits.
    Enabled,
}

/// Configuration for [`ScriptEngine`](super::ScriptEngine).
#[derive(Debug, Clone, Default)]
pub struct ScriptConfig {
    /// Whether scripts are allowed to execute (defaults to [`ScriptMode::Disabled`]).
    pub mode: ScriptMode,
    /// Step, memory, and nesting limits enforced on every script call.
    pub limits: Limits,
    /// Cancellation token checked during script execution.
    pub cancel: CancelToken,
}

/// Parameters of a `doc.print(...)` request from a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintRequest {
    /// Whether the script asked to display a print dialog.
    pub show_ui: bool,
    /// First 0-based page to print, if specified.
    pub start_page: Option<usize>,
    /// Last 0-based page to print (inclusive), if specified.
    pub end_page: Option<usize>,
    /// Whether to shrink pages to fit printable bounds.
    pub shrink_to_fit: bool,
}

impl Default for PrintRequest {
    fn default() -> Self {
        Self {
            show_ui: true,
            start_page: None,
            end_page: None,
            shrink_to_fit: false,
        }
    }
}

/// Parameters of a `doc.mailDoc(...)` or `doc.mailForm(...)` request from a script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailRequest {
    /// Whether the script asked to open a mail composition UI.
    pub show_ui: bool,
    /// Primary recipients.
    pub to: String,
    /// Carbon-copy recipients.
    pub cc: String,
    /// Blind carbon-copy recipients.
    pub bcc: String,
    /// Subject line.
    pub subject: String,
    /// Message body.
    pub message: String,
    /// Optional encoded form payload for `mailForm`.
    pub form_data: Option<SubmittedData>,
}

/// Parameters of a `doc.submitForm(...)` or `/SubmitForm` action request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitRequest {
    /// Target URL from the action or script.
    pub url: String,
    /// Encoded form submission payload (never transmitted by `RuPDF`).
    pub data: SubmittedData,
}

impl SubmitRequest {
    /// Returns the HTTP request method (`GET` or `POST`) for this submission.
    #[must_use]
    pub const fn http_method(&self) -> HttpMethod {
        self.data.http_method
    }

    /// Returns whether this submission transmits the entire PDF document (`SubmitPDF`).
    #[must_use]
    pub const fn submit_pdf(&self) -> bool {
        self.data.submit_pdf
    }
}

/// Non-mutating document or viewer side effects requested by PDF actions or form scripts.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ActionEffect {
    /// Navigate to a 0-based page index.
    GoToPage(usize),
    /// Navigate to a named destination.
    GoToNamedDest(String),
    /// Open a link target (internal destination, URI, remote file, launch, or named command).
    Open(LinkTarget),
    /// Switch optional-content layer visibility.
    SetLayers {
        /// Layer switches in action order.
        changes: Vec<(ObjRef, LayerSwitch)>,
        /// Whether radio-button groups are preserved.
        groups: RadioGroups,
    },
    /// Move keyboard focus to a form field by full name.
    FocusField(String),
    /// Print pages.
    Print(PrintRequest),
    /// Compose or send an email.
    Mail(MailRequest),
    /// Submit form data to a URL (payload provided to caller, never sent).
    Submit(SubmitRequest),
    /// Execute a viewer menu command (such as `"Print"` or `"NextPage"`).
    MenuItem(String),
}

/// Application host asked to perform every outside effect of PDF form scripts.
///
/// Every effect refuses by default (`NotAllowedError`), while [`FormScriptHost::now`] defaults to
/// real wall-clock time in milliseconds since the Unix epoch (callers may override it for
/// deterministic tests).
pub trait FormScriptHost {
    /// Current time in milliseconds since 1970-01-01 UTC.
    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0) as i64
    }

    /// Seconds to add to UTC to obtain local time at `unix_seconds`.
    fn utc_offset(&self, unix_seconds: i64) -> i32 {
        let _ = unix_seconds;
        0
    }

    /// Shows an alert message and returns the button chosen by the user.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn alert(&self, alert: &Alert) -> Result<AlertAnswer, ScriptError> {
        let _ = alert;
        Err(ScriptError::not_allowed("app.alert"))
    }

    /// Prompts the user for a line of text. `None` means cancelled.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn ask(&self, question: &Question) -> Result<Option<String>, ScriptError> {
        let _ = question;
        Err(ScriptError::not_allowed("app.response"))
    }

    /// Plays a system sound (0 error, 1 warning, 2 question, 3 status, 4 default).
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn beep(&self, sound: i32) -> Result<(), ScriptError> {
        let _ = sound;
        Err(ScriptError::not_allowed("app.beep"))
    }

    /// Opens a URL in an external browser.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn launch_url(&self, url: &str) -> Result<(), ScriptError> {
        let _ = url;
        Err(ScriptError::not_allowed("app.launchURL"))
    }

    /// Writes to or controls the `JavaScript` console.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn console(&self, action: ConsoleAction<'_>) -> Result<(), ScriptError> {
        let _ = action;
        Err(ScriptError::not_allowed("console"))
    }

    /// File name reported by `doc.documentFileName`.
    fn document_file_name(&self) -> String {
        String::new()
    }

    /// Path reported by `doc.path`.
    fn document_path(&self) -> String {
        String::new()
    }

    /// URL reported by `doc.URL`.
    fn document_url(&self) -> String {
        String::new()
    }

    /// Navigates to 0-based `page` (triggered by setting `doc.pageNum`).
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn go_to_page(&self, page: usize) -> Result<(), ScriptError> {
        let _ = page;
        Err(ScriptError::not_allowed("doc.pageNum"))
    }

    /// Navigates to a named destination (`doc.gotoNamedDest`).
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn go_to_named_dest(&self, name: &str) -> Result<(), ScriptError> {
        let _ = name;
        Err(ScriptError::not_allowed("doc.gotoNamedDest"))
    }

    /// Moves keyboard focus to a field (`field.setFocus`).
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn focus_field(&self, field_name: &str) -> Result<(), ScriptError> {
        let _ = field_name;
        Err(ScriptError::not_allowed("field.setFocus"))
    }

    /// Handles a print request (`doc.print`).
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn print(&self, request: &PrintRequest) -> Result<(), ScriptError> {
        let _ = request;
        Err(ScriptError::not_allowed("doc.print"))
    }

    /// Handles a mail request (`doc.mailDoc` / `doc.mailForm`).
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn mail(&self, request: &MailRequest) -> Result<(), ScriptError> {
        let _ = request;
        Err(ScriptError::not_allowed("doc.mailDoc"))
    }

    /// Handles a form submission (`doc.submitForm` or `/SubmitForm` action).
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn submit_form(&self, request: &SubmitRequest) -> Result<(), ScriptError> {
        let _ = request;
        Err(ScriptError::not_allowed("doc.submitForm"))
    }

    /// Handles a viewer menu command (`app.execMenuItem`).
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn exec_menu_item(&self, item: &str) -> Result<(), ScriptError> {
        let _ = item;
        Err(ScriptError::not_allowed("app.execMenuItem"))
    }
}

/// A [`FormScriptHost`] that refuses every outside effect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefusingFormHost;

impl FormScriptHost for RefusingFormHost {}

/// Adapts a shared [`FormScriptHost`] to [`rupdf_js::ScriptHost`].
pub(super) struct HostBridge(pub(super) Rc<dyn FormScriptHost>);

impl ScriptHost for HostBridge {
    fn now(&self) -> i64 {
        self.0.now()
    }

    fn utc_offset(&self, unix_seconds: i64) -> i32 {
        self.0.utc_offset(unix_seconds)
    }

    fn alert(&self, alert: &Alert) -> Result<AlertAnswer, ScriptError> {
        self.0.alert(alert)
    }

    fn ask(&self, question: &Question) -> Result<Option<String>, ScriptError> {
        self.0.ask(question)
    }

    fn beep(&self, sound: i32) -> Result<(), ScriptError> {
        self.0.beep(sound)
    }

    fn launch_url(&self, url: &str) -> Result<(), ScriptError> {
        self.0.launch_url(url)
    }

    fn console(&self, action: ConsoleAction<'_>) -> Result<(), ScriptError> {
        self.0.console(action)
    }
}
