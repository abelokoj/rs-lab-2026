//! Multi-tab document workspace, interactive event state machine, modals, and link/form dispatch.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use rupdf::{Document, OpenOptions, reflow_document};
use rupdf_core::{CancelToken, Point, Quad, Rect};
use rupdf_display::{Destination, Link, LinkTarget, MetadataKey};
use rupdf_pdf::content::LayerState;
use rupdf_pdf::interactive::{
    ActionEffect, AnnotActionKind, AnnotationKind, FieldKind, FieldValue, Form, Interaction,
    InteractiveError, ScriptEngine, TabDirection, TabOrder, WritePolicy,
};
use rupdf_pdf::syntax::write::{WriteMode, WriteOptions};
use rupdf_pdf::syntax::{File as PdfFile, ObjRef, Permissions};
use rupdf_stext::{SearchDirection, SelectionMode, StextOptions, TextPage};

use crate::accessibility_media::{MediaPanel, ReadAloudController, ViewerOcrController};
use crate::actions::{
    Action, CursorKind, FullscreenState, PanelKind, PlatformCommand, PointerButton, PointerEvent,
};
use crate::canvas_tools::{
    AltTextPanel, CanvasDraftCommit, CanvasToolState, MeasureTool, MeasureUnit,
};
use crate::cli::{
    ColorFilterMode, DEFAULT_DPI, DocumentTarget, InitialZoomMode, OpenTarget, ViewerConfig,
};
use crate::color_mode::DisplayColorSettings;
use crate::error::ViewerError;
use crate::gestures::{GestureEvent, GestureRecognizer, SwipeDirection, TouchPhase, TouchPoint};
use crate::http::{HttpConfig, HttpProgress, HttpRangeSource, HttpTransport, UreqTransport};
use crate::keymap::{KeyChord, KeyCode, KeyResolution, Keymap, PrefixState};
use crate::panels::{
    AnnotationSpec, AnnotationsPanel, ColorPanel, FormsPanel, JsConsentState, JsConsolePanel,
    LayersPanel, OutlinePanel, RedactionPanel, SearchPanel, SignaturesPanel, SnapshotHistory,
    ThumbnailPanel, page_rect_to_pdf_rect, pdf_rect_to_page_rect, with_disabled_script_engine,
};
use crate::print_job::{PrintJobConfig, PrintJobSummary, PrintSpooler, execute_print_job};
use crate::tiles::{
    AsyncTileWorker, PreviewKey, RenderOutput, ThumbnailKey, TileCache, build_page_display_list,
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
    /// Confirmation prompt before closing a single tab containing unsaved PDF edits.
    ConfirmCloseTab {
        /// Identifier of the dirty tab requested to close.
        tab_id: TabId,
        /// Display title of the dirty tab.
        title: String,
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

/// State of an in-flight non-blocking background HTTP document download.
#[derive(Debug, Clone)]
pub struct PendingHttpLoad {
    /// Assigned tab identifier that will be used once the document opens.
    pub tab_id: TabId,
    /// Remote HTTP/HTTPS URL being fetched.
    pub url: String,
    /// Short display title derived from the URL.
    pub title: String,
    /// Shared progressive HTTP range source.
    pub source: Arc<HttpRangeSource>,
    /// Cooperative cancellation token for aborting this download immediately.
    pub cancel: CancelToken,
    /// Latest byte-download progress snapshot.
    pub progress: HttpProgress,
    /// Whether this tab should become active when loading completes.
    focus_on_open: bool,
}

#[derive(Debug)]
struct HttpOpenFinished {
    tab_id: TabId,
    url: String,
    title: String,
    source: Arc<HttpRangeSource>,
    open_options: OpenOptions,
    initial_page_1based: Option<usize>,
    result: Result<Document, ViewerError>,
}

#[derive(Debug)]
enum HttpWorkerEvent {
    OpenProgress {
        tab_id: TabId,
        progress: HttpProgress,
    },
    OpenFinished(Box<HttpOpenFinished>),
    RangeFinished {
        tab_id: TabId,
        result: Result<Document, ViewerError>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingPostSave {
    CloseTab(TabId),
    Quit,
}

#[derive(Clone)]
struct HttpWakeup(Arc<dyn Fn() + Send + Sync>);

impl fmt::Debug for HttpWakeup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HttpWakeup(..)")
    }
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
    /// Interactive canvas annotation, drawing, measurement, and `OCR` tool state (`E-71`).
    pub canvas_tools: CanvasToolState,
    /// Accessibility alt-text inspector and suggestion editor panel (`E-52`).
    pub alt_text: AltTextPanel,
    /// Calibrated distance, perimeter, and area measurement controller (`E-72`).
    pub measure_tool: MeasureTool,
    /// Sentence-stepping Read Aloud controller (`E-73`).
    pub read_aloud: ReadAloudController,
    /// In-viewer page/region `OCR` controller and cache (`E-76`).
    pub ocr: ViewerOcrController,
    /// Opt-in `RichMedia`/sound/movie/screen media inspector panel (`E-77`).
    pub media: MediaPanel,
    /// Multi-touch gesture recognizer and pen-pressure stroke shaper (`E-79`).
    pub gestures: GestureRecognizer,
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
    /// Per-panel vertical list scroll offsets (in rows/items).
    panel_scroll: [usize; 13],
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
            cache: TileCache::default().with_tab_id(id.0),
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
            canvas_tools: CanvasToolState::new(),
            alt_text: AltTextPanel::new(),
            measure_tool: MeasureTool::default(),
            read_aloud: ReadAloudController::new(),
            ocr: ViewerOcrController::new(),
            media: MediaPanel::new(),
            gestures: GestureRecognizer::new(),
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
            panel_scroll: [0; 13],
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
        let _ = self.sync_layer_audience_at(self.viewport.scale());
        self.drain_document_warnings();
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
            self.media.refresh(&pdf_file, page);
            self.measure_tool =
                MeasureTool::for_pdf_page(&pdf_file, page, self.measure_tool.scale.unit);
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

    const fn panel_slot(panel: PanelKind) -> usize {
        match panel {
            PanelKind::Outline => 0,
            PanelKind::Thumbnails => 1,
            PanelKind::Layers => 2,
            PanelKind::Search => 3,
            PanelKind::Annotations => 4,
            PanelKind::Forms => 5,
            PanelKind::Redaction => 6,
            PanelKind::Signatures => 7,
            PanelKind::History => 8,
            PanelKind::JsConsole => 9,
            PanelKind::Color => 10,
            PanelKind::AltText => 11,
            PanelKind::Media => 12,
        }
    }

    /// Returns the vertical item scroll offset for `panel`.
    #[must_use]
    pub const fn panel_scroll(&self, panel: PanelKind) -> usize {
        self.panel_scroll[Self::panel_slot(panel)]
    }

    /// Sets the vertical item scroll offset for `panel`.
    pub fn set_panel_scroll(&mut self, panel: PanelKind, offset: usize) {
        self.panel_scroll[Self::panel_slot(panel)] = offset;
    }

    /// Scrolls `panel`'s item list vertically by `delta_rows` (clamping at `0`).
    pub fn scroll_panel(&mut self, panel: PanelKind, delta_rows: isize) {
        let slot = Self::panel_slot(panel);
        let cur = self.panel_scroll[slot];
        self.panel_scroll[slot] = if delta_rows >= 0 {
            cur.saturating_add(delta_rows as usize)
        } else {
            cur.saturating_sub(delta_rows.unsigned_abs())
        };
    }

    /// Runs an [`Interaction`] operation against the tab's live sandboxed `JavaScript` worker when
    /// `JavaScript` is enabled, or against a zero-overhead disabled [`ScriptEngine`] otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the document is not an unlocked PDF or interaction fails.
    pub fn run_form_interaction<R: Send + 'static>(
        &mut self,
        work: impl FnOnce(&mut Interaction, &mut ScriptEngine) -> Result<R, InteractiveError>
        + Send
        + 'static,
    ) -> Result<(R, PdfFile), ViewerError> {
        let file = self.document.pdf_file().cloned().ok_or_else(|| {
            ViewerError::InvalidState("document is not an unlocked PDF".to_owned())
        })?;
        if self.js_console.is_enabled() {
            self.js_console.sync_file(&file);
            if let Some(worker) = self.js_console.worker() {
                let interaction = std::mem::take(&mut self.forms.interaction);
                let worker_res = worker.interact(interaction, work);
                let (restored, outcome, logs) = worker_res?;
                self.forms.interaction = restored;
                self.js_console.append_logs(logs);
                return outcome;
            }
        }
        with_disabled_script_engine(&file, |engine| work(&mut self.forms.interaction, engine))
    }

    /// Returns the active [`LayerState`] override if this document has PDF layers.
    #[must_use]
    pub fn active_layers(&self) -> Option<&LayerState> {
        self.layers.layer_state()
    }

    /// Synchronizes optional-content `/Usage` zoom and reader locale with the tab's target zoom,
    /// invalidating cached tiles and extracted text when any layer changes effective visibility.
    pub fn sync_layer_audience(&mut self) -> bool {
        let zoom = self.viewport.target_dpi() / DEFAULT_DPI;
        self.sync_layer_audience_at(zoom)
    }

    /// Synchronizes optional-content `/Usage` zoom at an explicit magnification `zoom`
    /// (`1.0` = `100%`), invalidating cached tiles and extracted text when visibility changes.
    pub fn sync_layer_audience_at(&mut self, zoom: f32) -> bool {
        let changed = self.layers.set_zoom(self.document.pdf_file(), zoom);
        if changed {
            self.cache.bump_generation();
            self.cached_text.clear();
            self.cached_links.clear();
        }
        changed
    }

    fn drain_document_warnings(&mut self) {
        let new_warnings = self.document.take_warnings();
        if !new_warnings.is_empty() {
            for warn in new_warnings {
                if !self.warnings.contains(&warn) {
                    self.warnings.push(warn);
                }
            }
            self.warnings_dismissed = false;
        }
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
        let write_opts = WriteOptions {
            mode: WriteMode::Incremental,
            ..WriteOptions::default()
        };
        self.document.save_pdf_to_path(path_ref, &write_opts)?;
        self.drain_document_warnings();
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
        let _ = self.sync_layer_audience_at(self.viewport.scale());
        self.drain_document_warnings();
        self.js_console.sync_file(new_file);
        let page = self.viewport.current_page();
        self.annotations.refresh(new_file, page);
        self.forms.refresh(new_file);
        self.signatures.refresh_and_verify(new_file);
        self.media.refresh(new_file, page);
        self.ocr.invalidate_page(page);
        if let Some(pdf_doc) = self.document.as_pdf() {
            self.color.refresh_page_inks(pdf_doc, page, cancel);
        }
    }

    /// Commits a completed [`CanvasDraftCommit`] directly onto this tab's PDF snapshot, preserving
    /// chronological undo/redo history and surgical tile invalidation.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if this tab is not an editable PDF or annotation creation fails.
    pub fn commit_canvas_draft(
        &mut self,
        draft: &CanvasDraftCommit,
        cancel: &CancelToken,
    ) -> Result<ObjRef, ViewerError> {
        draft.commit_to_tab(self, cancel)
    }

    /// Refreshes [`Self::alt_text`] from the active page's extracted figure blocks.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if text/figure extraction fails or is cancelled.
    pub fn refresh_alt_text(&mut self, cancel: &CancelToken) -> Result<usize, ViewerError> {
        let page = self.viewport.current_page();
        self.alt_text.refresh_page(&self.document, page, cancel)
    }

    /// Loads sentences for the active page into [`Self::read_aloud`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if structured text extraction fails.
    pub fn load_read_aloud_current_page(&mut self) -> Result<usize, ViewerError> {
        let page = self.viewport.current_page();
        let text_page = self.text_page(page)?;
        Ok(self.read_aloud.load_text_page(page, &text_page))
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
        let text = if self.document.as_pdf().is_some() && self.active_layers().is_some() {
            let cancel = CancelToken::new();
            let (list, _) =
                build_page_display_list(&self.document, page_index, self.active_layers(), &cancel)?;
            Arc::new(
                TextPage::from_display_list(&list, &StextOptions::semantic(), &cancel)
                    .map_err(|err| ViewerError::from(rupdf::Error::from(err)))?,
            )
        } else {
            Arc::new(
                self.document
                    .page(page_index)?
                    .text(&StextOptions::semantic())?,
            )
        };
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
        let _ = self.sync_layer_audience_at(self.viewport.scale());
    }

    /// Exits presentation mode, restoring the previous view mode and cancelling transitions.
    pub fn exit_presentation_mode(&mut self) {
        if !self.presentation_mode {
            return;
        }
        self.presentation_mode = false;
        self.transitions.reset();
        self.viewport.set_view_mode(self.prev_view_mode);
        let _ = self.sync_layer_audience_at(self.viewport.scale());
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
            self.media.refresh(&pdf_file, page);
            self.measure_tool = MeasureTool::for_pdf_page(
                &pdf_file,
                page,
                MeasureUnit::from_pdf_label(self.measure_tool.scale.unit.symbol())
                    .unwrap_or(MeasureUnit::Points),
            );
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
    /// Sender for background HTTP open and progressive range events.
    http_tx: Mutex<mpsc::Sender<HttpWorkerEvent>>,
    /// Receiver polled non-blockingly in [`Self::tick`].
    http_rx: Mutex<mpsc::Receiver<HttpWorkerEvent>>,
    /// Optional platform event-loop wakeup callback invoked when background HTTP work updates.
    http_wakeup: Option<HttpWakeup>,
    /// Active non-blocking HTTP document open requests.
    pending_http: Vec<PendingHttpLoad>,
    /// Per-tab cancellation tokens for in-flight background HTTP byte-range fetches.
    inflight_http_ranges: HashMap<TabId, CancelToken>,
    /// Deferred close/quit action awaiting completion of an OS Save-As dialog.
    pending_post_save: Option<PendingPostSave>,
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
        let (http_tx, http_rx) = mpsc::channel();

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
            http_tx: Mutex::new(http_tx),
            http_rx: Mutex::new(http_rx),
            http_wakeup: None,
            pending_http: Vec::new(),
            inflight_http_ranges: HashMap::new(),
            pending_post_save: None,
        }
    }

    /// Attaches an [`AsyncTileWorker`] so visible tiles, previews, and thumbnails render off the UI
    /// thread.
    pub fn attach_tile_worker(&mut self, worker: AsyncTileWorker) {
        self.tile_worker = Some(worker);
    }

    /// Attaches an event-loop wakeup callback invoked whenever a background HTTP worker emits
    /// progress or finishes opening a document.
    pub fn attach_http_notifier(&mut self, notify: Arc<dyn Fn() + Send + Sync>) {
        self.http_wakeup = Some(HttpWakeup(notify));
    }

    /// Opens all startup targets parsed in `self.config.targets`.
    ///
    /// Local files open synchronously; remote HTTP/HTTPS URLs start loading asynchronously on a
    /// background worker thread so slow or unreachable servers never block window creation.
    ///
    /// # Errors
    ///
    /// Returns the first error if opening a local target or spawning an HTTP worker fails.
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
            let _ = tab.sync_layer_audience_at(tab.viewport.scale());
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

    /// Starts opening a remote HTTP/HTTPS document on a background worker thread using `ureq`
    /// progressive byte-range loading, returning the assigned [`TabId`] immediately without
    /// blocking the UI thread. Poll [`Self::tick`] to receive progress updates and finalize the
    /// opened tab.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if spawning the background HTTP thread fails.
    pub fn open_http(
        &mut self,
        url: impl Into<String>,
        initial_page_1based: Option<usize>,
    ) -> Result<TabId, ViewerError> {
        let cfg = HttpConfig::default();
        let transport = Arc::new(UreqTransport::new(&cfg));
        let focus = self.tabs.is_empty();
        self.spawn_http_open(url.into(), initial_page_1based, cfg, transport, focus)
    }

    /// Starts opening a remote HTTP/HTTPS document on a background worker thread using an explicit
    /// [`HttpTransport`], returning the assigned [`TabId`] immediately without blocking.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if spawning the background HTTP thread fails.
    pub fn open_http_async(
        &mut self,
        url: impl Into<String>,
        initial_page_1based: Option<usize>,
        http_config: HttpConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<TabId, ViewerError> {
        self.spawn_http_open(
            url.into(),
            initial_page_1based,
            http_config,
            transport,
            true,
        )
    }

    /// Opens a remote HTTP/HTTPS document using an explicit [`HttpTransport`] via the background
    /// HTTP worker and waits for initial open completion (preserving synchronous semantics for
    /// callers and integration tests that inspect the opened tab immediately without driving an
    /// event-loop `tick`).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] on HTTP, cancellation, or document decoding failure.
    pub fn open_http_with_transport(
        &mut self,
        url: impl Into<String>,
        initial_page_1based: Option<usize>,
        http_config: HttpConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<TabId, ViewerError> {
        let tab_id = self.spawn_http_open(
            url.into(),
            initial_page_1based,
            http_config,
            transport,
            true,
        )?;
        let mut deferred_events = Vec::new();
        let outcome = loop {
            if self.cancel.is_cancelled() {
                let _ = self.cancel_http_load(tab_id);
                break Err(ViewerError::Cancelled);
            }
            let recv_res = self
                .http_rx
                .lock()
                .map_err(|_| ViewerError::InvalidState("HTTP channel lock poisoned".to_owned()))
                .and_then(|rx| {
                    rx.recv_timeout(std::time::Duration::from_millis(20))
                        .map_err(|err| match err {
                            mpsc::RecvTimeoutError::Timeout => {
                                ViewerError::InvalidState("__timeout__".to_owned())
                            }
                            mpsc::RecvTimeoutError::Disconnected => {
                                ViewerError::InvalidState("HTTP worker disconnected".to_owned())
                            }
                        })
                });
            let ev = match recv_res {
                Ok(ev) => ev,
                Err(ViewerError::InvalidState(msg)) if msg == "__timeout__" => continue,
                Err(err) => break Err(err),
            };
            match ev {
                HttpWorkerEvent::OpenProgress {
                    tab_id: ev_id,
                    progress,
                } if ev_id == tab_id => {
                    if let Some(pending) = self.pending_http.iter_mut().find(|p| p.tab_id == tab_id)
                    {
                        pending.progress = progress;
                    }
                }
                HttpWorkerEvent::OpenFinished(done) if done.tab_id == tab_id => {
                    if let Some(pos) = self.pending_http.iter().position(|p| p.tab_id == tab_id) {
                        self.pending_http.remove(pos);
                    }
                    let HttpOpenFinished {
                        tab_id,
                        url,
                        title,
                        source,
                        open_options,
                        initial_page_1based,
                        result,
                    } = *done;
                    break match result {
                        Ok(document) => {
                            self.push_tab_with_id(
                                tab_id,
                                title,
                                DocumentSource::HttpUrl { url, source },
                                document,
                                open_options,
                                initial_page_1based,
                                true,
                            );
                            Ok(tab_id)
                        }
                        Err(err) => Err(err),
                    };
                }
                other => deferred_events.push(other),
            }
        };
        if !deferred_events.is_empty()
            && let Ok(tx) = self.http_tx.lock()
        {
            for ev in deferred_events {
                let _ = tx.send(ev);
            }
        }
        outcome
    }

    fn spawn_http_open(
        &mut self,
        url: String,
        initial_page_1based: Option<usize>,
        http_config: HttpConfig,
        transport: Arc<dyn HttpTransport>,
        focus_on_open: bool,
    ) -> Result<TabId, ViewerError> {
        let id = TabId(self.next_tab_id);
        self.next_tab_id += 1;

        let source = Arc::new(HttpRangeSource::with_transport(
            url.clone(),
            http_config,
            transport,
        ));
        let load_cancel = CancelToken::new();
        let mut opts = self.build_open_options();
        opts.cancel = load_cancel.clone();
        let title = DocumentTarget::HttpUrl(url.clone()).display_name();

        let tx = self
            .http_tx
            .lock()
            .map_err(|_| ViewerError::InvalidState("HTTP channel lock poisoned".to_owned()))?
            .clone();
        let wakeup = self.http_wakeup.as_ref().map(|w| Arc::clone(&w.0));
        let worker_source = Arc::clone(&source);
        let worker_cancel = load_cancel.clone();
        let worker_url = url.clone();
        let worker_title = title.clone();

        thread::Builder::new()
            .name("rupdf-viewer-http".to_owned())
            .spawn(move || {
                let notify = || {
                    if let Some(cb) = &wakeup {
                        cb();
                    }
                };
                let mut open_opts = opts;
                let result = execute_background_http_open(
                    id,
                    &worker_url,
                    &worker_source,
                    &mut open_opts,
                    &worker_cancel,
                    &tx,
                    &notify,
                );
                let _ = tx.send(HttpWorkerEvent::OpenFinished(Box::new(HttpOpenFinished {
                    tab_id: id,
                    url: worker_url,
                    title: worker_title,
                    source: worker_source,
                    open_options: open_opts,
                    initial_page_1based,
                    result,
                })));
                notify();
            })?;

        self.pending_http.push(PendingHttpLoad {
            tab_id: id,
            url,
            title: title.clone(),
            source,
            cancel: load_cancel,
            progress: HttpProgress {
                downloaded_bytes: 0,
                total_bytes: None,
                range_mode: false,
                complete: false,
            },
            focus_on_open,
        });
        self.announce(format!("Loading {title}..."));
        Ok(id)
    }

    /// Returns all currently active background HTTP open tasks.
    #[must_use]
    pub fn pending_http_loads(&self) -> &[PendingHttpLoad] {
        &self.pending_http
    }

    /// Returns `true` when any background HTTP open or range request is currently running.
    #[must_use]
    pub fn is_http_loading(&self) -> bool {
        !self.pending_http.is_empty() || !self.inflight_http_ranges.is_empty()
    }

    /// Cooperatively cancels an in-flight HTTP open request identified by `tab_id`.
    pub fn cancel_http_load(&mut self, tab_id: TabId) -> bool {
        if let Some(pos) = self.pending_http.iter().position(|p| p.tab_id == tab_id) {
            let removed = self.pending_http.remove(pos);
            removed.cancel.cancel();
            self.announce(format!("Cancelled loading {}", removed.title));
            return true;
        }
        if let Some(tok) = self.inflight_http_ranges.remove(&tab_id) {
            tok.cancel();
            self.announce("Cancelled HTTP range download");
            return true;
        }
        false
    }

    /// Cooperatively cancels all active background HTTP open and range requests.
    pub fn cancel_all_http_loads(&mut self) -> usize {
        let mut count = 0;
        for item in self.pending_http.drain(..) {
            item.cancel.cancel();
            count += 1;
        }
        for (_, tok) in self.inflight_http_ranges.drain() {
            tok.cancel();
            count += 1;
        }
        if count > 0 {
            self.announce("Cancelled HTTP download");
        }
        count
    }

    fn spawn_http_range_fetch(&mut self, tab_id: TabId, range: Range<u64>) {
        if self.inflight_http_ranges.contains_key(&tab_id) {
            return;
        }
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            return;
        };
        let Some(http_src) = tab.source.http_source().cloned() else {
            return;
        };
        let Ok(tx_guard) = self.http_tx.lock() else {
            return;
        };
        let tx = tx_guard.clone();
        drop(tx_guard);

        let range_cancel = CancelToken::new();
        let mut opts = tab.open_options.clone();
        opts.cancel = range_cancel.clone();
        let wakeup = self.http_wakeup.as_ref().map(|w| Arc::clone(&w.0));
        let worker_cancel = range_cancel.clone();

        let spawned = thread::Builder::new()
            .name("rupdf-viewer-http-range".to_owned())
            .spawn(move || {
                let res = (|| -> Result<Document, ViewerError> {
                    let start = usize::try_from(range.start).unwrap_or(0);
                    let end = usize::try_from(range.end).unwrap_or(usize::MAX);
                    http_src.ensure_range(start..end, &worker_cancel)?;
                    let (bytes, available) = http_src.snapshot();
                    opts.available = available;
                    let url = http_src.url().to_owned();
                    Ok(Document::from_bytes(bytes, Some(url.as_str()), &opts)?)
                })();
                let _ = tx.send(HttpWorkerEvent::RangeFinished {
                    tab_id,
                    result: res,
                });
                if let Some(cb) = &wakeup {
                    cb();
                }
            });
        if spawned.is_ok() {
            self.inflight_http_ranges.insert(tab_id, range_cancel);
        }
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
        self.push_tab_with_id(
            id,
            title,
            source,
            document,
            open_options,
            initial_page_1based,
            true,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper wiring pre-allocated TabId for async HTTP opens"
    )]
    fn push_tab_with_id(
        &mut self,
        id: TabId,
        title: String,
        source: DocumentSource,
        document: Document,
        open_options: OpenOptions,
        initial_page_1based: Option<usize>,
        focus_tab: bool,
    ) -> TabId {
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
        if focus_tab || self.tabs.len() == 1 {
            self.active_tab = self.tabs.len() - 1;
            if let Some(worker) = &self.tile_worker {
                worker.cancel_inflight();
            }
        }
        if needs_pw && (focus_tab || self.tabs.len() == 1) {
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

    /// Requests closing tab `index`.
    ///
    /// If the tab contains unsaved PDF edits (`is_dirty()`), opens [`ModalDialog::ConfirmCloseTab`]
    /// so the user can Save, Discard, or Cancel instead of silently losing work, and returns
    /// `false`. Returns `true` when the tab had no unsaved edits and was closed immediately.
    pub fn close_tab(&mut self, index: usize) -> bool {
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        if tab.is_dirty() {
            let tab_id = tab.id;
            let title = tab.title.clone();
            self.modal = Some(ModalDialog::ConfirmCloseTab {
                tab_id,
                title: title.clone(),
            });
            self.announce(format!(
                "Unsaved changes in {title}; save, discard, or cancel"
            ));
            return false;
        }
        self.force_close_tab(index)
    }

    /// Unconditionally closes tab `index`, discarding any unsaved changes and cancelling any
    /// in-flight background HTTP range download for that tab.
    pub fn force_close_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        let removed = self.tabs.remove(index);
        if let Some(tok) = self.inflight_http_ranges.remove(&removed.id) {
            tok.cancel();
        }
        if self.active_tab >= self.tabs.len() && !self.tabs.is_empty() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.announce(format!("Closed tab {}", removed.title));
        self.schedule_visible_tiles();
        true
    }

    fn force_close_tab_by_id(&mut self, tab_id: TabId) -> bool {
        let Some(index) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return false;
        };
        self.force_close_tab(index)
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
        let _ = tab.sync_layer_audience_at(tab.viewport.scale());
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
        let tab_id = tab.id.0;
        let doc_gen = tab.cache.generation();
        let fp = tab.color.settings.cache_fingerprint();
        let rot_q = tab.viewport.rotation().quadrants();
        let placements = tab.viewport.visible_placements();

        let mut missing_tiles = Vec::new();
        let mut missing_previews = Vec::new();
        for placed in &placements {
            let pkey = PreviewKey {
                tab_id,
                doc_generation: doc_gen,
                page: placed.page,
                rotation_quadrants: rot_q,
                color_fingerprint: fp,
            };
            if tab.cache.peek_preview(pkey).is_none() {
                missing_previews.push(pkey);
            }
            for (tkey, area) in visible_tile_specs(placed, &tab.viewport, tab_id, doc_gen, fp) {
                if tab.cache.peek_tile(tkey).is_none() {
                    missing_tiles.push((tkey, area));
                }
            }
        }

        let mut missing_thumbs = Vec::new();
        if thumb_panel_open {
            let anchor = tab
                .panel_scroll(PanelKind::Thumbnails)
                .min(tab.viewport.page_count().saturating_sub(1));
            let cur = tab.viewport.current_page();
            let base = if tab.panel_scroll(PanelKind::Thumbnails) > 0 {
                anchor
            } else {
                cur.saturating_sub(4)
            };
            let end = (base + 12).min(tab.viewport.page_count());
            for page in base..end {
                let key = ThumbnailKey {
                    tab_id,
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
                tab_id,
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

    /// Advances smooth scroll/zoom animation, presentation transitions, auto-advance timers,
    /// background HTTP loads, and drains finished background tiles strictly routed by `tab_id`.
    pub fn tick(&mut self, dt_secs: f32) -> Vec<PlatformCommand> {
        let mut cmds = Vec::new();
        let mut needs_redraw = false;
        let mut should_reschedule = false;
        let mut missing_ranges: Vec<(TabId, Range<u64>)> = Vec::new();
        let mut title_or_a11y_changed = false;

        // 1. Drain background HTTP open & progressive range worker events.
        let mut http_events = Vec::new();
        if let Ok(rx) = self.http_rx.lock() {
            while let Ok(ev) = rx.try_recv() {
                http_events.push(ev);
            }
        }
        for ev in http_events {
            match ev {
                HttpWorkerEvent::OpenProgress { tab_id, progress } => {
                    if let Some(pending) = self.pending_http.iter_mut().find(|p| p.tab_id == tab_id)
                    {
                        pending.progress = progress;
                        let title = pending.title.clone();
                        let msg = match progress.total_bytes {
                            Some(total) if total > 0 => {
                                let pct = (progress.downloaded_bytes.saturating_mul(100)) / total;
                                format!(
                                    "Downloading {title}: {} / {total} bytes ({pct}%)",
                                    progress.downloaded_bytes
                                )
                            }
                            _ => {
                                format!("Downloading {title}: {} bytes", progress.downloaded_bytes)
                            }
                        };
                        self.announce(msg);
                        needs_redraw = true;
                    }
                }
                HttpWorkerEvent::OpenFinished(done) => {
                    let HttpOpenFinished {
                        tab_id,
                        url,
                        title,
                        source,
                        open_options,
                        initial_page_1based,
                        result,
                    } = *done;
                    let Some(pos) = self.pending_http.iter().position(|p| p.tab_id == tab_id)
                    else {
                        continue;
                    };
                    let pending = self.pending_http.remove(pos);
                    if pending.cancel.is_cancelled() {
                        needs_redraw = true;
                        continue;
                    }
                    match result {
                        Ok(document) => {
                            self.push_tab_with_id(
                                tab_id,
                                title,
                                DocumentSource::HttpUrl { url, source },
                                document,
                                open_options,
                                initial_page_1based,
                                pending.focus_on_open,
                            );
                            title_or_a11y_changed = true;
                            needs_redraw = true;
                        }
                        Err(ViewerError::Cancelled) => {
                            self.announce(format!("Cancelled loading {title}"));
                            needs_redraw = true;
                        }
                        Err(err) => {
                            self.announce(format!("HTTP open failed ({title}): {err}"));
                            needs_redraw = true;
                        }
                    }
                }
                HttpWorkerEvent::RangeFinished { tab_id, result } => {
                    self.inflight_http_ranges.remove(&tab_id);
                    let active_id = self.tabs.get(self.active_tab).map(|t| t.id);
                    if let Ok(updated_doc) = result
                        && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id)
                    {
                        let sizes = collect_page_sizes(&updated_doc);
                        tab.document = updated_doc;
                        tab.viewport.set_page_sizes(sizes);
                        let _ = tab.cache.bump_generation();
                        if active_id == Some(tab_id) {
                            should_reschedule = true;
                            needs_redraw = true;
                        }
                    }
                }
            }
        }

        // 2. Drain background tile worker, routing each artifact exclusively to its owning tab_id.
        if let Some(worker) = &self.tile_worker {
            let completed = worker.drain_completed();
            let active_id = self.tabs.get(self.active_tab).map(|t| t.id.0);
            for output in completed {
                match output {
                    RenderOutput::Tile { key, bitmap } => {
                        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id.0 == key.tab_id)
                            && key.doc_generation == tab.cache.generation()
                        {
                            tab.cache.insert_tile(key, bitmap);
                            if active_id == Some(key.tab_id) {
                                needs_redraw = true;
                            }
                        }
                    }
                    RenderOutput::Preview { key, bitmap } => {
                        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id.0 == key.tab_id)
                            && key.doc_generation == tab.cache.generation()
                        {
                            tab.cache.insert_preview(key, bitmap);
                            if active_id == Some(key.tab_id) {
                                needs_redraw = true;
                            }
                        }
                    }
                    RenderOutput::Thumbnail { key, bitmap } => {
                        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id.0 == key.tab_id)
                            && key.doc_generation == tab.cache.generation()
                        {
                            tab.cache.insert_thumbnail(key, bitmap);
                            if active_id == Some(key.tab_id) {
                                needs_redraw = true;
                            }
                        }
                    }
                    RenderOutput::MissingData { tab_id, range, .. } => {
                        missing_ranges.push((TabId(tab_id), range));
                    }
                }
            }
        }

        for (target_tab_id, range) in missing_ranges {
            self.spawn_http_range_fetch(target_tab_id, range);
        }

        let mut auto_advance = false;
        let mut page_changed = false;
        let cancel = self.cancel.clone();
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let prev_page = tab.viewport.current_page();
            if tab.viewport.step_animation(dt_secs) {
                let _ = tab.sync_layer_audience_at(tab.viewport.scale());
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
        if page_changed || title_or_a11y_changed {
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
            KeyCode::Char('s' | 'S')
                if matches!(
                    self.modal,
                    Some(
                        ModalDialog::ConfirmCloseTab { .. }
                            | ModalDialog::ConfirmQuitUnsaved { .. }
                    )
                ) =>
            {
                self.save_and_confirm_modal()
            }
            KeyCode::Char('d' | 'D')
                if matches!(
                    self.modal,
                    Some(
                        ModalDialog::ConfirmCloseTab { .. }
                            | ModalDialog::ConfirmQuitUnsaved { .. }
                    )
                ) =>
            {
                self.confirm_modal()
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
            ModalDialog::ConfirmCloseTab { tab_id, .. } => {
                self.pending_post_save = None;
                self.force_close_tab_by_id(tab_id);
                vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            ModalDialog::ConfirmQuitUnsaved { .. } => {
                self.pending_post_save = None;
                vec![PlatformCommand::Exit]
            }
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
                    let target_field = tab.signatures.target_field.take();
                    match tab
                        .signatures
                        .sign_with_pkcs12_bytes(&file, &bytes, &input, target_field)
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
        self.pending_post_save = None;
        vec![
            PlatformCommand::RefreshAccessibility,
            PlatformCommand::RequestRedraw,
        ]
    }

    /// Saves unsaved changes and completes the pending close-tab or quit confirmation modal.
    ///
    /// If a dirty tab has no local filesystem path yet (e.g. an in-memory or HTTP document),
    /// focuses that tab, keeps it open safely, and emits [`PlatformCommand::PromptSaveAs`].
    pub fn save_and_confirm_modal(&mut self) -> Vec<PlatformCommand> {
        let Some(modal) = self.modal.take() else {
            return Vec::new();
        };
        match modal {
            ModalDialog::ConfirmCloseTab { tab_id, title } => {
                let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
                    return vec![PlatformCommand::RequestRedraw];
                };
                if self.tabs[idx].source.local_path().is_some() {
                    match self.tabs[idx].save_in_place() {
                        Ok(path) => {
                            self.force_close_tab(idx);
                            self.announce(format!("Saved {} and closed tab", path.display()));
                            vec![
                                PlatformCommand::SetWindowTitle(self.window_title()),
                                PlatformCommand::RefreshAccessibility,
                                PlatformCommand::RequestRedraw,
                            ]
                        }
                        Err(err) => {
                            self.modal = Some(ModalDialog::ConfirmCloseTab { tab_id, title });
                            self.announce(format!("Save failed: {err}"));
                            vec![PlatformCommand::RequestRedraw]
                        }
                    }
                } else {
                    self.select_tab(idx);
                    self.pending_post_save = Some(PendingPostSave::CloseTab(tab_id));
                    vec![
                        PlatformCommand::SetWindowTitle(self.window_title()),
                        PlatformCommand::PromptSaveAs {
                            suggested_name: title,
                        },
                        PlatformCommand::RefreshAccessibility,
                        PlatformCommand::RequestRedraw,
                    ]
                }
            }
            ModalDialog::ConfirmQuitUnsaved { dirty_tabs } => {
                let dirty_indices: Vec<usize> = self
                    .tabs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, t)| t.is_dirty().then_some(i))
                    .collect();
                for idx in dirty_indices {
                    if self.tabs[idx].source.local_path().is_some() {
                        if let Err(err) = self.tabs[idx].save_in_place() {
                            self.modal = Some(ModalDialog::ConfirmQuitUnsaved { dirty_tabs });
                            self.announce(format!("Save failed: {err}"));
                            return vec![PlatformCommand::RequestRedraw];
                        }
                    } else {
                        let suggested = self.tabs[idx].title.clone();
                        self.select_tab(idx);
                        self.pending_post_save = Some(PendingPostSave::Quit);
                        return vec![
                            PlatformCommand::SetWindowTitle(self.window_title()),
                            PlatformCommand::PromptSaveAs {
                                suggested_name: suggested,
                            },
                            PlatformCommand::RefreshAccessibility,
                            PlatformCommand::RequestRedraw,
                        ];
                    }
                }
                vec![PlatformCommand::Exit]
            }
            other => {
                self.modal = Some(other);
                self.confirm_modal()
            }
        }
    }

    /// Saves the active tab to `path` and completes any deferred post-save close or quit action.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if no tab is open or saving fails.
    pub fn save_active_tab_as(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Result<Vec<PlatformCommand>, ViewerError> {
        let path_ref = path.as_ref();
        let active_id = {
            let tab = self
                .active_tab_mut()
                .ok_or_else(|| ViewerError::InvalidState("no active tab to save".to_owned()))?;
            tab.save_as(path_ref)?;
            tab.id
        };
        self.announce(format!("Saved {}", path_ref.display()));
        let mut cmds = Vec::new();
        match self.pending_post_save.take() {
            Some(PendingPostSave::CloseTab(tab_id)) if tab_id == active_id => {
                self.force_close_tab_by_id(tab_id);
            }
            Some(PendingPostSave::Quit) => {
                if self.tabs.iter().all(|t| !t.is_dirty()) {
                    cmds.push(PlatformCommand::Exit);
                    return Ok(cmds);
                }
                cmds.extend(self.handle_action(Action::Quit, None));
            }
            other => {
                self.pending_post_save = other;
            }
        }
        cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
        cmds.push(PlatformCommand::RefreshAccessibility);
        cmds.push(PlatformCommand::RequestRedraw);
        Ok(cmds)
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
                    self.pending_post_save = None;
                } else if self.is_http_loading()
                    && !self.active_tab().is_some_and(|t| {
                        t.search.input_focused
                            || t.selection.is_some()
                            || t.forms.interaction.text_session().is_some()
                    })
                {
                    let _ = self.cancel_all_http_loads();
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
                        let _ = tab.sync_layer_audience_at(tab.viewport.scale());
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
                        let _ = tab.sync_layer_audience_at(tab.viewport.scale());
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
                    let _ = tab.sync_layer_audience_at(tab.viewport.scale());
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
                    let _ = tab.sync_layer_audience();
                    let dpi = tab.viewport.target_dpi();
                    self.announce(format!("Zoom: {dpi:.0} DPI"));
                    self.schedule_visible_tiles();
                }
            }
            Action::ZoomOut => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.zoom_out();
                    let _ = tab.sync_layer_audience();
                    let dpi = tab.viewport.target_dpi();
                    self.announce(format!("Zoom: {dpi:.0} DPI"));
                    self.schedule_visible_tiles();
                }
            }
            Action::ZoomToPrefixOrReset => {
                if let Some(tab) = self.active_tab_mut() {
                    let target = prefix.map(|n| n as f32);
                    tab.viewport.set_zoom_dpi(target);
                    let _ = tab.sync_layer_audience();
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
                    let _ = tab.sync_layer_audience_at(tab.viewport.scale());
                    self.announce("Fit page width");
                    self.schedule_visible_tiles();
                }
            }
            Action::FitHeight => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.set_fit_mode(FitMode::FitHeight);
                    let _ = tab.sync_layer_audience_at(tab.viewport.scale());
                    self.announce("Fit page height");
                    self.schedule_visible_tiles();
                }
            }
            Action::FitPage => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.viewport.set_fit_mode(FitMode::FitPage);
                    let _ = tab.sync_layer_audience_at(tab.viewport.scale());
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

            // --- Phase 21 Viewing, Printing, Canvas Tools & Accessibility ---
            Action::ToggleNightLight => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.color.settings.night_light.enabled =
                        !tab.color.settings.night_light.enabled;
                    let on = tab.color.settings.night_light.enabled;
                    let kelvin = tab.color.settings.night_light.kelvin;
                    self.announce(if on {
                        format!("NightLight: ON ({kelvin}K)")
                    } else {
                        "NightLight: OFF".to_owned()
                    });
                    self.schedule_visible_tiles();
                }
            }
            Action::ToggleMarginAutoCrop => {
                if let Some(tab) = self.active_tab_mut() {
                    tab.color.settings.margin_auto_crop.enabled =
                        !tab.color.settings.margin_auto_crop.enabled;
                    let on = tab.color.settings.margin_auto_crop.enabled;
                    self.announce(format!(
                        "Margin auto-crop: {}",
                        if on { "ON" } else { "OFF" }
                    ));
                    self.schedule_visible_tiles();
                }
            }
            Action::ToggleAltText => {
                let opening = self.active_panel != Some(PanelKind::AltText);
                if opening && let Some(tab) = self.active_tab_mut() {
                    let _ = tab.refresh_alt_text(&cancel);
                }
                self.toggle_panel(PanelKind::AltText, &mut cmds);
            }
            Action::ToggleMediaPanel => self.toggle_panel(PanelKind::Media, &mut cmds),
            Action::Print => {
                cmds.push(PlatformCommand::PrintDocument);
            }
            Action::ReadAloudToggle => {
                if let Some(tab) = self.active_tab_mut() {
                    if tab.read_aloud.sentences().is_empty() {
                        let _ = tab.load_read_aloud_current_page();
                    }
                    let count = tab.read_aloud.sentences().len();
                    self.announce(format!("Read Aloud ready ({count} sentence(s) on page)"));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
            }
            Action::CycleCanvasTool => {
                if let Some(tab) = self.active_tab_mut() {
                    let next = tab.canvas_tools.active_tool.next();
                    tab.canvas_tools.select_tool(next);
                    self.announce(format!("Canvas tool: {}", next.label()));
                    cmds.push(PlatformCommand::SetCursor(next.cursor()));
                    cmds.push(PlatformCommand::RefreshAccessibility);
                }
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
                        && let Some(before_file) = tab.document.pdf_file().cloned()
                        && let Ok((out, committed)) =
                            tab.run_form_interaction(move |interaction, engine| {
                                interaction.pointer_up(engine, page, page_pt)
                            })
                    {
                        widget_effects = out.effects;
                        if out.changed || pdf_files_differ(&before_file, &committed) {
                            let _ = tab.commit_pdf_snapshot("Edit form field", committed, &cancel);
                        }
                    }
                }
                self.schedule_visible_tiles();
                cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                cmds.push(PlatformCommand::RefreshAccessibility);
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
                if !ctrl
                    && !shift
                    && let Some(panel) = self.active_panel
                    && pos.x >= 0.0
                    && pos.x < origin.x
                {
                    let delta = if dy > 0.0 {
                        -3
                    } else if dy < 0.0 {
                        3
                    } else {
                        0
                    };
                    if delta != 0 {
                        return self.scroll_active_panel(delta);
                    }
                    let _ = panel;
                }
                let vp_pt = Point::new(pos.x - origin.x, pos.y - origin.y);
                if let Some(tab) = self.active_tab_mut() {
                    if ctrl {
                        let factor = if dy >= 0.0 { 1.12 } else { 1.0 / 1.12 };
                        tab.viewport.zoom_by_at(factor, vp_pt);
                        let _ = tab.sync_layer_audience();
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
                    let _ = tab.sync_layer_audience();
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

            // 2. Check AcroForm widgets on single-click, honoring live JS enablement.
            let mut widget_handled = false;
            if link_to_follow.is_none()
                && click_count == 1
                && let Some(file) = tab.document.pdf_file().cloned()
                && let Ok(Some(hit)) = rupdf_pdf::interactive::hit_test(&file, page, page_pt)
                && (hit.field_kind.is_some() || hit.kind == Some(AnnotationKind::Widget))
                && let Ok((out, committed)) =
                    tab.run_form_interaction(move |interaction, engine| {
                        interaction.pointer_down(engine, page, page_pt)
                    })
            {
                effects = out.effects;
                if out.changed || pdf_files_differ(&file, &committed) {
                    let _ = tab.commit_pdf_snapshot("Form interaction", committed, &cancel);
                }
                widget_handled = true;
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
            LinkTarget::Attachment { name, destination } => {
                let extracted = self.active_tab().and_then(|tab| {
                    let file = tab.document.pdf_file()?;
                    file.attachments().into_iter().find_map(|(key, spec)| {
                        if key == *name || spec.name == *name {
                            let decoded = spec.data(file)?;
                            let display = if spec.name.is_empty() { key } else { spec.name };
                            Some((display, Arc::<[u8]>::from(decoded.data)))
                        } else {
                            None
                        }
                    })
                });
                if let Some((display_name, bytes)) = extracted {
                    match self.open_bytes(display_name.clone(), bytes, None) {
                        Ok(_) => {
                            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
                            cmds.push(PlatformCommand::RefreshAccessibility);
                            if let Some(dest) = destination {
                                cmds.extend(self.activate_link_target(dest));
                            }
                        }
                        Err(err) => {
                            self.announce(format!(
                                "Cannot open embedded attachment '{display_name}': {err}"
                            ));
                        }
                    }
                } else {
                    self.announce(format!("Embedded attachment not found: {name}"));
                }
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
            let _ = tab.sync_layer_audience_at(tab.viewport.scale());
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
        let mut changed = false;
        if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && let Some(before_file) = tab.document.pdf_file().cloned()
        {
            let page = tab.viewport.current_page();
            if let Ok((out, committed)) = tab.run_form_interaction(move |interaction, engine| {
                interaction.tab(engine, page, direction, TabOrder::PageDefault)
            }) {
                effects = out.effects;
                if out.changed || pdf_files_differ(&before_file, &committed) {
                    let _ = tab.commit_pdf_snapshot("Form edit", committed, &cancel);
                    changed = true;
                }
            }
        }
        if changed {
            self.schedule_visible_tiles();
            cmds.push(PlatformCommand::SetWindowTitle(self.window_title()));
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

    // --- Interactive Panel Editing & Scrolling Actions (VIE-02 / VIE-06) ---

    /// Scrolls the currently open sidebar panel vertically by `delta_rows`.
    pub fn scroll_active_panel(&mut self, delta_rows: isize) -> Vec<PlatformCommand> {
        if let (Some(panel), Some(tab)) = (self.active_panel, self.active_tab_mut()) {
            tab.scroll_panel(panel, delta_rows);
        }
        if self.active_panel == Some(PanelKind::Thumbnails) {
            self.schedule_visible_tiles();
        }
        vec![PlatformCommand::RequestRedraw]
    }

    /// Cycles the active annotation creation tool in [`AnnotationsPanel`].
    pub fn cycle_annotation_tool(&mut self) -> Vec<PlatformCommand> {
        const TOOLS: &[AnnotationKind] = &[
            AnnotationKind::Text,
            AnnotationKind::Highlight,
            AnnotationKind::Underline,
            AnnotationKind::StrikeOut,
            AnnotationKind::Square,
            AnnotationKind::Circle,
            AnnotationKind::Stamp,
            AnnotationKind::FreeText,
            AnnotationKind::Ink,
            AnnotationKind::Redact,
        ];
        if let Some(tab) = self.active_tab_mut() {
            let cur = tab
                .annotations
                .active_tool
                .unwrap_or(tab.annotations.draft.kind);
            let pos = TOOLS.iter().position(|&k| k == cur).unwrap_or(0);
            let next = TOOLS[(pos + 1) % TOOLS.len()];
            tab.annotations.active_tool = Some(next);
            tab.annotations.draft.kind = next;
            self.announce(format!("Annotation tool: {next:?}"));
        }
        vec![
            PlatformCommand::RefreshAccessibility,
            PlatformCommand::RequestRedraw,
        ]
    }

    /// Creates a new annotation on the active page using `kind_override` (or the panel's selected
    /// tool), adopting any active text selection quads/contents when available.
    pub fn create_annotation_on_current_page(
        &mut self,
        kind_override: Option<AnnotationKind>,
    ) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let res = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let page = tab.viewport.current_page();
            if let Some(file) = tab.document.pdf_file().cloned() {
                let mut spec = tab.annotations.draft.clone();
                spec.kind = kind_override
                    .or(tab.annotations.active_tool)
                    .unwrap_or(spec.kind);
                if let Some(sel) = &tab.selection
                    && sel.page == page
                    && !sel.quads.is_empty()
                {
                    let pdf_quads: Vec<Quad> = sel
                        .quads
                        .iter()
                        .map(|q| {
                            let pr = page_rect_to_pdf_rect(&file, page, q.bounds());
                            Quad::from_rect(pr)
                        })
                        .collect();
                    if let Some(first) = pdf_quads.first() {
                        let mut bounds = first.bounds();
                        for q in &pdf_quads[1..] {
                            bounds = bounds.union(q.bounds());
                        }
                        spec.pdf_rect = bounds;
                    }
                    spec.quads = pdf_quads;
                    if spec.contents.is_empty() && !sel.text.is_empty() {
                        spec.contents.clone_from(&sel.text);
                    }
                } else {
                    let count = tab.annotations.page_annotations.len();
                    let shift = (count % 8) as f32 * 18.0;
                    spec.pdf_rect = Rect::new(
                        72.0 + shift,
                        (660.0 - shift).max(72.0),
                        168.0 + shift,
                        (700.0 - shift).max(100.0),
                    );
                    if spec.contents.is_empty() {
                        spec.contents = format!("{:?} {}", spec.kind, count + 1);
                    }
                }
                let kind_label = format!("Add {:?} annotation", spec.kind);
                Some(
                    AnnotationsPanel::create_annotation(&file, page, &spec).and_then(
                        |(updated, _)| {
                            tab.commit_pdf_snapshot(kind_label.clone(), updated, &cancel)?;
                            Ok(kind_label)
                        },
                    ),
                )
            } else {
                None
            }
        } else {
            None
        };

        match res {
            Some(Ok(msg)) => {
                self.announce(msg);
                self.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            Some(Err(err)) => {
                self.announce(format!("Annotation error: {err}"));
                vec![PlatformCommand::RequestRedraw]
            }
            None => Vec::new(),
        }
    }

    /// Selects annotation `list_index` in [`AnnotationsPanel`] and scrolls it into view.
    pub fn select_annotation(&mut self, list_index: usize) -> Vec<PlatformCommand> {
        if let Some(tab) = self.active_tab_mut()
            && let Some(annot) = tab.annotations.page_annotations.get(list_index).cloned()
        {
            tab.annotations.selected = Some(list_index);
            if let Some(file) = tab.document.pdf_file() {
                let page_rect = pdf_rect_to_page_rect(file, annot.page, annot.pdf_rect);
                tab.viewport
                    .scroll_to_page_point(annot.page, Point::new(page_rect.x0, page_rect.y0));
            }
            self.announce(format!("Selected {} annotation", annot.subtype_name));
            self.schedule_visible_tiles();
        }
        vec![
            PlatformCommand::RefreshAccessibility,
            PlatformCommand::RequestRedraw,
        ]
    }

    /// Cycles the opacity of the annotation at `/Annots` index `annot_index` on the active page.
    pub fn cycle_annotation_opacity(&mut self, annot_index: usize) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let res = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let page = tab.viewport.current_page();
            if let Some(file) = tab.document.pdf_file().cloned()
                && let Some(summary) = tab
                    .annotations
                    .page_annotations
                    .iter()
                    .find(|a| a.index == annot_index)
                    .cloned()
            {
                let next_opacity = if summary.opacity > 0.85 {
                    0.6
                } else if summary.opacity > 0.45 {
                    0.35
                } else {
                    1.0
                };
                let spec = AnnotationSpec {
                    kind: summary.kind.unwrap_or(AnnotationKind::Text),
                    pdf_rect: summary.pdf_rect,
                    contents: summary.contents,
                    author: summary.author,
                    opacity: next_opacity,
                    ..tab.annotations.draft.clone()
                };
                Some(
                    AnnotationsPanel::update_annotation(&file, page, annot_index, &spec).and_then(
                        |updated| {
                            tab.commit_pdf_snapshot("Update annotation", updated, &cancel)?;
                            Ok(next_opacity)
                        },
                    ),
                )
            } else {
                None
            }
        } else {
            None
        };
        if let Some(Ok(op)) = res {
            self.announce(format!("Updated annotation opacity to {:.0}%", op * 100.0));
            self.schedule_visible_tiles();
            return vec![
                PlatformCommand::SetWindowTitle(self.window_title()),
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ];
        }
        vec![PlatformCommand::RequestRedraw]
    }

    /// Deletes the annotation at `/Annots` index `annot_index` on the active page.
    pub fn delete_page_annotation(&mut self, annot_index: usize) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let res = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            let page = tab.viewport.current_page();
            tab.document.pdf_file().cloned().map(|file| {
                AnnotationsPanel::remove_annotation(&file, page, annot_index).and_then(|updated| {
                    tab.commit_pdf_snapshot("Delete annotation", updated, &cancel)
                })
            })
        } else {
            None
        };
        match res {
            Some(Ok(())) => {
                self.announce("Deleted annotation");
                self.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            Some(Err(err)) => {
                self.announce(format!("Delete annotation failed: {err}"));
                vec![PlatformCommand::RequestRedraw]
            }
            None => Vec::new(),
        }
    }

    /// Moves PDF page `from` to `to` and commits a new undoable snapshot.
    pub fn move_pdf_page(&mut self, from: usize, to: usize) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let res = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.document.pdf_file().cloned().map(|file| {
                ThumbnailPanel::reorder_pdf_page(&file, from, to).and_then(|updated| {
                    tab.commit_pdf_snapshot(
                        format!("Move page {} to {}", from + 1, to + 1),
                        updated,
                        &cancel,
                    )?;
                    tab.viewport.jump_to_page_immediate(to);
                    tab.on_page_changed(&cancel);
                    Ok(())
                })
            })
        } else {
            None
        };
        match res {
            Some(Ok(())) => {
                self.announce(format!("Moved page {} to {}", from + 1, to + 1));
                self.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            Some(Err(err)) => {
                self.announce(format!("Reorder page failed: {err}"));
                vec![PlatformCommand::RequestRedraw]
            }
            None => Vec::new(),
        }
    }

    /// Deletes PDF `page` (when the document has at least 2 pages) and commits an undoable snapshot.
    pub fn delete_pdf_page(&mut self, page: usize) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let res = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.document.pdf_file().cloned().map(|file| {
                ThumbnailPanel::delete_pdf_page(&file, page).and_then(|updated| {
                    tab.commit_pdf_snapshot(format!("Delete page {}", page + 1), updated, &cancel)?;
                    let clamped = page.min(tab.viewport.page_count().saturating_sub(1));
                    tab.viewport.jump_to_page_immediate(clamped);
                    tab.on_page_changed(&cancel);
                    Ok(())
                })
            })
        } else {
            None
        };
        match res {
            Some(Ok(())) => {
                self.announce(format!("Deleted page {}", page + 1));
                self.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            Some(Err(err)) => {
                self.announce(format!("Delete page failed: {err}"));
                vec![PlatformCommand::RequestRedraw]
            }
            None => Vec::new(),
        }
    }

    /// Selects and interacts with `field_list_idx` in [`FormsPanel`] (toggles checkboxes, cycles
    /// combo/list choices, focuses text widgets for inline editing, or jumps to signature panel).
    pub fn activate_form_field_in_panel(&mut self, field_list_idx: usize) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let mut cmds = Vec::new();
        let mut effects = Vec::new();
        let mut open_sig_panel = false;

        if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && let Some(summary) = tab.forms.fields.get(field_list_idx).cloned()
        {
            tab.forms.selected = Some(field_list_idx);
            if let Some(page) = summary.first_page
                && page != tab.viewport.current_page()
            {
                tab.viewport.jump_to_page_immediate(page);
                tab.on_page_changed(&cancel);
            }

            if summary.kind == Some(FieldKind::Signature) {
                tab.signatures.target_field = Some(summary.full_name.clone());
                open_sig_panel = true;
            } else if !summary.read_only
                && let Some(field_id) = summary.id
                && let Some(file) = tab.document.pdf_file().cloned()
            {
                match summary.kind {
                    Some(FieldKind::CheckBox) => {
                        let (checked, on_value) = Form::new(&file).find_by_id(field_id).map_or(
                            (false, "Yes".to_owned()),
                            |f| {
                                let on = f
                                    .export_values()
                                    .into_iter()
                                    .find(|v| !v.is_empty() && v != "Off")
                                    .unwrap_or_else(|| "Yes".to_owned());
                                (f.is_checked(), on)
                            },
                        );
                        let next_val = if checked {
                            FieldValue::Button("Off".to_owned())
                        } else {
                            FieldValue::Button(on_value)
                        };
                        if tab.js_console.is_enabled()
                            && let Some(Ok((outcome, logs, committed))) =
                                tab.js_console.worker().map(|w| {
                                    w.commit_field_value(
                                        field_id,
                                        next_val.clone(),
                                        WritePolicy::EnforceReadOnly,
                                    )
                                })
                        {
                            tab.js_console.append_logs(logs);
                            effects = outcome.effects;
                            if outcome.accepted {
                                let _ =
                                    tab.commit_pdf_snapshot("Toggle checkbox", committed, &cancel);
                            }
                        } else if let Ok(updated) =
                            FormsPanel::set_field_value_no_js(&file, field_id, &next_val)
                        {
                            let _ = tab.commit_pdf_snapshot("Toggle checkbox", updated, &cancel);
                        }
                    }
                    Some(FieldKind::ComboBox | FieldKind::ListBox)
                        if !summary.options.is_empty() =>
                    {
                        let current_opt = match &summary.value {
                            FieldValue::Text(s) => Some(s.as_str()),
                            FieldValue::Choices(c) => c.first().map(String::as_str),
                            _ => None,
                        };
                        let next_idx = current_opt
                            .and_then(|cur| summary.options.iter().position(|o| o == cur))
                            .map_or(0, |i| (i + 1) % summary.options.len());
                        let chosen = summary.options[next_idx].clone();
                        let next_val = if summary.kind == Some(FieldKind::ListBox) {
                            FieldValue::Choices(vec![chosen])
                        } else {
                            FieldValue::Text(chosen)
                        };
                        if tab.js_console.is_enabled()
                            && let Some(Ok((outcome, logs, committed))) =
                                tab.js_console.worker().map(|w| {
                                    w.commit_field_value(
                                        field_id,
                                        next_val.clone(),
                                        WritePolicy::EnforceReadOnly,
                                    )
                                })
                        {
                            tab.js_console.append_logs(logs);
                            effects = outcome.effects;
                            if outcome.accepted {
                                let _ = tab.commit_pdf_snapshot(
                                    "Select form choice",
                                    committed,
                                    &cancel,
                                );
                            }
                        } else if let Ok(updated) =
                            FormsPanel::set_field_value_no_js(&file, field_id, &next_val)
                        {
                            let _ = tab.commit_pdf_snapshot("Select form choice", updated, &cancel);
                        }
                    }
                    Some(FieldKind::Text) => {
                        let widget_target = Form::new(&file).find_by_id(field_id).and_then(|f| {
                            let w = f.widgets().first()?;
                            Some((w.page()?, w.id()?))
                        });
                        if let Some((w_page, w_id)) = widget_target
                            && let Ok((out, committed)) =
                                tab.run_form_interaction(move |interaction, engine| {
                                    interaction.focus(engine, w_page, w_id)
                                })
                        {
                            effects = out.effects;
                            if out.changed {
                                let _ =
                                    tab.commit_pdf_snapshot("Focus text field", committed, &cancel);
                            }
                        }
                    }
                    Some(FieldKind::PushButton | FieldKind::RadioGroup) => {
                        let widget_center = Form::new(&file).find_by_id(field_id).and_then(|f| {
                            let w = f.widgets().first()?;
                            let page = w.page()?;
                            let pr = pdf_rect_to_page_rect(&file, page, w.rect());
                            Some((
                                page,
                                Point::new((pr.x0 + pr.x1) * 0.5, (pr.y0 + pr.y1) * 0.5),
                            ))
                        });
                        if let Some((w_page, center)) = widget_center
                            && let Ok(((down_out, up_out), committed)) =
                                tab.run_form_interaction(move |interaction, engine| {
                                    let d = interaction.pointer_down(engine, w_page, center)?;
                                    let u = interaction.pointer_up(engine, w_page, center)?;
                                    Ok((d, u))
                                })
                        {
                            effects.extend(down_out.effects);
                            effects.extend(up_out.effects);
                            if down_out.changed || up_out.changed {
                                let _ = tab.commit_pdf_snapshot(
                                    "Activate form button",
                                    committed,
                                    &cancel,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            self.announce(format!("Selected field {}", summary.full_name));
        }

        if open_sig_panel {
            self.active_panel = Some(PanelKind::Signatures);
            self.sync_viewport_sizes();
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

    /// Clears the value of `field_list_idx` in [`FormsPanel`].
    pub fn clear_form_field_in_panel(&mut self, field_list_idx: usize) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && let Some(summary) = tab.forms.fields.get(field_list_idx).cloned()
            && !summary.read_only
            && let Some(field_id) = summary.id
            && let Some(file) = tab.document.pdf_file().cloned()
        {
            let empty = match summary.kind {
                Some(FieldKind::CheckBox | FieldKind::RadioGroup) => {
                    FieldValue::Button("Off".to_owned())
                }
                _ => FieldValue::None,
            };
            if let Ok(updated) = FormsPanel::set_field_value_no_js(&file, field_id, &empty)
                && tab
                    .commit_pdf_snapshot(
                        format!("Clear field {}", summary.full_name),
                        updated,
                        &cancel,
                    )
                    .is_ok()
            {
                self.announce(format!("Cleared field {}", summary.full_name));
                self.schedule_visible_tiles();
                return vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ];
            }
        }
        vec![PlatformCommand::RequestRedraw]
    }

    /// Resets all `AcroForm` fields in the active PDF back to their default values (`/DV`).
    pub fn reset_all_form_fields(&mut self) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let res = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.document.pdf_file().cloned().map(|file| {
                FormsPanel::reset_all_fields(&file).and_then(|updated| {
                    tab.commit_pdf_snapshot("Reset form fields", updated, &cancel)
                })
            })
        } else {
            None
        };
        match res {
            Some(Ok(())) => {
                self.announce("Reset all form fields");
                self.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            Some(Err(err)) => {
                self.announce(format!("Form reset failed: {err}"));
                vec![PlatformCommand::RequestRedraw]
            }
            None => Vec::new(),
        }
    }

    /// Queues a pending redaction area from the current text selection (or a default area on the
    /// active page if no text is selected).
    pub fn mark_redaction_from_selection_or_page(&mut self) -> Vec<PlatformCommand> {
        if let Some(tab) = self.active_tab_mut() {
            let page = tab.viewport.current_page();
            if let Some(sel) = tab.selection.take()
                && !sel.quads.is_empty()
            {
                tab.redaction.mark_quads(sel.page, sel.quads);
            } else {
                let idx = tab.redaction.pending_areas.len() as f32;
                let y = 72.0 + (idx % 10.0) * 32.0;
                tab.redaction
                    .mark_rect(page, Rect::new(72.0, y, 320.0, y + 24.0));
            }
            let total = tab.redaction.pending_areas.len();
            self.announce(format!("Queued redaction area ({total} pending)"));
        }
        vec![
            PlatformCommand::RefreshAccessibility,
            PlatformCommand::RequestRedraw,
        ]
    }

    /// Permanently applies all pending redaction areas and `/Redact` annotations in the active tab.
    pub fn apply_pending_redactions(&mut self) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let res = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            if let (Some(file), Some(pdf_doc)) = (
                tab.document.pdf_file().cloned(),
                tab.document.as_pdf().cloned(),
            ) {
                Some(
                    tab.redaction
                        .apply_redactions(&file, pdf_doc.loader(), &cancel)
                        .and_then(|(updated, report)| {
                            tab.commit_pdf_snapshot("Apply redactions", updated, &cancel)?;
                            Ok(report)
                        }),
                )
            } else {
                None
            }
        } else {
            None
        };
        match res {
            Some(Ok(report)) => {
                self.announce(format!(
                    "Applied redactions ({} glyphs, {} images removed)",
                    report.removed_glyphs,
                    report.blanked_images + report.removed_images
                ));
                self.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            Some(Err(err)) => {
                self.announce(format!("Redaction failed: {err}"));
                vec![PlatformCommand::RequestRedraw]
            }
            None => Vec::new(),
        }
    }

    /// Clears all queued (unapplied) redaction areas in the active tab.
    pub fn clear_pending_redactions(&mut self) -> Vec<PlatformCommand> {
        if let Some(tab) = self.active_tab_mut() {
            tab.redaction.clear_pending();
            self.announce("Cleared pending redaction areas");
        }
        vec![
            PlatformCommand::RefreshAccessibility,
            PlatformCommand::RequestRedraw,
        ]
    }

    /// Requests an OS PKCS#12 file picker to sign the active PDF (optionally targeting
    /// `field_name`).
    pub fn prompt_sign_pdf(&mut self, field_name: Option<String>) -> Vec<PlatformCommand> {
        if let Some(tab) = self.active_tab_mut() {
            tab.signatures.target_field = field_name;
        }
        vec![
            PlatformCommand::PromptPkcs12File,
            PlatformCommand::RequestRedraw,
        ]
    }

    /// Clears the cryptographic signature from `field_name` in the active PDF.
    pub fn clear_signature_by_name(&mut self, field_name: &str) -> Vec<PlatformCommand> {
        let cancel = self.cancel.clone();
        let res = if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.document.pdf_file().cloned().map(|file| {
                tab.signatures
                    .clear_signature_field(&file, field_name)
                    .and_then(|updated| {
                        tab.commit_pdf_snapshot(
                            format!("Clear signature {field_name}"),
                            updated,
                            &cancel,
                        )
                    })
            })
        } else {
            None
        };
        match res {
            Some(Ok(())) => {
                self.announce(format!("Cleared signature '{field_name}'"));
                self.schedule_visible_tiles();
                vec![
                    PlatformCommand::SetWindowTitle(self.window_title()),
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
            Some(Err(err)) => {
                self.announce(format!("Clear signature failed: {err}"));
                vec![PlatformCommand::RequestRedraw]
            }
            None => Vec::new(),
        }
    }

    /// Toggles sandboxed `JavaScript` for the active tab (prompting for explicit consent before
    /// enabling).
    pub fn toggle_javascript_for_active_tab(&mut self) -> Vec<PlatformCommand> {
        let Some(tab) = self.active_tab_mut() else {
            return Vec::new();
        };
        if tab.js_console.is_enabled() {
            tab.js_console.disable();
            self.announce("JavaScript disabled for active document");
            vec![
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        } else if tab.js_console.consent == JsConsentState::DisabledByCli {
            self.announce("JavaScript cannot be enabled because -J was passed");
            vec![PlatformCommand::RequestRedraw]
        } else {
            self.modal = Some(ModalDialog::JsConsentPrompt);
            vec![
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
    }

    /// Executes a print job for the active document tab through `spooler`, respecting
    /// cooperative cancellation (`E-64`).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if no tab is open, `config` is invalid, rendering fails, or the
    /// spooler fails.
    pub fn print_active_tab(
        &self,
        config: &PrintJobConfig,
        spooler: &dyn PrintSpooler,
    ) -> Result<PrintJobSummary, ViewerError> {
        let tab = self
            .active_tab()
            .ok_or_else(|| ViewerError::InvalidState("no active document to print".to_owned()))?;
        execute_print_job(&tab.document, config, spooler, &self.cancel)
    }

    /// Processes a multi-touch contact event through the active tab's [`GestureRecognizer`],
    /// dispatching pinch-zoom, two-finger pan, and horizontal swipe page turns (`E-79`).
    pub fn handle_touch(&mut self, phase: TouchPhase, point: TouchPoint) -> Vec<PlatformCommand> {
        let origin = self.canvas_origin();
        let vp_pt = TouchPoint::new(point.id, point.x - origin.x, point.y - origin.y);
        let events = if let Some(tab) = self.active_tab_mut() {
            tab.gestures.on_touch(phase, vp_pt)
        } else {
            return Vec::new();
        };

        let mut cmds = Vec::new();
        let mut need_tiles = false;
        for ev in events {
            match ev {
                GestureEvent::PinchZoom {
                    scale_factor,
                    focal,
                } => {
                    if let Some(tab) = self.active_tab_mut() {
                        tab.viewport.zoom_by_at(scale_factor, focal);
                        let _ = tab.sync_layer_audience();
                        need_tiles = true;
                    }
                }
                GestureEvent::Pan { dx, dy } => {
                    if let Some(tab) = self.active_tab_mut() {
                        tab.viewport.pan_immediate(-dx, -dy);
                        need_tiles = true;
                    }
                }
                GestureEvent::SwipePage { direction } => {
                    let act = match direction {
                        SwipeDirection::Left => Action::NextPage,
                        SwipeDirection::Right => Action::PrevPage,
                    };
                    cmds.extend(self.handle_action(act, None));
                }
            }
        }
        if need_tiles {
            self.schedule_visible_tiles();
            cmds.push(PlatformCommand::RequestRedraw);
        }
        cmds
    }
}

impl Drop for ViewerApp {
    fn drop(&mut self) {
        self.cancel.cancel();
        for item in &self.pending_http {
            item.cancel.cancel();
        }
        for tok in self.inflight_http_ranges.values() {
            tok.cancel();
        }
    }
}

fn execute_background_http_open(
    tab_id: TabId,
    url: &str,
    source: &Arc<HttpRangeSource>,
    opts: &mut OpenOptions,
    cancel: &CancelToken,
    tx: &mpsc::Sender<HttpWorkerEvent>,
    notify: &dyn Fn(),
) -> Result<Document, ViewerError> {
    source.initialize_with_progress(cancel, |progress| {
        let _ = tx.send(HttpWorkerEvent::OpenProgress { tab_id, progress });
        notify();
    })?;
    cancel.check()?;
    let (bytes, available) = source.snapshot();
    opts.available = available;

    // If the initial chunk triggers MissingData (e.g. non-linearized PDF with trailer at EOF),
    // fetch the missing tail range or stream the remainder while respecting cancellation.
    match Document::from_bytes(bytes, Some(url), opts) {
        Ok(doc) => Ok(doc),
        Err(rupdf::Error::MissingData(range)) => {
            let start = usize::try_from(range.start).unwrap_or(0);
            let end = usize::try_from(range.end).unwrap_or(usize::MAX);
            let progress = source.ensure_range(start..end, cancel)?;
            let _ = tx.send(HttpWorkerEvent::OpenProgress { tab_id, progress });
            notify();
            let (bytes2, avail2) = source.snapshot();
            opts.available = avail2;
            match Document::from_bytes(bytes2, Some(url), opts) {
                Ok(doc) => Ok(doc),
                Err(rupdf::Error::MissingData(_)) => {
                    source.download_remaining_with_progress(cancel, |progress| {
                        let _ = tx.send(HttpWorkerEvent::OpenProgress { tab_id, progress });
                        notify();
                    })?;
                    let (full_bytes, full_avail) = source.snapshot();
                    opts.available = full_avail;
                    Ok(Document::from_bytes(full_bytes, Some(url), opts)?)
                }
                Err(err) => Err(ViewerError::from(err)),
            }
        }
        Err(err) => Err(ViewerError::from(err)),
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

fn pdf_files_differ(a: &PdfFile, b: &PdfFile) -> bool {
    if a.next_number() != b.next_number() || a.trailer() != b.trailer() {
        return true;
    }
    let ids_a = a.object_ids();
    let ids_b = b.object_ids();
    ids_a != ids_b || ids_a.into_iter().any(|id| a.object(id) != b.object(id))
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

    fn make_colored_pdf_bytes(rgb: [f32; 3]) -> Arc<[u8]> {
        let mut edit = Edit::new(&PdfFile::empty());
        let stream_data = format!(
            "{:.2} {:.2} {:.2} rg 0 0 400 600 re f",
            rgb[0], rgb[1], rgb[2]
        );
        let content_id = edit.add(rupdf_pdf::syntax::Stream::new(
            Dict::new(),
            stream_data.into_bytes(),
        ));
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
        page.set("Contents", content_id);
        edit.insert_page(0, page).expect("insert colored page");
        let bytes = rupdf_pdf::syntax::write::write(&edit.commit(), &WriteOptions::default())
            .expect("serialize colored pdf");
        Arc::from(bytes)
    }

    #[test]
    fn vie_01_tiles_rendered_for_tab_a_never_enter_tab_b_after_switching_tabs() {
        use std::time::Duration;

        let mut app = ViewerApp::new(ViewerConfig::default());
        app.resize(800, 600);

        let id_a = app
            .open_bytes("red_a.pdf", make_colored_pdf_bytes([1.0, 0.0, 0.0]), None)
            .expect("open tab A");
        let id_b = app
            .open_bytes("blue_b.pdf", make_colored_pdf_bytes([0.0, 0.0, 1.0]), None)
            .expect("open tab B");
        assert_ne!(id_a, id_b);

        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let worker = AsyncTileWorker::spawn(Some(Arc::new(move || {
            let _ = ready_tx.send(());
        })))
        .expect("spawn tile worker");
        app.attach_tile_worker(worker);

        // Focus Tab A so its red tiles render in the background queue.
        app.select_tab(0);
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("tab A render batch finished");

        // Switch active_tab to Tab B BEFORE tick() drains the completed outputs from Tab A!
        app.select_tab(1);
        assert_eq!(app.active_tab_index(), 1);
        let _ = app.tick(0.016);

        // Tab A must have received its own tiles, and Tab B must NOT hold any Tab A tile!
        assert!(
            app.tabs()[0].cache.tile_count() >= 1,
            "Tab A should receive tiles matching its own tab_id"
        );
        let fp_b = app.tabs()[1].color.settings.cache_fingerprint();
        let gen_b = app.tabs()[1].cache.generation();
        let placed_b = app.tabs()[1].viewport.visible_placements();
        for placed in &placed_b {
            for (key_b, _) in
                visible_tile_specs(placed, &app.tabs()[1].viewport, id_b.0, gen_b, fp_b)
            {
                if let Some(bmp) = app.tabs()[1].cache.peek_tile(key_b) {
                    // Any tile present in Tab B must come from Tab B's blue page, never Tab A's red page.
                    assert!(
                        bmp.pixels[2] > bmp.pixels[0],
                        "Tab B tile corrupted by Tab A pixels: {:?}",
                        &bmp.pixels[..4]
                    );
                }
                let mut foreign_key = key_b;
                foreign_key.tab_id = id_a.0;
                assert!(
                    app.tabs()[1].cache.peek_tile(foreign_key).is_none(),
                    "Tab B cache must never store keys tagged with Tab A's tab_id"
                );
            }
        }

        // Also verify outputs for an already-closed tab are discarded cleanly on tick().
        let _id_c = app
            .open_bytes("green_c.pdf", make_colored_pdf_bytes([0.0, 1.0, 0.0]), None)
            .expect("open tab C");
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("tab C render batch finished");
        assert!(app.force_close_tab(2));
        let count_a_before = app.tabs()[0].cache.tile_count();
        let _ = app.tick(0.016);
        assert_eq!(app.tabs()[0].cache.tile_count(), count_a_before);
    }

    #[test]
    fn vie_03_closing_dirty_tab_or_window_prompts_instead_of_discarding() {
        let mut app = ViewerApp::new(ViewerConfig::default());
        let _id = app
            .open_bytes("editable.pdf", make_pdf_bytes(2), None)
            .expect("open pdf");
        assert!(!app.tabs()[0].is_dirty());

        // Add an annotation so the tab has unsaved edits.
        app.create_annotation_on_current_page(Some(AnnotationKind::Text));
        assert!(app.tabs()[0].is_dirty());

        // Attempting to close via close_tab or Action::CloseTab must NOT drop the tab!
        assert!(!app.close_tab(0));
        assert_eq!(app.tabs().len(), 1);
        assert!(matches!(
            app.modal,
            Some(ModalDialog::ConfirmCloseTab { .. })
        ));

        // Cancelling keeps the tab and its edits intact.
        app.dismiss_modal();
        assert!(app.modal.is_none());
        assert_eq!(app.tabs().len(), 1);
        assert!(app.tabs()[0].is_dirty());

        // Action::Quit with a dirty tab opens ConfirmQuitUnsaved instead of emitting Exit.
        let quit_cmds = app.handle_action(Action::Quit, None);
        assert!(!quit_cmds.iter().any(|c| matches!(c, PlatformCommand::Exit)));
        assert!(matches!(
            app.modal,
            Some(ModalDialog::ConfirmQuitUnsaved { .. })
        ));
        app.dismiss_modal();

        // Save option on an in-memory dirty tab prompts SaveAs and closes once saved to disk.
        let _ = app.handle_action(Action::CloseTab, None);
        assert!(matches!(
            app.modal,
            Some(ModalDialog::ConfirmCloseTab { .. })
        ));
        let save_cmds = app.save_and_confirm_modal();
        assert!(
            save_cmds
                .iter()
                .any(|c| matches!(c, PlatformCommand::PromptSaveAs { .. }))
        );
        assert_eq!(app.tabs().len(), 1);

        let tmp_path =
            std::env::temp_dir().join(format!("rupdf_vie03_saved_{}.pdf", std::process::id()));
        let post_save_cmds = app.save_active_tab_as(&tmp_path).expect("save active tab");
        let _ = fs::remove_file(&tmp_path);
        assert!(!post_save_cmds.is_empty());
        assert_eq!(
            app.tabs().len(),
            0,
            "tab should close automatically after completing deferred Save As"
        );

        // Re-open, edit, request close, and explicitly confirm Discard.
        app.open_bytes("discard_me.pdf", make_pdf_bytes(1), None)
            .expect("open second");
        app.create_annotation_on_current_page(Some(AnnotationKind::Square));
        assert!(!app.close_tab(0));
        app.confirm_modal();
        assert_eq!(app.tabs().len(), 0);
    }

    #[test]
    fn vie_05_open_http_runs_asynchronously_reports_progress_and_cancels() {
        use std::sync::Condvar;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        struct GateTransport {
            payload: Vec<u8>,
            gate: Arc<(Mutex<bool>, Condvar)>,
            saw_cancel: AtomicBool,
        }

        impl HttpTransport for GateTransport {
            fn head(
                &self,
                _url: &str,
                cancel: &CancelToken,
            ) -> Result<crate::http::ProbeInfo, ViewerError> {
                let (lock, cvar) = &*self.gate;
                let mut released = lock.lock().expect("gate lock");
                while !*released {
                    if cancel.is_cancelled() {
                        self.saw_cancel.store(true, Ordering::SeqCst);
                        return Err(ViewerError::Cancelled);
                    }
                    let (next, _) = cvar
                        .wait_timeout(released, Duration::from_millis(10))
                        .expect("gate wait");
                    released = next;
                }
                cancel.check()?;
                Ok(crate::http::ProbeInfo {
                    supports_ranges: false,
                    content_length: Some(self.payload.len()),
                    content_type: Some("application/pdf".to_owned()),
                })
            }

            fn fetch_range(
                &self,
                _url: &str,
                _range: Range<usize>,
                _max_bytes: usize,
                cancel: &CancelToken,
            ) -> Result<crate::http::RangeResponse, ViewerError> {
                cancel.check()?;
                Err(ViewerError::Http("ranges disabled".to_owned()))
            }

            fn download_stream(
                &self,
                _url: &str,
                _max_bytes: usize,
                cancel: &CancelToken,
                on_progress: &mut dyn FnMut(usize, Option<usize>),
            ) -> Result<Vec<u8>, ViewerError> {
                cancel.check()?;
                let mid = self.payload.len() / 2;
                on_progress(mid, Some(self.payload.len()));
                cancel.check()?;
                on_progress(self.payload.len(), Some(self.payload.len()));
                Ok(self.payload.clone())
            }
        }

        let pdf_bytes = make_pdf_bytes(2).to_vec();

        // 1. Verify open_http_with_transport returns immediately while transport is blocked, and
        //    cooperative cancellation prevents opening a cancelled download.
        let gate_cancel = Arc::new((Mutex::new(false), Condvar::new()));
        let transport_cancel = Arc::new(GateTransport {
            payload: pdf_bytes.clone(),
            gate: Arc::clone(&gate_cancel),
            saw_cancel: AtomicBool::new(false),
        });

        let mut app = ViewerApp::new(ViewerConfig::default());
        let start = Instant::now();
        let cancel_tab_id = app
            .open_http_async(
                "http://example.invalid/slow.pdf",
                None,
                HttpConfig::default(),
                transport_cancel.clone(),
            )
            .expect("spawn async http");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "open_http_async must not block the UI thread"
        );
        assert!(app.is_http_loading());
        assert_eq!(app.pending_http_loads().len(), 1);
        assert_eq!(app.tabs().len(), 0);

        // Cancel before releasing the network gate.
        assert!(app.cancel_http_load(cancel_tab_id));
        assert!(!app.is_http_loading());
        let deadline = Instant::now() + Duration::from_secs(3);
        while !transport_cancel.saw_cancel.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(transport_cancel.saw_cancel.load(Ordering::SeqCst));
        let _ = app.tick(0.016);
        assert_eq!(app.tabs().len(), 0);

        // Also verify open_http() itself returns non-blockingly and cancels cleanly.
        let live_id = app
            .open_http("http://127.0.0.1:9/unreachable.pdf", None)
            .expect("open_http returns immediately off UI thread");
        assert!(app.cancel_http_load(live_id));
        let _ = app.tick(0.016);
        assert_eq!(app.tabs().len(), 0);

        // 2. Verify releasing the gate delivers progress + materializes the tab in tick().
        let gate_ok = Arc::new((Mutex::new(false), Condvar::new()));
        let transport_ok = Arc::new(GateTransport {
            payload: pdf_bytes,
            gate: Arc::clone(&gate_ok),
            saw_cancel: AtomicBool::new(false),
        });
        let (done_tx, done_rx) = mpsc::channel::<()>();
        app.attach_http_notifier(Arc::new(move || {
            let _ = done_tx.send(());
        }));
        let ok_tab_id = app
            .open_http_async(
                "http://example.invalid/ready.pdf",
                Some(2),
                HttpConfig::default(),
                transport_ok,
            )
            .expect("spawn second async http");
        assert!(app.is_http_loading());

        {
            let (lock, cvar) = &*gate_ok;
            *lock.lock().expect("lock") = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.tabs().is_empty() && Instant::now() < deadline {
            let _ = done_rx.recv_timeout(Duration::from_millis(25));
            let _ = app.tick(0.016);
        }
        assert!(!app.is_http_loading());
        assert_eq!(app.tabs().len(), 1);
        assert_eq!(app.tabs()[0].id, ok_tab_id);
        assert_eq!(app.tabs()[0].viewport.current_page(), 1);
    }

    #[test]
    fn vie_06_widget_button_click_executes_javascript_when_enabled() {
        use rupdf_pdf::interactive::{Appearances, FormEdit};
        use rupdf_pdf::resource::LoaderOptions;

        let mut edit = Edit::new(&PdfFile::empty());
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
        edit.insert_page(0, page).expect("insert page");

        let mut looks = Appearances::new(LoaderOptions::default());
        let status_id = FormEdit::new(&mut edit)
            .create_field(
                0,
                "status",
                FieldKind::Text,
                Rect::new(40.0, 500.0, 240.0, 530.0),
                &mut looks,
            )
            .expect("create status field");
        FormEdit::new(&mut edit)
            .set_value(
                status_id,
                &FieldValue::Text("idle".to_owned()),
                WritePolicy::EnforceReadOnly,
                &mut looks,
            )
            .expect("set initial status");
        let btn_id = FormEdit::new(&mut edit)
            .create_field(
                0,
                "run_btn",
                FieldKind::PushButton,
                Rect::new(40.0, 380.0, 180.0, 430.0),
                &mut looks,
            )
            .expect("create push button");
        looks.finish(&mut edit).expect("finish appearances");

        let mut js_action = Dict::new();
        js_action.set("Type", Object::name("Action"));
        js_action.set("S", Object::name("JavaScript"));
        js_action.set(
            "JS",
            Object::String(rupdf_pdf::syntax::PdfString::from_text(
                "this.getField('status').value = 'clicked';",
            )),
        );
        let action_ref = edit.add(js_action);
        edit.update_dict(btn_id, |d| {
            d.set("A", action_ref);
        })
        .expect("attach JS action to button");
        let kid_ids: Vec<rupdf_pdf::syntax::ObjRef> = Form::new(edit.file())
            .find_by_id(btn_id)
            .map(|f| f.widgets().iter().filter_map(|w| w.id()).collect())
            .unwrap_or_default();
        for kid in kid_ids {
            let _ = edit.update_dict(kid, |d| {
                d.set("A", action_ref);
            });
        }

        let pdf_bytes = Arc::<[u8]>::from(
            rupdf_pdf::syntax::write::write(&edit.commit(), &WriteOptions::default())
                .expect("write js form pdf"),
        );

        let mut app = ViewerApp::new(ViewerConfig::default());
        app.resize(800, 700);
        app.open_bytes("js_button.pdf", pdf_bytes, None)
            .expect("open js form");

        // Locate the button widget's window coordinates from its stored PDF rect.
        let click_pos = {
            let origin = app.canvas_origin();
            let tab = app.active_tab().expect("active tab");
            let file = tab.document.pdf_file().expect("pdf file");
            let widget_pdf_rect = Form::new(file)
                .find("run_btn")
                .expect("run_btn field")
                .widgets()
                .first()
                .expect("run_btn widget")
                .rect();
            let btn_page_rect = pdf_rect_to_page_rect(file, 0, widget_pdf_rect);
            let page_center = Point::new(
                (btn_page_rect.x0 + btn_page_rect.x1) * 0.5,
                (btn_page_rect.y0 + btn_page_rect.y1) * 0.5,
            );
            let placed = tab.viewport.placements()[0];
            let (sx, sy) = tab.viewport.scroll();
            let canvas_pt = placed.page_to_canvas(page_center);
            Point::new(origin.x + canvas_pt.x - sx, origin.y + canvas_pt.y - sy)
        };

        // 1. While JS is disabled by default, clicking the button must NOT run its script.
        app.handle_canvas_pointer(PointerEvent::Down {
            button: PointerButton::Left,
            pos: click_pos,
            click_count: 1,
        });
        app.handle_canvas_pointer(PointerEvent::Up {
            button: PointerButton::Left,
            pos: click_pos,
        });
        let val_before = Form::new(
            app.active_tab()
                .expect("tab")
                .document
                .pdf_file()
                .expect("pdf"),
        )
        .find("status")
        .expect("status field")
        .value();
        assert_eq!(val_before, FieldValue::Text("idle".to_owned()));

        // 2. Enable JS for the tab and click the button again -> script MUST run!
        app.enable_javascript_for_active_tab();
        assert!(app.active_tab().expect("tab").js_console.is_enabled());
        app.handle_canvas_pointer(PointerEvent::Down {
            button: PointerButton::Left,
            pos: click_pos,
            click_count: 1,
        });
        app.handle_canvas_pointer(PointerEvent::Up {
            button: PointerButton::Left,
            pos: click_pos,
        });
        let val_after = Form::new(
            app.active_tab()
                .expect("tab")
                .document
                .pdf_file()
                .expect("pdf"),
        )
        .find("status")
        .expect("status field")
        .value();
        assert_eq!(val_after, FieldValue::Text("clicked".to_owned()));
    }

    #[test]
    fn wrt_08_tab_zoom_updates_ocg_usage_zoom_visibility_and_bumps_cache_generation() {
        use rupdf_pdf::content::LayerVisibility;
        use rupdf_pdf::syntax::Stream;

        let mut edit = Edit::new(&PdfFile::empty());
        let mut ocg = Dict::new();
        ocg.set("Type", Object::name("OCG"));
        ocg.set(
            "Name",
            Object::String(rupdf_pdf::syntax::PdfString::from_text("DetailZoom")),
        );
        let mut zoom_usage = Dict::new();
        zoom_usage.set("min", 2);
        zoom_usage.set("max", 4);
        let mut usage = Dict::new();
        usage.set("Zoom", zoom_usage);
        ocg.set("Usage", usage);
        let ocg_id = edit.add(ocg);

        let mut d_cfg = Dict::new();
        d_cfg.set("BaseState", Object::name("ON"));
        d_cfg.set("Order", vec![Object::Reference(ocg_id)]);
        let mut oc_props = Dict::new();
        oc_props.set("OCGs", vec![Object::Reference(ocg_id)]);
        oc_props.set("D", d_cfg);
        edit.update_root(|root| {
            root.set("OCProperties", oc_props);
        });

        let mut props = Dict::new();
        props.set("L1", ocg_id);
        let mut res = Dict::new();
        res.set("Properties", props);
        let content = edit.add(Stream::new(
            Dict::new(),
            b"/OC /L1 BDC 10 10 50 50 re f EMC".as_slice(),
        ));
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
        page.set("Resources", res);
        page.set("Contents", content);
        edit.insert_page(0, page).expect("insert page");

        let pdf_bytes = Arc::<[u8]>::from(
            rupdf_pdf::syntax::write::write(&edit.commit(), &WriteOptions::default())
                .expect("write ocg zoom pdf"),
        );

        let mut app = ViewerApp::new(ViewerConfig::default());
        app.resize(800, 600);
        app.open_bytes("ocg_zoom.pdf", pdf_bytes, None)
            .expect("open ocg zoom pdf");

        // Initial zoom is 72 DPI (1.0x), below `/Zoom /min 2` -> DetailZoom row is Hidden.
        let gen_before = app.active_tab().expect("tab").cache.generation();
        assert_eq!(
            app.active_tab().expect("tab").layers.rows()[0].visibility,
            Some(LayerVisibility::Hidden)
        );

        // Zoom to 180 DPI (2.5x, inside `[2, 4)`) -> DetailZoom becomes Shown and cache generation bumps.
        app.handle_action(Action::ZoomToPrefixOrReset, Some(180));
        let tab = app.active_tab().expect("tab");
        assert_eq!(
            tab.layers.rows()[0].visibility,
            Some(LayerVisibility::Shown)
        );
        assert!(tab.cache.generation() > gen_before);
    }
}
