//! The error type of annotations and forms.

use std::error::Error;
use std::fmt;

use rupdf_codec::CodecError;
use rupdf_js::ScriptError;

use crate::syntax::SyntaxError;

/// Why an annotation or form operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InteractiveError {
    /// Reading or changing the file failed.
    Syntax(SyntaxError),
    /// The page is stored inside the page tree itself, so it cannot be changed.
    PageWithoutObject,
    /// The object is not an annotation, or no longer exists.
    NotAnAnnotation,
    /// The object is not a form field, or no longer exists.
    NotAField,
    /// The operation does not apply to this type of annotation or field.
    WrongType(&'static str),
    /// No field has this name.
    NoSuchField(String),
    /// Another field has this name already.
    NameTaken(String),
    /// The name is empty, or a part of it is.
    InvalidName(String),
    /// The field does not accept the value.
    InvalidValue {
        /// The full name of the field.
        field: String,
        /// What is wrong with the value.
        reason: &'static str,
    },
    /// The user may not change the field.
    ReadOnly(String),
    /// A font could not be embedded.
    Font(String),
    /// An image could not be used.
    Image(CodecError),
    /// Imported data is not in the expected format.
    InvalidData(&'static str),
    /// The script engine could not start, or a script reached a limit.
    Script(ScriptError),
}

impl fmt::Display for InteractiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(error) => error.fmt(f),
            Self::PageWithoutObject => f.write_str("the page has no object of its own"),
            Self::NotAnAnnotation => f.write_str("not an annotation"),
            Self::NotAField => f.write_str("not a form field"),
            Self::WrongType(what) => write!(f, "wrong type: {what}"),
            Self::NoSuchField(name) => write!(f, "there is no field named '{name}'"),
            Self::NameTaken(name) => write!(f, "a field named '{name}' exists already"),
            Self::InvalidName(name) => write!(f, "invalid field name '{name}'"),
            Self::InvalidValue { field, reason } => {
                write!(f, "invalid value for field '{field}': {reason}")
            }
            Self::ReadOnly(name) => write!(f, "field '{name}' is read-only"),
            Self::Font(what) => write!(f, "font cannot be embedded: {what}"),
            Self::Image(error) => write!(f, "image cannot be used: {error}"),
            Self::InvalidData(what) => write!(f, "invalid data: {what}"),
            Self::Script(error) => error.fmt(f),
        }
    }
}

impl Error for InteractiveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Syntax(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Script(error) => Some(error),
            _ => None,
        }
    }
}

impl From<SyntaxError> for InteractiveError {
    fn from(error: SyntaxError) -> Self {
        Self::Syntax(error)
    }
}

impl From<CodecError> for InteractiveError {
    fn from(error: CodecError) -> Self {
        Self::Image(error)
    }
}

impl From<ScriptError> for InteractiveError {
    fn from(error: ScriptError) -> Self {
        Self::Script(error)
    }
}
