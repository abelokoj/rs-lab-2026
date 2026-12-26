//! Readers for every format except PDF.
//!
//! `fixed` holds formats whose pages are already laid out. `html` lays out HTML with CSS.
//! `books` turns electronic books, office files, and plain text into HTML chapters.

pub mod books;
mod error;
pub mod fixed;
pub mod html;
mod options;

pub use books::NotesPlacement;
pub use error::ReflowError;
pub use options::{OfficeOptions, OpenOptions, TrackedChanges};
