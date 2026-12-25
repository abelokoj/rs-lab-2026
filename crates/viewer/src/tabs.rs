//! Multi-tab document workspace, interactive event state machine, modals, and link/form dispatch.

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rupdf::{Document, OpenOptions, reflow_document};
use rupdf_core::{CancelToken, Point, Quad};
use rupdf_display::{Destination, Link, LinkTarget, MetadataKey};
use rupdf_pdf::content::LayerState;
use rupdf_pdf::interactive::{
    ActionEffect, AnnotActionKind, FieldValue, TabDirection, TabOrder, WritePolicy,
};
use rupdf_pdf::syntax::write::WriteOptions;
use rupdf_pdf::syntax::{File as PdfFile, Permissions};
use rupdf_stext::{SearchDirection, SelectionMode, StextOptions, TextPage};

use crate::actions::{
    Action, CursorKind, FullscreenState, PanelKind, PlatformCommand, PointerButton, PointerEvent,
};
use crate::cli::{
    ColorFilterMode, DEFAULT_DPI, DocumentTarget, InitialZoomMode, OpenTarget, ViewerConfig,
};
use crate::color_mode::DisplayColorSettings;
use crate::error::ViewerError;
use crate::http::{HttpConfig, HttpRangeSource, HttpTransport, UreqTransport};
use crate::keymap::{KeyChord, KeyCode, KeyResolution, Keymap, PrefixState};
use crate::panels::{
    AnnotationsPanel, ColorPanel, FormsPanel, JsConsentState, JsConsolePanel, LayersPanel,
    OutlinePanel, RedactionPanel, SearchPanel, SignaturesPanel, SnapshotHistory, ThumbnailPanel,
    with_disabled_script_engine,
};
use crate::tiles::{
    AsyncTileWorker, PreviewKey, RenderOutput, ThumbnailKey, TileCache,
    render_page_transition_frame, render_visible_tiles_sync, visible_tile_specs,
};
use crate::transitions::TransitionState;
use crate::viewport::{FitMode, ViewMode, Viewport};

/// Default collapsible sidebar width in logical pixels.
pub const DEFAULT_SIDEBAR_WIDTH: f32 = 280.0;

/// Tab bar height in logical pixels.
pub const TAB_BAR_HEIGHT: f32 = 30.0;

/// Toolbar height in logical pixels.
pub const TOOLBAR_HEIGHT: f32 = 34.0;

/// Status bar height in logical pixels.
pub const STATUS_BAR_HEIGHT: f32 = 26.0;

/// Unique identifier for an open document tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabId(pub u64);

/// Origin of a document loaded into a tab.
#[derive(Debug, Clone)]
pub enum DocumentSource {
    /// Local file on disk.
    LocalFile(PathBuf),
    /// Remote HTTP/HTTPS URL backed by progressive byte-range loading.
    HttpUrl {
        /// Original URL string.
        url: String,
        /// Progressive range downloader.
        source: Arc<HttpRangeSource>,
    },
    /// In-memory document buffer (tests or embedded attachments).
    Memory {
        /// Display name / format hint.
        name: String,
        /// Raw document bytes.
        bytes: Arc<[u8]>,
    },
}

impl DocumentSource {
    /// Returns the local path if this tab originated from a local filesystem file.
    #[must_use]
    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Self::LocalFile(path) => Some(path.as_path()),
            Self::HttpUrl { .. } | Self::Memory { .. } => None,
        }
    }

    /// Returns the progressive HTTP source if this tab was opened from a URL.
    #[must_use]
    pub fn http_source(&self) -> Option<&Arc<HttpRangeSource>> {
        match self {
            Self::HttpUrl { source, .. } => Some(source),
            Self::LocalFile(_) | Self::Memory { .. } => None,
        }
    }

    /// Returns a display path or URL suitable for the document info dialog and JS `doc.path`.
    #[must_use]
    pub fn display_location(&self) -> String {
        match self {
            Self::LocalFile(path) => path.display().to_string(),
            Self::HttpUrl { url, .. } => url.clone(),
            Self::Memory { name, .. } => name.clone(),
        }
    }
}

/// Active modal dialog displayed over the document workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalDialog {
    /// Dynamic `F1` keyboard shortcut help overlay.
    Help,
    /// Document metadata, format, encryption, and permissions dialog (`i`).
    DocInfo,
    /// Password entry prompt for an encrypted PDF.
    PasswordPrompt {
        /// Currently typed password characters (masked when rendered).
        input: String,
        /// Error message from a rejected attempt, if any.
        error: Option<String>,
    },
    /// Confirmation prompt before opening an external URI (`http:`, `https:`, `mailto:`, etc.).
    ConfirmExternalUri {
        /// External URI requested by a document link.
        uri: String,
    },
    /// Confirmation prompt before opening a remote local file (`GoToR`).
    ConfirmRemoteFile {
        /// Path written inside the PDF link.
        path: String,
    },
    /// Confirmation prompt before launching an external application (`/Launch`).
    ConfirmLaunch {
        /// Target executable / document written in the PDF.
        target: String,
    },
    /// Confirmation prompt before quitting with unsaved PDF edits.
    ConfirmQuitUnsaved {
        /// Titles of tabs containing unsaved edits.
        dirty_tabs: Vec<String>,
    },
    /// Explicit opt-in consent prompt for enabling sandboxed PDF `JavaScript`.
    JsConsentPrompt,
    /// Password entry prompt for signing a PDF with a chosen PKCS#12 file.
    Pkcs12PasswordPrompt {
        /// Selected `.p12` / `.pfx` path.
        path: PathBuf,
        /// Typed certificate password.
        input: String,
        /// Error message if unlocking failed.
        error: Option<String>,
    },
}

/// Live text selection state on one document page.
#[derive(Debug, Clone, PartialEq)]
pub struct TextSelectionState {
    /// 0-based page index where the selection lives.
    pub page: usize,
    /// Selection anchor in page space.
    pub anchor: Point,
    /// Selection focus (moving endpoint) in page space.
    pub focus: Point,
    /// Selection granularity (character, word, line, or block).
    pub mode: SelectionMode,
    /// Highlight quads in page space.
    pub quads: Vec<Quad>,
    /// Extracted Unicode text covered by the selection.
    pub text: String,
    /// Whether the user is actively dragging the selection endpoint.
    pub is_dragging: bool,
    /// Whether releasing the drag immediately copies to clipboard (right-button quick-copy).
    pub auto_copy_on_release: bool,
}

/// Independent state for one open document tab.
#[derive(Debug)]
pub struct DocumentTab {
    /// Unique tab identifier.
    pub id: TabId,
    /// Display title shown in the tab strip and window title.
    pub title: String,
    /// Document source (local path, HTTP range source, or memory bytes).
    pub source: DocumentSource,
    /// Active [`Document`] handle (may be a reflowed book when PDF reflow is toggled on).
    pub document: Document,
    /// Original fixed-layout PDF preserved while fixed-to-reflow mode is active.
    pub original_fixed: Option<Document>,
    /// Open options used to load or reload this document.
    pub open_options: OpenOptions,
    /// Smooth viewport camera, layout mode, rotation, history, and bookmarks.
    pub viewport: Viewport,
    /// Chronological undo/redo snapshot history (present for unlocked editable PDFs).
    pub history: Option<SnapshotHistory>,
    /// Byte-bounded LRU tile, preview, and thumbnail cache.
    pub cache: TileCache,
    /// ISO 32000-2 presentation page transition and auto-advance state.
    pub transitions: TransitionState,
    /// Outline / TOC panel.
    pub outline: OutlinePanel,
    /// Page thumbnails panel.
    pub thumbnails: ThumbnailPanel,
    /// Optional Content Groups (OCG layers) panel.
    pub layers: LayersPanel,
    /// Live parallel search panel.
    pub search: SearchPanel,
    /// Annotations panel.
    pub annotations: AnnotationsPanel,
    /// `AcroForm` fields & interaction panel.
    pub forms: FormsPanel,
    /// True redaction panel.
    pub redaction: RedactionPanel,
    /// Digital signatures panel.
    pub signatures: SignaturesPanel,
    /// Sandboxed `JavaScript` console panel.
    pub js_console: JsConsolePanel,
    /// Display color, ICC, proofing, and spot separations panel.
    pub color: ColorPanel,
    /// Whether hyperlink bounding boxes are highlighted (`L`).
    pub link_highlights: bool,
    /// Whether interactive form fields are highlighted (`F`).
    pub form_highlights: bool,
    /// Whether presentation mode is active (`p` / `-T`).
    pub presentation_mode: bool,
    /// Saved view mode before entering presentation mode so exiting restores cleanly.
    prev_view_mode: ViewMode,
    /// Active text selection on a page, if any.
    pub selection: Option<TextSelectionState>,
    /// Whether middle/left drag panning is active.
    pub is_panning: bool,
    /// Last pointer coordinate in canvas pixels for drag deltas.
    pub last_pointer: Option<Point>,
    /// Tooltip shown in the status bar while hovering links or form widgets.
    pub hover_tooltip: Option<String>,
    /// Accumulated non-fatal document warnings shown in a dismissible diagnostics banner.
    pub warnings: Vec<String>,
    /// Whether the user dismissed the current diagnostics banner.
    pub warnings_dismissed: bool,
    /// Lazily extracted structured text pages (cleared on edit/reload/reflow).
    cached_text: HashMap<usize, Arc<TextPage>>,
    /// Lazily cached page links (cleared on edit/reload/reflow).
    cached_links: HashMap<usize, Vec<Link>>,
}

impl DocumentTab {
    /// Builds a [`DocumentTab`] from an already-opened [`Document`].
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "public tab constructor accepting independent document and viewport parameters"
    )]
    pub fn from_document(
        id: TabId,
        title: String,
        source: DocumentSource,
        document: Document,
        open_options: OpenOptions,
        config: &ViewerConfig,
        canvas_size: (f32, f32),
        initial_page_1based: Option<usize>,
    ) -> Self {
        let page_sizes = collect_page_sizes(&document);
        let initial_dpi = match config.initial_zoom {
            InitialZoomMode::Dpi(dpi) => dpi,
            _ => DEFAULT_DPI,
        };
        let mut viewport = Viewport::new(page_sizes, canvas_size.0, canvas_size.1, initial_dpi);
        match config.initial_zoom {
            InitialZoomMode::Dpi(_) => {}
            InitialZoomMode::FitWidth => {
                viewport.set_fit_mode(FitMode::FitWidth);
                viewport.settle_animation();
            }
            InitialZoomMode::FitHeight => {
                viewport.set_fit_mode(FitMode::FitHeight);
                viewport.settle_animation();
            }
            InitialZoomMode::FitPage => {
                viewport.set_fit_mode(FitMode::FitPage);
                viewport.settle_animation();
            }
        }
        if let Some(page1) = initial_page_1based
            && page1 > 0
            && viewport.page_count() > 0
        {
            viewport.jump_to_page_immediate((page1 - 1).min(viewport.page_count() - 1));
        }

        let mut color_settings = DisplayColorSettings {
            filter_mode: config.color_mode,
            black_tint: config.black_tint,
            white_tint: config.white_tint,
            gamma: config.gamma,
            anti_aliasing: config.anti_aliasing,
            ..DisplayColorSettings::default()
        };
        if let Some(icc_path) = &config.icc_profile {
            match fs::read(icc_path) {
                Ok(bytes) => color_settings.load_icc_bytes(&bytes),
                Err(err) => color_settings
                    .icc_warnings
                    .push(format!("Failed to read ICC profile: {err}")),
            }
        }

        let js_consent = if config.disable_javascript {
            JsConsentState::DisabledByCli
        } else {
            JsConsentState::DisabledDefault
        };

        let mut tab = Self {
            id,
            title,
            source,
            document,
            original_fixed: None,
            open_options,
            viewport,
            history: None,
            cache: TileCache::default(),
            transitions: TransitionState::new(),
            outline: OutlinePanel::default(),
            thumbnails: ThumbnailPanel::default(),
            layers: LayersPanel::default(),
            search: SearchPanel::default(),
            annotations: AnnotationsPanel::default(),
            forms: FormsPanel::default(),
            redaction: RedactionPanel::default(),
            signatures: SignaturesPanel::default(),
            js_console: JsConsolePanel::new(js_consent),
            color: ColorPanel {
                settings: color_settings,
                page_inks: Vec::new(),
            },
            link_highlights: false,
            form_highlights: false,
            presentation_mode: false,
            prev_view_mode: ViewMode::Continuous,
            selection: None,
            is_panning: false,
            last_pointer: None,
            hover_tooltip: None,
            warnings: Vec::new(),
            warnings_dismissed: false,
            cached_text: HashMap::new(),
            cached_links: HashMap::new(),
        };
        tab.sync_from_document(&CancelToken::new());
        if config.start_presentation {
            tab.enter_presentation_mode();
        }
        tab
    }

    /// Synchronizes all panels, history, warnings, and viewport page sizes with `self.document`.
    pub fn sync_from_document(&mut self, cancel: &CancelToken) {
        self.cached_text.clear();
        self.cached_links.clear();
        self.outline.load(self.document.outline());
        self.layers.load_from_document(&self.document);
        let new_warnings = self.document.take_warnings();
        if !new_warnings.is_empty() {
            self.warnings.extend(new_warnings);
            self.warnings_dismissed = false;
        }
        if !self.color.settings.icc_warnings.is_empty() {
            for warn in &self.color.settings.icc_warnings {
                if !self.warnings.contains(warn) {
                    self.warnings.push(warn.clone());
                }
            }
        }
        if let Some(pdf_file) = self.document.pdf_file().cloned() {
            if self.history.is_none() {
                self.history = Some(SnapshotHistory::new(pdf_file.clone()));
            }
            let page = self.viewport.current_page();
            self.annotations.refresh(&pdf_file, page);
            self.forms.refresh(&pdf_file);
            self.signatures.refresh_and_verify(&pdf_file);
            if let Some(pdf_doc) = self.document.as_pdf() {
                self.color.refresh_page_inks(pdf_doc, page, cancel);
            }
        }
    }

    /// Returns `true` when this tab holds unsaved PDF edits.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.history.as_ref().is_some_and(SnapshotHistory::is_dirty)
    }

    /// Returns the active [`LayerState`] override if this document has PDF layers.
    #[must_use]
    pub fn active_layers(&self) -> Option<&LayerState> {
        self.layers.layer_state()
    }

    /// Returns a formatted label for the current page (custom PDF `/PageLabels` or 1-based index).
    #[must_use]
    pub fn current_page_label(&self) -> String {
        let total = self.viewport.page_count();
        if total == 0 {
            return if self.document.needs_password() {
                "Locked".to_owned()
            } else {
                "0/0".to_owned()
            };
        }
        let idx = self.viewport.current_page();
        match self.document.page_label(idx) {
            Some(label) => format!("{label} ({}/{total})", idx + 1),
            None => format!("{}/{total}", idx + 1),
        }
    }

    /// Attempts to unlock an encrypted PDF tab with `password`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if decryption fails for a reason other than a wrong password.
    pub fn unlock_password(&mut self, password: &str) -> Result<bool, ViewerError> {
        let ok = self.document.authenticate(password)?;
        if ok {
            self.open_options.password = Some(password.to_owned());
            self.viewport
                .set_page_sizes(collect_page_sizes(&self.document));
            self.history = self.document.pdf_file().cloned().map(SnapshotHistory::new);
            self.cache.clear();
            self.cache.bump_generation();
            self.sync_from_document(&CancelToken::new());
        }
        Ok(ok)
    }

    /// Reloads the tab's document from disk or memory, preserving page, scroll, and zoom.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if re-reading or re-opening fails.
    pub fn reload(&mut self) -> Result<(), ViewerError> {
        let saved_pos = self.viewport.bookmark_pos();
        let reopened = match &self.source {
            DocumentSource::LocalFile(path) => Document::open_with(path, &self.open_options)?,
            DocumentSource::Memory { name, bytes } => {
                Document::from_bytes(Arc::clone(bytes), Some(name.as_str()), &self.open_options)?
            }
            DocumentSource::HttpUrl { url, source } => {
                let (bytes, available) = source.snapshot();
                let mut opts = self.open_options.clone();
                opts.available = available;
                Document::from_bytes(bytes, Some(url.as_str()), &opts)?
            }
        };
        self.document = reopened;
        self.original_fixed = None;
        self.history = self.document.pdf_file().cloned().map(SnapshotHistory::new);
        self.viewport
            .set_page_sizes(collect_page_sizes(&self.document));
        self.viewport.restore_bookmark(saved_pos);
        self.cache.clear();
        self.cache.bump_generation();
        self.sync_from_document(&CancelToken::new());
        Ok(())
    }

    /// Saves edits in place for a local PDF file (using incremental save by default).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the document is not a local editable PDF or writing fails.
    pub fn save_in_place(&mut self) -> Result<PathBuf, ViewerError> {
        let path = self
            .source
            .local_path()
            .ok_or_else(|| {
                ViewerError::InvalidState(
                    "document has no local path; use Save As instead".to_owned(),
                )
            })?
            .to_path_buf();
        self.save_as(&path)?;
        Ok(path)
    }

    /// Saves the active PDF snapshot to `path`, updating the tab's local path and clearing dirty
    /// status.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if this document is not a PDF, is locked, or saving fails.
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<(), ViewerError> {
        let path_ref = path.as_ref();
        self.document
            .save_pdf_to_path(path_ref, &WriteOptions::default())?;
        if let Some(history) = &mut self.history {
            history.mark_saved();
        }
        self.source = DocumentSource::LocalFile(path_ref.to_path_buf());
        if let Some(name) = path_ref.file_name() {
            self.title = name.to_string_lossy().into_owned();
        }
        Ok(())
    }

    /// Commits a modified [`PdfFile`] snapshot into history, updates [`Self::document`], performs
    /// surgical tile cache invalidation via [`Document::page_change_since`], and refreshes panels.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if replacing the PDF snapshot fails.
    pub fn commit_pdf_snapshot(
        &mut self,
        operation_name: impl Into<String>,
        new_file: PdfFile,
        cancel: &CancelToken,
    ) -> Result<(), ViewerError> {
        let earlier = self.document.clone();
        let updated = self.document.with_pdf_file(new_file.clone())?;
        if let Some(history) = &mut self.history {
            history.push_snapshot(operation_name, new_file.clone());
        } else {
            self.history = Some(SnapshotHistory::new(new_file.clone()));
        }
        self.document = updated;
        self.after_pdf_snapshot_changed(&earlier, &new_file, cancel);
        Ok(())
    }

    /// Undoes the last PDF edit step, returning the undone operation name if one existed.
    pub fn undo(&mut self, cancel: &CancelToken) -> Option<String> {
        let undone_name = self.history.as_ref()?.undo_name()?.to_owned();
        let new_file = self.history.as_mut()?.undo()?.clone();
        let earlier = self.document.clone();
        if let Ok(updated) = self.document.with_pdf_file(new_file.clone()) {
            self.document = updated;
            self.after_pdf_snapshot_changed(&earlier, &new_file, cancel);
            return Some(undone_name);
        }
        None
    }

    /// Redoes the next PDF edit step, returning the redone operation name if one existed.
    pub fn redo(&mut self, cancel: &CancelToken) -> Option<String> {
        let redone_name = self.history.as_ref()?.redo_name()?.to_owned();
        let new_file = self.history.as_mut()?.redo()?.clone();
        let earlier = self.document.clone();
        if let Ok(updated) = self.document.with_pdf_file(new_file.clone()) {
            self.document = updated;
            self.after_pdf_snapshot_changed(&earlier, &new_file, cancel);
            return Some(redone_name);
        }
        None
    }

    /// Jumps directly to snapshot `index` in [`SnapshotHistory`].
    pub fn jump_history(&mut self, index: usize, cancel: &CancelToken) -> bool {
        let Some(new_file) = self
            .history
            .as_mut()
            .and_then(|h| h.jump_to(index))
            .cloned()
        else {
            return false;
        };
        let earlier = self.document.clone();
        if let Ok(updated) = self.document.with_pdf_file(new_file.clone()) {
            self.document = updated;
            self.after_pdf_snapshot_changed(&earlier, &new_file, cancel);
            return true;
        }
        false
    }

    fn after_pdf_snapshot_changed(
        &mut self,
        earlier: &Document,
        new_file: &PdfFile,
        cancel: &CancelToken,
    ) {
        let visible_pages: Vec<usize> = self
            .viewport
            .visible_placements()
            .into_iter()
            .map(|p| p.page)
            .collect();
        self.cache.invalidate_diff(
            earlier,
            &self.document,
            &visible_pages,
            self.viewport.dpi(),
            self.viewport.rotation(),
            cancel,
        );
        self.viewport
            .set_page_sizes(collect_page_sizes(&self.document));
        self.cached_text.clear();
        self.cached_links.clear();
        self.js_console.sync_file(new_file);
        let page = self.viewport.current_page();
        self.annotations.refresh(new_file, page);
        self.forms.refresh(new_file);
        self.signatures.refresh_and_verify(new_file);
        if let Some(pdf_doc) = self.document.as_pdf() {
            self.color.refresh_page_inks(pdf_doc, page, cancel);
        }
    }

    /// Returns lazily extracted structured [`TextPage`] for `page_index`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if text extraction fails.
    pub fn text_page(&mut self, page_index: usize) -> Result<Arc<TextPage>, ViewerError> {
        if let Some(cached) = self.cached_text.get(&page_index) {
            return Ok(Arc::clone(cached));
        }
        let text = Arc::new(
            self.document
                .page(page_index)?
                .text(&StextOptions::semantic())?,
        );
        self.cached_text.insert(page_index, Arc::clone(&text));
        Ok(text)
    }

    /// Returns lazily cached links on `page_index`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if reading page links fails.
    pub fn page_links(&mut self, page_index: usize) -> Result<&[Link], ViewerError> {
        if !self.cached_links.contains_key(&page_index) {
            let links = self.document.page(page_index)?.links()?;
            self.cached_links.insert(page_index, links);
        }
        Ok(self
            .cached_links
            .get(&page_index)
            .map_or(&[], Vec::as_slice))
    }

    /// Adjusts e-book / reflowable document font size by `delta_pt` (`<` / `>`), re-laying out
    /// while preserving normalized reading position.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if re-layout fails.
    pub fn adjust_font_size(&mut self, delta_pt: f32) -> Result<bool, ViewerError> {
        if !self.document.is_reflowable() {
            return Ok(false);
        }
        let mut layout = self.document.layout().clone();
        let next_size = (layout.font_size + delta_pt).clamp(6.0, 48.0);
        if (next_size - layout.font_size).abs() < 0.01 {
            return Ok(false);
        }
        let total_before = self.viewport.page_count().max(1);
        let progress = self.viewport.current_page() as f32 / total_before as f32;

        layout.font_size = next_size;
        let Some(relaid) = self.document.with_layout(&layout) else {
            return Ok(false);
        };
        self.open_options.layout = layout;
        self.document = relaid;
        let sizes = collect_page_sizes(&self.document);
        let new_total = sizes.len();
        self.viewport.set_page_sizes(sizes);
        if new_total > 0 {
            let target_page = ((progress * new_total as f32).round() as usize).min(new_total - 1);
            self.viewport.jump_to_page_immediate(target_page);
        }
        self.cache.clear();
        self.cache.bump_generation();
        self.cached_text.clear();
        self.cached_links.clear();
        Ok(true)
    }

    /// Toggles fixed-to-reflow view for a fixed-layout document (PDF/XPS/etc.) using
    /// [`rupdf::reflow_document`], preserving normalized reading progress.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if reflow conversion fails.
    pub fn toggle_pdf_reflow(&mut self) -> Result<bool, ViewerError> {
        let total_before = self.viewport.page_count().max(1);
        let progress = self.viewport.current_page() as f32 / total_before as f32;

        if let Some(original) = self.original_fixed.take() {
            self.document = original;
        } else {
            if self.document.is_reflowable() {
                return Ok(false);
            }
            let layout = self.open_options.layout.clone();
            let reflowed = reflow_document(&self.document, &layout, &self.open_options)?;
            let original = std::mem::replace(&mut self.document, reflowed);
            self.original_fixed = Some(original);
        }

        let sizes = collect_page_sizes(&self.document);
        let new_total = sizes.len();
        self.viewport.set_page_sizes(sizes);
        if new_total > 0 {
            let target_page = ((progress * new_total as f32).round() as usize).min(new_total - 1);
            self.viewport.jump_to_page_immediate(target_page);
        }
        self.cache.clear();
        self.cache.bump_generation();
        self.cached_text.clear();
        self.cached_links.clear();
        Ok(true)
    }

    /// Fetches missing byte `range` from [`HttpRangeSource`] and refreshes the opened progressive
    /// [`Document`] snapshot cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if downloading or reopening fails.
    pub fn fetch_missing_http_range(
        &mut self,
        range: Range<u64>,
        cancel: &CancelToken,
    ) -> Result<bool, ViewerError> {
        let Some(http_src) = self.source.http_source().cloned() else {
            return Ok(false);
        };
        let start = usize::try_from(range.start).unwrap_or(0);
        let end = usize::try_from(range.end).unwrap_or(usize::MAX);
        http_src.ensure_range(start..end, cancel)?;
        let (bytes, available) = http_src.snapshot();
        let mut opts = self.open_options.clone();
        opts.available = available;
        let url = http_src.url().to_owned();
        let updated = Document::from_bytes(bytes, Some(url.as_str()), &opts)?;
        self.document = updated;
        self.viewport
            .set_page_sizes(collect_page_sizes(&self.document));
        self.cache.bump_generation();
        Ok(true)
    }

    /// Enters presentation mode (single-page `FitPage` layout with PDF transitions enabled).
    pub fn enter_presentation_mode(&mut self) {
        if self.presentation_mode {
            return;
        }
        self.prev_view_mode = self.viewport.view_mode();
        self.presentation_mode = true;
        self.viewport.set_view_mode(ViewMode::Single);
        self.viewport.set_fit_mode(FitMode::FitPage);
        self.viewport.settle_animation();
    }

    /// Exits presentation mode, restoring the previous view mode and cancelling transitions.
    pub fn exit_presentation_mode(&mut self) {
        if !self.presentation_mode {
            return;
        }
        self.presentation_mode = false;
        self.transitions.reset();
        self.viewport.set_view_mode(self.prev_view_mode);
    }

    /// Starts a PDF page transition animation from `from_page` to `to_page` when in presentation
    /// mode.
    pub fn maybe_start_transition(
        &mut self,
        from_page: usize,
        to_page: usize,
        cancel: &CancelToken,
    ) {
        if !self.presentation_mode || from_page == to_page {
            return;
        }
        let Ok(presentation) = self.document.page(to_page).and_then(|p| p.presentation()) else {
            return;
        };
        let (cw, ch) = self.viewport.viewport_size();
        let width = (cw.round() as u32).clamp(1, 1920);
        let height = (ch.round() as u32).clamp(1, 1080);

        let Ok(from_frame) = render_page_transition_frame(
            &self.document,
            from_page,
            width,
            height,
            self.viewport.rotation(),
            &self.color.settings,
            self.active_layers(),
            cancel,
        ) else {
            return;
        };
        let Ok(to_frame) = render_page_transition_frame(
            &self.document,
            to_page,
            width,
            height,
            self.viewport.rotation(),
            &self.color.settings,
            self.active_layers(),
            cancel,
        ) else {
            return;
        };
        self.transitions.start(from_frame, to_frame, presentation);
    }

    /// Refreshes page-specific panels when the active page changes.
    pub fn on_page_changed(&mut self, cancel: &CancelToken) {
        let page = self.viewport.current_page();
        self.thumbnails.selected_page = page;
        if let Some(pdf_file) = self.document.pdf_file().cloned() {
            self.annotations.refresh(&pdf_file, page);
            if let Some(pdf_doc) = self.document.as_pdf() {
                self.color.refresh_page_inks(pdf_doc, page, cancel);
            }
        }
    }

    /// Collects key-value metadata lines for the `i` document information dialog.
    #[must_use]
    pub fn doc_info_lines(&self) -> Vec<(String, String)> {
        let mut lines = vec![
            ("File".to_owned(), self.source.display_location()),
            ("Pages".to_owned(), self.viewport.page_count().to_string()),
            (
                "Zoom".to_owned(),
                format!(
                    "{:.0} DPI ({:.0}%)",
                    self.viewport.dpi(),
                    self.viewport.scale() * 100.0
                ),
            ),
            (
                "Layout".to_owned(),
                self.viewport.view_mode().label().to_owned(),
            ),
        ];
        let keys = [
            (MetadataKey::Format, "Format"),
            (MetadataKey::Encryption, "Encryption"),
            (MetadataKey::Title, "Title"),
            (MetadataKey::Author, "Author"),
            (MetadataKey::Subject, "Subject"),
            (MetadataKey::Keywords, "Keywords"),
            (MetadataKey::Creator, "Creator"),
            (MetadataKey::Producer, "Producer"),
            (MetadataKey::CreationDate, "Created"),
            (MetadataKey::ModificationDate, "Modified"),
            (MetadataKey::Language, "Language"),
        ];
        for (key, label) in keys {
            if let Some(value) = self.document.metadata(key)
                && !value.is_empty()
            {
                lines.push((label.to_owned(), value));
            }
        }
        let perms = self.document.permissions();
        let mut perm_flags = Vec::new();
        if perms.allows(Permissions::PRINT) {
            perm_flags.push("Print");
        }
        if perms.allows(Permissions::COPY) {
            perm_flags.push("Copy");
        }
        if perms.allows(Permissions::MODIFY) {
            perm_flags.push("Modify");
        }
        if perms.allows(Permissions::ANNOTATE) {
            perm_flags.push("Annotate");
        }
        if perms.allows(Permissions::FILL_FORMS) {
            perm_flags.push("FillForms");
        }
        lines.push((
            "Permissions".to_owned(),
            if perm_flags.is_empty() {
                "Restricted".to_owned()
            } else {
                perm_flags.join(", ")
            },
        ));
        if let Some(http) = self.source.http_source() {
            let p = http.progress();
            let total = p
                .total_bytes
                .map_or_else(|| "unknown".to_owned(), |n| format!("{n} bytes"));
            lines.push((
                "HTTP Transfer".to_owned(),
                format!(
                    "{} / {total} (ranges: {})",
                    p.downloaded_bytes,
                    if p.range_mode { "yes" } else { "streaming" }
                ),
            ));
        }
        lines
    }
}

/// Top-level multi-tab desktop viewer workspace & input controller.
#[derive(Debug)]
pub struct ViewerApp {
    /// Startup configuration parsed from CLI flags.
    pub config: ViewerConfig,
    /// Active customizable keyboard binding table.
    pub keymap: Keymap,
    /// Multi-key prefix accumulator (`<N>g`, `<N>z`, `<0..9>m`, `'0..9`).
    pub prefix: PrefixState,
    /// Open document tabs.
    tabs: Vec<DocumentTab>,
    /// Index of the active tab inside [`Self::tabs`].
    active_tab: usize,
    next_tab_id: u64,
    /// Active collapsible sidebar panel, if open.
    pub active_panel: Option<PanelKind>,
    /// Sidebar panel width in logical pixels.
    pub sidebar_width: f32,
    /// Active modal dialog overlay, if any.
    pub modal: Option<ModalDialog>,
    /// Active window fullscreen state.
    pub fullscreen: FullscreenState,
    /// High-contrast UI theme toggle for accessibility.
    pub high_contrast: bool,
    /// Active UI scale factor (from `-Y` / `--ui-scale` or OS DPI scale).
    pub ui_scale: f32,
    /// Current window inner pixel dimensions `(width, height)`.
    pub window_size: (u32, u32),
    /// Latest status bar & screen-reader live announcement string.
    pub status_message: String,
    /// Monotonic counter incremented on every status change.
    pub status_seq: u64,
    /// Shared cooperative cancellation token.
    pub cancel: CancelToken,
    /// Optional asynchronous background tile worker (enabled by desktop platform runtime).
    tile_worker: Option<AsyncTileWorker>,
}

impl ViewerApp {
    /// Creates an empty [`ViewerApp`] configured from `config`.
    #[must_use]
    pub fn new(mut config: ViewerConfig) -> Self {
        let mut keymap = Keymap::mupdf_defaults();
        let mut startup_status = String::from("Ready");

        if let Some(css_path) = &config.user_css_path {
            match fs::read_to_string(css_path) {
                Ok(css) => config.layout.user_css = css,
                Err(err) => startup_status = format!("Warning: could not read user CSS: {err}"),
            }
        }
        if let Some(keymap_path) = &config.keymap_path {
            match Keymap::load_file(keymap_path) {
                Ok((loaded, conflicts)) => {
                    keymap = loaded;
                    if !conflicts.is_empty() {
                        startup_status =
                            format!("Loaded keymap with {} conflict(s)", conflicts.len());
                    }
                }
                Err(err) => {
                    startup_status = format!("Warning: could not load keymap: {err}");
                }
            }
        }

        let fullscreen = if config.start_presentation {
            FullscreenState::Borderless
        } else {
            FullscreenState::Windowed
        };
        let ui_scale = config.ui_scale.unwrap_or(1.0);

        Self {
            config,
            keymap,
            prefix: PrefixState::new(),
            tabs: Vec::new(),
            active_tab: 0,
            next_tab_id: 1,
            active_panel: None,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            modal: None,
            fullscreen,
            high_contrast: false,
            ui_scale,
            window_size: (1280, 840),
            status_message: startup_status,
            status_seq: 1,
            cancel: CancelToken::new(),
            tile_worker: None,
        }
    }

    /// Attaches an [`AsyncTileWorker`] so visible tiles, previews, and thumbnails render off the UI
    /// thread.
    pub fn attach_tile_worker(&mut self, worker: AsyncTileWorker) {
        self.tile_worker = Some(worker);
    }

    /// Opens all startup targets parsed in `self.config.targets`.
    ///
    /// # Errors
    ///
    /// Returns the first error if opening a target fails.
    pub fn open_startup_targets(&mut self) -> Result<(), ViewerError> {
        let targets: Vec<OpenTarget> = self.config.targets.clone();
        for item in targets {
            match item.target {
                DocumentTarget::LocalPath(path) => {
                    self.open_local(path, item.initial_page)?;
                }
                DocumentTarget::HttpUrl(url) => {
                    self.open_http(url, item.initial_page)?;
                }
            }
        }
        if !self.tabs.is_empty() {
            self.active_tab = 0;
        }
        Ok(())
    }

    /// Computes the current document canvas size `(width, height)` in pixels after subtracting chrome.
    #[must_use]
    pub fn canvas_size(&self) -> (f32, f32) {
        let (w, h) = self.window_size;
        let presentation = self.active_tab().is_some_and(|tab| tab.presentation_mode);
        if presentation {
            return ((w as f32).max(1.0), (h as f32).max(1.0));
        }
        let sidebar = if self.active_panel.is_some() {
            self.sidebar_width * self.ui_scale
        } else {
            0.0
        };
        let top = (TAB_BAR_HEIGHT + TOOLBAR_HEIGHT) * self.ui_scale;
        let bottom = STATUS_BAR_HEIGHT * self.ui_scale;
        let cw = (w as f32 - sidebar).max(64.0);
        let ch = (h as f32 - top - bottom).max(64.0);
        (cw, ch)
    }

    /// Returns the canvas origin `(x, y)` inside the window framebuffer.
    #[must_use]
    pub fn canvas_origin(&self) -> Point {
        let presentation = self.active_tab().is_some_and(|tab| tab.presentation_mode);
        if presentation {
            return Point::new(0.0, 0.0);
        }
        let x = if self.active_panel.is_some() {
            self.sidebar_width * self.ui_scale
        } else {
            0.0
        };
        let y = (TAB_BAR_HEIGHT + TOOLBAR_HEIGHT) * self.ui_scale;
        Point::new(x, y)
    }

    /// Updates window inner dimensions and resizes every open tab's viewport.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.window_size = (width.max(1), height.max(1));
        self.sync_viewport_sizes();
    }

    /// Updates the effective UI scale factor (e.g. from `winit::ScaleFactorChanged`) unless pinned
    /// by `-Y` / `--ui-scale`.
    pub fn set_display_scale(&mut self, scale_factor: f32) {
        if self.config.ui_scale.is_none() && scale_factor.is_finite() && scale_factor > 0.0 {
            self.ui_scale = scale_factor.clamp(0.5, 4.0);
            self.sync_viewport_sizes();
        }
    }

    fn sync_viewport_sizes(&mut self) {
        let (cw, ch) = self.canvas_size();
        for tab in &mut self.tabs {
            tab.viewport.resize(cw, ch);
        }
    }

    fn build_open_options(&self) -> OpenOptions {
        let mut opts = OpenOptions::default();
        opts.password = self.config.password.clone();
        opts.layout = self.config.layout.clone();
        opts.limits = self.config.limits;
        opts.cancel = self.cancel.clone();
        opts
    }

    /// Opens a local document file into a new active tab.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if opening the file fails.
    pub fn open_local(
        &mut self,
        path: impl Into<PathBuf>,
        initial_page_1based: Option<usize>,
    ) -> Result<TabId, ViewerError> {
        let path = path.into();
        let opts = self.build_open_options();
        let document = Document::open_with(&path, &opts)?;
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let id = self.push_tab(
            title,
            DocumentSource::LocalFile(path),
            document,
            opts,
            initial_page_1based,
        );
        Ok(id)
    }

    /// Opens an in-memory document buffer into a new active tab.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if opening the buffer fails.
    pub fn open_bytes(
        &mut self,
        name: impl Into<String>,
        bytes: Arc<[u8]>,
        initial_page_1based: Option<usize>,
    ) -> Result<TabId, ViewerError> {
        let name = name.into();
        let opts = self.build_open_options();
        let document = Document::from_bytes(Arc::clone(&bytes), Some(name.as_str()), &opts)?;
        let id = self.push_tab(
            name.clone(),
            DocumentSource::Memory { name, bytes },
            document,
            opts,
            initial_page_1based,
        );
        Ok(id)
    }

    /// Opens a remote HTTP/HTTPS document using `ureq` progressive byte-range loading.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] on HTTP or document decoding failure.
    pub fn open_http(
        &mut self,
        url: impl Into<String>,
        initial_page_1based: Option<usize>,
    ) -> Result<TabId, ViewerError> {
        let cfg = HttpConfig::default();
        let transport = Arc::new(UreqTransport::new(&cfg));
        self.open_http_with_transport(url, initial_page_1based, cfg, transport)
    }

    /// Opens a remote HTTP/HTTPS document using an explicit [`HttpTransport`] (supports offline
    /// mock transports in tests).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] on HTTP or document decoding failure.
    pub fn open_http_with_transport(
        &mut self,
        url: impl Into<String>,
        initial_page_1based: Option<usize>,
        http_config: HttpConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<TabId, ViewerError> {
        let url = url.into();
        let source = Arc::new(HttpRangeSource::with_transport(
            url.clone(),
            http_config,
            transport,
        ));
        source.initialize(&self.cancel)?;
        let (bytes, available) = source.snapshot();
        let mut opts = self.build_open_options();
        opts.available = available;

        // If the first chunk alone triggers MissingData during open (e.g. non-linearized PDF with
        // trailer at EOF), fetch the tail chunk or fall back cleanly so opening always succeeds.
        let document = match Document::from_bytes(bytes, Some(url.as_str()), &opts) {
            Ok(doc) => doc,
            Err(rupdf::Error::MissingData(range)) => {
                let start = usize::try_from(range.start).unwrap_or(0);
                let end = usize::try_from(range.end).unwrap_or(usize::MAX);
                source.ensure_range(start..end, &self.cancel)?;
                let (bytes2, avail2) = source.snapshot();
                opts.available = avail2;
                match Document::from_bytes(bytes2, Some(url.as_str()), &opts) {
                    Ok(doc) => doc,
                    Err(rupdf::Error::MissingData(_)) => {
                        source.download_remaining(&self.cancel)?;
                        let (full_bytes, full_avail) = source.snapshot();
                        opts.available = full_avail;
                        Document::from_bytes(full_bytes, Some(url.as_str()), &opts)?
                    }
                    Err(err) => return Err(ViewerError::Document(err)),
                }
            }
            Err(err) => return Err(ViewerError::Document(err)),
        };

        let title = DocumentTarget::HttpUrl(url.clone()).display_name();
        let id = self.push_tab(
            title,
            DocumentSource::HttpUrl { url, source },
            document,
            opts,
            initial_page_1based,
        );
        Ok(id)
    }

    fn push_tab(
        &mut self,
        title: String,
        source: DocumentSource,
        document: Document,
        open_options: OpenOptions,
        initial_page_1based: Option<usize>,
    ) -> TabId {
        let id = TabId(self.next_tab_id);
        self.next_tab_id += 1;
        let canvas = self.canvas_size();
        let needs_pw = document.needs_password();
        let tab = DocumentTab::from_document(
            id,
            title.clone(),
            source,
            document,
            open_options,
            &self.config,
            canvas,
            initial_page_1based,
        );
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        if needs_pw {
            self.modal = Some(ModalDialog::PasswordPrompt {
                input: String::new(),
                error: None,
            });
            self.announce(format!("Opened {title} (password required)"));
        } else {
            self.announce(format!("Opened {title}"));
        }
        self.schedule_visible_tiles();
        id
    }

    /// Returns all currently open tabs.
    #[must_use]
    pub fn tabs(&self) -> &[DocumentTab] {
        &self.tabs
    }

    /// Returns the index of the active tab.
    #[must_use]
    pub const fn active_tab_index(&self) -> usize {
        self.active_tab
    }

    /// Returns a reference to the active [`DocumentTab`], if any tab is open.
    #[must_use]
    pub fn active_tab(&self) -> Option<&DocumentTab> {
        self.tabs.get(self.active_tab)
    }

    /// Returns a mutable reference to the active [`DocumentTab`], if any tab is open.
    pub fn active_tab_mut(&mut self) -> Option<&mut DocumentTab> {
        self.tabs.get_mut(self.active_tab)
    }

    /// Switches to tab `index`.
    pub fn select_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        self.active_tab = index;
        if let Some(worker) = &self.tile_worker {
            worker.cancel_inflight();
        }
        if let Some(tab) = self.tabs.get(index) {
            let title = tab.title.clone();
            self.announce(format!("Switched to tab {title}"));
        }
        self.schedule_visible_tiles();
        true
    }

    /// Reorders tab `from` to `to`, keeping the active tab focused.
    pub fn reorder_tab(&mut self, from: usize, to: usize) -> bool {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return false;
        }
        let active_id = self.tabs.get(self.active_tab).map(|t| t.id);
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        if let Some(id) = active_id
            && let Some(pos) = self.tabs.iter().position(|t| t.id == id)
        {
            self.active_tab = pos;
        }
        true
    }

    /// Closes tab `index`, returning `true` if a tab was removed.
    pub fn close_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        let removed = self.tabs.remove(index);
        if self.active_tab >= self.tabs.len() && !self.tabs.is_empty() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.announce(format!("Closed tab {}", removed.title));
        self.schedule_visible_tiles();
        true
    }

    /// Returns the window title reflecting the active tab, page number, and unsaved marker.
    #[must_use]
    pub fn window_title(&self) -> String {
        let Some(tab) = self.active_tab() else {
            return "RuPDF Viewer".to_owned();
        };
        let dirty = if tab.is_dirty() { "*" } else { "" };
        format!(
            "{dirty}{} [{}] - RuPDF",
            tab.title,
            tab.current_page_label()
        )
    }

    /// Updates the status bar and screen-reader live announcement string.
    pub fn announce(&mut self, message: impl Into<String>) {
        self.status_message = message.into();
        self.status_seq = self.status_seq.wrapping_add(1);
    }

    /// Returns `true` while smooth zoom/scroll or a page transition animation is active.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.active_tab()
            .is_some_and(|tab| tab.viewport.is_animating() || tab.transitions.is_active())
    }

    /// Renders all currently visible tiles synchronously into the active tab's [`TileCache`]
    /// (ideal for headless tests and initial single-frame captures).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if rendering fails.
    pub fn render_visible_sync(&mut self) -> Result<usize, ViewerError> {
        let cancel = self.cancel.clone();
        let Some(tab) = self.active_tab_mut() else {
            return Ok(0);
        };
        let layers = tab.layers.layer_state().cloned();
        render_visible_tiles_sync(
            &tab.document,
            &tab.viewport,
            &tab.color.settings,
            layers.as_ref(),
            &mut tab.cache,
            &cancel,
        )
    }

    /// Schedules any missing visible tiles, low-res previews, and sidebar thumbnails on the
    /// attached [`AsyncTileWorker`].
    pub fn schedule_visible_tiles(&mut self) {
        let Some(worker) = &self.tile_worker else {
            return;
        };
        let thumb_panel_open = self.active_panel == Some(PanelKind::Thumbnails);
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        if tab.document.needs_password() || tab.viewport.page_count() == 0 {
            return;
        }
        let doc_gen = tab.cache.generation();
        let fp = tab.color.settings.cache_fingerprint();
        let rot_q = tab.viewport.rotation().quadrants();
        let placements = tab.viewport.visible_placements();

        let mut missing_tiles = Vec::new();
        let mut missing_previews = Vec::new();
        for placed in &placements {
            let pkey = PreviewKey {
                doc_generation: doc_gen,
                page: placed.page,
                rotation_quadrants: rot_q,
                color_fingerprint: fp,
            };
            if tab.cache.peek_preview(pkey).is_none() {
                missing_previews.push(pkey);
            }
            for (tkey, area) in visible_tile_specs(placed, &tab.viewport, doc_gen, fp) {
                if tab.cache.peek_tile(tkey).is_none() {
                    missing_tiles.push((tkey, area));
                }
            }
        }

        let mut missing_thumbs = Vec::new();
        if thumb_panel_open {
            let cur = tab.viewport.current_page();
            let start = cur.saturating_sub(4);
            let end = (cur + 8).min(tab.viewport.page_count());
            for page in start..end {
                let key = ThumbnailKey {
                    doc_generation: doc_gen,
                    page,
                    color_fingerprint: fp,
                };
                if tab.cache.peek_thumbnail(key).is_none() {
                    missing_thumbs.push(key);
                }
            }
        }

        if !missing_tiles.is_empty() || !missing_previews.is_empty() || !missing_thumbs.is_empty() {
            worker.submit(
                tab.document.clone(),
                tab.color.settings.clone(),
                tab.layers.layer_state().cloned(),
                tab.viewport.dpi(),
                tab.viewport.rotation(),
                missing_tiles,
                missing_previews,
                missing_thumbs,
            );
        }
    }

    /// Advances smooth scroll/zoom animation, presentation transitions, auto-advance timers, and
    /// drains finished background tiles.
    pub fn tick(&mut self, dt_secs: f32) -> Vec<PlatformCommand> {
        let mut cmds = Vec::new();
        let mut needs_redraw = false;
        let mut should_reschedule = false;
        let mut missing_ranges: Vec<Range<u64>> = Vec::new();

        if let Some(worker) = &self.tile_worker {
            let completed = worker.drain_completed();
            if !completed.is_empty() {
                needs_redraw = true;
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    for output in completed {
                        match output {
                            RenderOutput::Tile { key, bitmap } => {
                                tab.cache.insert_tile(key, bitmap);
                            }
                            RenderOutput::Preview { key, bitmap } => {
                                tab.cache.insert_preview(key, bitmap);
                            }
                            RenderOutput::Thumbnail { key, bitmap } => {
                                tab.cache.insert_thumbnail(key, bitmap);
                            }
                            RenderOutput::MissingData { range, .. } => {
                                missing_ranges.push(range);
                            }
                        }
                    }
                }
            }
        }

        for range in missing_ranges {
            let cancel = self.cancel.clone();
            if let Some(tab) = self.tabs.get_mut(self.active_tab)
                && tab
                    .fetch_missing_http_range(range, &cancel)
                    .unwrap_or(false)
            {
                should_reschedule = true;
                needs_redraw = true;
            }
        }

        let mut auto_advance = false;
        let mut page_changed = false;
        let cancel = self.cancel.clone();
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let prev_page = tab.viewport.current_page();
            if tab.viewport.step_animation(dt_secs) {
                needs_redraw = true;
                should_reschedule = true;
                if tab.viewport.current_page() != prev_page {
                    tab.on_page_changed(&cancel);
                    page_changed = true;
                }
            }
            let was_transitioning = tab.transitions.is_active();
            if tab.transitions.tick(dt_secs) {
                auto_advance = true;
            }
            if was_transitioning || tab.transitions.is_active() {
                needs_redraw = true;
            }
        }
        if page_changed {
            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
            cmds.push(PlatformCommand::RefreshAccessibility);
        }

        if auto_advance {
            cmds.extend(self.handle_action(Action::NextPage, None));
        }
        if should_reschedule {
            self.schedule_visible_tiles();
        }
        if needs_redraw {
            cmds.push(PlatformCommand::RequestRedraw);
        }
        cmds
    }

    /// Processes a single logical key chord through modals, active text editors, prefix state, and
    /// the customizable [`Keymap`].
    pub fn handle_key_chord(&mut self, chord: KeyChord) -> Vec<PlatformCommand> {
        // 1. Active modal dialog captures keyboard navigation first.
        if self.modal.is_some() {
            return self.handle_modal_key(chord);
        }

        // 2. Search bar input capture when focused.
        if self
            .active_tab()
            .is_some_and(|tab| tab.search.input_focused)
        {
            return self.handle_search_key(chord);
        }

        // 3. Active inline AcroForm TextSession capture.
        if self
            .active_tab()
            .is_some_and(|tab| tab.forms.interaction.text_session().is_some())
        {
            match chord.key {
                KeyCode::Escape => {
                    if let Some(tab) = self.active_tab_mut() {
                        let _ = tab.forms.interaction.cancel_edit();
                    }
                    self.announce("Cancelled form edit");
                    return vec![
                        PlatformCommand::RefreshAccessibility,
                        PlatformCommand::RequestRedraw,
                    ];
                }
                KeyCode::Enter if !chord.modifiers.ctrl => {
                    return self.commit_active_form_text();
                }
                KeyCode::Backspace => {
                    if let Some(tab) = self.active_tab_mut()
                        && let Some(session) = tab.forms.interaction.text_session_mut()
                    {
                        let _ = session.delete_backward();
                    }
                    return vec![PlatformCommand::RequestRedraw];
                }
                KeyCode::Delete => {
                    if let Some(tab) = self.active_tab_mut()
                        && let Some(session) = tab.forms.interaction.text_session_mut()
                    {
                        let _ = session.delete_forward();
                    }
                    return vec![PlatformCommand::RequestRedraw];
                }
                KeyCode::Tab => {
                    let action = if chord.modifiers.shift {
                        Action::FocusPrevWidget
                    } else {
                        Action::FocusNextWidget
                    };
                    return self.handle_action(action, None);
                }
                _ => {}
            }
        }

        // 4. Active JS Console panel input capture when JS Console is open & Enter/Up/Down pressed.
        if self.active_panel == Some(PanelKind::JsConsole) {
            match chord.key {
                KeyCode::Enter => return self.execute_js_console_input(),
                KeyCode::Backspace if !chord.modifiers.ctrl => {
                    if let Some(tab) = self.active_tab_mut() {
                        tab.js_console.input.pop();
                    }
                    return vec![PlatformCommand::RequestRedraw];
                }
                KeyCode::Up => {
                    if let Some(tab) = self.active_tab_mut() {
                        tab.js_console.history_up();
                    }
                    return vec![PlatformCommand::RequestRedraw];
                }
                KeyCode::Down => {
                    if let Some(tab) = self.active_tab_mut() {
                        tab.js_console.history_down();
                    }
                    return vec![PlatformCommand::RequestRedraw];
                }
                _ => {}
            }
        }

        // 5. Standard PrefixState + Keymap resolution.
        match self.prefix.resolve(chord, &self.keymap) {
            KeyResolution::Pending => vec![PlatformCommand::RequestRedraw],
            KeyResolution::Action { action, prefix } => self.handle_action(action, prefix),
            KeyResolution::Unbound => Vec::new(),
        }
    }

    /// Processes typed Unicode text into the currently focused text input (password modal, search
    /// input, JS console prompt, or focused `AcroForm` text widget).
    pub fn handle_text_input(&mut self, text: &str) -> Vec<PlatformCommand> {
        if text.is_empty() || text.chars().all(char::is_control) {
            return Vec::new();
        }
        if let Some(modal) = &mut self.modal {
            match modal {
                ModalDialog::PasswordPrompt { input, error }
                | ModalDialog::Pkcs12PasswordPrompt { input, error, .. } => {
                    input.push_str(text);
                    *error = None;
                    return vec![PlatformCommand::RequestRedraw];
                }
                _ => return Vec::new(),
            }
        }

        if let Some(tab) = self.active_tab_mut()
            && tab.search.input_focused
        {
            tab.search.query.push_str(text);
            return vec![PlatformCommand::RequestRedraw];
        }

        if let Some(tab) = self.active_tab_mut()
            && tab.forms.interaction.text_session().is_some()
        {
            if let Some(file) = tab.document.pdf_file().cloned() {
                if tab.js_console.worker().is_some() {
                    let ks = {
                        let session = tab.forms.interaction.text_session();
                        let worker = tab.js_console.worker();
                        if let (Some(worker), Some(session)) = (worker, session) {
                            let (sel_start, sel_end) = session.selection_utf16();
                            Some(worker.keystroke(
                                session.field_id(),
                                rupdf_pdf::interactive::KeystrokeInput {
                                    current_value: session.text().to_owned(),
                                    change: text.to_owned(),
                                    sel_start,
                                    sel_end,
                                    key_down: true,
                                    will_commit: false,
                                    ..rupdf_pdf::interactive::KeystrokeInput::default()
                                },
                            ))
                        } else {
                            None
                        }
                    };
                    if let Some(Ok((outcome, logs))) = ks {
                        if outcome.accepted
                            && let Some(session) = tab.forms.interaction.text_session_mut()
                        {
                            let _ = session.insert(&outcome.change);
                        }
                        tab.js_console.append_logs(logs);
                    }
                } else {
                    let interaction = &mut tab.forms.interaction;
                    let _ = with_disabled_script_engine(&file, |engine| {
                        interaction.type_text(engine, text)
                    });
                }
            }
            return vec![PlatformCommand::RequestRedraw];
        }

        if self.active_panel == Some(PanelKind::JsConsole)
            && let Some(tab) = self.active_tab_mut()
        {
            tab.js_console.input.push_str(text);
            return vec![PlatformCommand::RequestRedraw];
        }

        Vec::new()
    }

    fn handle_modal_key(&mut self, chord: KeyChord) -> Vec<PlatformCommand> {
        match chord.key {
            KeyCode::Escape => self.dismiss_modal(),
            KeyCode::Enter => self.confirm_modal(),
            KeyCode::F1 if matches!(self.modal, Some(ModalDialog::Help)) => self.dismiss_modal(),
            KeyCode::Char('i') if matches!(self.modal, Some(ModalDialog::DocInfo)) => {
                self.dismiss_modal()
            }
            KeyCode::Backspace => {
                if let Some(
                    ModalDialog::PasswordPrompt { input, error }
                    | ModalDialog::Pkcs12PasswordPrompt { input, error, .. },
                ) = &mut self.modal
                {
                    input.pop();
                    *error = None;
                }
                vec![PlatformCommand::RequestRedraw]
            }
            _ => Vec::new(),
        }
    }

    fn handle_search_key(&mut self, chord: KeyChord) -> Vec<PlatformCommand> {
        match chord.key {
            KeyCode::Escape => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.search.input_focused = false;
                }
                vec![PlatformCommand::RequestRedraw]
            }
            KeyCode::Backspace => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.search.query.pop();
                }
                vec![PlatformCommand::RequestRedraw]
            }
            KeyCode::Enter => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.search.input_focused = false;
                }
                self.run_active_search()
            }
            _ => Vec::new(),
        }
    }

    /// Confirms the currently displayed [`ModalDialog`] and executes its authorized side effect.
    pub fn confirm_modal(&mut self) -> Vec<PlatformCommand> {
        let Some(modal) = self.modal.take() else {
            return Vec::new();
        };
        match modal {
            ModalDialog::Help | ModalDialog::DocInfo => vec![PlatformCommand::RequestRedraw],
            ModalDialog::PasswordPrompt { input, .. } => {
                let res = self.active_tab_mut().map(|tab| tab.unlock_password(&input));
                match res {
                    Some(Ok(true)) => {
                        self.announce("PDF unlocked");
                        self.schedule_visible_tiles();
                        vec![
                            PlatformCommand::SetWindowTitle(self.window_title()),
                            PlatformCommand::RefreshAccessibility,
                            PlatformCommand::RequestRedraw,
                        ]
                    }
                    Some(Ok(false)) => {
                        self.modal = Some(ModalDialog::PasswordPrompt {
                            input: String::new(),
                            error: Some("Incorrect password".to_owned()),
                        });
                        vec![PlatformCommand::RequestRedraw]
                    }
                    Some(Err(err)) => {
                        self.modal = Some(ModalDialog::PasswordPrompt {
                            input: String::new(),
                            error: Some(err.to_string()),
                        });
                        vec![PlatformCommand::RequestRedraw]
                    }
                    None => Vec::new(),
                }
            }
            ModalDialog::ConfirmExternalUri { uri } => {
                self.announce(format!("Opening external URI: {uri}"));
                vec![
                    PlatformCommand::OpenExternalUri(uri),
                    PlatformCommand::RequestRedraw,
                ]
            }
            ModalDialog::ConfirmRemoteFile { path } => {
                self.announce(format!("Opening remote file: {path}"));
                vec![
                    PlatformCommand::OpenLocalFile(PathBuf::from(path)),
                    PlatformCommand::RequestRedraw,
                ]
            }
            ModalDialog::ConfirmLaunch { target } => {
                self.announce(format!("Launching: {target}"));
                vec![
                    PlatformCommand::OpenExternalUri(target),
                    PlatformCommand::RequestRedraw,
                ]
            }
            ModalDialog::ConfirmQuitUnsaved { .. } => vec![PlatformCommand::Exit],
            ModalDialog::JsConsentPrompt => self.enable_javascript_for_active_tab(),
            ModalDialog::Pkcs12PasswordPrompt { path, input, .. } => {
                let bytes = match fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        self.modal = Some(ModalDialog::Pkcs12PasswordPrompt {
                            path,
                            input: String::new(),
                            error: Some(format!("Cannot read certificate file: {err}")),
                        });
                        return vec![PlatformCommand::RequestRedraw];
                    }
                };
                let cancel = self.cancel.clone();
                let sign_res = self.active_tab_mut().and_then(|tab| {
                    let file = tab.document.pdf_file()?.clone();
                    match tab
                        .signatures
                        .sign_with_pkcs12_bytes(&file, &bytes, &input, None)
                    {
                        Ok(signed) => Some(tab.commit_pdf_snapshot("Sign PDF", signed, &cancel)),
                        Err(err) => Some(Err(err)),
                    }
                });
                match sign_res {
                    Some(Ok(())) => {
                        self.announce("Document signed incrementally");
                        self.schedule_visible_tiles();
                        vec![
                            PlatformCommand::SetWindowTitle(self.window_title()),
                            PlatformCommand::RefreshAccessibility,
                            PlatformCommand::RequestRedraw,
                        ]
                    }
                    Some(Err(err)) => {
                        self.modal = Some(ModalDialog::Pkcs12PasswordPrompt {
                            path,
                            input: String::new(),
                            error: Some(err.to_string()),
                        });
                        vec![PlatformCommand::RequestRedraw]
                    }
                    None => Vec::new(),
                }
            }
        }
    }

    /// Dismisses any active [`ModalDialog`] without performing destructive or external actions.
    pub fn dismiss_modal(&mut self) -> Vec<PlatformCommand> {
        self.modal = None;
        vec![
            PlatformCommand::RefreshAccessibility,
            PlatformCommand::RequestRedraw,
        ]
    }

    /// Executes a resolved viewer [`Action`] with an optional numeric prefix (e.g. `12g`, `150z`).
    pub fn handle_action(&mut self, action: Action, prefix: Option<u32>) -> Vec<PlatformCommand> {
        let mut cmds = Vec::new();
        let cancel = self.cancel.clone();

        match action {
            // --- General, File & Dialog Controls ---
            Action::ToggleHelp => {
                self.modal = if matches!(self.modal, Some(ModalDialog::Help)) {
                    None
                } else {
                    Some(ModalDialog::Help)
                };
                cmds.push(PlatformCommand::RefreshAccessibility);
            }
            Action::ToggleInfo => {
                self.modal = if matches!(self.modal, Some(ModalDialog::DocInfo)) {
                    None
                } else {
                    Some(ModalDialog::DocInfo)
                };
                cmds.push(PlatformCommand::RefreshAccessibility);
            }
            Action::Quit => {
                let dirty: Vec<String> = self
                    .tabs
                    .iter()
                    .filter(|t| t.is_dirty())
                    .map(|t| t.title.clone())
                    .collect();
                if dirty.is_empty() {
                    cmds.push(PlatformCommand::Exit);
                    return cmds;
                }
                self.modal = Some(ModalDialog::ConfirmQuitUnsaved { dirty_tabs: dirty });
                cmds.push(PlatformCommand::RefreshAccessibility);
            }
            Action::Reload => {
                if let Some(tab) = self.active_tab_mut() {
                    match tab.reload() {
                        Ok(()) => {
                            let title = tab.title.clone();
                            self.announce(format!("Reloaded {title}"));
                            self.schedule_visible_tiles();
                            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                            cmds.push(PlatformCommand::RefreshAccessibility);
                        }
                        Err(err) => self.announce(format!("Reload failed: {err}")),
                    }
                }
            }
            Action::Save => {
                let res = self.active_tab_mut().map(DocumentTab::save_in_place);
                match res {
                    Some(Ok(path)) => {
                        self.announce(format!("Saved {}", path.display()));
                        cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    }
                    Some(Err(_)) => {
                        let suggested = self
                            .active_tab()
                            .map_or_else(|| "document.pdf".to_owned(), |t| t.title.clone());
                        cmds.push(PlatformCommand::PromptSaveAs {
                            suggested_name: suggested,
                        });
                    }
                    None => {}
                }
            }
            Action::SaveAs => {
                let suggested = self
                    .active_tab()
                    .map_or_else(|| "document.pdf".to_owned(), |t| t.title.clone());
                cmds.push(PlatformCommand::PromptSaveAs {
                    suggested_name: suggested,
                });
            }
            Action::Cancel => {
                self.prefix.clear();
                let mut exited_presentation = false;
                if self.modal.is_some() {
                    self.modal = None;
                } else if let Some(tab) = self.active_tab_mut() {
                    if tab.search.input_focused {
                        tab.search.input_focused = false;
                    } else if tab.selection.is_some() {
                        tab.selection = None;
                    } else if tab.forms.interaction.text_session().is_some() {
                        let _ = tab.forms.interaction.cancel_edit();
                    } else if tab.presentation_mode {
                        tab.exit_presentation_mode();
                        exited_presentation = true;
                    }
                }
                if exited_presentation {
                    if self.fullscreen == FullscreenState::Borderless {
                        self.fullscreen = FullscreenState::Windowed;
                        cmds.push(PlatformCommand::SetFullscreen(FullscreenState::Windowed));
                    }
                    self.sync_viewport_sizes();
                }
                cmds.push(PlatformCommand::RefreshAccessibility);
            }

            // --- Navigation, Scrolling, History & Bookmarks ---
            Action::ScrollPageDown => {
                self.navigate_tab(|tab| tab.viewport.scroll_page_down(), &mut cmds);
            }
            Action::ScrollPageUp => {
                self.navigate_tab(|tab| tab.viewport.scroll_page_up(), &mut cmds);
            }
            Action::PanDown => {
                self.navigate_tab(|tab| tab.viewport.scroll_by(0.0, 96.0), &mut cmds);
            }
            Action::PanUp => {
                self.navigate_tab(|tab| tab.viewport.scroll_by(0.0, -96.0), &mut cmds);
            }
            Action::PanLeft => {
                self.navigate_tab(|tab| tab.viewport.pan_left_or_prev_page(), &mut cmds);
            }
            Action::PanRight => {
                self.navigate_tab(|tab| tab.viewport.pan_right_or_next_page(), &mut cmds);
            }
            Action::NextPage => {
                let count = prefix.unwrap_or(1) as usize;
                self.navigate_tab(
                    |tab| {
                        for _ in 0..count {
                            tab.viewport.next_page();
                        }
                    },
                    &mut cmds,
                );
            }
            Action::PrevPage => {
                let count = prefix.unwrap_or(1) as usize;
                self.navigate_tab(
                    |tab| {
                        for _ in 0..count {
                            tab.viewport.prev_page();
                        }
                    },
                    &mut cmds,
                );
            }
            Action::GotoFirstOrPrefix => {
                let target = prefix.map_or(0, |n| n.saturating_sub(1) as usize);
                self.navigate_tab(
                    |tab| {
                        let pos = tab.viewport.bookmark_pos();
                        tab.viewport.history.push(pos);
                        tab.viewport.jump_to_page_immediate(target);
                    },
                    &mut cmds,
                );
            }
            Action::GotoLast => {
                self.navigate_tab(
                    |tab| {
                        let last = tab.viewport.page_count().saturating_sub(1);
                        let pos = tab.viewport.bookmark_pos();
                        tab.viewport.history.push(pos);
                        tab.viewport.jump_to_page_immediate(last);
                    },
                    &mut cmds,
                );
            }
            Action::PushHistoryOrSetBookmark => {
                if let Some(tab) = self.active_tab_mut() {
                    let pos = tab.viewport.bookmark_pos();
                    tab.viewport.history.push(pos);
                    let page1 = pos.page + 1;
                    self.announce(format!("Saved page {page1} to history"));
                }
            }
            Action::HistoryBackOrJumpBookmark => {
                if let Some(tab) = self.active_tab_mut() {
                    let cur = tab.viewport.bookmark_pos();
                    if let Some(prev) = tab.viewport.history.go_back(cur) {
                        tab.viewport.restore_bookmark(prev);
                        tab.on_page_changed(&cancel);
                        let page1 = tab.viewport.current_page() + 1;
                        self.announce(format!("History back: page {page1}"));
                        self.schedule_visible_tiles();
                        cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                        cmds.push(PlatformCommand::RefreshAccessibility);
                    }
                }
            }
            Action::HistoryForward => {
                if let Some(tab) = self.active_tab_mut() {
                    let cur = tab.viewport.bookmark_pos();
                    if let Some(next) = tab.viewport.history.go_forward(cur) {
                        tab.viewport.restore_bookmark(next);
                        tab.on_page_changed(&cancel);
                        let page1 = tab.viewport.current_page() + 1;
                        self.announce(format!("History forward: page {page1}"));
                        self.schedule_visible_tiles();
                        cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                        cmds.push(PlatformCommand::RefreshAccessibility);
                    }
                }
            }
            Action::SetBookmarkSlot(slot) => {
                if let Some(tab) = self.active_tab_mut() {
                    let pos = tab.viewport.bookmark_pos();
                    tab.viewport.history.set_bookmark(slot, pos);
                    let page1 = pos.page + 1;
                    self.announce(format!("Bookmark {slot} set to page {page1}"));
                }
            }
            Action::JumpBookmarkSlot(slot) => {
                if let Some(tab) = self.active_tab_mut()
                    && let Some(target) = tab.viewport.history.bookmark(slot)
                {
                    let cur = tab.viewport.bookmark_pos();
                    tab.viewport.history.push(cur);
                    tab.viewport.restore_bookmark(target);
                    tab.on_page_changed(&cancel);
                    let page1 = tab.viewport.current_page() + 1;
                    self.announce(format!("Jumped to bookmark {slot} (page {page1})"));
                    self.schedule_visible_tiles();
                    cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }

            // --- Zoom, Fit, Rotation & Presentation ---
            Action::ZoomIn => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.zoom_in();
                    let dpi = tab.viewport.target_dpi();
                    self.announce(format!("Zoom: {dpi:.0} DPI"));
                    self.schedule_visible_tiles();
                }
            }
            Action::ZoomOut => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.zoom_out();
                    let dpi = tab.viewport.target_dpi();
                    self.announce(format!("Zoom: {dpi:.0} DPI"));
                    self.schedule_visible_tiles();
                }
            }
            Action::ZoomToPrefixOrReset => {
                if let Some(tab) = self.active_tab_mut() {
                    let target = prefix.map(|n| n as f32);
                    tab.viewport.set_zoom_dpi(target);
                    let dpi = tab.viewport.target_dpi();
                    self.announce(format!("Zoom: {dpi:.0} DPI"));
                    self.schedule_visible_tiles();
                }
            }
            Action::ShrinkwrapWindow => {
                if let Some(tab) = self.active_tab() {
                    let presentation = tab.presentation_mode;
                    let chrome_w = if presentation || self.active_panel.is_none() {
                        0
                    } else {
                        (self.sidebar_width * self.ui_scale).round() as u32
                    };
                    let chrome_h = if presentation {
                        0
                    } else {
                        ((TAB_BAR_HEIGHT + TOOLBAR_HEIGHT + STATUS_BAR_HEIGHT) * self.ui_scale)
                            .round() as u32
                    };
                    let (width, height) = tab.viewport.shrinkwrap_size(chrome_w, chrome_h);
                    cmds.push(PlatformCommand::ResizeWindow { width, height });
                }
            }
            Action::FitWidth => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.set_fit_mode(FitMode::FitWidth);
                    self.announce("Fit page width");
                    self.schedule_visible_tiles();
                }
            }
            Action::FitHeight => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.set_fit_mode(FitMode::FitHeight);
                    self.announce("Fit page height");
                    self.schedule_visible_tiles();
                }
            }
            Action::FitPage => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.set_fit_mode(FitMode::FitPage);
                    self.announce("Fit whole page");
                    self.schedule_visible_tiles();
                }
            }
            Action::RotateCcw => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.rotate_ccw();
                    let deg = tab.viewport.rotation().degrees();
                    self.announce(format!("Rotation: {deg:.0} deg"));
                    self.schedule_visible_tiles();
                }
            }
            Action::RotateCw => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.rotate_cw();
                    let deg = tab.viewport.rotation().degrees();
                    self.announce(format!("Rotation: {deg:.0} deg"));
                    self.schedule_visible_tiles();
                }
            }
            Action::ToggleFullscreen => {
                self.fullscreen = match self.fullscreen {
                    FullscreenState::Windowed => FullscreenState::Borderless,
                    FullscreenState::Borderless => FullscreenState::Windowed,
                };
                cmds.push(PlatformCommand::SetFullscreen(self.fullscreen));
            }
            Action::TogglePresentation => {
                let entered = if let Some(tab) = self.active_tab_mut() {
                    if tab.presentation_mode {
                        tab.exit_presentation_mode();
                        false
                    } else {
                        tab.enter_presentation_mode();
                        true
                    }
                } else {
                    false
                };
                self.fullscreen = if entered {
                    FullscreenState::Borderless
                } else {
                    FullscreenState::Windowed
                };
                self.sync_viewport_sizes();
                cmds.push(PlatformCommand::SetFullscreen(self.fullscreen));
                self.announce(if entered {
                    "Entered presentation mode"
                } else {
                    "Exited presentation mode"
                });
                self.schedule_visible_tiles();
            }
            Action::CycleViewMode => {
                if let Some(tab) = self.active_tab_mut() {
                    let next = tab.viewport.view_mode().next();
                    tab.viewport.set_view_mode(next);
                    self.announce(format!("View mode: {}", next.label()));
                    self.schedule_visible_tiles();
                }
            }

            // --- Search ---
            Action::SearchForward | Action::FocusSearch => {
                self.active_panel = Some(PanelKind::Search);
                self.sync_viewport_sizes();
                if let Some(tab) = self.active_tab_mut() {
                    tab.search.direction = SearchDirection::Forward;
                    tab.search.input_focused = true;
                }
                cmds.push(PlatformCommand::RefreshAccessibility);
            }
            Action::SearchBackward => {
                self.active_panel = Some(PanelKind::Search);
                self.sync_viewport_sizes();
                if let Some(tab) = self.active_tab_mut() {
                    tab.search.direction = SearchDirection::Backward;
                    tab.search.input_focused = true;
                }
                cmds.push(PlatformCommand::RefreshAccessibility);
            }
            Action::SearchNext => {
                self.step_search_hit(SearchStep::Next, &mut cmds);
            }
            Action::SearchPrev => {
                self.step_search_hit(SearchStep::Prev, &mut cmds);
            }

            // --- Color, Rendering & E-Book ---
            Action::ToggleInvert => {
                self.toggle_color_filter(ColorFilterMode::Invert, "Inverted colors");
            }
            Action::ToggleDarkMode => {
                self.toggle_color_filter(
                    ColorFilterMode::DarkPhotoPreserving,
                    "Photo-preserving dark mode",
                );
            }
            Action::ToggleTint => {
                self.toggle_color_filter(ColorFilterMode::Tint, "Tinted colors");
            }
            Action::ToggleIcc => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.color.settings.icc_enabled = !tab.color.settings.icc_enabled;
                    let on = tab.color.settings.icc_enabled;
                    self.announce(format!(
                        "ICC color management: {}",
                        if on { "ON" } else { "OFF" }
                    ));
                    self.schedule_visible_tiles();
                }
            }
            Action::ToggleOverprint => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.color.settings.overprint_emulation =
                        !tab.color.settings.overprint_emulation;
                    let on = tab.color.settings.overprint_emulation;
                    self.announce(format!(
                        "Overprint & spot proofing: {}",
                        if on { "ON" } else { "OFF" }
                    ));
                    self.schedule_visible_tiles();
                }
            }
            Action::CycleAntiAliasing => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.color.settings.cycle_anti_aliasing();
                    let mode = tab.color.settings.anti_aliasing;
                    self.announce(format!("Anti-aliasing: {mode:?}"));
                    self.schedule_visible_tiles();
                }
            }
            Action::ToggleLinkHighlight => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.link_highlights = !tab.link_highlights;
                    let on = tab.link_highlights;
                    self.announce(format!(
                        "Link highlights: {}",
                        if on { "ON" } else { "OFF" }
                    ));
                }
            }
            Action::ToggleFormHighlight => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.form_highlights = !tab.form_highlights;
                    let on = tab.form_highlights;
                    self.announce(format!(
                        "Form highlights: {}",
                        if on { "ON" } else { "OFF" }
                    ));
                }
            }
            Action::DecreaseFontSize => {
                if let Some(tab) = self.active_tab_mut()
                    && let Ok(true) = tab.adjust_font_size(-1.5)
                {
                    let size = tab.document.layout().font_size;
                    self.announce(format!("Font size: {size:.1} pt"));
                    self.schedule_visible_tiles();
                    cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }
            Action::IncreaseFontSize => {
                if let Some(tab) = self.active_tab_mut()
                    && let Ok(true) = tab.adjust_font_size(1.5)
                {
                    let size = tab.document.layout().font_size;
                    self.announce(format!("Font size: {size:.1} pt"));
                    self.schedule_visible_tiles();
                    cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }
            Action::TogglePdfReflow => {
                if let Some(tab) = self.active_tab_mut() {
                    match tab.toggle_pdf_reflow() {
                        Ok(true) => {
                            let active = tab.original_fixed.is_some();
                            self.announce(if active {
                                "Enabled PDF reflow view"
                            } else {
                                "Restored fixed PDF layout"
                            });
                            self.schedule_visible_tiles();
                            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                            cmds.push(PlatformCommand::RefreshAccessibility);
                        }
                        Ok(false) => {}
                        Err(err) => self.announce(format!("Reflow failed: {err}")),
                    }
                }
            }

            // --- Panels, Editing & Clipboard ---
            Action::ToggleOutline => self.toggle_panel(PanelKind::Outline, &mut cmds),
            Action::ToggleThumbnails => self.toggle_panel(PanelKind::Thumbnails, &mut cmds),
            Action::ToggleAnnotations => self.toggle_panel(PanelKind::Annotations, &mut cmds),
            Action::ToggleRedaction => self.toggle_panel(PanelKind::Redaction, &mut cmds),
            Action::ToggleLayers => self.toggle_panel(PanelKind::Layers, &mut cmds),
            Action::ToggleForms => self.toggle_panel(PanelKind::Forms, &mut cmds),
            Action::ToggleSignatures => self.toggle_panel(PanelKind::Signatures, &mut cmds),
            Action::ToggleHistory => self.toggle_panel(PanelKind::History, &mut cmds),
            Action::ToggleColorPanel => self.toggle_panel(PanelKind::Color, &mut cmds),
            Action::ToggleJsConsole => self.toggle_panel(PanelKind::JsConsole, &mut cmds),
            Action::Undo => {
                if let Some(tab) = self.active_tab_mut()
                    && let Some(name) = tab.undo(&cancel)
                {
                    self.announce(format!("Undid: {name}"));
                    self.schedule_visible_tiles();
                    cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }
            Action::Redo => {
                if let Some(tab) = self.active_tab_mut()
                    && let Some(name) = tab.redo(&cancel)
                {
                    self.announce(format!("Redid: {name}"));
                    self.schedule_visible_tiles();
                    cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }
            Action::CopySelection => {
                if let Some(text) = self
                    .active_tab()
                    .and_then(|t| t.selection.as_ref())
                    .map(|s| s.text.clone())
                    .filter(|s| !s.is_empty())
                {
                    self.announce(format!("Copied {} chars", text.chars().count()));
                    cmds.push(PlatformCommand::CopyClipboard(text));
                }
            }

            // --- Multi-Tab & Forms ---
            Action::OpenFileDialog => {
                cmds.push(PlatformCommand::PromptOpenFile);
            }
            Action::CloseTab => {
                if !self.tabs.is_empty() {
                    self.close_tab(self.active_tab);
                    cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }
            Action::NextTab => {
                if self.tabs.len() > 1 {
                    let next = (self.active_tab + 1) % self.tabs.len();
                    self.select_tab(next);
                    cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }
            Action::PrevTab => {
                if self.tabs.len() > 1 {
                    let prev = if self.active_tab == 0 {
                        self.tabs.len() - 1
                    } else {
                        self.active_tab - 1
                    };
                    self.select_tab(prev);
                    cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }
            Action::FocusNextWidget => {
                cmds.extend(self.step_form_focus(TabDirection::Forward));
            }
            Action::FocusPrevWidget => {
                cmds.extend(self.step_form_focus(TabDirection::Backward));
            }
        }

        cmds.push(PlatformCommand::RequestRedraw);
        cmds
    }

    fn navigate_tab(
        &mut self,
        mutate: impl FnOnce(&mut DocumentTab),
        cmds: &mut Vec<PlatformCommand>,
    ) {
        let cancel = self.cancel.clone();
        let mut page_changed = false;
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let before = tab.viewport.current_page();
            mutate(tab);
            let after = tab.viewport.current_page();
            if after != before {
                tab.maybe_start_transition(before, after, &cancel);
                tab.on_page_changed(&cancel);
                page_changed = true;
            }
        }
        if page_changed {
            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
            cmds.push(PlatformCommand::RefreshAccessibility);
        }
        self.schedule_visible_tiles();
    }

    fn toggle_panel(&mut self, panel: PanelKind, cmds: &mut Vec<PlatformCommand>) {
        self.active_panel = if self.active_panel == Some(panel) {
            None
        } else {
            Some(panel)
        };
        self.sync_viewport_sizes();
        self.schedule_visible_tiles();
        cmds.push(PlatformCommand::RefreshAccessibility);
    }

    fn toggle_color_filter(&mut self, mode: ColorFilterMode, label: &str) {
        if let Some(tab) = self.active_tab_mut() {
            if tab.color.settings.filter_mode == mode {
                tab.color.settings.filter_mode = ColorFilterMode::Normal;
                self.announce("Normal color mode");
            } else {
                tab.color.settings.filter_mode = mode;
                self.announce(label);
            }
            self.schedule_visible_tiles();
        }
    }

    /// Runs the active tab's search query across all pages in parallel and jumps to the first hit.
    pub fn run_active_search(&mut self) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let mut cmds = Vec::new();
        let jump_target = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let cur = tab.viewport.current_page();
            match tab.search.execute(&tab.document, cur, &cancel) {
                Ok(count) => {
                    let hit_page = tab.search.current_hit().map(|h| {
                        let pt = h.quads.first().map(|q| Point::new(q.ul.x, q.ul.y));
                        (h.page, pt)
                    });
                    if let Some((page, pt)) = hit_page {
                        tab.viewport.jump_to_page_immediate(page);
                        if let Some(pt) = pt {
                            tab.viewport.scroll_to_page_point(page, pt);
                        }
                        tab.on_page_changed(&cancel);
                    }
                    Some(format!("Search: {count} matches"))
                }
                Err(err) => Some(format!("Search error: {err}")),
            }
        } else {
            None
        };
        if let Some(msg) = jump_target {
            self.announce(msg);
            self.schedule_visible_tiles();
            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
            cmds.push(PlatformCommand::RefreshAccessibility);
        }
        cmds.push(PlatformCommand::RequestRedraw);
        cmds
    }

    fn step_search_hit(&mut self, step: SearchStep, cmds: &mut Vec<PlatformCommand>) {
        let cancel = self.cancel.clone();
        let msg = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let hit = match step {
                SearchStep::Next => tab.search.step_next().cloned(),
                SearchStep::Prev => tab.search.step_prev().cloned(),
            };
            if let Some(hit) = hit {
                tab.viewport.jump_to_page_immediate(hit.page);
                if let Some(q) = hit.quads.first() {
                    tab.viewport
                        .scroll_to_page_point(hit.page, Point::new(q.ul.x, q.ul.y));
                }
                tab.on_page_changed(&cancel);
                let idx = tab.search.active_hit.map_or(0, |i| i + 1);
                let total = tab.search.hits.len();
                Some(format!("Match {idx}/{total} (page {})", hit.page + 1))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(msg) = msg {
            self.announce(msg);
            self.schedule_visible_tiles();
            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
            cmds.push(PlatformCommand::RefreshAccessibility);
        }
    }

    /// Handles pointer movement, clicks, drags, wheel/Shift-wheel/Ctrl-wheel, and pinch gestures
    /// inside the document canvas.
    pub fn handle_canvas_pointer(&mut self, event: PointerEvent) -> Vec<PlatformCommand> {
        let mut cmds = Vec::new();
        let origin = self.canvas_origin();

        match event {
            PointerEvent::Move { pos } => {
                let vp_pt = Point::new(pos.x - origin.x, pos.y - origin.y);
                let mut cursor = CursorKind::Default;
                let mut panned = false;
                let mut dragged_selection = false;
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    if tab.is_panning {
                        if let Some(prev) = tab.last_pointer {
                            tab.viewport
                                .pan_immediate(prev.x - vp_pt.x, prev.y - vp_pt.y);
                        }
                        tab.last_pointer = Some(vp_pt);
                        cursor = CursorKind::Grabbing;
                        panned = true;
                    } else if let Some((sel_page, anchor, mode)) = tab
                        .selection
                        .as_ref()
                        .filter(|s| s.is_dragging)
                        .map(|s| (s.page, s.anchor, s.mode))
                        && let Some((page, page_pt)) = tab.viewport.viewport_to_page(vp_pt)
                        && page == sel_page
                    {
                        if let Ok(text_page) = tab.text_page(page) {
                            let s = text_page.select(anchor, page_pt, mode);
                            let quads = text_page.quads(s.chars.clone());
                            let copied = text_page.copy(s.chars);
                            if let Some(sel) = &mut tab.selection {
                                sel.focus = page_pt;
                                sel.quads = quads;
                                sel.text = copied;
                            }
                        }
                        cursor = CursorKind::Text;
                        dragged_selection = true;
                    } else {
                        // Hover feedback for links & form widgets.
                        tab.hover_tooltip = None;
                        if let Some((page, page_pt)) = tab.viewport.viewport_to_page(vp_pt) {
                            let hovered_link_tip = tab.page_links(page).ok().and_then(|links| {
                                links
                                    .iter()
                                    .find(|l| {
                                        l.areas.iter().any(|q| quad_contains_point(*q, page_pt))
                                    })
                                    .map(link_tooltip)
                            });
                            if let Some(tip) = hovered_link_tip {
                                cursor = CursorKind::Pointer;
                                tab.hover_tooltip = Some(tip);
                            } else if let Some(file) = tab.document.pdf_file().cloned()
                                && let Ok(Some(hit)) =
                                    rupdf_pdf::interactive::hit_test(&file, page, page_pt)
                            {
                                cursor = if hit.field_kind.is_some() {
                                    CursorKind::Text
                                } else {
                                    CursorKind::Pointer
                                };
                                tab.hover_tooltip = hit.field_name;
                            }
                        }
                        tab.last_pointer = Some(vp_pt);
                    }
                }
                if panned {
                    self.schedule_visible_tiles();
                }
                let _ = dragged_selection;
                cmds.push(PlatformCommand::SetCursor(cursor));
                cmds.push(PlatformCommand::RequestRedraw);
            }
            PointerEvent::Down {
                button,
                pos,
                click_count,
            } => {
                let vp_pt = Point::new(pos.x - origin.x, pos.y - origin.y);
                match button {
                    PointerButton::Middle => {
                        if let Some(tab) = self.active_tab_mut() {
                            tab.is_panning = true;
                            tab.last_pointer = Some(vp_pt);
                        }
                        cmds.push(PlatformCommand::SetCursor(CursorKind::Grabbing));
                    }
                    PointerButton::Left => {
                        cmds.extend(self.handle_left_canvas_down(vp_pt, click_count));
                    }
                    PointerButton::Right => {
                        // Right-button drag selects text and copies immediately on release (mupdf-gl).
                        if let Some(tab) = self.active_tab_mut()
                            && let Some((page, page_pt)) = tab.viewport.viewport_to_page(vp_pt)
                        {
                            tab.selection = Some(TextSelectionState {
                                page,
                                anchor: page_pt,
                                focus: page_pt,
                                mode: SelectionMode::Character,
                                quads: Vec::new(),
                                text: String::new(),
                                is_dragging: true,
                                auto_copy_on_release: true,
                            });
                        }
                    }
                }
                cmds.push(PlatformCommand::RequestRedraw);
            }
            PointerEvent::Up { button, pos } => {
                let vp_pt = Point::new(pos.x - origin.x, pos.y - origin.y);
                let mut quick_copy = None;
                let mut widget_effects = Vec::new();
                let cancel = self.cancel.clone();

                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    if button == PointerButton::Middle {
                        tab.is_panning = false;
                    }
                    if let Some(sel) = &mut tab.selection
                        && sel.is_dragging
                    {
                        sel.is_dragging = false;
                        if sel.auto_copy_on_release && !sel.text.is_empty() {
                            quick_copy = Some(sel.text.clone());
                        }
                    }
                    if button == PointerButton::Left
                        && let Some((page, page_pt)) = tab.viewport.viewport_to_page(vp_pt)
                        && let Some(file) = tab.document.pdf_file().cloned()
                    {
                        let interaction = &mut tab.forms.interaction;
                        if let Ok((out, committed)) = with_disabled_script_engine(&file, |engine| {
                            interaction.pointer_up(engine, page, page_pt)
                        }) {
                            widget_effects = out.effects;
                            if out.changed {
                                let _ =
                                    tab.commit_pdf_snapshot("Edit form field", committed, &cancel);
                            }
                        }
                    }
                }
                if let Some(text) = quick_copy {
                    self.announce(format!("Copied {} chars", text.chars().count()));
                    cmds.push(PlatformCommand::CopyClipboard(text));
                }
                for effect in widget_effects {
                    cmds.extend(self.apply_action_effect(effect));
                }
                cmds.push(PlatformCommand::SetCursor(CursorKind::Default));
                cmds.push(PlatformCommand::RequestRedraw);
            }
            PointerEvent::Wheel {
                dx,
                dy,
                pos,
                shift,
                ctrl,
            } => {
                let vp_pt = Point::new(pos.x - origin.x, pos.y - origin.y);
                if let Some(tab) = self.active_tab_mut() {
                    if ctrl {
                        let factor = if dy >= 0.0 { 1.12 } else { 1.0 / 1.12 };
                        tab.viewport.zoom_by_at(factor, vp_pt);
                    } else if shift {
                        tab.viewport.scroll_by(-dy * 48.0 - dx * 48.0, 0.0);
                    } else {
                        tab.viewport.scroll_by(-dx * 48.0, -dy * 48.0);
                    }
                    self.schedule_visible_tiles();
                }
                cmds.push(PlatformCommand::RequestRedraw);
            }
            PointerEvent::Pinch { delta, pos } => {
                let vp_pt = Point::new(pos.x - origin.x, pos.y - origin.y);
                if let Some(tab) = self.active_tab_mut() {
                    let factor = (1.0 + delta).clamp(0.5, 2.0);
                    tab.viewport.zoom_by_at(factor, vp_pt);
                    self.schedule_visible_tiles();
                }
                cmds.push(PlatformCommand::RequestRedraw);
            }
        }
        cmds
    }

    fn handle_left_canvas_down(&mut self, vp_pt: Point, click_count: u8) -> Vec<PlatformCommand> {
        let mut cmds = Vec::new();
        let mut link_to_follow: Option<LinkTarget> = None;
        let mut effects: Vec<ActionEffect> = Vec::new();
        let cancel = self.cancel.clone();

        if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && let Some((page, page_pt)) = tab.viewport.viewport_to_page(vp_pt)
        {
            // 1. Check interactive links first on single-click.
            if click_count == 1
                && let Ok(links) = tab.page_links(page)
                && let Some(link) = links
                    .iter()
                    .find(|l| l.areas.iter().any(|q| quad_contains_point(*q, page_pt)))
            {
                link_to_follow = Some(link.target.clone());
            }

            // 2. Check AcroForm widgets on single-click.
            let mut widget_handled = false;
            if link_to_follow.is_none()
                && click_count == 1
                && let Some(file) = tab.document.pdf_file().cloned()
                && let Ok(Some(hit)) = rupdf_pdf::interactive::hit_test(&file, page, page_pt)
                && hit.field_kind.is_some()
            {
                let interaction = &mut tab.forms.interaction;
                if let Ok((out, committed)) = with_disabled_script_engine(&file, |engine| {
                    interaction.pointer_down(engine, page, page_pt)
                }) {
                    effects = out.effects;
                    if out.changed {
                        let _ = tab.commit_pdf_snapshot("Form interaction", committed, &cancel);
                    }
                    widget_handled = true;
                }
            }

            // 3. Otherwise start text selection (1=char, 2=word, 3=line, 4+=block).
            if link_to_follow.is_none() && !widget_handled {
                let mode = match click_count {
                    0 | 1 => SelectionMode::Character,
                    2 => SelectionMode::Word,
                    3 => SelectionMode::Line,
                    _ => SelectionMode::Block,
                };
                let (quads, text) = if click_count >= 2
                    && let Ok(tp) = tab.text_page(page)
                {
                    let s = tp.select(page_pt, page_pt, mode);
                    (tp.quads(s.chars.clone()), tp.copy(s.chars))
                } else {
                    (Vec::new(), String::new())
                };
                tab.selection = Some(TextSelectionState {
                    page,
                    anchor: page_pt,
                    focus: page_pt,
                    mode,
                    quads,
                    text,
                    is_dragging: click_count == 1,
                    auto_copy_on_release: false,
                });
            }
        }

        if !effects.is_empty() {
            cmds.push(PlatformCommand::RefreshAccessibility);
            for eff in effects {
                cmds.extend(self.apply_action_effect(eff));
            }
        }
        if let Some(target) = link_to_follow {
            cmds.extend(self.activate_link_target(&target));
        }
        cmds
    }

    /// Follows a document or outline [`LinkTarget`], prompting explicitly before any external URI,
    /// remote file, or executable launch.
    pub fn activate_link_target(&mut self, target: &LinkTarget) -> Vec<PlatformCommand> {
        let mut cmds = Vec::new();
        let cancel = self.cancel.clone();
        match target {
            LinkTarget::Internal(dest) => {
                self.goto_destination(*dest, &mut cmds);
            }
            LinkTarget::Named(name) => {
                let resolved = self
                    .active_tab()
                    .and_then(|tab| tab.document.named_destination(name));
                if let Some(dest) = resolved {
                    self.goto_destination(dest, &mut cmds);
                } else {
                    self.announce(format!("Unknown named destination: {name}"));
                }
            }
            LinkTarget::Uri(uri) => {
                self.modal = Some(ModalDialog::ConfirmExternalUri { uri: uri.clone() });
                cmds.push(PlatformCommand::RefreshAccessibility);
            }
            LinkTarget::File { path, .. } => {
                self.modal = Some(ModalDialog::ConfirmRemoteFile { path: path.clone() });
                cmds.push(PlatformCommand::RefreshAccessibility);
            }
            LinkTarget::Launch(cmd) => {
                self.modal = Some(ModalDialog::ConfirmLaunch {
                    target: cmd.clone(),
                });
                cmds.push(PlatformCommand::RefreshAccessibility);
            }
            LinkTarget::Attachment { name, .. } => {
                self.announce(format!("Embedded attachment link: {name}"));
            }
            LinkTarget::Command(cmd) => match cmd.as_str() {
                "NextPage" => cmds.extend(self.handle_action(Action::NextPage, None)),
                "PrevPage" => cmds.extend(self.handle_action(Action::PrevPage, None)),
                "FirstPage" => cmds.extend(self.handle_action(Action::GotoFirstOrPrefix, None)),
                "LastPage" => cmds.extend(self.handle_action(Action::GotoLast, None)),
                "GoBack" => {
                    cmds.extend(self.handle_action(Action::HistoryBackOrJumpBookmark, None));
                }
                "GoForward" => cmds.extend(self.handle_action(Action::HistoryForward, None)),
                "Find" => cmds.extend(self.handle_action(Action::FocusSearch, None)),
                other => self.announce(format!("Document command: {other}")),
            },
            LinkTarget::Script(source) => {
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    if tab.js_console.is_enabled() {
                        if let Ok((_, file)) = tab.js_console.evaluate(source) {
                            let _ = tab.commit_pdf_snapshot("Link script", file, &cancel);
                        }
                    } else if tab.js_console.consent == JsConsentState::DisabledByCli {
                        self.announce("Link script blocked by -J");
                    } else {
                        self.modal = Some(ModalDialog::JsConsentPrompt);
                        cmds.push(PlatformCommand::RefreshAccessibility);
                    }
                }
            }
            _ => {}
        }
        cmds.push(PlatformCommand::RequestRedraw);
        cmds
    }

    fn goto_destination(&mut self, dest: Destination, cmds: &mut Vec<PlatformCommand>) {
        let cancel = self.cancel.clone();
        let navigated_page = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let before = tab.viewport.current_page();
            tab.viewport.goto_destination(dest);
            let after = tab.viewport.current_page();
            if after != before {
                tab.maybe_start_transition(before, after, &cancel);
                tab.on_page_changed(&cancel);
            }
            Some(after + 1)
        } else {
            None
        };
        if let Some(page1) = navigated_page {
            self.announce(format!("Navigated to page {page1}"));
            self.schedule_visible_tiles();
            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
            cmds.push(PlatformCommand::RefreshAccessibility);
        }
    }

    fn apply_action_effect(&mut self, effect: ActionEffect) -> Vec<PlatformCommand> {
        let mut cmds = Vec::new();
        match effect {
            ActionEffect::GoToPage(page) => {
                self.goto_destination(Destination::page_top(page), &mut cmds);
            }
            ActionEffect::GoToNamedDest(name) => {
                cmds.extend(self.activate_link_target(&LinkTarget::Named(name)));
            }
            ActionEffect::Open(target) => {
                cmds.extend(self.activate_link_target(&target));
            }
            ActionEffect::SetLayers { changes, groups } => {
                if let Some(tab) = self.active_tab_mut()
                    && let Some(state) = tab.layers.layer_state_mut()
                {
                    state.apply(&changes, groups);
                    tab.layers.rebuild_rows();
                    tab.cache.bump_generation();
                    self.schedule_visible_tiles();
                }
            }
            ActionEffect::MenuItem(name) => {
                cmds.extend(self.activate_link_target(&LinkTarget::Command(name)));
            }
            _ => {}
        }
        cmds
    }

    fn step_form_focus(&mut self, direction: TabDirection) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let mut cmds = Vec::new();
        let mut effects = Vec::new();
        if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && let Some(file) = tab.document.pdf_file().cloned()
        {
            let page = tab.viewport.current_page();
            let interaction = &mut tab.forms.interaction;
            if let Ok((out, committed)) = with_disabled_script_engine(&file, |engine| {
                interaction.tab(engine, page, direction, TabOrder::PageDefault)
            }) {
                effects = out.effects;
                if out.changed {
                    let _ = tab.commit_pdf_snapshot("Form edit", committed, &cancel);
                }
            }
        }
        for eff in effects {
            cmds.extend(self.apply_action_effect(eff));
        }
        cmds.push(PlatformCommand::RefreshAccessibility);
        cmds.push(PlatformCommand::RequestRedraw);
        cmds
    }

    fn commit_active_form_text(&mut self) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let mut cmds = Vec::new();
        let mut effects = Vec::new();
        if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && let Some(file) = tab.document.pdf_file().cloned()
        {
            if tab.js_console.worker().is_some()
                && let Some(session) = tab.forms.interaction.text_session().cloned()
            {
                let proposed = if session.text().is_empty() {
                    FieldValue::None
                } else {
                    FieldValue::Text(session.text().to_owned())
                };
                let commit_res = tab.js_console.worker().map(|worker| {
                    worker.commit_field_value(
                        session.field_id(),
                        proposed,
                        WritePolicy::EnforceReadOnly,
                    )
                });
                if let Some(Ok((outcome, logs, committed))) = commit_res {
                    tab.js_console.append_logs(logs);
                    let _ = tab.forms.interaction.cancel_edit();
                    effects = outcome.effects;
                    if outcome.accepted {
                        let _ = tab.commit_pdf_snapshot("Commit form field", committed, &cancel);
                    }
                }
            } else {
                let interaction = &mut tab.forms.interaction;
                if let Ok((out, committed)) =
                    with_disabled_script_engine(&file, |engine| interaction.commit_edit(engine))
                {
                    effects = out.effects;
                    if out.changed {
                        let _ = tab.commit_pdf_snapshot("Commit form field", committed, &cancel);
                    }
                }
            }
        }
        for eff in effects {
            cmds.extend(self.apply_action_effect(eff));
        }
        self.schedule_visible_tiles();
        cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
        cmds.push(PlatformCommand::RefreshAccessibility);
        cmds.push(PlatformCommand::RequestRedraw);
        cmds
    }

    /// Enables sandboxed `JavaScript` for the active PDF tab after explicit user opt-in and runs
    /// document-level scripts.
    pub fn enable_javascript_for_active_tab(&mut self) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let limits = self.config.limits;
        let mut cmds = Vec::new();
        let mut effects = Vec::new();

        let outcome = if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && let Some(file) = tab.document.pdf_file().cloned()
        {
            let name = tab.title.clone();
            let path = tab.source.display_location();
            match tab
                .js_console
                .enable_for_pdf(file, name, path, limits, cancel.clone())
            {
                Ok(()) => {
                    let run_res = tab.js_console.worker().map(|w| w.run_document_scripts());
                    if let Some(Ok((effs, logs, committed))) = run_res {
                        tab.js_console.append_logs(logs);
                        effects = effs;
                        let _ = tab.commit_pdf_snapshot("Run document scripts", committed, &cancel);
                    }
                    Ok(())
                }
                Err(err) => Err(err),
            }
        } else {
            Ok(())
        };

        match outcome {
            Ok(()) => self.announce("JavaScript enabled for active document"),
            Err(err) => self.announce(format!("JavaScript error: {err}")),
        }
        for eff in effects {
            cmds.extend(self.apply_action_effect(eff));
        }
        cmds.push(PlatformCommand::RefreshAccessibility);
        cmds.push(PlatformCommand::RequestRedraw);
        cmds
    }

    /// Evaluates the current `JsConsolePanel::input` buffer in the active tab.
    pub fn execute_js_console_input(&mut self) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let mut cmds = Vec::new();
        let mut prompt_consent = false;
        let mut eval_error: Option<String> = None;
        let mut eval_succeeded = false;

        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let source = std::mem::take(&mut tab.js_console.input);
            if source.trim().is_empty() {
                return cmds;
            }
            if !tab.js_console.is_enabled()
                && tab.js_console.consent == JsConsentState::DisabledDefault
            {
                tab.js_console.input = source;
                prompt_consent = true;
            } else {
                match tab.js_console.evaluate(&source) {
                    Ok((_, new_file)) => {
                        let _ = tab.commit_pdf_snapshot("JS Console eval", new_file, &cancel);
                        eval_succeeded = true;
                    }
                    Err(err) => {
                        eval_error = Some(format!("JS error: {err}"));
                    }
                }
            }
        }

        if prompt_consent {
            self.modal = Some(ModalDialog::JsConsentPrompt);
            cmds.push(PlatformCommand::RefreshAccessibility);
        } else if eval_succeeded {
            self.schedule_visible_tiles();
            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
        } else if let Some(msg) = eval_error {
            self.announce(msg);
        }
        cmds.push(PlatformCommand::RequestRedraw);
        cmds
    }

    /// Runs a PDF annotation/widget action through JS (if enabled) or disabled engine.
    pub fn trigger_annot_action(
        &mut self,
        id: rupdf_pdf::syntax::ObjRef,
        kind: AnnotActionKind,
    ) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let mut cmds = Vec::new();
        let mut effects = Vec::new();
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let run_res = tab
                .js_console
                .worker()
                .map(|worker| worker.run_annot_action(id, kind));
            if let Some(Ok((effs, logs, committed))) = run_res {
                tab.js_console.append_logs(logs);
                effects = effs;
                let _ = tab.commit_pdf_snapshot("Annotation action", committed, &cancel);
            }
        }
        for eff in effects {
            cmds.extend(self.apply_action_effect(eff));
        }
        cmds
    }
}

#[derive(Debug, Clone, Copy)]
enum SearchStep {
    Next,
    Prev,
}

fn collect_page_sizes(document: &Document) -> Vec<(f32, f32)> {
    let count = document.page_count();
    let mut sizes = Vec::with_capacity(count);
    for idx in 0..count {
        let size = document.page_bounds(idx).map_or((612.0, 792.0), |r| {
            (r.width().max(1.0), r.height().max(1.0))
        });
        sizes.push(size);
    }
    sizes
}

fn quad_contains_point(quad: Quad, point: Point) -> bool {
    quad.bounds().contains(point)
}

fn link_tooltip(link: &Link) -> String {
    if let Some(desc) = &link.description
        && !desc.is_empty()
    {
        return desc.clone();
    }
    match &link.target {
        LinkTarget::Internal(dest) => format!("Go to page {}", dest.page + 1),
        LinkTarget::Uri(uri) => uri.clone(),
        LinkTarget::File { path, .. } => format!("Open file: {path}"),
        LinkTarget::Attachment { name, .. } => format!("Attachment: {name}"),
        LinkTarget::Named(name) => format!("Destination: {name}"),
        LinkTarget::Command(cmd) => format!("Command: {cmd}"),
        LinkTarget::Launch(cmd) => format!("Launch: {cmd}"),
        LinkTarget::Script(_) => "Run PDF JavaScript".to_owned(),
        _ => "Link".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use rupdf_pdf::syntax::{Dict, Edit, Object};

    use super::*;
    use crate::cli::ViewerConfig;

    fn make_pdf_bytes(pages: usize) -> Arc<[u8]> {
        let mut edit = Edit::new(&PdfFile::empty());
        for _ in 0..pages {
            let mut page = Dict::new();
            page.set(
                "MediaBox",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(400),
                    Object::Int(600),
                ],
            );
            edit.insert_page(0, page).expect("page");
        }
        let file = edit.commit();
        let bytes =
            rupdf_pdf::syntax::write::write(&file, &WriteOptions::default()).expect("write pdf");
        Arc::from(bytes)
    }

    #[test]
    fn multi_tab_navigation_bookmarks_and_modals() {
        let mut app = ViewerApp::new(ViewerConfig::default());
        let id1 = app
            .open_bytes("doc1.pdf", make_pdf_bytes(5), None)
            .expect("open 1");
        let id2 = app
            .open_bytes("doc2.pdf", make_pdf_bytes(3), Some(2))
            .expect("open 2");
        assert_ne!(id1, id2);
        assert_eq!(app.tabs().len(), 2);
        assert_eq!(app.active_tab().expect("active").viewport.current_page(), 1);

        // Switch back to first tab and test <N>g + bookmark slots.
        app.select_tab(0);
        app.handle_key_chord(KeyChord::char('4'));
        app.handle_key_chord(KeyChord::char('g'));
        assert_eq!(app.active_tab().expect("tab1").viewport.current_page(), 3);

        app.handle_key_chord(KeyChord::char('2'));
        app.handle_key_chord(KeyChord::char('m'));
        app.handle_key_chord(KeyChord::char('g'));
        assert_eq!(app.active_tab().expect("tab1").viewport.current_page(), 0);
        app.handle_key_chord(KeyChord::char('\''));
        app.handle_key_chord(KeyChord::char('2'));
        assert_eq!(app.active_tab().expect("tab1").viewport.current_page(), 3);

        // External URI link must require explicit confirmation modal!
        let cmds = app.activate_link_target(&LinkTarget::Uri("https://example.org".to_owned()));
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, PlatformCommand::OpenExternalUri(_)))
        );
        assert!(matches!(
            app.modal,
            Some(ModalDialog::ConfirmExternalUri { .. })
        ));
        let confirmed = app.confirm_modal();
        assert!(confirmed.iter().any(|c| matches!(
            c,
            PlatformCommand::OpenExternalUri(u) if u == "https://example.org"
        )));
    }
}
