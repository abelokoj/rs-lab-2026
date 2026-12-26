//! Readers for every format except PDF.
//!
//! `fixed` holds formats whose pages are already laid out. `html` lays out HTML with CSS.
//! `books` turns electronic books, office files, and plain text into HTML chapters.

pub mod books;
mod error;
pub mod fixed;
pub mod html;
mod options;
mod template;
pub mod xfa;

pub use books::NotesPlacement;
pub use error::ReflowError;
pub use options::{OfficeOptions, OpenOptions, TrackedChanges};
pub use template::{
    TemplateError, TemplateValue, render_docx_template, render_docx_template_value,
    render_html_template, render_html_template_value,
};
pub use xfa::{XfaDocument, XfaField, XfaFieldKind};
