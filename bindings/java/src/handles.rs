//! Type-safe opaque handle registry bridging Java `long` handles to Rust `Arc`-backed state.
//!
//! Storing native objects in a synchronized [`HandleTable`] indexed by monotonically increasing
//! non-zero `i64` identifiers avoids raw pointer casts across JNI, prevents double-free and
//! use-after-free bugs when Java `close()`/`destroy()` is invoked repeatedly or concurrently,
//! and guarantees type safety when a caller passes an unexpected handle ID.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use rupdf::{Document, DocumentWriter, Page, SharedBuffer};
use rupdf_color::{ColorSpace, DefaultColorSpaces, Separations};
use rupdf_core::archive::{Archive, ArchiveError, MemoryArchive, MultiArchive};
use rupdf_core::{CancelToken, Path};
use rupdf_display::{
    BoundsDevice, Device, DisplayList, DisplayListBuilder, Image, OutlineItem, Shading,
    StrokeStyle, Text,
};
use rupdf_font::Font;
use rupdf_ocr::OcrEngine;
use rupdf_pdf::protect::{KeySigner, VerifyOptions};
use rupdf_pdf::syntax::{File as PdfFile, Graft, ObjRef, Object as PdfObject};
use rupdf_reflow::html::{Dom, DomError, NodeId as DomNodeId, Story};
use rupdf_render::{Bitmap, Pixmap, RasterDevice};
use rupdf_stext::TextPage;

use crate::error::{BindingResult, JniBindingError};

/// Cooperative cancellation token and progress counters backing `Cookie` and `CancelToken`.
#[derive(Debug, Default)]
pub struct CookieState {
    /// Cooperative cancellation token shared with `RuPDF` tasks.
    pub token: CancelToken,
    /// Whether an operation finished with incomplete results.
    pub incomplete: AtomicBool,
    /// Current progress counter.
    pub progress: AtomicI32,
    /// Total expected progress steps (`0` or `-1` when unknown).
    pub progress_max: AtomicI32,
    /// Non-fatal error count accumulated during the operation.
    pub errors: AtomicI32,
}

impl CookieState {
    /// Creates a fresh uncancelled [`CookieState`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            token: CancelToken::new(),
            incomplete: AtomicBool::new(false),
            progress: AtomicI32::new(0),
            progress_max: AtomicI32::new(0),
            errors: AtomicI32::new(0),
        }
    }
}

/// Bidirectional graft session supporting both `src.newPDFGraftMap()` and `dst.newGraftMap()`.
#[derive(Debug, Default)]
pub struct GraftSession {
    /// Owning document handle on which the graft map was created.
    pub owner_doc: i64,
    /// Deduplicating [`Graft`] maps keyed by `(src_doc_handle, dst_doc_handle)`.
    pub maps: HashMap<(i64, i64), Graft>,
}

impl GraftSession {
    /// Creates a new graft session bound to `owner_doc`.
    #[must_use]
    pub fn new(owner_doc: i64) -> Self {
        Self {
            owner_doc,
            maps: HashMap::new(),
        }
    }

    /// Returns a mutable reference to the [`Graft`] for `(src_doc, dst_doc)`.
    pub fn get_or_create<'a>(
        &'a mut self,
        src_doc: i64,
        src_file: &PdfFile,
        dst_doc: i64,
    ) -> &'a mut Graft {
        self.maps
            .entry((src_doc, dst_doc))
            .or_insert_with(|| Graft::new(src_file))
    }
}

/// Editable [`Dom`] paired with a stable `i32 -> NodeId` table and attribute name registry.
#[derive(Debug, Clone)]
pub struct DomSession {
    /// Underlying editable DOM tree.
    pub dom: Dom,
    /// Registered `NodeId` slots indexed by Java `int` node identifier (`0` = document node).
    pub nodes: Vec<DomNodeId>,
    /// Reverse lookup from `NodeId` to Java `int` identifier.
    pub index_of: HashMap<DomNodeId, i32>,
    /// Known attribute names per node (used during XML/HTML serialization).
    pub attr_names: HashMap<DomNodeId, Vec<String>>,
    /// Preserved mixed-case element tag names for XML nodes (since `Dom` lowercases HTML tag names).
    pub original_tags: HashMap<DomNodeId, String>,
}

impl DomSession {
    /// Wraps an existing [`Dom`], pre-registering all reachable nodes.
    #[must_use]
    pub fn from_dom(dom: Dom, candidate_attrs: &[String]) -> Self {
        let mut session = Self {
            dom,
            nodes: Vec::new(),
            index_of: HashMap::new(),
            attr_names: HashMap::new(),
            original_tags: HashMap::new(),
        };
        let doc_root = session.dom.root();
        let _ = session.intern(doc_root);
        let all: Vec<DomNodeId> = session.dom.descendants(doc_root).collect();
        for nid in all {
            let _ = session.intern(nid);
            if session.dom.name(nid).is_some() {
                let mut found = Vec::new();
                for attr in candidate_attrs {
                    if session.dom.attribute(nid, attr).is_some() && !found.contains(attr) {
                        found.push(attr.clone());
                    }
                }
                if !found.is_empty() {
                    session.attr_names.insert(nid, found);
                }
            }
        }
        session
    }

    /// Interns `node` and returns its non-negative Java `i32` node ID.
    pub fn intern(&mut self, node: DomNodeId) -> i32 {
        if let Some(&existing) = self.index_of.get(&node) {
            return existing;
        }
        let id = i32::try_from(self.nodes.len()).unwrap_or(i32::MAX);
        self.nodes.push(node);
        self.index_of.insert(node, id);
        id
    }

    /// Resolves a Java `i32` node ID back to its [`DomNodeId`].
    ///
    /// # Errors
    ///
    /// Returns [`DomError::UnknownNode`] if `id` is negative or out of range.
    pub fn resolve(&self, id: i32) -> Result<DomNodeId, DomError> {
        let idx = usize::try_from(id).map_err(|_| DomError::UnknownNode)?;
        self.nodes.get(idx).copied().ok_or(DomError::UnknownNode)
    }

    /// Records that `node` has an attribute named `name`.
    pub fn record_attr(&mut self, node: DomNodeId, name: &str) {
        let list = self.attr_names.entry(node).or_default();
        if !list.iter().any(|existing| existing == name) {
            list.push(name.to_owned());
        }
    }

    /// Removes `name` from the recorded attribute list of `node`.
    pub fn forget_attr(&mut self, node: DomNodeId, name: &str) {
        if let Some(list) = self.attr_names.get_mut(&node) {
            list.retain(|existing| existing != name);
        }
    }
}

struct SharedTreeArchive(Arc<Mutex<MemoryArchive>>);

impl Archive for SharedTreeArchive {
    fn names(&self) -> Vec<String> {
        self.0.lock().expect("tree archive lock poisoned").names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        self.0
            .lock()
            .expect("tree archive lock poisoned")
            .read(name, limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.0
            .lock()
            .expect("tree archive lock poisoned")
            .contains(name)
    }
}

struct SharedMultiArchive(Arc<Mutex<MultiArchive>>);

impl Archive for SharedMultiArchive {
    fn names(&self) -> Vec<String> {
        self.0.lock().expect("multi archive lock poisoned").names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        self.0
            .lock()
            .expect("multi archive lock poisoned")
            .read(name, limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.0
            .lock()
            .expect("multi archive lock poisoned")
            .contains(name)
    }
}

/// Adapter allowing an `Arc<dyn Archive>` to be mounted inside [`MultiArchive`].
pub(crate) struct ArcArchiveAdapter(pub(crate) Arc<dyn Archive>);

impl Archive for ArcArchiveAdapter {
    fn names(&self) -> Vec<String> {
        self.0.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        self.0.read(name, limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }
}

/// Snapshot-based undo/redo history for mutable PDF sessions.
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

    /// Pushes a new named snapshot, discarding any redo branch ahead of the cursor.
    pub fn push(&mut self, name: impl Into<String>, file: PdfFile) {
        self.steps.truncate(self.position + 1);
        self.steps.push((name.into(), file));
        self.position += 1;
        if self.saved_position > self.position {
            self.saved_position = usize::MAX;
        }
    }

    /// Replaces the current snapshot in-place without creating a new undo step or discarding redo steps.
    pub fn replace_current(&mut self, file: PdfFile) {
        if let Some(slot) = self.steps.get_mut(self.position) {
            slot.1 = file;
        }
        if self.saved_position == self.position {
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

    /// Returns the name of the operation that [`Self::undo`] would revert.
    #[must_use]
    pub fn undo_name(&self) -> Option<&str> {
        (self.position > 0).then(|| self.steps[self.position].0.as_str())
    }

    /// Returns the name of the operation that [`Self::redo`] would replay.
    #[must_use]
    pub fn redo_name(&self) -> Option<&str> {
        self.steps
            .get(self.position + 1)
            .map(|(name, _)| name.as_str())
    }

    /// Moves one step back and returns the resulting snapshot.
    pub fn undo(&mut self) -> Option<&PdfFile> {
        self.position = self.position.checked_sub(1)?;
        Some(self.current())
    }

    /// Moves one step forward and returns the resulting snapshot.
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

    /// Returns `true` if there are unsaved changes relative to the last save point.
    #[must_use]
    pub fn has_unsaved_changes(&self) -> bool {
        self.position != self.saved_position || self.current().is_changed()
    }

    /// Returns the number of undo steps available.
    #[must_use]
    pub const fn undo_steps(&self) -> usize {
        self.position
    }

    /// Returns the number of redo steps available.
    #[must_use]
    pub fn redo_steps(&self) -> usize {
        self.steps.len().saturating_sub(self.position + 1)
    }
}

/// Mutable document session that holds both a read-mostly [`Document`] snapshot and optional PDF
/// edit history for undo/redo, annotation editing, signing, and saving.
#[derive(Debug)]
pub struct DocumentSession {
    /// Current document snapshot (PDF or non-PDF).
    pub document: Document,
    /// Snapshot history when this document is an unlocked PDF.
    pub history: Option<PdfSnapshotHistory>,
    /// Optional open named edit batch label (`beginOperation` / `endOperation`).
    pub pending_operation: Option<String>,
    /// Whether the currently open operation is implicit (`beginImplicitOperation`).
    pub implicit_operation: bool,
    /// Whether undo/redo journaling is active on this document.
    pub journal_enabled: bool,
    /// Whether `JavaScript` execution has been enabled on this document.
    pub js_enabled: bool,
}

impl DocumentSession {
    /// Creates a session wrapping an opened [`Document`].
    #[must_use]
    pub fn new(document: Document) -> Self {
        let history = document.pdf_file().cloned().map(PdfSnapshotHistory::new);
        Self {
            document,
            history,
            pending_operation: None,
            implicit_operation: false,
            journal_enabled: true,
            js_enabled: false,
        }
    }

    /// Commits a new PDF [`PdfFile`] snapshot into both `history` and `document`.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError`] if this session is not backed by a PDF document.
    pub fn push_pdf_file(&mut self, file: PdfFile, operation_name: &str) -> BindingResult<()> {
        let label = self
            .pending_operation
            .as_deref()
            .unwrap_or(operation_name)
            .to_owned();
        if self.journal_enabled {
            if let Some(history) = &mut self.history {
                if self.implicit_operation {
                    history.replace_current(file.clone());
                } else {
                    history.push(label, file.clone());
                }
            } else {
                self.history = Some(PdfSnapshotHistory::new(file.clone()));
            }
        } else if let Some(history) = &mut self.history {
            history.replace_current(file.clone());
        }
        self.document = self.document.with_pdf_file(file)?;
        Ok(())
    }

    /// Synchronizes `document` with the current snapshot in `history` after undo or redo.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError`] if this session is not a PDF.
    pub fn sync_from_history(&mut self) -> BindingResult<()> {
        if let Some(history) = &self.history {
            let current = history.current().clone();
            self.document = self.document.with_pdf_file(current)?;
        }
        Ok(())
    }
}

/// Wrapper around an active streaming [`DocumentWriter`] and optional in-memory output buffer.
pub struct WriterSession {
    /// Active writer (taken on `finish`).
    pub writer: Option<Box<dyn DocumentWriter>>,
    /// In-memory output buffer when created without a filesystem path.
    pub memory: Option<SharedBuffer>,
    /// Currently open page device handle created by `beginPage`, if any.
    pub open_page_device: Option<i64>,
}

impl std::fmt::Debug for WriterSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriterSession")
            .field("active", &self.writer.is_some())
            .field("in_memory", &self.memory.is_some())
            .field("open_page_device", &self.open_page_device)
            .finish()
    }
}

/// Polymorphic native [`Device`] backing `DrawDevice`, `DisplayListDevice`, `BBoxDevice`, and
/// `DocumentWriter` page devices.
pub enum NativeDeviceKind {
    /// Rasterizes events into an owned [`Pixmap`], optionally copying back to a target handle.
    Draw {
        /// Active raster device.
        device: Option<RasterDevice>,
        /// Optional pixmap handle to update on `finish()`.
        target_pixmap: Option<i64>,
    },
    /// Records events into a [`DisplayListBuilder`] and produces a [`DisplayList`] on `finish()`.
    DisplayList {
        /// Active builder.
        builder: Option<DisplayListBuilder>,
        /// Target display list handle slot populated when finished.
        finished: Option<Arc<DisplayList>>,
    },
    /// Measures bounding box of all painted events.
    Bounds(BoundsDevice),
    /// Buffers events for an open page of a [`WriterSession`] and flushes on `endPage` / `close`.
    WriterPage {
        /// Parent [`WriterSession`] handle.
        writer_handle: i64,
        /// Builder accumulating all events drawn to this writer page.
        builder: Option<DisplayListBuilder>,
    },
}

impl std::fmt::Debug for NativeDeviceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Draw { target_pixmap, .. } => f
                .debug_struct("NativeDeviceKind::Draw")
                .field("target_pixmap", target_pixmap)
                .finish(),
            Self::DisplayList { .. } => f.write_str("NativeDeviceKind::DisplayList"),
            Self::Bounds(bounds) => f
                .debug_tuple("NativeDeviceKind::Bounds")
                .field(bounds)
                .finish(),
            Self::WriterPage { writer_handle, .. } => f
                .debug_struct("NativeDeviceKind::WriterPage")
                .field("writer_handle", writer_handle)
                .finish(),
        }
    }
}

impl NativeDeviceKind {
    /// Sends one [`rupdf_display::Event`] to the underlying native device.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError`] if the device is closed or rejects the event.
    pub fn send_event(&mut self, event: &rupdf_display::Event) -> BindingResult<()> {
        match self {
            Self::Draw { device, .. } => {
                let dev = device.as_mut().ok_or_else(|| {
                    JniBindingError::InvalidArgument("DrawDevice already closed".into())
                })?;
                dev.event(event)?;
                Ok(())
            }
            Self::DisplayList { builder, .. } | Self::WriterPage { builder, .. } => {
                let b = builder.as_mut().ok_or_else(|| {
                    JniBindingError::InvalidArgument("recording device already closed".into())
                })?;
                b.push(event.clone());
                Ok(())
            }
            Self::Bounds(bounds) => {
                bounds.event(event)?;
                Ok(())
            }
        }
    }
}

/// Cursor over a mutable outline tree that can be written back to a PDF document.
#[derive(Debug, Clone)]
pub struct OutlineCursor {
    /// Root outline items.
    pub roots: Vec<OutlineItem>,
    /// Path of indices from `roots` to the current item.
    pub path: Vec<usize>,
    /// Optional owning PDF document handle for write-back.
    pub document_handle: Option<i64>,
}

impl OutlineCursor {
    /// Creates a cursor positioned at the first root item, if any.
    #[must_use]
    pub fn new(roots: Vec<OutlineItem>, document_handle: Option<i64>) -> Self {
        let path = if roots.is_empty() {
            Vec::new()
        } else {
            vec![0]
        };
        Self {
            roots,
            path,
            document_handle,
        }
    }

    /// Returns the item currently pointed to, or `None` if empty/out of bounds.
    #[must_use]
    pub fn current(&self) -> Option<&OutlineItem> {
        let mut slice = self.roots.as_slice();
        let mut item: Option<&OutlineItem> = None;
        for &idx in &self.path {
            item = slice.get(idx);
            slice = item?.children.as_slice();
        }
        item
    }

    /// Returns a mutable reference to the sibling vector containing the current item and its index.
    pub fn current_siblings_mut(&mut self) -> Option<(&mut Vec<OutlineItem>, usize)> {
        let (&last, parents) = self.path.split_last()?;
        let mut list = &mut self.roots;
        for &idx in parents {
            list = &mut list.get_mut(idx)?.children;
        }
        Some((list, last))
    }
}

/// PDF object wrapper holding a value plus an optional indirect reference and owning document.
#[derive(Debug, Clone)]
pub struct PdfObjectHandle {
    /// Owning PDF document handle, if attached to a document.
    pub doc_handle: Option<i64>,
    /// Indirect object reference if indirect.
    pub obj_ref: Option<ObjRef>,
    /// Direct or cached PDF object value.
    pub object: PdfObject,
}

/// PDF annotation or form widget reference within a PDF document.
#[derive(Debug, Clone)]
pub struct PdfAnnotationHandle {
    /// Owning PDF document handle.
    pub doc_handle: i64,
    /// 0-based page index containing this annotation.
    pub page_index: usize,
    /// 0-based annotation index on the page.
    pub annot_index: usize,
    /// Indirect object reference, if indirect.
    pub obj_ref: Option<ObjRef>,
}

/// All native object kinds stored in [`HandleTable`].
pub enum HandleEntry {
    /// Opened document + optional PDF history.
    Document(Arc<Mutex<DocumentSession>>),
    /// Page handle + owning document handle.
    Page {
        /// Page instance.
        page: Arc<Page>,
        /// Owning document handle (used by `PDFPage` edits).
        doc_handle: i64,
    },
    /// Recorded immutable display list.
    DisplayList(Arc<DisplayList>),
    /// Raster pixel image (mutable for clear/tint/gamma/invert).
    Pixmap(Arc<Mutex<Pixmap>>),
    /// One-bit halftoned bitmap.
    Bitmap(Arc<Bitmap>),
    /// Color space descriptor.
    ColorSpace(Arc<ColorSpace>),
    /// Default page color space overrides.
    DefaultColorSpaces(Arc<DefaultColorSpaces>),
    /// Spot color separation list.
    Separations(Arc<Mutex<Separations>>),
    /// Loaded font face.
    Font(Arc<Font>),
    /// Encoded/decoded image object.
    Image(Arc<Image>),
    /// Smooth shading descriptor.
    Shade(Arc<Shading>),
    /// Vector path.
    Path(Arc<Mutex<Path>>),
    /// Path stroke style.
    StrokeState(Arc<StrokeStyle>),
    /// Positioned text runs.
    Text(Arc<Mutex<Text>>),
    /// Extracted structured text page.
    StructuredText(Arc<TextPage>),
    /// Cooperative cancellation token (`Cookie` / `CancelToken`).
    CancelToken(Arc<CookieState>),
    /// Native byte buffer.
    Buffer(Arc<Mutex<Vec<u8>>>),
    /// Read-only archive container.
    Archive(Arc<dyn Archive>),
    /// Mutable in-memory tree archive.
    TreeArchive(Arc<Mutex<MemoryArchive>>),
    /// Multi-mount composite archive.
    MultiArchive(Arc<Mutex<MultiArchive>>),
    /// Editable XML/HTML `DOM` tree.
    Dom(Arc<Mutex<DomSession>>),
    /// Streaming document writer.
    DocumentWriter(Arc<Mutex<WriterSession>>),
    /// Native drawing device (`DrawDevice`, `DisplayListDevice`, `BBoxDevice`, `WriterPage`).
    Device(Arc<Mutex<NativeDeviceKind>>),
    /// Outline cursor.
    OutlineIterator(Arc<Mutex<OutlineCursor>>),
    /// HTML reflowable `Story`.
    Story(Arc<Mutex<Story>>),
    /// PDF syntax object handle.
    PdfObject(Arc<Mutex<PdfObjectHandle>>),
    /// PDF annotation or widget handle.
    PdfAnnotation(Arc<Mutex<PdfAnnotationHandle>>),
    /// PDF graft map for cross-document copying.
    PdfGraftMap(Arc<Mutex<GraftSession>>),
    /// PKCS#7 / PAdES digital signer.
    Pkcs7Signer(Arc<KeySigner>),
    /// PKCS#7 / PAdES signature verifier configuration.
    Pkcs7Verifier(Arc<Mutex<VerifyOptions>>),
    /// OCR recognition engine.
    OcrEngine(Arc<dyn OcrEngine>),
}

/// Thread-safe handle registry mapping non-zero Java `long` identifiers to [`HandleEntry`] values.
pub struct HandleTable {
    next_id: AtomicI64,
    entries: RwLock<HashMap<i64, HandleEntry>>,
}

impl Default for HandleTable {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for HandleTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self.entries.read().map(|guard| guard.len()).unwrap_or(0);
        f.debug_struct("HandleTable")
            .field("active_handles", &len)
            .finish()
    }
}

impl HandleTable {
    /// Creates an empty handle table starting IDs at `1`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: AtomicI64::new(1),
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Inserts `entry` and returns its unique positive handle ID.
    pub fn insert(&self, entry: HandleEntry) -> i64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut map = self
            .entries
            .write()
            .expect("handle table write lock poisoned");
        map.insert(id, entry);
        id
    }

    /// Removes `handle` from the table, releasing its reference count.
    ///
    /// Returns `true` if the handle existed and was released, or `false` if already closed/zero.
    pub fn release(&self, handle: i64) -> bool {
        if handle <= 0 {
            return false;
        }
        let mut map = self
            .entries
            .write()
            .expect("handle table write lock poisoned");
        map.remove(&handle).is_some()
    }

    /// Returns the number of live native handles currently stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .read()
            .expect("handle table read lock poisoned")
            .len()
    }

    /// Returns `true` when no native handles are live.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Looks up a [`DocumentSession`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn document(&self, handle: i64) -> BindingResult<Arc<Mutex<DocumentSession>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Document(doc)) => Ok(Arc::clone(doc)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Document",
                handle,
            }),
        }
    }

    /// Looks up a [`Page`] handle and its owning document handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn page(&self, handle: i64) -> BindingResult<(Arc<Page>, i64)> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Page { page, doc_handle }) => Ok((Arc::clone(page), *doc_handle)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Page",
                handle,
            }),
        }
    }

    /// Looks up a [`DisplayList`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn display_list(&self, handle: i64) -> BindingResult<Arc<DisplayList>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::DisplayList(list)) => Ok(Arc::clone(list)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "DisplayList",
                handle,
            }),
        }
    }

    /// Looks up a [`Pixmap`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn pixmap(&self, handle: i64) -> BindingResult<Arc<Mutex<Pixmap>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Pixmap(pix)) => Ok(Arc::clone(pix)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Pixmap",
                handle,
            }),
        }
    }

    /// Looks up a [`Bitmap`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn bitmap(&self, handle: i64) -> BindingResult<Arc<Bitmap>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Bitmap(bmp)) => Ok(Arc::clone(bmp)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Bitmap",
                handle,
            }),
        }
    }

    /// Looks up a [`ColorSpace`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn color_space(&self, handle: i64) -> BindingResult<Arc<ColorSpace>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::ColorSpace(cs)) => Ok(Arc::clone(cs)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "ColorSpace",
                handle,
            }),
        }
    }

    /// Looks up a [`DefaultColorSpaces`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn default_color_spaces(&self, handle: i64) -> BindingResult<Arc<DefaultColorSpaces>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::DefaultColorSpaces(dcs)) => Ok(Arc::clone(dcs)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "DefaultColorSpaces",
                handle,
            }),
        }
    }

    /// Looks up a [`Separations`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn separations(&self, handle: i64) -> BindingResult<Arc<Mutex<Separations>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Separations(seps)) => Ok(Arc::clone(seps)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Separations",
                handle,
            }),
        }
    }

    /// Looks up a [`Font`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn font(&self, handle: i64) -> BindingResult<Arc<Font>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Font(font)) => Ok(Arc::clone(font)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Font",
                handle,
            }),
        }
    }

    /// Looks up an [`Image`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn image(&self, handle: i64) -> BindingResult<Arc<Image>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Image(img)) => Ok(Arc::clone(img)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Image",
                handle,
            }),
        }
    }

    /// Looks up a [`Shading`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn shade(&self, handle: i64) -> BindingResult<Arc<Shading>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Shade(shade)) => Ok(Arc::clone(shade)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Shade",
                handle,
            }),
        }
    }

    /// Looks up a [`Path`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn path(&self, handle: i64) -> BindingResult<Arc<Mutex<Path>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Path(path)) => Ok(Arc::clone(path)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Path",
                handle,
            }),
        }
    }

    /// Looks up a [`StrokeStyle`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn stroke_state(&self, handle: i64) -> BindingResult<Arc<StrokeStyle>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::StrokeState(style)) => Ok(Arc::clone(style)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "StrokeState",
                handle,
            }),
        }
    }

    /// Looks up a [`Text`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn text(&self, handle: i64) -> BindingResult<Arc<Mutex<Text>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Text(text)) => Ok(Arc::clone(text)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Text",
                handle,
            }),
        }
    }

    /// Looks up a [`TextPage`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn stext(&self, handle: i64) -> BindingResult<Arc<TextPage>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::StructuredText(page)) => Ok(Arc::clone(page)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "StructuredText",
                handle,
            }),
        }
    }

    /// Looks up a [`CancelToken`] handle, or returns a fresh default token when `handle == 0`.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if non-zero and invalid.
    pub fn cancel_token_or_default(&self, handle: i64) -> BindingResult<CancelToken> {
        if handle == 0 {
            return Ok(CancelToken::new());
        }
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::CancelToken(state)) => Ok(state.token.clone()),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "CancelToken",
                handle,
            }),
        }
    }

    /// Looks up a [`CookieState`] handle strictly.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn cookie(&self, handle: i64) -> BindingResult<Arc<CookieState>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::CancelToken(state)) => Ok(Arc::clone(state)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "CancelToken",
                handle,
            }),
        }
    }

    /// Looks up a [`CancelToken`] handle strictly.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn cancel_token(&self, handle: i64) -> BindingResult<CancelToken> {
        Ok(self.cookie(handle)?.token.clone())
    }

    /// Looks up a byte [`Buffer`](HandleEntry::Buffer) handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn buffer(&self, handle: i64) -> BindingResult<Arc<Mutex<Vec<u8>>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Buffer(buf)) => Ok(Arc::clone(buf)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Buffer",
                handle,
            }),
        }
    }

    /// Looks up an [`Archive`] (including [`TreeArchive`](HandleEntry::TreeArchive) and
    /// [`MultiArchive`](HandleEntry::MultiArchive)).
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn archive(&self, handle: i64) -> BindingResult<Arc<dyn Archive>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Archive(arch)) => Ok(Arc::clone(arch)),
            Some(HandleEntry::TreeArchive(tree)) => {
                Ok(Arc::new(SharedTreeArchive(Arc::clone(tree))))
            }
            Some(HandleEntry::MultiArchive(multi)) => {
                Ok(Arc::new(SharedMultiArchive(Arc::clone(multi))))
            }
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Archive",
                handle,
            }),
        }
    }

    /// Looks up a mutable [`MultiArchive`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn multi_archive(&self, handle: i64) -> BindingResult<Arc<Mutex<MultiArchive>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::MultiArchive(multi)) => Ok(Arc::clone(multi)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "MultiArchive",
                handle,
            }),
        }
    }

    /// Looks up an editable [`DomSession`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn dom(&self, handle: i64) -> BindingResult<Arc<Mutex<DomSession>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Dom(dom)) => Ok(Arc::clone(dom)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "DOM",
                handle,
            }),
        }
    }

    /// Looks up a mutable [`MemoryArchive`] (`TreeArchive`) handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn tree_archive(&self, handle: i64) -> BindingResult<Arc<Mutex<MemoryArchive>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::TreeArchive(tree)) => Ok(Arc::clone(tree)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "TreeArchive",
                handle,
            }),
        }
    }

    /// Looks up a [`WriterSession`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn writer(&self, handle: i64) -> BindingResult<Arc<Mutex<WriterSession>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::DocumentWriter(w)) => Ok(Arc::clone(w)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "DocumentWriter",
                handle,
            }),
        }
    }

    /// Looks up a [`NativeDeviceKind`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn device(&self, handle: i64) -> BindingResult<Arc<Mutex<NativeDeviceKind>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Device(dev)) => Ok(Arc::clone(dev)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Device",
                handle,
            }),
        }
    }

    /// Looks up an [`OutlineCursor`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn outline_cursor(&self, handle: i64) -> BindingResult<Arc<Mutex<OutlineCursor>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::OutlineIterator(cur)) => Ok(Arc::clone(cur)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "OutlineIterator",
                handle,
            }),
        }
    }

    /// Looks up a [`Story`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn story(&self, handle: i64) -> BindingResult<Arc<Mutex<Story>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Story(story)) => Ok(Arc::clone(story)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "Story",
                handle,
            }),
        }
    }

    /// Looks up a [`PdfObjectHandle`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn pdf_object(&self, handle: i64) -> BindingResult<Arc<Mutex<PdfObjectHandle>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::PdfObject(obj)) => Ok(Arc::clone(obj)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "PDFObject",
                handle,
            }),
        }
    }

    /// Looks up a [`PdfAnnotationHandle`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn pdf_annotation(&self, handle: i64) -> BindingResult<Arc<Mutex<PdfAnnotationHandle>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::PdfAnnotation(annot)) => Ok(Arc::clone(annot)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "PDFAnnotation",
                handle,
            }),
        }
    }

    /// Looks up a [`GraftSession`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn graft_map(&self, handle: i64) -> BindingResult<Arc<Mutex<GraftSession>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::PdfGraftMap(graft)) => Ok(Arc::clone(graft)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "PDFGraftMap",
                handle,
            }),
        }
    }

    /// Looks up a [`KeySigner`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn pkcs7_signer(&self, handle: i64) -> BindingResult<Arc<KeySigner>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Pkcs7Signer(signer)) => Ok(Arc::clone(signer)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "PKCS7Signer",
                handle,
            }),
        }
    }

    /// Looks up a [`VerifyOptions`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn pkcs7_verifier(&self, handle: i64) -> BindingResult<Arc<Mutex<VerifyOptions>>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::Pkcs7Verifier(verifier)) => Ok(Arc::clone(verifier)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "PKCS7Verifier",
                handle,
            }),
        }
    }

    /// Looks up an [`OcrEngine`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`JniBindingError::InvalidHandle`] if missing or of another type.
    pub fn ocr_engine(&self, handle: i64) -> BindingResult<Arc<dyn OcrEngine>> {
        let map = self
            .entries
            .read()
            .expect("handle table read lock poisoned");
        match map.get(&handle) {
            Some(HandleEntry::OcrEngine(engine)) => Ok(Arc::clone(engine)),
            _ => Err(JniBindingError::InvalidHandle {
                expected: "OcrEngine",
                handle,
            }),
        }
    }
}

static GLOBAL_HANDLES: LazyLock<HandleTable> = LazyLock::new(HandleTable::new);

/// Returns the process-wide [`HandleTable`] used by all JNI native entry points.
#[must_use]
pub fn global_handles() -> &'static HandleTable {
    &GLOBAL_HANDLES
}

const _: () = {
    const fn assert_send<T: Send>() {}
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<HandleTable>();
    assert_send_sync::<DocumentSession>();
    assert_send::<WriterSession>();
    assert_send_sync::<OutlineCursor>();
    assert_send_sync::<PdfObjectHandle>();
    assert_send_sync::<PdfAnnotationHandle>();
    assert_send_sync::<CookieState>();
    assert_send_sync::<GraftSession>();
    assert_send_sync::<DomSession>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_table_insert_lookup_type_check_and_idempotent_release() {
        let table = HandleTable::new();
        assert!(table.is_empty());

        let token_id = table.insert(HandleEntry::CancelToken(Arc::new(CookieState::new())));
        assert!(token_id > 0);
        assert_eq!(table.len(), 1);
        assert!(table.cancel_token(token_id).is_ok());
        assert!(table.document(token_id).is_err());

        assert!(table.release(token_id));
        assert!(!table.release(token_id));
        assert!(!table.release(0));
        assert!(table.cancel_token(token_id).is_err());
        assert!(table.is_empty());
    }

    #[test]
    fn outline_cursor_tracks_nested_items() {
        let roots = vec![OutlineItem {
            title: "Chapter 1".into(),
            target: None,
            open: true,
            bold: false,
            italic: false,
            color: None,
            children: vec![OutlineItem {
                title: "Section 1.1".into(),
                target: None,
                open: true,
                bold: false,
                italic: false,
                color: None,
                children: Vec::new(),
            }],
        }];
        let mut cursor = OutlineCursor::new(roots, None);
        assert_eq!(
            cursor.current().map(|i| i.title.as_str()),
            Some("Chapter 1")
        );
        cursor.path.push(0);
        assert_eq!(
            cursor.current().map(|i| i.title.as_str()),
            Some("Section 1.1")
        );
    }
}
