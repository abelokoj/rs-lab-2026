//! Shared document session state, snapshot-based undo/redo history, and JSON DTO helpers for
//! `rupdf-wasm`.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use rupdf::{Document, MetadataKey};
use rupdf_core::{Matrix, Quad, Rect};
use rupdf_display::{Destination, DestinationView, Link, LinkTarget, OutlineItem};
use rupdf_pdf::syntax::File as PdfFile;
use rupdf_pdf::syntax::write::{Compression, Garbage, StreamMode, WriteMode, WriteOptions};
use serde::Serialize;

use crate::error::{WasmError, WasmResult};

/// Snapshot-based undo/redo history for mutable PDF documents in WASM.
#[derive(Debug, Clone)]
pub struct PdfSnapshotHistory {
    steps: Vec<(String, PdfFile)>,
    position: usize,
    saved_position: usize,
}

impl PdfSnapshotHistory {
    /// Creates a new history starting from `initial`.
    #[must_use]
    pub fn new(initial: PdfFile) -> Self {
        Self {
            steps: vec![(String::new(), initial)],
            position: 0,
            saved_position: 0,
        }
    }

    /// Returns the current snapshot.
    #[must_use]
    pub fn current(&self) -> &PdfFile {
        &self.steps[self.position].1
    }

    /// Appends a new snapshot, truncating any redo branch ahead of `position`.
    pub fn push(&mut self, name: impl Into<String>, file: PdfFile) {
        self.steps.truncate(self.position + 1);
        self.steps.push((name.into(), file));
        self.position += 1;
        if self.saved_position > self.position {
            self.saved_position = usize::MAX;
        }
    }

    /// Returns whether an undo step is available.
    #[must_use]
    pub const fn can_undo(&self) -> bool {
        self.position > 0
    }

    /// Returns whether a redo step is available.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.position + 1 < self.steps.len()
    }

    /// Returns the name of the operation that [`Self::undo`] would undo.
    #[must_use]
    pub fn undo_name(&self) -> Option<&str> {
        (self.position > 0).then(|| self.steps[self.position].0.as_str())
    }

    /// Returns the name of the operation that [`Self::redo`] would redo.
    #[must_use]
    pub fn redo_name(&self) -> Option<&str> {
        self.steps
            .get(self.position + 1)
            .map(|(name, _)| name.as_str())
    }

    /// Steps back one edit and returns the restored snapshot.
    pub fn undo(&mut self) -> Option<&PdfFile> {
        self.position = self.position.checked_sub(1)?;
        Some(self.current())
    }

    /// Steps forward one edit and returns the replayed snapshot.
    pub fn redo(&mut self) -> Option<&PdfFile> {
        if self.position + 1 >= self.steps.len() {
            return None;
        }
        self.position += 1;
        Some(self.current())
    }

    /// Marks the current snapshot as saved.
    pub const fn mark_saved(&mut self) {
        self.saved_position = self.position;
    }

    /// Returns whether unsaved modifications exist.
    #[must_use]
    pub fn has_unsaved_changes(&self) -> bool {
        self.position != self.saved_position || self.current().is_changed()
    }
}

/// Shared mutable document session held by `Document`, `PDFDocument`, `PDFPage`, `PDFAnnotation`,
/// `PDFWidget`, `PDFObject`, and `OutlineIterator`.
#[derive(Debug)]
pub struct WasmDocState {
    /// Active document snapshot.
    pub document: Document,
    /// Optional undo/redo history for unlocked PDFs.
    pub history: Option<PdfSnapshotHistory>,
    /// Active operation label (`beginOperation` / `endOperation`).
    pub pending_operation: Option<String>,
}

impl WasmDocState {
    /// Wraps an opened [`Document`] in a shared state cell.
    #[must_use]
    pub fn new(document: Document) -> Arc<Mutex<Self>> {
        let history = document.pdf_file().cloned().map(PdfSnapshotHistory::new);
        Arc::new(Mutex::new(Self {
            document,
            history,
            pending_operation: None,
        }))
    }

    /// Returns a cloned [`PdfFile`] snapshot if this document is an unlocked PDF.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::RuPdf`] (`Error::NotPdf`) for non-PDF or locked documents.
    pub fn pdf_file(&self) -> WasmResult<PdfFile> {
        self.document
            .pdf_file()
            .cloned()
            .ok_or_else(|| WasmError::RuPdf(rupdf::Error::NotPdf))
    }

    /// Commits a new PDF snapshot into `history` and refreshes `document`.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if this document is not a PDF.
    pub fn commit_pdf(&mut self, file: PdfFile, op_name: &str) -> WasmResult<()> {
        let label = self
            .pending_operation
            .as_deref()
            .unwrap_or(op_name)
            .to_owned();
        if let Some(history) = &mut self.history {
            history.push(label, file.clone());
        } else {
            self.history = Some(PdfSnapshotHistory::new(file.clone()));
        }
        self.document = self.document.with_pdf_file(file)?;
        Ok(())
    }

    /// Synchronizes `document` with `history.current()` after undo/redo.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if this document is not a PDF.
    pub fn sync_from_history(&mut self) -> WasmResult<()> {
        if let Some(history) = &self.history {
            let current = history.current().clone();
            self.document = self.document.with_pdf_file(current)?;
        }
        Ok(())
    }
}

/// Converts a 6-element slice `[a, b, c, d, e, f]` into a [`Matrix`] (defaulting to identity).
#[must_use]
pub fn matrix_from_slice(values: &[f32]) -> Matrix {
    if values.len() >= 6 {
        Matrix::new(
            values[0], values[1], values[2], values[3], values[4], values[5],
        )
    } else {
        Matrix::IDENTITY
    }
}

/// Converts a 4-element slice `[x0, y0, x1, y1]` into a [`Rect`].
#[must_use]
pub fn rect_from_slice(values: &[f32]) -> Rect {
    if values.len() >= 4 {
        Rect::new(values[0], values[1], values[2], values[3])
    } else {
        Rect::INVALID
    }
}

/// Converts a [`Rect`] into `[x0, y0, x1, y1]`.
#[must_use]
pub const fn rect_to_array(r: Rect) -> [f32; 4] {
    [r.x0, r.y0, r.x1, r.y1]
}

/// Converts a [`Quad`] into `[ul_x, ul_y, ur_x, ur_y, ll_x, ll_y, lr_x, lr_y]`.
#[must_use]
pub const fn quad_to_array(q: Quad) -> [f32; 8] {
    [
        q.ul.x, q.ul.y, q.ur.x, q.ur.y, q.ll.x, q.ll.y, q.lr.x, q.lr.y,
    ]
}

/// Parses MuPDF/RuPDF metadata key strings into [`MetadataKey`].
#[must_use]
pub fn parse_metadata_key(key: &str) -> Option<MetadataKey> {
    match key.trim().to_ascii_lowercase().as_str() {
        "format" => Some(MetadataKey::Format),
        "encryption" => Some(MetadataKey::Encryption),
        "title" | "info:title" => Some(MetadataKey::Title),
        "author" | "info:author" => Some(MetadataKey::Author),
        "subject" | "info:subject" => Some(MetadataKey::Subject),
        "keywords" | "info:keywords" => Some(MetadataKey::Keywords),
        "creator" | "info:creator" => Some(MetadataKey::Creator),
        "producer" | "info:producer" => Some(MetadataKey::Producer),
        "creationdate" | "info:creationdate" => Some(MetadataKey::CreationDate),
        "moddate" | "modificationdate" | "info:moddate" => Some(MetadataKey::ModificationDate),
        "language" | "lang" => Some(MetadataKey::Language),
        _ => None,
    }
}

/// Parses comma-separated `mupdf.js` / `RuPDF` PDF save option strings into [`WriteOptions`].
#[must_use]
pub fn parse_pdf_write_options(raw: &str) -> WriteOptions {
    let mut opts = WriteOptions::default();
    for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (k, v) = token.split_once('=').unwrap_or((token, "yes"));
        let enabled = !matches!(v.to_ascii_lowercase().as_str(), "no" | "false" | "0");
        match k.to_ascii_lowercase().as_str() {
            "incremental" if enabled => opts.mode = WriteMode::Incremental,
            "snapshot" if enabled => opts.mode = WriteMode::Snapshot,
            "compress" | "deflate" if enabled => {
                opts.streams = StreamMode::Compress;
                opts.compression = Compression::Flate(6);
            }
            "decompress" | "expand" if enabled => opts.streams = StreamMode::Decompress,
            "pretty" if enabled => opts.pretty = true,
            "ascii" if enabled => opts.ascii = true,
            "linear" | "linearize" if enabled => opts.linearize = true,
            "clean" | "deterministic" if enabled => opts.deterministic = true,
            "use-objstms" | "object-streams" => opts.object_streams = enabled,
            "garbage" => {
                opts.garbage = match v {
                    "1" | "yes" | "true" => Garbage::Unused,
                    "2" | "compact" => Garbage::Compact,
                    "3" | "deduplicate" => Garbage::MergeDuplicates,
                    "4" | "streams" => Garbage::MergeStreams,
                    _ => Garbage::None,
                };
            }
            _ => {}
        }
    }
    opts
}

/// Serializable DTO for a link target or internal destination.
#[derive(Debug, Clone, Serialize)]
pub struct LinkTargetDto {
    /// Target kind (`"internal"`, `"uri"`, `"file"`, `"attachment"`, `"named"`, `"command"`, `"launch"`, `"script"`).
    pub kind: &'static str,
    /// URI or string payload if applicable.
    pub uri: Option<String>,
    /// 0-based page index if internal.
    pub page: Option<usize>,
    /// Internal view fit mode.
    pub view: Option<&'static str>,
    /// Optional x coordinate.
    pub x: Option<f32>,
    /// Optional y coordinate.
    pub y: Option<f32>,
    /// Optional zoom factor.
    pub zoom: Option<f32>,
    /// Optional fit rectangle.
    pub area: Option<[f32; 4]>,
}

impl LinkTargetDto {
    /// Converts a [`Destination`] into a [`LinkTargetDto`].
    #[must_use]
    pub fn from_destination(dest: Destination) -> Self {
        let (view, x, y, zoom, area) = match dest.view {
            DestinationView::Position { x, y, zoom } => ("xyz", x, y, zoom, None),
            DestinationView::Fit => ("fit", None, None, None, None),
            DestinationView::FitWidth(top) => ("fith", None, top, None, None),
            DestinationView::FitHeight(left) => ("fitv", left, None, None, None),
            DestinationView::FitArea(r) => ("fitr", None, None, None, Some(rect_to_array(r))),
            _ => ("fit", None, None, None, None),
        };
        Self {
            kind: "internal",
            uri: Some(format!("#page={}", dest.page + 1)),
            page: Some(dest.page),
            view: Some(view),
            x,
            y,
            zoom,
            area,
        }
    }

    /// Converts a [`LinkTarget`] into a [`LinkTargetDto`].
    #[must_use]
    pub fn from_target(target: &LinkTarget) -> Self {
        match target {
            LinkTarget::Internal(dest) => Self::from_destination(*dest),
            LinkTarget::Uri(uri) => Self {
                kind: "uri",
                uri: Some(uri.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::File { path, .. } => Self {
                kind: "file",
                uri: Some(path.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Attachment { name, .. } => Self {
                kind: "attachment",
                uri: Some(name.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Named(name) => Self {
                kind: "named",
                uri: Some(name.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Command(cmd) => Self {
                kind: "command",
                uri: Some(cmd.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Launch(target) => Self {
                kind: "launch",
                uri: Some(target.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            LinkTarget::Script(script) => Self {
                kind: "script",
                uri: Some(script.clone()),
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
            _ => Self {
                kind: "unknown",
                uri: None,
                page: None,
                view: None,
                x: None,
                y: None,
                zoom: None,
                area: None,
            },
        }
    }
}

/// Serializable DTO for a page [`Link`].
#[derive(Debug, Clone, Serialize)]
pub struct LinkDto {
    /// Bounds `[x0, y0, x1, y1]` in page space.
    pub bounds: [f32; 4],
    /// Destination details.
    pub target: LinkTargetDto,
}

impl LinkDto {
    /// Converts a [`Link`] into a [`LinkDto`].
    #[must_use]
    pub fn from_link(link: &Link) -> Self {
        let bounds = link
            .areas
            .iter()
            .fold(Rect::INVALID, |acc, q| acc.enclose(q.bounds()));
        let bounds = if bounds.is_valid() {
            rect_to_array(bounds)
        } else {
            [0.0; 4]
        };
        Self {
            bounds,
            target: LinkTargetDto::from_target(&link.target),
        }
    }
}

/// Serializable DTO for a document [`OutlineItem`] tree.
#[derive(Debug, Clone, Serialize)]
pub struct OutlineDto {
    /// Display title.
    pub title: String,
    /// Whether child entries are expanded by default.
    pub open: bool,
    /// Optional target destination.
    pub target: Option<LinkTargetDto>,
    /// Nested child outline entries.
    pub children: Vec<Self>,
}

impl OutlineDto {
    /// Recursively converts an [`OutlineItem`] into an [`OutlineDto`].
    #[must_use]
    pub fn from_item(item: &OutlineItem) -> Self {
        Self {
            title: item.title.clone(),
            open: item.open,
            target: item.target.as_ref().map(LinkTargetDto::from_target),
            children: item.children.iter().map(Self::from_item).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupdf::OpenOptions;
    use rupdf_pdf::syntax::{Dict, Edit};

    #[test]
    fn wasm_doc_state_supports_undo_and_redo() {
        let doc = Document::from_pdf_file(PdfFile::empty(), &OpenOptions::default());
        let state = WasmDocState::new(doc);
        {
            let mut guard = state.lock().expect("lock");
            let file = guard.pdf_file().expect("pdf");
            let mut edit = Edit::new(&file);
            edit.insert_page(0, Dict::new()).expect("insert");
            guard
                .commit_pdf(edit.commit(), "insert page")
                .expect("commit");
            assert_eq!(guard.document.page_count(), 1);
            assert!(guard.history.as_ref().expect("hist").can_undo());
            guard.history.as_mut().expect("hist").undo();
            guard.sync_from_history().expect("sync");
            assert_eq!(guard.document.page_count(), 0);
        }
    }
}
