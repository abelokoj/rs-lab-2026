//! Why a script, or a call into one, did not finish.

use std::error::Error;
use std::fmt;

/// An error from a script or from a host function.
///
/// A host function returns [`ScriptError::Thrown`] to throw an exception that the script can catch.
/// The limits and a cancellation cannot be caught by scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScriptError {
    /// The text is not a valid script, or uses a feature that is not supported.
    Syntax {
        /// The name given to the script.
        script: String,
        /// Line, from 1; 0 if unknown.
        line: u32,
        /// Column in characters, from 1; 0 if unknown.
        column: u32,
        /// What is wrong.
        message: String,
    },
    /// An exception that no script caught, or that a host function throws.
    Thrown {
        /// The name of the error, such as `TypeError`; empty if the thrown value is not an error.
        name: String,
        /// The message, or the thrown value as text.
        message: String,
        /// The line of the script, if the engine knows it.
        line: Option<u32>,
    },
    /// The script ran more steps than allowed.
    StepLimit,
    /// The script used more memory than allowed.
    MemoryLimit,
    /// Calls or objects were nested too deeply.
    DepthLimit,
    /// The work was cancelled from outside.
    Cancelled,
    /// The engine failed. This is a defect, not a fault of the script.
    Engine(String),
}

impl ScriptError {
    /// An exception with any name, such as Acrobat's `NotAllowedError`.
    #[must_use]
    pub fn thrown(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Thrown {
            name: name.into(),
            message: message.into(),
            line: None,
        }
    }

    /// An exception of the plain kind `Error`.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self::thrown("Error", message)
    }

    /// A `TypeError`, for a value of the wrong kind.
    #[must_use]
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::thrown("TypeError", message)
    }

    /// A `RangeError`, for a value outside the allowed range.
    #[must_use]
    pub fn range_error(message: impl Into<String>) -> Self {
        Self::thrown("RangeError", message)
    }

    /// The `NotAllowedError` for an effect that the host refuses.
    #[must_use]
    pub fn not_allowed(what: &str) -> Self {
        Self::thrown("NotAllowedError", format!("{what} is not allowed here"))
    }
}

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax {
                script,
                line: 0,
                message,
                ..
            } => write!(f, "{script}: {message}"),
            Self::Syntax {
                script,
                line,
                column: 0,
                message,
            } => {
                write!(f, "{script}:{line}: {message}")
            }
            Self::Syntax {
                script,
                line,
                column,
                message,
            } => {
                write!(f, "{script}:{line}:{column}: {message}")
            }
            Self::Thrown {
                name,
                message,
                line,
            } => {
                if !name.is_empty() {
                    write!(f, "{name}: ")?;
                }
                f.write_str(message)?;
                line.map_or(Ok(()), |line| write!(f, " (line {line})"))
            }
            Self::StepLimit => f.write_str("script ran too many steps"),
            Self::MemoryLimit => f.write_str("script used too much memory"),
            Self::DepthLimit => f.write_str("script nested calls or objects too deeply"),
            Self::Cancelled => f.write_str("script was cancelled"),
            Self::Engine(message) => write!(f, "script engine failed: {message}"),
        }
    }
}

impl Error for ScriptError {}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ScriptError>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_where_and_what() {
        let syntax = ScriptError::Syntax {
            script: "form".to_owned(),
            line: 3,
            column: 7,
            message: "unexpected ')'".to_owned(),
        };
        assert_eq!(syntax.to_string(), "form:3:7: unexpected ')'");
        assert_eq!(
            ScriptError::type_error("no field").to_string(),
            "TypeError: no field"
        );
    }
}
