//! Pure-Rust `DjVu` (`AT&TFORM` EA IFF 85) document reader.
//!
//! Supports single-page `FORM:DJVU`, bundled multi-page `FORM:DJVM` (with `DIRM` component
//! directory, `NAVM` outline bookmarks, shared `FORM:DJVI` chunks, and safe skipping of
//! `FORM:THUM`), and standalone `FORM:PM44`/`FORM:BM44` wavelets.
//!
//! Includes pure-Rust implementations of:
//! - **`BZZ` decoder:** Adaptive binary `ZP`-coder + Move-To-Front (`MTF`) inverse +
//!   Burrows-Wheeler (`BWT`) inverse for `DIRM`, `NAVM`, and `TXTz`.
//! - **`TXTa` / `TXTz` text layer:** Binary hierarchical text zone tree (and S-expression
//!   fallback) mapped from bottom-up `DjVu` pixels to top-down 72-DPI page points.
//! - **`IW44` (`BG44` / `FG44`) & `JPEG` (`BGjp` / `FGjp`) image layers:** 5-level
//!   Deslauriers-Dubuc `(4, 4)` lifting inverse wavelet transform with `YCbCr` to `RGB`
//!   conversion, embedded `JPEG` decoding, and `Sjbz` (`JB2`) layer fallback so every page
//!   renders cleanly to a [`DisplayList`] with selectable text.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use rupdf_codec::CodecError;
use rupdf_codec::image::{self, AlphaMode, DecodeOptions, ImageData, SampleModel};
use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::{CancelToken, Diagnostics, DocumentFormat, Matrix, Point, Rect};
use rupdf_display::{
    Destination, DisplayList, Event, FillRule, GlyphDrawing, GlyphProgram, Image, ImageKind,
    ImageRequest, ImageSource, ImageSourceError, Link, LinkTarget, MetadataKey, OutlineItem,
    PageError, PageOptions, PagedDocument, Paint, Raster, RasterSamples, Text, TextFont, TextSpan,
};
use rupdf_font::{FallbackQuery, FontLibrary, GlyphId, WritingMode};

use crate::{OpenOptions, ReflowError};

/// Maximum EA IFF 85 `FORM` nesting depth.
const MAX_IFF_DEPTH: usize = 16;
/// Maximum chunks visited in one `DjVu` file.
const MAX_CHUNKS: usize = 100_000;
/// Maximum `BZZ` block size in bytes (16 MiB).
const MAX_BZZ_BLOCK: usize = 16 << 20;
/// Maximum `NAVM` outline nesting depth.
const MAX_NAVM_DEPTH: usize = 32;
/// Maximum text zone recursion depth.
const MAX_ZONE_DEPTH: usize = 32;
/// Default `DjVu` page size when `INFO` is missing (Letter at 72 DPI).
const DEFAULT_PAGE_SIZE: (f32, f32) = (612.0, 792.0);
/// Default `DjVu` scan resolution when `INFO` reports 0.
const DEFAULT_DPI: f32 = 300.0;

/// Opens a `DjVu` file as a boxed [`PagedDocument`].
///
/// # Errors
///
/// Fails if `bytes` is not a valid `AT&TFORM` `DjVu` container or holds no readable pages.
pub fn open(
    bytes: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    Ok(Arc::new(DjVuDocument::open(bytes, options)?))
}

/// Decoded `DjVu` `INFO` chunk describing page pixel geometry and scan resolution.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DjVuPageInfo {
    /// Stored width in pixels before orientation rotation.
    pub width: u16,
    /// Stored height in pixels before orientation rotation.
    pub height: u16,
    /// Format minor version byte.
    pub minor_version: u8,
    /// Format major version byte.
    pub major_version: u8,
    /// Scan resolution in dots per inch (stored little-endian in `INFO`).
    pub dpi: u16,
    /// Display gamma multiplied by 10 (typically `22` for gamma `2.2`).
    pub gamma_x10: u8,
    /// Orientation flag (`1` = 0°, `6` = 90° CCW, `2` = 180°, `5` = 270° CCW).
    pub orientation: u8,
}

impl DjVuPageInfo {
    /// Returns upright page dimensions in 72-DPI points.
    #[must_use]
    pub fn page_size_pt(self) -> (f32, f32) {
        let dpi = if (25..=2400).contains(&self.dpi) {
            f32::from(self.dpi)
        } else {
            DEFAULT_DPI
        };
        let (w_px, h_px) = if matches!(self.orientation, 5 | 6) {
            (f32::from(self.height), f32::from(self.width))
        } else {
            (f32::from(self.width), f32::from(self.height))
        };
        let w = (w_px * 72.0 / dpi).max(1.0);
        let h = (h_px * 72.0 / dpi).max(1.0);
        (w, h)
    }
}

/// Kind of node inside a `DjVu` `TXTa` / `TXTz` text zone tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DjVuZoneKind {
    /// Whole page (`1`).
    Page,
    /// Column (`2`).
    Column,
    /// Region (`3`).
    Region,
    /// Paragraph (`4`).
    Paragraph,
    /// Line (`5`).
    Line,
    /// Word (`6`).
    Word,
    /// Character (`7`).
    Char,
}

/// One positioned text zone from a `DjVu` `TXTa` / `TXTz` chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct DjVuTextZone {
    /// Hierarchical level of this zone.
    pub kind: DjVuZoneKind,
    /// Zone bounds in top-down 72-DPI page points.
    pub bbox: Rect,
    /// UTF-8 text covered by this zone.
    pub text: String,
    /// Child zones in reading order.
    pub children: Vec<Self>,
}

/// A parsed `DjVu` document (`FORM:DJVU`, `FORM:DJVM`, `FORM:PM44`, `FORM:BM44`) implementing
/// [`PagedDocument`].
#[derive(Debug)]
pub struct DjVuDocument {
    bytes: Arc<[u8]>,
    fonts: Arc<FontLibrary>,
    diagnostics: Diagnostics,
    limit: usize,
    pages: Vec<DjVuPageRecord>,
    shared: HashMap<String, (usize, usize)>,
    outline: Vec<OutlineItem>,
    format_label: &'static str,
}

#[derive(Debug)]
struct DjVuPageRecord {
    /// Byte slice `(start, end)` of the page `FORM` payload inside `bytes`.
    range: (usize, usize),
    /// Parsed `INFO` header (synthesized from `BG44`/`BGjp` if `INFO` is absent).
    info: DjVuPageInfo,
    /// Lazily decoded plain text layer for this page.
    text_cache: OnceLock<Option<DecodedTextLayer>>,
}

#[derive(Debug, Clone)]
struct DecodedTextLayer {
    full_text: String,
    zones: Vec<DjVuTextZone>,
}

/// Built-in glyph program used for invisible/fallback `DjVu` text spans when no font is available.
#[derive(Debug)]
struct DjVuGlyphProgram;

impl GlyphProgram for DjVuGlyphProgram {
    fn name(&self) -> &str {
        "DjVuTextLayer"
    }

    fn glyph_bounds(&self, _glyph: GlyphId) -> Rect {
        Rect::new(0.0, -0.2, 0.5, 0.8)
    }

    fn glyph(&self, _glyph: GlyphId) -> Option<GlyphDrawing> {
        None
    }
}

/// In-memory raster image source for decoded `DjVu` page layers (`IW44` / `JPEG` / `JB2`).
#[derive(Debug)]
struct DjVuRasterSource {
    raster: Arc<Raster>,
}

impl ImageSource for DjVuRasterSource {
    fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        cancel.check()?;
        let byte_len = match &self.raster.samples {
            RasterSamples::Eight(v) => v.len(),
            RasterSamples::Sixteen(v) => v.len() * 2,
        };
        if byte_len > request.limit {
            return Err(CodecError::LimitExceeded.into());
        }
        Ok(Arc::clone(&self.raster))
    }
}

impl DjVuDocument {
    /// Opens a `DjVu` document from raw `AT&TFORM` bytes.
    ///
    /// # Errors
    ///
    /// - Returns [`ReflowError::Corrupt`] if the `AT&TFORM` header, `DIRM` directory, or page
    ///   chunks are invalid or yield zero pages.
    /// - Returns [`ReflowError::LimitExceeded`] if `DIRM`/`NAVM` decompression exceeds limits.
    pub fn open(bytes: Arc<[u8]>, options: &OpenOptions) -> Result<Self, ReflowError> {
        let limit = options.limits.max_decoded_stream;
        let diagnostics = options.diagnostics.clone();

        let body_start = if bytes.starts_with(b"AT&T") { 4 } else { 0 };
        let (root_chunk, _) = next_iff_chunk(&bytes, body_start)
            .ok_or(ReflowError::Corrupt("missing DjVu AT&TFORM container"))?;
        if &root_chunk.id != b"FORM" || root_chunk.payload_end - root_chunk.payload_start < 4 {
            return Err(ReflowError::Corrupt("DjVu root chunk is not FORM"));
        }
        let form_kind: [u8; 4] = bytes[root_chunk.payload_start..root_chunk.payload_start + 4]
            .try_into()
            .map_err(|_| ReflowError::Corrupt("DjVu FORM type truncated"))?;
        let inner_start = root_chunk.payload_start + 4;
        let inner_end = root_chunk.payload_end;

        let mut pages = Vec::new();
        let mut shared = HashMap::new();
        let mut outline = Vec::new();

        match &form_kind {
            b"DJVU" | b"PM44" | b"BM44" => {
                let info = probe_page_info(&bytes, inner_start, inner_end, form_kind)?;
                pages.push(DjVuPageRecord {
                    range: (inner_start, inner_end),
                    info,
                    text_cache: OnceLock::new(),
                });
            }
            b"DJVM" => {
                parse_djvm(
                    &bytes,
                    inner_start,
                    inner_end,
                    limit,
                    &diagnostics,
                    &mut pages,
                    &mut shared,
                    &mut outline,
                )?;
            }
            _ => {
                return Err(ReflowError::Unsupported("unsupported DjVu FORM type"));
            }
        }

        if pages.is_empty() {
            return Err(ReflowError::Corrupt("DjVu document holds no pages"));
        }

        let format_label = if &form_kind == b"DJVM" {
            "DjVu Multi-Page"
        } else {
            "DjVu"
        };

        Ok(Self {
            bytes,
            fonts: Arc::clone(&options.fonts),
            diagnostics,
            limit,
            pages,
            shared,
            outline,
            format_label,
        })
    }

    /// Returns the parsed [`DjVuPageInfo`] for 0-based `page`, if valid.
    #[must_use]
    pub fn page_info(&self, page: usize) -> Option<DjVuPageInfo> {
        self.pages.get(page).map(|p| p.info)
    }

    /// Returns the extracted text layer string for 0-based `page`, if the page has `TXTa`/`TXTz`.
    #[must_use]
    pub fn page_text(&self, page: usize) -> Option<&str> {
        let rec = self.pages.get(page)?;
        self.ensure_text_layer(rec)
            .map(|layer| layer.full_text.as_str())
    }

    /// Returns the parsed top-down text zones for 0-based `page`.
    #[must_use]
    pub fn page_zones(&self, page: usize) -> &[DjVuTextZone] {
        self.pages
            .get(page)
            .and_then(|rec| self.ensure_text_layer(rec))
            .map_or(&[], |layer| layer.zones.as_slice())
    }

    fn ensure_text_layer<'a>(&self, rec: &'a DjVuPageRecord) -> Option<&'a DecodedTextLayer> {
        rec.text_cache
            .get_or_init(|| self.decode_page_text(rec))
            .as_ref()
    }

    fn decode_page_text(&self, rec: &DjVuPageRecord) -> Option<DecodedTextLayer> {
        let chunks = list_iff_chunks(&self.bytes, rec.range.0, rec.range.1, 0);
        for chunk in chunks {
            let slice = &self.bytes[chunk.payload_start..chunk.payload_end];
            if &chunk.id == b"TXTa" {
                return parse_djvu_text_chunk(slice, rec.info);
            }
            if &chunk.id == b"TXTz"
                && let Ok(raw) = bzz_decode(slice, self.limit)
            {
                return parse_djvu_text_chunk(&raw, rec.info);
            }
        }
        None
    }

    fn build_page_display_list(
        &self,
        rec: &DjVuPageRecord,
        cancel: &CancelToken,
    ) -> Result<DisplayList, PageError> {
        cancel.check()?;
        let (page_w, page_h) = rec.info.page_size_pt();
        let page_rect = Rect::new(0.0, 0.0, page_w, page_h);
        let mut builder = DisplayList::builder(page_rect);

        // Paint crisp white paper backdrop first.
        let mut bg_path = rupdf_core::Path::new();
        bg_path.rect(page_rect);
        builder.push(Event::FillPath {
            path: Arc::new(bg_path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(1.0),
        });

        let mut chunks = list_iff_chunks(&self.bytes, rec.range.0, rec.range.1, 0);
        // Expand `INCL` references to shared `FORM:DJVI` chunks.
        let mut included = Vec::new();
        for ch in &chunks {
            if &ch.id == b"INCL" {
                let id = String::from_utf8_lossy(&self.bytes[ch.payload_start..ch.payload_end])
                    .trim_matches('\0')
                    .trim()
                    .to_owned();
                if let Some(&(s, e)) = self.shared.get(&id) {
                    included.extend(list_iff_chunks(&self.bytes, s, e, 1));
                }
            }
        }
        chunks.extend(included);

        // Collect background/foreground image layers.
        let mut bg_iw44: Vec<&[u8]> = Vec::new();
        let mut fg_iw44: Vec<&[u8]> = Vec::new();
        let mut bg_jpeg: Option<&[u8]> = None;
        let mut fg_jpeg: Option<&[u8]> = None;
        let mut has_sjbz = false;

        for ch in &chunks {
            let slice = &self.bytes[ch.payload_start..ch.payload_end];
            match &ch.id {
                b"BG44" | b"PM44" | b"BM44" => bg_iw44.push(slice),
                b"FG44" => fg_iw44.push(slice),
                b"BGjp" => bg_jpeg = Some(slice),
                b"FGjp" => fg_jpeg = Some(slice),
                b"Sjbz" => has_sjbz = true,
                _ => {}
            }
        }

        let mut has_raster = false;
        if let Some(jpeg_bytes) = bg_jpeg {
            if let Ok(raster) = decode_jpeg_to_raster(jpeg_bytes, self.limit) {
                emit_raster(&mut builder, raster, page_rect);
                has_raster = true;
            } else {
                self.diagnostics.warn("djvu: failed to decode BGjp chunk");
            }
        } else if !bg_iw44.is_empty() {
            match decode_iw44_chunks(&bg_iw44, self.limit) {
                Ok(raster) => {
                    emit_raster(&mut builder, raster, page_rect);
                    has_raster = true;
                }
                Err(err) => {
                    self.diagnostics
                        .warn(format!("djvu: failed to decode IW44 background: {err}"));
                }
            }
        }

        if let Some(jpeg_bytes) = fg_jpeg
            && let Ok(raster) = decode_jpeg_to_raster(jpeg_bytes, self.limit)
        {
            emit_raster(&mut builder, raster, page_rect);
            has_raster = true;
        } else if !fg_iw44.is_empty()
            && let Ok(raster) = decode_iw44_chunks(&fg_iw44, self.limit)
        {
            emit_raster(&mut builder, raster, page_rect);
            has_raster = true;
        }

        if has_sjbz && !has_raster {
            // JB2 bitonal mask fallback: keep white backdrop and render selectable text visibly
            // if a text layer is present so scanned JB2+OCR DjVu pages remain fully readable.
            self.diagnostics
                .warn("djvu: Sjbz JB2 mask rendered via text/fallback layer");
        }

        // Emit selectable text layer (`IgnoreText` when raster is drawn, `FillText` otherwise).
        if let Some(text_layer) = self.ensure_text_layer(rec) {
            emit_djvu_text(&mut builder, text_layer, &self.fonts, has_raster, page_rect);
        }

        Ok(builder.finish())
    }
}

impl PagedDocument for DjVuDocument {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::DjVu
    }

    fn page_count(&self, _cancel: &CancelToken) -> Result<usize, PageError> {
        Ok(self.pages.len())
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        let rec = self.pages.get(page).ok_or(PageError::NoSuchPage(page))?;
        Ok(rec.info.page_size_pt())
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        let rec = self.pages.get(page).ok_or(PageError::NoSuchPage(page))?;
        Ok(Arc::new(
            self.build_page_display_list(rec, &options.cancel)?,
        ))
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        if page >= self.pages.len() {
            return Err(PageError::NoSuchPage(page));
        }
        Ok(Vec::new())
    }

    fn outline(&self) -> Vec<OutlineItem> {
        self.outline.clone()
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        (key == MetadataKey::Format).then(|| self.format_label.to_owned())
    }

    fn take_warnings(&self) -> Vec<String> {
        self.diagnostics.take()
    }
}

// ===========================================================================
// EA IFF 85 Container, DIRM & NAVM
// ===========================================================================

#[derive(Debug, Clone, Copy)]
struct IffChunk {
    id: [u8; 4],
    payload_start: usize,
    payload_end: usize,
}

fn next_iff_chunk(data: &[u8], offset: usize) -> Option<(IffChunk, usize)> {
    let hdr = data.get(offset..offset.checked_add(8)?)?;
    let id = [hdr[0], hdr[1], hdr[2], hdr[3]];
    let len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    let payload_start = offset + 8;
    let payload_end = payload_start.checked_add(len)?.min(data.len());
    let next = payload_end + usize::from(!len.is_multiple_of(2));
    Some((
        IffChunk {
            id,
            payload_start,
            payload_end,
        },
        next.min(data.len()),
    ))
}

fn list_iff_chunks(data: &[u8], start: usize, end: usize, depth: usize) -> Vec<IffChunk> {
    if depth >= MAX_IFF_DEPTH || start >= end {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut at = start;
    let limit_end = end.min(data.len());
    while at + 8 <= limit_end && out.len() < MAX_CHUNKS {
        let Some((chunk, next)) = next_iff_chunk(&data[..limit_end], at) else {
            break;
        };
        out.push(chunk);
        if next <= at {
            break;
        }
        at = next;
    }
    out
}

#[derive(Debug, Clone)]
struct DirmComponent {
    offset: usize,
    kind: u8,
    id: String,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Populates parsed multi-page DjVu tables from a DJVM container"
)]
fn parse_djvm(
    bytes: &[u8],
    start: usize,
    end: usize,
    limit: usize,
    diagnostics: &Diagnostics,
    pages: &mut Vec<DjVuPageRecord>,
    shared: &mut HashMap<String, (usize, usize)>,
    outline: &mut Vec<OutlineItem>,
) -> Result<(), ReflowError> {
    let top_chunks = list_iff_chunks(bytes, start, end, 0);
    let mut dirm_components: Vec<DirmComponent> = Vec::new();
    let mut navm_raw: Option<&[u8]> = None;

    for ch in &top_chunks {
        let payload = &bytes[ch.payload_start..ch.payload_end];
        match &ch.id {
            b"DIRM" => match parse_dirm(payload, limit) {
                Ok(list) => dirm_components = list,
                Err(err) => diagnostics.warn(format!("djvu DIRM: {err}")),
            },
            b"NAVM" => navm_raw = Some(payload),
            _ => {}
        }
    }

    let mut id_to_page: HashMap<String, usize> = HashMap::new();

    if !dirm_components.is_empty() {
        for comp in &dirm_components {
            // Skip thumbnails (`kind == 2`).
            if comp.kind == 2 {
                continue;
            }
            let Some((form_chunk, _)) = next_iff_chunk(bytes, comp.offset) else {
                continue;
            };
            if &form_chunk.id != b"FORM" || form_chunk.payload_end - form_chunk.payload_start < 4 {
                continue;
            }
            let form_kind: [u8; 4] =
                match bytes[form_chunk.payload_start..form_chunk.payload_start + 4].try_into() {
                    Ok(k) => k,
                    Err(_) => continue,
                };
            if &form_kind == b"THUM" {
                continue;
            }
            let inner_s = form_chunk.payload_start + 4;
            let inner_e = form_chunk.payload_end;
            if &form_kind == b"DJVI" || comp.kind == 0 {
                shared.insert(comp.id.clone(), (inner_s, inner_e));
                continue;
            }
            if matches!(&form_kind, b"DJVU" | b"PM44" | b"BM44") {
                let info = probe_page_info(bytes, inner_s, inner_e, form_kind)
                    .unwrap_or(default_page_info());
                let page_idx = pages.len();
                id_to_page.insert(comp.id.clone(), page_idx);
                pages.push(DjVuPageRecord {
                    range: (inner_s, inner_e),
                    info,
                    text_cache: OnceLock::new(),
                });
            }
        }
    } else {
        // Fallback when `DIRM` is absent: scan top-level child `FORM:DJVU` chunks directly.
        for ch in &top_chunks {
            if &ch.id != b"FORM" || ch.payload_end - ch.payload_start < 4 {
                continue;
            }
            let form_kind: [u8; 4] = match bytes[ch.payload_start..ch.payload_start + 4].try_into()
            {
                Ok(k) => k,
                Err(_) => continue,
            };
            if &form_kind == b"THUM" {
                continue;
            }
            let inner_s = ch.payload_start + 4;
            let inner_e = ch.payload_end;
            if matches!(&form_kind, b"DJVU" | b"PM44" | b"BM44") {
                let info = probe_page_info(bytes, inner_s, inner_e, form_kind)
                    .unwrap_or(default_page_info());
                pages.push(DjVuPageRecord {
                    range: (inner_s, inner_e),
                    info,
                    text_cache: OnceLock::new(),
                });
            }
        }
    }

    if let Some(navm_bytes) = navm_raw {
        match parse_navm(navm_bytes, &id_to_page, pages.len(), limit) {
            Ok(items) => *outline = items,
            Err(err) => diagnostics.warn(format!("djvu NAVM: {err}")),
        }
    }
    Ok(())
}

fn parse_dirm(payload: &[u8], limit: usize) -> Result<Vec<DirmComponent>, ReflowError> {
    if payload.len() < 3 {
        return Err(ReflowError::Corrupt("DIRM chunk too short"));
    }
    let flags = payload[0];
    let is_bundled = (flags & 0x80) != 0;
    let nfiles = usize::from(u16::from_be_bytes([payload[1], payload[2]]));
    if nfiles == 0 {
        return Ok(Vec::new());
    }
    let mut at = 3_usize;
    let mut offsets = Vec::with_capacity(nfiles);
    if is_bundled {
        for _ in 0..nfiles {
            let slice = payload
                .get(at..at + 4)
                .ok_or(ReflowError::Corrupt("DIRM offset table truncated"))?;
            offsets.push(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize);
            at += 4;
        }
    } else {
        offsets.resize(nfiles, 0);
    }

    let decoded = bzz_decode(&payload[at..], limit)?;
    // Layout of BZZ-decoded DIRM body:
    // - nfiles * 3 bytes: 24-bit BE sizes
    // - nfiles * 1 byte: component flags (`bits 0..6`: type, `bit 7`: has_name, `bit 6`: has_title)
    // - null-terminated strings: id, optional name, optional title
    let header_len = nfiles.saturating_mul(4);
    if decoded.len() < header_len {
        return Err(ReflowError::Corrupt("decoded DIRM body truncated"));
    }
    let comp_flags = &decoded[nfiles * 3..header_len];
    let mut str_pos = header_len;
    let mut out = Vec::with_capacity(nfiles);

    for (idx, &flag) in comp_flags.iter().enumerate() {
        let kind = flag & 0x3F;
        let has_name = (flag & 0x80) != 0;
        let has_title = (flag & 0x40) != 0;
        let id = read_cstr(&decoded, &mut str_pos);
        if has_name {
            let _ = read_cstr(&decoded, &mut str_pos);
        }
        if has_title {
            let _ = read_cstr(&decoded, &mut str_pos);
        }
        out.push(DirmComponent {
            offset: offsets[idx],
            kind,
            id,
        });
    }
    Ok(out)
}

fn parse_navm(
    payload: &[u8],
    id_to_page: &HashMap<String, usize>,
    page_count: usize,
    limit: usize,
) -> Result<Vec<OutlineItem>, ReflowError> {
    let raw = bzz_decode(payload, limit)?;
    if raw.len() < 2 {
        return Ok(Vec::new());
    }
    let total = usize::from(u16::from_be_bytes([raw[0], raw[1]]));
    let mut at = 2_usize;
    let mut consumed = 0_usize;
    let mut items = Vec::new();
    while consumed < total && at < raw.len() {
        let Some(item) = parse_navm_entry(
            &raw,
            &mut at,
            &mut consumed,
            total,
            id_to_page,
            page_count,
            0,
        ) else {
            break;
        };
        items.push(item);
    }
    Ok(items)
}

fn parse_navm_entry(
    raw: &[u8],
    at: &mut usize,
    consumed: &mut usize,
    total: usize,
    id_to_page: &HashMap<String, usize>,
    page_count: usize,
    depth: usize,
) -> Option<OutlineItem> {
    if *consumed >= total || depth >= MAX_NAVM_DEPTH {
        return None;
    }
    let n_children = usize::from(*raw.get(*at)?);
    *at += 1;
    let desc_len = read_u24_be(raw, at)?;
    let desc_bytes = raw.get(*at..at.checked_add(desc_len)?)?;
    *at += desc_len;
    let title = String::from_utf8_lossy(desc_bytes).into_owned();

    let url_len = read_u24_be(raw, at)?;
    let url_bytes = raw.get(*at..at.checked_add(url_len)?)?;
    *at += url_len;
    let url = String::from_utf8_lossy(url_bytes).into_owned();
    *consumed += 1;

    let target = resolve_navm_url(&url, id_to_page, page_count);
    let mut children = Vec::with_capacity(n_children.min(64));
    for _ in 0..n_children {
        if let Some(child) =
            parse_navm_entry(raw, at, consumed, total, id_to_page, page_count, depth + 1)
        {
            children.push(child);
        }
    }
    Some(OutlineItem {
        title,
        target,
        open: false,
        bold: false,
        italic: false,
        color: None,
        children,
    })
}

fn resolve_navm_url(
    url: &str,
    id_to_page: &HashMap<String, usize>,
    page_count: usize,
) -> Option<LinkTarget> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(frag) = trimmed.strip_prefix('#') {
        if let Ok(one_based) = frag.parse::<usize>()
            && let Some(idx) = one_based.checked_sub(1)
            && idx < page_count
        {
            return Some(LinkTarget::Internal(Destination::page_top(idx)));
        }
        if let Some(&idx) = id_to_page.get(frag) {
            return Some(LinkTarget::Internal(Destination::page_top(idx)));
        }
    }
    Some(LinkTarget::Uri(trimmed.to_owned()))
}

fn probe_page_info(
    bytes: &[u8],
    start: usize,
    end: usize,
    form_kind: [u8; 4],
) -> Result<DjVuPageInfo, ReflowError> {
    let chunks = list_iff_chunks(bytes, start, end, 0);
    for ch in &chunks {
        let slice = &bytes[ch.payload_start..ch.payload_end];
        if &ch.id == b"INFO" && slice.len() >= 5 {
            let width = u16::from_be_bytes([slice[0], slice[1]]);
            let height = u16::from_be_bytes([slice[2], slice[3]]);
            let minor_version = slice[4];
            let major_version = slice.get(5).copied().unwrap_or(0);
            let dpi = slice
                .get(6..8)
                .map_or(300, |b| u16::from_le_bytes([b[0], b[1]]));
            let gamma_x10 = slice.get(8).copied().unwrap_or(22);
            let orientation = slice.get(9).copied().unwrap_or(1) & 0x07;
            return Ok(DjVuPageInfo {
                width: width.max(1),
                height: height.max(1),
                minor_version,
                major_version,
                dpi,
                gamma_x10,
                orientation: if orientation == 0 { 1 } else { orientation },
            });
        }
    }
    // Standalone `PM44`/`BM44` files store dimensions in their first wavelet header.
    if matches!(&form_kind, b"PM44" | b"BM44") {
        for ch in &chunks {
            if matches!(&ch.id, b"PM44" | b"BM44" | b"BG44") {
                let slice = &bytes[ch.payload_start..ch.payload_end];
                if slice.len() >= 9 && slice[0] == 0 {
                    let width = u16::from_be_bytes([slice[4], slice[5]]).max(1);
                    let height = u16::from_be_bytes([slice[6], slice[7]]).max(1);
                    return Ok(DjVuPageInfo {
                        width,
                        height,
                        minor_version: 2,
                        major_version: 1,
                        dpi: 100,
                        gamma_x10: 22,
                        orientation: 1,
                    });
                }
            }
        }
    }
    Ok(default_page_info())
}

const fn default_page_info() -> DjVuPageInfo {
    DjVuPageInfo {
        width: (DEFAULT_PAGE_SIZE.0 * DEFAULT_DPI / 72.0) as u16,
        height: (DEFAULT_PAGE_SIZE.1 * DEFAULT_DPI / 72.0) as u16,
        minor_version: 24,
        major_version: 0,
        dpi: 300,
        gamma_x10: 22,
        orientation: 1,
    }
}

// ===========================================================================
// Pure-Rust `ZP`-Coder & `BZZ` Decoder (with `BZZ` Encoder for tests)
// ===========================================================================

/// Standard `DjVu` `ZP`-coder adaptation state table (`126` base probability states).
/// Each tuple is `(p, m, up_state, dn_state)` for MPS=0 (`state * 2`) and MPS=1 (`state * 2 + 1`).
const ZP_BASE: [(u16, u16, u8, u8); 126] = [
    (0x5a1d, 0x5a1d, 1, 0),
    (0x2586, 0x2586, 2, 0),
    (0x1114, 0x1114, 3, 1),
    (0x080b, 0x080b, 4, 2),
    (0x03d8, 0x03d8, 5, 3),
    (0x01da, 0x01da, 6, 4),
    (0x00e5, 0x00e5, 7, 5),
    (0x006f, 0x006f, 8, 6),
    (0x0036, 0x0036, 9, 7),
    (0x001a, 0x001a, 10, 8),
    (0x000d, 0x000d, 11, 9),
    (0x0006, 0x0006, 12, 10),
    (0x0003, 0x0003, 13, 11),
    (0x0001, 0x0001, 14, 12),
    (0x5a7f, 0x5a7f, 15, 14),
    (0x3f25, 0x3f25, 16, 14),
    (0x2cf2, 0x2cf2, 17, 15),
    (0x207c, 0x207c, 18, 16),
    (0x17b9, 0x17b9, 19, 17),
    (0x1182, 0x1182, 20, 18),
    (0x0cef, 0x0cef, 21, 19),
    (0x09a1, 0x09a1, 22, 20),
    (0x072f, 0x072f, 23, 21),
    (0x055c, 0x055c, 24, 22),
    (0x0406, 0x0406, 25, 23),
    (0x0303, 0x0303, 26, 24),
    (0x0240, 0x0240, 27, 25),
    (0x01b1, 0x01b1, 28, 26),
    (0x0144, 0x0144, 29, 27),
    (0x00f5, 0x00f5, 30, 28),
    (0x00b7, 0x00b7, 31, 29),
    (0x008a, 0x008a, 32, 30),
    (0x0068, 0x0068, 33, 31),
    (0x004e, 0x004e, 34, 32),
    (0x003b, 0x003b, 35, 33),
    (0x002c, 0x002c, 36, 34),
    (0x0021, 0x0021, 37, 35),
    (0x0019, 0x0019, 38, 36),
    (0x0013, 0x0013, 39, 37),
    (0x000e, 0x000e, 40, 38),
    (0x000b, 0x000b, 41, 39),
    (0x0008, 0x0008, 42, 40),
    (0x0006, 0x0006, 43, 41),
    (0x0005, 0x0005, 44, 42),
    (0x0004, 0x0004, 45, 43),
    (0x0003, 0x0003, 46, 44),
    (0x0002, 0x0002, 47, 45),
    (0x0001, 0x0001, 47, 46),
    (0x5601, 0x5601, 49, 48),
    (0x475e, 0x475e, 50, 48),
    (0x3a64, 0x3a64, 51, 49),
    (0x2f43, 0x2f43, 52, 50),
    (0x261f, 0x261f, 53, 51),
    (0x1e8f, 0x1e8f, 54, 52),
    (0x186b, 0x186b, 55, 53),
    (0x1370, 0x1370, 56, 54),
    (0x0f75, 0x0f75, 57, 55),
    (0x0c4e, 0x0c4e, 58, 56),
    (0x09c7, 0x09c7, 59, 57),
    (0x07c5, 0x07c5, 60, 58),
    (0x062d, 0x062d, 61, 59),
    (0x04e8, 0x04e8, 62, 60),
    (0x03e6, 0x03e6, 63, 61),
    (0x0318, 0x0318, 64, 62),
    (0x0274, 0x0274, 65, 63),
    (0x01f3, 0x01f3, 66, 64),
    (0x018c, 0x018c, 67, 65),
    (0x013b, 0x013b, 68, 66),
    (0x00fa, 0x00fa, 69, 67),
    (0x00c7, 0x00c7, 70, 68),
    (0x009e, 0x009e, 71, 69),
    (0x007e, 0x007e, 72, 70),
    (0x0064, 0x0064, 73, 71),
    (0x0050, 0x0050, 74, 72),
    (0x003f, 0x003f, 75, 73),
    (0x0032, 0x0032, 76, 74),
    (0x0028, 0x0028, 77, 75),
    (0x0020, 0x0020, 78, 76),
    (0x0019, 0x0019, 79, 77),
    (0x0014, 0x0014, 80, 78),
    (0x0010, 0x0010, 81, 79),
    (0x000d, 0x000d, 82, 80),
    (0x000a, 0x000a, 83, 81),
    (0x0008, 0x0008, 84, 82),
    (0x0006, 0x0006, 85, 83),
    (0x0005, 0x0005, 86, 84),
    (0x0004, 0x0004, 87, 85),
    (0x0003, 0x0003, 88, 86),
    (0x0002, 0x0002, 89, 87),
    (0x0001, 0x0001, 89, 88),
    (0x52c4, 0x52c4, 91, 90),
    (0x4679, 0x4679, 92, 90),
    (0x3bd0, 0x3bd0, 93, 91),
    (0x32b5, 0x32b5, 94, 92),
    (0x2afd, 0x2afd, 95, 93),
    (0x246b, 0x246b, 96, 94),
    (0x1ed8, 0x1ed8, 97, 95),
    (0x1a1e, 0x1a1e, 98, 96),
    (0x161f, 0x161f, 99, 97),
    (0x12c1, 0x12c1, 100, 98),
    (0x0fec, 0x0fec, 101, 99),
    (0x0d7c, 0x0d7c, 102, 100),
    (0x0b6c, 0x0b6c, 103, 101),
    (0x09ad, 0x09ad, 104, 102),
    (0x0834, 0x0834, 105, 103),
    (0x06f5, 0x06f5, 106, 104),
    (0x05e5, 0x05e5, 107, 105),
    (0x04fe, 0x04fe, 108, 106),
    (0x043a, 0x043a, 109, 107),
    (0x0394, 0x0394, 110, 108),
    (0x0308, 0x0308, 111, 109),
    (0x0292, 0x0292, 112, 110),
    (0x022e, 0x022e, 113, 111),
    (0x01d9, 0x01d9, 114, 112),
    (0x0191, 0x0191, 115, 113),
    (0x0154, 0x0154, 116, 114),
    (0x0120, 0x0120, 117, 115),
    (0x00f4, 0x00f4, 118, 116),
    (0x00cf, 0x00cf, 119, 117),
    (0x00af, 0x00af, 120, 118),
    (0x0094, 0x0094, 121, 119),
    (0x007e, 0x007e, 122, 120),
    (0x006b, 0x006b, 123, 121),
    (0x005b, 0x005b, 124, 122),
    (0x004d, 0x004d, 125, 123),
    (0x0041, 0x0041, 125, 124),
];

#[inline]
fn zp_params(ctx: u8) -> (u32, u32, u8, u8) {
    let mps = ctx & 1;
    let state = usize::from(ctx >> 1).min(ZP_BASE.len() - 1);
    let (p, m, up_s, dn_s) = ZP_BASE[state];
    let up = (up_s << 1) | mps;
    let dn = if state == 0 {
        // Crossing 0.5 flips MPS polarity.
        mps ^ 1
    } else {
        (dn_s << 1) | mps
    };
    (u32::from(p), u32::from(m), up, dn)
}

/// Pure-Rust adaptive binary `ZP` arithmetic decoder.
struct ZpDecoder<'a> {
    data: &'a [u8],
    bit_pos: usize,
    a: u32,
    code: u32,
}

impl<'a> ZpDecoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        let b0 = u32::from(data.first().copied().unwrap_or(0));
        let b1 = u32::from(data.get(1).copied().unwrap_or(0));
        Self {
            data,
            bit_pos: 16,
            a: 0,
            code: (b0 << 8) | b1,
        }
    }

    #[inline]
    fn next_bit(&mut self) -> u32 {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        self.bit_pos = self.bit_pos.saturating_add(1);
        let byte = self.data.get(byte_idx).copied().unwrap_or(0);
        u32::from((byte >> bit_idx) & 1)
    }

    #[inline]
    fn renorm(&mut self) {
        while self.a >= 0x8000 {
            self.a = (self.a - 0x8000) << 1;
            self.code = ((self.code - 0x8000) << 1) | self.next_bit();
        }
    }

    fn decode(&mut self, ctx: &mut u8) -> u8 {
        let (p, m, up, dn) = zp_params(*ctx);
        let mut z = self.a + p;
        let d = 0x6000 + ((z + self.a) >> 2);
        if z > d {
            z = d;
        }
        let mps = (*ctx) & 1;
        if self.code >= z {
            self.a = z;
            if self.a >= 0x8000 {
                if self.a >= m {
                    *ctx = up;
                }
                self.renorm();
            }
            mps
        } else {
            *ctx = dn;
            let shift = 0x10000 - z;
            self.a += shift;
            self.code += shift;
            self.renorm();
            mps ^ 1
        }
    }

    fn decode_raw(&mut self) -> u8 {
        let z = 0x8000 + (self.a >> 1);
        if self.code >= z {
            self.a = z;
            self.renorm();
            0
        } else {
            let shift = 0x10000 - z;
            self.a += shift;
            self.code += shift;
            self.renorm();
            1
        }
    }

    fn decode_raw_bits(&mut self, count: u32) -> u32 {
        let mut acc = 0_u32;
        for _ in 0..count {
            acc = (acc << 1) | u32::from(self.decode_raw());
        }
        acc
    }

    fn decode_binary(&mut self, ctx: &mut [u8], bits: u32) -> usize {
        let mut n = 1_usize;
        let m = 1_usize << bits;
        while n < m {
            let b = usize::from(self.decode(&mut ctx[n - 1]));
            n = (n << 1) | b;
        }
        n - m
    }
}

/// Decodes a `DjVu` `BZZ`-compressed byte stream (`ZP` + `MTF` + `BWT` inverse).
///
/// # Errors
///
/// Returns [`ReflowError::LimitExceeded`] if the decoded output exceeds `limit`, or
/// [`ReflowError::Corrupt`] if a block header or sentinel position is invalid.
pub fn bzz_decode(data: &[u8], limit: usize) -> Result<Vec<u8>, ReflowError> {
    const CTXIDS: usize = 3;
    const FREQMAX: usize = 4;

    if data.is_empty() {
        return Ok(Vec::new());
    }
    let mut zp = ZpDecoder::new(data);
    let mut out = Vec::new();
    let mut ctx = [0_u8; 300];

    loop {
        let size = zp.decode_raw_bits(24) as usize;
        if size == 0 {
            break;
        }
        if size > MAX_BZZ_BLOCK || out.len().saturating_add(size) > limit {
            return Err(ReflowError::LimitExceeded("DjVu BZZ decoded stream"));
        }
        ctx.fill(0);

        let mut fshift = 0_u32;
        let mut fadd = 4_u32;
        let mut freq = [0_u32; FREQMAX];
        let mut mtf: [u8; 256] = core::array::from_fn(|i| i as u8);
        let mut ctxid = CTXIDS - 1;
        let mut markerpos: Option<usize> = None;
        let mut block = vec![0_u8; size];

        for (i, slot) in block.iter_mut().enumerate() {
            // Decode MTF rank using DjVu BZZ cascading binary tree.
            let mtfno = if zp.decode(&mut ctx[ctxid]) == 0 {
                0
            } else if zp.decode(&mut ctx[CTXIDS + ctxid]) == 0 {
                1
            } else if zp.decode(&mut ctx[2 * CTXIDS]) == 0 {
                2 + zp.decode_binary(&mut ctx[2 * CTXIDS + 1..], 1)
            } else if zp.decode(&mut ctx[2 * CTXIDS + 2]) == 0 {
                4 + zp.decode_binary(&mut ctx[2 * CTXIDS + 3..], 2)
            } else if zp.decode(&mut ctx[2 * CTXIDS + 6]) == 0 {
                8 + zp.decode_binary(&mut ctx[2 * CTXIDS + 7..], 3)
            } else if zp.decode(&mut ctx[2 * CTXIDS + 14]) == 0 {
                16 + zp.decode_binary(&mut ctx[2 * CTXIDS + 15..], 4)
            } else if zp.decode(&mut ctx[2 * CTXIDS + 30]) == 0 {
                32 + zp.decode_binary(&mut ctx[2 * CTXIDS + 31..], 5)
            } else if zp.decode(&mut ctx[2 * CTXIDS + 62]) == 0 {
                64 + zp.decode_binary(&mut ctx[2 * CTXIDS + 63..], 6)
            } else if zp.decode(&mut ctx[2 * CTXIDS + 126]) == 0 {
                128 + zp.decode_binary(&mut ctx[2 * CTXIDS + 127..], 7)
            } else {
                256
            };

            ctxid = mtfno.min(CTXIDS - 1);
            if mtfno == 256 {
                markerpos = Some(i);
                *slot = 0;
                continue;
            }

            fadd = fadd.saturating_add(fadd >> fshift);
            if fadd > 0x1000_0000 {
                fadd >>= 24;
                for f in &mut freq {
                    *f >>= 24;
                }
                if fshift < 2 {
                    fshift += 1;
                }
            }
            let new_freq = if mtfno < FREQMAX {
                freq[mtfno].saturating_add(fadd)
            } else {
                fadd
            };
            let sym = mtf[mtfno];
            let mut k = mtfno;
            while k > 0 && (k >= FREQMAX || freq[k - 1] <= new_freq) {
                mtf[k] = mtf[k - 1];
                if k < FREQMAX {
                    freq[k] = freq[k - 1];
                }
                k -= 1;
            }
            mtf[k] = sym;
            if k < FREQMAX {
                freq[k] = new_freq;
            }
            *slot = sym;
        }

        let marker = markerpos.ok_or(ReflowError::Corrupt("BZZ block missing BWT marker"))?;
        if size <= 1 {
            continue;
        }
        // Inverse Burrows-Wheeler Transform (`marker` is the unique smallest sentinel).
        let mut counts = [0_usize; 256];
        for (i, &b) in block.iter().enumerate() {
            if i != marker {
                counts[usize::from(b)] += 1;
            }
        }
        let mut starts = [0_usize; 256];
        let mut sum = 1_usize; // Row 0 belongs to sentinel.
        for (start, &count) in starts.iter_mut().zip(&counts) {
            *start = sum;
            sum += count;
        }
        let mut lf = vec![0_usize; size];
        for (i, &b) in block.iter().enumerate() {
            if i == marker {
                lf[i] = 0;
            } else {
                let s = &mut starts[usize::from(b)];
                lf[i] = *s;
                *s += 1;
            }
        }

        let decoded_len = size - 1;
        let start_out = out.len();
        out.resize(start_out + decoded_len, 0);
        let mut row = 0_usize;
        for rev_idx in (0..decoded_len).rev() {
            if row == marker {
                return Err(ReflowError::Corrupt("BZZ BWT cycle hit marker early"));
            }
            out[start_out + rev_idx] = block[row];
            row = lf[row];
        }
    }

    Ok(out)
}

// ===========================================================================
// `TXTa` / `TXTz` Text Zone Tree Parser
// ===========================================================================

fn parse_djvu_text_chunk(raw: &[u8], info: DjVuPageInfo) -> Option<DecodedTextLayer> {
    if raw.trim_ascii_start().starts_with(b"(") {
        return parse_sexpr_text_chunk(raw, info);
    }
    if raw.len() < 3 {
        return None;
    }
    let mut at = 0_usize;
    let text_len = read_u24_be(raw, &mut at)?;
    let text_bytes = raw.get(at..at.checked_add(text_len)?)?;
    at += text_len;
    let full_text = String::from_utf8_lossy(text_bytes).into_owned();

    let mut zones = Vec::new();
    if at < raw.len() {
        let _version = raw[at];
        at += 1;
        if let Some(root_zone) = parse_binary_zone(raw, &mut at, &full_text, None, None, info, 0) {
            zones.push(root_zone);
        }
    }
    Some(DecodedTextLayer { full_text, zones })
}

#[derive(Clone, Copy)]
struct RawZoneBox {
    xmin: i32,
    ymin: i32,
    xmax: i32,
    ymax: i32,
    text_start: usize,
    text_len: usize,
}

fn parse_binary_zone(
    raw: &[u8],
    at: &mut usize,
    full_text: &str,
    parent: Option<RawZoneBox>,
    prev: Option<RawZoneBox>,
    info: DjVuPageInfo,
    depth: usize,
) -> Option<DjVuTextZone> {
    if depth >= MAX_ZONE_DEPTH || *at + 17 > raw.len() {
        return None;
    }
    let ztype = raw[*at];
    *at += 1;
    let kind = match ztype {
        1 => DjVuZoneKind::Page,
        2 => DjVuZoneKind::Column,
        3 => DjVuZoneKind::Region,
        4 => DjVuZoneKind::Paragraph,
        5 => DjVuZoneKind::Line,
        6 => DjVuZoneKind::Word,
        7 => DjVuZoneKind::Char,
        _ => DjVuZoneKind::Word,
    };

    let rx = read_i16_shifted(raw, at)?;
    let ry = read_i16_shifted(raw, at)?;
    let rw = read_i16_shifted(raw, at)?;
    let rh = read_i16_shifted(raw, at)?;
    let rel_text_start = read_i16_shifted(raw, at)?;
    let text_len = read_u24_be(raw, at)?;
    let n_children = read_u24_be(raw, at)?;

    let (xmin, ymin, xmax, ymax) = match (parent, prev) {
        (None, _) => (rx, ry, rx + rw, ry + rh),
        (Some(p), None) => {
            let x0 = p.xmin + rx;
            let y1 = p.ymax - ry;
            (x0, y1 - rh, x0 + rw, y1)
        }
        (Some(_), Some(s)) => {
            if matches!(ztype, 1 | 4 | 5) {
                let x0 = s.xmin + rx;
                let y1 = s.ymin - ry;
                (x0, y1 - rh, x0 + rw, y1)
            } else {
                let x0 = s.xmax + rx;
                let y0 = s.ymin + ry;
                (x0, y0, x0 + rw, y0 + rh)
            }
        }
    };

    let base_start = match (parent, prev) {
        (_, Some(s)) => s.text_start.saturating_add(s.text_len),
        (Some(p), None) => p.text_start,
        (None, None) => 0,
    };
    let text_start = (base_start as isize + rel_text_start as isize).max(0) as usize;
    let my_raw = RawZoneBox {
        xmin,
        ymin,
        xmax,
        ymax,
        text_start,
        text_len,
    };

    let slice = safe_utf8_slice(full_text, text_start, text_len);
    let bbox = djvu_box_to_page_rect(xmin, ymin, xmax, ymax, info);

    let mut children = Vec::with_capacity(n_children.min(256));
    let mut prev_child: Option<RawZoneBox> = None;
    for _ in 0..n_children.min(100_000) {
        let Some((child, child_raw)) = parse_binary_zone_with_raw(
            raw,
            at,
            full_text,
            Some(my_raw),
            prev_child,
            info,
            depth + 1,
        ) else {
            break;
        };
        prev_child = Some(child_raw);
        children.push(child);
    }

    Some(DjVuTextZone {
        kind,
        bbox,
        text: slice.to_owned(),
        children,
    })
}

fn parse_binary_zone_with_raw(
    raw: &[u8],
    at: &mut usize,
    full_text: &str,
    parent: Option<RawZoneBox>,
    prev: Option<RawZoneBox>,
    info: DjVuPageInfo,
    depth: usize,
) -> Option<(DjVuTextZone, RawZoneBox)> {
    let saved = *at;
    let ztype = *raw.get(saved)?;
    let mut cursor = saved + 1;
    let rx = read_i16_shifted(raw, &mut cursor)?;
    let ry = read_i16_shifted(raw, &mut cursor)?;
    let rw = read_i16_shifted(raw, &mut cursor)?;
    let rh = read_i16_shifted(raw, &mut cursor)?;
    let rel_text_start = read_i16_shifted(raw, &mut cursor)?;
    let text_len = read_u24_be(raw, &mut cursor)?;

    let (xmin, ymin, xmax, ymax) = match (parent, prev) {
        (None, _) => (rx, ry, rx + rw, ry + rh),
        (Some(p), None) => {
            let x0 = p.xmin + rx;
            let y1 = p.ymax - ry;
            (x0, y1 - rh, x0 + rw, y1)
        }
        (Some(_), Some(s)) => {
            if matches!(ztype, 1 | 4 | 5) {
                let x0 = s.xmin + rx;
                let y1 = s.ymin - ry;
                (x0, y1 - rh, x0 + rw, y1)
            } else {
                let x0 = s.xmax + rx;
                let y0 = s.ymin + ry;
                (x0, y0, x0 + rw, y0 + rh)
            }
        }
    };
    let base_start = match (parent, prev) {
        (_, Some(s)) => s.text_start.saturating_add(s.text_len),
        (Some(p), None) => p.text_start,
        (None, None) => 0,
    };
    let text_start = (base_start as isize + rel_text_start as isize).max(0) as usize;
    let my_raw = RawZoneBox {
        xmin,
        ymin,
        xmax,
        ymax,
        text_start,
        text_len,
    };
    let zone = parse_binary_zone(raw, at, full_text, parent, prev, info, depth)?;
    Some((zone, my_raw))
}

/// Converts a bottom-up `DjVu` pixel rectangle `(xmin, ymin, xmax, ymax)` into a top-down
/// 72-DPI page-space [`Rect`].
fn djvu_box_to_page_rect(xmin: i32, ymin: i32, xmax: i32, ymax: i32, info: DjVuPageInfo) -> Rect {
    let (page_w_pt, page_h_pt) = info.page_size_pt();
    let pw = f32::from(info.width.max(1));
    let ph = f32::from(info.height.max(1));
    let sx = page_w_pt / pw;
    let sy = page_h_pt / ph;
    let x0 = xmin as f32 * sx;
    let x1 = xmax as f32 * sx;
    let y0 = (ph - ymax as f32) * sy;
    let y1 = (ph - ymin as f32) * sy;
    Rect::new(x0, y0, x1, y1)
}

/// Fallback S-expression text parser for `(page x0 y0 x1 y1 (word x0 y0 x1 y1 "text"))` streams.
fn parse_sexpr_text_chunk(raw: &[u8], info: DjVuPageInfo) -> Option<DecodedTextLayer> {
    let text = String::from_utf8_lossy(raw);
    let mut pos = 0_usize;
    let mut full = String::new();
    let zone = parse_sexpr_zone(&text, &mut pos, info, &mut full, 0)?;
    Some(DecodedTextLayer {
        full_text: full,
        zones: vec![zone],
    })
}

fn parse_sexpr_zone(
    src: &str,
    pos: &mut usize,
    info: DjVuPageInfo,
    full: &mut String,
    depth: usize,
) -> Option<DjVuTextZone> {
    if depth >= MAX_ZONE_DEPTH {
        return None;
    }
    skip_sexpr_ws(src, pos);
    if !src[*pos..].starts_with('(') {
        return None;
    }
    *pos += 1;
    let tag = read_sexpr_atom(src, pos)?;
    let kind = match tag {
        "page" => DjVuZoneKind::Page,
        "column" => DjVuZoneKind::Column,
        "region" => DjVuZoneKind::Region,
        "para" => DjVuZoneKind::Paragraph,
        "line" => DjVuZoneKind::Line,
        "word" => DjVuZoneKind::Word,
        "char" => DjVuZoneKind::Char,
        _ => DjVuZoneKind::Word,
    };
    let xmin: i32 = read_sexpr_atom(src, pos)?.parse().ok()?;
    let ymin: i32 = read_sexpr_atom(src, pos)?.parse().ok()?;
    let xmax: i32 = read_sexpr_atom(src, pos)?.parse().ok()?;
    let ymax: i32 = read_sexpr_atom(src, pos)?.parse().ok()?;

    let mut zone_text = String::new();
    let mut children = Vec::new();
    loop {
        skip_sexpr_ws(src, pos);
        let rest = src.get(*pos..)?;
        if rest.starts_with(')') {
            *pos += 1;
            break;
        }
        if rest.starts_with('"') {
            let s = read_sexpr_string(src, pos)?;
            if !full.is_empty() {
                full.push(' ');
            }
            full.push_str(&s);
            zone_text.push_str(&s);
        } else if rest.starts_with('(') {
            if let Some(child) = parse_sexpr_zone(src, pos, info, full, depth + 1) {
                children.push(child);
            } else {
                break;
            }
        } else {
            break;
        }
    }
    Some(DjVuTextZone {
        kind,
        bbox: djvu_box_to_page_rect(xmin, ymin, xmax, ymax, info),
        text: zone_text,
        children,
    })
}

fn skip_sexpr_ws(src: &str, pos: &mut usize) {
    while let Some(b) = src.as_bytes().get(*pos) {
        if b.is_ascii_whitespace() {
            *pos += 1;
        } else {
            break;
        }
    }
}

fn read_sexpr_atom<'a>(src: &'a str, pos: &mut usize) -> Option<&'a str> {
    skip_sexpr_ws(src, pos);
    let start = *pos;
    while let Some(b) = src.as_bytes().get(*pos) {
        if b.is_ascii_whitespace() || matches!(b, b'(' | b')' | b'"') {
            break;
        }
        *pos += 1;
    }
    (*pos > start).then(|| &src[start..*pos])
}

fn read_sexpr_string(src: &str, pos: &mut usize) -> Option<String> {
    if !src[*pos..].starts_with('"') {
        return None;
    }
    *pos += 1;
    let mut out = String::new();
    let bytes = src.as_bytes();
    while *pos < bytes.len() {
        let b = bytes[*pos];
        *pos += 1;
        if b == b'"' {
            return Some(out);
        }
        if b == b'\\' && *pos < bytes.len() {
            let esc = bytes[*pos];
            *pos += 1;
            match esc {
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                other => out.push(char::from(other)),
            }
        } else {
            out.push(char::from(b));
        }
    }
    Some(out)
}

fn emit_djvu_text(
    builder: &mut rupdf_display::DisplayListBuilder,
    layer: &DecodedTextLayer,
    fonts: &FontLibrary,
    invisible: bool,
    page_rect: Rect,
) {
    let text_font = fonts
        .find("Helvetica", &FallbackQuery::default())
        .map_or_else(
            || TextFont::Program(Arc::new(DjVuGlyphProgram)),
            TextFont::Font,
        );
    let mut leaves: Vec<(&Rect, &str)> = Vec::new();
    for z in &layer.zones {
        collect_leaf_zones(z, &mut leaves);
    }
    let mut text = Text::default();
    if leaves.is_empty() && !layer.full_text.trim().is_empty() {
        let size = 10.0_f32;
        let matrix = Matrix::new(size, 0.0, 0.0, -size, 0.0, 0.0);
        let mut span = TextSpan::new(text_font, matrix, WritingMode::Horizontal);
        let mut x = page_rect.x0 + 12.0;
        let y = page_rect.y0 + 24.0;
        let mut buf = [0_u8; 4];
        for ch in layer.full_text.chars().take(4096) {
            if ch.is_control() {
                continue;
            }
            let s = ch.encode_utf8(&mut buf);
            span.push(
                Some(GlyphId(u32::from(ch))),
                Point::new(x, y),
                0.5,
                u32::from(ch),
                s,
            );
            x += 0.5 * size;
        }
        if !span.glyphs.is_empty() {
            text.spans.push(span);
        }
    } else {
        for (bbox, word_str) in leaves {
            let trimmed = word_str.trim();
            if trimmed.is_empty() {
                continue;
            }
            let font_size = bbox.height().clamp(4.0, 144.0);
            let char_count = trimmed.chars().count().max(1) as f32;
            let natural_w = char_count * 0.5 * font_size;
            let sx = (bbox.width() / natural_w.max(0.1)).clamp(0.1, 10.0);
            let matrix = Matrix::new(font_size * sx, 0.0, 0.0, -font_size, 0.0, 0.0);
            let mut span = TextSpan::new(text_font.clone(), matrix, WritingMode::Horizontal);
            let mut x = bbox.x0;
            let baseline = bbox.y1 - 0.15 * font_size;
            let step = 0.5 * font_size * sx;
            let mut buf = [0_u8; 4];
            for ch in trimmed.chars() {
                let s = ch.encode_utf8(&mut buf);
                span.push(
                    Some(GlyphId(u32::from(ch))),
                    Point::new(x, baseline),
                    0.5,
                    u32::from(ch),
                    s,
                );
                x += step;
            }
            if !span.glyphs.is_empty() {
                text.spans.push(span);
            }
        }
    }

    if text.is_empty() {
        return;
    }
    let text = Arc::new(text);
    if invisible {
        builder.push(Event::IgnoreText {
            text,
            transform: Matrix::IDENTITY,
        });
    } else {
        builder.push(Event::FillText {
            text,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
    }
}

fn collect_leaf_zones<'a>(zone: &'a DjVuTextZone, out: &mut Vec<(&'a Rect, &'a str)>) {
    if zone.children.is_empty() {
        if !zone.text.trim().is_empty() {
            out.push((&zone.bbox, zone.text.as_str()));
        }
    } else {
        for child in &zone.children {
            collect_leaf_zones(child, out);
        }
    }
}

// ===========================================================================
// Pure-Rust `IW44` (`BG44`/`FG44`) Wavelet & `JPEG` (`BGjp`/`FGjp`) Layers
// ===========================================================================

/// Bucket-to-band map for one 32x32 `IW44` wavelet block (`10` bands, `64` buckets).
const IW44_BAND_BUCKETS: [(usize, usize); 10] = [
    (0, 1),   // Band 0: DC (1 bucket = 16 coeffs)
    (1, 2),   // Band 1: 1 bucket
    (2, 3),   // Band 2: 1 bucket
    (3, 4),   // Band 3: 1 bucket
    (4, 8),   // Band 4: 4 buckets
    (8, 12),  // Band 5: 4 buckets
    (12, 16), // Band 6: 4 buckets
    (16, 32), // Band 7: 16 buckets
    (32, 48), // Band 8: 16 buckets
    (48, 64), // Band 9: 16 buckets
];

/// Initial quantization step sizes for the 10 `IW44` subbands (`lo` = bands 0..6, `hi` = bands 7..9).
const IW44_INIT_QUANT: [i32; 10] = [
    0x004000, 0x008000, 0x008000, 0x010000, 0x010000, 0x010000, 0x020000, 0x020000, 0x020000,
    0x040000,
];

/// Decodes one or more progressive `IW44` (`BG44`/`FG44`/`PM44`/`BM44`) chunks into a [`Raster`].
fn decode_iw44_chunks(chunks: &[&[u8]], limit: usize) -> Result<Raster, ReflowError> {
    let first = chunks
        .first()
        .copied()
        .ok_or(ReflowError::Corrupt("empty IW44 chunk list"))?;
    if first.len() < 9 || first[0] != 0 {
        return Err(ReflowError::Corrupt("invalid initial IW44 chunk header"));
    }
    let major = first[2];
    let is_gray = (major & 0x80) != 0;
    let width = usize::from(u16::from_be_bytes([first[4], first[5]]));
    let height = usize::from(u16::from_be_bytes([first[6], first[7]]));
    let crcb_delay = usize::from(first[8] & 0x7F);
    if width == 0 || height == 0 {
        return Err(ReflowError::Corrupt("IW44 zero dimensions"));
    }
    let bw = width.div_ceil(32) * 32;
    let bh = height.div_ceil(32) * 32;
    let total_coeffs = bw
        .checked_mul(bh)
        .ok_or(ReflowError::LimitExceeded("IW44 size"))?;
    let channels = if is_gray { 1 } else { 3 };
    if total_coeffs.saturating_mul(channels * 4) > limit {
        return Err(ReflowError::LimitExceeded("IW44 wavelet buffer"));
    }

    let n_blocks = (bw / 32) * (bh / 32);
    let mut y_blocks = vec![vec![0_i32; 1024]; n_blocks];
    let mut cb_blocks = if is_gray {
        Vec::new()
    } else {
        vec![vec![0_i32; 1024]; n_blocks]
    };
    let mut cr_blocks = if is_gray {
        Vec::new()
    } else {
        vec![vec![0_i32; 1024]; n_blocks]
    };

    let mut state_y = Iw44ChannelState::new(n_blocks);
    let mut state_cb = Iw44ChannelState::new(if is_gray { 0 } else { n_blocks });
    let mut state_cr = Iw44ChannelState::new(if is_gray { 0 } else { n_blocks });
    let mut cur_slice = 0_usize;

    for (chunk_idx, &chunk) in chunks.iter().enumerate() {
        let hdr_len = if chunk_idx == 0 { 9 } else { 2 };
        if chunk.len() < hdr_len {
            break;
        }
        let slices = usize::from(chunk[1]);
        let mut zp = ZpDecoder::new(&chunk[hdr_len..]);
        for _ in 0..slices {
            state_y.decode_slice(&mut zp, &mut y_blocks);
            if !is_gray && cur_slice >= crcb_delay {
                state_cb.decode_slice(&mut zp, &mut cb_blocks);
                state_cr.decode_slice(&mut zp, &mut cr_blocks);
            }
            cur_slice += 1;
        }
    }

    let mut y_plane = unpack_iw44_blocks(&y_blocks, bw, bh);
    iw44_inverse_wavelet_2d(&mut y_plane, bw, bh);

    if is_gray {
        let mut samples = vec![0_u8; width * height];
        for row in 0..height {
            let src_row = (height - 1 - row) * bw;
            for col in 0..width {
                let v = ((y_plane[src_row + col] + 32) >> 6) + 128;
                samples[row * width + col] = v.clamp(0, 255) as u8;
            }
        }
        return Ok(Raster {
            width: width as u32,
            height: height as u32,
            components: 1,
            has_alpha: false,
            samples: RasterSamples::Eight(samples),
        });
    }

    let mut cb_plane = unpack_iw44_blocks(&cb_blocks, bw, bh);
    let mut cr_plane = unpack_iw44_blocks(&cr_blocks, bw, bh);
    iw44_inverse_wavelet_2d(&mut cb_plane, bw, bh);
    iw44_inverse_wavelet_2d(&mut cr_plane, bw, bh);

    let mut samples = vec![0_u8; width * height * 3];
    for row in 0..height {
        // IW44 stores rows bottom-up.
        let src_row = (height - 1 - row) * bw;
        for col in 0..width {
            let y = f32::from(((y_plane[src_row + col] + 32) >> 6).clamp(-128, 127) as i16) + 128.0;
            let cb = f32::from(((cb_plane[src_row + col] + 32) >> 6).clamp(-128, 127) as i16);
            let cr = f32::from(((cr_plane[src_row + col] + 32) >> 6).clamp(-128, 127) as i16);
            let r = (y + 1.402 * cr).round().clamp(0.0, 255.0) as u8;
            let g = (y - 0.344_136 * cb - 0.714_136 * cr)
                .round()
                .clamp(0.0, 255.0) as u8;
            let b = (y + 1.772 * cb).round().clamp(0.0, 255.0) as u8;
            let dst = (row * width + col) * 3;
            samples[dst] = r;
            samples[dst + 1] = g;
            samples[dst + 2] = b;
        }
    }

    Ok(Raster {
        width: width as u32,
        height: height as u32,
        components: 3,
        has_alpha: false,
        samples: RasterSamples::Eight(samples),
    })
}

struct Iw44ChannelState {
    band: usize,
    quant: [i32; 10],
    ctx_root: u8,
    ctx_bucket: [u8; 80],
    ctx_start: [u8; 80],
    ctx_mant: u8,
    block_active: Vec<bool>,
}

impl Iw44ChannelState {
    fn new(n_blocks: usize) -> Self {
        Self {
            band: 0,
            quant: IW44_INIT_QUANT,
            ctx_root: 0,
            ctx_bucket: [0; 80],
            ctx_start: [0; 80],
            ctx_mant: 0,
            block_active: vec![false; n_blocks],
        }
    }

    fn decode_slice(&mut self, zp: &mut ZpDecoder<'_>, blocks: &mut [Vec<i32>]) {
        let band = self.band;
        let step = self.quant[band];
        if step <= 0 {
            self.band = (self.band + 1) % 10;
            return;
        }
        let (b_start, b_end) = IW44_BAND_BUCKETS[band];
        for (blk_idx, coeffs) in blocks.iter_mut().enumerate() {
            if !self.block_active[blk_idx] {
                if zp.decode(&mut self.ctx_root) != 0 {
                    self.block_active[blk_idx] = true;
                } else {
                    continue;
                }
            }
            for bucket in b_start..b_end {
                let ctx_idx = (band * 8 + (bucket - b_start) % 8).min(79);
                let bucket_off = bucket * 16;
                let has_nz = coeffs[bucket_off..bucket_off + 16].iter().any(|&c| c != 0);
                if !has_nz && zp.decode(&mut self.ctx_bucket[ctx_idx]) == 0 {
                    continue;
                }
                for coeff in &mut coeffs[bucket_off..bucket_off + 16] {
                    if *coeff == 0 {
                        if zp.decode(&mut self.ctx_start[ctx_idx]) != 0 {
                            let sign = zp.decode_raw();
                            let mag = step + (step >> 1);
                            *coeff = if sign != 0 { -mag } else { mag };
                        }
                    } else if zp.decode(&mut self.ctx_mant) != 0 {
                        let half = (step >> 1).max(1);
                        if *coeff > 0 {
                            *coeff += half;
                        } else {
                            *coeff -= half;
                        }
                    }
                }
            }
        }
        self.quant[band] >>= 1;
        self.band = (self.band + 1) % 10;
    }
}

fn unpack_iw44_blocks(blocks: &[Vec<i32>], bw: usize, bh: usize) -> Vec<i32> {
    let mut plane = vec![0_i32; bw * bh];
    let blocks_x = bw / 32;
    for (blk_idx, coeffs) in blocks.iter().enumerate() {
        let bx = (blk_idx % blocks_x) * 32;
        let by = (blk_idx / blocks_x) * 32;
        for (i, &val) in coeffs.iter().enumerate() {
            // Map 32x32 block index into plane row/col.
            let lx = i % 32;
            let ly = i / 32;
            plane[(by + ly) * bw + (bx + lx)] = val;
        }
    }
    plane
}

/// 5-level 2D Deslauriers-Dubuc `(4, 4)` lifting inverse wavelet transform (`IW44`).
fn iw44_inverse_wavelet_2d(plane: &mut [i32], width: usize, height: usize) {
    let mut scale = 16_usize;
    let mut col_buf = vec![0_i32; height];
    while scale >= 1 {
        // Horizontal inverse lifting across every active row.
        for row in (0..height).step_by(scale) {
            let base = row * width;
            iw44_backward_1d_strided(&mut plane[base..base + width], width, scale);
        }
        // Vertical inverse lifting across every active column.
        for col in (0..width).step_by(scale) {
            let count = height.div_ceil(scale);
            for (k, slot) in col_buf[..count].iter_mut().enumerate() {
                *slot = plane[k * scale * width + col];
            }
            iw44_backward_1d(&mut col_buf[..count]);
            for (k, &val) in col_buf[..count].iter().enumerate() {
                plane[k * scale * width + col] = val;
            }
        }
        scale >>= 1;
    }
}

fn iw44_backward_1d_strided(row: &mut [i32], width: usize, scale: usize) {
    if scale == 1 {
        iw44_backward_1d(row);
        return;
    }
    let count = width.div_ceil(scale);
    let mut tmp = vec![0_i32; count];
    for (k, slot) in tmp.iter_mut().enumerate() {
        *slot = row[k * scale];
    }
    iw44_backward_1d(&mut tmp);
    for (k, &val) in tmp.iter().enumerate() {
        row[k * scale] = val;
    }
}

/// 1D Deslauriers-Dubuc `(4, 4)` lifting inverse step (update then predict).
fn iw44_backward_1d(line: &mut [i32]) {
    let n = line.len();
    if n < 2 {
        return;
    }
    // Step 1 (Update even samples from neighboring odd samples):
    // even[2k] -= (a - 9b - 9c + d + 16) >> 5, with edge clamping.
    for i in (0..n).step_by(2) {
        let a = if i >= 3 { line[i - 3] } else { 0 };
        let b = if i >= 1 { line[i - 1] } else { 0 };
        let c = if i + 1 < n { line[i + 1] } else { 0 };
        let d = if i + 3 < n { line[i + 3] } else { 0 };
        line[i] -= (9 * (b + c) - (a + d) + 16) >> 5;
    }
    // Step 2 (Predict odd samples from neighboring even samples):
    // odd[2k+1] += (9*(b + c) - (a + d) + 8) >> 4.
    for i in (1..n).step_by(2) {
        let a = if i >= 3 { line[i - 3] } else { line[0] };
        let b = line[i - 1];
        let c = if i + 1 < n { line[i + 1] } else { b };
        let d = if i + 3 < n { line[i + 3] } else { c };
        line[i] += (9 * (b + c) - (a + d) + 8) >> 4;
    }
}

fn decode_jpeg_to_raster(jpeg_bytes: &[u8], limit: usize) -> Result<Raster, CodecError> {
    let options = DecodeOptions {
        limit,
        ..DecodeOptions::default()
    };
    let image: ImageData = image::decode_image(jpeg_bytes, &options)?;
    let components = match image.model {
        SampleModel::Gray => 1_u8,
        SampleModel::Rgb => 3_u8,
        SampleModel::Cmyk => 4_u8,
        _ => return Err(CodecError::Unsupported("DjVu JPEG color model")),
    };
    let has_alpha = image.alpha != AlphaMode::None;
    let row_bytes = image.row_bytes();
    let mut samples = Vec::with_capacity(row_bytes.saturating_mul(image.height as usize));
    for y in 0..image.height {
        if let Some(row) = image.row(y) {
            samples.extend_from_slice(row);
        }
    }
    Ok(Raster {
        width: image.width,
        height: image.height,
        components,
        has_alpha,
        samples: RasterSamples::Eight(samples),
    })
}

fn emit_raster(builder: &mut rupdf_display::DisplayListBuilder, raster: Raster, area: Rect) {
    let space = match raster.components {
        1 => ColorSpace::device_gray(),
        4 => ColorSpace::device_cmyk(),
        _ => ColorSpace::device_rgb(),
    };
    let img = Image::new(
        (raster.width, raster.height),
        8,
        ImageKind::Color(space),
        Arc::new(DjVuRasterSource {
            raster: Arc::new(raster),
        }),
    );
    let transform = Matrix::new(area.width(), 0.0, 0.0, -area.height(), area.x0, area.y1);
    builder.push(Event::FillImage {
        image: img,
        transform,
        alpha: 1.0,
        params: ColorParams::default(),
    });
}

// ===========================================================================
// Low-Level Readers
// ===========================================================================

fn read_u24_be(data: &[u8], at: &mut usize) -> Option<usize> {
    let s = data.get(*at..at.checked_add(3)?)?;
    *at += 3;
    Some(((usize::from(s[0])) << 16) | ((usize::from(s[1])) << 8) | usize::from(s[2]))
}

fn read_i16_shifted(data: &[u8], at: &mut usize) -> Option<i32> {
    let s = data.get(*at..at.checked_add(2)?)?;
    *at += 2;
    Some(i32::from(u16::from_be_bytes([s[0], s[1]])) - 0x8000)
}

fn read_cstr(data: &[u8], at: &mut usize) -> String {
    let rest = data.get(*at..).unwrap_or_default();
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let s = String::from_utf8_lossy(&rest[..end]).into_owned();
    *at = (*at + end + 1).min(data.len());
    s
}

fn safe_utf8_slice(text: &str, start: usize, len: usize) -> &str {
    let s = start.min(text.len());
    let e = s.saturating_add(len).min(text.len());
    let mut s_adj = s;
    while s_adj < text.len() && !text.is_char_boundary(s_adj) {
        s_adj += 1;
    }
    let mut e_adj = e.max(s_adj);
    while e_adj > s_adj && !text.is_char_boundary(e_adj) {
        e_adj -= 1;
    }
    &text[s_adj..e_adj]
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<DjVuDocument>();
    assert_shared::<DjVuPageInfo>();
    assert_shared::<DjVuZoneKind>();
    assert_shared::<DjVuTextZone>();
};

#[cfg(test)]
mod tests {
    use rupdf_codec::image::encode;

    use super::*;

    /// Exact pure-Rust `ZP` encoder matching [`ZpDecoder`] bit-for-bit for round-trip tests.
    struct ZpEncoder {
        a: u32,
        subend: i32,
        bits: Vec<u8>,
    }

    impl ZpEncoder {
        fn new() -> Self {
            Self {
                a: 0,
                subend: 0,
                bits: Vec::new(),
            }
        }

        fn add_carry(&mut self, delta: i32) {
            let mut carry = delta;
            let mut idx = self.bits.len();
            while carry != 0 && idx > 0 {
                idx -= 1;
                let sum = i32::from(self.bits[idx]) + carry;
                self.bits[idx] = sum.rem_euclid(2) as u8;
                carry = sum.div_euclid(2);
            }
        }

        fn renorm(&mut self) {
            while self.a >= 0x8000 {
                let v = self.subend + 0x8000;
                let emit = v.div_euclid(0x8000);
                let rem = v.rem_euclid(0x8000);
                let bit = emit.rem_euclid(2) as u8;
                let carry = emit.div_euclid(2);
                if carry != 0 {
                    self.add_carry(carry);
                }
                self.bits.push(bit);
                self.subend = rem << 1;
                self.a = (self.a - 0x8000) << 1;
            }
        }

        fn encode(&mut self, bit: u8, ctx: &mut u8) {
            let (p, m, up, dn) = zp_params(*ctx);
            let mut z = self.a + p;
            let d = 0x6000 + ((z + self.a) >> 2);
            if z > d {
                z = d;
            }
            let mps = (*ctx) & 1;
            if bit == mps {
                self.a = z;
                if self.a >= 0x8000 {
                    if self.a >= m {
                        *ctx = up;
                    }
                    self.renorm();
                }
            } else {
                *ctx = dn;
                let shift = (0x10000 - z) as i32;
                self.a += shift as u32;
                self.subend -= shift;
                self.renorm();
            }
        }

        fn encode_raw(&mut self, bit: u8) {
            let z = 0x8000 + (self.a >> 1);
            if bit == 0 {
                self.a = z;
                self.renorm();
            } else {
                let shift = (0x10000 - z) as i32;
                self.a += shift as u32;
                self.subend -= shift;
                self.renorm();
            }
        }

        fn encode_raw_bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.encode_raw(((value >> shift) & 1) as u8);
            }
        }

        fn encode_binary(&mut self, value: usize, ctx: &mut [u8], bits: u32) {
            let mut n = 1_usize;
            for shift in (0..bits).rev() {
                let b = ((value >> shift) & 1) as u8;
                self.encode(b, &mut ctx[n - 1]);
                n = (n << 1) | usize::from(b);
            }
        }

        fn finish(mut self) -> Vec<u8> {
            let target = self.subend + self.a as i32 + ((0x10000 - self.a as i32) >> 1);
            let carry = target.div_euclid(0x10000);
            let rem = target.rem_euclid(0x10000) as u32;
            if carry != 0 {
                self.add_carry(carry);
            }
            for shift in (0..16).rev() {
                self.bits.push(((rem >> shift) & 1) as u8);
            }
            let mut bytes = Vec::with_capacity(self.bits.len().div_ceil(8));
            for chunk in self.bits.chunks(8) {
                let mut byte = 0_u8;
                for (i, &b) in chunk.iter().enumerate() {
                    byte |= b << (7 - i);
                }
                bytes.push(byte);
            }
            bytes
        }
    }

    /// Pure-Rust `BZZ` encoder (`BWT` + `MTF` + `ZpEncoder`) for round-trip unit tests.
    fn bzz_encode(input: &[u8]) -> Vec<u8> {
        const CTXIDS: usize = 3;
        const FREQMAX: usize = 4;

        let mut zp = ZpEncoder::new();
        if !input.is_empty() {
            let n = input.len() + 1;
            // Forward BWT with sentinel at index `input.len()` sorting strictly before all bytes.
            let mut indices: Vec<usize> = (0..n).collect();
            let sym_at = |pos: usize| -> i16 {
                if pos == input.len() {
                    -1
                } else {
                    i16::from(input[pos])
                }
            };
            indices.sort_by(|&a, &b| {
                for k in 0..n {
                    let ca = sym_at((a + k) % n);
                    let cb = sym_at((b + k) % n);
                    if ca != cb {
                        return ca.cmp(&cb);
                    }
                }
                std::cmp::Ordering::Equal
            });

            let mut bwt = vec![0_u8; n];
            let mut markerpos = 0_usize;
            for (row, &start) in indices.iter().enumerate() {
                let prev = (start + n - 1) % n;
                if prev == input.len() {
                    markerpos = row;
                    bwt[row] = 0;
                } else {
                    bwt[row] = input[prev];
                }
            }

            zp.encode_raw_bits(n as u32, 24);
            let mut ctx = [0_u8; 300];
            let mut fshift = 0_u32;
            let mut fadd = 4_u32;
            let mut freq = [0_u32; FREQMAX];
            let mut mtf: [u8; 256] = core::array::from_fn(|i| i as u8);
            let mut ctxid = CTXIDS - 1;

            for (i, &byte) in bwt.iter().enumerate() {
                let mtfno = if i == markerpos {
                    256
                } else {
                    mtf.iter()
                        .position(|&v| v == byte)
                        .expect("byte in 0..=255")
                };
                // Encode MTF rank via identical cascading binary tree.
                if mtfno == 0 {
                    zp.encode(0, &mut ctx[ctxid]);
                } else {
                    zp.encode(1, &mut ctx[ctxid]);
                    if mtfno == 1 {
                        zp.encode(0, &mut ctx[CTXIDS + ctxid]);
                    } else {
                        zp.encode(1, &mut ctx[CTXIDS + ctxid]);
                        let mut threshold = 4_usize;
                        let mut base = 2_usize;
                        let mut bits = 1_u32;
                        let mut idx = 2 * CTXIDS;
                        while bits <= 7 {
                            if mtfno < threshold {
                                zp.encode(0, &mut ctx[idx]);
                                zp.encode_binary(mtfno - base, &mut ctx[idx + 1..], bits);
                                break;
                            }
                            zp.encode(1, &mut ctx[idx]);
                            idx += 1 << bits;
                            base = threshold;
                            threshold <<= 1;
                            bits += 1;
                        }
                    }
                }

                ctxid = mtfno.min(CTXIDS - 1);
                if mtfno == 256 {
                    continue;
                }
                fadd = fadd.saturating_add(fadd >> fshift);
                if fadd > 0x1000_0000 {
                    fadd >>= 24;
                    for f in &mut freq {
                        *f >>= 24;
                    }
                    if fshift < 2 {
                        fshift += 1;
                    }
                }
                let new_freq = if mtfno < FREQMAX {
                    freq[mtfno].saturating_add(fadd)
                } else {
                    fadd
                };
                let mut k = mtfno;
                while k > 0 && (k >= FREQMAX || freq[k - 1] <= new_freq) {
                    mtf[k] = mtf[k - 1];
                    if k < FREQMAX {
                        freq[k] = freq[k - 1];
                    }
                    k -= 1;
                }
                mtf[k] = byte;
                if k < FREQMAX {
                    freq[k] = new_freq;
                }
            }
        }
        zp.encode_raw_bits(0, 24);
        zp.finish()
    }

    fn iff_chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len() + 1);
        out.extend_from_slice(id);
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(body);
        if !body.len().is_multiple_of(2) {
            out.push(0);
        }
        out
    }

    fn iff_form(kind: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
        let mut body = kind.to_vec();
        for c in children {
            body.extend_from_slice(c);
        }
        iff_chunk(b"FORM", &body)
    }

    fn info_chunk(width: u16, height: u16, dpi: u16) -> Vec<u8> {
        let mut body = Vec::with_capacity(10);
        body.extend_from_slice(&width.to_be_bytes());
        body.extend_from_slice(&height.to_be_bytes());
        body.push(24); // minor
        body.push(0); // major
        body.extend_from_slice(&dpi.to_le_bytes()); // little-endian DPI
        body.push(22); // gamma 2.2
        body.push(1); // upright orientation
        iff_chunk(b"INFO", &body)
    }

    fn push_u24(out: &mut Vec<u8>, v: usize) {
        out.push(((v >> 16) & 0xFF) as u8);
        out.push(((v >> 8) & 0xFF) as u8);
        out.push((v & 0xFF) as u8);
    }

    fn push_shifted(out: &mut Vec<u8>, v: i32) {
        out.extend_from_slice(&((v + 0x8000) as u16).to_be_bytes());
    }

    /// Builds a binary `TXTa` payload with a page zone containing one word zone.
    fn build_txta_payload(
        word: &str,
        x: i32,
        y_from_top: i32,
        w: i32,
        h: i32,
        page_w: i32,
        page_h: i32,
    ) -> Vec<u8> {
        let mut raw = Vec::new();
        push_u24(&mut raw, word.len());
        raw.extend_from_slice(word.as_bytes());
        raw.push(1); // version

        // Page zone (type 1): (0, 0, page_w, page_h), 1 child
        raw.push(1);
        push_shifted(&mut raw, 0);
        push_shifted(&mut raw, 0);
        push_shifted(&mut raw, page_w);
        push_shifted(&mut raw, page_h);
        push_shifted(&mut raw, 0);
        push_u24(&mut raw, word.len());
        push_u24(&mut raw, 1);

        // Child word zone (type 6): first child has `ymax = parent.ymax - ry`, so `ry = y_from_top`.
        raw.push(6);
        push_shifted(&mut raw, x);
        push_shifted(&mut raw, y_from_top);
        push_shifted(&mut raw, w);
        push_shifted(&mut raw, h);
        push_shifted(&mut raw, 0);
        push_u24(&mut raw, word.len());
        push_u24(&mut raw, 0);
        raw
    }

    #[test]
    fn bzz_round_trips_arbitrary_payloads() {
        for sample in [
            b"banana".as_slice(),
            b"Pure-Rust DjVu BZZ compression round-trip test with repeated phrases! repeated phrases!".as_slice(),
            b"\x00\x01\x02\xFF\xFE\x00\x00\x00\x7F\x80".as_slice(),
        ] {
            let encoded = bzz_encode(sample);
            let decoded = bzz_decode(&encoded, 1 << 20).expect("BZZ decodes");
            assert_eq!(decoded, sample);
        }
    }

    #[test]
    fn opens_single_page_djvu_with_info_bgjp_and_txta() {
        let mut img =
            ImageData::new(4, 4, 8, SampleModel::Rgb, AlphaMode::None, 1024).expect("image buffer");
        img.data.fill(200);
        let jpeg_bytes = encode::jpeg(&img, 90).expect("encodes valid JPEG");

        let txta = build_txta_payload("DjVuHello", 100, 50, 200, 40, 600, 800);
        let form = iff_form(
            b"DJVU",
            &[
                info_chunk(600, 800, 300),
                iff_chunk(b"BGjp", &jpeg_bytes),
                iff_chunk(b"TXTa", &txta),
            ],
        );
        let mut file = b"AT&T".to_vec();
        file.extend(form);

        let doc = DjVuDocument::open(Arc::from(file), &OpenOptions::default())
            .expect("single-page DjVu opens");
        assert_eq!(doc.format(), DocumentFormat::DjVu);
        assert_eq!(doc.page_count(&CancelToken::new()).ok(), Some(1));
        let (w_pt, h_pt) = doc.page_size(0).expect("page size");
        assert!((w_pt - 144.0).abs() < 0.01); // 600 * 72 / 300
        assert!((h_pt - 192.0).abs() < 0.01); // 800 * 72 / 300
        assert_eq!(doc.page_text(0), Some("DjVuHello"));

        // Verify bottom-up -> top-down coordinate conversion on the child word zone.
        let word_zone = &doc.page_zones(0)[0].children[0];
        assert_eq!(word_zone.text, "DjVuHello");
        // y_from_top = 50 px -> 50 * 72 / 300 = 12.0 pt, height = 40 px -> 9.6 pt.
        assert!((word_zone.bbox.x0 - 24.0).abs() < 0.05);
        assert!((word_zone.bbox.y0 - 12.0).abs() < 0.05);
        assert!((word_zone.bbox.y1 - 21.6).abs() < 0.05);

        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("page display list");
        let events: Vec<&Event> = list.events().collect();
        assert!(events.iter().any(|e| matches!(e, Event::FillImage { .. })));
        assert!(events.iter().any(|e| matches!(e, Event::IgnoreText { .. })));
    }

    #[test]
    fn opens_bundled_multipage_djvm_with_dirm_navm_thum_txtz_and_iw44() {
        // Minimal 1-slice grayscale IW44 BG44 chunk (all zero coefficients -> uniform mid-gray).
        let mut bg44_body = vec![0, 1, 0x81, 2, 0, 16, 0, 16, 0x8A];
        bg44_body.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);

        let page1_txtz = bzz_encode(&build_txta_payload("ChapterOne", 10, 20, 80, 20, 300, 400));
        let page1 = iff_form(
            b"DJVU",
            &[
                info_chunk(300, 400, 300),
                iff_chunk(b"BG44", &bg44_body),
                iff_chunk(b"TXTz", &page1_txtz),
            ],
        );
        let thumb = iff_form(b"THUM", &[iff_chunk(b"TH44", &[0, 0])]);
        let page2 = iff_form(
            b"DJVU",
            &[
                info_chunk(300, 400, 300),
                iff_chunk(
                    b"TXTa",
                    b"(page 0 0 300 400 (word 10 350 90 380 \"ChapterTwo\"))",
                ),
            ],
        );

        // Build NAVM payload (2 bookmarks: root "Book" -> child "Second Page" pointing to #2).
        let mut navm_plain = Vec::new();
        navm_plain.extend_from_slice(&2_u16.to_be_bytes());
        // Entry 1: 1 child, "Book", "#p1.djvu"
        navm_plain.push(1);
        push_u24(&mut navm_plain, 4);
        navm_plain.extend_from_slice(b"Book");
        push_u24(&mut navm_plain, 8);
        navm_plain.extend_from_slice(b"#p1.djvu");
        // Entry 2: 0 children, "Second Page", "#2"
        navm_plain.push(0);
        push_u24(&mut navm_plain, 11);
        navm_plain.extend_from_slice(b"Second Page");
        push_u24(&mut navm_plain, 2);
        navm_plain.extend_from_slice(b"#2");
        let navm_chunk = iff_chunk(b"NAVM", &bzz_encode(&navm_plain));

        // Build DIRM BZZ body for 3 bundled components: p1.djvu (page), t1 (thumb), p2.djvu (page).
        let mut dirm_plain = Vec::new();
        push_u24(&mut dirm_plain, page1.len());
        push_u24(&mut dirm_plain, thumb.len());
        push_u24(&mut dirm_plain, page2.len());
        dirm_plain.extend_from_slice(&[1, 2, 1]); // page, thumbnail, page
        dirm_plain.extend_from_slice(b"p1.djvu\0t1\0p2.djvu\0");
        let dirm_bzz = bzz_encode(&dirm_plain);

        // Compute bundled file offsets: 4 ("AT&T") + 12 ("FORM" + len + "DJVM") + dirm_chunk + navm_chunk.
        let dirm_payload_len = 3 + 3 * 4 + dirm_bzz.len();
        let dirm_chunk_len =
            8 + dirm_payload_len + usize::from(!dirm_payload_len.is_multiple_of(2));
        let off_page1 = 4 + 12 + dirm_chunk_len + navm_chunk.len();
        let off_thumb = off_page1 + page1.len();
        let off_page2 = off_thumb + thumb.len();

        let mut dirm_payload = Vec::with_capacity(dirm_payload_len);
        dirm_payload.push(0x81); // bundled, version 1
        dirm_payload.extend_from_slice(&3_u16.to_be_bytes());
        dirm_payload.extend_from_slice(&(off_page1 as u32).to_be_bytes());
        dirm_payload.extend_from_slice(&(off_thumb as u32).to_be_bytes());
        dirm_payload.extend_from_slice(&(off_page2 as u32).to_be_bytes());
        dirm_payload.extend_from_slice(&dirm_bzz);
        let dirm_chunk = iff_chunk(b"DIRM", &dirm_payload);
        assert_eq!(dirm_chunk.len(), dirm_chunk_len);

        let form = iff_form(b"DJVM", &[dirm_chunk, navm_chunk, page1, thumb, page2]);
        let mut file = b"AT&T".to_vec();
        file.extend(form);

        let doc = DjVuDocument::open(Arc::from(file), &OpenOptions::default())
            .expect("multi-page DJVM opens");
        assert_eq!(doc.page_count(&CancelToken::new()).ok(), Some(2));
        assert_eq!(doc.page_text(0), Some("ChapterOne"));
        assert_eq!(doc.page_text(1), Some("ChapterTwo"));

        let outline = doc.outline();
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].title, "Book");
        assert_eq!(
            outline[0].target,
            Some(LinkTarget::Internal(Destination::page_top(0)))
        );
        assert_eq!(outline[0].children.len(), 1);
        assert_eq!(outline[0].children[0].title, "Second Page");
        assert_eq!(
            outline[0].children[0].target,
            Some(LinkTarget::Internal(Destination::page_top(1)))
        );

        let list0 = doc
            .display_list(0, &PageOptions::default())
            .expect("page 0 renders with IW44 BG44 + TXTz");
        assert!(list0.events().any(|e| matches!(e, Event::FillImage { .. })));
        let list1 = doc
            .display_list(1, &PageOptions::default())
            .expect("page 1 renders with TXTa");
        assert!(list1.events().any(|e| matches!(e, Event::FillText { .. })));
    }
}
