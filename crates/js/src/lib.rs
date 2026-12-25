//! Runs `JavaScript` within limits, with host objects written in Rust and Acrobat's form functions.
//!
//! - [`Runtime`] is one isolated engine. [`Scope`] gives access to it while it runs.
//! - [`Value`] and [`Object`] carry data between Rust and scripts.
//! - [`Class`] shows a Rust type to scripts.
//! - [`ScriptHost`] is asked for every outside effect, and refuses all of them by default.
//!
//! The note `docs/design/javascript.md` explains what the limits cover and what they do not.

mod acrobat;
mod builtins;
mod class;
mod error;
mod guard;
mod helpers;
mod host;
mod meter;
mod regex;
mod runtime;
mod scope;
mod value;

pub use class::Class;
pub use error::ScriptError;
pub use host::{
    Alert, AlertAnswer, AlertButtons, AlertIcon, ConsoleAction, Question, RefusingHost, ScriptHost,
};
pub use runtime::Runtime;
pub use scope::Scope;
pub use value::{Object, Value};
