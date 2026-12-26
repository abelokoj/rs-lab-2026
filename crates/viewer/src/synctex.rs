//! Pure-Rust `SyncTeX` (`.synctex` and `.synctex.gz`) parser and forward/inverse search index
//! (`E-74`).
//!
//! Parses `SyncTeX` headers (`SyncTeX Version`, `Input:<tag>:<path>`, `Magnification`, `Unit`,
//! `X Offset`, `Y Offset`), page blocks (`{N ... }N`), and `vbox`/`hbox`/void/current/kern/glue/
//! math records (`[`, `(`, `v`, `h`, `x`, `k`, `g`, `$`). Supports both plain `.synctex` text
//! streams and RFC 1952 gzip-compressed `.synctex.gz` files in pure Rust.

use std::collections::BTreeMap;

use rupdf::codec::{CodecError, Filter, Predictor, decode as codec_decode};
use rupdf_core::{Point, Rect};

use crate::error::ViewerError;

/// Maximum uncompressed `.synctex` byte size accepted (64 MiB) to guard against zip bombs.
const MAX_SYNCTEX_BYTES: usize = 64 * 1024 * 1024;

/// Default height above baseline (in points) for point-like records (`x`, `g`, `$`, `k`) when
/// outside any enclosing `hbox`/`vbox`.
const DEFAULT_POINT_HEIGHT_PT: f32 = 10.0;

/// Default depth below baseline (in points) for point-like records outside any enclosing box.
const DEFAULT_POINT_DEPTH_PT: f32 = 2.0;

/// Default width (in points) for point-like records with no explicit width.
const DEFAULT_POINT_WIDTH_PT: f32 = 12.0;

/// One PDF highlight target returned by [`SyncTeXIndex::forward_search`].
#[derive(Debug, Clone, PartialEq)]
pub struct SyncTeXTarget {
    /// 0-based PDF page index.
    pub page: usize,
    /// Highlight bounding rectangle in page space (points, origin top-left, y down).
    pub rect: Rect,
}

/// Source-code location returned by [`SyncTeXIndex::inverse_search`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncTeXSourceLocation {
    /// Source file path from the matching `Input:<tag>:<path>` declaration.
    pub file: String,
    /// 1-based line number in the `TeX` source file.
    pub line: u32,
    /// Optional 1-based column number when recorded in the `SyncTeX` stream.
    pub column: Option<u32>,
}

/// Classification of one parsed `SyncTeX` page record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SyncTeXNodeKind {
    /// Vertical box start (`[`).
    VBox,
    /// Horizontal box start (`(`).
    HBox,
    /// Void vertical box (`v`).
    VoidVBox,
    /// Void horizontal box (`h`).
    VoidHBox,
    /// Current point record (`x`).
    Current,
    /// Kern record (`k`).
    Kern,
    /// Glue record (`g`).
    Glue,
    /// Math record (`$`).
    Math,
}

impl SyncTeXNodeKind {
    /// Returns a specificity rank (higher is preferred over outer container boxes during search).
    const fn specificity(self) -> u8 {
        match self {
            Self::VBox => 1,
            Self::VoidVBox => 2,
            Self::HBox => 3,
            Self::VoidHBox => 4,
            Self::Glue | Self::Kern => 5,
            Self::Current | Self::Math => 6,
        }
    }
}

#[derive(Debug, Clone)]
struct SyncTeXRecord {
    kind: SyncTeXNodeKind,
    tag: u32,
    line: u32,
    column: Option<u32>,
    page: usize,
    rect: Rect,
}

/// Parsed `SyncTeX` bidirectional search index supporting forward and inverse lookups (`E-74`).
#[derive(Debug, Clone)]
pub struct SyncTeXIndex {
    version: u32,
    magnification: i64,
    unit: i64,
    x_offset: i64,
    y_offset: i64,
    inputs: BTreeMap<u32, String>,
    pages: BTreeMap<usize, Vec<SyncTeXRecord>>,
}

impl SyncTeXIndex {
    /// Parses a plain `.synctex` or gzip-compressed `.synctex.gz` byte slice into a searchable
    /// [`SyncTeXIndex`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] if gzip decompression fails, the stream exceeds size
    /// limits, or no `SyncTeX Version` header is present.
    pub fn parse(bytes: &[u8]) -> Result<Self, ViewerError> {
        let unpacked;
        let text_bytes = if is_gzip_header(bytes) {
            unpacked = decompress_gzip_synctex(bytes, MAX_SYNCTEX_BYTES)?;
            unpacked.as_slice()
        } else {
            if bytes.len() > MAX_SYNCTEX_BYTES {
                return Err(ViewerError::InvalidState(
                    "SyncTeX file exceeds size limit".to_owned(),
                ));
            }
            bytes
        };

        let text = String::from_utf8_lossy(text_bytes);
        let mut version: Option<u32> = None;
        let mut magnification: i64 = 1000;
        let mut unit: i64 = 1;
        let mut x_offset: i64 = 0;
        let mut y_offset: i64 = 0;
        let mut inputs: BTreeMap<u32, String> = BTreeMap::new();
        let mut pages: BTreeMap<usize, Vec<SyncTeXRecord>> = BTreeMap::new();

        let mut in_content = false;
        let mut current_page: Option<usize> = None;
        let mut prev_h: i64 = 0;
        let mut prev_v: i64 = 0;
        let mut box_stack: Vec<Rect> = Vec::new();

        // Scale from SyncTeX raw integer units to PDF big points (`bp = 1/72 in`).
        // Standard TeX: `1 TeX pt = 65536 sp`, `1 bp = 72.27 / 72.0 TeX pt`.
        let scale_factor = |u: i64, mag: i64| -> f64 {
            let u_f = u.max(1) as f64;
            let m_f = if mag > 0 { mag as f64 } else { 1000.0 };
            (u_f * (m_f / 1000.0) / 65_536.0) * (72.0 / 72.27)
        };

        for raw_line in text.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }

            if !in_content {
                if let Some(rest) = line.strip_prefix("SyncTeX Version:") {
                    version = rest.trim().parse::<u32>().ok();
                } else if let Some(rest) = line.strip_prefix("Input:")
                    && let Some((tag_str, path)) = rest.split_once(':')
                    && let Ok(tag) = tag_str.trim().parse::<u32>()
                {
                    inputs.insert(tag, path.to_owned());
                } else if let Some(rest) = line.strip_prefix("Magnification:")
                    && let Ok(m) = rest.trim().parse::<i64>()
                {
                    magnification = m;
                } else if let Some(rest) = line.strip_prefix("Unit:")
                    && let Ok(u) = rest.trim().parse::<i64>()
                {
                    unit = u;
                } else if let Some(rest) = line.strip_prefix("X Offset:")
                    && let Ok(x) = rest.trim().parse::<i64>()
                {
                    x_offset = x;
                } else if let Some(rest) = line.strip_prefix("Y Offset:")
                    && let Ok(y) = rest.trim().parse::<i64>()
                {
                    y_offset = y;
                } else if line == "Content:" {
                    in_content = true;
                }
                continue;
            }

            if line.starts_with("Postamble:") {
                break;
            }
            if line.starts_with('!') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("Input:") {
                if let Some((tag_str, path)) = rest.split_once(':')
                    && let Ok(tag) = tag_str.trim().parse::<u32>()
                {
                    inputs.insert(tag, path.to_owned());
                }
                continue;
            }

            let Some(first) = line.bytes().next() else {
                continue;
            };
            match first {
                b'{' => {
                    if let Ok(sheet_1based) = line[1..].trim().parse::<usize>()
                        && sheet_1based > 0
                    {
                        current_page = Some(sheet_1based - 1);
                        box_stack.clear();
                    }
                }
                b'}' => {
                    current_page = None;
                    box_stack.clear();
                }
                b']' | b')' => {
                    box_stack.pop();
                }
                b'[' | b'(' | b'v' | b'h' | b'x' | b'k' | b'g' | b'$' => {
                    let Some(page) = current_page else {
                        continue;
                    };
                    let kind = match first {
                        b'[' => SyncTeXNodeKind::VBox,
                        b'(' => SyncTeXNodeKind::HBox,
                        b'v' => SyncTeXNodeKind::VoidVBox,
                        b'h' => SyncTeXNodeKind::VoidHBox,
                        b'x' => SyncTeXNodeKind::Current,
                        b'k' => SyncTeXNodeKind::Kern,
                        b'g' => SyncTeXNodeKind::Glue,
                        _ => SyncTeXNodeKind::Math,
                    };
                    let scale = scale_factor(unit, magnification);
                    if let Some(record) = parse_record(
                        kind,
                        &line[1..],
                        page,
                        x_offset,
                        y_offset,
                        scale,
                        &mut prev_h,
                        &mut prev_v,
                        box_stack.last().copied(),
                    ) {
                        if matches!(kind, SyncTeXNodeKind::VBox | SyncTeXNodeKind::HBox) {
                            box_stack.push(record.rect);
                        }
                        pages.entry(page).or_default().push(record);
                    }
                }
                _ => {}
            }
        }

        let version = version.ok_or_else(|| {
            ViewerError::InvalidState("missing `SyncTeX Version:` header".to_owned())
        })?;
        Ok(Self {
            version,
            magnification,
            unit,
            x_offset,
            y_offset,
            inputs,
            pages,
        })
    }

    /// Returns the parsed `SyncTeX` format version number.
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Returns the parsed `Magnification` header value.
    #[must_use]
    pub const fn magnification(&self) -> i64 {
        self.magnification
    }

    /// Returns the parsed `Unit` header value.
    #[must_use]
    pub const fn unit(&self) -> i64 {
        self.unit
    }

    /// Returns the `(X Offset, Y Offset)` header offsets in raw `SyncTeX` units.
    #[must_use]
    pub const fn offsets(&self) -> (i64, i64) {
        (self.x_offset, self.y_offset)
    }

    /// Returns all `Input:<tag>:<path>` declarations keyed by numeric tag.
    #[must_use]
    pub const fn inputs(&self) -> &BTreeMap<u32, String> {
        &self.inputs
    }

    /// Returns the number of indexed PDF pages.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Forward search: maps a `TeX` source file, 1-based `line`, and optional 1-based `column`
    /// to matching PDF page highlight rectangles.
    #[must_use]
    pub fn forward_search(
        &self,
        source_file: &str,
        line: u32,
        column: Option<u32>,
    ) -> Vec<SyncTeXTarget> {
        let matching_tags = self.resolve_input_tags(source_file);
        if matching_tags.is_empty() {
            return Vec::new();
        }

        let mut exact: Vec<&SyncTeXRecord> = Vec::new();
        for records in self.pages.values() {
            for rec in records {
                if matching_tags.contains(&rec.tag) && rec.line == line {
                    exact.push(rec);
                }
            }
        }

        // If exact line has no records (for example a blank or macro line), fall back to the
        // closest line within a 5-line neighborhood.
        if exact.is_empty() {
            let mut best_delta: Option<u32> = None;
            let mut nearest_line: Option<u32> = None;
            for records in self.pages.values() {
                for rec in records {
                    if !matching_tags.contains(&rec.tag) {
                        continue;
                    }
                    let delta = rec.line.abs_diff(line);
                    if delta <= 5 && best_delta.is_none_or(|d| delta < d) {
                        best_delta = Some(delta);
                        nearest_line = Some(rec.line);
                    }
                }
            }
            if let Some(fallback_line) = nearest_line {
                for records in self.pages.values() {
                    for rec in records {
                        if matching_tags.contains(&rec.tag) && rec.line == fallback_line {
                            exact.push(rec);
                        }
                    }
                }
            }
        }

        if exact.is_empty() {
            return Vec::new();
        }

        // Narrow by column when column data is available on the matching records.
        if let Some(target_col) = column {
            let with_col: Vec<&SyncTeXRecord> = exact
                .iter()
                .copied()
                .filter(|rec| rec.column.is_some())
                .collect();
            if !with_col.is_empty() {
                let best_col_diff = with_col
                    .iter()
                    .filter_map(|rec| rec.column.map(|c| c.abs_diff(target_col)))
                    .min()
                    .unwrap_or(0);
                exact = with_col
                    .into_iter()
                    .filter(|rec| {
                        rec.column
                            .is_some_and(|c| c.abs_diff(target_col) == best_col_diff)
                    })
                    .collect();
            }
        }

        // Prefer more specific leaf/hbox nodes over enclosing outer vboxes when both exist.
        let max_spec = exact
            .iter()
            .map(|rec| rec.kind.specificity())
            .max()
            .unwrap_or(0);
        let filtered: Vec<&SyncTeXRecord> = if max_spec >= SyncTeXNodeKind::HBox.specificity() {
            exact
                .into_iter()
                .filter(|rec| rec.kind.specificity() >= SyncTeXNodeKind::HBox.specificity())
                .collect()
        } else {
            exact
        };

        // Group rects per page into one clean target per page (or preserve multiple distinct bands).
        let mut by_page: BTreeMap<usize, Rect> = BTreeMap::new();
        for rec in filtered {
            by_page
                .entry(rec.page)
                .and_modify(|existing| *existing = existing.union(rec.rect))
                .or_insert(rec.rect);
        }
        by_page
            .into_iter()
            .map(|(page, rect)| SyncTeXTarget { page, rect })
            .collect()
    }

    /// Inverse search: maps a PDF click at `(x_pt, y_pt)` on 0-based `page` back to the closest
    /// `TeX` source file, line, and optional column.
    #[must_use]
    pub fn inverse_search(
        &self,
        page: usize,
        x_pt: f32,
        y_pt: f32,
    ) -> Option<SyncTeXSourceLocation> {
        let records = self.pages.get(&page)?;
        let click = Point::new(x_pt, y_pt);

        // 1. Prefer records whose rectangle directly contains the click, choosing the smallest
        //    bounding area (and highest node specificity on ties).
        let mut best_inside: Option<(&SyncTeXRecord, f32, u8)> = None;
        for rec in records {
            if !self.inputs.contains_key(&rec.tag) {
                continue;
            }
            if rec.rect.contains(click) {
                let area = rec.rect.width() * rec.rect.height();
                let spec = rec.kind.specificity();
                let better = match best_inside {
                    None => true,
                    Some((_, best_area, best_spec)) => {
                        area + 1e-3 < best_area
                            || ((area - best_area).abs() <= 1e-3 && spec > best_spec)
                    }
                };
                if better {
                    best_inside = Some((rec, area, spec));
                }
            }
        }
        if let Some((rec, _, _)) = best_inside {
            let file = self.inputs.get(&rec.tag)?.clone();
            return Some(SyncTeXSourceLocation {
                file,
                line: rec.line,
                column: rec.column,
            });
        }

        // 2. Otherwise choose the record closest to the click point.
        let mut best_near: Option<(&SyncTeXRecord, f32, u8)> = None;
        for rec in records {
            if !self.inputs.contains_key(&rec.tag) {
                continue;
            }
            let dist = point_to_rect_distance(click, rec.rect);
            let spec = rec.kind.specificity();
            let better = match best_near {
                None => true,
                Some((_, best_d, best_spec)) => {
                    dist + 1e-3 < best_d || ((dist - best_d).abs() <= 1e-3 && spec > best_spec)
                }
            };
            if better {
                best_near = Some((rec, dist, spec));
            }
        }
        let (rec, _, _) = best_near?;
        let file = self.inputs.get(&rec.tag)?.clone();
        Some(SyncTeXSourceLocation {
            file,
            line: rec.line,
            column: rec.column,
        })
    }

    fn resolve_input_tags(&self, source_file: &str) -> Vec<u32> {
        let needle = normalize_source_path(source_file);
        if needle.is_empty() {
            return Vec::new();
        }
        let exact: Vec<u32> = self
            .inputs
            .iter()
            .filter(|(_, path)| normalize_source_path(path) == needle)
            .map(|(&tag, _)| tag)
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        // Fallback: suffix match (e.g. "main.tex" matches "/work/paper/main.tex").
        self.inputs
            .iter()
            .filter(|(_, path)| {
                let norm = normalize_source_path(path);
                norm.ends_with(&format!("/{needle}"))
                    || needle.ends_with(&format!("/{norm}"))
                    || file_basename(&norm) == file_basename(&needle)
            })
            .map(|(&tag, _)| tag)
            .collect()
    }
}

fn normalize_source_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped;
    }
    s.to_owned()
}

fn file_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn point_to_rect_distance(pt: Point, rect: Rect) -> f32 {
    let cx = pt.x.clamp(rect.x0, rect.x1);
    let cy = pt.y.clamp(rect.y0, rect.y1);
    (pt.x - cx).hypot(pt.y - cy)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal parser helper advancing SyncTeX running h/v state and box stack"
)]
fn parse_record(
    kind: SyncTeXNodeKind,
    body: &str,
    page: usize,
    x_offset: i64,
    y_offset: i64,
    scale: f64,
    prev_h: &mut i64,
    prev_v: &mut i64,
    enclosing: Option<Rect>,
) -> Option<SyncTeXRecord> {
    // Format: `<tag>,<line>[,<col>]:<h>,<v>[:<W>[,<H>,<D>]]`
    let mut colon_parts = body.split(':');
    let link_part = colon_parts.next()?;
    let point_part = colon_parts.next()?;
    let size_part = colon_parts.next();

    let mut link_nums = link_part.split(',');
    let tag: u32 = link_nums.next()?.trim().parse().ok()?;
    let line: u32 = link_nums.next()?.trim().parse().ok()?;
    let column: Option<u32> = link_nums
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&c| c > 0);

    let (h_str, v_str) = point_part.split_once(',')?;
    let h = parse_coord(h_str, *prev_h)?;
    let v = parse_coord(v_str, *prev_v)?;
    *prev_h = h;
    *prev_v = v;

    let x_pt = (h.saturating_add(x_offset) as f64 * scale) as f32;
    let y_pt = (v.saturating_add(y_offset) as f64 * scale) as f32;

    let (width_pt, height_pt, depth_pt) = if let Some(sizes) = size_part {
        let mut nums = sizes.split(',');
        let w = nums
            .next()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map_or(DEFAULT_POINT_WIDTH_PT, |raw| {
                (raw as f64 * scale).abs() as f32
            });
        let h_above = nums
            .next()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|raw| (raw as f64 * scale).abs() as f32);
        let d_below = nums
            .next()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|raw| (raw as f64 * scale).abs() as f32);
        match (h_above, d_below) {
            (Some(ha), Some(db)) => (w.max(1.0), ha, db),
            _ => {
                let (eh, ed) = enclosing_vertical_extents(enclosing, y_pt);
                (w.max(1.0), eh, ed)
            }
        }
    } else {
        let (eh, ed) = enclosing_vertical_extents(enclosing, y_pt);
        (DEFAULT_POINT_WIDTH_PT, eh, ed)
    };

    let y0 = y_pt - height_pt;
    let y1 = (y_pt + depth_pt).max(y0 + 1.0);
    let rect = Rect::new(x_pt, y0, x_pt + width_pt.max(1.0), y1);

    Some(SyncTeXRecord {
        kind,
        tag,
        line,
        column,
        page,
        rect,
    })
}

fn enclosing_vertical_extents(enclosing: Option<Rect>, y_pt: f32) -> (f32, f32) {
    if let Some(box_rect) = enclosing {
        let above = (y_pt - box_rect.y0).clamp(1.0, 72.0);
        let below = (box_rect.y1 - y_pt).clamp(0.0, 24.0);
        (above, below)
    } else {
        (DEFAULT_POINT_HEIGHT_PT, DEFAULT_POINT_DEPTH_PT)
    }
}

fn parse_coord(raw: &str, previous: i64) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed == "=" {
        Some(previous)
    } else {
        trimmed.parse::<i64>().ok()
    }
}

fn is_gzip_header(data: &[u8]) -> bool {
    data.len() >= 10 && data[0] == 0x1F && data[1] == 0x8B && data[2] == 0x08
}

/// Decompresses an RFC 1952 `.synctex.gz` stream using `rupdf::codec::decode` with an explicit
/// zlib header wrapper around the raw deflate payload so every valid deflate block header decodes
/// reliably.
fn decompress_gzip_synctex(data: &[u8], limit: usize) -> Result<Vec<u8>, ViewerError> {
    const FEXTRA: u8 = 0x04;
    const FNAME: u8 = 0x08;
    const FCOMMENT: u8 = 0x10;
    const FHCRC: u8 = 0x02;

    if !is_gzip_header(data) {
        return Err(ViewerError::InvalidState(
            "invalid gzip header in SyncTeX archive".to_owned(),
        ));
    }
    let flags = data[3];
    let mut pos = 10_usize;
    if flags & FEXTRA != 0 {
        if pos + 2 > data.len() {
            return Err(ViewerError::InvalidState(
                "truncated gzip extra field".to_owned(),
            ));
        }
        let xlen = usize::from(u16::from_le_bytes([data[pos], data[pos + 1]]));
        pos = pos
            .checked_add(2)
            .and_then(|p| p.checked_add(xlen))
            .filter(|&p| p <= data.len())
            .ok_or_else(|| ViewerError::InvalidState("truncated gzip extra payload".to_owned()))?;
    }
    for flag in [FNAME, FCOMMENT] {
        if flags & flag != 0 {
            let end = data[pos..].iter().position(|&b| b == 0).ok_or_else(|| {
                ViewerError::InvalidState("unterminated gzip header string".to_owned())
            })?;
            pos += end + 1;
        }
    }
    if flags & FHCRC != 0 {
        if pos + 2 > data.len() {
            return Err(ViewerError::InvalidState(
                "truncated gzip header CRC".to_owned(),
            ));
        }
        pos += 2;
    }
    if pos >= data.len() {
        return Err(ViewerError::InvalidState(
            "empty gzip deflate payload".to_owned(),
        ));
    }

    let raw_deflate_and_trailer = &data[pos..];
    // Prepend a canonical 2-byte zlib header (`0x78, 0x9C`) and append 4 zero bytes so the zlib
    // decoder always parses the raw deflate body cleanly regardless of its leading nibble.
    let mut wrapped = Vec::with_capacity(2 + raw_deflate_and_trailer.len() + 4);
    wrapped.extend_from_slice(&[0x78, 0x9C]);
    wrapped.extend_from_slice(raw_deflate_and_trailer);
    wrapped.extend_from_slice(&[0, 0, 0, 0]);

    let decoded = codec_decode(&wrapped, &Filter::Flate(Predictor::default()), limit);
    match decoded.error {
        Some(CodecError::LimitExceeded) => Err(ViewerError::InvalidState(
            "decompressed SyncTeX exceeds size limit".to_owned(),
        )),
        Some(err) if decoded.data.is_empty() => Err(ViewerError::InvalidState(format!(
            "failed to decompress SyncTeX gzip stream: {err}"
        ))),
        _ => Ok(decoded.data),
    }
}

#[cfg(test)]
mod tests {
    use rupdf::codec::encode_flate;

    use super::*;

    const SAMPLE_SYNCTEX: &str = "\
SyncTeX Version:1
Input:1:./paper/main.tex
Input:2:./paper/intro.tex
Output:main.pdf
Magnification:1000
Unit:1
X Offset:0
Y Offset:0
Content:
{1
[1,10:4736286,9472573:26214400,786432,196608
(1,12,4:4736286,9472573:13107200,655360,131072
x1,12,4:4736286,9472573
k1,12,10:6000000,=:655360
g1,12:7000000,=
$1,14:8000000,10472573
)
]
v2,25:4736286,15000000:19660800,786432,196608
}1
{2
h2,40:4736286,6553600:13107200,655360,131072
}2
Postamble:
Count:9
SyncTeX Version:1
";

    fn gzip_compress_for_test(plain: &[u8]) -> Vec<u8> {
        let zlib = encode_flate(plain, 6);
        // Strip 2-byte zlib header and 4-byte adler32 trailer to obtain raw deflate bytes.
        let raw_deflate = &zlib[2..zlib.len() - 4];
        let mut gz = Vec::new();
        // RFC 1952 header with FNAME flag set (`0x08`).
        gz.extend_from_slice(&[0x1F, 0x8B, 0x08, 0x08, 0, 0, 0, 0, 0, 0x03]);
        gz.extend_from_slice(b"main.synctex\0");
        gz.extend_from_slice(raw_deflate);
        // 8-byte trailer (CRC32 + ISIZE).
        gz.extend_from_slice(&[0, 0, 0, 0]);
        gz.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        gz
    }

    #[test]
    fn parses_plain_and_gzip_synctex_and_performs_forward_and_inverse_search() {
        let plain_idx = SyncTeXIndex::parse(SAMPLE_SYNCTEX.as_bytes()).expect("parse plain");
        assert_eq!(plain_idx.version(), 1);
        assert_eq!(plain_idx.page_count(), 2);
        assert_eq!(plain_idx.inputs().len(), 2);

        let gz_bytes = gzip_compress_for_test(SAMPLE_SYNCTEX.as_bytes());
        let gz_idx = SyncTeXIndex::parse(&gz_bytes).expect("parse synctex.gz");
        assert_eq!(gz_idx.page_count(), 2);

        // Forward search on main.tex line 12 -> page 0 near x~72pt, y~144pt.
        let hits = gz_idx.forward_search("main.tex", 12, Some(4));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].page, 0);
        assert!((hits[0].rect.x0 - 72.0).abs() < 1.5);
        assert!((hits[0].rect.y1 - 146.0).abs() < 5.0);

        // Forward search on intro.tex line 40 -> page 1.
        let page2_hits = gz_idx.forward_search("paper/intro.tex", 40, None);
        assert_eq!(page2_hits.len(), 1);
        assert_eq!(page2_hits[0].page, 1);

        // Inverse search clicking inside line 12's rect on page 0 -> main.tex:12.
        let cx = (hits[0].rect.x0 + hits[0].rect.x1) * 0.5;
        let cy = (hits[0].rect.y0 + hits[0].rect.y1) * 0.5;
        let loc = gz_idx
            .inverse_search(0, cx, cy)
            .expect("inverse search hit");
        assert_eq!(loc.file, "./paper/main.tex");
        assert_eq!(loc.line, 12);
        assert_eq!(loc.column, Some(4));

        // Inverse search on page 1 -> intro.tex:40.
        let p2_cx = (page2_hits[0].rect.x0 + page2_hits[0].rect.x1) * 0.5;
        let p2_cy = (page2_hits[0].rect.y0 + page2_hits[0].rect.y1) * 0.5;
        let loc2 = gz_idx
            .inverse_search(1, p2_cx, p2_cy)
            .expect("page 2 inverse");
        assert_eq!(loc2.file, "./paper/intro.tex");
        assert_eq!(loc2.line, 40);
    }
}
