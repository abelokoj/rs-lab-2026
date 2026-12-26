//! Settings shared by every reader.

use std::fmt;
use std::sync::Arc;

use rupdf_core::archive::Archive;
use rupdf_core::{Diagnostics, Limits};
use rupdf_display::Layout;
use rupdf_font::FontLibrary;

use crate::books::office::NotesPlacement;
use crate::books::text::LineMode;
use crate::fixed::svg::Rasterizer;

/// How tracked revisions (`w:ins` / `w:del` and ODF `text:tracked-changes`) are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TrackedChanges {
    /// Show the accepted result (insertions kept, deletions hidden).
    #[default]
    Accept,
    /// Show the original text before edits (insertions hidden, deletions kept).
    Reject,
    /// Render both insertions (underlined) and deletions (struck through) inline.
    ShowMarkup,
}

/// Options controlling how Office documents (`DOCX`, `PPTX`, `XLSX`, `ODT`, `ODP`, `ODS`, `HWPX`)
/// are converted into paginated HTML chapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct OfficeOptions {
    /// Where presentation speaker notes are placed (`PPTX`, `ODP`).
    pub notes: NotesPlacement,
    /// How tracked insertions and deletions are rendered (`DOCX`, `ODT`).
    pub tracked_changes: TrackedChanges,
    /// Whether review comments/annotations are appended as an end-of-document notes section.
    pub include_comments: bool,
    /// Whether hidden slides (`show="0"`) and hidden sheets are included instead of skipped.
    pub include_hidden: bool,
}

/// How a document is opened.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct OpenOptions {
    /// Limits on memory and nesting.
    pub limits: Limits,
    /// Fonts for text whose own font is missing.
    pub fonts: Arc<FontLibrary>,
    /// Files that a document without an archive of its own may refer to.
    ///
    /// Without it, such references are left out. Nothing is ever loaded from the network.
    pub resources: Option<Arc<dyn Archive>>,
    /// First layout of reflowable documents.
    pub layout: Layout,
    /// Collects warnings about damaged content.
    pub diagnostics: Diagnostics,
    /// Draws the inputs of SVG filters that compute with pixels, such as blurs.
    ///
    /// Without it, such filters are approximated and reported.
    pub rasterizer: Option<Arc<dyn Rasterizer>>,
    /// Line-wrapping mode for plain text documents (defaults to [`LineMode::PreserveLines`]).
    pub text_line_mode: LineMode,
    /// Options for Office formats (`DOCX`, `PPTX`, `XLSX`, `ODT`, `ODP`, `ODS`, `HWPX`).
    pub office: OfficeOptions,
}

impl fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenOptions")
            .field("limits", &self.limits)
            .field("has_resources", &self.resources.is_some())
            .field("layout", &self.layout)
            .field("has_rasterizer", &self.rasterizer.is_some())
            .field("text_line_mode", &self.text_line_mode)
            .field("office", &self.office)
            .finish_non_exhaustive()
    }
}
