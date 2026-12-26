//! Pure-Rust Microsoft Compiled HTML Help (`CHM` / `ITSF`) reader and `MS-LZX` decompressor.
//!
//! Parses the `ITSF` container header, `ITSP` directory header, and `PMGL` leaf chunks (with
//! variable-length `ENCINT` path entries), reads Section 0 uncompressed files and Section 1
//! `MSCompressed/Content` streams via a pure-Rust `LZXC` + `ResetTable` + `MS-LZX` decompressor
//! (supporting verbatim, aligned-offset, and uncompressed blocks plus Intel `E8` call translation
//! reversal), extracts `.hhc` table-of-contents trees into [`TocEntry`], and lays out topics
//! through [`Book`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rupdf_core::archive::{Archive, MemoryArchive, normalize_name};
use rupdf_core::{CancelToken, DocumentFormat, natural_cmp};
use rupdf_display::{
    Destination, DisplayList, Layout, Link, MetadataKey, OutlineItem, PageError, PageOptions,
    PagedDocument,
};

use crate::html::{Book, Chapter, HtmlSource, TocEntry, decode_html};
use crate::{OpenOptions, ReflowError};

/// Maximum `PMGL` entries accepted from a single `CHM` archive.
const MAX_CHM_ENTRIES: usize = 200_000;
/// Maximum `ITSP` directory chunks scanned.
const MAX_CHM_CHUNKS: usize = 65_536;
/// Maximum `.hhc` outline nesting depth.
const MAX_HHC_DEPTH: usize = 32;
/// `MS-LZX` frame size in bytes (32 KiB).
const LZX_FRAME_SIZE: usize = 0x8000;
/// Minimum match length in `MS-LZX`.
const LZX_MIN_MATCH: usize = 2;
/// Number of primary length headers (`0..=7`, with `7` triggering extra length tree).
const LZX_NUM_PRIMARY_LENGTHS: usize = 7;
/// Number of symbols in the secondary length tree (`249`).
const LZX_NUM_SECONDARY_LENGTHS: usize = 249;
/// Number of symbols in the pretree (`20`).
const LZX_PRETREE_NUM_ELEMENTS: usize = 20;
/// Number of symbols in the aligned-offset tree (`8`).
const LZX_ALIGNED_NUM_ELEMENTS: usize = 8;

/// Extra footer bits per `MS-LZX` position slot (`0..=50`).
const EXTRA_BITS: [u8; 51] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14, 15, 15, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17,
];

/// Base offset per `MS-LZX` position slot (`0..=50`).
const POSITION_BASE: [u32; 51] = build_position_base();

const fn build_position_base() -> [u32; 51] {
    let mut base = [0_u32; 51];
    let mut sum = 0_u32;
    let mut i = 0_usize;
    while i < 51 {
        base[i] = sum;
        sum = sum.wrapping_add(1_u32 << EXTRA_BITS[i]);
        i += 1;
    }
    base
}

/// An opened Microsoft Compiled HTML Help (`CHM`) book backed by [`Book`].
#[derive(Debug)]
pub struct ChmBook {
    book: Book,
}

impl ChmBook {
    /// Opens a `CHM` (`ITSF`) archive from raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ReflowError::Corrupt`] if the `ITSF`/`ITSP`/`PMGL` structures or `MS-LZX`
    /// compressed content cannot be read, or [`ReflowError::LimitExceeded`] if uncompressed
    /// content exceeds `options.limits.max_decoded_stream`.
    pub fn open(bytes: Arc<[u8]>, options: &OpenOptions) -> Result<Self, ReflowError> {
        let book = build_chm_book(&bytes, options)?;
        Ok(Self { book })
    }

    /// Consumes this wrapper and returns the underlying [`Book`].
    #[must_use]
    pub fn into_book(self) -> Book {
        self.book
    }

    /// Returns a shared reference to the underlying [`Book`].
    #[must_use]
    pub const fn as_book(&self) -> &Book {
        &self.book
    }
}

impl PagedDocument for ChmBook {
    fn format(&self) -> DocumentFormat {
        self.book.format()
    }

    fn page_count(&self, cancel: &CancelToken) -> Result<usize, PageError> {
        self.book.page_count(cancel)
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        self.book.page_size(page)
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        self.book.display_list(page, options)
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        self.book.links(page)
    }

    fn outline(&self) -> Vec<OutlineItem> {
        self.book.outline()
    }

    fn page_label(&self, page: usize) -> Option<String> {
        self.book.page_label(page)
    }

    fn named_destination(&self, name: &str) -> Option<Destination> {
        self.book.named_destination(name)
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        self.book.metadata(key)
    }

    fn with_layout(&self, layout: &Layout) -> Option<Arc<dyn PagedDocument>> {
        self.book.with_layout(layout)
    }

    fn take_warnings(&self) -> Vec<String> {
        self.book.take_warnings()
    }
}

/// Opens a `CHM` (`ITSF`) archive as a [`PagedDocument`].
///
/// # Errors
///
/// Same as [`ChmBook::open`].
pub fn open(
    bytes: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    Ok(Arc::new(ChmBook::open(bytes, options)?))
}

// ===========================================================================
// ITSF / ITSP / PMGL Container Parser
// ===========================================================================

#[derive(Debug, Clone)]
struct ChmEntry {
    path: String,
    section: u64,
    offset: u64,
    length: u64,
}

struct ChmContainer<'a> {
    data: &'a [u8],
    content_offset: u64,
    entries: Vec<ChmEntry>,
    by_lower: HashMap<String, usize>,
    section1: Option<Vec<u8>>,
}

impl<'a> ChmContainer<'a> {
    fn parse(data: &'a [u8], limit: usize) -> Result<Self, ReflowError> {
        if !data.starts_with(b"ITSF") || data.len() < 88 {
            return Err(ReflowError::Corrupt("missing ITSF CHM header"));
        }
        let version = u32_le(data, 4).ok_or(ReflowError::Corrupt("ITSF version"))?;
        if version != 2 && version != 3 {
            return Err(ReflowError::Unsupported("unsupported ITSF CHM version"));
        }
        let dir_offset = u64_le(data, 72).ok_or(ReflowError::Corrupt("ITSF dir offset"))?;
        let dir_len = u64_le(data, 80).ok_or(ReflowError::Corrupt("ITSF dir length"))?;
        let content_offset = if version >= 3 && data.len() >= 96 {
            u64_le(data, 88).ok_or(ReflowError::Corrupt("ITSF content offset"))?
        } else {
            dir_offset.saturating_add(dir_len)
        };

        let dir_start = usize::try_from(dir_offset)
            .map_err(|_| ReflowError::Corrupt("ITSF dir offset overflow"))?;
        let dir_end = usize::try_from(dir_offset.saturating_add(dir_len))
            .map_err(|_| ReflowError::Corrupt("ITSF dir end overflow"))?
            .min(data.len());
        let dir = data
            .get(dir_start..dir_end)
            .ok_or(ReflowError::Corrupt("ITSP directory out of bounds"))?;
        if !dir.starts_with(b"ITSP") || dir.len() < 84 {
            return Err(ReflowError::Corrupt("missing ITSP directory header"));
        }
        let itsp_hdr_len = u32_le(dir, 8).unwrap_or(84) as usize;
        let chunk_size = u32_le(dir, 16).unwrap_or(4096) as usize;
        if !(64..=(1 << 20)).contains(&chunk_size) || itsp_hdr_len > dir.len() {
            return Err(ReflowError::Corrupt("invalid ITSP chunk size"));
        }
        let num_chunks = (u32_le(dir, 44).unwrap_or(0) as usize).min(MAX_CHM_CHUNKS);
        let chunks_area = &dir[itsp_hdr_len..];

        let mut entries = Vec::new();
        let mut by_lower = HashMap::new();
        for chunk_idx in 0..num_chunks {
            let start = chunk_idx.saturating_mul(chunk_size);
            let Some(chunk) = chunks_area.get(start..start.saturating_add(chunk_size)) else {
                break;
            };
            if !chunk.starts_with(b"PMGL") {
                continue;
            }
            let free_space = u32_le(chunk, 4).unwrap_or(0) as usize;
            let end = chunk_size.saturating_sub(free_space).min(chunk.len());
            let mut at = 20_usize;
            while at < end {
                if entries.len() >= MAX_CHM_ENTRIES {
                    return Err(ReflowError::LimitExceeded("CHM directory entry count"));
                }
                let Some(name_len) = read_encint(chunk, &mut at) else {
                    break;
                };
                let name_len = usize::try_from(name_len).unwrap_or(usize::MAX);
                let Some(name_bytes) = chunk.get(at..at.saturating_add(name_len)) else {
                    break;
                };
                at += name_len;
                let path = String::from_utf8_lossy(name_bytes).into_owned();
                let Some(section) = read_encint(chunk, &mut at) else {
                    break;
                };
                let Some(offset) = read_encint(chunk, &mut at) else {
                    break;
                };
                let Some(length) = read_encint(chunk, &mut at) else {
                    break;
                };
                let idx = entries.len();
                by_lower.insert(path.to_ascii_lowercase(), idx);
                entries.push(ChmEntry {
                    path,
                    section,
                    offset,
                    length,
                });
            }
        }

        let mut container = Self {
            data,
            content_offset,
            entries,
            by_lower,
            section1: None,
        };
        if container
            .entries
            .iter()
            .any(|e| e.section == 1 && e.length > 0)
        {
            container.section1 = Some(container.decompress_section1(limit)?);
        }
        Ok(container)
    }

    fn read_section0_raw(&self, entry: &ChmEntry, limit: usize) -> Result<Vec<u8>, ReflowError> {
        let len = usize::try_from(entry.length)
            .map_err(|_| ReflowError::LimitExceeded("CHM entry size"))?;
        if len > limit {
            return Err(ReflowError::LimitExceeded("CHM entry size"));
        }
        let start = usize::try_from(self.content_offset.saturating_add(entry.offset))
            .map_err(|_| ReflowError::Corrupt("CHM section 0 offset overflow"))?;
        let end = start
            .checked_add(len)
            .ok_or(ReflowError::Corrupt("CHM section 0 end overflow"))?;
        self.data
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or(ReflowError::Corrupt("CHM section 0 entry out of bounds"))
    }

    fn read_entry(&self, entry: &ChmEntry, limit: usize) -> Result<Vec<u8>, ReflowError> {
        match entry.section {
            0 => self.read_section0_raw(entry, limit),
            1 => {
                let sec1 = self
                    .section1
                    .as_deref()
                    .ok_or(ReflowError::Corrupt("CHM missing decompressed section 1"))?;
                let start = usize::try_from(entry.offset)
                    .map_err(|_| ReflowError::Corrupt("CHM section 1 offset overflow"))?;
                let len = usize::try_from(entry.length)
                    .map_err(|_| ReflowError::LimitExceeded("CHM entry size"))?;
                if len > limit {
                    return Err(ReflowError::LimitExceeded("CHM entry size"));
                }
                let end = start.saturating_add(len).min(sec1.len());
                Ok(sec1.get(start..end).unwrap_or_default().to_vec())
            }
            _ => Err(ReflowError::Unsupported("CHM content section")),
        }
    }

    fn find_by_suffix(&self, suffix: &str) -> Option<&ChmEntry> {
        let needle = suffix.to_ascii_lowercase();
        self.entries
            .iter()
            .find(|e| e.path.to_ascii_lowercase().ends_with(&needle))
    }

    fn read_by_path(&self, path: &str, limit: usize) -> Option<Vec<u8>> {
        let key = path.to_ascii_lowercase();
        let with_slash = if key.starts_with('/') {
            key
        } else {
            format!("/{key}")
        };
        let idx = self
            .by_lower
            .get(&with_slash)
            .or_else(|| self.by_lower.get(with_slash.trim_start_matches('/')))?;
        self.read_entry(&self.entries[*idx], limit).ok()
    }

    fn decompress_section1(&self, limit: usize) -> Result<Vec<u8>, ReflowError> {
        let content_entry = self
            .find_by_suffix("MSCompressed/Content")
            .ok_or(ReflowError::Corrupt("CHM missing MSCompressed/Content"))?;
        let compressed = self.read_section0_raw(content_entry, limit)?;

        // Parse `LZXC` ControlData if present.
        let mut window_size = 0x10000_usize; // default 64 KiB
        let mut reset_interval = 0x10000_usize;
        if let Some(ctrl_entry) = self.find_by_suffix("MSCompressed/ControlData")
            && let Ok(ctrl) = self.read_section0_raw(ctrl_entry, 1024)
            && ctrl.len() >= 28
            && &ctrl[4..8] == b"LZXC"
        {
            let version = u32_le(&ctrl, 8).unwrap_or(2);
            let raw_reset = u32_le(&ctrl, 12).unwrap_or(2) as usize;
            let raw_win = u32_le(&ctrl, 16).unwrap_or(2) as usize;
            if version == 2 {
                reset_interval = raw_reset.max(1).saturating_mul(LZX_FRAME_SIZE);
                window_size = raw_win.max(1).saturating_mul(LZX_FRAME_SIZE);
            } else {
                reset_interval = raw_reset.max(LZX_FRAME_SIZE);
                window_size = raw_win.max(LZX_FRAME_SIZE);
            }
        }

        // Parse `ResetTable` for exact uncompressed length & reset block boundaries.
        let mut uncompressed_len: Option<usize> = None;
        let mut block_len = LZX_FRAME_SIZE;
        let mut reset_offsets: Vec<usize> = Vec::new();
        if let Some(rt_entry) = self.find_by_suffix("InstanceData/ResetTable")
            && let Ok(rt) = self.read_section0_raw(rt_entry, limit)
            && rt.len() >= 40
        {
            let count = u32_le(&rt, 4).unwrap_or(0) as usize;
            let entry_size = u32_le(&rt, 8).unwrap_or(8) as usize;
            let table_offset = u32_le(&rt, 12).unwrap_or(40) as usize;
            let uncomp = u64_le(&rt, 16).unwrap_or(0);
            let blk = u64_le(&rt, 32).unwrap_or(LZX_FRAME_SIZE as u64);
            if uncomp > 0 {
                let uncomp_usize = usize::try_from(uncomp)
                    .map_err(|_| ReflowError::LimitExceeded("CHM section 1 size"))?;
                if uncomp_usize > limit {
                    return Err(ReflowError::LimitExceeded("CHM section 1 size"));
                }
                uncompressed_len = Some(uncomp_usize);
            }
            if blk > 0 && blk <= 1 << 24 {
                block_len = blk as usize;
            }
            if entry_size == 8 && table_offset <= rt.len() {
                for i in 0..count.min(65_536) {
                    if let Some(off) = u64_le(&rt, table_offset + i * 8)
                        && let Ok(off_usize) = usize::try_from(off)
                    {
                        reset_offsets.push(off_usize);
                    }
                }
            }
        }

        let target_len = uncompressed_len.unwrap_or_else(|| {
            self.entries
                .iter()
                .filter(|e| e.section == 1)
                .map(|e| e.offset.saturating_add(e.length))
                .max()
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(0)
        });
        if target_len > limit {
            return Err(ReflowError::LimitExceeded("CHM decompressed section 1"));
        }
        if target_len == 0 {
            return Ok(Vec::new());
        }

        let window_bits = window_size_to_bits(window_size);
        let reset_stride = reset_interval.max(block_len);
        decompress_lzx(
            &compressed,
            target_len,
            window_bits,
            reset_stride,
            &reset_offsets,
        )
    }
}

fn build_chm_book(bytes: &[u8], options: &OpenOptions) -> Result<Book, ReflowError> {
    let limit = options.limits.max_decoded_stream;
    let chm = ChmContainer::parse(bytes, limit)?;

    let sys_meta = chm
        .read_by_path("/#SYSTEM", 1 << 20)
        .map(|buf| parse_system_metadata(&buf))
        .unwrap_or_default();

    let hhc_path = sys_meta.contents_file.clone().or_else(|| {
        chm.entries
            .iter()
            .find(|e| e.path.to_ascii_lowercase().ends_with(".hhc"))
            .map(|e| e.path.clone())
    });

    let toc = hhc_path
        .as_deref()
        .and_then(|p| chm.read_by_path(p, limit))
        .map(|buf| parse_hhc_toc(&decode_html(&buf)))
        .unwrap_or_default();

    // Populate in-memory resource archive with all user files (skip internal `::` / `#` / `$` streams).
    let mut resources = MemoryArchive::new();
    let mut html_paths: Vec<String> = Vec::new();
    for entry in &chm.entries {
        if entry.path.ends_with('/') || is_internal_chm_path(&entry.path) {
            continue;
        }
        let norm = normalize_name(entry.path.trim_start_matches('/'));
        if norm.is_empty() {
            continue;
        }
        if let Ok(content) = chm.read_entry(entry, limit) {
            let lower = norm.to_ascii_lowercase();
            if lower.ends_with(".html") || lower.ends_with(".htm") || lower.ends_with(".xhtml") {
                html_paths.push(norm.clone());
            }
            resources.insert(&norm, content);
        }
    }

    // Order chapters: default topic (if any), then TOC reading order, then any remaining HTML files.
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_topic = |raw: &str| {
        let without_frag = raw.split('#').next().unwrap_or(raw);
        let norm = normalize_name(without_frag.trim_start_matches('/'));
        let key = norm.to_ascii_lowercase();
        if !norm.is_empty() && !seen.contains(&key) && resources.contains(&norm) {
            seen.insert(key);
            ordered.push(norm);
        }
    };

    if let Some(default_topic) = &sys_meta.default_topic {
        push_topic(default_topic);
    }
    let mut toc_hrefs = Vec::new();
    collect_toc_hrefs(&toc, &mut toc_hrefs);
    for href in &toc_hrefs {
        push_topic(href);
    }
    html_paths.sort_by(|a, b| natural_cmp(a, b));
    for path in &html_paths {
        push_topic(path);
    }

    if ordered.is_empty() {
        return Err(ReflowError::Corrupt("CHM archive contains no HTML topics"));
    }

    let resources: Arc<dyn Archive> = Arc::new(resources);
    let mut chapters = Vec::with_capacity(ordered.len());
    for path in ordered {
        let res = Arc::clone(&resources);
        let p = path.clone();
        chapters.push(Chapter::deferred(path, move || {
            let raw = res.read(&p, limit)?;
            let text = decode_html(&raw);
            Ok(HtmlSource::new(text, p.clone()))
        }));
    }

    let mut builder = Book::builder(DocumentFormat::Chm)
        .chapters(chapters)
        .toc(toc)
        .resources(resources);
    if let Some(title) = sys_meta.title {
        builder = builder.metadata(MetadataKey::Title, title);
    }
    Ok(builder.build(options))
}

fn is_internal_chm_path(path: &str) -> bool {
    let trimmed = path.trim_start_matches('/');
    trimmed.starts_with("::") || trimmed.starts_with('#') || trimmed.starts_with('$')
}

#[derive(Default)]
struct SystemMetadata {
    contents_file: Option<String>,
    default_topic: Option<String>,
    title: Option<String>,
}

fn parse_system_metadata(buf: &[u8]) -> SystemMetadata {
    let mut meta = SystemMetadata::default();
    if buf.len() < 4 {
        return meta;
    }
    let mut at = 4_usize;
    while at + 4 <= buf.len() {
        let code = u16_le(buf, at).unwrap_or(0);
        let len = usize::from(u16_le(buf, at + 2).unwrap_or(0));
        let end = at + 4 + len;
        if end > buf.len() {
            break;
        }
        let val = &buf[at + 4..end];
        let text = String::from_utf8_lossy(val)
            .trim_end_matches('\0')
            .trim()
            .to_owned();
        if !text.is_empty() {
            match code {
                0 => meta.contents_file = Some(text),
                2 => meta.default_topic = Some(text),
                3 => meta.title = Some(text),
                _ => {}
            }
        }
        at = end;
    }
    meta
}

// ===========================================================================
// `.hhc` HTML Help Table-of-Contents Parser
// ===========================================================================

fn parse_hhc_toc(html: &str) -> Vec<TocEntry> {
    let mut root: Vec<TocEntry> = Vec::new();
    let mut stack: Vec<Vec<TocEntry>> = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_local: Option<String> = None;
    let mut in_sitemap = false;

    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some(close_rel) = bytes[i + 1..].iter().position(|&b| b == b'>') else {
            break;
        };
        let tag = html[i + 1..i + 1 + close_rel].trim();
        i = i + 2 + close_rel;

        let lower = tag.to_ascii_lowercase();
        if lower.starts_with("ul") && !lower.starts_with("ul/") {
            if stack.len() < MAX_HHC_DEPTH {
                stack.push(Vec::new());
            }
        } else if lower.starts_with("/ul") {
            if let Some(children) = stack.pop() {
                let target = stack.last_mut().unwrap_or(&mut root);
                if let Some(parent) = target.last_mut() {
                    parent.children.extend(children);
                } else {
                    target.extend(children);
                }
            }
        } else if lower.starts_with("object") {
            if lower.contains("text/sitemap") {
                in_sitemap = true;
                current_name = None;
                current_local = None;
            }
        } else if lower.starts_with("/object") && in_sitemap {
            in_sitemap = false;
            if let Some(title) = current_name.take() {
                let href = current_local
                    .take()
                    .map(|l| normalize_name(l.trim_start_matches('/')))
                    .filter(|l| !l.is_empty());
                let entry = TocEntry {
                    title,
                    href,
                    collapsed: false,
                    children: Vec::new(),
                };
                let target = stack.last_mut().unwrap_or(&mut root);
                target.push(entry);
            }
        } else if in_sitemap && lower.starts_with("param") {
            let name = extract_html_attr(tag, "name");
            let value = extract_html_attr(tag, "value");
            if let (Some(k), Some(v)) = (name, value) {
                if k.eq_ignore_ascii_case("Name") {
                    current_name = Some(v);
                } else if k.eq_ignore_ascii_case("Local") {
                    current_local = Some(v);
                }
            }
        }
    }

    while let Some(children) = stack.pop() {
        let target = stack.last_mut().unwrap_or(&mut root);
        if let Some(parent) = target.last_mut() {
            parent.children.extend(children);
        } else {
            target.extend(children);
        }
    }
    root
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = attr_name.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let before_ok = pos == 0
            || lower.as_bytes()[pos - 1].is_ascii_whitespace()
            || lower.as_bytes()[pos - 1] == b'/';
        let after = pos + needle.len();
        if before_ok && let Some(rest) = tag.get(after..) {
            let rest = rest.trim_start();
            if let Some(val_part) = rest.strip_prefix('=') {
                let val_part = val_part.trim_start();
                if let Some(quoted) = val_part.strip_prefix('"') {
                    let end = quoted.find('"').unwrap_or(quoted.len());
                    return Some(decode_basic_entities(&quoted[..end]));
                }
                if let Some(quoted) = val_part.strip_prefix('\'') {
                    let end = quoted.find('\'').unwrap_or(quoted.len());
                    return Some(decode_basic_entities(&quoted[..end]));
                }
                let end = val_part
                    .find(|c: char| c.is_ascii_whitespace() || c == '/')
                    .unwrap_or(val_part.len());
                return Some(decode_basic_entities(&val_part[..end]));
            }
        }
        search_from = after;
    }
    None
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

fn collect_toc_hrefs(entries: &[TocEntry], out: &mut Vec<String>) {
    for entry in entries {
        if let Some(href) = &entry.href {
            out.push(href.clone());
        }
        collect_toc_hrefs(&entry.children, out);
    }
}

// ===========================================================================
// Pure-Rust MS-LZX Decompressor
// ===========================================================================

fn window_size_to_bits(window_size: usize) -> u8 {
    let mut bits = 15_u8;
    while bits < 21 && (1_usize << bits) < window_size {
        bits += 1;
    }
    bits
}

const fn position_slots_for_window(window_bits: u8) -> usize {
    match window_bits {
        15 => 30,
        16 => 32,
        17 => 34,
        18 => 36,
        19 => 38,
        20 => 42,
        _ => 50,
    }
}

/// Bitstream reader for `MS-LZX` (reads 16-bit little-endian words, MSB first).
struct LzxBits<'a> {
    data: &'a [u8],
    byte_pos: usize,
    buf: u64,
    bits_left: u32,
}

impl<'a> LzxBits<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            buf: 0,
            bits_left: 0,
        }
    }

    fn ensure(&mut self, count: u32) {
        while self.bits_left < count {
            let lo = self.data.get(self.byte_pos).copied().unwrap_or(0);
            let hi = self.data.get(self.byte_pos + 1).copied().unwrap_or(0);
            self.byte_pos = (self.byte_pos + 2).min(self.data.len() + 2);
            let word = u16::from_le_bytes([lo, hi]);
            self.buf |= u64::from(word) << (48 - self.bits_left);
            self.bits_left += 16;
        }
    }

    fn read_bits(&mut self, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        self.ensure(count);
        let val = (self.buf >> (64 - count)) as u32;
        self.buf <<= count;
        self.bits_left -= count;
        val
    }

    fn read_bit(&mut self) -> u32 {
        self.read_bits(1)
    }

    /// Rewinds unused buffered 16-bit words and aligns to the next 16-bit boundary for an
    /// `MS-LZX` uncompressed block (if already aligned, skips 16 zero-padding bits per spec).
    fn align_for_uncompressed(&mut self) -> usize {
        let whole_words = (self.bits_left / 16) as usize;
        let rem_bits = self.bits_left % 16;
        let mut aligned = self.byte_pos.saturating_sub(whole_words * 2);
        if rem_bits == 0 {
            aligned = aligned.saturating_add(2);
        }
        self.byte_pos = aligned;
        self.buf = 0;
        self.bits_left = 0;
        aligned
    }

    /// Aligns to the next 16-bit word boundary at the end of a 32 KiB `MS-LZX` frame.
    fn align_frame(&mut self) {
        let rem = self.bits_left % 16;
        if rem != 0 {
            self.buf <<= rem;
            self.bits_left -= rem;
        }
    }

    fn read_raw_u32_le(&mut self) -> Result<u32, ReflowError> {
        let slice = self
            .data
            .get(self.byte_pos..self.byte_pos + 4)
            .ok_or(ReflowError::Corrupt("LZX uncompressed header truncated"))?;
        self.byte_pos += 4;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_raw_bytes(&mut self, count: usize) -> Result<&'a [u8], ReflowError> {
        let end = self
            .byte_pos
            .checked_add(count)
            .filter(|&e| e <= self.data.len())
            .ok_or(ReflowError::Corrupt("LZX uncompressed block truncated"))?;
        let slice = &self.data[self.byte_pos..end];
        self.byte_pos = end;
        Ok(slice)
    }
}

/// Canonical Huffman table supporting up to 16-bit codes.
#[derive(Debug, Clone, Default)]
struct HuffmanTable {
    max_len: usize,
    counts: [u32; 17],
    first_code: [u32; 17],
    first_sym: [usize; 17],
    symbols: Vec<u16>,
}

impl HuffmanTable {
    fn from_lengths(lengths: &[u8]) -> Result<Self, ReflowError> {
        let mut counts = [0_u32; 17];
        let mut max_len = 0_usize;
        for &len in lengths {
            let l = usize::from(len);
            if l > 16 {
                return Err(ReflowError::Corrupt("LZX Huffman code length > 16"));
            }
            if l > 0 {
                counts[l] += 1;
                max_len = max_len.max(l);
            }
        }
        if max_len == 0 {
            return Ok(Self::default());
        }
        let mut first_code = [0_u32; 17];
        let mut first_sym = [0_usize; 17];
        let mut code = 0_u32;
        let mut sym_off = 0_usize;
        for l in 1..=16 {
            first_code[l] = code;
            first_sym[l] = sym_off;
            code = code.wrapping_add(counts[l]) << 1;
            sym_off += counts[l] as usize;
        }
        let mut offsets = first_sym;
        let mut symbols = vec![0_u16; sym_off];
        for (sym, &len) in lengths.iter().enumerate() {
            let l = usize::from(len);
            if l > 0 {
                symbols[offsets[l]] = sym as u16;
                offsets[l] += 1;
            }
        }
        Ok(Self {
            max_len,
            counts,
            first_code,
            first_sym,
            symbols,
        })
    }

    fn decode(&self, bits: &mut LzxBits<'_>) -> Result<u16, ReflowError> {
        if self.max_len == 0 {
            return Err(ReflowError::Corrupt("LZX empty Huffman table"));
        }
        let mut code = 0_u32;
        for len in 1..=self.max_len {
            code = (code << 1) | bits.read_bit();
            let count = self.counts[len];
            let first = self.first_code[len];
            if count > 0 && code >= first && code - first < count {
                let idx = self.first_sym[len] + (code - first) as usize;
                return Ok(self.symbols[idx]);
            }
        }
        Err(ReflowError::Corrupt("LZX invalid Huffman code"))
    }
}

fn read_lzx_lengths(
    bits: &mut LzxBits<'_>,
    lengths: &mut [u8],
    range: std::ops::Range<usize>,
) -> Result<(), ReflowError> {
    let mut pre_lens = [0_u8; LZX_PRETREE_NUM_ELEMENTS];
    for slot in &mut pre_lens {
        *slot = bits.read_bits(4) as u8;
    }
    let pretree = HuffmanTable::from_lengths(&pre_lens)?;
    let mut i = range.start;
    while i < range.end {
        let sym = pretree.decode(bits)?;
        match sym {
            0..=16 => {
                let prev = i32::from(lengths[i]);
                let next = (prev - i32::from(sym)).rem_euclid(17) as u8;
                lengths[i] = next;
                i += 1;
            }
            17 => {
                let run = (bits.read_bits(4) as usize + 4).min(range.end - i);
                for slot in &mut lengths[i..i + run] {
                    *slot = 0;
                }
                i += run;
            }
            18 => {
                let run = (bits.read_bits(5) as usize + 20).min(range.end - i);
                for slot in &mut lengths[i..i + run] {
                    *slot = 0;
                }
                i += run;
            }
            19 => {
                let run = (bits.read_bits(1) as usize + 4).min(range.end - i);
                let z = pretree.decode(bits)?;
                if z > 16 {
                    return Err(ReflowError::Corrupt("LZX pretree repeat symbol invalid"));
                }
                let prev = i32::from(lengths[i]);
                let val = (prev - i32::from(z)).rem_euclid(17) as u8;
                for slot in &mut lengths[i..i + run] {
                    *slot = val;
                }
                i += run;
            }
            _ => return Err(ReflowError::Corrupt("LZX pretree symbol out of range")),
        }
    }
    Ok(())
}

/// Decompresses an `MS-LZX` byte stream (`target_len` uncompressed bytes).
fn decompress_lzx(
    compressed: &[u8],
    target_len: usize,
    window_bits: u8,
    reset_interval: usize,
    reset_offsets: &[usize],
) -> Result<Vec<u8>, ReflowError> {
    let window_size = 1_usize << window_bits;
    let window_mask = window_size - 1;
    let main_elements = 256 + position_slots_for_window(window_bits) * 8;

    let mut out = Vec::with_capacity(target_len);
    let mut window = vec![0_u8; window_size];
    let mut win_pos = 0_usize;

    let mut bits = LzxBits::new(compressed);
    let mut header_read = false;
    let mut intel_filesize = 0_i32;

    let mut r0 = 1_u32;
    let mut r1 = 1_u32;
    let mut r2 = 1_u32;

    let mut main_lengths = vec![0_u8; main_elements];
    let mut length_lengths = vec![0_u8; LZX_NUM_SECONDARY_LENGTHS];
    let mut main_table = HuffmanTable::default();
    let mut length_table = HuffmanTable::default();
    let mut aligned_table = HuffmanTable::default();

    let mut block_type = 0_u32;
    let mut block_remaining = 0_usize;
    let mut frame_idx = 0_usize;
    let mut bytes_since_reset = 0_usize;
    let mut reset_idx = 0_usize;

    while out.len() < target_len {
        if reset_interval > 0 && bytes_since_reset >= reset_interval {
            // Reset LZX state at configured interval.
            r0 = 1;
            r1 = 1;
            r2 = 1;
            main_lengths.fill(0);
            length_lengths.fill(0);
            block_remaining = 0;
            header_read = false;
            bytes_since_reset = 0;
            reset_idx += 1;
            if let Some(&byte_off) = reset_offsets.get(reset_idx)
                && byte_off < compressed.len()
            {
                bits = LzxBits::new(&compressed[byte_off..]);
            }
        }

        if !header_read {
            header_read = true;
            if bits.read_bit() != 0 {
                let hi = bits.read_bits(16);
                let lo = bits.read_bits(16);
                intel_filesize = ((hi << 16) | lo) as i32;
            } else {
                intel_filesize = 0;
            }
        }

        let frame_target = LZX_FRAME_SIZE.min(target_len - out.len());
        let frame_start = out.len();
        let mut frame_written = 0_usize;

        while frame_written < frame_target {
            if block_remaining == 0 {
                // Re-align after an odd-sized uncompressed block.
                if block_type == 3 && !bits.byte_pos.is_multiple_of(2) {
                    bits.byte_pos = (bits.byte_pos + 1).min(bits.data.len());
                }
                block_type = bits.read_bits(3);
                let sz_hi = bits.read_bits(16) as usize;
                let sz_lo = bits.read_bits(8) as usize;
                block_remaining = (sz_hi << 8) | sz_lo;
                if block_remaining == 0 {
                    return Err(ReflowError::Corrupt("LZX zero-length block"));
                }

                match block_type {
                    1 => {
                        read_lzx_lengths(&mut bits, &mut main_lengths, 0..256)?;
                        read_lzx_lengths(&mut bits, &mut main_lengths, 256..main_elements)?;
                        main_table = HuffmanTable::from_lengths(&main_lengths)?;
                        read_lzx_lengths(
                            &mut bits,
                            &mut length_lengths,
                            0..LZX_NUM_SECONDARY_LENGTHS,
                        )?;
                        length_table = HuffmanTable::from_lengths(&length_lengths)?;
                    }
                    2 => {
                        let mut aligned_lens = [0_u8; LZX_ALIGNED_NUM_ELEMENTS];
                        for slot in &mut aligned_lens {
                            *slot = bits.read_bits(3) as u8;
                        }
                        aligned_table = HuffmanTable::from_lengths(&aligned_lens)?;
                        read_lzx_lengths(&mut bits, &mut main_lengths, 0..256)?;
                        read_lzx_lengths(&mut bits, &mut main_lengths, 256..main_elements)?;
                        main_table = HuffmanTable::from_lengths(&main_lengths)?;
                        read_lzx_lengths(
                            &mut bits,
                            &mut length_lengths,
                            0..LZX_NUM_SECONDARY_LENGTHS,
                        )?;
                        length_table = HuffmanTable::from_lengths(&length_lengths)?;
                    }
                    3 => {
                        let _ = bits.align_for_uncompressed();
                        r0 = bits.read_raw_u32_le()?;
                        r1 = bits.read_raw_u32_le()?;
                        r2 = bits.read_raw_u32_le()?;
                    }
                    _ => return Err(ReflowError::Corrupt("LZX unknown block type")),
                }
            }

            let step_limit = block_remaining.min(frame_target - frame_written);
            if block_type == 3 {
                let raw = bits.read_raw_bytes(step_limit)?;
                for &byte in raw {
                    window[win_pos] = byte;
                    win_pos = (win_pos + 1) & window_mask;
                }
                out.extend_from_slice(raw);
                frame_written += step_limit;
                block_remaining -= step_limit;
                bytes_since_reset += step_limit;
            } else {
                let mut produced = 0_usize;
                while produced < step_limit {
                    let sym = usize::from(main_table.decode(&mut bits)?);
                    if sym < 256 {
                        let byte = sym as u8;
                        window[win_pos] = byte;
                        win_pos = (win_pos + 1) & window_mask;
                        out.push(byte);
                        produced += 1;
                    } else {
                        let m = sym - 256;
                        let mut match_len = (m & 7) + LZX_MIN_MATCH;
                        if (m & 7) == LZX_NUM_PRIMARY_LENGTHS {
                            let extra = usize::from(length_table.decode(&mut bits)?);
                            match_len += extra;
                        }
                        let slot = m >> 3;
                        let match_offset = match slot {
                            0 => r0,
                            1 => {
                                std::mem::swap(&mut r0, &mut r1);
                                r0
                            }
                            2 => {
                                std::mem::swap(&mut r0, &mut r2);
                                r0
                            }
                            _ => {
                                let footer_bits = EXTRA_BITS.get(slot).copied().unwrap_or(17);
                                let footer = if block_type == 2 && footer_bits >= 3 {
                                    let verbatim = bits.read_bits(u32::from(footer_bits - 3)) << 3;
                                    let aligned = u32::from(aligned_table.decode(&mut bits)?);
                                    verbatim | aligned
                                } else {
                                    bits.read_bits(u32::from(footer_bits))
                                };
                                let base = POSITION_BASE.get(slot).copied().unwrap_or(0);
                                let off = base.wrapping_add(footer).wrapping_sub(2);
                                r2 = r1;
                                r1 = r0;
                                r0 = off;
                                off
                            }
                        };
                        let off_usize = (match_offset as usize).max(1);
                        let copy_len = match_len.min(frame_target - frame_written - produced);
                        for _ in 0..copy_len {
                            let src = win_pos.wrapping_sub(off_usize) & window_mask;
                            let byte = window[src];
                            window[win_pos] = byte;
                            win_pos = (win_pos + 1) & window_mask;
                            out.push(byte);
                        }
                        produced += copy_len;
                    }
                }
                frame_written += produced;
                block_remaining = block_remaining.saturating_sub(produced);
                bytes_since_reset += produced;
            }
        }

        if block_type != 3 {
            bits.align_frame();
        }
        if intel_filesize > 0 && frame_idx < 32_768 {
            undo_intel_e8(
                &mut out[frame_start..],
                frame_idx * LZX_FRAME_SIZE,
                intel_filesize,
            );
        }
        frame_idx += 1;
    }

    Ok(out)
}

fn undo_intel_e8(frame: &mut [u8], frame_offset: usize, filesize: i32) {
    if frame.len() <= 10 {
        return;
    }
    let limit = frame.len() - 10;
    let mut i = 0_usize;
    while i < limit {
        if frame[i] == 0xE8 {
            let cur_pos = (frame_offset + i) as i32;
            let abs_val =
                i32::from_le_bytes([frame[i + 1], frame[i + 2], frame[i + 3], frame[i + 4]]);
            if abs_val >= -cur_pos && abs_val < filesize {
                let rel_val = if abs_val >= 0 {
                    abs_val - cur_pos
                } else {
                    abs_val + filesize
                };
                frame[i + 1..i + 5].copy_from_slice(&rel_val.to_le_bytes());
            }
            i += 5;
        } else {
            i += 1;
        }
    }
}

// ===========================================================================
// Low-Level Readers
// ===========================================================================

fn read_encint(data: &[u8], at: &mut usize) -> Option<u64> {
    let mut acc = 0_u64;
    for _ in 0..10 {
        let byte = *data.get(*at)?;
        *at += 1;
        acc = (acc << 7) | u64::from(byte & 0x7F);
        if (byte & 0x80) == 0 {
            return Some(acc);
        }
    }
    None
}

fn u16_le(data: &[u8], at: usize) -> Option<u16> {
    let b = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn u32_le(data: &[u8], at: usize) -> Option<u32> {
    let b = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn u64_le(data: &[u8], at: usize) -> Option<u64> {
    let b = data.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<ChmBook>();
};

#[cfg(test)]
mod tests {
    use super::*;

    fn write_encint(out: &mut Vec<u8>, mut value: u64) {
        let mut stack = [0_u8; 10];
        let mut n = 0_usize;
        stack[n] = (value & 0x7F) as u8;
        n += 1;
        value >>= 7;
        while value > 0 {
            stack[n] = ((value & 0x7F) as u8) | 0x80;
            n += 1;
            value >>= 7;
        }
        for &byte in stack[..n].iter().rev() {
            out.push(byte);
        }
    }

    struct LzxBitWriter {
        bytes: Vec<u8>,
        word: u16,
        bits_in_word: u32,
    }

    impl LzxBitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                word: 0,
                bits_in_word: 0,
            }
        }

        fn put_bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                let bit = ((value >> shift) & 1) as u16;
                self.word = (self.word << 1) | bit;
                self.bits_in_word += 1;
                if self.bits_in_word == 16 {
                    self.bytes.extend_from_slice(&self.word.to_le_bytes());
                    self.word = 0;
                    self.bits_in_word = 0;
                }
            }
        }

        fn flush_word(&mut self) {
            if self.bits_in_word > 0 {
                self.word <<= 16 - self.bits_in_word;
                self.bytes.extend_from_slice(&self.word.to_le_bytes());
                self.word = 0;
                self.bits_in_word = 0;
            }
        }
    }

    /// Encodes raw bytes as a valid `MS-LZX` uncompressed block (Block Type 3).
    fn encode_lzx_uncompressed(payload: &[u8]) -> Vec<u8> {
        let mut w = LzxBitWriter::new();
        w.put_bits(0, 1); // E8 translation disabled
        w.put_bits(3, 3); // Block type 3 = uncompressed
        w.put_bits(payload.len() as u32, 24);
        // 1 + 3 + 24 = 28 bits -> flush remaining 4 bits to hit 16-bit boundary.
        w.flush_word();
        let mut out = w.bytes;
        out.extend_from_slice(&1_u32.to_le_bytes()); // R0
        out.extend_from_slice(&1_u32.to_le_bytes()); // R1
        out.extend_from_slice(&1_u32.to_le_bytes()); // R2
        out.extend_from_slice(payload);
        if !payload.len().is_multiple_of(2) {
            out.push(0);
        }
        out
    }

    /// Builds a synthetic `ITSF`/`ITSP`/`PMGL` CHM archive with Section 0 and optional Section 1.
    fn build_synthetic_chm(
        sec0_files: &[(&str, &[u8])],
        sec1_entries: &[(&str, u64, u64)],
    ) -> Vec<u8> {
        let mut sec0_data = Vec::new();
        let mut pmgl_entries = Vec::new();

        for &(path, content) in sec0_files {
            let offset = sec0_data.len() as u64;
            sec0_data.extend_from_slice(content);
            write_encint(&mut pmgl_entries, path.len() as u64);
            pmgl_entries.extend_from_slice(path.as_bytes());
            write_encint(&mut pmgl_entries, 0); // section 0
            write_encint(&mut pmgl_entries, offset);
            write_encint(&mut pmgl_entries, content.len() as u64);
        }
        for &(path, offset, length) in sec1_entries {
            write_encint(&mut pmgl_entries, path.len() as u64);
            pmgl_entries.extend_from_slice(path.as_bytes());
            write_encint(&mut pmgl_entries, 1); // section 1
            write_encint(&mut pmgl_entries, offset);
            write_encint(&mut pmgl_entries, length);
        }

        let chunk_size = 4096_usize;
        let free_space = (chunk_size - 20 - pmgl_entries.len()) as u32;
        let mut pmgl = Vec::with_capacity(chunk_size);
        pmgl.extend_from_slice(b"PMGL");
        pmgl.extend_from_slice(&free_space.to_le_bytes());
        pmgl.extend_from_slice(&0_u32.to_le_bytes());
        pmgl.extend_from_slice(&(-1_i32).to_le_bytes());
        pmgl.extend_from_slice(&(-1_i32).to_le_bytes());
        pmgl.extend_from_slice(&pmgl_entries);
        pmgl.resize(chunk_size, 0);

        let mut itsp = Vec::with_capacity(84 + chunk_size);
        itsp.extend_from_slice(b"ITSP");
        itsp.extend_from_slice(&1_u32.to_le_bytes()); // version
        itsp.extend_from_slice(&84_u32.to_le_bytes()); // header_len
        itsp.extend_from_slice(&10_u32.to_le_bytes());
        itsp.extend_from_slice(&(chunk_size as u32).to_le_bytes());
        itsp.extend_from_slice(&2_u32.to_le_bytes()); // density
        itsp.extend_from_slice(&1_u32.to_le_bytes()); // depth
        itsp.extend_from_slice(&(-1_i32).to_le_bytes()); // root
        itsp.extend_from_slice(&0_i32.to_le_bytes()); // first pmgl
        itsp.extend_from_slice(&0_i32.to_le_bytes()); // last pmgl
        itsp.extend_from_slice(&(-1_i32).to_le_bytes());
        itsp.extend_from_slice(&1_u32.to_le_bytes()); // num_chunks
        itsp.resize(84, 0);
        itsp.extend_from_slice(&pmgl);

        let dir_offset = 96_u64;
        let dir_len = itsp.len() as u64;
        let content_offset = dir_offset + dir_len;

        let mut itsf = Vec::with_capacity(96);
        itsf.extend_from_slice(b"ITSF");
        itsf.extend_from_slice(&3_u32.to_le_bytes()); // version 3
        itsf.extend_from_slice(&96_u32.to_le_bytes()); // header_len
        itsf.extend_from_slice(&1_u32.to_le_bytes());
        itsf.resize(56, 0);
        itsf.extend_from_slice(&0_u64.to_le_bytes()); // section 0 offset
        itsf.extend_from_slice(&0_u64.to_le_bytes()); // section 0 length
        itsf.extend_from_slice(&dir_offset.to_le_bytes());
        itsf.extend_from_slice(&dir_len.to_le_bytes());
        itsf.extend_from_slice(&content_offset.to_le_bytes());

        let mut out = itsf;
        out.extend_from_slice(&itsp);
        out.extend_from_slice(&sec0_data);
        out
    }

    #[test]
    fn opens_synthetic_uncompressed_chm_with_hhc_outline_and_metadata() {
        let mut system = vec![3, 0, 0, 0];
        let title = b"Rust Help Manual\0";
        system.extend_from_slice(&3_u16.to_le_bytes());
        system.extend_from_slice(&(title.len() as u16).to_le_bytes());
        system.extend_from_slice(title);
        let hhc_name = b"toc.hhc\0";
        system.extend_from_slice(&0_u16.to_le_bytes());
        system.extend_from_slice(&(hhc_name.len() as u16).to_le_bytes());
        system.extend_from_slice(hhc_name);

        let hhc = br#"<html><body><ul>
<li><object type="text/sitemap"><param name="Name" value="Getting Started"><param name="Local" value="intro.html"></object>
<ul>
<li><object type="text/sitemap"><param name="Name" value="Deep Dive"><param name="Local" value="deep.html"></object></li>
</ul>
</li>
</ul></body></html>"#;
        let intro = b"<html><body><h1>Getting Started</h1><p>Welcome to CHM.</p></body></html>";
        let deep = b"<html><body><h2>Deep Dive</h2><p>Second chapter content.</p></body></html>";

        let chm_bytes = build_synthetic_chm(
            &[
                ("/#SYSTEM", &system),
                ("/toc.hhc", hhc),
                ("/intro.html", intro),
                ("/deep.html", deep),
            ],
            &[],
        );

        let book = ChmBook::open(Arc::from(chm_bytes), &OpenOptions::default())
            .expect("synthetic CHM opens");
        assert_eq!(book.format(), DocumentFormat::Chm);
        assert_eq!(
            book.metadata(MetadataKey::Title).as_deref(),
            Some("Rust Help Manual")
        );
        let outline = book.outline();
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].title, "Getting Started");
        assert_eq!(outline[0].children.len(), 1);
        assert_eq!(outline[0].children[0].title, "Deep Dive");
        assert!(book.page_count(&CancelToken::new()).expect("pages") >= 2);
    }

    #[test]
    fn decompresses_lzx_section1_chm_archive() {
        let topic =
            b"<html><body><h1>LZX Topic</h1><p>Decompressed from Section 1.</p></body></html>";
        let lzx_stream = encode_lzx_uncompressed(topic);

        let mut lzxc = Vec::new();
        lzxc.extend_from_slice(&6_u32.to_le_bytes());
        lzxc.extend_from_slice(b"LZXC");
        lzxc.extend_from_slice(&2_u32.to_le_bytes()); // version 2
        lzxc.extend_from_slice(&2_u32.to_le_bytes()); // reset interval = 2 frames
        lzxc.extend_from_slice(&2_u32.to_le_bytes()); // window = 2 frames (64 KiB)
        lzxc.extend_from_slice(&0_u32.to_le_bytes());
        lzxc.extend_from_slice(&0_u32.to_le_bytes());

        let mut reset_table = Vec::new();
        reset_table.extend_from_slice(&2_u32.to_le_bytes()); // version
        reset_table.extend_from_slice(&1_u32.to_le_bytes()); // entry count
        reset_table.extend_from_slice(&8_u32.to_le_bytes()); // entry size
        reset_table.extend_from_slice(&40_u32.to_le_bytes()); // table offset
        reset_table.extend_from_slice(&(topic.len() as u64).to_le_bytes()); // uncompressed len
        reset_table.extend_from_slice(&(lzx_stream.len() as u64).to_le_bytes());
        reset_table.extend_from_slice(&(LZX_FRAME_SIZE as u64).to_le_bytes());
        reset_table.extend_from_slice(&0_u64.to_le_bytes());

        let chm_bytes = build_synthetic_chm(
            &[
                ("::DataSpace/Storage/MSCompressed/ControlData", &lzxc),
                (
                    "::DataSpace/Storage/MSCompressed/Transform/{7FC28940-9D31-11D0-9B27-00A0C91E9C7C}/InstanceData/ResetTable",
                    &reset_table,
                ),
                ("::DataSpace/Storage/MSCompressed/Content", &lzx_stream),
            ],
            &[("/index.html", 0, topic.len() as u64)],
        );

        let opts = OpenOptions {
            fonts: Arc::new(rupdf_font::FontLibrary::bundled()),
            ..OpenOptions::default()
        };
        let doc = open(Arc::from(chm_bytes), &opts).expect("compressed Section 1 CHM opens");
        assert_eq!(doc.format(), DocumentFormat::Chm);
        assert!(doc.page_count(&CancelToken::new()).expect("pages") >= 1);
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("renders first page");
        assert!(!list.is_empty());
    }

    #[test]
    fn decompresses_lzx_verbatim_huffman_block() {
        // Construct a Block Type 1 (Verbatim) stream encoding literal "ABABAB" via 2 literals
        // ('A', 'B') + 1 LZ77 match (offset 2, length 4).
        // Main tree: 256 + 30*8 = 496 elements (window_bits = 15).
        // Assign code length 2 to symbols: 65 ('A'), 66 ('B'), and 256 + (4<<3) + 2 = 290
        // (slot 4 => base 4, footer 0 => offset 4+0-2 = 2; len_hdr 2 => match_len = 4).
        // Wait: canonical 2-bit codes for 3 symbols: 65 -> 00, 66 -> 01, 290 -> 10.
        let mut w = LzxBitWriter::new();
        w.put_bits(0, 1); // E8 off
        w.put_bits(1, 3); // Block type 1 (Verbatim)
        w.put_bits(6, 24); // block size = 6 bytes ("ABABAB")

        // Helper: encode pretree for lengths 0..256 with only 65 & 66 having length 2:
        // Pretree symbols used:
        //   sym 15 (delta -15 => (0 - 15) mod 17 = 2!) -> code len 2
        //   sym 17 (zero run 4..19)                    -> code len 2
        //   sym 18 (zero run 20..51)                   -> code len 2
        //   sym 0  (delta 0 => stays 0)                -> code len 2
        // Canonical 2-bit codes: sym 0 -> 00, sym 15 -> 01, sym 17 -> 10, sym 18 -> 11.
        let write_pretree = |w: &mut LzxBitWriter| {
            for s in 0..20 {
                let len = if matches!(s, 0 | 15 | 17 | 18) { 2 } else { 0 };
                w.put_bits(len, 4);
            }
        };
        let write_zero_run = |w: &mut LzxBitWriter, mut count: usize| {
            while count >= 20 {
                let take = count.min(51);
                w.put_bits(0b11, 2); // sym 18
                w.put_bits((take - 20) as u32, 5);
                count -= take;
            }
            while count >= 4 {
                let take = count.min(19);
                w.put_bits(0b10, 2); // sym 17
                w.put_bits((take - 4) as u32, 4);
                count -= take;
            }
            while count > 0 {
                w.put_bits(0b00, 2); // sym 0
                count -= 1;
            }
        };

        // Main tree part 1: 0..256 (syms 65 and 66 get length 2).
        write_pretree(&mut w);
        write_zero_run(&mut w, 65);
        w.put_bits(0b01, 2); // sym 15 => length 2 for 65 ('A')
        w.put_bits(0b01, 2); // sym 15 => length 2 for 66 ('B')
        write_zero_run(&mut w, 256 - 67);

        // Main tree part 2: 256..496 (240 elems; sym 290 = index 34 gets length 2).
        write_pretree(&mut w);
        write_zero_run(&mut w, 34);
        w.put_bits(0b01, 2); // sym 15 => length 2 for sym 290
        write_zero_run(&mut w, 240 - 35);

        // Length tree: 249 zeros.
        write_pretree(&mut w);
        write_zero_run(&mut w, 249);

        // Emit compressed symbols: 'A' (00), 'B' (01), match 290 (10) + 1 footer bit (0).
        w.put_bits(0b00, 2); // 'A'
        w.put_bits(0b01, 2); // 'B'
        w.put_bits(0b10, 2); // match slot=4, len=4
        w.put_bits(0, 1); // footer bit = 0 => offset = 4 + 0 - 2 = 2
        w.flush_word();

        let decoded = decompress_lzx(&w.bytes, 6, 15, LZX_FRAME_SIZE, &[])
            .expect("LZX verbatim block decompresses");
        assert_eq!(decoded, b"ABABAB");
    }
}
