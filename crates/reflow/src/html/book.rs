//! Books made of chapters that are laid out when they are needed.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::ops::Range;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use rayon::prelude::*;
use rupdf_codec::crypto::sha256;
use rupdf_core::archive::normalize_name;
use rupdf_core::{Cache, CancelToken, Cancelled, DocumentFormat, Rect};
use rupdf_display::{
    Destination, DestinationView, DisplayList, Layout, Link, LinkTarget, MetadataKey, OutlineItem,
    PageError, PageOptions, PageParts, PagedDocument,
};

use super::chapter::{ChapterLayout, Document, PageContent, PageNumbers, ReaderCss};
use super::dom::NodeId;
use super::resource::Resources;
use super::{BookBuilder, Chapter, HtmlSource, PageSizing, Syntax, TocEntry};
use crate::OpenOptions;
use crate::fixed::uri;

/// Most chapters that are laid out at once while a page is searched.
const MAX_BATCH: usize = 32;

/// Deepest nesting of a table of contents.
const MAX_TOC_DEPTH: usize = 64;

/// Rough size of a drawing event in memory, for the cache.
const EVENT_BYTES: usize = 256;

/// Pagination schema version encoded into [`LayoutCacheKey`].
const LAYOUT_VERSION: u32 = 2;

/// Default maximum number of chapter entries retained in [`LayoutCache`].
const DEFAULT_LAYOUT_CACHE_CAPACITY: usize = 4096;

/// Header magic identifying serialized [`LayoutCache`] blobs.
const LAYOUT_CACHE_MAGIC: &[u8; 8] = b"RuPDFLC1";

/// Serialized size in bytes of a single `(LayoutCacheKey, u64)` cache entry.
const LAYOUT_CACHE_ENTRY_BYTES: usize = 56;

/// Maximum number of entries decoded from an external [`LayoutCache`] blob.
const MAX_DESERIALIZED_CACHE_ENTRIES: usize = 65_536;

static GLOBAL_LAYOUT_CACHE: LazyLock<LayoutCache> = LazyLock::new(LayoutCache::default);

fn canonical_f32_bits(value: f32) -> u32 {
    if value.is_nan() {
        f32::NAN.to_bits()
    } else if value == 0.0 {
        0.0_f32.to_bits()
    } else {
        value.to_bits()
    }
}

/// Key identifying a chapter's page count for a specific layout configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayoutCacheKey {
    /// SHA-256 digest of the chapter content/identity and active CSS settings.
    pub content_hash: [u8; 32],
    /// Canonical IEEE-754 bits of [`Layout::width`].
    pub width_bits: u32,
    /// Canonical IEEE-754 bits of [`Layout::height`].
    pub height_bits: u32,
    /// Canonical IEEE-754 bits of [`Layout::font_size`].
    pub font_size_bits: u32,
    /// Reflow pagination version that produced the count.
    pub layout_version: u32,
}

impl LayoutCacheKey {
    /// Creates a cache key for `content_hash` at the given viewport and base font dimensions.
    #[must_use]
    pub fn new(content_hash: [u8; 32], width: f32, height: f32, font_size: f32) -> Self {
        Self {
            content_hash,
            width_bits: canonical_f32_bits(width),
            height_bits: canonical_f32_bits(height),
            font_size_bits: canonical_f32_bits(font_size),
            layout_version: LAYOUT_VERSION,
        }
    }
}

struct LruEntries {
    capacity: usize,
    clock: u64,
    entries: HashMap<LayoutCacheKey, (usize, u64)>,
}

impl LruEntries {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            clock: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &LayoutCacheKey) -> Option<usize> {
        if key.layout_version != LAYOUT_VERSION {
            return None;
        }
        let slot = self.entries.get_mut(key)?;
        self.clock = self.clock.wrapping_add(1);
        slot.1 = self.clock;
        Some(slot.0)
    }

    fn insert(&mut self, key: LayoutCacheKey, page_count: usize) {
        if key.layout_version != LAYOUT_VERSION || page_count == 0 {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if let Some(slot) = self.entries.get_mut(&key) {
            *slot = (page_count, tick);
            return;
        }
        if self.entries.len() >= self.capacity
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, seen))| *seen)
                .map(|(k, _)| *k)
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(key, (page_count, tick));
    }

    fn ordered_entries(&self) -> Vec<(LayoutCacheKey, usize)> {
        let mut list: Vec<(u64, LayoutCacheKey, usize)> = self
            .entries
            .iter()
            .map(|(key, &(count, tick))| (tick, *key, count))
            .collect();
        list.sort_by_key(|(tick, ..)| *tick);
        list.into_iter()
            .map(|(_, key, count)| (key, count))
            .collect()
    }
}

/// Thread-safe bounded LRU cache of paginated chapter page counts.
#[derive(Clone)]
pub struct LayoutCache {
    inner: Arc<Mutex<LruEntries>>,
}

impl Default for LayoutCache {
    fn default() -> Self {
        Self::new(DEFAULT_LAYOUT_CACHE_CAPACITY)
    }
}

impl fmt::Debug for LayoutCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (len, capacity) = {
            let guard = self.inner.lock().expect("lock poisoned");
            (guard.entries.len(), guard.capacity)
        };
        f.debug_struct("LayoutCache")
            .field("len", &len)
            .field("capacity", &capacity)
            .finish()
    }
}

impl LayoutCache {
    /// Creates an empty cache retaining up to `capacity` chapter page-count entries.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LruEntries::new(capacity))),
        }
    }

    /// Returns the process-wide shared [`LayoutCache`].
    #[must_use]
    pub fn global() -> &'static Self {
        &GLOBAL_LAYOUT_CACHE
    }

    /// Looks up a cached chapter page count and refreshes its LRU recency.
    #[must_use]
    pub fn get(&self, key: &LayoutCacheKey) -> Option<usize> {
        self.inner.lock().expect("lock poisoned").get(key)
    }

    /// Records a chapter's page count under `key`, evicting the least-recently-used entry if full.
    pub fn insert(&self, key: LayoutCacheKey, page_count: usize) {
        self.inner
            .lock()
            .expect("lock poisoned")
            .insert(key, page_count);
    }

    /// Returns the number of cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock().expect("lock poisoned").entries.len()
    }

    /// Returns `true` when the cache holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes all cached entries.
    pub fn clear(&self) {
        let mut guard = self.inner.lock().expect("lock poisoned");
        guard.entries.clear();
        guard.clock = 0;
    }

    /// Serializes all entries currently in the cache into a portable binary blob.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let entries = self.inner.lock().expect("lock poisoned").ordered_entries();
        encode_cache_entries(&entries)
    }

    /// Deserializes a [`LayoutCache`] from bytes produced by [`to_bytes`](Self::to_bytes) or
    /// [`Book::save_layout_cache`].
    #[must_use]
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        let entries = decode_cache_entries(data)?;
        let cache = Self::new(entries.len().max(DEFAULT_LAYOUT_CACHE_CAPACITY));
        {
            let mut guard = cache.inner.lock().expect("lock poisoned");
            for (key, count) in entries {
                guard.insert(key, count);
            }
        }
        Some(cache)
    }

    /// Loads serialized entries into `self` and returns how many matching-version entries were
    /// inserted.
    pub fn load_bytes(&self, data: &[u8]) -> usize {
        let Some(entries) = decode_cache_entries(data) else {
            return 0;
        };
        let mut loaded = 0;
        let mut guard = self.inner.lock().expect("lock poisoned");
        for (key, count) in entries {
            if key.layout_version == LAYOUT_VERSION && count > 0 {
                guard.insert(key, count);
                loaded += 1;
            }
        }
        loaded
    }
}

fn encode_cache_entries(entries: &[(LayoutCacheKey, usize)]) -> Vec<u8> {
    let count = entries.len().min(MAX_DESERIALIZED_CACHE_ENTRIES);
    let mut out = Vec::with_capacity(12 + count * LAYOUT_CACHE_ENTRY_BYTES);
    out.extend_from_slice(LAYOUT_CACHE_MAGIC);
    out.extend_from_slice(&u32::try_from(count).unwrap_or(u32::MAX).to_le_bytes());
    for &(key, pages) in entries.iter().take(count) {
        out.extend_from_slice(&key.content_hash);
        out.extend_from_slice(&key.width_bits.to_le_bytes());
        out.extend_from_slice(&key.height_bits.to_le_bytes());
        out.extend_from_slice(&key.font_size_bits.to_le_bytes());
        out.extend_from_slice(&key.layout_version.to_le_bytes());
        out.extend_from_slice(&u64::try_from(pages).unwrap_or(u64::MAX).to_le_bytes());
    }
    out
}

fn decode_cache_entries(data: &[u8]) -> Option<Vec<(LayoutCacheKey, usize)>> {
    let magic = data.get(..8)?;
    if magic != LAYOUT_CACHE_MAGIC {
        return None;
    }
    let count_bytes: [u8; 4] = data.get(8..12)?.try_into().ok()?;
    let count = usize::try_from(u32::from_le_bytes(count_bytes))
        .ok()?
        .min(MAX_DESERIALIZED_CACHE_ENTRIES);
    let body = data.get(12..)?;
    if body.len() < count.checked_mul(LAYOUT_CACHE_ENTRY_BYTES)? {
        return None;
    }
    let (chunks, _) =
        body[..count * LAYOUT_CACHE_ENTRY_BYTES].as_chunks::<LAYOUT_CACHE_ENTRY_BYTES>();
    let mut entries = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let mut content_hash = [0_u8; 32];
        content_hash.copy_from_slice(&chunk[..32]);
        let width_bits = u32::from_le_bytes([chunk[32], chunk[33], chunk[34], chunk[35]]);
        let height_bits = u32::from_le_bytes([chunk[36], chunk[37], chunk[38], chunk[39]]);
        let font_size_bits = u32::from_le_bytes([chunk[40], chunk[41], chunk[42], chunk[43]]);
        let layout_version = u32::from_le_bytes([chunk[44], chunk[45], chunk[46], chunk[47]]);
        let pages_u64 = u64::from_le_bytes([
            chunk[48], chunk[49], chunk[50], chunk[51], chunk[52], chunk[53], chunk[54], chunk[55],
        ]);
        if let Ok(pages) = usize::try_from(pages_u64)
            && pages > 0
        {
            entries.push((
                LayoutCacheKey {
                    content_hash,
                    width_bits,
                    height_bits,
                    font_size_bits,
                    layout_version,
                },
                pages,
            ));
        }
    }
    Some(entries)
}

fn push_len_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn push_toc_digest(buf: &mut Vec<u8>, entries: &[TocEntry], depth: usize) {
    if depth > MAX_TOC_DEPTH {
        return;
    }
    buf.extend_from_slice(
        &u64::try_from(entries.len())
            .unwrap_or(u64::MAX)
            .to_le_bytes(),
    );
    for entry in entries {
        push_len_bytes(buf, entry.title.as_bytes());
        match &entry.href {
            Some(href) => {
                buf.push(1);
                push_len_bytes(buf, href.as_bytes());
            }
            None => buf.push(0),
        }
        buf.push(u8::from(entry.collapsed));
        push_toc_digest(buf, &entry.children, depth + 1);
    }
}

fn compute_chapter_hashes(builder: &BookBuilder) -> (Vec<[u8; 32]>, Vec<bool>) {
    let mut meta_buf = Vec::with_capacity(256);
    match builder.source_fingerprint {
        Some(fp) => {
            meta_buf.push(1);
            meta_buf.extend_from_slice(&fp);
        }
        None => meta_buf.push(0),
    }
    push_len_bytes(&mut meta_buf, format_name(builder.format).as_bytes());
    meta_buf.extend_from_slice(
        &u64::try_from(builder.chapters.len())
            .unwrap_or(u64::MAX)
            .to_le_bytes(),
    );
    for chapter in &builder.chapters {
        push_len_bytes(&mut meta_buf, normalize_name(chapter.base()).as_bytes());
    }
    for (key, value) in &builder.metadata {
        push_len_bytes(&mut meta_buf, format!("{key:?}").as_bytes());
        push_len_bytes(&mut meta_buf, value.as_bytes());
    }
    push_toc_digest(&mut meta_buf, &builder.toc, 0);
    for (label, href) in &builder.page_list {
        push_len_bytes(&mut meta_buf, label.as_bytes());
        push_len_bytes(&mut meta_buf, href.as_bytes());
    }
    if builder.source_fingerprint.is_none()
        && let Some(archive) = &builder.resources
    {
        let mut names = archive.names();
        names.sort();
        meta_buf.extend_from_slice(&u64::try_from(names.len()).unwrap_or(u64::MAX).to_le_bytes());
        for name in names {
            push_len_bytes(&mut meta_buf, name.as_bytes());
        }
    }
    let book_meta_hash = sha256(&meta_buf);
    let has_fingerprint = builder.source_fingerprint.is_some();

    let mut hashes = Vec::with_capacity(builder.chapters.len());
    let mut global_flags = Vec::with_capacity(builder.chapters.len());
    for (index, chapter) in builder.chapters.iter().enumerate() {
        let mut ch_buf = Vec::with_capacity(128);
        if let Some(source) = chapter.ready_source() {
            ch_buf.extend_from_slice(b"ready");
            if let Some(fp) = builder.source_fingerprint {
                ch_buf.push(1);
                ch_buf.extend_from_slice(&fp);
            } else {
                ch_buf.push(0);
            }
            push_len_bytes(&mut ch_buf, format_name(builder.format).as_bytes());
            ch_buf.extend_from_slice(&u64::try_from(index).unwrap_or(u64::MAX).to_le_bytes());
            ch_buf.push(match source.syntax {
                Syntax::Html => 0,
                Syntax::Xhtml => 1,
            });
            push_len_bytes(&mut ch_buf, normalize_name(&source.base).as_bytes());
            push_len_bytes(&mut ch_buf, source.html.as_bytes());
            ch_buf.extend_from_slice(
                &u64::try_from(source.css.len())
                    .unwrap_or(u64::MAX)
                    .to_le_bytes(),
            );
            for css in &source.css {
                push_len_bytes(&mut ch_buf, css.as_bytes());
            }
            match source.page {
                PageSizing::Layout => ch_buf.push(0),
                PageSizing::Document => ch_buf.push(1),
                PageSizing::Fixed { width, height } => {
                    ch_buf.push(2);
                    ch_buf.extend_from_slice(&canonical_f32_bits(width).to_le_bytes());
                    ch_buf.extend_from_slice(&canonical_f32_bits(height).to_le_bytes());
                }
            }
            hashes.push(sha256(&ch_buf));
            global_flags.push(true);
        } else {
            ch_buf.extend_from_slice(b"deferred");
            ch_buf.extend_from_slice(&book_meta_hash);
            ch_buf.extend_from_slice(&u64::try_from(index).unwrap_or(u64::MAX).to_le_bytes());
            push_len_bytes(&mut ch_buf, normalize_name(chapter.base()).as_bytes());
            hashes.push(sha256(&ch_buf));
            global_flags.push(has_fingerprint);
        }
    }
    (hashes, global_flags)
}

/// What all layouts of a book share.
struct Shared {
    format: DocumentFormat,
    chapters: Vec<Chapter>,
    chapter_hashes: Vec<[u8; 32]>,
    uses_global_cache: Vec<bool>,
    documents: Vec<OnceLock<Arc<Document>>>,
    /// Chapters by their path.
    paths: HashMap<String, usize>,
    resources: Arc<Resources>,
    toc: Vec<TocEntry>,
    page_list: Vec<(String, String)>,
    metadata: Vec<(MetadataKey, String)>,
}

impl Shared {
    /// Returns a chapter, which is read the first time.
    fn document(&self, chapter: usize) -> Option<&Arc<Document>> {
        let own = self.chapters.get(chapter)?;
        let document = self.documents.get(chapter)?.get_or_init(|| {
            let source = own.load().unwrap_or_else(|error| {
                let base = own.base();
                self.resources
                    .diagnostics
                    .warn(format!("chapter {base} is missing: {error}"));
                HtmlSource::new("", base)
            });
            Arc::new(Document::new(&source, &self.resources))
        });
        Some(document)
    }
}

/// One or more HTML files that are read as one document.
///
/// Chapters are parsed and laid out when a page of them is first needed, several at a time if many
/// are needed. [`PagedDocument::with_layout`] shares everything but the pages.
pub struct Book {
    shared: Arc<Shared>,
    layout: Layout,
    reader: ReaderCss,
    /// The lock of a chapter is held while it is laid out, so that this happens once.
    layouts: Vec<Mutex<Option<Arc<ChapterLayout>>>>,
    pages: Cache<usize, PageContent>,
    /// Labels of a printed edition with the pages on which they start.
    labels: OnceLock<Vec<(usize, String)>>,
    /// Optional caller-supplied or deserialized [`LayoutCache`] layered ahead of [`LayoutCache::global`].
    explicit_cache: Option<LayoutCache>,
}

impl fmt::Debug for Book {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Book")
            .field("format", &self.shared.format)
            .field("chapters", &self.shared.chapters.len())
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

impl Book {
    pub(super) fn from_builder(builder: BookBuilder, options: &OpenOptions) -> Self {
        let (chapter_hashes, uses_global_cache) = compute_chapter_hashes(&builder);
        let mut paths = HashMap::new();
        for (index, chapter) in builder.chapters.iter().enumerate() {
            paths.entry(normalize_name(chapter.base())).or_insert(index);
        }
        let shared = Shared {
            format: builder.format,
            documents: builder.chapters.iter().map(|_| OnceLock::new()).collect(),
            chapters: builder.chapters,
            chapter_hashes,
            uses_global_cache,
            paths,
            resources: Arc::new(Resources::new(builder.resources, options)),
            toc: builder.toc,
            page_list: builder.page_list,
            metadata: builder.metadata,
        };
        Self::with_shared(Arc::new(shared), options.layout.clone(), None)
    }

    fn with_shared(
        shared: Arc<Shared>,
        layout: Layout,
        explicit_cache: Option<LayoutCache>,
    ) -> Self {
        Self {
            reader: ReaderCss::new(&layout.user_css, &shared.resources),
            layouts: shared.chapters.iter().map(|_| Mutex::new(None)).collect(),
            pages: Cache::new(shared.resources.limits.max_cache),
            labels: OnceLock::new(),
            explicit_cache,
            shared,
            layout,
        }
    }

    /// Attaches a dedicated [`LayoutCache`] instance to this book.
    #[must_use]
    pub fn with_cache(mut self, cache: LayoutCache) -> Self {
        self.explicit_cache = Some(cache);
        self
    }

    /// Restores cached chapter page counts serialized by [`save_layout_cache`](Self::save_layout_cache)
    /// so `page_count` and [`go_to_page`](Self::go_to_page) resolve without re-laying-out untouched
    /// chapters.
    #[must_use]
    pub fn with_layout_cache(mut self, data: &[u8]) -> Self {
        let cache = self.explicit_cache.take().unwrap_or_default();
        cache.load_bytes(data);
        LayoutCache::global().load_bytes(data);
        self.explicit_cache = Some(cache);
        self
    }

    /// Loads serialized [`LayoutCache`] bytes into this book's active cache and returns how many
    /// entries matched the current layout schema version.
    pub fn load_layout_cache(&self, data: &[u8]) -> usize {
        let loaded_global = LayoutCache::global().load_bytes(data);
        if let Some(cache) = &self.explicit_cache {
            cache.load_bytes(data)
        } else {
            loaded_global
        }
    }

    /// Serializes all known chapter page-count entries for this book's current layout.
    #[must_use]
    pub fn save_layout_cache(&self) -> Vec<u8> {
        let mut entries = Vec::with_capacity(self.chapter_count());
        for chapter in 0..self.chapter_count() {
            if let (Some(key), Some(count)) = (
                self.chapter_cache_key(chapter),
                self.cached_page_count(chapter),
            ) {
                entries.push((key, count));
            }
        }
        encode_cache_entries(&entries)
    }

    /// Resolves a 0-based document `page` to `(chapter_index, page_in_chapter)`, laying out only
    /// the target chapter while using [`LayoutCache`] counts for untouched chapters.
    ///
    /// # Errors
    ///
    /// Returns [`PageError::NoSuchPage`] if `page` is out of range, or [`PageError::Cancelled`]
    /// if `cancel` stops layout of the target chapter.
    pub fn go_to_page(
        &self,
        page: usize,
        cancel: &CancelToken,
    ) -> Result<(usize, usize), PageError> {
        let (chapter, own_page) = self.locate(page, cancel)?;
        let missing = || PageError::NoSuchPage(page);
        let layout = self.chapter(chapter, cancel)?.ok_or_else(missing)?;
        if own_page < layout.page_count() {
            return Ok((chapter, own_page));
        }
        // Self-heal if an external cache blob held an outdated count for this chapter.
        let (chapter, own_page) = self.locate(page, cancel)?;
        let layout = self.chapter(chapter, cancel)?.ok_or_else(missing)?;
        if own_page < layout.page_count() {
            Ok((chapter, own_page))
        } else {
            Err(missing())
        }
    }

    fn chapter_cache_key(&self, chapter: usize) -> Option<LayoutCacheKey> {
        let base_hash = *self.shared.chapter_hashes.get(chapter)?;
        let content_hash = if self.layout.user_css.is_empty() && self.layout.document_css {
            base_hash
        } else {
            let mut buf = Vec::with_capacity(33 + self.layout.user_css.len());
            buf.extend_from_slice(&base_hash);
            buf.push(u8::from(self.layout.document_css));
            buf.extend_from_slice(self.layout.user_css.as_bytes());
            sha256(&buf)
        };
        Some(LayoutCacheKey::new(
            content_hash,
            self.layout.width,
            self.layout.height,
            self.layout.font_size,
        ))
    }

    fn cached_page_count(&self, chapter: usize) -> Option<usize> {
        if let Some(known) = self
            .layouts
            .get(chapter)?
            .lock()
            .expect("lock poisoned")
            .as_ref()
            .map(|layout| layout.page_count())
        {
            return Some(known);
        }
        let key = self.chapter_cache_key(chapter)?;
        if let Some(cache) = &self.explicit_cache
            && let Some(count) = cache.get(&key)
        {
            return Some(count);
        }
        if self
            .shared
            .uses_global_cache
            .get(chapter)
            .copied()
            .unwrap_or(false)
        {
            return LayoutCache::global().get(&key);
        }
        None
    }

    fn store_cached_page_count(&self, chapter: usize, page_count: usize) {
        let Some(key) = self.chapter_cache_key(chapter) else {
            return;
        };
        if let Some(cache) = &self.explicit_cache {
            cache.insert(key, page_count);
        }
        if self
            .shared
            .uses_global_cache
            .get(chapter)
            .copied()
            .unwrap_or(false)
        {
            LayoutCache::global().insert(key, page_count);
        }
    }

    /// Returns the number of chapters.
    #[must_use]
    pub fn chapter_count(&self) -> usize {
        self.shared.chapters.len()
    }

    /// Returns the pages of a chapter. The chapters before it are laid out first.
    ///
    /// # Errors
    ///
    /// Returns [`PageError::Cancelled`] when `cancel` stops the work.
    pub fn chapter_pages(
        &self,
        chapter: usize,
        cancel: &CancelToken,
    ) -> Result<Range<usize>, PageError> {
        let end = (chapter + 1).min(self.chapter_count());
        let counts = self.counts(0..end, cancel)?;
        let total = counts.iter().sum::<usize>();
        let own = counts.get(chapter).copied().unwrap_or(0);
        Ok(total - own..total)
    }

    /// Returns a bookmark for the start of a page, which [`find_bookmark`](Self::find_bookmark)
    /// finds in any layout of the book. `None` if there is no such page.
    #[must_use]
    pub fn bookmark(&self, page: usize) -> Option<Bookmark> {
        let (chapter, page) = self.locate(page, &CancelToken::new()).ok()?;
        let layout = self.chapter(chapter, &CancelToken::new()).ok()??;
        let (node, offset) = layout.first_on(page).unwrap_or((NodeId::DOCUMENT, 0));
        Some(Bookmark {
            chapter,
            node: node.0,
            offset,
        })
    }

    /// Returns the page that shows the place of a bookmark, or `None` if the chapter does not
    /// exist.
    #[must_use]
    pub fn find_bookmark(&self, bookmark: &Bookmark) -> Option<usize> {
        let cancel = CancelToken::new();
        let layout = self.chapter(bookmark.chapter, &cancel).ok()??;
        let first = self.chapter_pages(bookmark.chapter, &cancel).ok()?.start;
        let place = layout.place(NodeId(bookmark.node), bookmark.offset);
        Some(first + place.map_or(0, |place| place.page))
    }

    /// Returns the layout of a chapter, or `None` if there is no such chapter.
    fn chapter(
        &self,
        chapter: usize,
        cancel: &CancelToken,
    ) -> Result<Option<Arc<ChapterLayout>>, Cancelled> {
        let Some(place) = self.layouts.get(chapter) else {
            return Ok(None);
        };
        let mut place = place.lock().expect("lock poisoned");
        if let Some(known) = &*place {
            return Ok(Some(Arc::clone(known)));
        }
        let Some(document) = self.shared.document(chapter) else {
            return Ok(None);
        };
        let layout = Arc::new(ChapterLayout::new(
            Arc::clone(document),
            &self.reader,
            &self.layout,
            Arc::clone(&self.shared.resources),
            cancel,
        )?);
        let page_count = layout.page_count();
        *place = Some(Arc::clone(&layout));
        drop(place);
        self.store_cached_page_count(chapter, page_count);
        Ok(Some(layout))
    }

    /// Lays out chapters (or reads their cached page counts) and returns their numbers of pages.
    fn counts(
        &self,
        chapters: Range<usize>,
        cancel: &CancelToken,
    ) -> Result<Vec<usize>, Cancelled> {
        let count = |chapter: usize| {
            cancel.check()?;
            if let Some(known) = self.cached_page_count(chapter) {
                return Ok(known);
            }
            let layout = self.chapter(chapter, cancel)?;
            Ok(layout.map_or(0, |layout| layout.page_count()))
        };
        if chapters.len() <= 1 {
            return chapters.map(count).collect();
        }
        chapters.into_par_iter().map(count).collect()
    }

    /// Finds the chapter of a page and the number of the page in it.
    fn locate(&self, page: usize, cancel: &CancelToken) -> Result<(usize, usize), PageError> {
        let mut rest = page;
        let (mut start, mut batch) = (0, 1);
        while start < self.chapter_count() {
            let end = (start + batch).min(self.chapter_count());
            for (index, count) in self.counts(start..end, cancel)?.into_iter().enumerate() {
                if rest < count {
                    return Ok((start + index, rest));
                }
                rest -= count;
            }
            start = end;
            batch = (batch * 2).min(MAX_BATCH);
        }
        Err(PageError::NoSuchPage(page))
    }

    fn content(&self, page: usize, cancel: &CancelToken) -> Result<Arc<PageContent>, PageError> {
        if let Some(known) = self.pages.get(&page) {
            return Ok(known);
        }
        let (chapter, own_page) = self.go_to_page(page, cancel)?;
        let missing = || PageError::NoSuchPage(page);
        let layout = self.chapter(chapter, cancel)?.ok_or_else(missing)?;
        let pages = if layout.shows_page_count() {
            self.page_count(cancel)?
        } else {
            0
        };
        let numbers = PageNumbers {
            page: page + 1,
            pages,
        };
        let content = layout
            .paint(own_page, numbers, cancel)?
            .ok_or_else(missing)?;
        let cost = content.list.len() * EVENT_BYTES + 1024;
        Ok(self.pages.insert(page, Arc::new(content), cost))
    }

    /// Returns the place of an element in a chapter, or the start of the chapter.
    fn destination(
        &self,
        chapter: usize,
        id: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<Destination, PageError> {
        let first = self.chapter_pages(chapter, cancel)?.start;
        let node = id
            .filter(|id| !id.is_empty())
            .and_then(|id| self.shared.document(chapter)?.find_id(id));
        let place = match node {
            Some(node) => self
                .chapter(chapter, cancel)?
                .and_then(|layout| layout.place(node, 0)),
            None => None,
        };
        Ok(match place {
            Some(place) => position(first + place.page, place.x, place.y),
            None => position(first, 0.0, 0.0),
        })
    }

    /// Finds where an address leads. `chapter` is the one that it was found in, if any.
    fn target(
        &self,
        address: &str,
        chapter: Option<usize>,
        cancel: &CancelToken,
    ) -> Result<LinkTarget, PageError> {
        let (file, id) = uri::split_fragment(address);
        let found = if file.is_empty() {
            chapter
        } else {
            match uri::resolve("", address) {
                Some(path) => self.shared.paths.get(&path).copied(),
                None => return Ok(LinkTarget::Uri(address.to_owned())),
            }
        };
        Ok(match found {
            Some(chapter) => LinkTarget::Internal(self.destination(chapter, id, cancel)?),
            None => LinkTarget::File {
                path: uri::resolve("", file).unwrap_or_default(),
                destination: id.map(|id| Box::new(LinkTarget::Named(id.to_owned()))),
            },
        })
    }

    fn toc_items(&self, entries: &[TocEntry], depth: usize) -> Vec<OutlineItem> {
        if depth > MAX_TOC_DEPTH {
            return Vec::new();
        }
        let cancel = CancelToken::new();
        entries
            .iter()
            .map(|entry| {
                let target = entry
                    .href
                    .as_ref()
                    .and_then(|href| self.target(href, None, &cancel).ok());
                OutlineItem {
                    title: entry.title.clone(),
                    target,
                    open: !entry.collapsed,
                    children: self.toc_items(&entry.children, depth + 1),
                    ..blank_item()
                }
            })
            .collect()
    }

    /// Makes a table of contents from the headings.
    fn headings(&self) -> Vec<OutlineItem> {
        let cancel = CancelToken::new();
        let Ok(counts) = self.counts(0..self.chapter_count(), &cancel) else {
            return Vec::new();
        };
        let mut top: Vec<OutlineItem> = Vec::new();
        // Headings that later ones may still belong to.
        let mut open: Vec<(u8, OutlineItem)> = Vec::new();
        let close = |open: &mut Vec<(u8, OutlineItem)>, top: &mut Vec<OutlineItem>, level: u8| {
            while let Some((_, item)) = open.pop_if(|(own, _)| *own >= level) {
                match open.last_mut() {
                    Some((_, parent)) => parent.children.push(item),
                    None => top.push(item),
                }
            }
        };
        let mut first = 0;
        for (chapter, count) in counts.into_iter().enumerate() {
            let layout = self.chapter(chapter, &cancel).ok().flatten();
            let document = self.shared.document(chapter);
            if let (Some(layout), Some(document)) = (layout, document) {
                for heading in document.headings() {
                    close(&mut open, &mut top, heading.level);
                    let place = layout.place(heading.node, 0);
                    let target = place.map(|place| {
                        LinkTarget::Internal(position(first + place.page, place.x, place.y))
                    });
                    let item = OutlineItem {
                        title: heading.title,
                        target,
                        open: heading.level < 2,
                        ..blank_item()
                    };
                    open.push((heading.level, item));
                }
            }
            first += count;
        }
        close(&mut open, &mut top, 0);
        top
    }
}

const fn format_name(format: DocumentFormat) -> &'static str {
    match format {
        DocumentFormat::Epub => "EPUB",
        DocumentFormat::Html => "HTML",
        DocumentFormat::Xhtml => "XHTML",
        DocumentFormat::Fb2 => "FictionBook 2",
        DocumentFormat::Markdown => "Markdown",
        DocumentFormat::Mobi => "Mobipocket",
        DocumentFormat::Text => "Plain text",
        DocumentFormat::Docx => "Word document",
        DocumentFormat::Xlsx => "Excel workbook",
        DocumentFormat::Pptx => "PowerPoint presentation",
        DocumentFormat::Hwpx => "Hancom Office document",
        DocumentFormat::Odt => "OpenDocument text",
        DocumentFormat::Ods => "OpenDocument spreadsheet",
        DocumentFormat::Odp => "OpenDocument presentation",
        _ => "Document",
    }
}

/// An entry without a title.
const fn blank_item() -> OutlineItem {
    OutlineItem {
        title: String::new(),
        target: None,
        open: false,
        bold: false,
        italic: false,
        color: None,
        children: Vec::new(),
    }
}

const fn position(page: usize, x: f32, y: f32) -> Destination {
    Destination {
        page,
        view: DestinationView::Position {
            x: Some(x),
            y: Some(y),
            zoom: None,
        },
    }
}

impl PagedDocument for Book {
    fn format(&self) -> DocumentFormat {
        self.shared.format
    }

    fn page_count(&self, cancel: &CancelToken) -> Result<usize, PageError> {
        Ok(self.counts(0..self.chapter_count(), cancel)?.iter().sum())
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        let cancel = CancelToken::new();
        let (chapter, own_page) = self.go_to_page(page, &cancel)?;
        self.chapter(chapter, &cancel)?
            .and_then(|layout| layout.page_size(own_page))
            .ok_or(PageError::NoSuchPage(page))
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        if options.parts == PageParts::Annotations {
            let (width, height) = self.page_size(page)?;
            let bounds = Rect::new(0.0, 0.0, width, height);
            return Ok(Arc::new(DisplayList::builder(bounds).finish()));
        }
        Ok(Arc::clone(&self.content(page, &options.cancel)?.list))
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        let cancel = CancelToken::new();
        let content = self.content(page, &cancel)?;
        let (chapter, _) = self.locate(page, &cancel)?;
        content
            .links
            .iter()
            .map(|link| {
                Ok(Link {
                    areas: link.areas.clone(),
                    target: self.target(&link.address, Some(chapter), &cancel)?,
                    description: link.title.clone(),
                })
            })
            .collect()
    }

    fn outline(&self) -> Vec<OutlineItem> {
        if self.shared.toc.is_empty() {
            self.headings()
        } else {
            self.toc_items(&self.shared.toc, 0)
        }
    }

    fn page_label(&self, page: usize) -> Option<String> {
        if self.shared.page_list.is_empty() {
            return None;
        }
        let labels = self.labels.get_or_init(|| {
            let cancel = CancelToken::new();
            let mut labels: Vec<(usize, String)> = self
                .shared
                .page_list
                .iter()
                .filter_map(|(label, href)| match self.target(href, None, &cancel) {
                    Ok(LinkTarget::Internal(place)) => Some((place.page, label.clone())),
                    _ => None,
                })
                .collect();
            labels.sort_by_key(|(page, _)| *page);
            labels
        });
        let after = labels.partition_point(|(own, _)| *own <= page);
        let (_, label) = labels.get(after.checked_sub(1)?)?;
        Some(label.clone())
    }

    fn named_destination(&self, name: &str) -> Option<Destination> {
        let cancel = CancelToken::new();
        let (file, id) = uri::split_fragment(name);
        let path = uri::resolve("", file).filter(|_| !file.is_empty());
        if let Some(&chapter) = path.and_then(|path| self.shared.paths.get(&path)) {
            return self.destination(chapter, id, &cancel).ok();
        }
        let id = id.unwrap_or(name);
        let chapter = (0..self.chapter_count()).find(|&chapter| {
            let document = self.shared.document(chapter);
            document.is_some_and(|document| document.find_id(id).is_some())
        })?;
        self.destination(chapter, Some(id), &cancel).ok()
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        let known = self.shared.metadata.iter().find(|(own, _)| *own == key);
        if let Some((_, value)) = known {
            return Some(value.clone());
        }
        if key == MetadataKey::Format {
            return Some(format_name(self.shared.format).to_owned());
        }
        // One chapter of many says little about the whole book.
        if self.chapter_count() != 1 {
            return None;
        }
        let document = self.shared.document(0)?;
        match key {
            MetadataKey::Title => document.title(),
            MetadataKey::Author => document.meta("author"),
            MetadataKey::Subject => document.meta("description"),
            MetadataKey::Keywords => document.meta("keywords"),
            MetadataKey::Creator => document.meta("generator"),
            MetadataKey::CreationDate => document
                .meta("dcterms.created")
                .or_else(|| document.meta("date")),
            MetadataKey::ModificationDate => document.meta("dcterms.modified"),
            MetadataKey::Language => document.language(),
            _ => None,
        }
    }

    fn with_layout(&self, layout: &Layout) -> Option<Arc<dyn PagedDocument>> {
        let book = Self::with_shared(
            Arc::clone(&self.shared),
            layout.clone(),
            self.explicit_cache.clone(),
        );
        Some(Arc::new(book))
    }

    fn take_warnings(&self) -> Vec<String> {
        self.shared.resources.diagnostics.take()
    }
}

/// A place in a [`Book`] that does not depend on its layout.
///
/// It can be stored as text, and stays valid as long as the file does not change.
///
/// # Examples
///
/// ```
/// use rupdf_reflow::html::Bookmark;
///
/// let bookmark: Bookmark = "2:140:57".parse()?;
/// assert_eq!(bookmark.to_string(), "2:140:57");
/// # Ok::<(), rupdf_reflow::html::ParseBookmarkError>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bookmark {
    chapter: usize,
    node: u32,
    /// Bytes of the text of the node that come before.
    offset: usize,
}

impl fmt::Display for Bookmark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.chapter, self.node, self.offset)
    }
}

impl FromStr for Bookmark {
    type Err = ParseBookmarkError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = text.split(':');
        let mut next = || parts.next().ok_or(ParseBookmarkError);
        let bookmark = Self {
            chapter: next()?.parse().map_err(|_| ParseBookmarkError)?,
            node: next()?.parse().map_err(|_| ParseBookmarkError)?,
            offset: next()?.parse().map_err(|_| ParseBookmarkError)?,
        };
        match parts.next() {
            Some(_) => Err(ParseBookmarkError),
            None => Ok(bookmark),
        }
    }
}

/// The error for text that is not a [`Bookmark`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParseBookmarkError;

impl fmt::Display for ParseBookmarkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid bookmark")
    }
}

impl Error for ParseBookmarkError {}

#[cfg(test)]
mod tests {
    use rupdf_core::archive::MemoryArchive;
    use rupdf_display::{Event, MetatextKind, StructureRole};

    use super::super::testing::{book, options, page_text, text_of};
    use super::*;

    fn text(html: &str, width: f32, height: f32) -> Vec<(String, i32, i32)> {
        page_text(&book(html, width, height), 0)
    }

    fn at(text: &str, x: i32, y: i32) -> (String, i32, i32) {
        (text.to_owned(), x, y)
    }

    #[test]
    fn lines_break_at_the_edge_of_the_page() {
        // Ten letters fit into a line. The first baseline is 8 points below the margin.
        let found = text("<div>aaaa bbbb cccc</div>", 70.0, 100.0);
        assert_eq!(found, [at("aaaa bbbb", 10, 18), at("cccc", 10, 28)]);
    }

    #[test]
    fn margins_collapse() {
        let found = text("<p>a</p><div><p>b</p></div>", 70.0, 100.0);
        assert_eq!(found, [at("a", 10, 28), at("b", 10, 48)]);
    }

    #[test]
    fn text_flows_around_floats() {
        let html = "<div style='float:left;width:20pt;height:10pt'></div>aaaa bbbb";
        let found = text(html, 70.0, 100.0);
        assert_eq!(found, [at("aaaa", 30, 18), at("bbbb", 10, 28)]);
    }

    #[test]
    fn right_to_left_text_starts_at_the_right() {
        let found = text("<div dir='rtl'>\u{5d0}\u{5d1}</div>", 70.0, 100.0);
        assert_eq!(
            found.first().map(|found| (found.1, found.2)),
            Some((50, 18))
        );
    }

    #[test]
    fn cells_and_flexible_boxes_stand_beside_each_other() {
        let table = "<table style='border-spacing:0'><tr>\
            <td style='padding:0'>aa<td style='padding:0'>b</table>";
        assert_eq!(
            text(table, 220.0, 100.0),
            [at("aa", 10, 18), at("b", 20, 18)]
        );
        let flex = "<div style='display:flex;gap:5pt'><div>aa</div><div>b</div></div>";
        assert_eq!(
            text(flex, 220.0, 100.0),
            [at("aa", 10, 18), at("b", 25, 18)]
        );
    }

    #[test]
    fn words_are_hyphenated_and_the_hyphen_is_marked() {
        let html = "<div lang='en' style='hyphens:auto'>hyphenation</div>";
        let book = book(html, 60.0, 100.0);
        assert_eq!(
            page_text(&book, 0),
            [at("hyphen", 10, 18), at("-", 40, 18), at("ation", 10, 28)]
        );
        let list = book
            .display_list(0, &PageOptions::default())
            .expect("the page exists");
        assert!(list.events().any(|event| matches!(
            event,
            Event::BeginMetatext {
                kind: MetatextKind::ActualText,
                ..
            }
        )));
    }

    #[test]
    fn no_line_of_a_paragraph_is_left_alone() {
        // Eight lines fit on a page, but one of nine must not stand alone on the next.
        let html = format!("<div>{}</div>", ["a"; 9].join("<br>"));
        let book = book(&html, 70.0, 100.0);
        assert_eq!(book.page_count(&CancelToken::new()).ok(), Some(2));
        assert_eq!(page_text(&book, 0).len(), 7);
        assert_eq!(page_text(&book, 1), [at("a", 10, 18), at("a", 10, 28)]);
    }

    #[test]
    fn a_layout_without_height_gives_one_page() {
        let html = "<div>a</div>".repeat(100);
        let book = book(&html, 70.0, 0.0);
        assert_eq!(book.page_count(&CancelToken::new()).ok(), Some(1));
        assert_eq!(book.page_size(0).ok(), Some((70.0, 1020.0)));
    }

    #[test]
    fn margin_boxes_count_pages() {
        let html = "<style>@page { @bottom-left { content: counter(page) '/' counter(pages) } }\
            </style><div>a</div><div style='break-before:page'>b</div>";
        let found = page_text(&book(html, 220.0, 100.0), 1);
        // The box is as high as the margin, with the text in its middle.
        assert!(found.contains(&at("2/2", 10, 98)), "{found:?}");
        assert!(found.contains(&at("b", 10, 18)), "{found:?}");
    }

    #[test]
    fn links_lead_to_other_chapters() {
        let mut archive = MemoryArchive::new();
        archive.insert("style.css", Vec::from(*b"div { break-before: page }"));
        let one = "<a href='two.html#x'>ab</a> <a href='https://example.org/'>web</a>";
        let two = "<link rel=stylesheet href=style.css>a<div>b</div><div id=x>c</div>";
        let book = Book::builder(DocumentFormat::Epub)
            .chapter(HtmlSource::new(one, "one.html"))
            .chapter(HtmlSource::new(two, "two.html"))
            .resources(Arc::new(archive))
            .build(&options(220.0, 100.0));
        let links = book.links(0).expect("the page exists");
        assert_eq!(
            links[0].target,
            LinkTarget::Internal(position(3, 10.0, 10.0))
        );
        assert_eq!(
            links[0].areas[0].bounds(),
            Rect::new(10.0, 10.0, 20.0, 20.0)
        );
        assert_eq!(
            links[1].target,
            LinkTarget::Uri("https://example.org/".to_owned())
        );
        assert_eq!(book.named_destination("x").map(|place| place.page), Some(3));
        assert!(matches!(book.page_size(4), Err(PageError::NoSuchPage(4))));
    }

    #[test]
    fn bookmarks_survive_a_new_layout() {
        let html = (0..40)
            .map(|index| format!("<div>word{index}</div>"))
            .collect::<String>();
        let small = book(&html, 70.0, 100.0);
        let bookmark = small.bookmark(3).expect("the page exists");
        let bookmark: Bookmark = bookmark.to_string().parse().expect("it was just written");
        let large = book(&html, 70.0, 220.0);
        let page = large.find_bookmark(&bookmark).expect("the chapter exists");
        let first = &page_text(&small, 3)[0].0;
        assert_eq!(page, 1);
        assert!(
            page_text(&large, page)
                .iter()
                .any(|found| found.0 == *first)
        );
        assert!("1:2".parse::<Bookmark>().is_err());
    }

    #[test]
    fn headings_make_an_outline() {
        let book = book("<h1>A</h1><h2>B</h2><h2>C</h2><h1>D</h1>", 220.0, 400.0);
        let outline = book.outline();
        let titles: Vec<&str> = outline.iter().map(|item| item.title.as_str()).collect();
        assert_eq!(titles, ["A", "D"]);
        assert_eq!(outline[0].children.len(), 2);
    }

    #[test]
    fn a_chapter_that_cannot_be_read_is_empty() {
        let book = Book::builder(DocumentFormat::Epub)
            .chapter(Chapter::deferred("one.html", || {
                Err(crate::ReflowError::Corrupt("test"))
            }))
            .build(&options(70.0, 100.0));
        assert_eq!(book.page_count(&CancelToken::new()).ok(), Some(1));
        assert_eq!(book.take_warnings().len(), 1);
    }

    #[test]
    fn grid_tracks_place_items_in_columns() {
        let grid = "<div style='display:grid;grid-template-columns:30pt 40pt;column-gap:5pt'>\
            <div>aa</div><div>b</div></div>";
        assert_eq!(
            text(grid, 220.0, 100.0),
            [at("aa", 10, 18), at("b", 45, 18)]
        );
    }

    #[test]
    fn with_layout_changes_user_and_document_css() {
        let html = "<style>div { margin-left: 30pt }</style><div>a</div>";
        let first = book(html, 220.0, 100.0);
        assert_eq!(page_text(&first, 0), [at("a", 40, 18)]);
        let next = Layout {
            width: 220.0,
            height: 100.0,
            font_size: 10.0,
            user_css: "@page { margin: 10pt }".to_owned(),
            document_css: false,
        };
        let second = first.with_layout(&next).expect("reflowable");
        let list = second
            .display_list(0, &PageOptions::default())
            .expect("the page exists");
        assert_eq!(text_of(&list), [at("a", 10, 18)]);
    }

    #[test]
    fn structure_roles_and_page_labels_are_reported() {
        let book = Book::builder(DocumentFormat::Epub)
            .chapter(HtmlSource::new("<h1>Title</h1><p>Body</p>", "ch1.html"))
            .chapter(HtmlSource::new("<p>Next</p>", "ch2.html"))
            .page_list(vec![
                ("i".to_owned(), "ch1.html".to_owned()),
                ("ii".to_owned(), "ch2.html".to_owned()),
            ])
            .build(&options(220.0, 100.0));
        assert_eq!(book.page_label(0).as_deref(), Some("i"));
        assert_eq!(book.page_label(1).as_deref(), Some("ii"));
        let list = book
            .display_list(0, &PageOptions::default())
            .expect("the page exists");
        let roles: Vec<StructureRole> = list
            .events()
            .filter_map(|event| match event {
                Event::BeginStructure { role, .. } => *role,
                _ => None,
            })
            .collect();
        assert!(roles.contains(&StructureRole::H1));
        assert!(roles.contains(&StructureRole::Paragraph));
    }

    fn ttf_with_advance(advance: u16, family: &str) -> Vec<u8> {
        const RANGES: [(u32, u32); 2] = [(0x20, 0x7e), (0x400, 0x4ff)];
        let count: u32 = 1 + RANGES
            .iter()
            .map(|(first, last)| last - first + 1)
            .sum::<u32>();
        let count = u16::try_from(count).expect("few glyphs");
        let mut cmap = Vec::new();
        for value in [0_u16, 1, 3, 10, 0, 12, 12, 0] {
            cmap.extend(value.to_be_bytes());
        }
        let groups = u32::try_from(RANGES.len()).expect("few ranges");
        for value in [16 + groups * 12, 0, groups] {
            cmap.extend(value.to_be_bytes());
        }
        let mut glyph = 1;
        for (first, last) in RANGES {
            for value in [first, last, glyph] {
                cmap.extend(value.to_be_bytes());
            }
            glyph += last - first + 1;
        }
        let mut head = vec![0; 54];
        head[1] = 1;
        head[12..16].copy_from_slice(&0x5f0f_3cf5_u32.to_be_bytes());
        head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
        head[51] = 1;
        let mut hhea = vec![0; 36];
        hhea[1] = 1;
        hhea[4..6].copy_from_slice(&800_i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
        hhea[34..36].copy_from_slice(&count.to_be_bytes());
        let mut maxp = vec![0; 32];
        maxp[1] = 1;
        maxp[4..6].copy_from_slice(&count.to_be_bytes());
        maxp[15] = 2;
        let utf16: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let str_len = u16::try_from(utf16.len()).expect("short family");
        let mut name = Vec::new();
        for value in [0_u16, 1, 18, 3, 1, 0x409, 1, str_len, 0] {
            name.extend(value.to_be_bytes());
        }
        name.extend(utf16);
        let [adv_hi, adv_lo] = advance.to_be_bytes();
        let tables: [(&[u8; 4], Vec<u8>); 8] = [
            (b"cmap", cmap),
            (b"glyf", vec![0; 4]),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", [adv_hi, adv_lo, 0, 0].repeat(usize::from(count))),
            (b"loca", vec![0; 4 * (usize::from(count) + 1)]),
            (b"maxp", maxp),
            (b"name", name),
        ];
        let mut file: Vec<u8> = vec![0, 1, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0];
        let mut offset = 12 + tables.len() * 16;
        for (tag, table) in &tables {
            file.extend(*tag);
            file.extend([0; 4]);
            for value in [offset, table.len()] {
                file.extend(u32::try_from(value).expect("small file").to_be_bytes());
            }
            offset += table.len().next_multiple_of(4);
        }
        for (_, table) in &tables {
            file.extend(table);
            file.resize(file.len().next_multiple_of(4), 0);
        }
        file
    }

    #[test]
    fn webkit_text_stroke_fill_and_leading_apply() {
        let html = "<div style='-webkit-text-fill-color: rgb(200, 10, 20); \
            -webkit-text-stroke: 2pt rgb(10, 180, 30); -mupdf-leading: 20pt'>\
            <div>one</div><div>two</div></div>";
        let rendered = book(html, 220.0, 120.0);
        let found = page_text(&rendered, 0);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[1].2 - found[0].2, 20, "{found:?}");

        let list = rendered
            .display_list(0, &PageOptions::default())
            .expect("the page exists");
        let stroke_widths: Vec<f32> = list
            .events()
            .filter_map(|event| match event {
                Event::StrokeText { style, .. } => Some(style.width),
                _ => None,
            })
            .collect();
        assert_eq!(stroke_widths, [2.0, 2.0]);

        let hollow = "<div style='-webkit-text-fill-color: transparent; \
            -webkit-text-stroke-width: 1.5pt; -webkit-text-stroke-color: black'>outline</div>";
        let hollow_list = book(hollow, 220.0, 100.0)
            .display_list(0, &PageOptions::default())
            .expect("the page exists");
        assert!(
            !hollow_list
                .events()
                .any(|event| matches!(event, Event::FillText { .. }))
        );
        assert!(
            hollow_list
                .events()
                .any(|event| matches!(event, Event::StrokeText { .. }))
        );
    }

    #[test]
    fn font_face_unicode_range_and_stretch_select_per_character() {
        let mut archive = MemoryArchive::new();
        archive.insert("wide.ttf", ttf_with_advance(800, "Wide"));
        archive.insert("narrow.ttf", ttf_with_advance(300, "Narrow"));
        let html = "<style>\
            @font-face { font-family: 'Sub'; src: url('wide.ttf'); unicode-range: U+0400-04FF; }\
            @font-face { font-family: 'StretchFam'; src: url('wide.ttf'); font-stretch: normal; }\
            @font-face { font-family: 'StretchFam'; src: url('narrow.ttf'); font-stretch: condensed; }\
            </style>\
            <div style=\"font-family: 'Sub'\">AAAA<span>x</span></div>\
            <div style=\"font-family: 'Sub'\">&#x0410;&#x0411;&#x0412;&#x0413;<span>y</span></div>\
            <div style=\"font-family: 'StretchFam'; font-stretch: condensed\">AAAA<span>z</span></div>";
        let rendered = Book::builder(DocumentFormat::Html)
            .chapter(HtmlSource::new(html, "one.html"))
            .resources(Arc::new(archive))
            .build(&options(220.0, 120.0));
        let found = page_text(&rendered, 0);
        let x_of = |label: &str| {
            found
                .iter()
                .find(|(text, ..)| text == label)
                .map(|(_, x, _)| *x)
        };
        assert_eq!(x_of("x"), Some(30), "{found:?}");
        assert_eq!(x_of("y"), Some(42), "{found:?}");
        assert_eq!(x_of("z"), Some(22), "{found:?}");
    }

    #[test]
    fn cjk_list_counters_render_above_ten() {
        let html = "<ol start='11' style='list-style-type: cjk-ideographic; \
            list-style-position: inside'><li>item</li></ol>";
        let found = text(html, 220.0, 100.0);
        assert!(
            found.iter().any(|(piece, ..)| piece.contains("十一")),
            "{found:?}"
        );
    }

    #[test]
    fn layout_cache_skips_untouched_deferred_chapters_on_reopen_and_serialize() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let make_chapters = |loads: &[Arc<AtomicUsize>; 3]| {
            let texts = [
                "<p>ch0a</p><div style='break-before:page'>ch0b</div>",
                "<p>ch1a</p><div style='break-before:page'>ch1b</div><div style='break-before:page'>ch1c</div>",
                "<p>ch2a</p>",
            ];
            (0..3)
                .map(|idx| {
                    let counter = Arc::clone(&loads[idx]);
                    let html = texts[idx].to_owned();
                    let base = format!("ch{idx}.xhtml");
                    Chapter::deferred(base.clone(), move || {
                        counter.fetch_add(1, Ordering::SeqCst);
                        Ok(HtmlSource::xhtml(html.clone(), base.clone()))
                    })
                })
                .collect::<Vec<_>>()
        };

        let fp = sha256(b"rupdf-ref19-fingerprint-test");
        let opts = options(220.0, 120.0);
        let loads1 = [
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ];
        let first = Book::builder(DocumentFormat::Epub)
            .source_fingerprint(fp)
            .chapters(make_chapters(&loads1))
            .build(&opts);
        assert_eq!(first.page_count(&CancelToken::new()).ok(), Some(6));
        assert_eq!(
            loads1
                .iter()
                .map(|c| c.load(Ordering::SeqCst))
                .sum::<usize>(),
            3
        );
        let saved_bytes = first.save_layout_cache();
        assert!(!saved_bytes.is_empty());

        // Reopening with the same fingerprint + dimensions hits `LayoutCache::global()` with zero
        // chapter loads for `page_count`, and loads only chapter 1 for `go_to_page(3)`.
        let loads2 = [
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ];
        let reopened = Book::builder(DocumentFormat::Epub)
            .source_fingerprint(fp)
            .chapters(make_chapters(&loads2))
            .build(&opts);
        assert_eq!(reopened.page_count(&CancelToken::new()).ok(), Some(6));
        assert_eq!(
            loads2
                .iter()
                .map(|c| c.load(Ordering::SeqCst))
                .collect::<Vec<_>>(),
            vec![0, 0, 0]
        );
        assert_eq!(
            reopened.go_to_page(3, &CancelToken::new()).ok(),
            Some((1, 1))
        );
        assert_eq!(
            loads2
                .iter()
                .map(|c| c.load(Ordering::SeqCst))
                .collect::<Vec<_>>(),
            vec![0, 1, 0]
        );

        // Restoring serialized cache bytes onto an unfingerprinted book also resolves `page_count`
        // with zero chapter loads, while changing dimensions invalidates the cache key.
        let loads3 = [
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ];
        let plain_first = Book::builder(DocumentFormat::Epub)
            .chapters(make_chapters(&loads3))
            .build(&opts)
            .with_cache(LayoutCache::new(16));
        assert_eq!(plain_first.page_count(&CancelToken::new()).ok(), Some(6));
        let plain_bytes = plain_first.save_layout_cache();

        let loads4 = [
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ];
        let restored = Book::builder(DocumentFormat::Epub)
            .chapters(make_chapters(&loads4))
            .build(&opts)
            .with_cache(LayoutCache::new(16))
            .with_layout_cache(&plain_bytes);
        assert_eq!(restored.page_count(&CancelToken::new()).ok(), Some(6));
        assert_eq!(
            loads4
                .iter()
                .map(|c| c.load(Ordering::SeqCst))
                .collect::<Vec<_>>(),
            vec![0, 0, 0]
        );

        let wider = restored
            .with_layout(&Layout {
                width: 300.0,
                ..opts.layout
            })
            .expect("reflowable");
        assert_eq!(wider.page_count(&CancelToken::new()).ok(), Some(6));
        assert_eq!(
            loads4
                .iter()
                .map(|c| c.load(Ordering::SeqCst))
                .collect::<Vec<_>>(),
            vec![1, 1, 1]
        );
    }

    #[test]
    fn cited_footnotes_render_at_bottom_of_citing_page_while_uncited_stay_in_place() {
        let html = "<html xmlns:epub='http://www.idpf.org/2007/ops'><body>\
            <p>Lead text<a href='#fn1'>1</a> and inline<a href='#fn2'>2</a><span id='fn2' class='rupdf-footnote-body'>InlineFootnote</span>.</p>\
            <div style='break-before:page'>Second page body.</div>\
            <aside id='fn1' epub:type='footnote'><p>BlockFootnote</p></aside>\
            <aside id='fn_uncited' epub:type='footnote'><p>UncitedFootnote</p></aside>\
            <aside id='en1' epub:type='endnote'><p>TrailingEndnote</p></aside>\
            </body></html>";
        let rendered = Book::builder(DocumentFormat::Epub)
            .chapter(HtmlSource::xhtml(html, "ch1.xhtml"))
            .build(&options(240.0, 160.0));
        assert_eq!(rendered.page_count(&CancelToken::new()).ok(), Some(2));

        let p0 = page_text(&rendered, 0);
        let p1 = page_text(&rendered, 1);
        let y_on = |items: &[(String, i32, i32)], needle: &str| {
            items
                .iter()
                .find(|(t, ..)| t.contains(needle))
                .map(|(_, _, y)| *y)
        };
        let lead_y = y_on(&p0, "Lead").expect("lead text on page 0");
        let fn1_y = y_on(&p0, "BlockFootnote").expect("cited block footnote on page 0");
        let fn2_y = y_on(&p0, "InlineFootnote").expect("cited inline footnote on page 0");
        assert!(
            fn1_y > lead_y + 40,
            "footnote should sit at bottom of page 0: {p0:?}"
        );
        assert!(fn2_y > fn1_y, "second cited footnote follows first: {p0:?}");
        assert!(y_on(&p0, "UncitedFootnote").is_none(), "{p0:?}");
        assert!(y_on(&p0, "TrailingEndnote").is_none(), "{p0:?}");

        // Page 0 draws the thin footnote separator rule via FillPath, and `#fn1` links resolve to page 0.
        let p0_list = rendered
            .display_list(0, &PageOptions::default())
            .expect("page 0 renders");
        assert!(
            p0_list
                .events()
                .any(|event| matches!(event, Event::FillPath { .. })),
            "expected thin footnote rule on page 0"
        );
        let links = rendered.links(0).expect("links on page 0");
        assert!(
            links.iter().any(|link| matches!(
                link.target,
                LinkTarget::Internal(Destination { page: 0, .. })
            )),
            "footnote link should target page 0: {links:?}"
        );

        // Uncited footnotes and endnotes remain in normal flow on page 1.
        assert!(y_on(&p1, "BlockFootnote").is_none(), "{p1:?}");
        assert!(y_on(&p1, "UncitedFootnote").is_some(), "{p1:?}");
        assert!(y_on(&p1, "TrailingEndnote").is_some(), "{p1:?}");
    }
}
