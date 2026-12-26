//! WebAssembly bindings for `Cookie`, `Archive`, `Buffer`, `DisplayList`, `OutlineIterator`,
//! `Page`, `Document`, `DocumentWriter`, and `ProgressiveDocument`.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use rupdf::{
    CompareOptions, DisplayOptions, Document as CoreDocument, DocumentWriter as CoreDocumentWriter,
    OpenOptions, OutputFormat, Page as CorePage, PageExtras, Permissions, RenderConfig,
    SearchOptions, SharedBuffer, Sink, WriterOptions, compare_documents, convert_document,
    create_writer,
};
use rupdf_core::archive::{Archive as CoreArchive, MemoryArchive, open as open_core_archive};
use rupdf_core::{CancelToken, DocumentFormat, Limits, Matrix, Rect};
use rupdf_display::{
    Destination, DestinationView, DisplayList as CoreDisplayList, LinkTarget, OutlineItem,
    PageParts, PagedDocument, ReplayOptions,
};
use rupdf_pdf::protect::{named_destinations, read_metadata, set_metadata, set_outline};
use rupdf_pdf::syntax::Available;
use rupdf_render::{AlphaChannel, Background, Depth};
use serde::Serialize;
use wasm_bindgen::prelude::*;

use crate::error::{WasmError, WasmResult, to_js_error};
use crate::graphics::{ColorSpace, Device, Pixmap, WasmDeviceKind, writer_page_device};
use crate::history::{
    LinkDto, OutlineDto, WasmDocState, matrix_from_slice, parse_metadata_key, quad_to_array,
    rect_from_slice, rect_to_array,
};
use crate::pdf::{Link, PDFDocument, PDFPage};
use crate::stext::StructuredText;

// ---------------------------------------------------------------------------
// Cookie
// ---------------------------------------------------------------------------

/// Cooperative cancellation handle wrapping [`CancelToken`] for long-running render, search, and
/// conversion operations.
#[wasm_bindgen]
#[derive(Debug, Clone, Default)]
pub struct Cookie {
    inner: CancelToken,
}

#[wasm_bindgen]
impl Cookie {
    /// Creates a new uncancelled `Cookie`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: CancelToken::new(),
        }
    }

    /// Requests cancellation of any operation observing this `Cookie`.
    pub fn abort(&self) {
        self.inner.cancel();
    }

    /// Returns `true` once [`Self::abort`] has been called.
    #[wasm_bindgen(js_name = isAborted)]
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.inner.is_cancelled()
    }
}

impl Cookie {
    pub(crate) const fn token(&self) -> &CancelToken {
        &self.inner
    }
}

// ---------------------------------------------------------------------------
// Archive
// ---------------------------------------------------------------------------

/// In-memory archive container supporting `ZIP`, `TAR`, `CFB`, `RAR`, `7z` (when enabled), and
/// virtual in-memory file trees.
#[wasm_bindgen]
pub struct Archive {
    overlay: MemoryArchive,
    base: Option<Box<dyn CoreArchive>>,
}

#[wasm_bindgen]
impl Archive {
    /// Creates an empty virtual in-memory `Archive`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self {
            overlay: MemoryArchive::new(),
            base: None,
        }
    }

    /// Opens an existing `ZIP`, `TAR`, `CFB`, or `RAR` archive from in-memory `bytes`.
    #[wasm_bindgen(js_name = fromBytes)]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, JsError> {
        Self::from_bytes_inner(bytes).map_err(to_js_error)
    }

    /// Returns the total number of distinct files in this archive.
    #[wasm_bindgen(js_name = countEntries)]
    #[must_use]
    pub fn count_entries(&self) -> usize {
        self.all_names().len()
    }

    /// Lists all normalized entry paths in this archive as a JSON string array.
    #[wasm_bindgen(js_name = listEntriesJson)]
    pub fn list_entries_json(&self) -> Result<String, JsError> {
        serde_json::to_string(&self.all_names()).map_err(|e| to_js_error(e.into()))
    }

    /// Returns `true` if an entry named `name` exists in this archive.
    #[wasm_bindgen(js_name = hasEntry)]
    #[must_use]
    pub fn has_entry(&self, name: &str) -> bool {
        self.overlay.contains(name)
            || self
                .base
                .as_ref()
                .is_some_and(|archive| archive.contains(name))
    }

    /// Reads the raw bytes of `name` (`Uint8Array`).
    #[wasm_bindgen(js_name = readEntry)]
    pub fn read_entry(&self, name: &str) -> Result<Vec<u8>, JsError> {
        self.read_entry_inner(name).map_err(to_js_error)
    }

    /// Inserts or replaces an in-memory file `name` with `data`.
    #[wasm_bindgen(js_name = addEntry)]
    pub fn add_entry(&mut self, name: &str, data: &[u8]) {
        self.overlay.insert(name, data.to_vec());
    }
}

impl Default for Archive {
    fn default() -> Self {
        Self::new()
    }
}

impl Archive {
    /// Pure-Rust archive opener from bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Archive`] if `bytes` is not a recognized archive format.
    pub fn from_bytes_inner(bytes: &[u8]) -> WasmResult<Self> {
        let base = open_core_archive(Arc::from(bytes.to_vec()))?;
        Ok(Self {
            overlay: MemoryArchive::new(),
            base: Some(base),
        })
    }

    /// Pure-Rust entry reader bounded by default [`Limits`].
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::Archive`] if `name` is missing, damaged, or exceeds size limits.
    pub fn read_entry_inner(&self, name: &str) -> WasmResult<Vec<u8>> {
        let limit = Limits::default().max_decoded_stream;
        if self.overlay.contains(name) {
            return Ok(self.overlay.read(name, limit)?);
        }
        if let Some(base) = &self.base {
            return Ok(base.read(name, limit)?);
        }
        Ok(self.overlay.read(name, limit)?)
    }

    fn all_names(&self) -> Vec<String> {
        let mut names = self.overlay.names();
        if let Some(base) = &self.base {
            for entry in base.names() {
                if !self.overlay.contains(&entry) {
                    names.push(entry);
                }
            }
        }
        names
    }
}

// ---------------------------------------------------------------------------
// Buffer
// ---------------------------------------------------------------------------

/// Growable byte buffer exposing both owned copies and linear-memory pointer/length for zero-copy
/// JavaScript `Uint8Array` views.
#[wasm_bindgen]
#[derive(Debug, Clone, Default)]
pub struct Buffer {
    data: Vec<u8>,
}

#[wasm_bindgen]
impl Buffer {
    /// Creates an empty `Buffer` with optional initial byte capacity.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            data: Vec::with_capacity(capacity),
        }
    }

    /// Creates a `Buffer` initialized from `bytes`.
    #[wasm_bindgen(js_name = fromBytes)]
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            data: bytes.to_vec(),
        }
    }

    /// Returns the number of bytes stored.
    #[wasm_bindgen(js_name = getLength)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Returns whether the buffer is empty.
    #[wasm_bindgen(js_name = isEmpty)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Appends raw bytes to the buffer.
    #[wasm_bindgen(js_name = writeBytes)]
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
    }

    /// Appends a UTF-8 line with trailing `\n`.
    #[wasm_bindgen(js_name = writeLine)]
    pub fn write_line(&mut self, line: &str) {
        self.data.extend_from_slice(line.as_bytes());
        self.data.push(b'\n');
    }

    /// Returns a copy of the buffer contents as a JavaScript `Uint8Array`.
    #[wasm_bindgen(js_name = asUint8Array)]
    #[must_use]
    pub fn as_uint8_array(&self) -> Vec<u8> {
        self.data.clone()
    }

    /// Decodes the buffer contents as UTF-8.
    #[wasm_bindgen(js_name = asString)]
    #[must_use]
    pub fn as_string(&self) -> String {
        String::from_utf8_lossy(&self.data).into_owned()
    }

    /// Returns the linear-memory byte offset of this buffer's backing storage so JS can build a
    /// zero-copy `new Uint8Array(wasm.memory.buffer, buf.ptr(), buf.getLength())` view.
    #[must_use]
    pub fn ptr(&self) -> usize {
        self.data.as_ptr() as usize
    }

    /// Appends a single byte to the buffer.
    #[wasm_bindgen(js_name = writeByte)]
    pub fn write_byte(&mut self, byte: u8) {
        self.data.push(byte);
    }

    /// Reads the byte at `index`, or `-1` if out of bounds.
    #[wasm_bindgen(js_name = readByte)]
    #[must_use]
    pub fn read_byte(&self, index: usize) -> i32 {
        self.data.get(index).map_or(-1, |&b| i32::from(b))
    }

    /// Truncates the buffer to `len` bytes.
    pub fn truncate(&mut self, len: usize) {
        self.data.truncate(len);
    }

    /// Clears all bytes from the buffer.
    pub fn clear(&mut self) {
        self.data.clear();
    }
}

// ---------------------------------------------------------------------------
// DisplayList
// ---------------------------------------------------------------------------

/// Recorded immutable page drawing list reusable across repeated renders and text extractions.
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct DisplayList {
    inner: Arc<CoreDisplayList>,
}

#[wasm_bindgen]
impl DisplayList {
    /// Creates an empty `DisplayList` with bounds `[x0, y0, x1, y1]`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(mediabox: &[f32]) -> Self {
        let rect = if mediabox.len() >= 4 {
            rect_from_slice(mediabox)
        } else {
            Rect::INVALID
        };
        Self {
            inner: Arc::new(CoreDisplayList::builder(rect).finish()),
        }
    }

    /// Returns `[x0, y0, x1, y1]` bounds.
    #[wasm_bindgen(js_name = getBounds)]
    #[must_use]
    pub fn bounds(&self) -> Vec<f32> {
        rect_to_array(self.inner.bounds()).to_vec()
    }

    /// Returns the number of recorded drawing events.
    #[wasm_bindgen(js_name = getEventCount)]
    #[must_use]
    pub fn event_count(&self) -> usize {
        self.inner.len()
    }

    /// Replays this display list into `device` using affine matrix `[a, b, c, d, e, f]`.
    pub fn run(&self, device: &Device, matrix: &[f32]) -> Result<(), JsError> {
        replay_list_to_device(&self.inner, device, matrix_from_slice(matrix)).map_err(to_js_error)
    }

    /// Renders this display list into a new [`Pixmap`].
    #[wasm_bindgen(js_name = toPixmap)]
    pub fn to_pixmap(
        &self,
        matrix: &[f32],
        color_space: &ColorSpace,
        alpha: bool,
    ) -> Result<Pixmap, JsError> {
        self.to_pixmap_inner(matrix_from_slice(matrix), color_space, alpha)
            .map_err(to_js_error)
    }

    /// Extracts [`StructuredText`] from this display list.
    #[wasm_bindgen(js_name = toStructuredText)]
    pub fn to_structured_text(&self, options: Option<String>) -> Result<StructuredText, JsError> {
        StructuredText::from_display_list_inner(&self.inner, options.as_deref())
            .map_err(to_js_error)
    }
}

impl DisplayList {
    pub(crate) fn from_arc(inner: Arc<CoreDisplayList>) -> Self {
        Self { inner }
    }

    pub(crate) fn arc(&self) -> Arc<CoreDisplayList> {
        Arc::clone(&self.inner)
    }

    /// Pure-Rust render helper testable on host targets.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on render failure.
    pub fn to_pixmap_inner(
        &self,
        transform: Matrix,
        color_space: &ColorSpace,
        alpha: bool,
    ) -> WasmResult<Pixmap> {
        let mut opts = rupdf::RenderOptions::default();
        opts.transform = transform;
        opts.space = color_space.core_space();
        opts.alpha = if alpha {
            AlphaChannel::Premultiplied
        } else {
            AlphaChannel::None
        };
        opts.background = if alpha {
            Background::Transparent
        } else {
            Background::Paper
        };
        let pix = rupdf::Renderer::new(opts).render(&self.inner)?;
        Ok(Pixmap::from_core(pix))
    }
}

/// Replays a [`CoreDisplayList`] into a WASM [`Device`].
pub(crate) fn replay_list_to_device(
    list: &CoreDisplayList,
    device: &Device,
    transform: Matrix,
) -> WasmResult<()> {
    let dev_arc = device.kind_arc();
    let mut guard = dev_arc.lock().expect("device lock poisoned");
    let replay_opts = ReplayOptions {
        transform,
        area: None,
        cancel: CancelToken::new(),
    };
    match &mut *guard {
        WasmDeviceKind::Draw { device, .. } => {
            let raster = device
                .as_deref_mut()
                .ok_or_else(|| WasmError::InvalidArgument("DrawDevice already closed".into()))?;
            list.replay(raster, &replay_opts)?;
            Ok(())
        }
        WasmDeviceKind::DisplayList { builder, .. }
        | WasmDeviceKind::WriterPage { builder, .. } => {
            let b = builder.as_mut().ok_or_else(|| {
                WasmError::InvalidArgument("recording device already closed".into())
            })?;
            let mut rec = BuilderRecorder(b);
            list.replay(&mut rec, &replay_opts)?;
            Ok(())
        }
        WasmDeviceKind::Bounds(bounds) => {
            list.replay(bounds, &replay_opts)?;
            Ok(())
        }
    }
}

pub(crate) struct BuilderRecorder<'a>(pub(crate) &'a mut rupdf_display::DisplayListBuilder);

impl rupdf_display::Device for BuilderRecorder<'_> {
    fn event(&mut self, event: &rupdf_display::Event) -> Result<(), rupdf_display::DeviceError> {
        self.0.push(event.clone());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// OutlineIterator
// ---------------------------------------------------------------------------

/// Mutable cursor over a document's table of contents / bookmarks.
#[wasm_bindgen]
pub struct OutlineIterator {
    roots: Vec<OutlineItem>,
    path: Vec<usize>,
    state: Arc<Mutex<WasmDocState>>,
}

#[wasm_bindgen]
impl OutlineIterator {
    /// Returns the current outline item as JSON, or `None` if empty.
    #[wasm_bindgen(js_name = itemJson)]
    pub fn item_json(&self) -> Result<Option<String>, JsError> {
        match self.current_item() {
            Some(item) => Ok(Some(
                serde_json::to_string(&OutlineDto::from_item(item))
                    .map_err(|e| to_js_error(e.into()))?,
            )),
            None => Ok(None),
        }
    }

    /// Moves to the next sibling (`0` on success, `-1` if at end).
    #[expect(
        clippy::should_implement_trait,
        reason = "matches WASM OutlineIterator.next() integer cursor API"
    )]
    pub fn next(&mut self) -> i32 {
        let count = self
            .current_siblings_mut()
            .map_or(0, |(siblings, _)| siblings.len());
        if let Some(last) = self.path.last_mut()
            && *last + 1 < count
        {
            *last += 1;
            0
        } else {
            -1
        }
    }

    /// Moves to the previous sibling (`0` on success, `-1` if at start).
    pub fn prev(&mut self) -> i32 {
        if let Some(last) = self.path.last_mut()
            && *last > 0
        {
            *last -= 1;
            0
        } else {
            -1
        }
    }

    /// Moves up to the parent entry (`0` on success, `-1` if at root level).
    pub fn up(&mut self) -> i32 {
        if self.path.len() > 1 {
            self.path.pop();
            0
        } else {
            -1
        }
    }

    /// Descends into the first child entry (`0` on success, `-1` if no children).
    pub fn down(&mut self) -> i32 {
        if self
            .current_item()
            .is_some_and(|item| !item.children.is_empty())
        {
            self.path.push(0);
            0
        } else {
            -1
        }
    }

    /// Inserts an outline item at the cursor and persists it when attached to a PDF document.
    pub fn insert(
        &mut self,
        title: &str,
        uri: Option<String>,
        page: i32,
        is_open: bool,
    ) -> Result<(), JsError> {
        self.insert_inner(title, uri, page, is_open)
            .map_err(to_js_error)
    }

    /// Deletes the current outline item and persists changes to an attached PDF.
    pub fn delete(&mut self) -> Result<(), JsError> {
        self.delete_inner().map_err(to_js_error)
    }
}

impl OutlineIterator {
    pub(crate) fn new(roots: Vec<OutlineItem>, state: Arc<Mutex<WasmDocState>>) -> Self {
        let path = if roots.is_empty() {
            Vec::new()
        } else {
            vec![0]
        };
        Self { roots, path, state }
    }

    fn current_item(&self) -> Option<&OutlineItem> {
        let mut slice = self.roots.as_slice();
        let mut cur: Option<&OutlineItem> = None;
        for &idx in &self.path {
            cur = slice.get(idx);
            slice = cur?.children.as_slice();
        }
        cur
    }

    fn current_siblings_mut(&mut self) -> Option<(&mut Vec<OutlineItem>, usize)> {
        let (&last, parents) = self.path.split_last()?;
        let mut list = &mut self.roots;
        for &idx in parents {
            list = &mut list.get_mut(idx)?.children;
        }
        Some((list, last))
    }

    /// Pure-Rust outline insertion.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if persisting the outline to a PDF fails.
    pub fn insert_inner(
        &mut self,
        title: &str,
        uri: Option<String>,
        page: i32,
        is_open: bool,
    ) -> WasmResult<()> {
        let target = if let Some(u) = uri.filter(|u| !u.is_empty()) {
            Some(LinkTarget::Uri(u))
        } else if page >= 0 {
            Some(LinkTarget::Internal(Destination {
                page: page as usize,
                view: DestinationView::Fit,
            }))
        } else {
            None
        };
        let item = OutlineItem {
            title: title.to_owned(),
            target,
            open: is_open,
            bold: false,
            italic: false,
            color: None,
            children: Vec::new(),
        };
        if let Some((siblings, idx)) = self.current_siblings_mut() {
            siblings.insert(idx, item);
        } else {
            self.roots.push(item);
            self.path = vec![0];
        }
        self.persist()
    }

    /// Pure-Rust outline deletion.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if persisting the outline to a PDF fails.
    pub fn delete_inner(&mut self) -> WasmResult<()> {
        let remaining = if let Some((siblings, idx)) = self.current_siblings_mut()
            && idx < siblings.len()
        {
            siblings.remove(idx);
            Some((siblings.len(), idx))
        } else {
            None
        };
        if let Some((len, idx)) = remaining {
            if len == 0 {
                self.path.pop();
            } else if idx >= len
                && let Some(last) = self.path.last_mut()
            {
                *last = len - 1;
            }
        }
        self.persist()
    }

    fn persist(&self) -> WasmResult<()> {
        let mut guard = self.state.lock().expect("document lock poisoned");
        if let Some(file) = guard.document.pdf_file().cloned() {
            let updated = set_outline(&file, &self.roots)?;
            guard.commit_pdf(updated, "update outline")?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Page
// ---------------------------------------------------------------------------

/// Single page loaded from a [`Document`].
#[wasm_bindgen]
#[derive(Clone)]
pub struct Page {
    inner: CorePage,
    state: Arc<Mutex<WasmDocState>>,
}

#[wasm_bindgen]
impl Page {
    /// Returns `[x0, y0, x1, y1]` bounds in points.
    #[wasm_bindgen(js_name = getBounds)]
    #[must_use]
    pub fn bounds(&self) -> Vec<f32> {
        rect_to_array(self.inner.bounds()).to_vec()
    }

    /// Returns the 0-based page index.
    #[wasm_bindgen(js_name = getIndex)]
    #[must_use]
    pub fn index(&self) -> usize {
        self.inner.index()
    }

    /// Renders this page to a [`Pixmap`].
    #[wasm_bindgen(js_name = toPixmap)]
    pub fn to_pixmap(
        &self,
        matrix: &[f32],
        color_space: &ColorSpace,
        alpha: bool,
        show_extras: bool,
    ) -> Result<Pixmap, JsError> {
        self.to_pixmap_inner(matrix_from_slice(matrix), color_space, alpha, show_extras)
            .map_err(to_js_error)
    }

    /// Records this page into a [`DisplayList`].
    #[wasm_bindgen(js_name = toDisplayList)]
    pub fn to_display_list(&self, show_extras: bool) -> Result<DisplayList, JsError> {
        self.to_display_list_inner(show_extras).map_err(to_js_error)
    }

    /// Extracts [`StructuredText`] from this page.
    #[wasm_bindgen(js_name = toStructuredText)]
    pub fn to_structured_text(&self, options: Option<String>) -> Result<StructuredText, JsError> {
        StructuredText::from_page_inner(&self.inner, options.as_deref()).map_err(to_js_error)
    }

    /// Runs this page into `device` with transform matrix `[a, b, c, d, e, f]`.
    pub fn run(&self, device: &Device, matrix: &[f32], show_extras: bool) -> Result<(), JsError> {
        let list = self
            .to_display_list_inner(show_extras)
            .map_err(to_js_error)?;
        replay_list_to_device(&list.arc(), device, matrix_from_slice(matrix)).map_err(to_js_error)
    }

    /// Runs only the page content stream (excluding annotations and form widgets) into `device`.
    #[wasm_bindgen(js_name = runPageContents)]
    pub fn run_page_contents(&self, device: &Device, matrix: &[f32]) -> Result<(), JsError> {
        let mut opts = DisplayOptions::default();
        opts.parts = PageParts::Contents;
        let list = self
            .inner
            .display_list_with(&opts)
            .map_err(|e| to_js_error(e.into()))?;
        replay_list_to_device(&list, device, matrix_from_slice(matrix)).map_err(to_js_error)
    }

    /// Runs only the page annotations into `device`.
    #[wasm_bindgen(js_name = runPageAnnots)]
    pub fn run_page_annots(&self, device: &Device, matrix: &[f32]) -> Result<(), JsError> {
        let mut opts = DisplayOptions::default();
        opts.parts = PageParts::Annotations;
        let list = self
            .inner
            .display_list_with(&opts)
            .map_err(|e| to_js_error(e.into()))?;
        replay_list_to_device(&list, device, matrix_from_slice(matrix)).map_err(to_js_error)
    }

    /// Runs interactive form widgets on this page into `device`.
    #[wasm_bindgen(js_name = runPageWidgets)]
    pub fn run_page_widgets(&self, device: &Device, matrix: &[f32]) -> Result<(), JsError> {
        self.run_page_annots(device, matrix)
    }

    /// Returns the `[a, b, c, d, e, f]` transform from PDF user space to page space (identity for
    /// non-PDF formats).
    #[wasm_bindgen(js_name = getTransform)]
    #[must_use]
    pub fn transform(&self) -> Vec<f32> {
        let guard = self.state.lock().expect("document lock poisoned");
        if let Some(file) = guard.document.pdf_file()
            && let Ok(p) = file.page(self.inner.index())
        {
            let m = p.geometry(file).to_page();
            return vec![m.a, m.b, m.c, m.d, m.e, m.f];
        }
        vec![1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
    }

    /// Snaps a text selection between `(ax, ay)` and `(bx, by)` using `mode`
    /// (`0`=char, `1`=word, `2`=line, `3`=block) and returns JSON `{start, end, quads, text}`.
    #[wasm_bindgen(js_name = snapSelectionJson)]
    pub fn snap_selection_json(
        &self,
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        mode: i32,
    ) -> Result<String, JsError> {
        let st = StructuredText::from_page_inner(&self.inner, None).map_err(to_js_error)?;
        st.snap_selection_json(ax, ay, bx, by, mode)
    }

    /// Creates a new hyperlink on this page (requires an unlocked PDF document).
    #[wasm_bindgen(js_name = createLink)]
    pub fn create_link(&self, bounds: &[f32], uri: &str) -> Result<Link, JsError> {
        self.as_pdf()?.create_link(bounds, uri)
    }

    /// Deletes a hyperlink from this page (requires an unlocked PDF document).
    #[wasm_bindgen(js_name = deleteLink)]
    pub fn delete_link(&self, link: &Link) -> Result<(), JsError> {
        self.as_pdf()?.delete_link(link)
    }

    /// Returns interactive links on this page as JSON.
    #[wasm_bindgen(js_name = getLinksJson)]
    pub fn links_json(&self) -> Result<String, JsError> {
        self.links_json_inner().map_err(to_js_error)
    }

    /// Searches this page for `needle` and returns JSON quad groups `[[[ul_x..lr_y]]]`.
    #[wasm_bindgen(js_name = searchJson)]
    pub fn search_json(&self, needle: &str) -> Result<String, JsError> {
        self.search_json_inner(needle).map_err(to_js_error)
    }

    /// Returns a [`PDFPage`] view if this page belongs to a PDF document.
    #[wasm_bindgen(js_name = asPDF)]
    pub fn as_pdf(&self) -> Result<PDFPage, JsError> {
        let guard = self.state.lock().expect("document lock poisoned");
        if guard.document.pdf_file().is_none() {
            return Err(to_js_error(WasmError::RuPdf(rupdf::Error::NotPdf)));
        }
        Ok(PDFPage::new(self.inner.clone(), Arc::clone(&self.state)))
    }
}

impl Page {
    pub(crate) fn new(inner: CorePage, state: Arc<Mutex<WasmDocState>>) -> Self {
        Self { inner, state }
    }

    pub(crate) fn core_page(&self) -> &CorePage {
        &self.inner
    }

    /// Pure-Rust page render helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on rendering failure.
    pub fn to_pixmap_inner(
        &self,
        transform: Matrix,
        color_space: &ColorSpace,
        alpha: bool,
        show_extras: bool,
    ) -> WasmResult<Pixmap> {
        let mut config = RenderConfig::new()
            .with_transform(transform)
            .with_color_space(color_space.core_space())
            .with_alpha(if alpha {
                AlphaChannel::Premultiplied
            } else {
                AlphaChannel::None
            })
            .with_background(if alpha {
                Background::Transparent
            } else {
                Background::Paper
            })
            .with_depth(Depth::Eight)
            .with_parts(if show_extras {
                rupdf::PageParts::All
            } else {
                rupdf::PageParts::Contents
            });
        config.limits = Some(Limits::default());
        Ok(Pixmap::from_core(self.inner.render(&config)?))
    }

    /// Pure-Rust display-list recording helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on interpretation failure.
    pub fn to_display_list_inner(&self, show_extras: bool) -> WasmResult<DisplayList> {
        let mut opts = DisplayOptions::default();
        opts.parts = if show_extras {
            rupdf::PageParts::All
        } else {
            rupdf::PageParts::Contents
        };
        Ok(DisplayList::from_arc(self.inner.display_list_with(&opts)?))
    }

    /// Pure-Rust link JSON serializer.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on link extraction or serialization failure.
    pub fn links_json_inner(&self) -> WasmResult<String> {
        let links: Vec<LinkDto> = self.inner.links()?.iter().map(LinkDto::from_link).collect();
        Ok(serde_json::to_string(&links)?)
    }

    /// Pure-Rust search JSON serializer.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on search or serialization failure.
    pub fn search_json_inner(&self, needle: &str) -> WasmResult<String> {
        let hits = self.inner.search([needle], &SearchOptions::default())?;
        let quads: Vec<Vec<[f32; 8]>> = hits
            .into_iter()
            .map(|h| h.quads.into_iter().map(quad_to_array).collect())
            .collect();
        Ok(serde_json::to_string(&quads)?)
    }
}

// ---------------------------------------------------------------------------
// Document & ProgressiveDocument
// ---------------------------------------------------------------------------

/// Multi-format document handle supporting PDF, XPS, SVG, EPUB, MOBI, FB2, HTML, Markdown,
/// Office (DOCX/XLSX/PPTX/ODF/HWPX), comics, and raster images.
#[wasm_bindgen]
#[derive(Clone)]
pub struct Document {
    state: Arc<Mutex<WasmDocState>>,
}

#[wasm_bindgen]
impl Document {
    /// Opens a document from in-memory bytes and an optional filename/extension/MIME `magic`.
    #[wasm_bindgen(js_name = openDocument)]
    pub fn open_document(bytes: &[u8], magic: Option<String>) -> Result<Self, JsError> {
        Self::open_inner(bytes, magic.as_deref()).map_err(to_js_error)
    }

    /// Opens a partially downloaded PDF given `bytes`, full `total_len`, and flat `[start, end, ...]`
    /// byte ranges currently populated inside `bytes`.
    #[wasm_bindgen(js_name = openProgressive)]
    pub fn open_progressive(
        bytes: &[u8],
        total_len: usize,
        available_ranges: &[u32],
        magic: Option<String>,
    ) -> Result<Self, JsError> {
        Self::open_progressive_inner(bytes, total_len, available_ranges, magic.as_deref())
            .map_err(to_js_error)
    }

    /// Returns whether this document is encrypted and requires a password.
    #[wasm_bindgen(js_name = needsPassword)]
    #[must_use]
    pub fn needs_password(&self) -> bool {
        self.state
            .lock()
            .expect("document lock poisoned")
            .document
            .needs_password()
    }

    /// Authenticates an encrypted document with `password`.
    #[wasm_bindgen(js_name = authenticatePassword)]
    pub fn authenticate_password(&self, password: &str) -> Result<bool, JsError> {
        self.authenticate_inner(password).map_err(to_js_error)
    }

    /// Returns the total page count.
    #[wasm_bindgen(js_name = countPages)]
    pub fn count_pages(&self) -> Result<usize, JsError> {
        self.count_pages_inner().map_err(to_js_error)
    }

    /// Loads 0-based page `index`.
    #[wasm_bindgen(js_name = loadPage)]
    pub fn load_page(&self, index: usize) -> Result<Page, JsError> {
        self.load_page_inner(index).map_err(to_js_error)
    }

    /// Returns whether this document supports reflowable layout.
    #[wasm_bindgen(js_name = isReflowable)]
    #[must_use]
    pub fn is_reflowable(&self) -> bool {
        self.state
            .lock()
            .expect("document lock poisoned")
            .document
            .is_reflowable()
    }

    /// Re-lays out a reflowable document to `(width, height, em)` in points.
    pub fn layout(&self, width: f32, height: f32, em: f32) {
        let mut guard = self.state.lock().expect("document lock poisoned");
        let mut layout = guard.document.layout().clone();
        layout.width = width;
        layout.height = height;
        layout.font_size = em;
        if let Some(updated) = guard.document.with_layout(&layout) {
            guard.document = updated;
        }
    }

    /// Looks up a metadata value (`format`, `encryption`, `info:Title`, `info:Author`, etc.).
    #[wasm_bindgen(js_name = getMetaData)]
    #[must_use]
    pub fn metadata(&self, key: &str) -> Option<String> {
        let meta_key = parse_metadata_key(key)?;
        self.state
            .lock()
            .expect("document lock poisoned")
            .document
            .metadata(meta_key)
    }

    /// Returns whether this document is a PDF.
    #[wasm_bindgen(js_name = isPDF)]
    #[must_use]
    pub fn is_pdf(&self) -> bool {
        self.state
            .lock()
            .expect("document lock poisoned")
            .document
            .format()
            == rupdf_core::DocumentFormat::Pdf
    }

    /// Returns a [`PDFDocument`] view if this document is an unlocked PDF.
    #[wasm_bindgen(js_name = asPDF)]
    pub fn as_pdf(&self) -> Result<PDFDocument, JsError> {
        self.as_pdf_inner().map_err(to_js_error)
    }

    /// Checks a permission character (`'p'`, `'m'`, `'c'`, `'a'`, `'f'`, `'x'`, `'s'`, `'h'`).
    #[wasm_bindgen(js_name = hasPermission)]
    #[must_use]
    pub fn has_permission(&self, permission: &str) -> bool {
        let Some(ch) = permission.chars().next() else {
            return false;
        };
        let perms = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .permissions();
        let target = match ch {
            'p' => Permissions::PRINT,
            'm' => Permissions::MODIFY,
            'c' => Permissions::COPY,
            'a' => Permissions::ANNOTATE,
            'f' => Permissions::FILL_FORMS,
            'x' => Permissions::ACCESSIBILITY,
            's' => Permissions::ASSEMBLE,
            'h' => Permissions::PRINT_HIGH_QUALITY,
            _ => return false,
        };
        perms.allows(target)
    }

    /// Returns the document outline tree as JSON.
    #[wasm_bindgen(js_name = loadOutlineJson)]
    pub fn load_outline_json(&self) -> Result<String, JsError> {
        let items: Vec<OutlineDto> = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .outline()
            .iter()
            .map(OutlineDto::from_item)
            .collect();
        serde_json::to_string(&items).map_err(|e| to_js_error(e.into()))
    }

    /// Creates a mutable [`OutlineIterator`] over this document's outline.
    #[wasm_bindgen(js_name = outlineIterator)]
    #[must_use]
    pub fn outline_iterator(&self) -> OutlineIterator {
        let roots = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .outline();
        OutlineIterator::new(roots, Arc::clone(&self.state))
    }

    /// Returns the display label of 0-based `page_index`, if any.
    #[wasm_bindgen(js_name = getPageLabel)]
    #[must_use]
    pub fn page_label(&self, page_index: usize) -> Option<String> {
        self.state
            .lock()
            .expect("document lock poisoned")
            .document
            .page_label(page_index)
    }

    /// Searches all pages and returns JSON `[{page, quads}]`.
    #[wasm_bindgen(js_name = searchAllJson)]
    pub fn search_all_json(
        &self,
        needle: &str,
        ignore_case: bool,
        whole_words: bool,
    ) -> Result<String, JsError> {
        self.search_all_json_inner(needle, ignore_case, whole_words)
            .map_err(to_js_error)
    }

    /// Drains non-fatal document warnings as a JSON string array.
    #[wasm_bindgen(js_name = takeWarningsJson)]
    pub fn take_warnings_json(&self) -> Result<String, JsError> {
        let warnings = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .take_warnings();
        serde_json::to_string(&warnings).map_err(|e| to_js_error(e.into()))
    }

    /// Compares this document with `other` at `dpi` and returns a JSON summary report.
    #[wasm_bindgen(js_name = compareJson)]
    pub fn compare_json(&self, other: &Self, dpi: f32) -> Result<String, JsError> {
        self.compare_json_inner(other, dpi).map_err(to_js_error)
    }

    /// Returns whether this document is encrypted (whether still locked or already authenticated).
    #[wasm_bindgen(js_name = isEncrypted)]
    #[must_use]
    pub fn is_encrypted(&self) -> bool {
        let guard = self.state.lock().expect("document lock poisoned");
        guard.document.needs_password()
            || guard
                .document
                .pdf_file()
                .is_some_and(rupdf_pdf::syntax::File::is_encrypted)
    }

    /// Returns `true` if this document is an unencrypted PDF.
    #[wasm_bindgen(js_name = isUnencryptedPDF)]
    #[must_use]
    pub fn is_unencrypted_pdf(&self) -> bool {
        self.is_pdf() && !self.is_encrypted()
    }

    /// Returns the canonical format name of this document (e.g., `"PDF"`, `"EPUB"`, `"SVG"`).
    #[wasm_bindgen(js_name = getFormat)]
    #[must_use]
    pub fn format_name(&self) -> String {
        let fmt = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .format();
        match fmt {
            DocumentFormat::Pdf => "PDF",
            DocumentFormat::Xps => "XPS",
            DocumentFormat::Svg => "SVG",
            DocumentFormat::Cbz => "CBZ",
            DocumentFormat::Epub => "EPUB",
            DocumentFormat::Mobi => "MOBI",
            DocumentFormat::Fb2 => "FB2",
            DocumentFormat::Html => "HTML",
            DocumentFormat::Xhtml => "XHTML",
            DocumentFormat::Markdown => "Markdown",
            DocumentFormat::Text => "Text",
            DocumentFormat::Docx => "DOCX",
            DocumentFormat::Xlsx => "XLSX",
            DocumentFormat::Pptx => "PPTX",
            DocumentFormat::Odt => "ODT",
            DocumentFormat::Ods => "ODS",
            DocumentFormat::Odp => "ODP",
            DocumentFormat::Hwpx => "HWPX",
            _ => "Image",
        }
        .to_owned()
    }

    /// Updates a metadata entry (`Title`, `Author`, `Subject`, `Keywords`, `Creator`, `Producer`)
    /// on an unlocked PDF document.
    #[wasm_bindgen(js_name = setMetaData)]
    pub fn set_metadata(&self, key: &str, value: Option<String>) -> Result<(), JsError> {
        self.set_metadata_inner(key, value.as_deref())
            .map_err(to_js_error)
    }

    /// Resolves an internal link URI (`"#page=N"`, `"#N"`, or a named destination) to a 0-based
    /// page index, or `-1` when unresolved.
    #[wasm_bindgen(js_name = resolveLink)]
    #[must_use]
    pub fn resolve_link(&self, uri: &str) -> i32 {
        self.resolve_link_inner(uri)
    }

    /// Creates a numeric page bookmark token for 0-based `page_index`.
    #[wasm_bindgen(js_name = makeBookmark)]
    #[must_use]
    pub fn make_bookmark(&self, page_index: usize) -> f64 {
        page_index as f64
    }

    /// Resolves a bookmark token back to a clamped 0-based page index.
    #[wasm_bindgen(js_name = findBookmark)]
    pub fn find_bookmark(&self, bookmark: f64) -> Result<usize, JsError> {
        let count = self.count_pages()?;
        if count == 0 || !bookmark.is_finite() || bookmark <= 0.0 {
            return Ok(0);
        }
        Ok((bookmark as usize).min(count - 1))
    }

    /// Converts this document into `format` (e.g., `"pdf"`, `"svg"`, `"html"`, `"md"`, `"txt"`)
    /// with optional writer `options` and returns the encoded bytes (`Uint8Array`).
    #[wasm_bindgen(js_name = convertToBuffer)]
    pub fn convert_to_buffer(
        &self,
        format: &str,
        options: Option<String>,
    ) -> Result<Vec<u8>, JsError> {
        self.convert_to_bytes_inner(format, options.as_deref())
            .map_err(to_js_error)
    }

    /// Bakes annotations and form fields into page contents if this document is a PDF.
    pub fn bake(&self) -> Result<(), JsError> {
        self.as_pdf()?.bake(true, true)
    }
}

impl Document {
    pub(crate) fn from_state(state: Arc<Mutex<WasmDocState>>) -> Self {
        Self { state }
    }

    /// Pure-Rust opener testable on host targets.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on unsupported or corrupt input.
    pub fn open_inner(bytes: &[u8], magic: Option<&str>) -> WasmResult<Self> {
        let doc =
            CoreDocument::from_bytes(Arc::from(bytes.to_vec()), magic, &OpenOptions::default())?;
        Ok(Self {
            state: WasmDocState::new(doc),
        })
    }

    /// Pure-Rust progressive opener testable on host targets.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::TryLater`] when needed header/xref bytes are missing.
    pub fn open_progressive_inner(
        bytes: &[u8],
        total_len: usize,
        available_ranges: &[u32],
        magic: Option<&str>,
    ) -> WasmResult<Self> {
        let mut opts = OpenOptions::default();
        let ranges: Vec<Range<usize>> = available_ranges
            .as_chunks::<2>()
            .0
            .iter()
            .filter_map(|&[s, e]| {
                let s = s as usize;
                let e = e as usize;
                (s < e).then_some(s..e)
            })
            .collect();
        opts.available = Some(if ranges.is_empty() {
            Available::prefix(bytes.len(), total_len)
        } else {
            Available { total_len, ranges }
        });
        let doc = CoreDocument::from_bytes(Arc::from(bytes.to_vec()), magic, &opts)?;
        Ok(Self {
            state: WasmDocState::new(doc),
        })
    }

    /// Pure-Rust password authentication helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if decryption fails for a reason other than wrong password.
    pub fn authenticate_inner(&self, password: &str) -> WasmResult<bool> {
        let mut guard = self.state.lock().expect("document lock poisoned");
        let ok = guard.document.authenticate(password)?;
        if ok
            && guard.history.is_none()
            && let Some(file) = guard.document.pdf_file().cloned()
        {
            guard.history = Some(crate::history::PdfSnapshotHistory::new(file));
        }
        Ok(ok)
    }

    /// Pure-Rust page count helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if locked or missing progressive data.
    pub fn count_pages_inner(&self) -> WasmResult<usize> {
        let snapshot = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        Ok(snapshot.try_page_count(snapshot.cancel_token())?)
    }

    /// Pure-Rust page loader.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if out of range, locked, or missing progressive data.
    pub fn load_page_inner(&self, index: usize) -> WasmResult<Page> {
        let snapshot = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        let page = snapshot.page(index)?;
        Ok(Page::new(page, Arc::clone(&self.state)))
    }

    /// Pure-Rust conversion to [`PDFDocument`].
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::RuPdf`] (`NotPdf`) for non-PDF documents.
    pub fn as_pdf_inner(&self) -> WasmResult<PDFDocument> {
        let guard = self.state.lock().expect("document lock poisoned");
        if guard.document.pdf_file().is_none() {
            return Err(WasmError::RuPdf(rupdf::Error::NotPdf));
        }
        Ok(PDFDocument::from_state(Arc::clone(&self.state)))
    }

    /// Pure-Rust document search helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on invalid needle or locked document.
    pub fn search_all_json_inner(
        &self,
        needle: &str,
        ignore_case: bool,
        whole_words: bool,
    ) -> WasmResult<String> {
        #[derive(Serialize)]
        struct HitDto {
            page: usize,
            quads: Vec<[f32; 8]>,
        }
        let snapshot = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        let opts = SearchOptions {
            ignore_case,
            whole_words,
            ..SearchOptions::default()
        };
        let hits = snapshot.search_all([needle], &opts)?;
        let dtos: Vec<HitDto> = hits
            .into_iter()
            .map(|h| HitDto {
                page: h.page,
                quads: h.quads.into_iter().map(quad_to_array).collect(),
            })
            .collect();
        Ok(serde_json::to_string(&dtos)?)
    }

    /// Pure-Rust document comparison helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if either document cannot be inspected.
    pub fn compare_json_inner(&self, other: &Self, dpi: f32) -> WasmResult<String> {
        #[derive(Serialize)]
        struct CompareDto {
            equal: bool,
            page_count_a: usize,
            page_count_b: usize,
            differing_pages: Vec<usize>,
        }
        let left = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        let right = other
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        let mut opts = CompareOptions::default();
        if dpi.is_finite() && dpi > 0.0 {
            opts.dpi = dpi;
        }
        let report = compare_documents(&left, &right, &opts)?;
        Ok(serde_json::to_string(&CompareDto {
            equal: report.is_equal(),
            page_count_a: report.page_count_a,
            page_count_b: report.page_count_b,
            differing_pages: report.differing_pages(),
        })?)
    }

    /// Pure-Rust metadata setter for unlocked PDF documents.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if the document is not an unlocked PDF or the key is unsupported.
    pub fn set_metadata_inner(&self, key: &str, value: Option<&str>) -> WasmResult<()> {
        let mut guard = self.state.lock().expect("document lock poisoned");
        let file = guard.pdf_file()?;
        let mut meta = read_metadata(&file);
        let val = value.filter(|v| !v.is_empty()).map(str::to_owned);
        match key.trim().to_ascii_lowercase().as_str() {
            "title" | "info:title" => meta.title = val,
            "author" | "info:author" => meta.author = val,
            "subject" | "info:subject" => meta.subject = val,
            "keywords" | "info:keywords" => meta.keywords = val,
            "creator" | "info:creator" => meta.creator = val,
            "producer" | "info:producer" => meta.producer = val,
            other => {
                return Err(WasmError::InvalidArgument(format!(
                    "unsupported writable metadata key: {other}"
                )));
            }
        }
        let updated = set_metadata(&file, &meta);
        guard.commit_pdf(updated, "set metadata")
    }

    /// Pure-Rust internal link destination resolver.
    #[must_use]
    pub fn resolve_link_inner(&self, uri: &str) -> i32 {
        let trimmed = uri.trim();
        let fragment = trimmed.strip_prefix('#').unwrap_or(trimmed);
        if let Some(num_str) = fragment.strip_prefix("page=")
            && let Ok(page_1) = num_str
                .split(['&', ','])
                .next()
                .unwrap_or("")
                .parse::<usize>()
        {
            return i32::try_from(page_1.saturating_sub(1)).unwrap_or(-1);
        }
        if let Ok(page_1) = fragment.parse::<usize>()
            && trimmed.starts_with('#')
        {
            return i32::try_from(page_1.saturating_sub(1)).unwrap_or(-1);
        }
        let guard = self.state.lock().expect("document lock poisoned");
        if let Some(pdf) = guard.document.as_pdf()
            && let Some(dest) = pdf.named_destination(fragment)
        {
            return i32::try_from(dest.page).unwrap_or(-1);
        }
        if let Some(file) = guard.document.pdf_file() {
            let dests = named_destinations(file);
            if let Some((_, dest)) = dests.into_iter().find(|(k, _)| k == fragment) {
                return i32::try_from(dest.page).unwrap_or(-1);
            }
        }
        -1
    }

    /// Pure-Rust multi-format document converter.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on unknown format or conversion error.
    pub fn convert_to_bytes_inner(
        &self,
        format: &str,
        options: Option<&str>,
    ) -> WasmResult<Vec<u8>> {
        let output_format = OutputFormat::from_name(format)?;
        let writer_opts = match options {
            Some(s) if !s.trim().is_empty() => WriterOptions::parse(s)?,
            _ => WriterOptions::default(),
        };
        let snapshot = self
            .state
            .lock()
            .expect("document lock poisoned")
            .document
            .clone();
        let (sink, memory) = Sink::memory();
        convert_document(&snapshot, output_format, writer_opts, sink)?;
        Ok(memory.take())
    }
}

/// Chunked progressive PDF loader that accumulates HTTP byte-range chunks and opens a [`Document`]
/// incrementally as ranges arrive.
#[wasm_bindgen]
pub struct ProgressiveDocument {
    buffer: Vec<u8>,
    ranges: Vec<Range<usize>>,
    magic: Option<String>,
}

#[wasm_bindgen]
impl ProgressiveDocument {
    /// Creates a new progressive PDF loader for a file of known total size `total_len`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(total_len: usize, magic: Option<String>) -> Self {
        Self {
            buffer: vec![0_u8; total_len],
            ranges: Vec::new(),
            magic,
        }
    }

    /// Writes a received byte-range chunk starting at `offset` and merges contiguous ranges.
    #[wasm_bindgen(js_name = appendRange)]
    pub fn append_range(&mut self, offset: usize, chunk: &[u8]) -> Result<(), JsError> {
        self.append_range_inner(offset, chunk).map_err(to_js_error)
    }

    /// Returns total bytes received across all recorded ranges.
    #[wasm_bindgen(js_name = receivedBytes)]
    #[must_use]
    pub fn received_bytes(&self) -> usize {
        self.ranges.iter().map(|r| r.end - r.start).sum()
    }

    /// Returns whether every byte of the file has been received.
    #[wasm_bindgen(js_name = isComplete)]
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.received_bytes() >= self.buffer.len()
    }

    /// Attempts to open a [`Document`] with the byte ranges loaded so far. Throws a structured
    /// `TRY_LATER:<start>:<end>` error if an additional byte range must be fetched first.
    #[wasm_bindgen(js_name = tryOpen)]
    pub fn try_open(&self) -> Result<Document, JsError> {
        self.try_open_inner().map_err(to_js_error)
    }
}

impl ProgressiveDocument {
    /// Pure-Rust range ingestion with coalescing.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::InvalidArgument`] if `offset + chunk.len()` exceeds total length.
    pub fn append_range_inner(&mut self, offset: usize, chunk: &[u8]) -> WasmResult<()> {
        let end = offset.checked_add(chunk.len()).ok_or_else(|| {
            WasmError::InvalidArgument("range offset + chunk length overflow".into())
        })?;
        if end > self.buffer.len() {
            return Err(WasmError::InvalidArgument(format!(
                "range {offset}..{end} exceeds total length {}",
                self.buffer.len()
            )));
        }
        self.buffer[offset..end].copy_from_slice(chunk);
        self.ranges.push(offset..end);
        self.ranges.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(self.ranges.len());
        for r in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut()
                && r.start <= last.end
            {
                last.end = last.end.max(r.end);
            } else {
                merged.push(r);
            }
        }
        self.ranges = merged;
        Ok(())
    }

    /// Pure-Rust attempt to open a [`Document`] with currently loaded byte ranges.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError::TryLater`] if a needed range is missing.
    pub fn try_open_inner(&self) -> WasmResult<Document> {
        let mut opts = OpenOptions::default();
        if !self.is_complete() {
            opts.available = Some(Available {
                total_len: self.buffer.len(),
                ranges: self.ranges.clone(),
            });
        }
        let doc =
            CoreDocument::from_bytes(Arc::from(self.buffer.clone()), self.magic.as_deref(), &opts)?;
        Ok(Document::from_state(WasmDocState::new(doc)))
    }
}

// ---------------------------------------------------------------------------
// DocumentWriter
// ---------------------------------------------------------------------------

/// In-memory multi-format document writer producing `Uint8Array` output for PDF (including PDF/A
/// and PDF/UA), PNG, JPEG, WebP, SVG, CBZ, text, HTML, Markdown, DOCX, PPTX, ODT, PCL, and PS.
#[wasm_bindgen]
pub struct DocumentWriter {
    writer: Arc<Mutex<Option<Box<dyn CoreDocumentWriter>>>>,
    memory: SharedBuffer,
    open_page: Option<Device>,
}

#[wasm_bindgen]
impl DocumentWriter {
    /// Creates an in-memory `DocumentWriter` for `format` (e.g., `"pdf"`, `"svg"`, `"png"`, `"md"`).
    #[wasm_bindgen(constructor)]
    pub fn new(format: &str, options: Option<String>) -> Result<Self, JsError> {
        Self::new_inner(format, options.as_deref()).map_err(to_js_error)
    }

    /// Starts a new page with bounds `[x0, y0, x1, y1]` and returns a drawing [`Device`].
    #[wasm_bindgen(js_name = beginPage)]
    pub fn begin_page(&mut self, mediabox: &[f32]) -> Result<Device, JsError> {
        self.end_page_inner().map_err(to_js_error)?;
        let rect = if mediabox.len() >= 4 {
            rect_from_slice(mediabox)
        } else {
            Rect::new(0.0, 0.0, 595.0, 842.0)
        };
        let dev = writer_page_device(rect, Arc::clone(&self.writer));
        self.open_page = Some(dev.clone());
        Ok(dev)
    }

    /// Ends the currently open page and commits its drawing commands to the writer.
    #[wasm_bindgen(js_name = endPage)]
    pub fn end_page(&mut self) -> Result<(), JsError> {
        self.end_page_inner().map_err(to_js_error)
    }

    /// Writes an entire [`DisplayList`] as one output page.
    #[wasm_bindgen(js_name = addPage)]
    pub fn add_page(&mut self, list: &DisplayList) -> Result<(), JsError> {
        self.add_page_inner(list).map_err(to_js_error)
    }

    /// Finalizes output and returns the complete generated file bytes (`Uint8Array`).
    pub fn close(&mut self) -> Result<Vec<u8>, JsError> {
        self.close_inner().map_err(to_js_error)
    }
}

impl DocumentWriter {
    /// Pure-Rust writer constructor.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] on unknown format or invalid options.
    pub fn new_inner(format: &str, options: Option<&str>) -> WasmResult<Self> {
        let output_format = OutputFormat::from_name(format)?;
        let writer_opts = match options {
            Some(s) if !s.trim().is_empty() => WriterOptions::parse(s)?,
            _ => WriterOptions::default(),
        };
        let (sink, memory) = Sink::memory();
        let writer = create_writer(output_format, writer_opts, sink)?;
        Ok(Self {
            writer: Arc::new(Mutex::new(Some(writer))),
            memory,
            open_page: None,
        })
    }

    /// Pure-Rust end-page helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if committing the open page fails.
    pub fn end_page_inner(&mut self) -> WasmResult<()> {
        if let Some(dev) = self.open_page.take() {
            dev.close_inner()?;
        }
        Ok(())
    }

    /// Pure-Rust add-page helper.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if writing the page fails.
    pub fn add_page_inner(&mut self, list: &DisplayList) -> WasmResult<()> {
        self.end_page_inner()?;
        let mut guard = self.writer.lock().expect("writer lock poisoned");
        let writer = guard
            .as_mut()
            .ok_or_else(|| WasmError::InvalidArgument("DocumentWriter already closed".into()))?;
        writer.add_page_with(&list.arc(), &PageExtras::default())?;
        Ok(())
    }

    /// Pure-Rust finish helper returning the written output bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WasmError`] if finalizing the file fails.
    pub fn close_inner(&mut self) -> WasmResult<Vec<u8>> {
        self.end_page_inner()?;
        let writer = self.writer.lock().expect("writer lock poisoned").take();
        if let Some(w) = writer {
            w.finish()?;
        }
        Ok(self.memory.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_and_writer_round_trip_pdf_bytes_on_host() {
        let mut buf = Buffer::new(16);
        buf.write_line("hello");
        assert_eq!(buf.as_string(), "hello\n");
        assert!(buf.ptr() != 0);

        let mut writer = DocumentWriter::new_inner("pdf", None).expect("writer");
        let list = DisplayList::new(&[0.0, 0.0, 200.0, 200.0]);
        writer.add_page_inner(&list).expect("add page");
        let bytes = writer.close_inner().expect("close");
        assert!(bytes.starts_with(b"%PDF-"));

        let doc = Document::open_inner(&bytes, Some("out.pdf")).expect("reopen");
        assert!(doc.is_pdf());
        assert_eq!(doc.count_pages_inner().expect("pages"), 1);

        // Progressive loading smoke test
        let mut prog = ProgressiveDocument::new(bytes.len(), Some("out.pdf".to_owned()));
        prog.append_range_inner(0, &bytes[..16]).expect("head");
        assert!(!prog.is_complete());
        prog.append_range_inner(16, &bytes[16..]).expect("rest");
        assert!(prog.is_complete());
        let prog_doc = prog.try_open_inner().expect("complete open");
        assert_eq!(prog_doc.count_pages_inner().expect("pages"), 1);

        let cookie = Cookie::new();
        assert!(!cookie.is_aborted());
        cookie.abort();
        assert!(cookie.is_aborted());

        let mut archive = Archive::new();
        archive.add_entry("docs/readme.txt", b"RuPDF archive");
        assert_eq!(archive.count_entries(), 1);
        assert!(archive.has_entry("docs/readme.txt"));
        assert_eq!(
            archive.read_entry_inner("docs/readme.txt").expect("read"),
            b"RuPDF archive"
        );
    }
}
