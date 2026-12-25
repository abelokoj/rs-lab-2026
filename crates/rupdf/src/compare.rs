//! Document comparison by structured text diff and rendered appearance diff (parallel across
//! pages).

use std::cmp::Reverse;
use std::collections::VecDeque;

use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, IntRect, Limits, Rect};
use rupdf_render::{AlphaChannel, Background, Depth, PixelFormat, Pixmap, Samples};
use rupdf_stext::{StextOptions, TextPage};

use crate::document::Document;
use crate::error::Error;
use crate::page::RenderConfig;

/// Upper bound on cells in the exact LCS DP table before falling back to linear lookahead diff.
const MAX_LCS_CELLS: usize = 4_000_000;

/// Lookahead window (in lines) for linear fallback diff on very large pages.
const FALLBACK_LOOKAHEAD: usize = 32;

/// Maximum number of bounding regions retained per page in [`VisualDiff::regions`].
const MAX_REPORTED_REGIONS: usize = 256;

/// Which dimensions [`compare_documents`] inspects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CompareMode {
    /// Compare only extracted reading-order text lines.
    TextOnly,
    /// Compare only rasterized page appearances.
    VisualOnly,
    /// Compare both structured text and rendered appearance.
    #[default]
    TextAndVisual,
}

/// Settings for [`compare_documents`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CompareOptions {
    /// Whether to compare text, pixels, or both.
    pub mode: CompareMode,
    /// Rasterization resolution in DPI for visual comparison (default `150.0`).
    pub dpi: f32,
    /// Maximum per-channel absolute difference (0..=255) still treated as equal (default `16`).
    pub pixel_tolerance: u8,
    /// Minimum number of 4-connected differing pixels required to report a visual difference
    /// (default `4`).
    pub min_cluster_pixels: u32,
    /// Maximum pixel shift radius (default `1`) tested with a 5x5 patch match to excuse
    /// single-pixel anti-aliasing shifts without hiding missing marks. Set to `0` for strict
    /// exact alignment.
    pub shift_tolerance: u8,
    /// When `true`, populates [`VisualDiff::diff_pixmap`] highlighting changed regions.
    pub generate_diff_images: bool,
    /// Structured text extraction options for text comparison.
    pub text_options: StextOptions,
    /// When `true`, collapses runs of whitespace when comparing lines of text.
    pub ignore_whitespace_runs: bool,
    /// Optional explicit 0-based page indices to compare; `None` compares `0..max(count_a, count_b)`.
    pub pages: Option<Vec<usize>>,
    /// Cooperative cancellation token.
    pub cancel: CancelToken,
    /// Memory and bitmap limits applied while rendering pages and diff images.
    pub limits: Limits,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            mode: CompareMode::TextAndVisual,
            dpi: 150.0,
            pixel_tolerance: 16,
            min_cluster_pixels: 4,
            shift_tolerance: 1,
            generate_diff_images: false,
            text_options: StextOptions::default(),
            ignore_whitespace_runs: true,
            pages: None,
            cancel: CancelToken::new(),
            limits: Limits::default(),
        }
    }
}

/// Whether a compared page index existed in one or both documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PagePresence {
    /// Present in both documents.
    Both,
    /// Present only in the first (left / baseline) document.
    OnlyLeft,
    /// Present only in the second (right / candidate) document.
    OnlyRight,
}

/// Kind of line-level change in [`TextDiff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextChangeKind {
    /// Line exists in the second document but not in the first.
    Added,
    /// Line exists in the first document but not in the second.
    Removed,
}

/// One differing line in a page's structured text diff.
#[derive(Debug, Clone, PartialEq)]
pub struct TextChange {
    /// Whether the line was added or removed.
    pub kind: TextChangeKind,
    /// 0-based line index in the first document, when applicable.
    pub line_a: Option<usize>,
    /// 0-based line index in the second document, when applicable.
    pub line_b: Option<usize>,
    /// Line text as extracted.
    pub text: String,
    /// Bounding box of the line in page space, when available.
    pub bbox: Option<Rect>,
}

/// Structured reading-order text comparison result for one page.
#[derive(Debug, Clone, PartialEq)]
pub struct TextDiff {
    /// `true` when both pages produced identical normalized lines.
    pub equal: bool,
    /// Number of non-empty extracted lines in the first document's page.
    pub lines_a: usize,
    /// Number of non-empty extracted lines in the second document's page.
    pub lines_b: usize,
    /// Count of added lines.
    pub added_lines: usize,
    /// Count of removed lines.
    pub removed_lines: usize,
    /// Ordered list of differing lines.
    pub changes: Vec<TextChange>,
}

/// One connected region of pixels that differed visually between two pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffRegion {
    /// Pixel bounding rectangle of the connected difference cluster.
    pub bounds: IntRect,
    /// Number of differing pixels inside this region.
    pub pixel_count: u32,
    /// Largest single-channel absolute difference observed inside this region.
    pub max_channel_diff: u8,
}

/// Rendered appearance comparison result for one page.
#[derive(Debug, Clone)]
pub struct VisualDiff {
    /// `true` when page dimensions match and no significant differing pixel clusters exist.
    pub equal: bool,
    /// Rendered pixel dimensions `(width, height)` of the first document's page.
    pub size_a: (u32, u32),
    /// Rendered pixel dimensions `(width, height)` of the second document's page.
    pub size_b: (u32, u32),
    /// Number of pixels belonging to significant differing clusters (plus out-of-overlap area).
    pub differing_pixels: u64,
    /// Total pixel count of the union dimensions `max(w_a, w_b) * max(h_a, h_b)`.
    pub total_pixels: u64,
    /// Fraction of differing pixels in `[0.0, 1.0]`.
    pub diff_ratio: f64,
    /// Largest single-channel absolute difference among significant differing pixels.
    pub max_channel_diff: u8,
    /// Connected difference regions ordered by descending pixel count.
    pub regions: Vec<DiffRegion>,
    /// Optional highlighted difference image (populated when [`CompareOptions::generate_diff_images`]
    /// is `true`).
    pub diff_pixmap: Option<Pixmap>,
}

/// Per-page comparison entry inside [`ComparisonReport`].
#[derive(Debug, Clone)]
pub struct PageComparison {
    /// 0-based page index compared.
    pub page: usize,
    /// Whether the page existed in both documents or only one.
    pub presence: PagePresence,
    /// Structured text comparison (present when `presence == Both` and mode includes text).
    pub text: Option<TextDiff>,
    /// Visual appearance comparison (present when `presence == Both` and mode includes visual).
    pub visual: Option<VisualDiff>,
}

impl PageComparison {
    /// Returns `true` when this page matched across all enabled comparison dimensions.
    #[must_use]
    pub fn is_equal(&self) -> bool {
        if self.presence != PagePresence::Both {
            return false;
        }
        let text_ok = self.text.as_ref().is_none_or(|diff| diff.equal);
        let visual_ok = self.visual.as_ref().is_none_or(|diff| diff.equal);
        text_ok && visual_ok
    }
}

/// Whole-document comparison report returned by [`compare_documents`].
#[derive(Debug, Clone)]
pub struct ComparisonReport {
    /// Page count of the first document.
    pub page_count_a: usize,
    /// Page count of the second document.
    pub page_count_b: usize,
    /// Per-page results in deterministic order.
    pub pages: Vec<PageComparison>,
}

impl ComparisonReport {
    /// Returns `true` when both documents have the same page count and every compared page matched.
    #[must_use]
    pub fn is_equal(&self) -> bool {
        self.page_count_a == self.page_count_b && self.pages.iter().all(PageComparison::is_equal)
    }

    /// Returns the 0-based indices of every compared page that differed.
    #[must_use]
    pub fn differing_pages(&self) -> Vec<usize> {
        self.pages
            .iter()
            .filter(|entry| !entry.is_equal())
            .map(|entry| entry.page)
            .collect()
    }
}

/// Compares `left` and `right` in parallel across pages by structured text, rendered appearance,
/// or both.
///
/// # Errors
///
/// Returns [`Error::PasswordRequired`] if either document is locked, [`Error::PageOutOfRange`] if
/// `options.pages` names a page missing from both documents, [`Error::Cancelled`] if cancelled, or
/// another [`Error`] if rendering or text extraction fails.
pub fn compare_documents(
    left: &Document,
    right: &Document,
    options: &CompareOptions,
) -> Result<ComparisonReport, Error> {
    if left.needs_password() || right.needs_password() {
        return Err(Error::PasswordRequired);
    }
    options.cancel.check()?;
    let count_a = left.try_page_count(&options.cancel)?;
    let count_b = right.try_page_count(&options.cancel)?;
    let max_pages = count_a.max(count_b);

    let indices: Vec<usize> = match &options.pages {
        Some(selected) => {
            for &index in selected {
                if index >= max_pages {
                    return Err(Error::PageOutOfRange {
                        index,
                        page_count: max_pages,
                    });
                }
            }
            selected.clone()
        }
        None => (0..max_pages).collect(),
    };

    let pages: Vec<PageComparison> = indices
        .par_iter()
        .map(|&index| compare_single_page(left, right, count_a, count_b, index, options))
        .collect::<Result<_, Error>>()?;

    Ok(ComparisonReport {
        page_count_a: count_a,
        page_count_b: count_b,
        pages,
    })
}

fn compare_single_page(
    left: &Document,
    right: &Document,
    count_a: usize,
    count_b: usize,
    index: usize,
    options: &CompareOptions,
) -> Result<PageComparison, Error> {
    options.cancel.check()?;
    let in_a = index < count_a;
    let in_b = index < count_b;
    let presence = match (in_a, in_b) {
        (true, true) => PagePresence::Both,
        (true, false) => PagePresence::OnlyLeft,
        (false, true) => PagePresence::OnlyRight,
        (false, false) => {
            return Err(Error::PageOutOfRange {
                index,
                page_count: count_a.max(count_b),
            });
        }
    };
    if presence != PagePresence::Both {
        return Ok(PageComparison {
            page: index,
            presence,
            text: None,
            visual: None,
        });
    }

    let page_a = left.page(index)?;
    let page_b = right.page(index)?;

    let text = match options.mode {
        CompareMode::TextOnly | CompareMode::TextAndVisual => {
            let tp_a = page_a.text_with(&options.text_options, &options.cancel)?;
            let tp_b = page_b.text_with(&options.text_options, &options.cancel)?;
            Some(diff_text_pages(
                &tp_a,
                &tp_b,
                options.ignore_whitespace_runs,
            ))
        }
        CompareMode::VisualOnly => None,
    };

    let visual = match options.mode {
        CompareMode::VisualOnly | CompareMode::TextAndVisual => {
            let mut render_cfg = RenderConfig::for_dpi(options.dpi);
            render_cfg.space = ColorSpace::device_rgb();
            render_cfg.alpha = AlphaChannel::None;
            render_cfg.background = Background::Paper;
            render_cfg.depth = Depth::Eight;
            render_cfg.limits = Some(options.limits);
            render_cfg.cancel = Some(options.cancel.clone());
            let pix_a = page_a.render(&render_cfg)?;
            let pix_b = page_b.render(&render_cfg)?;
            Some(diff_pixmaps(&pix_a, &pix_b, options)?)
        }
        CompareMode::TextOnly => None,
    };

    Ok(PageComparison {
        page: index,
        presence,
        text,
        visual,
    })
}

struct ExtractedLine {
    key: String,
    raw: String,
    bbox: Rect,
}

fn extract_lines(page: &TextPage, ignore_whitespace_runs: bool) -> Vec<ExtractedLine> {
    page.lines()
        .iter()
        .filter_map(|line| {
            let raw = page.line_text(line);
            let key = if ignore_whitespace_runs {
                collapse_whitespace(&raw)
            } else {
                raw.clone()
            };
            if key.is_empty() {
                return None;
            }
            Some(ExtractedLine {
                key,
                raw,
                bbox: line.bbox,
            })
        })
        .collect()
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn diff_text_pages(left: &TextPage, right: &TextPage, ignore_whitespace_runs: bool) -> TextDiff {
    let lines_a = extract_lines(left, ignore_whitespace_runs);
    let lines_b = extract_lines(right, ignore_whitespace_runs);

    let prefix = lines_a
        .iter()
        .zip(&lines_b)
        .take_while(|(a, b)| a.key == b.key)
        .count();
    let rem_a = lines_a.len() - prefix;
    let rem_b = lines_b.len() - prefix;
    let suffix = lines_a[prefix..]
        .iter()
        .rev()
        .zip(lines_b[prefix..].iter().rev())
        .take(rem_a.min(rem_b))
        .take_while(|(a, b)| a.key == b.key)
        .count();

    let mid_a = &lines_a[prefix..lines_a.len() - suffix];
    let mid_b = &lines_b[prefix..lines_b.len() - suffix];

    let changes = if mid_a.is_empty() && mid_b.is_empty() {
        Vec::new()
    } else if mid_a
        .len()
        .checked_mul(mid_b.len())
        .is_some_and(|cells| cells <= MAX_LCS_CELLS)
    {
        diff_lines_lcs(mid_a, mid_b, prefix)
    } else {
        diff_lines_windowed(mid_a, mid_b, prefix)
    };

    let added_lines = changes
        .iter()
        .filter(|change| change.kind == TextChangeKind::Added)
        .count();
    let removed_lines = changes.len() - added_lines;

    TextDiff {
        equal: changes.is_empty(),
        lines_a: lines_a.len(),
        lines_b: lines_b.len(),
        added_lines,
        removed_lines,
        changes,
    }
}

fn diff_lines_lcs(a: &[ExtractedLine], b: &[ExtractedLine], offset: usize) -> Vec<TextChange> {
    let m = a.len();
    let n = b.len();
    let cols = n + 1;
    let mut dp = vec![0_u32; (m + 1) * cols];

    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if a[i].key == b[j].key {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut changes = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if a[i].key == b[j].key {
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            changes.push(TextChange {
                kind: TextChangeKind::Removed,
                line_a: Some(offset + i),
                line_b: None,
                text: a[i].raw.clone(),
                bbox: Some(a[i].bbox),
            });
            i += 1;
        } else {
            changes.push(TextChange {
                kind: TextChangeKind::Added,
                line_a: None,
                line_b: Some(offset + j),
                text: b[j].raw.clone(),
                bbox: Some(b[j].bbox),
            });
            j += 1;
        }
    }
    while i < m {
        changes.push(TextChange {
            kind: TextChangeKind::Removed,
            line_a: Some(offset + i),
            line_b: None,
            text: a[i].raw.clone(),
            bbox: Some(a[i].bbox),
        });
        i += 1;
    }
    while j < n {
        changes.push(TextChange {
            kind: TextChangeKind::Added,
            line_a: None,
            line_b: Some(offset + j),
            text: b[j].raw.clone(),
            bbox: Some(b[j].bbox),
        });
        j += 1;
    }
    changes
}

fn diff_lines_windowed(a: &[ExtractedLine], b: &[ExtractedLine], offset: usize) -> Vec<TextChange> {
    let mut changes = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].key == b[j].key {
            i += 1;
            j += 1;
            continue;
        }
        let match_in_b = (1..=FALLBACK_LOOKAHEAD)
            .find(|&step| j + step < b.len() && a[i].key == b[j + step].key);
        let match_in_a = (1..=FALLBACK_LOOKAHEAD)
            .find(|&step| i + step < a.len() && a[i + step].key == b[j].key);
        match (match_in_a, match_in_b) {
            (Some(sa), Some(sb)) if sa <= sb => {
                for _ in 0..sa {
                    changes.push(TextChange {
                        kind: TextChangeKind::Removed,
                        line_a: Some(offset + i),
                        line_b: None,
                        text: a[i].raw.clone(),
                        bbox: Some(a[i].bbox),
                    });
                    i += 1;
                }
            }
            (_, Some(sb)) => {
                for _ in 0..sb {
                    changes.push(TextChange {
                        kind: TextChangeKind::Added,
                        line_a: None,
                        line_b: Some(offset + j),
                        text: b[j].raw.clone(),
                        bbox: Some(b[j].bbox),
                    });
                    j += 1;
                }
            }
            (Some(sa), None) => {
                for _ in 0..sa {
                    changes.push(TextChange {
                        kind: TextChangeKind::Removed,
                        line_a: Some(offset + i),
                        line_b: None,
                        text: a[i].raw.clone(),
                        bbox: Some(a[i].bbox),
                    });
                    i += 1;
                }
            }
            (None, None) => {
                changes.push(TextChange {
                    kind: TextChangeKind::Removed,
                    line_a: Some(offset + i),
                    line_b: None,
                    text: a[i].raw.clone(),
                    bbox: Some(a[i].bbox),
                });
                changes.push(TextChange {
                    kind: TextChangeKind::Added,
                    line_a: None,
                    line_b: Some(offset + j),
                    text: b[j].raw.clone(),
                    bbox: Some(b[j].bbox),
                });
                i += 1;
                j += 1;
            }
        }
    }
    while i < a.len() {
        changes.push(TextChange {
            kind: TextChangeKind::Removed,
            line_a: Some(offset + i),
            line_b: None,
            text: a[i].raw.clone(),
            bbox: Some(a[i].bbox),
        });
        i += 1;
    }
    while j < b.len() {
        changes.push(TextChange {
            kind: TextChangeKind::Added,
            line_a: None,
            line_b: Some(offset + j),
            text: b[j].raw.clone(),
            bbox: Some(b[j].bbox),
        });
        j += 1;
    }
    changes
}

/// Pixel state flags during connected-component clustering.
const STATE_SAME: u8 = 0;
const STATE_DIFF_UNVISITED: u8 = 1;
const STATE_DIFF_IGNORED: u8 = 2;
const STATE_DIFF_SIGNIFICANT: u8 = 3;

fn diff_pixmaps(a: &Pixmap, b: &Pixmap, options: &CompareOptions) -> Result<VisualDiff, Error> {
    let size_a = (a.width(), a.height());
    let size_b = (b.width(), b.height());
    let min_w = size_a.0.min(size_b.0);
    let min_h = size_a.1.min(size_b.1);
    let max_w = size_a.0.max(size_b.0);
    let max_h = size_a.1.max(size_b.1);
    let total_pixels = u64::from(max_w).saturating_mul(u64::from(max_h));

    let overlap_count = (min_w as usize)
        .checked_mul(min_h as usize)
        .ok_or(Error::LimitExceeded("comparison pixel map"))?;
    let mut state = vec![STATE_SAME; overlap_count];
    let mut raw_diffs = vec![0_u8; overlap_count];

    let y0_a = a.area().y0;
    let y0_b = b.area().y0;
    let tol = options.pixel_tolerance;
    let shift = i32::from(options.shift_tolerance.min(2));

    for y in 0..min_h {
        options.cancel.check()?;
        let row_a = a.row_8(y0_a.saturating_add_unsigned(y)).unwrap_or_default();
        let row_b = b.row_8(y0_b.saturating_add_unsigned(y)).unwrap_or_default();
        let row_off = y as usize * min_w as usize;
        for x in 0..min_w {
            let base = x as usize * 3;
            let (Some(pa), Some(pb)) = (row_a.get(base..base + 3), row_b.get(base..base + 3))
            else {
                continue;
            };
            let diff = max_rgb_diff(pa, pb);
            if diff <= tol {
                continue;
            }
            if shift > 0
                && let (Ok(xi), Ok(yi)) = (i32::try_from(x), i32::try_from(y))
                && matches_under_shift(a, b, (xi, yi), (min_w, min_h), shift, tol)
            {
                continue;
            }
            let idx = row_off + x as usize;
            state[idx] = STATE_DIFF_UNVISITED;
            raw_diffs[idx] = diff;
        }
    }

    // Iterative 4-connected clustering to filter noise below `min_cluster_pixels`.
    let min_cluster = options.min_cluster_pixels.max(1);
    let mut differing_pixels = 0_u64;
    let mut max_channel_diff = 0_u8;
    let mut regions: Vec<DiffRegion> = Vec::new();
    let mut queue: VecDeque<(u32, u32)> = VecDeque::new();
    let mut cluster: Vec<usize> = Vec::new();

    for sy in 0..min_h {
        options.cancel.check()?;
        for sx in 0..min_w {
            let start_idx = sy as usize * min_w as usize + sx as usize;
            if state[start_idx] != STATE_DIFF_UNVISITED {
                continue;
            }
            cluster.clear();
            state[start_idx] = STATE_DIFF_IGNORED;
            queue.push_back((sx, sy));
            let (mut x0, mut y0, mut x1, mut y1) = (sx, sy, sx, sy);
            let mut cluster_max = 0_u8;

            while let Some((cx, cy)) = queue.pop_front() {
                let idx = cy as usize * min_w as usize + cx as usize;
                cluster.push(idx);
                cluster_max = cluster_max.max(raw_diffs[idx]);
                x0 = x0.min(cx);
                y0 = y0.min(cy);
                x1 = x1.max(cx);
                y1 = y1.max(cy);

                let neighbors = [
                    cx.checked_sub(1).map(|nx| (nx, cy)),
                    (cx + 1 < min_w).then_some((cx + 1, cy)),
                    cy.checked_sub(1).map(|ny| (cx, ny)),
                    (cy + 1 < min_h).then_some((cx, cy + 1)),
                ];
                for (nx, ny) in neighbors.into_iter().flatten() {
                    let nidx = ny as usize * min_w as usize + nx as usize;
                    if state[nidx] == STATE_DIFF_UNVISITED {
                        state[nidx] = STATE_DIFF_IGNORED;
                        queue.push_back((nx, ny));
                    }
                }
            }

            let count = u32::try_from(cluster.len()).unwrap_or(u32::MAX);
            if count >= min_cluster {
                for &idx in &cluster {
                    state[idx] = STATE_DIFF_SIGNIFICANT;
                }
                differing_pixels = differing_pixels.saturating_add(cluster.len() as u64);
                max_channel_diff = max_channel_diff.max(cluster_max);
                if let (Ok(bx0), Ok(by0), Ok(bx1), Ok(by1)) = (
                    i32::try_from(x0),
                    i32::try_from(y0),
                    i32::try_from(x1.saturating_add(1)),
                    i32::try_from(y1.saturating_add(1)),
                ) {
                    regions.push(DiffRegion {
                        bounds: IntRect::new(bx0, by0, bx1, by1),
                        pixel_count: count,
                        max_channel_diff: cluster_max,
                    });
                }
            }
        }
    }

    // Any out-of-overlap strip caused by differing page sizes counts as a difference.
    let overlap_u64 = u64::from(min_w).saturating_mul(u64::from(min_h));
    let extra_pixels = total_pixels.saturating_sub(overlap_u64);
    if extra_pixels > 0 {
        differing_pixels = differing_pixels.saturating_add(extra_pixels);
        max_channel_diff = 255;
        if max_w > min_w
            && let (Ok(x0), Ok(x1), Ok(y1)) = (
                i32::try_from(min_w),
                i32::try_from(max_w),
                i32::try_from(max_h),
            )
        {
            let count = u32::try_from(u64::from(max_w - min_w).saturating_mul(u64::from(max_h)))
                .unwrap_or(u32::MAX);
            regions.push(DiffRegion {
                bounds: IntRect::new(x0, 0, x1, y1),
                pixel_count: count,
                max_channel_diff: 255,
            });
        }
        if max_h > min_h
            && min_w > 0
            && let (Ok(x1), Ok(y0), Ok(y1)) = (
                i32::try_from(min_w),
                i32::try_from(min_h),
                i32::try_from(max_h),
            )
        {
            let count = u32::try_from(u64::from(min_w).saturating_mul(u64::from(max_h - min_h)))
                .unwrap_or(u32::MAX);
            regions.push(DiffRegion {
                bounds: IntRect::new(0, y0, x1, y1),
                pixel_count: count,
                max_channel_diff: 255,
            });
        }
    }

    regions.sort_by_key(|region| Reverse(region.pixel_count));
    regions.truncate(MAX_REPORTED_REGIONS);

    let diff_pixmap = if options.generate_diff_images && max_w > 0 && max_h > 0 {
        Some(build_diff_pixmap(
            a,
            &state,
            min_w,
            min_h,
            max_w,
            max_h,
            options.limits.max_bitmap,
        )?)
    } else {
        None
    };

    let diff_ratio = if total_pixels == 0 {
        0.0
    } else {
        differing_pixels as f64 / total_pixels as f64
    };

    Ok(VisualDiff {
        equal: size_a == size_b && differing_pixels == 0,
        size_a,
        size_b,
        differing_pixels,
        total_pixels,
        diff_ratio,
        max_channel_diff,
        regions,
        diff_pixmap,
    })
}

fn max_rgb_diff(a: &[u8], b: &[u8]) -> u8 {
    let dr = a[0].abs_diff(b[0]);
    let dg = a[1].abs_diff(b[1]);
    let db = a[2].abs_diff(b[2]);
    dr.max(dg).max(db)
}

/// Returns `true` if a single shift `(dx, dy)` within `[-radius, radius]` aligns the 5x5
/// neighborhood around `(x, y)` in `a` with `b` within `tolerance`.
fn matches_under_shift(
    a: &Pixmap,
    b: &Pixmap,
    (x, y): (i32, i32),
    (width, height): (u32, u32),
    radius: i32,
    tolerance: u8,
) -> bool {
    let w = i32::try_from(width).unwrap_or(i32::MAX);
    let h = i32::try_from(height).unwrap_or(i32::MAX);
    let y0_a = a.area().y0;
    let y0_b = b.area().y0;

    for dy in -radius..=radius {
        for dx in -radius..=radius {
            if dx == 0 && dy == 0 {
                continue;
            }
            let cx = x + dx;
            let cy = y + dy;
            if cx < 0 || cy < 0 || cx >= w || cy >= h {
                continue;
            }
            let mut all_match = true;
            'patch: for oy in -2..=2 {
                let ay = y + oy;
                let by = cy + oy;
                if ay < 0 || ay >= h || by < 0 || by >= h {
                    continue;
                }
                let (Some(ra), Some(rb)) = (a.row_8(y0_a + ay), b.row_8(y0_b + by)) else {
                    all_match = false;
                    break 'patch;
                };
                for ox in -2..=2 {
                    let ax = x + ox;
                    let bx = cx + ox;
                    if ax < 0 || ax >= w || bx < 0 || bx >= w {
                        continue;
                    }
                    let ia = ax as usize * 3;
                    let ib = bx as usize * 3;
                    let (Some(pa), Some(pb)) = (ra.get(ia..ia + 3), rb.get(ib..ib + 3)) else {
                        all_match = false;
                        break 'patch;
                    };
                    if max_rgb_diff(pa, pb) > tolerance {
                        all_match = false;
                        break 'patch;
                    }
                }
            }
            if all_match {
                return true;
            }
        }
    }
    false
}

fn build_diff_pixmap(
    base: &Pixmap,
    state: &[u8],
    min_w: u32,
    min_h: u32,
    max_w: u32,
    max_h: u32,
    limit: usize,
) -> Result<Pixmap, Error> {
    let stride = (max_w as usize)
        .checked_mul(3)
        .ok_or(Error::LimitExceeded("diff pixmap stride"))?;
    let total_bytes = stride
        .checked_mul(max_h as usize)
        .filter(|&bytes| bytes <= limit)
        .ok_or(Error::LimitExceeded("diff pixmap memory"))?;
    let w_i32 = i32::try_from(max_w).map_err(|_| Error::LimitExceeded("diff pixmap width"))?;
    let h_i32 = i32::try_from(max_h).map_err(|_| Error::LimitExceeded("diff pixmap height"))?;

    let mut out = vec![255_u8; total_bytes];
    let y0_base = base.area().y0;
    for y in 0..max_h {
        let row_base = (y < base.height())
            .then(|| base.row_8(y0_base.saturating_add_unsigned(y)))
            .flatten();
        let row_out = &mut out[y as usize * stride..(y as usize + 1) * stride];
        for x in 0..max_w {
            let dst = &mut row_out[x as usize * 3..x as usize * 3 + 3];
            let is_diff = if x < min_w && y < min_h {
                state[y as usize * min_w as usize + x as usize] == STATE_DIFF_SIGNIFICANT
            } else {
                true
            };
            if is_diff {
                dst.copy_from_slice(&[255, 0, 128]);
            } else if let Some(src) =
                row_base.and_then(|r| r.get(x as usize * 3..x as usize * 3 + 3))
            {
                dst[0] = 255 - (255 - src[0]) / 3;
                dst[1] = 255 - (255 - src[1]) / 3;
                dst[2] = 255 - (255 - src[2]) / 3;
            }
        }
    }
    let area = IntRect::new(0, 0, w_i32, h_i32);
    let format = PixelFormat::new(ColorSpace::device_rgb());
    Ok(Pixmap::from_samples(
        area,
        format,
        stride,
        Samples::Eight(out),
    )?)
}
