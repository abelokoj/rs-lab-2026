//! Interactive sidebar panels: Outline, Thumbnails, Layers, Search, Annotations, Forms, Redaction,
//! Signatures, History, sandboxed `JavaScript` Console, and Color/Separations.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use rupdf::Document;
use rupdf_color::{ColorSpace, SeparationBehavior};
use rupdf_core::{CancelToken, Limits, Point, Quad, Rect};
use rupdf_display::{LinkTarget, OutlineItem, Usage};
use rupdf_js::{ConsoleAction, ScriptError, Value as JsValue};
use rupdf_pdf::PdfDocument;
use rupdf_pdf::content::{LayerAudience, LayerNode, LayerState, LayerVisibility, page_usage};
use rupdf_pdf::interactive::{
    ActionEffect, AnnotActionKind, Annotation, AnnotationEdit, AnnotationKind, Appearances,
    AttachmentIcon, Border, ChoiceSession, Color, CommitOutcome, FieldKind, FieldValue, Form,
    FormEdit, FormScriptHost, Interaction, KeystrokeInput, KeystrokeOutcome, LineEnding,
    OverlayFill, PageActionKind, RefusingFormHost, ScriptConfig, ScriptEngine, ScriptMode,
    SoundIcon, StampContent, StandardStamp, TextIcon, WritePolicy, annotations, delete_annotation,
    make_editable,
};
use rupdf_pdf::protect::{
    AttachmentCheck, ByteRangeCoverage, CertificateChain, ChainEnd, ChainProblem, KeySigner,
    RedactOptions, RedactOverlay, RedactionArea, RedactionReport, RevisionChange, RevisionInfo,
    SignOptions, SignatureReport, Signer, VerifyOptions, apply_redact_annotations, clear_signature,
    open_revision, redact, revisions, sign_document, verify, verify_text_absent,
};
use rupdf_pdf::resource::{Loader, LoaderOptions};
use rupdf_pdf::syntax::{Edit, File as PdfFile, ObjRef, OpenOptions as PdfOpenOptions};
use rupdf_stext::{SearchDirection, SearchHit, SearchOptions, StextOptions};

use crate::color_mode::DisplayColorSettings;
use crate::error::ViewerError;

/// Stack size (8 MiB) required by the dedicated `JavaScript` worker thread per `contracts.md`.
const JS_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

// =========================================================================
// 1. Undo / Redo Snapshot History
// =========================================================================

/// One named document state in the per-tab undo/redo timeline.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    /// Human-readable operation description (e.g. `"Add Highlight annotation"`).
    pub name: String,
    /// Immutable PDF snapshot produced by this step.
    pub file: PdfFile,
}

/// Chronological snapshot history supporting both incremental [`Edit`] commits and whole-file
/// transforms (redaction, signing, clearing signatures, page reorder/deletion) with direct step
/// jumping.
#[derive(Debug, Clone)]
pub struct SnapshotHistory {
    entries: Vec<HistoryEntry>,
    position: usize,
    saved_position: usize,
}

impl SnapshotHistory {
    /// Initializes history at the initial opened PDF `file`.
    #[must_use]
    pub fn new(file: PdfFile) -> Self {
        Self {
            entries: vec![HistoryEntry {
                name: "Opened document".to_owned(),
                file,
            }],
            position: 0,
            saved_position: 0,
        }
    }

    /// Returns the active PDF snapshot.
    #[must_use]
    pub fn current(&self) -> &PdfFile {
        &self.entries[self.position].file
    }

    /// Starts a new [`Edit`] based on the active snapshot.
    #[must_use]
    pub fn begin_edit(&self) -> Edit {
        Edit::new(self.current())
    }

    /// Commits `edit` as a named undo step, truncating any forward redo branch.
    pub fn commit_edit(&mut self, name: impl Into<String>, edit: Edit) -> &PdfFile {
        self.push_snapshot(name, edit.commit())
    }

    /// Records a whole-file snapshot `file` (e.g. from `redact` or `sign_document`) as a named step.
    pub fn push_snapshot(&mut self, name: impl Into<String>, file: PdfFile) -> &PdfFile {
        self.entries.truncate(self.position + 1);
        if self.saved_position > self.position {
            // The previously saved branch was overwritten; mark unsaved.
            self.saved_position = usize::MAX;
        }
        self.entries.push(HistoryEntry {
            name: name.into(),
            file,
        });
        self.position = self.entries.len() - 1;
        self.current()
    }

    /// Steps backward one operation, returning the restored snapshot if any.
    pub fn undo(&mut self) -> Option<&PdfFile> {
        if self.position == 0 {
            return None;
        }
        self.position -= 1;
        Some(self.current())
    }

    /// Steps forward one operation, returning the restored snapshot if any.
    pub fn redo(&mut self) -> Option<&PdfFile> {
        if self.position + 1 >= self.entries.len() {
            return None;
        }
        self.position += 1;
        Some(self.current())
    }

    /// Jumps directly to step `index` in the history panel.
    pub fn jump_to(&mut self, index: usize) -> Option<&PdfFile> {
        if index >= self.entries.len() {
            return None;
        }
        self.position = index;
        Some(self.current())
    }

    /// Returns `true` when at least one step can be undone.
    #[must_use]
    pub const fn can_undo(&self) -> bool {
        self.position > 0
    }

    /// Returns `true` when at least one undone step can be redone.
    #[must_use]
    pub const fn can_redo(&self) -> bool {
        self.position + 1 < self.entries.len()
    }

    /// Returns `true` when the active snapshot differs from the last saved position.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.position != self.saved_position
    }

    /// Marks the active snapshot as cleanly saved on disk.
    pub const fn mark_saved(&mut self) {
        self.saved_position = self.position;
    }

    /// Returns every entry in chronological order.
    #[must_use]
    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// Returns the index of the active snapshot.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.position
    }

    /// Name of the operation that [`Self::undo`] would undo.
    #[must_use]
    pub fn undo_name(&self) -> Option<&str> {
        (self.position > 0).then(|| self.entries[self.position].name.as_str())
    }

    /// Name of the operation that [`Self::redo`] would redo.
    #[must_use]
    pub fn redo_name(&self) -> Option<&str> {
        self.entries
            .get(self.position + 1)
            .map(|entry| entry.name.as_str())
    }
}

// =========================================================================
// 2. Outline / Table of Contents Panel
// =========================================================================

/// Flattened visible row inside [`OutlinePanel`].
#[derive(Debug, Clone, PartialEq)]
pub struct OutlineRow {
    /// Hierarchical path indices identifying this item across rebuilds.
    pub path: Vec<usize>,
    /// Nesting depth (`0` = top level).
    pub depth: usize,
    /// Display title.
    pub title: String,
    /// Optional navigation target.
    pub target: Option<LinkTarget>,
    /// Best-effort 0-based page number extracted from internal destinations.
    pub page_hint: Option<usize>,
    /// Whether this item has children.
    pub has_children: bool,
    /// Whether children are currently expanded.
    pub expanded: bool,
    /// Bold styling requested by the PDF outline item.
    pub bold: bool,
    /// Italic styling requested by the PDF outline item.
    pub italic: bool,
}

/// Interactive collapsible Table of Contents panel state.
#[derive(Debug, Clone, Default)]
pub struct OutlinePanel {
    items: Vec<OutlineItem>,
    expanded: HashSet<Vec<usize>>,
    rows: Vec<OutlineRow>,
    selected: usize,
}

impl OutlinePanel {
    /// Rebuilds the panel from a document's outline tree.
    pub fn load(&mut self, items: Vec<OutlineItem>) {
        self.items = items;
        self.expanded.clear();
        self.seed_expanded(&self.items.clone(), &mut Vec::new());
        self.selected = 0;
        self.rebuild_rows();
    }

    fn seed_expanded(&mut self, items: &[OutlineItem], prefix: &mut Vec<usize>) {
        for (idx, item) in items.iter().enumerate() {
            prefix.push(idx);
            if item.open && !item.children.is_empty() {
                self.expanded.insert(prefix.clone());
            }
            self.seed_expanded(&item.children, prefix);
            prefix.pop();
        }
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        let mut path = Vec::new();
        self.flatten(&self.items.clone(), 0, &mut path);
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
    }

    fn flatten(&mut self, items: &[OutlineItem], depth: usize, path: &mut Vec<usize>) {
        for (idx, item) in items.iter().enumerate() {
            path.push(idx);
            let has_children = !item.children.is_empty();
            let is_expanded = has_children && self.expanded.contains(path);
            let page_hint = match &item.target {
                Some(LinkTarget::Internal(dest)) => Some(dest.page),
                _ => None,
            };
            self.rows.push(OutlineRow {
                path: path.clone(),
                depth,
                title: item.title.clone(),
                target: item.target.clone(),
                page_hint,
                has_children,
                expanded: is_expanded,
                bold: item.bold,
                italic: item.italic,
            });
            if is_expanded {
                self.flatten(&item.children, depth + 1, path);
            }
            path.pop();
        }
    }

    /// Returns all currently visible flattened outline rows.
    #[must_use]
    pub fn rows(&self) -> &[OutlineRow] {
        &self.rows
    }

    /// Returns the index of the currently selected row.
    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    /// Selects a specific row index.
    pub fn select(&mut self, index: usize) {
        if index < self.rows.len() {
            self.selected = index;
        }
    }

    /// Moves selection down one row.
    pub fn select_next(&mut self) {
        if self.selected + 1 < self.rows.len() {
            self.selected += 1;
        }
    }

    /// Moves selection up one row.
    pub fn select_prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    /// Toggles expand/collapse state for row `index`.
    pub fn toggle_row(&mut self, index: usize) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        if !row.has_children {
            return;
        }
        let path = row.path.clone();
        if !self.expanded.remove(&path) {
            self.expanded.insert(path);
        }
        self.rebuild_rows();
    }

    /// Returns the [`LinkTarget`] of the currently selected row, if any.
    #[must_use]
    pub fn selected_target(&self) -> Option<&LinkTarget> {
        self.rows
            .get(self.selected)
            .and_then(|row| row.target.as_ref())
    }

    /// Returns the row index that best matches `current_page` (last heading at or before the page).
    #[must_use]
    pub fn active_row_for_page(&self, current_page: usize) -> Option<usize> {
        let mut best: Option<(usize, usize)> = None;
        for (idx, row) in self.rows.iter().enumerate() {
            if let Some(page) = row.page_hint
                && page <= current_page
                && best.is_none_or(|(_, best_page)| page >= best_page)
            {
                best = Some((idx, page));
            }
        }
        best.map(|(idx, _)| idx)
    }
}

// =========================================================================
// 3. Thumbnails Panel (with PDF page reorder & delete)
// =========================================================================

/// Interactive sidebar thumbnail strip supporting page selection, drag-reorder, and deletion.
#[derive(Debug, Clone, Default)]
pub struct ThumbnailPanel {
    /// Currently highlighted thumbnail page index.
    pub selected_page: usize,
    /// Vertical scroll offset inside the thumbnail strip in pixels.
    pub scroll_y: f32,
}

impl ThumbnailPanel {
    /// Reorders PDF pages by moving `from` to `to`, returning the new [`PdfFile`] snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if page indices are out of bounds or page tree editing fails.
    pub fn reorder_pdf_page(
        file: &PdfFile,
        from: usize,
        to: usize,
    ) -> Result<PdfFile, ViewerError> {
        let count = file.page_count();
        if from >= count || to >= count {
            return Err(ViewerError::InvalidState(format!(
                "cannot move page {from} to {to} in {count}-page document"
            )));
        }
        let mut order: Vec<usize> = (0..count).collect();
        let moved = order.remove(from);
        order.insert(to, moved);
        let mut edit = Edit::new(file);
        edit.rearrange_pages(&order)?;
        Ok(edit.commit())
    }

    /// Deletes `page` from a PDF document (refusing to delete the final remaining page).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if deleting the only remaining page or if the edit fails.
    pub fn delete_pdf_page(file: &PdfFile, page: usize) -> Result<PdfFile, ViewerError> {
        let count = file.page_count();
        if count <= 1 {
            return Err(ViewerError::InvalidState(
                "cannot delete the only page in a document".to_owned(),
            ));
        }
        if page >= count {
            return Err(ViewerError::InvalidState(format!(
                "page {page} out of range (count {count})"
            )));
        }
        let mut edit = Edit::new(file);
        edit.delete_page(page)?;
        Ok(edit.commit())
    }
}

// =========================================================================
// 4. Optional Content Groups (Layers) Panel
// =========================================================================

/// One flattened entry in the Optional Content Groups (OCG) sidebar tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerRow {
    /// Nesting depth (`0` = root).
    pub depth: usize,
    /// Display name of the layer or label heading.
    pub name: String,
    /// Indirect object reference if this row is a toggleable layer, or `None` for a label heading.
    pub id: Option<ObjRef>,
    /// Current visibility state (`None` for label headings).
    pub visibility: Option<LayerVisibility>,
    /// Whether this layer is listed in `/Locked` by the active configuration.
    pub locked: bool,
}

/// Optional Content Groups (OCG) panel managing PDF layer visibility, `/Configs`, `/Locked`,
/// `/RBGroups`, and [`LayerAudience`] rules.
#[derive(Debug, Clone, Default)]
pub struct LayersPanel {
    state: Option<LayerState>,
    file: Option<PdfFile>,
    config_index: usize,
    rows: Vec<LayerRow>,
}

impl LayersPanel {
    /// Initializes layer state from `document` (empty for non-PDFs or PDFs without `/OCProperties`).
    pub fn load_from_document(&mut self, document: &Document) {
        self.config_index = 0;
        self.file = document.pdf_file().cloned();
        self.state = document.as_pdf().map(|pdf| {
            let mut state = pdf.layers().clone();
            state.apply_system_locale();
            state
        });
        self.rebuild_rows();
    }

    /// Returns the active [`LayerState`] if the document defines any layers.
    #[must_use]
    pub fn layer_state(&self) -> Option<&LayerState> {
        self.state
            .as_ref()
            .filter(|state| !state.layers().is_empty())
    }

    /// Returns a mutable reference to the active [`LayerState`].
    pub fn layer_state_mut(&mut self) -> Option<&mut LayerState> {
        self.state
            .as_mut()
            .filter(|state| !state.layers().is_empty())
    }

    /// Returns all visible rows in the layers panel.
    #[must_use]
    pub fn rows(&self) -> &[LayerRow] {
        &self.rows
    }

    /// Returns the active configuration index (`0` = default `/D`, `1..` = `/Configs`).
    #[must_use]
    pub const fn active_configuration_index(&self) -> usize {
        self.config_index
    }

    /// Returns the display names of available layer configurations (`/D` + `/Configs`).
    #[must_use]
    pub fn configuration_names(&self) -> Vec<String> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        state
            .layers()
            .configurations()
            .iter()
            .enumerate()
            .map(|(i, cfg)| {
                cfg.name.clone().unwrap_or_else(|| {
                    if i == 0 {
                        "Default".to_owned()
                    } else {
                        format!("Configuration {i}")
                    }
                })
            })
            .collect()
    }

    /// Switches to configuration `index`, respecting its `/BaseState`, `/ON`, `/OFF`, and `/Locked`.
    pub fn select_configuration(&mut self, index: usize) -> bool {
        let Some(state) = &mut self.state else {
            return false;
        };
        if state.select_configuration(index) {
            self.config_index = index;
            self.rebuild_rows();
            true
        } else {
            false
        }
    }

    /// Toggles layer `id`, refusing changes to `/Locked` layers and enforcing `/RBGroups`
    /// mutual exclusion automatically via [`LayerState::set_visibility`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] when `id` is locked by the active configuration.
    pub fn toggle_layer(&mut self, id: ObjRef) -> Result<LayerVisibility, ViewerError> {
        let Some(state) = &mut self.state else {
            return Err(ViewerError::InvalidState(
                "document has no optional content layers".to_owned(),
            ));
        };
        if state
            .configuration()
            .is_some_and(|cfg| cfg.locked.contains(&id))
        {
            return Err(ViewerError::InvalidState(
                "layer is locked by the active PDF configuration".to_owned(),
            ));
        }
        let current = state.visibility(id).ok_or_else(|| {
            ViewerError::InvalidState(format!("unknown layer object {}", id.number))
        })?;
        let next = match current {
            LayerVisibility::Shown => LayerVisibility::Hidden,
            LayerVisibility::Hidden => LayerVisibility::Shown,
        };
        state.set_visibility(id, next);
        self.rebuild_rows();
        Ok(next)
    }

    /// Updates [`LayerAudience`] (zoom magnification, reader BCP-47 languages, or user names) used
    /// for automatic PDF `/Usage` rules.
    pub fn set_audience(&mut self, audience: LayerAudience) {
        if let Some(state) = &mut self.state {
            state.set_audience(audience);
            self.rebuild_rows();
        }
    }

    /// Updates magnification `zoom` (`1.0` = `100%`) and seeds system locale languages on the
    /// active [`LayerState`], returning `true` when any layer's effective `Usage::View` visibility
    /// changed.
    pub fn set_zoom(&mut self, file: Option<&PdfFile>, zoom: f32) -> bool {
        if let Some(pdf_file) = file {
            self.file = Some(pdf_file.clone());
        }
        let Some(state) = &mut self.state else {
            return false;
        };
        if state.layers().is_empty() {
            return false;
        }
        let had_no_languages = state.audience().languages.is_empty();
        let before: Vec<Option<LayerVisibility>> = state
            .layers()
            .layers()
            .iter()
            .map(|layer| Self::layer_row_visibility(state, self.file.as_ref(), layer.id))
            .collect();
        state.apply_system_locale();
        let prev_zoom = state.audience().zoom;
        state.set_zoom(Some(zoom));
        let after: Vec<Option<LayerVisibility>> = state
            .layers()
            .layers()
            .iter()
            .map(|layer| Self::layer_row_visibility(state, self.file.as_ref(), layer.id))
            .collect();
        let changed = after != before;
        if changed
            || prev_zoom != state.audience().zoom
            || (had_no_languages && !state.audience().languages.is_empty())
        {
            self.rebuild_rows();
        }
        changed
    }

    fn layer_row_visibility(
        state: &LayerState,
        file: Option<&PdfFile>,
        id: ObjRef,
    ) -> Option<LayerVisibility> {
        file.and_then(|pdf_file| state.effective_visibility(pdf_file, id, Usage::View))
            .or_else(|| state.visibility(id))
    }

    /// Rebuilds the flattened [`LayerRow`] list from the current [`LayerState`].
    pub fn rebuild_rows(&mut self) {
        self.rows.clear();
        let Some(state) = &self.state else {
            return;
        };
        if state.layers().is_empty() {
            return;
        }
        let file = self.file.as_ref();
        let locked: HashSet<ObjRef> = state
            .configuration()
            .map(|cfg| cfg.locked.iter().copied().collect())
            .unwrap_or_default();

        if let Some(cfg) = state.configuration()
            && !cfg.tree.is_empty()
        {
            Self::flatten_nodes(state, file, &locked, &cfg.tree, 0, &mut self.rows);
            return;
        }
        for layer in state.layers().layers() {
            self.rows.push(LayerRow {
                depth: 0,
                name: if layer.name.is_empty() {
                    format!("Layer {}", layer.id.number)
                } else {
                    layer.name.clone()
                },
                id: Some(layer.id),
                visibility: Self::layer_row_visibility(state, file, layer.id),
                locked: locked.contains(&layer.id),
            });
        }
    }

    fn flatten_nodes(
        state: &LayerState,
        file: Option<&PdfFile>,
        locked: &HashSet<ObjRef>,
        nodes: &[LayerNode],
        depth: usize,
        out: &mut Vec<LayerRow>,
    ) {
        for node in nodes {
            match node {
                LayerNode::Layer { id, children } => {
                    let name = state
                        .layers()
                        .layer(*id)
                        .map(|l| l.name.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("Layer {}", id.number));
                    out.push(LayerRow {
                        depth,
                        name,
                        id: Some(*id),
                        visibility: Self::layer_row_visibility(state, file, *id),
                        locked: locked.contains(id),
                    });
                    Self::flatten_nodes(state, file, locked, children, depth + 1, out);
                }
                LayerNode::Label { text, children } => {
                    out.push(LayerRow {
                        depth,
                        name: text.clone(),
                        id: None,
                        visibility: None,
                        locked: false,
                    });
                    Self::flatten_nodes(state, file, locked, children, depth + 1, out);
                }
            }
        }
    }
}

// =========================================================================
// 5. Live Parallel Search Panel
// =========================================================================

/// Live full-document parallel search panel state (`/` / `?` / `Ctrl+F` / `n` / `N`).
#[derive(Debug, Clone)]
pub struct SearchPanel {
    /// Active search input string.
    pub query: String,
    /// Structured text search options (case, diacritics, whole words, regex/exact/text, flatten).
    pub options: SearchOptions,
    /// Search stepping direction (`Forward` for `/`, `Backward` for `?`).
    pub direction: SearchDirection,
    /// All hits across the document in page order.
    pub hits: Vec<SearchHit>,
    /// Index into `hits` for the currently focused match.
    pub active_hit: Option<usize>,
    /// Validation or cancellation message from the last search run.
    pub status_message: Option<String>,
    /// Whether the search query text box currently holds keyboard focus.
    pub input_focused: bool,
}

impl Default for SearchPanel {
    fn default() -> Self {
        Self {
            query: String::new(),
            options: SearchOptions {
                ignore_case: true,
                ..SearchOptions::default()
            },
            direction: SearchDirection::Forward,
            hits: Vec::new(),
            active_hit: None,
            status_message: None,
            input_focused: false,
        }
    }
}

impl SearchPanel {
    /// Executes a parallel search across every page of `document` via
    /// [`Document::search_all_with`], focusing the first hit on or after `current_page` (or before
    /// when searching backward).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the needle is invalid or search is cancelled.
    pub fn execute(
        &mut self,
        document: &Document,
        current_page: usize,
        cancel: &CancelToken,
    ) -> Result<usize, ViewerError> {
        self.hits.clear();
        self.active_hit = None;
        self.status_message = None;

        if self.query.trim().is_empty() {
            return Ok(0);
        }

        let hits = document.search_all_with(
            [self.query.as_str()],
            &self.options,
            &StextOptions::default(),
            cancel,
        );
        match hits {
            Ok(found) => {
                let count = found.len();
                self.hits = found;
                if count > 0 {
                    let initial = match self.direction {
                        SearchDirection::Forward => self
                            .hits
                            .iter()
                            .position(|hit| hit.page >= current_page)
                            .unwrap_or(0),
                        SearchDirection::Backward => self
                            .hits
                            .iter()
                            .rposition(|hit| hit.page <= current_page)
                            .unwrap_or(count - 1),
                    };
                    self.active_hit = Some(initial);
                    self.status_message = Some(format!("{count} matches"));
                } else {
                    self.status_message = Some("No matches".to_owned());
                }
                Ok(count)
            }
            Err(err) => {
                self.status_message = Some(err.to_string());
                Err(ViewerError::Document(err))
            }
        }
    }

    /// Steps to the next hit in [`Self::direction`] (wrapping around the document).
    pub fn step_next(&mut self) -> Option<&SearchHit> {
        match self.direction {
            SearchDirection::Forward => self.step_forward(),
            SearchDirection::Backward => self.step_backward(),
        }
    }

    /// Steps to the previous hit opposite to [`Self::direction`] (wrapping around).
    pub fn step_prev(&mut self) -> Option<&SearchHit> {
        match self.direction {
            SearchDirection::Forward => self.step_backward(),
            SearchDirection::Backward => self.step_forward(),
        }
    }

    /// Advances forward in reading order (`n` when searching forward).
    pub fn step_forward(&mut self) -> Option<&SearchHit> {
        if self.hits.is_empty() {
            return None;
        }
        let next = match self.active_hit {
            Some(idx) => (idx + 1) % self.hits.len(),
            None => 0,
        };
        self.active_hit = Some(next);
        self.hits.get(next)
    }

    /// Steps backward in reading order (`N` when searching forward).
    pub fn step_backward(&mut self) -> Option<&SearchHit> {
        if self.hits.is_empty() {
            return None;
        }
        let prev = match self.active_hit {
            Some(0) | None => self.hits.len() - 1,
            Some(idx) => idx - 1,
        };
        self.active_hit = Some(prev);
        self.hits.get(prev)
    }

    /// Returns the currently focused search hit, if any.
    #[must_use]
    pub fn current_hit(&self) -> Option<&SearchHit> {
        self.active_hit.and_then(|idx| self.hits.get(idx))
    }

    /// Returns all `(hit_index, &SearchHit)` belonging to `page`.
    #[must_use]
    pub fn hits_on_page(&self, page: usize) -> Vec<(usize, &SearchHit)> {
        self.hits
            .iter()
            .enumerate()
            .filter(|(_, hit)| hit.page == page)
            .collect()
    }

    /// Clears current search results and query.
    pub fn clear(&mut self) {
        self.query.clear();
        self.hits.clear();
        self.active_hit = None;
        self.status_message = None;
        self.input_focused = false;
    }
}

// =========================================================================
// 6. Annotations Panel (All 28 PDF 2.0 Types)
// =========================================================================

/// Editable properties for creating or modifying a PDF annotation.
#[derive(Debug, Clone)]
pub struct AnnotationSpec {
    /// Target PDF annotation kind (any of the 28 ISO 32000-2 types except `Widget`).
    pub kind: AnnotationKind,
    /// Bounding rectangle in PDF default user space (origin bottom-left, y up).
    pub pdf_rect: Rect,
    /// Annotation text contents (`/Contents`).
    pub contents: String,
    /// Author name (`/T`).
    pub author: String,
    /// Main color (`/C`).
    pub color: Option<Color>,
    /// Interior fill color (`/IC`) for shapes and line endings.
    pub interior_color: Option<Color>,
    /// Opacity in `0.0..=1.0` (`/CA`, `/ca`).
    pub opacity: f32,
    /// Border width, style, dashes, and cloudy effect.
    pub border: Border,
    /// Start and end line endings for `Line`/`PolyLine`/`FreeText` callouts.
    pub line_endings: (LineEnding, LineEnding),
    /// Line endpoints in PDF user space (for `Line`).
    pub line_points: Option<(Point, Point)>,
    /// Markup quadrilaterals in PDF user space (for `Highlight`/`Underline`/`StrikeOut`/`Squiggly`/`Redact`).
    pub quads: Vec<Quad>,
    /// Freehand ink strokes in PDF user space (for `Ink`).
    pub ink_strokes: Vec<Vec<Point>>,
    /// Polygon / polyline vertices in PDF user space.
    pub vertices: Vec<Point>,
    /// Optional note icon (`Text`).
    pub text_icon: TextIcon,
    /// Optional file attachment icon (`FileAttachment`).
    pub attachment_icon: AttachmentIcon,
    /// Optional sound icon (`Sound`).
    pub sound_icon: SoundIcon,
    /// Standard rubber stamp preset (`Stamp`).
    pub standard_stamp: StandardStamp,
    /// Redaction overlay label (`Redact`).
    pub overlay_text: Option<String>,
}

impl Default for AnnotationSpec {
    fn default() -> Self {
        Self {
            kind: AnnotationKind::Text,
            pdf_rect: Rect::new(72.0, 680.0, 92.0, 700.0),
            contents: String::new(),
            author: "RuPDF User".to_owned(),
            color: Some(Color::Rgb([1.0, 0.9, 0.25])),
            interior_color: None,
            opacity: 1.0,
            border: Border::default(),
            line_endings: (LineEnding::None, LineEnding::OpenArrow),
            line_points: None,
            quads: Vec::new(),
            ink_strokes: Vec::new(),
            vertices: Vec::new(),
            text_icon: TextIcon::Note,
            attachment_icon: AttachmentIcon::PushPin,
            sound_icon: SoundIcon::Speaker,
            standard_stamp: StandardStamp::Approved,
            overlay_text: None,
        }
    }
}

/// Summary of an annotation on the current page shown in [`AnnotationsPanel`].
#[derive(Debug, Clone)]
pub struct AnnotationSummary {
    /// 0-based page index.
    pub page: usize,
    /// Index inside the page's `/Annots` array.
    pub index: usize,
    /// Indirect object reference if present.
    pub id: Option<ObjRef>,
    /// Recognized PDF 2.0 annotation kind.
    pub kind: Option<AnnotationKind>,
    /// Subtype display name.
    pub subtype_name: String,
    /// Author (`/T`) if present.
    pub author: String,
    /// Text contents (`/Contents`).
    pub contents: String,
    /// Rectangle in PDF default user space.
    pub pdf_rect: Rect,
    /// Opacity (`0.0..=1.0`).
    pub opacity: f32,
}

/// Interactive Annotation workbench panel (`a`).
#[derive(Debug, Clone, Default)]
pub struct AnnotationsPanel {
    /// Active creation tool kind.
    pub active_tool: Option<AnnotationKind>,
    /// Default spec used when creating a new annotation from the panel or canvas.
    pub draft: AnnotationSpec,
    /// Annotations listed on the active page.
    pub page_annotations: Vec<AnnotationSummary>,
    /// Currently selected annotation index inside [`Self::page_annotations`].
    pub selected: Option<usize>,
}

impl AnnotationsPanel {
    /// Refreshes the list of annotations on `page` from `file`.
    pub fn refresh(&mut self, file: &PdfFile, page: usize) {
        self.page_annotations.clear();
        if let Ok(list) = annotations(file, page) {
            for annot in list {
                self.page_annotations.push(AnnotationSummary {
                    page: annot.page(),
                    index: annot.index(),
                    id: annot.id(),
                    kind: annot.kind(),
                    subtype_name: annot.subtype().to_text().into_owned(),
                    author: annot
                        .dict()
                        .get("T")
                        .and_then(|obj| file.resolve(obj).as_string().map(|s| s.to_text()))
                        .unwrap_or_default(),
                    contents: annot.contents(),
                    pdf_rect: annot.rect(),
                    opacity: annot.opacity(),
                });
            }
        }
        if let Some(sel) = self.selected
            && sel >= self.page_annotations.len()
        {
            self.selected = self.page_annotations.len().checked_sub(1);
        }
    }

    /// Creates a new annotation on `page` using `spec`, regenerates its appearance stream, and
    /// returns `(new_file, annot_id)`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if annotation creation or appearance synthesis fails.
    pub fn create_annotation(
        file: &PdfFile,
        page: usize,
        spec: &AnnotationSpec,
    ) -> Result<(PdfFile, ObjRef), ViewerError> {
        let mut edit = Edit::new(file);
        let mut appearances = Appearances::new(LoaderOptions::default());
        let mut annot = AnnotationEdit::create(&mut edit, page, spec.kind, spec.pdf_rect)?;
        apply_annotation_spec(&mut annot, spec, &mut appearances)?;
        let id = annot.finish(&mut appearances)?;
        appearances.finish(&mut edit)?;
        Ok((edit.commit(), id))
    }

    /// Updates an existing annotation identified by `(page, annot_index)`, giving it an indirect
    /// object first via [`make_editable`] if needed, regenerating appearances, and returning the
    /// updated [`PdfFile`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the annotation cannot be located or updated.
    pub fn update_annotation(
        file: &PdfFile,
        page: usize,
        annot_index: usize,
        spec: &AnnotationSpec,
    ) -> Result<PdfFile, ViewerError> {
        let mut edit = Edit::new(file);
        let id = make_editable(&mut edit, page, annot_index)?;
        let mut appearances = Appearances::new(LoaderOptions::default());
        let mut annot = AnnotationEdit::new(&mut edit, id)?;
        annot.set_rect(spec.pdf_rect);
        apply_annotation_spec(&mut annot, spec, &mut appearances)?;
        let _ = annot.finish(&mut appearances)?;
        appearances.finish(&mut edit)?;
        Ok(edit.commit())
    }

    /// Deletes the annotation at `(page, annot_index)` along with its popup window and replies.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the annotation does not exist or deletion fails.
    pub fn remove_annotation(
        file: &PdfFile,
        page: usize,
        annot_index: usize,
    ) -> Result<PdfFile, ViewerError> {
        let mut edit = Edit::new(file);
        let id = make_editable(&mut edit, page, annot_index)?;
        delete_annotation(&mut edit, page, id)?;
        Ok(edit.commit())
    }
}

fn apply_annotation_spec(
    annot: &mut AnnotationEdit<'_>,
    spec: &AnnotationSpec,
    appearances: &mut Appearances,
) -> Result<(), ViewerError> {
    if !spec.contents.is_empty() {
        annot.set_contents(&spec.contents);
    }
    if !spec.author.is_empty() {
        annot.set_author(&spec.author);
    }
    annot.set_color(spec.color);
    annot.set_interior_color(spec.interior_color);
    annot.set_opacity(spec.opacity);
    annot.set_border(&spec.border);

    match spec.kind {
        AnnotationKind::Text => {
            annot.set_icon(spec.text_icon.name());
        }
        AnnotationKind::FileAttachment => {
            annot.set_icon(spec.attachment_icon.name());
        }
        AnnotationKind::Sound => {
            annot.set_icon(spec.sound_icon.name());
        }
        AnnotationKind::Stamp => {
            annot.set_stamp(&StampContent::Standard(spec.standard_stamp), appearances)?;
        }
        AnnotationKind::Line => {
            let (p0, p1) = spec.line_points.unwrap_or((
                Point::new(spec.pdf_rect.x0, spec.pdf_rect.y0),
                Point::new(spec.pdf_rect.x1, spec.pdf_rect.y1),
            ));
            annot.set_line(p0, p1);
            annot.set_line_endings(spec.line_endings.0, spec.line_endings.1);
        }
        AnnotationKind::Polygon | AnnotationKind::PolyLine => {
            let verts = if spec.vertices.is_empty() {
                vec![
                    Point::new(spec.pdf_rect.x0, spec.pdf_rect.y0),
                    Point::new(spec.pdf_rect.x1, spec.pdf_rect.y0),
                    Point::new(spec.pdf_rect.x1, spec.pdf_rect.y1),
                    Point::new(spec.pdf_rect.x0, spec.pdf_rect.y1),
                ]
            } else {
                spec.vertices.clone()
            };
            annot.set_vertices(&verts);
            if spec.kind == AnnotationKind::PolyLine {
                annot.set_line_endings(spec.line_endings.0, spec.line_endings.1);
            }
        }
        AnnotationKind::Highlight
        | AnnotationKind::Underline
        | AnnotationKind::Squiggly
        | AnnotationKind::StrikeOut => {
            let quads = if spec.quads.is_empty() {
                vec![Quad::from_rect(spec.pdf_rect)]
            } else {
                spec.quads.clone()
            };
            annot.set_quads(&quads);
        }
        AnnotationKind::Ink => {
            let strokes = if spec.ink_strokes.is_empty() {
                vec![vec![
                    Point::new(spec.pdf_rect.x0, spec.pdf_rect.y0),
                    Point::new(spec.pdf_rect.x1, spec.pdf_rect.y1),
                ]]
            } else {
                spec.ink_strokes.clone()
            };
            annot.set_ink(&strokes);
        }
        AnnotationKind::Redact => {
            let quads = if spec.quads.is_empty() {
                vec![Quad::from_rect(spec.pdf_rect)]
            } else {
                spec.quads.clone()
            };
            annot.set_quads(&quads);
            annot.set_overlay(spec.overlay_text.as_deref(), OverlayFill::Once);
        }
        _ => {}
    }
    Ok(())
}

// =========================================================================
// 7. AcroForm Fields Panel
// =========================================================================

/// Summary of one terminal PDF `AcroForm` field displayed in [`FormsPanel`].
#[derive(Debug, Clone)]
pub struct FormFieldSummary {
    /// Object reference of the field dictionary, if indirect.
    pub id: Option<ObjRef>,
    /// Fully qualified field name.
    pub full_name: String,
    /// Optional tooltip / alternate name (`/TU`).
    pub alternate_name: Option<String>,
    /// Field kind (`Text`, `CheckBox`, `RadioGroup`, `PushButton`, `ComboBox`, `ListBox`,
    /// `Signature`).
    pub kind: Option<FieldKind>,
    /// Current field value.
    pub value: FieldValue,
    /// Whether the field is read-only.
    pub read_only: bool,
    /// Whether the field is required.
    pub required: bool,
    /// Maximum length constraint (`/MaxLen`) for text fields.
    pub max_len: Option<usize>,
    /// Number of widget annotations representing this field.
    pub widget_count: usize,
    /// 0-based page of the first widget, if known.
    pub first_page: Option<usize>,
    /// Choice option labels for combo/list boxes.
    pub options: Vec<String>,
}

/// Interactive `AcroForm` panel & UI-less form interaction state.
#[derive(Debug, Clone, Default)]
pub struct FormsPanel {
    /// Every terminal form field discovered in `/AcroForm`.
    pub fields: Vec<FormFieldSummary>,
    /// Selected index inside [`Self::fields`].
    pub selected: Option<usize>,
    /// Live UI-less hover/press/focus/text-edit controller.
    pub interaction: Interaction,
    /// Open choice selection session for a combo or list box widget, if any.
    pub active_choice: Option<ChoiceSession>,
}

impl FormsPanel {
    /// Reloads all terminal form fields from `file`.
    pub fn refresh(&mut self, file: &PdfFile) {
        self.fields.clear();
        let form = Form::new(file);
        for field in form.fields() {
            if !field.is_terminal() {
                continue;
            }
            let widgets = field.widgets();
            let first_page = widgets.first().and_then(|w| w.page());
            self.fields.push(FormFieldSummary {
                id: field.id(),
                full_name: field.full_name().to_owned(),
                alternate_name: field.alternate_name(),
                kind: field.kind(),
                value: field.value(),
                read_only: field.is_read_only(),
                required: field.is_required(),
                max_len: field.max_len(),
                widget_count: widgets.len(),
                first_page,
                options: field.options().into_iter().map(|opt| opt.label).collect(),
            });
        }
        if let Some(sel) = self.selected
            && sel >= self.fields.len()
        {
            self.selected = self.fields.len().checked_sub(1);
        }
    }

    /// Sets a field's value directly (without JS), enforcing read-only flags and rebuilding its
    /// widget appearance stream.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the field is read-only, invalid, or appearance generation fails.
    pub fn set_field_value_no_js(
        file: &PdfFile,
        field_id: ObjRef,
        value: &FieldValue,
    ) -> Result<PdfFile, ViewerError> {
        let mut edit = Edit::new(file);
        let mut appearances = Appearances::new(LoaderOptions::default());
        FormEdit::new(&mut edit).set_value(
            field_id,
            value,
            WritePolicy::EnforceReadOnly,
            &mut appearances,
        )?;
        appearances.finish(&mut edit)?;
        Ok(edit.commit())
    }

    /// Resets all non-signature form fields to their default values (`/DV`).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if form reset fails.
    pub fn reset_all_fields(file: &PdfFile) -> Result<PdfFile, ViewerError> {
        let excluded_owned: Vec<String> = Form::new(file)
            .fields()
            .into_iter()
            .filter(|f| {
                f.is_terminal()
                    && matches!(f.kind(), Some(FieldKind::Signature | FieldKind::PushButton))
            })
            .map(|f| f.full_name().to_owned())
            .collect();
        let excluded_refs: Vec<&str> = excluded_owned.iter().map(String::as_str).collect();
        let scope = if excluded_refs.is_empty() {
            rupdf_pdf::interactive::ResetScope::All
        } else {
            rupdf_pdf::interactive::ResetScope::Exclude(&excluded_refs)
        };
        let mut edit = Edit::new(file);
        let mut appearances = Appearances::new(LoaderOptions::default());
        let _ = FormEdit::new(&mut edit).reset(scope, &mut appearances)?;
        appearances.finish(&mut edit)?;
        Ok(edit.commit())
    }
}

// =========================================================================
// 8. True Redaction Panel
// =========================================================================

/// Interactive Redaction panel (`R`) for marking areas, configuring removal policies, applying
/// permanent redactions, and verifying text absence.
#[derive(Debug, Clone, Default)]
pub struct RedactionPanel {
    /// Queued redaction areas (in page space) awaiting permanent application.
    pub pending_areas: Vec<RedactionArea>,
    /// Active redaction policy options (text/image/graphics/annotations/scrub/verify).
    pub options: RedactOptions,
    /// Optional overlay text applied to newly marked redaction areas.
    pub overlay_label: String,
    /// Most recent redaction report after applying redactions.
    pub last_report: Option<RedactionReport>,
    /// Most recent post-redaction verification status (`Ok(())` or error string).
    pub verification_status: Option<Result<(), String>>,
}

impl RedactionPanel {
    /// Queues a rectangular page-space redaction area on `page`.
    pub fn mark_rect(&mut self, page: usize, rect: Rect) {
        let mut area = RedactionArea::rect(page, rect);
        if !self.overlay_label.is_empty() {
            area = area.with_overlay(RedactOverlay::with_text(
                [0.0, 0.0, 0.0],
                self.overlay_label.clone(),
                [1.0, 1.0, 1.0],
            ));
        }
        self.pending_areas.push(area);
    }

    /// Queues a multi-quad page-space redaction area (e.g. from text selection or search hit).
    pub fn mark_quads(&mut self, page: usize, quads: Vec<Quad>) {
        if quads.is_empty() {
            return;
        }
        let mut area = RedactionArea::quads(page, quads);
        if !self.overlay_label.is_empty() {
            area = area.with_overlay(RedactOverlay::with_text(
                [0.0, 0.0, 0.0],
                self.overlay_label.clone(),
                [1.0, 1.0, 1.0],
            ));
        }
        self.pending_areas.push(area);
    }

    /// Removes all queued (not yet applied) redaction areas.
    pub fn clear_pending(&mut self) {
        self.pending_areas.clear();
    }

    /// Permanently applies both queued [`Self::pending_areas`] and any `/Subtype /Redact`
    /// annotations already stored in `file`, returning the cleanly rewritten [`PdfFile`] and
    /// [`RedactionReport`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if redaction fails, verification detects remaining text, or work is
    /// cancelled.
    pub fn apply_redactions(
        &mut self,
        file: &PdfFile,
        loader: &Loader,
        cancel: &CancelToken,
    ) -> Result<(PdfFile, RedactionReport), ViewerError> {
        let mut current = file.clone();
        let mut combined = RedactionReport::default();

        if !self.pending_areas.is_empty() {
            let (next_file, report) =
                redact(&current, loader, &self.pending_areas, &self.options, cancel)?;
            current = next_file;
            merge_redaction_report(&mut combined, report);
            self.pending_areas.clear();
        }

        // Also apply any `/Subtype /Redact` annotations present in the PDF.
        let has_redact_annots = (0..current.page_count()).any(|page| {
            annotations(&current, page).is_ok_and(|list| {
                list.iter()
                    .any(|annot| annot.kind() == Some(AnnotationKind::Redact))
            })
        });
        if has_redact_annots {
            let check_loader = loader.with_file(current.clone());
            let (next_file, report) =
                apply_redact_annotations(&current, &check_loader, &self.options, cancel)?;
            current = next_file;
            merge_redaction_report(&mut combined, report);
        }

        // Verify removed terms are absent.
        if !combined.removed_text.is_empty() || !self.options.extra_terms.is_empty() {
            let mut terms = combined.removed_text.clone();
            terms.extend(self.options.extra_terms.iter().cloned());
            let check_loader = loader.with_file(current.clone());
            let att = if self.options.scrub_attachments {
                AttachmentCheck::Include
            } else {
                AttachmentCheck::Skip
            };
            match verify_text_absent(&current, &check_loader, &terms, att, cancel) {
                Ok(()) => self.verification_status = Some(Ok(())),
                Err(err) => {
                    self.verification_status = Some(Err(err.to_string()));
                    return Err(ViewerError::Protect(err));
                }
            }
        } else {
            self.verification_status = Some(Ok(()));
        }

        self.last_report = Some(combined.clone());
        Ok((current, combined))
    }
}

fn merge_redaction_report(dst: &mut RedactionReport, src: RedactionReport) {
    dst.removed_glyphs += src.removed_glyphs;
    for text in src.removed_text {
        if !dst.removed_text.contains(&text) {
            dst.removed_text.push(text);
        }
    }
    dst.blanked_images += src.blanked_images;
    dst.removed_images += src.removed_images;
    dst.removed_paths += src.removed_paths;
    dst.removed_annotations += src.removed_annotations;
    dst.scrubbed_structure_entries += src.scrubbed_structure_entries;
    dst.scrubbed_metadata_entries += src.scrubbed_metadata_entries;
    dst.removed_attachments += src.removed_attachments;
}

// =========================================================================
// 9. Digital Signatures Panel
// =========================================================================

/// Summary of an unsigned or signed signature field in [`SignaturesPanel`] (`E-63`).
#[derive(Debug, Clone)]
pub struct SignatureFieldInfo {
    /// Fully qualified signature field name.
    pub field_name: String,
    /// Whether the field currently carries a cryptographic signature.
    pub is_signed: bool,
    /// Optional 0-based page where the signature widget sits.
    pub page: Option<usize>,
    /// Signer common name or `/Name` entry when signed.
    pub signer_name: Option<String>,
    /// Detailed `/ByteRange` coverage classification when signed.
    pub coverage: Option<ByteRangeCoverage>,
    /// Human-readable `/ByteRange` coverage summary.
    pub coverage_summary: String,
    /// Human-readable certificate chain trust summary.
    pub trust_summary: String,
    /// Whether the certificate chain leads cleanly to a caller-supplied trust anchor.
    pub chain_trusted: bool,
    /// Individual factual certificate chain problems, if any.
    pub chain_problems: Vec<String>,
    /// Detailed post-signature modification lines (semantic changes and lock violations).
    pub later_changes: Vec<String>,
    /// Whether all post-signature modifications were permitted by signature locks.
    pub later_changes_allowed: bool,
    /// 0-based revision index in `revisions(file)` matching this signature, if available.
    pub revision_index: Option<usize>,
}

/// Interactive Digital Signatures panel listing fields, verification reports, PKCS#12/`Signer`
/// signing, signed-revision inspection (`E-63`), and signature clearing.
#[derive(Debug, Clone, Default)]
pub struct SignaturesPanel {
    /// All `/FT /Sig` fields (signed and unsigned).
    pub fields: Vec<SignatureFieldInfo>,
    /// Detailed factual verification reports from `rupdf_pdf::protect::verify`.
    pub reports: Vec<SignatureReport>,
    /// Verification options (caller-supplied trust roots, validation time, etc.).
    pub verify_options: VerifyOptions,
    /// Optional target signature field selected for signing.
    pub target_field: Option<String>,
    /// Pending PKCS#12 file selected via OS file dialog (`rfd`), awaiting password & signing.
    pub pending_pkcs12: Option<PathBuf>,
    /// Optional reason/location for new signatures.
    pub sign_reason: String,
    /// Optional location for new signatures.
    pub sign_location: String,
    /// Last status or error message.
    pub status_message: Option<String>,
}

impl SignaturesPanel {
    /// Refreshes all signature fields and runs cryptographic verification across `file`.
    pub fn refresh_and_verify(&mut self, file: &PdfFile) {
        self.fields.clear();
        self.reports.clear();
        self.status_message = None;

        match verify(file, &self.verify_options) {
            Ok(reports) => self.reports = reports,
            Err(err) => self.status_message = Some(format!("Verification error: {err}")),
        }

        let rev_list = revisions(file);
        let build_info = |name: String,
                          page: Option<usize>,
                          report: Option<&SignatureReport>|
         -> SignatureFieldInfo {
            match report {
                Some(rep) => {
                    let chain_trusted = rep
                        .chain
                        .as_ref()
                        .is_some_and(CertificateChain::leads_to_supplied_root);
                    let chain_problems = rep
                        .chain
                        .as_ref()
                        .map(|c| {
                            c.problems
                                .iter()
                                .copied()
                                .map(Self::format_chain_problem)
                                .collect()
                        })
                        .unwrap_or_default();
                    let revision_index = resolve_signature_revision_index(&rev_list, rep);
                    SignatureFieldInfo {
                        field_name: name,
                        is_signed: true,
                        page,
                        signer_name: rep.signer_name.clone(),
                        coverage: Some(rep.coverage.clone()),
                        coverage_summary: Self::format_coverage_summary(rep),
                        trust_summary: Self::format_trust_summary(rep),
                        chain_trusted,
                        chain_problems,
                        later_changes: Self::format_later_changes_details(rep),
                        later_changes_allowed: !rep.later_changes.has_changes
                            || rep.later_changes.allowed_by_locks,
                        revision_index,
                    }
                }
                None => SignatureFieldInfo {
                    field_name: name,
                    is_signed: false,
                    page,
                    signer_name: None,
                    coverage: None,
                    coverage_summary: "Coverage: Unsigned".to_owned(),
                    trust_summary: "Trust: Unsigned".to_owned(),
                    chain_trusted: false,
                    chain_problems: Vec::new(),
                    later_changes: Vec::new(),
                    later_changes_allowed: true,
                    revision_index: None,
                },
            }
        };

        let form = Form::new(file);
        for field in form.fields() {
            if field.kind() == Some(FieldKind::Signature) {
                let name = field.full_name().to_owned();
                let report = self.reports.iter().find(|r| r.field_name == name);
                let page = field.widgets().first().and_then(|w| w.page());
                self.fields.push(build_info(name, page, report));
            }
        }
        // Include any certifying `/Perms /DocMDP` signatures detached from `/AcroForm`.
        for report in &self.reports {
            if !self
                .fields
                .iter()
                .any(|f| f.field_name == report.field_name)
            {
                self.fields
                    .push(build_info(report.field_name.clone(), None, Some(report)));
            }
        }
    }

    /// Signs `file` incrementally using any [`Signer`] implementation (such as [`KeySigner`]),
    /// updating verification reports and returning the signed [`PdfFile`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if signing fails or the target field is locked/invalid.
    pub fn sign_with_signer(
        &mut self,
        file: &PdfFile,
        signer: &dyn Signer,
        field_name: Option<String>,
    ) -> Result<PdfFile, ViewerError> {
        let mut opts = SignOptions::default();
        opts.field_name = field_name;
        if !self.sign_reason.is_empty() {
            opts.reason = Some(self.sign_reason.clone());
        }
        if !self.sign_location.is_empty() {
            opts.location = Some(self.sign_location.clone());
        }
        let signed = sign_document(file, signer, &opts)?;
        self.refresh_and_verify(&signed);
        self.status_message = Some("Document signed incrementally".to_owned());
        Ok(signed)
    }

    /// Signs `file` incrementally using raw PKCS#12 bytes and `password`, returning the signed
    /// [`PdfFile`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the PKCS#12 file/password is invalid or signing fails.
    pub fn sign_with_pkcs12_bytes(
        &mut self,
        file: &PdfFile,
        pkcs12_bytes: &[u8],
        password: &str,
        field_name: Option<String>,
    ) -> Result<PdfFile, ViewerError> {
        let signer = KeySigner::from_pkcs12(pkcs12_bytes, password)?;
        self.sign_with_signer(file, &signer, field_name)
    }

    /// Opens the exact historical PDF revision snapshot covered by signature `sig_index` (`E-63`).
    ///
    /// Allows inspecting what the document looked like at the instant that signature was applied,
    /// independent of any later incremental updates.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `sig_index` is out of range, `file` has no revision bytes, or
    /// reopening the revision fails.
    pub fn inspect_signed_revision(
        file: &PdfFile,
        sig_index: usize,
    ) -> Result<PdfFile, ViewerError> {
        Self::inspect_signed_revision_with_options(file, sig_index, &VerifyOptions::default())
    }

    /// Opens the historical PDF revision snapshot covered by signature `sig_index` using explicit
    /// [`VerifyOptions`] (e.g. a decryption password for encrypted PDFs).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `sig_index` is out of range or reopening the revision fails.
    pub fn inspect_signed_revision_with_options(
        file: &PdfFile,
        sig_index: usize,
        options: &VerifyOptions,
    ) -> Result<PdfFile, ViewerError> {
        let reports = verify(file, options)?;
        let report = reports.get(sig_index).ok_or_else(|| {
            ViewerError::InvalidState(format!(
                "signature index {sig_index} out of range (found {})",
                reports.len()
            ))
        })?;
        let rev_list = revisions(file);
        if rev_list.is_empty() {
            return Err(ViewerError::InvalidState(
                "document has no raw source revisions to inspect".to_owned(),
            ));
        }
        let rev_index = resolve_signature_revision_index(&rev_list, report).ok_or_else(|| {
            ViewerError::InvalidState(format!(
                "could not locate signed revision for `{}`",
                report.field_name
            ))
        })?;
        let open_opts = PdfOpenOptions {
            password: options.password.clone(),
            ..PdfOpenOptions::default()
        };
        Ok(open_revision(file, rev_index, &open_opts)?)
    }

    /// Clears the signature from `field_name` and refreshes reports.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `field_name` is not found or clearing fails.
    pub fn clear_signature_field(
        &mut self,
        file: &PdfFile,
        field_name: &str,
    ) -> Result<PdfFile, ViewerError> {
        let cleared = clear_signature(file, field_name)?;
        self.refresh_and_verify(&cleared);
        self.status_message = Some(format!("Cleared signature '{field_name}'"));
        Ok(cleared)
    }

    /// Formats a single [`ChainProblem`] for signature diagnostics display.
    #[must_use]
    pub fn format_chain_problem(problem: ChainProblem) -> String {
        match problem {
            ChainProblem::NotYetValid { index } => format!("Cert #{index} not yet valid"),
            ChainProblem::Expired { index } => format!("Cert #{index} expired"),
            ChainProblem::Revoked { index } => format!("Cert #{index} revoked"),
            ChainProblem::NotAnAuthority { index } => format!("Cert #{index} is not a CA"),
            ChainProblem::ChainTooLong { index } => format!("Cert #{index} exceeds path length"),
            ChainProblem::UnknownExtension { index } => {
                format!("Cert #{index} has unknown critical extension")
            }
            ChainProblem::WrongUsage => "Signer key usage does not allow signing".to_owned(),
            ChainProblem::UncheckedSignature { index } => {
                format!("Cert #{index} signature check failed")
            }
            _ => "Unknown certificate chain issue".to_owned(),
        }
    }

    /// Formats one post-signature [`RevisionChange`] into a concise human-readable line.
    #[must_use]
    pub fn format_revision_change(change: &RevisionChange) -> String {
        match change {
            RevisionChange::DssAndVri => "Added LTV validation info (/DSS, /VRI)".to_owned(),
            RevisionChange::SignatureAdded { field } => format!("Added signature `{field}`"),
            RevisionChange::DocumentTimestampAdded { field } => {
                format!("Added document timestamp `{field}`")
            }
            RevisionChange::FormFieldChanged { field } => {
                format!("Modified form field `{field}`")
            }
            RevisionChange::AnnotationChanged { page } => {
                format!("Modified annotations on page {}", page + 1)
            }
            RevisionChange::PageContentChanged { page } => {
                format!("Modified page {} content or resources", page + 1)
            }
            RevisionChange::PageCountChanged { before, after } => {
                format!("Changed page count from {before} to {after}")
            }
            RevisionChange::MetadataChanged => "Modified document metadata".to_owned(),
            RevisionChange::CatalogEntryChanged { key } => {
                format!("Modified catalog entry `/{key}`")
            }
            RevisionChange::OtherObjectChanged { number } => {
                format!("Modified indirect object #{number}")
            }
            _ => "Modified document structure".to_owned(),
        }
    }

    /// Returns a detailed list of every post-signature change and any lock-violation explanation
    /// detected in `report.later_changes`.
    #[must_use]
    pub fn format_later_changes_details(report: &SignatureReport) -> Vec<String> {
        if !report.later_changes.has_changes {
            return Vec::new();
        }
        let mut lines: Vec<String> = report
            .later_changes
            .changes
            .iter()
            .map(Self::format_revision_change)
            .collect();
        for reason in &report.later_changes.disallowed_reasons {
            lines.push(format!("Disallowed: {reason}"));
        }
        if lines.is_empty() {
            lines.push("Incremental update appended after signature".to_owned());
        }
        lines
    }

    /// Formats the trust chain status of a [`SignatureReport`] for UI display.
    #[must_use]
    pub fn format_trust_summary(report: &SignatureReport) -> String {
        let Some(chain) = &report.chain else {
            return "Trust: No chain".to_owned();
        };
        if chain.leads_to_supplied_root() {
            return "Trust: Trusted root".to_owned();
        }
        let end_label = match chain.end {
            ChainEnd::SuppliedRoot => "Supplied root",
            ChainEnd::UnknownRoot => "Unknown/self-signed root",
            ChainEnd::MissingIssuer => "Missing issuer",
            _ => "Unverified chain",
        };
        if chain.problems.is_empty() {
            format!("Trust: {end_label}")
        } else {
            format!("Trust: {end_label} ({} issue(s))", chain.problems.len())
        }
    }

    /// Formats the `/ByteRange` file coverage status of a [`SignatureReport`] for UI display.
    #[must_use]
    pub fn format_coverage_summary(report: &SignatureReport) -> String {
        match &report.coverage {
            ByteRangeCoverage::WholeFile => "Coverage: Whole file".to_owned(),
            ByteRangeCoverage::SignedRevision { .. } => "Coverage: Signed revision".to_owned(),
            ByteRangeCoverage::Incomplete { gaps, .. } => {
                format!("Coverage: Incomplete ({} gap(s))", gaps.len())
            }
            ByteRangeCoverage::Invalid(reason) => format!("Coverage: Invalid ({reason})"),
            _ => "Coverage: Unknown".to_owned(),
        }
    }

    /// Formats post-signature modification status of a [`SignatureReport`] for UI display.
    #[must_use]
    pub fn format_later_changes_summary(report: &SignatureReport) -> String {
        if !report.later_changes.has_changes {
            return "Later changes: None".to_owned();
        }
        if report.later_changes.allowed_by_locks {
            format!(
                "Later changes: {} permitted",
                report.later_changes.changes.len()
            )
        } else {
            let count = report
                .later_changes
                .disallowed_reasons
                .len()
                .max(report.later_changes.changes.len())
                .max(1);
            format!("Later changes: {count} disallowed")
        }
    }
}

fn resolve_signature_revision_index(
    revs: &[RevisionInfo],
    report: &SignatureReport,
) -> Option<usize> {
    if let Some(info) = revs
        .iter()
        .find(|info| info.signed_by.iter().any(|name| name == &report.field_name))
    {
        return Some(info.index);
    }
    match report.coverage {
        ByteRangeCoverage::WholeFile => revs.last().map(|info| info.index),
        ByteRangeCoverage::SignedRevision { revision_end, .. } => revs
            .iter()
            .find(|info| info.byte_range.end == revision_end)
            .map(|info| info.index),
        _ => report.byte_range.and_then(|[_, _, o1, l1]| {
            let end = o1.checked_add(l1)?;
            revs.iter()
                .find(|info| info.byte_range.end == end)
                .map(|info| info.index)
        }),
    }
}

// =========================================================================
// 10. Sandboxed JavaScript Worker & Console Panel
// =========================================================================

/// Explicit user consent state for running untrusted PDF `JavaScript`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum JsConsentState {
    /// Default safe state: scripts do NOT run until the user opts in.
    #[default]
    DisabledDefault,
    /// Explicitly enabled by the user for this tab.
    EnabledByUser,
    /// Permanently disabled for this session via CLI flag `-J`.
    DisabledByCli,
}

/// Severity/kind of one output line in [`JsConsolePanel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JsLogKind {
    /// Echoed user expression (`> ...`).
    Input,
    /// `console.println(...)` output.
    Print,
    /// Expression return value.
    Result,
    /// Runtime, syntax, or security error.
    Error,
    /// Informational banner (consent/limits).
    Info,
}

/// One entry in the `JavaScript` console transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsLogEntry {
    /// Entry classification.
    pub kind: JsLogKind,
    /// Rendered UTF-8 message line.
    pub text: String,
}

/// Host bridging PDF `console` and viewer metadata into the sandboxed JS worker thread.
struct ViewerJsHost {
    doc_name: String,
    doc_path: String,
    logs: Arc<Mutex<Vec<JsLogEntry>>>,
    console_visibility_request: Arc<Mutex<Option<bool>>>,
}

impl FormScriptHost for ViewerJsHost {
    fn now(&self) -> i64 {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |dur| dur.as_millis());
        secs as i64
    }

    fn document_file_name(&self) -> String {
        self.doc_name.clone()
    }

    fn document_path(&self) -> String {
        self.doc_path.clone()
    }

    fn console(&self, action: ConsoleAction<'_>) -> Result<(), ScriptError> {
        match action {
            ConsoleAction::Print(line) => {
                if let Ok(mut guard) = self.logs.lock() {
                    guard.push(JsLogEntry {
                        kind: JsLogKind::Print,
                        text: line.to_owned(),
                    });
                }
            }
            ConsoleAction::Clear => {
                if let Ok(mut guard) = self.logs.lock() {
                    guard.clear();
                }
            }
            ConsoleAction::Show => {
                if let Ok(mut guard) = self.console_visibility_request.lock() {
                    *guard = Some(true);
                }
            }
            ConsoleAction::Hide => {
                if let Ok(mut guard) = self.console_visibility_request.lock() {
                    *guard = Some(false);
                }
            }
        }
        Ok(())
    }
}

type JsReply<T> = mpsc::Sender<Result<T, ViewerError>>;
type JsEvalOutput = (String, Vec<JsLogEntry>, PdfFile);
type JsActionOutput = (Vec<ActionEffect>, Vec<JsLogEntry>, PdfFile);
type JsCommitOutput = (CommitOutcome, Vec<JsLogEntry>, PdfFile);
type JsKeystrokeOutput = (KeystrokeOutcome, Vec<JsLogEntry>);
type JsCustomTask = Box<dyn FnOnce(&mut ScriptEngine, &Arc<Mutex<Vec<JsLogEntry>>>) + Send>;

enum JsRequest {
    SyncFile(PdfFile),
    Evaluate {
        name: String,
        source: String,
        reply: JsReply<JsEvalOutput>,
    },
    RunDocumentScripts {
        reply: JsReply<JsActionOutput>,
    },
    RunPageAction {
        page: usize,
        kind: PageActionKind,
        reply: JsReply<JsActionOutput>,
    },
    RunAnnotAction {
        id: ObjRef,
        kind: AnnotActionKind,
        reply: JsReply<JsActionOutput>,
    },
    CommitField {
        field_id: ObjRef,
        value: FieldValue,
        policy: WritePolicy,
        reply: JsReply<JsCommitOutput>,
    },
    Keystroke {
        field_id: ObjRef,
        input: KeystrokeInput,
        reply: JsReply<JsKeystrokeOutput>,
    },
    Custom(JsCustomTask),
    Shutdown,
}

/// Thread-safe handle to a dedicated 8 MiB-stack worker thread owning one [`ScriptEngine`].
pub struct JsWorker {
    tx: Mutex<mpsc::Sender<JsRequest>>,
    handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl fmt::Debug for JsWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsWorker").finish_non_exhaustive()
    }
}

/// Result returned by [`JsWorker::interact`]: restored [`Interaction`], committed step result,
/// and console log lines printed during script execution.
pub type JsInteractOutput<R> = (
    Interaction,
    Result<(R, PdfFile), ViewerError>,
    Vec<JsLogEntry>,
);

impl JsWorker {
    /// Spawns a sandboxed `JavaScript` worker thread with an 8 MiB stack and strict step/memory
    /// limits.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if spawning the thread or initializing the JS runtime fails.
    pub fn spawn(
        file: PdfFile,
        doc_name: String,
        doc_path: String,
        limits: Limits,
        cancel: CancelToken,
    ) -> Result<Self, ViewerError> {
        let (tx, rx) = mpsc::channel::<JsRequest>();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), ViewerError>>();

        let handle = thread::Builder::new()
            .name("rupdf-viewer-js".to_owned())
            .stack_size(JS_THREAD_STACK_BYTES)
            .spawn(move || {
                let logs = Arc::new(Mutex::new(Vec::new()));
                let vis_req = Arc::new(Mutex::new(None));
                let host = ViewerJsHost {
                    doc_name,
                    doc_path,
                    logs: Arc::clone(&logs),
                    console_visibility_request: Arc::clone(&vis_req),
                };
                let config = ScriptConfig {
                    mode: ScriptMode::Enabled,
                    limits,
                    cancel,
                };
                let mut engine = match ScriptEngine::new(
                    &file,
                    Appearances::new(LoaderOptions::default()),
                    config,
                    host,
                ) {
                    Ok(engine) => {
                        let _ = init_tx.send(Ok(()));
                        engine
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(ViewerError::Interactive(err)));
                        return;
                    }
                };

                let drain_logs = |buf: &Arc<Mutex<Vec<JsLogEntry>>>| -> Vec<JsLogEntry> {
                    buf.lock()
                        .map(|mut guard| std::mem::take(&mut *guard))
                        .unwrap_or_default()
                };

                while let Ok(req) = rx.recv() {
                    match req {
                        JsRequest::Shutdown => break,
                        JsRequest::SyncFile(next) => {
                            engine.sync_file(&next);
                        }
                        JsRequest::Evaluate {
                            name,
                            source,
                            reply,
                        } => {
                            let res = engine.evaluate(&name, &source).and_then(|val| {
                                let committed = engine.commit()?;
                                Ok((format_js_value(&val), drain_logs(&logs), committed))
                            });
                            let _ = reply.send(res.map_err(ViewerError::Interactive));
                        }
                        JsRequest::RunDocumentScripts { reply } => {
                            let res = engine.run_document_scripts().and_then(|effects| {
                                let committed = engine.commit()?;
                                Ok((effects, drain_logs(&logs), committed))
                            });
                            let _ = reply.send(res.map_err(ViewerError::Interactive));
                        }
                        JsRequest::RunPageAction { page, kind, reply } => {
                            let res = engine.run_page_action(page, kind).and_then(|effects| {
                                let committed = engine.commit()?;
                                Ok((effects, drain_logs(&logs), committed))
                            });
                            let _ = reply.send(res.map_err(ViewerError::Interactive));
                        }
                        JsRequest::RunAnnotAction { id, kind, reply } => {
                            let res = engine.run_annot_action(id, kind).and_then(|effects| {
                                let committed = engine.commit()?;
                                Ok((effects, drain_logs(&logs), committed))
                            });
                            let _ = reply.send(res.map_err(ViewerError::Interactive));
                        }
                        JsRequest::CommitField {
                            field_id,
                            value,
                            policy,
                            reply,
                        } => {
                            let res = engine
                                .commit_field_value(field_id, &value, policy)
                                .and_then(|outcome| {
                                    let committed = engine.commit()?;
                                    Ok((outcome, drain_logs(&logs), committed))
                                });
                            let _ = reply.send(res.map_err(ViewerError::Interactive));
                        }
                        JsRequest::Keystroke {
                            field_id,
                            input,
                            reply,
                        } => {
                            let res = engine
                                .keystroke(field_id, &input)
                                .map(|outcome| (outcome, drain_logs(&logs)));
                            let _ = reply.send(res.map_err(ViewerError::Interactive));
                        }
                        JsRequest::Custom(task) => {
                            task(&mut engine, &logs);
                        }
                    }
                }
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx: Mutex::new(tx),
                handle: Mutex::new(Some(handle)),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(ViewerError::InvalidState(
                    "JavaScript worker terminated during startup".to_owned(),
                ))
            }
        }
    }

    /// Synchronizes the worker's working snapshot after an external edit or undo/redo.
    pub fn sync_file(&self, file: PdfFile) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(JsRequest::SyncFile(file));
        }
    }

    /// Evaluates a script snippet in the document's sandboxed global scope.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if evaluation fails or hits step/memory limits.
    pub fn evaluate(
        &self,
        name: impl Into<String>,
        source: impl Into<String>,
    ) -> Result<(String, Vec<JsLogEntry>, PdfFile), ViewerError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self
                .tx
                .lock()
                .map_err(|_| ViewerError::InvalidState("JS worker lock poisoned".to_owned()))?;
            tx.send(JsRequest::Evaluate {
                name: name.into(),
                source: source.into(),
                reply: reply_tx,
            })
            .map_err(|_| ViewerError::InvalidState("JS worker stopped".to_owned()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| ViewerError::InvalidState("JS worker disconnected".to_owned()))?
    }

    /// Runs document-level `/Names /JavaScript` and `/OpenAction` scripts.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if script execution fails.
    pub fn run_document_scripts(
        &self,
    ) -> Result<(Vec<ActionEffect>, Vec<JsLogEntry>, PdfFile), ViewerError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self
                .tx
                .lock()
                .map_err(|_| ViewerError::InvalidState("JS worker lock poisoned".to_owned()))?;
            tx.send(JsRequest::RunDocumentScripts { reply: reply_tx })
                .map_err(|_| ViewerError::InvalidState("JS worker stopped".to_owned()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| ViewerError::InvalidState("JS worker disconnected".to_owned()))?
    }

    /// Runs a page open/close additional action.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if script execution fails.
    pub fn run_page_action(
        &self,
        page: usize,
        kind: PageActionKind,
    ) -> Result<(Vec<ActionEffect>, Vec<JsLogEntry>, PdfFile), ViewerError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self
                .tx
                .lock()
                .map_err(|_| ViewerError::InvalidState("JS worker lock poisoned".to_owned()))?;
            tx.send(JsRequest::RunPageAction {
                page,
                kind,
                reply: reply_tx,
            })
            .map_err(|_| ViewerError::InvalidState("JS worker stopped".to_owned()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| ViewerError::InvalidState("JS worker disconnected".to_owned()))?
    }

    /// Runs an annotation/widget additional action.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if script execution fails.
    pub fn run_annot_action(
        &self,
        id: ObjRef,
        kind: AnnotActionKind,
    ) -> Result<(Vec<ActionEffect>, Vec<JsLogEntry>, PdfFile), ViewerError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self
                .tx
                .lock()
                .map_err(|_| ViewerError::InvalidState("JS worker lock poisoned".to_owned()))?;
            tx.send(JsRequest::RunAnnotAction {
                id,
                kind,
                reply: reply_tx,
            })
            .map_err(|_| ViewerError::InvalidState("JS worker stopped".to_owned()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| ViewerError::InvalidState("JS worker disconnected".to_owned()))?
    }

    /// Commits a field value through Keystroke -> Validate -> Calculate -> Format inside JS.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if validation or script execution fails.
    pub fn commit_field_value(
        &self,
        field_id: ObjRef,
        value: FieldValue,
        policy: WritePolicy,
    ) -> Result<(CommitOutcome, Vec<JsLogEntry>, PdfFile), ViewerError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self
                .tx
                .lock()
                .map_err(|_| ViewerError::InvalidState("JS worker lock poisoned".to_owned()))?;
            tx.send(JsRequest::CommitField {
                field_id,
                value,
                policy,
                reply: reply_tx,
            })
            .map_err(|_| ViewerError::InvalidState("JS worker stopped".to_owned()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| ViewerError::InvalidState("JS worker disconnected".to_owned()))?
    }

    /// Runs a field keystroke script (`/AA /K`).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if script execution fails.
    pub fn keystroke(
        &self,
        field_id: ObjRef,
        input: KeystrokeInput,
    ) -> Result<(KeystrokeOutcome, Vec<JsLogEntry>), ViewerError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self
                .tx
                .lock()
                .map_err(|_| ViewerError::InvalidState("JS worker lock poisoned".to_owned()))?;
            tx.send(JsRequest::Keystroke {
                field_id,
                input,
                reply: reply_tx,
            })
            .map_err(|_| ViewerError::InvalidState("JS worker stopped".to_owned()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| ViewerError::InvalidState("JS worker disconnected".to_owned()))?
    }

    /// Runs an [`Interaction`] step against the live sandboxed [`ScriptEngine`] on the dedicated
    /// JS thread, returning the updated [`Interaction`], committed [`PdfFile`] snapshot, and any
    /// console log lines printed by widget/button scripts.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the JS worker thread has stopped or disconnected.
    pub fn interact<R: Send + 'static>(
        &self,
        mut interaction: Interaction,
        work: impl FnOnce(
            &mut Interaction,
            &mut ScriptEngine,
        ) -> Result<R, rupdf_pdf::interactive::InteractiveError>
        + Send
        + 'static,
    ) -> Result<JsInteractOutput<R>, ViewerError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let tx = self
                .tx
                .lock()
                .map_err(|_| ViewerError::InvalidState("JS worker lock poisoned".to_owned()))?;
            tx.send(JsRequest::Custom(Box::new(move |engine, logs_buf| {
                let res = work(&mut interaction, engine)
                    .and_then(|out| Ok((out, engine.commit()?)))
                    .map_err(ViewerError::Interactive);
                let drained = logs_buf
                    .lock()
                    .map(|mut guard| std::mem::take(&mut *guard))
                    .unwrap_or_default();
                let _ = reply_tx.send((interaction, res, drained));
            })))
            .map_err(|_| ViewerError::InvalidState("JS worker stopped".to_owned()))?;
        }
        reply_rx
            .recv()
            .map_err(|_| ViewerError::InvalidState("JS worker disconnected".to_owned()))
    }
}

impl Drop for JsWorker {
    fn drop(&mut self) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(JsRequest::Shutdown);
        }
        if let Ok(mut guard) = self.handle.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

/// Interactive sandboxed `JavaScript` Console panel (`` ` `` / `F12`).
///
/// Scripts are disabled by default and permanently blocked when `-J` is set.
#[derive(Debug)]
pub struct JsConsolePanel {
    /// Current user consent state.
    pub consent: JsConsentState,
    /// Current expression input buffer.
    pub input: String,
    /// Previously executed commands for Up/Down recall.
    pub command_history: Vec<String>,
    /// Cursor inside [`Self::command_history`].
    pub history_cursor: Option<usize>,
    /// Scrollable transcript of console prints, results, and errors.
    pub logs: Vec<JsLogEntry>,
    /// Active 8 MiB-stack JS worker thread, spawned lazily after explicit opt-in.
    worker: Option<JsWorker>,
}

impl JsConsolePanel {
    /// Creates a new console panel with JS disabled by default (or permanently disabled when
    /// `cli_disable` is [`JsConsentState::DisabledByCli`]).
    #[must_use]
    pub fn new(initial_consent: JsConsentState) -> Self {
        let banner = match initial_consent {
            JsConsentState::DisabledByCli => {
                "JavaScript is disabled by command-line flag (-J).".to_owned()
            }
            JsConsentState::DisabledDefault => {
                "JavaScript is disabled by default. Enable JavaScript for this document to evaluate scripts."
                    .to_owned()
            }
            JsConsentState::EnabledByUser => "JavaScript enabled for this document.".to_owned(),
        };
        Self {
            consent: initial_consent,
            input: String::new(),
            command_history: Vec::new(),
            history_cursor: None,
            logs: vec![JsLogEntry {
                kind: JsLogKind::Info,
                text: banner,
            }],
            worker: None,
        }
    }

    /// Returns `true` when `JavaScript` is currently enabled and ready.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        matches!(self.consent, JsConsentState::EnabledByUser) && self.worker.is_some()
    }

    /// Enables sandboxed `JavaScript` for `file` after explicit user consent.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] when `-J` disabled `JavaScript`, or any startup
    /// error from [`JsWorker::spawn`].
    pub fn enable_for_pdf(
        &mut self,
        file: PdfFile,
        doc_name: String,
        doc_path: String,
        limits: Limits,
        cancel: CancelToken,
    ) -> Result<(), ViewerError> {
        if self.consent == JsConsentState::DisabledByCli {
            let msg = "JavaScript cannot be enabled because -J was passed on the command line";
            self.logs.push(JsLogEntry {
                kind: JsLogKind::Error,
                text: msg.to_owned(),
            });
            return Err(ViewerError::InvalidState(msg.to_owned()));
        }
        let worker = JsWorker::spawn(file, doc_name, doc_path, limits, cancel)?;
        self.worker = Some(worker);
        self.consent = JsConsentState::EnabledByUser;
        self.logs.push(JsLogEntry {
            kind: JsLogKind::Info,
            text: "Sandboxed JavaScript enabled (step/memory limits active).".to_owned(),
        });
        Ok(())
    }

    /// Disables `JavaScript` and shuts down any running worker thread cleanly.
    pub fn disable(&mut self) {
        self.worker = None;
        if self.consent != JsConsentState::DisabledByCli {
            self.consent = JsConsentState::DisabledDefault;
        }
        self.logs.push(JsLogEntry {
            kind: JsLogKind::Info,
            text: "JavaScript disabled.".to_owned(),
        });
    }

    /// Synchronizes the worker snapshot after undo/redo or non-JS edits.
    pub fn sync_file(&self, file: &PdfFile) {
        if let Some(worker) = &self.worker {
            worker.sync_file(file.clone());
        }
    }

    /// Returns a reference to the active [`JsWorker`], if opted in.
    #[must_use]
    pub const fn worker(&self) -> Option<&JsWorker> {
        self.worker.as_ref()
    }

    /// Evaluates `source` in the console, appending transcript lines and returning the resulting
    /// [`PdfFile`] snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `JavaScript` is disabled or evaluation throws an error.
    pub fn evaluate(&mut self, source: &str) -> Result<(String, PdfFile), ViewerError> {
        let trimmed = source.trim();
        if !trimmed.is_empty() {
            self.command_history.push(trimmed.to_owned());
            self.history_cursor = None;
        }
        self.logs.push(JsLogEntry {
            kind: JsLogKind::Input,
            text: format!("> {source}"),
        });
        let eval_res = {
            let Some(worker) = &self.worker else {
                let msg = match self.consent {
                    JsConsentState::DisabledByCli => {
                        "JavaScript execution refused: disabled via -J".to_owned()
                    }
                    _ => {
                        "JavaScript is disabled. Opt in first before evaluating scripts.".to_owned()
                    }
                };
                self.logs.push(JsLogEntry {
                    kind: JsLogKind::Error,
                    text: msg.clone(),
                });
                return Err(ViewerError::InvalidState(msg));
            };
            worker.evaluate("console", source)
        };
        match eval_res {
            Ok((result, printed, file)) => {
                self.logs.extend(printed);
                self.logs.push(JsLogEntry {
                    kind: JsLogKind::Result,
                    text: result.clone(),
                });
                Ok((result, file))
            }
            Err(err) => {
                self.logs.push(JsLogEntry {
                    kind: JsLogKind::Error,
                    text: err.to_string(),
                });
                Err(err)
            }
        }
    }

    /// Appends log entries captured from form/page/document script callbacks.
    pub fn append_logs(&mut self, entries: Vec<JsLogEntry>) {
        self.logs.extend(entries);
    }

    /// Clears the console output transcript.
    pub fn clear_logs(&mut self) {
        self.logs.clear();
    }

    /// Recalls the previous command from [`Self::command_history`].
    pub fn history_up(&mut self) {
        if self.command_history.is_empty() {
            return;
        }
        let next = match self.history_cursor {
            None => self.command_history.len() - 1,
            Some(0) => 0,
            Some(idx) => idx - 1,
        };
        self.history_cursor = Some(next);
        self.input = self.command_history[next].clone();
    }

    /// Recalls the next command from [`Self::command_history`].
    pub fn history_down(&mut self) {
        let Some(idx) = self.history_cursor else {
            return;
        };
        if idx + 1 >= self.command_history.len() {
            self.history_cursor = None;
            self.input.clear();
        } else {
            self.history_cursor = Some(idx + 1);
            self.input = self.command_history[idx + 1].clone();
        }
    }
}

/// Runs a non-JS form interaction closure against an ephemeral [`ScriptEngine`] in
/// [`ScriptMode::Disabled`] (zero `JavaScript` runtime initialization).
///
/// # Errors
///
/// Returns [`ViewerError`] if creating the disabled engine or running `work` fails.
pub fn with_disabled_script_engine<R>(
    file: &PdfFile,
    work: impl FnOnce(&mut ScriptEngine) -> Result<R, rupdf_pdf::interactive::InteractiveError>,
) -> Result<(R, PdfFile), ViewerError> {
    let mut engine = ScriptEngine::new(
        file,
        Appearances::new(LoaderOptions::default()),
        ScriptConfig {
            mode: ScriptMode::Disabled,
            limits: Limits::default(),
            cancel: CancelToken::new(),
        },
        RefusingFormHost,
    )?;
    let out = work(&mut engine)?;
    let committed = engine.commit()?;
    Ok((out, committed))
}

// =========================================================================
// 11. Color, Proofing & Spot Separations Panel
// =========================================================================

/// Interactive Color, ICC, Overprint, and Spot Separations panel.
#[derive(Debug, Clone, Default)]
pub struct ColorPanel {
    /// Active display color settings for the tab.
    pub settings: DisplayColorSettings,
    /// Process and spot ink names discovered on the active PDF page via `page_usage`.
    pub page_inks: Vec<String>,
}

impl ColorPanel {
    /// Inspects `pdf` page `page_index` for process and spot colorants and registers any new spot
    /// inks inside [`DisplayColorSettings::separations`] so they can be toggled individually.
    pub fn refresh_page_inks(
        &mut self,
        pdf: &PdfDocument,
        page_index: usize,
        cancel: &CancelToken,
    ) {
        self.page_inks.clear();
        let Ok(usage) = page_usage(pdf.loader(), page_index, cancel) else {
            return;
        };
        self.page_inks = usage.inks;
        for ink in &self.page_inks {
            if self.settings.separations.get(ink).is_none() {
                // Default unknown spot preview to a neutral mid-ink gray so toggling Disabled hides
                // the plate cleanly while Composite renders normally.
                self.settings.separations.add(
                    ink.clone(),
                    SeparationBehavior::Composite,
                    &ColorSpace::device_cmyk(),
                    &[0.0, 0.0, 0.0, 1.0],
                );
            }
        }
    }

    /// Toggles spot or process separation `name` between Composite and Disabled.
    pub fn toggle_ink(&mut self, name: &str) -> Option<SeparationBehavior> {
        self.settings.toggle_separation(name)
    }
}

/// Formats a [`rupdf_js::Value`] cleanly for console display.
fn format_js_value(value: &JsValue) -> String {
    match value {
        JsValue::Undefined => "undefined".to_owned(),
        JsValue::Null => "null".to_owned(),
        JsValue::Bool(b) => b.to_string(),
        JsValue::Number(n) => {
            if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{n:.0}")
            } else {
                n.to_string()
            }
        }
        JsValue::String(s) => s.clone(),
        JsValue::Array(items) => {
            let parts: Vec<String> = items.iter().map(format_js_value).collect();
            format!("[{}]", parts.join(", "))
        }
        JsValue::Object(_) => "[object Object]".to_owned(),
    }
}

/// Converts a page-space rectangle (origin top-left, y down) to PDF user space (origin
/// bottom-left, y up) for a given `file` and `page`.
#[must_use]
pub fn page_rect_to_pdf_rect(file: &PdfFile, page: usize, page_rect: Rect) -> Rect {
    file.page(page).map_or(page_rect, |p| {
        p.geometry(file).to_pdf().transform_rect(page_rect)
    })
}

/// Converts a PDF default user-space rectangle to page space (origin top-left, y down).
#[must_use]
pub fn pdf_rect_to_page_rect(file: &PdfFile, page: usize, pdf_rect: Rect) -> Rect {
    file.page(page).map_or(pdf_rect, |p| {
        p.geometry(file).to_page().transform_rect(pdf_rect)
    })
}

/// Helper verifying whether `file` currently contains an indirect annotation at `id`.
#[must_use]
pub fn annotation_by_id(file: &PdfFile, id: ObjRef) -> Option<Annotation> {
    Annotation::find(file, id).ok()
}

#[cfg(test)]
mod tests {
    use rupdf::OpenOptions;
    use rupdf_pdf::syntax::{Dict, Object};

    use super::*;

    fn two_page_pdf() -> PdfFile {
        let mut edit = Edit::new(&PdfFile::empty());
        for _ in 0..2 {
            let mut page = Dict::new();
            page.set(
                "MediaBox",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(200),
                    Object::Int(200),
                ],
            );
            edit.insert_page(0, page).expect("page");
        }
        edit.commit()
    }

    #[test]
    fn snapshot_history_supports_undo_redo_and_jump() {
        let base = two_page_pdf();
        let mut history = SnapshotHistory::new(base);
        assert!(!history.is_dirty());
        assert!(!history.can_undo());

        let (step1, _) = AnnotationsPanel::create_annotation(
            history.current(),
            0,
            &AnnotationSpec {
                kind: AnnotationKind::Text,
                contents: "Note 1".to_owned(),
                ..AnnotationSpec::default()
            },
        )
        .expect("annot 1");
        history.push_snapshot("Add Note 1", step1);

        let (step2, _) = AnnotationsPanel::create_annotation(
            history.current(),
            0,
            &AnnotationSpec {
                kind: AnnotationKind::Square,
                contents: "Box 2".to_owned(),
                ..AnnotationSpec::default()
            },
        )
        .expect("annot 2");
        history.push_snapshot("Add Box 2", step2);

        assert!(history.is_dirty());
        assert_eq!(history.entries().len(), 3);
        assert_eq!(annotations(history.current(), 0).expect("annots").len(), 2);

        history.undo().expect("undo");
        assert_eq!(annotations(history.current(), 0).expect("annots").len(), 1);

        history.jump_to(0).expect("jump 0");
        assert_eq!(annotations(history.current(), 0).expect("annots").len(), 0);
        assert!(!history.is_dirty());

        history.jump_to(2).expect("jump 2");
        assert_eq!(annotations(history.current(), 0).expect("annots").len(), 2);
    }

    #[test]
    fn thumbnail_panel_reorders_and_deletes_pages() {
        let file = two_page_pdf();
        let reordered = ThumbnailPanel::reorder_pdf_page(&file, 0, 1).expect("reorder");
        assert_eq!(reordered.page_count(), 2);
        let deleted = ThumbnailPanel::delete_pdf_page(&reordered, 1).expect("delete");
        assert_eq!(deleted.page_count(), 1);
        assert!(ThumbnailPanel::delete_pdf_page(&deleted, 0).is_err());
    }

    #[test]
    fn js_console_is_disabled_by_default_and_respects_cli_disable() {
        let file = two_page_pdf();
        let mut cli_disabled = JsConsolePanel::new(JsConsentState::DisabledByCli);
        assert!(cli_disabled.evaluate("1 + 1").is_err());
        assert!(
            cli_disabled
                .enable_for_pdf(
                    file.clone(),
                    "test.pdf".to_owned(),
                    String::new(),
                    Limits::default(),
                    CancelToken::new(),
                )
                .is_err()
        );

        let mut panel = JsConsolePanel::new(JsConsentState::DisabledDefault);
        assert!(panel.evaluate("2 + 2").is_err());
        panel
            .enable_for_pdf(
                file,
                "test.pdf".to_owned(),
                String::new(),
                Limits::default(),
                CancelToken::new(),
            )
            .expect("opt in");
        let (result, _) = panel.evaluate("2 + 2").expect("eval");
        assert_eq!(result, "4");
    }

    #[test]
    fn outline_panel_expands_and_tracks_active_page() {
        let mut panel = OutlinePanel::default();
        panel.load(vec![
            OutlineItem {
                title: "Chapter 1".to_owned(),
                target: Some(LinkTarget::Internal(rupdf_display::Destination::page_top(
                    0,
                ))),
                open: false,
                bold: true,
                italic: false,
                color: None,
                children: vec![OutlineItem {
                    title: "Section 1.1".to_owned(),
                    target: Some(LinkTarget::Internal(rupdf_display::Destination::page_top(
                        2,
                    ))),
                    open: false,
                    bold: false,
                    italic: false,
                    color: None,
                    children: Vec::new(),
                }],
            },
            OutlineItem {
                title: "Chapter 2".to_owned(),
                target: Some(LinkTarget::Internal(rupdf_display::Destination::page_top(
                    5,
                ))),
                open: false,
                bold: false,
                italic: false,
                color: None,
                children: Vec::new(),
            },
        ]);
        assert_eq!(panel.rows().len(), 2);
        panel.toggle_row(0);
        assert_eq!(panel.rows().len(), 3);
        assert_eq!(panel.active_row_for_page(3), Some(1));
    }

    #[test]
    fn color_panel_initializes_from_pdf() {
        let doc = Document::from_pdf_file(two_page_pdf(), &OpenOptions::default());
        let mut panel = ColorPanel::default();
        if let Some(pdf) = doc.as_pdf() {
            panel.refresh_page_inks(pdf, 0, &CancelToken::new());
        }
        assert!(panel.page_inks.is_empty());
    }
}
