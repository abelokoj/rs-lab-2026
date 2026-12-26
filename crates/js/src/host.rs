//! What scripts may do outside their own engine.

use crate::error::ScriptError;

/// The effects a script can ask for, and the clock it reads.
///
/// Every effect is refused unless the application implements it. By default [`ScriptHost::now`]
/// returns the real wall-clock time in milliseconds since the Unix epoch; implementations may
/// override it for deterministic tests.
pub trait ScriptHost {
    /// The current time in milliseconds since 1970 in UTC.
    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0) as i64
    }

    /// Seconds to add to UTC to get local time at a moment, given in seconds since 1970.
    fn utc_offset(&self, unix_seconds: i64) -> i32 {
        let _ = unix_seconds;
        0
    }

    /// Shows a message and returns the button the user chose.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn alert(&self, alert: &Alert) -> Result<AlertAnswer, ScriptError> {
        let _ = alert;
        Err(ScriptError::not_allowed("app.alert"))
    }

    /// Asks the user for text. `None` means the user cancelled.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn ask(&self, question: &Question) -> Result<Option<String>, ScriptError> {
        let _ = question;
        Err(ScriptError::not_allowed("app.response"))
    }

    /// Plays a system sound: 0 error, 1 warning, 2 question, 3 status, 4 default.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn beep(&self, sound: i32) -> Result<(), ScriptError> {
        let _ = sound;
        Err(ScriptError::not_allowed("app.beep"))
    }

    /// Opens an address in a browser.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn launch_url(&self, url: &str) -> Result<(), ScriptError> {
        let _ = url;
        Err(ScriptError::not_allowed("app.launchURL"))
    }

    /// Prints to the console or changes it.
    ///
    /// # Errors
    ///
    /// Any error is thrown in the script. The default refuses.
    fn console(&self, action: ConsoleAction<'_>) -> Result<(), ScriptError> {
        let _ = action;
        Err(ScriptError::not_allowed("console"))
    }
}

/// A host that refuses every effect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefusingHost;

impl ScriptHost for RefusingHost {}

/// A message that a script wants to show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Alert {
    /// The text.
    pub message: String,
    /// The title of the window, if the script gave one.
    pub title: Option<String>,
    /// The picture beside the text.
    pub icon: AlertIcon,
    /// The choices to offer.
    pub buttons: AlertButtons,
}

/// The picture beside an [`Alert`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum AlertIcon {
    /// Something failed.
    #[default]
    Error,
    /// Something may go wrong.
    Warning,
    /// The user must decide.
    Question,
    /// For information.
    Status,
}

/// The choices an [`Alert`] offers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum AlertButtons {
    /// Only OK.
    #[default]
    Ok,
    /// OK and Cancel.
    OkCancel,
    /// Yes and No.
    YesNo,
    /// Yes, No, and Cancel.
    YesNoCancel,
}

/// The button that closed an [`Alert`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlertAnswer {
    /// OK.
    Ok,
    /// Cancel.
    Cancel,
    /// No.
    No,
    /// Yes.
    Yes,
}

/// A question that a script wants to ask.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Question {
    /// The question.
    pub text: String,
    /// The title of the window, if the script gave one.
    pub title: Option<String>,
    /// The answer to start with.
    pub default: String,
    /// Whether to hide what is typed.
    pub is_password: bool,
    /// A label beside the answer.
    pub label: String,
}

/// What a script does with the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleAction<'a> {
    /// Prints one line.
    Print(&'a str),
    /// Opens the console window.
    Show,
    /// Closes the console window.
    Hide,
    /// Removes all lines.
    Clear,
}
