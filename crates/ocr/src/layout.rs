//! Connected-component labeling, RLSA and XY-cut segmentation, orientation detection, and
//! script heuristics.

use rupdf_core::{CancelToken, IntRect, Rect};

use crate::OcrError;
use crate::lang::Script;
use crate::preprocess::{BinaryImage, GrayBuffer};

/// Maximum connected components extracted from one image before bounding noise floods.
const MAX_COMPONENTS: usize = 250_000;
/// Cancellation check cadence inside pixel loops.
const CANCEL_ROW_STRIDE: usize = 64;

/// Pixel neighborhood connectivity for connected-component labeling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Connectivity {
    /// Four orthogonal neighbors (up, down, left, right).
    Four,
    /// Eight neighbors including diagonals.
    #[default]
    Eight,
}

/// Clockwise page rotation relative to upright reading orientation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Orientation {
    /// Upright (0 degrees).
    #[default]
    Deg0,
    /// Rotated 90 degrees clockwise (straighten with 270 degrees CW / 90 degrees CCW).
    Deg90,
    /// Upside down (180 degrees).
    Deg180,
    /// Rotated 270 degrees clockwise / 90 degrees counter-clockwise (straighten with 90 degrees CW).
    Deg270,
}

impl Orientation {
    /// Returns the clockwise rotation angle in degrees (`0`, `90`, `180`, or `270`).
    #[must_use]
    pub const fn degrees(self) -> u16 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }

    /// Straightens a [`GrayBuffer`] whose text is oriented at `self` back to upright (`Deg0`).
    #[must_use]
    pub fn straighten_gray(self, gray: &GrayBuffer) -> GrayBuffer {
        match self {
            Self::Deg0 => gray.clone(),
            Self::Deg90 => gray.rotate_270_cw(),
            Self::Deg180 => gray.rotate_180(),
            Self::Deg270 => gray.rotate_90_cw(),
        }
    }

    /// Straightens a [`BinaryImage`] whose text is oriented at `self` back to upright (`Deg0`).
    #[must_use]
    pub fn straighten_binary(self, binary: &BinaryImage) -> BinaryImage {
        match self {
            Self::Deg0 => binary.clone(),
            Self::Deg90 => binary.rotate_270_cw(),
            Self::Deg180 => binary.rotate_180(),
            Self::Deg270 => binary.rotate_90_cw(),
        }
    }

    /// Maps a rectangle in straightened upright image coordinates back to the original image's
    /// coordinate frame of size `(orig_width, orig_height)`.
    #[must_use]
    pub fn map_rect_to_original(self, rect: Rect, orig_width: f32, orig_height: f32) -> Rect {
        match self {
            Self::Deg0 => rect,
            Self::Deg90 => {
                // Upright (ux, uy) came from original (orig_w - uy, ux).
                Rect::new(orig_width - rect.y1, rect.x0, orig_width - rect.y0, rect.x1)
            }
            Self::Deg180 => Rect::new(
                orig_width - rect.x1,
                orig_height - rect.y1,
                orig_width - rect.x0,
                orig_height - rect.y0,
            ),
            Self::Deg270 => {
                // Upright (ux, uy) came from original (uy, orig_h - ux).
                Rect::new(
                    rect.y0,
                    orig_height - rect.x1,
                    rect.y1,
                    orig_height - rect.x0,
                )
            }
        }
    }
}

/// One connected ink region extracted from a [`BinaryImage`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConnectedComponent {
    /// Unique 1-based component label.
    pub id: u32,
    /// Tight half-open bounding box `[x0, x1) × [y0, y1)` in pixel coordinates.
    pub bounds: IntRect,
    /// Number of foreground pixels belonging to the component.
    pub area: u32,
    /// Center of mass `(cx, cy)` in pixel coordinates.
    pub centroid: (f32, f32),
}

/// Union-find disjoint-set table with path halving and union by rank.
struct DisjointSet {
    parent: Vec<u32>,
    rank: Vec<u8>,
}

impl DisjointSet {
    fn new() -> Self {
        Self {
            parent: vec![0], // label 0 is background
            rank: vec![0],
        }
    }

    fn make_set(&mut self) -> Result<u32, OcrError> {
        let id = u32::try_from(self.parent.len())
            .map_err(|_| OcrError::LimitExceeded("connected component label overflow"))?;
        if self.parent.len() > MAX_COMPONENTS * 4 {
            return Err(OcrError::LimitExceeded("connected component table"));
        }
        self.parent.push(id);
        self.rank.push(0);
        Ok(id)
    }

    fn find(&mut self, mut x: u32) -> u32 {
        while self.parent[x as usize] != x {
            let p = self.parent[x as usize];
            let gp = self.parent[p as usize];
            self.parent[x as usize] = gp;
            x = gp;
        }
        x
    }

    fn union(&mut self, a: u32, b: u32) -> u32 {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return ra;
        }
        let (rank_a, rank_b) = (self.rank[ra as usize], self.rank[rb as usize]);
        if rank_a < rank_b {
            self.parent[ra as usize] = rb;
            rb
        } else if rank_a > rank_b {
            self.parent[rb as usize] = ra;
            ra
        } else {
            self.parent[rb as usize] = ra;
            self.rank[ra as usize] = rank_a.saturating_add(1);
            ra
        }
    }
}

/// Extracts all connected foreground ink components using two-pass union-find labeling.
///
/// # Errors
///
/// Returns [`OcrError::Cancelled`] if cancelled or [`OcrError::LimitExceeded`] on pathological
/// noise images.
pub fn find_connected_components(
    binary: &BinaryImage,
    connectivity: Connectivity,
    cancel: &CancelToken,
) -> Result<Vec<ConnectedComponent>, OcrError> {
    let (w, h) = (binary.width() as usize, binary.height() as usize);
    let mask = binary.as_slice();
    let mut labels = vec![0_u32; w * h];
    let mut ds = DisjointSet::new();

    // Pass 1: provisional labeling and union recording.
    for y in 0..h {
        if y % CANCEL_ROW_STRIDE == 0 {
            cancel.check()?;
        }
        let row = y * w;
        let prev_row = y.saturating_sub(1) * w;
        for x in 0..w {
            if mask[row + x] == 0 {
                continue;
            }
            let mut neighbor_labels = [0_u32; 4];
            let mut n_count = 0_usize;
            if x > 0 && labels[row + x - 1] != 0 {
                neighbor_labels[n_count] = labels[row + x - 1];
                n_count += 1;
            }
            if y > 0 {
                if labels[prev_row + x] != 0 {
                    neighbor_labels[n_count] = labels[prev_row + x];
                    n_count += 1;
                }
                if connectivity == Connectivity::Eight {
                    if x > 0 && labels[prev_row + x - 1] != 0 {
                        neighbor_labels[n_count] = labels[prev_row + x - 1];
                        n_count += 1;
                    }
                    if x + 1 < w && labels[prev_row + x + 1] != 0 {
                        neighbor_labels[n_count] = labels[prev_row + x + 1];
                        n_count += 1;
                    }
                }
            }
            if n_count == 0 {
                labels[row + x] = ds.make_set()?;
            } else {
                let mut root = neighbor_labels[0];
                for &other in &neighbor_labels[1..n_count] {
                    root = ds.union(root, other);
                }
                labels[row + x] = root;
            }
        }
    }

    // Pass 2: flatten roots into dense component IDs and accumulate geometry.
    let mut dense_map = vec![0_u32; ds.parent.len()];
    let mut accum: Vec<(i32, i32, i32, i32, u32, u64, u64)> = Vec::new();

    for y in 0..h {
        if y % CANCEL_ROW_STRIDE == 0 {
            cancel.check()?;
        }
        let row = y * w;
        for x in 0..w {
            let lbl = labels[row + x];
            if lbl == 0 {
                continue;
            }
            let root = ds.find(lbl) as usize;
            let mut dense = dense_map[root];
            if dense == 0 {
                if accum.len() >= MAX_COMPONENTS {
                    continue;
                }
                dense = (accum.len() + 1) as u32;
                dense_map[root] = dense;
                accum.push((x as i32, y as i32, x as i32 + 1, y as i32 + 1, 0, 0, 0));
            }
            let slot = &mut accum[(dense - 1) as usize];
            let xi = x as i32;
            let yi = y as i32;
            slot.0 = slot.0.min(xi);
            slot.1 = slot.1.min(yi);
            slot.2 = slot.2.max(xi + 1);
            slot.3 = slot.3.max(yi + 1);
            slot.4 = slot.4.saturating_add(1);
            slot.5 = slot.5.saturating_add(x as u64);
            slot.6 = slot.6.saturating_add(y as u64);
        }
    }

    let components = accum
        .into_iter()
        .enumerate()
        .map(|(i, (x0, y0, x1, y1, area, sx, sy))| {
            let denom = f64::from(area.max(1));
            ConnectedComponent {
                id: (i + 1) as u32,
                bounds: IntRect::new(x0, y0, x1, y1),
                area,
                centroid: ((sx as f64 / denom) as f32, (sy as f64 / denom) as f32),
            }
        })
        .collect();
    Ok(components)
}

/// Applies horizontal Run-Length Smoothing (`RLSA`): background runs of length `<= max_gap`
/// between two ink pixels on the same scanline are bridged with ink.
#[must_use]
pub fn rlsa_horizontal(binary: &BinaryImage, max_gap: u32) -> BinaryImage {
    let (w, h) = (binary.width() as usize, binary.height() as usize);
    let max_gap = max_gap as usize;
    let src = binary.as_slice();
    let mut out = src.to_vec();

    for y in 0..h {
        let row = y * w;
        let mut last_ink: Option<usize> = None;
        for x in 0..w {
            if src[row + x] != 0 {
                if let Some(prev) = last_ink {
                    let gap = x - prev - 1;
                    if gap > 0 && gap <= max_gap {
                        out[row + prev + 1..row + x].fill(1);
                    }
                }
                last_ink = Some(x);
            }
        }
    }
    BinaryImage::from_mask(binary.width(), binary.height(), out)
        .expect("dimensions match source binary image")
}

/// Applies vertical Run-Length Smoothing (`RLSA`): background runs of length `<= max_gap`
/// between two ink pixels in the same column are bridged with ink.
#[must_use]
pub fn rlsa_vertical(binary: &BinaryImage, max_gap: u32) -> BinaryImage {
    let (w, h) = (binary.width() as usize, binary.height() as usize);
    let max_gap = max_gap as usize;
    let src = binary.as_slice();
    let mut out = src.to_vec();

    for x in 0..w {
        let mut last_ink: Option<usize> = None;
        for y in 0..h {
            if src[y * w + x] != 0 {
                if let Some(prev) = last_ink {
                    let gap = y - prev - 1;
                    if gap > 0 && gap <= max_gap {
                        for fill_y in (prev + 1)..y {
                            out[fill_y * w + x] = 1;
                        }
                    }
                }
                last_ink = Some(y);
            }
        }
    }
    BinaryImage::from_mask(binary.width(), binary.height(), out)
        .expect("dimensions match source binary image")
}

/// Combines horizontal and vertical `RLSA` (logical intersection followed by light smoothing)
/// to detect coherent text blocks.
///
/// # Errors
///
/// Returns [`OcrError::Cancelled`] or [`OcrError::LimitExceeded`] on cancellation or overflow.
pub fn rlsa_blocks(
    binary: &BinaryImage,
    h_gap: u32,
    v_gap: u32,
    cancel: &CancelToken,
) -> Result<Vec<IntRect>, OcrError> {
    cancel.check()?;
    let horiz = rlsa_horizontal(binary, h_gap);
    let vert = rlsa_vertical(binary, v_gap);
    let combined_mask: Vec<u8> = horiz
        .as_slice()
        .iter()
        .zip(vert.as_slice())
        .map(|(&a, &b)| a & b)
        .collect();
    let combined = BinaryImage::from_mask(binary.width(), binary.height(), combined_mask)?;
    let bridged = rlsa_horizontal(&combined, h_gap);
    let comps = find_connected_components(&bridged, Connectivity::Eight, cancel)?;
    let mut boxes: Vec<IntRect> = comps
        .into_iter()
        .filter(|c| c.bounds.width() >= 4 && c.bounds.height() >= 4 && c.area >= 8)
        .map(|c| c.bounds)
        .collect();
    boxes.sort_by_key(|b| (b.y0, b.x0));
    Ok(boxes)
}

/// Splits a binary page recursively via projection-profile `XY-cut` into reading-order blocks.
///
/// # Errors
///
/// Returns [`OcrError::Cancelled`] if cancelled.
pub fn xy_cut_blocks(
    binary: &BinaryImage,
    min_h_gap: u32,
    min_v_gap: u32,
    max_depth: usize,
    cancel: &CancelToken,
) -> Result<Vec<IntRect>, OcrError> {
    let full = IntRect::new(0, 0, binary.width() as i32, binary.height() as i32);
    let mut blocks = Vec::new();
    let Some(tight) = tight_ink_bounds(binary, full) else {
        return Ok(blocks);
    };
    let params = XyCutParams {
        min_h_gap: min_h_gap.max(2),
        min_v_gap: min_v_gap.max(2),
        max_depth: max_depth.min(24),
    };
    xy_cut_recurse(binary, tight, params, 0, &mut blocks, cancel)?;
    Ok(blocks)
}

#[derive(Clone, Copy)]
struct XyCutParams {
    min_h_gap: u32,
    min_v_gap: u32,
    max_depth: usize,
}

fn xy_cut_recurse(
    binary: &BinaryImage,
    region: IntRect,
    params: XyCutParams,
    depth: usize,
    out: &mut Vec<IntRect>,
    cancel: &CancelToken,
) -> Result<(), OcrError> {
    cancel.check()?;
    if region.is_empty() {
        return Ok(());
    }
    if depth >= params.max_depth
        || (region.width() < params.min_v_gap * 2 && region.height() < params.min_h_gap * 2)
    {
        out.push(region);
        return Ok(());
    }

    // Prefer wide vertical column gutters first when the page has clear multi-column valleys,
    // otherwise split along wide horizontal paragraph/section gaps.
    let v_splits = find_projection_cuts(binary, region, CutAxis::Vertical, params.min_v_gap);
    let h_splits = find_projection_cuts(binary, region, CutAxis::Horizontal, params.min_h_gap);

    let chosen = match (v_splits.len() > 1, h_splits.len() > 1) {
        (true, false) => Some(v_splits),
        (false, true) => Some(h_splits),
        (true, true) => {
            // Alternate primary split direction by depth while favoring tall column gutters.
            if depth % 2 == 0 && region.height() > region.width() / 2 {
                Some(v_splits)
            } else {
                Some(h_splits)
            }
        }
        (false, false) => None,
    };

    if let Some(parts) = chosen {
        for sub in parts {
            if let Some(tight) = tight_ink_bounds(binary, sub) {
                xy_cut_recurse(binary, tight, params, depth + 1, out, cancel)?;
            }
        }
    } else {
        out.push(region);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CutAxis {
    Horizontal,
    Vertical,
}

fn find_projection_cuts(
    binary: &BinaryImage,
    region: IntRect,
    axis: CutAxis,
    min_gap: u32,
) -> Vec<IntRect> {
    let w = binary.width() as usize;
    let mask = binary.as_slice();
    let len = match axis {
        CutAxis::Horizontal => region.height() as usize,
        CutAxis::Vertical => region.width() as usize,
    };
    if len == 0 {
        return Vec::new();
    }
    let mut profile = vec![0_u32; len];
    match axis {
        CutAxis::Horizontal => {
            for (dy, slot) in profile.iter_mut().enumerate() {
                let row = (region.y0 as usize + dy) * w;
                let mut sum = 0_u32;
                for x in region.x0 as usize..region.x1 as usize {
                    sum += u32::from(mask[row + x]);
                }
                *slot = sum;
            }
        }
        CutAxis::Vertical => {
            for y in region.y0 as usize..region.y1 as usize {
                let row = y * w;
                for (dx, slot) in profile.iter_mut().enumerate() {
                    *slot += u32::from(mask[row + region.x0 as usize + dx]);
                }
            }
        }
    }

    // Find maximal contiguous zero-ink valleys of width >= min_gap.
    let mut cuts = Vec::new();
    let mut seg_start = 0_usize;
    let mut idx = 0_usize;
    while idx < len {
        if profile[idx] == 0 {
            let gap_start = idx;
            while idx < len && profile[idx] == 0 {
                idx += 1;
            }
            let gap_len = idx - gap_start;
            if gap_start > seg_start && idx < len && gap_len >= min_gap as usize {
                cuts.push((seg_start, gap_start));
                seg_start = idx;
            }
        } else {
            idx += 1;
        }
    }
    if cuts.is_empty() {
        return vec![region];
    }
    if seg_start < len {
        cuts.push((seg_start, len));
    }
    cuts.into_iter()
        .map(|(a, b)| match axis {
            CutAxis::Horizontal => IntRect::new(
                region.x0,
                region.y0 + a as i32,
                region.x1,
                region.y0 + b as i32,
            ),
            CutAxis::Vertical => IntRect::new(
                region.x0 + a as i32,
                region.y0,
                region.x0 + b as i32,
                region.y1,
            ),
        })
        .collect()
}

fn tight_ink_bounds(binary: &BinaryImage, region: IntRect) -> Option<IntRect> {
    let w = binary.width() as usize;
    let mask = binary.as_slice();
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for y in region.y0..region.y1 {
        let row = y as usize * w;
        for x in region.x0..region.x1 {
            if mask[row + x as usize] != 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x + 1);
                max_y = max_y.max(y + 1);
            }
        }
    }
    (min_x < max_x && min_y < max_y).then(|| IntRect::new(min_x, min_y, max_x, max_y))
}

/// One segmented word inside a [`LayoutLine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutWord {
    /// Tight bounding box of the word in pixel coordinates.
    pub bounds: IntRect,
    /// Ordered character/glyph bounding boxes inside the word (left-to-right).
    pub char_boxes: Vec<IntRect>,
}

/// One segmented text line inside a [`LayoutBlock`].
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutLine {
    /// Tight bounding box of the line in pixel coordinates.
    pub bounds: IntRect,
    /// Estimated baseline y coordinate in pixel coordinates.
    pub baseline_y: f32,
    /// Words in reading order.
    pub words: Vec<LayoutWord>,
}

/// One segmented text block (column or paragraph) on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutBlock {
    /// Bounding box enclosing all lines of the block.
    pub bounds: IntRect,
    /// Segmented lines in top-to-bottom order.
    pub lines: Vec<LayoutLine>,
    /// Visual heuristic script classification before recognition.
    pub script_hint: Script,
}

/// Complete page layout segmentation result.
#[derive(Debug, Clone, PartialEq)]
pub struct PageLayout {
    /// Text blocks in reading order.
    pub blocks: Vec<LayoutBlock>,
    /// Detected page orientation relative to upright.
    pub orientation: Orientation,
    /// Confidence in `orientation` from `0.0` to `1.0`.
    pub orientation_confidence: f32,
}

/// Detects the dominant page orientation (`0`, `90`, `180`, or `270` degrees clockwise) and
/// returns `(orientation, confidence)`.
///
/// Uses projection-profile anisotropy to separate horizontal (`0°/180°`) from rotated (`90°/270°`)
/// text lines, then uses upper-vs-lower line ink density (ascender/capital asymmetry) to
/// distinguish upright from upside-down text.
#[must_use]
pub fn detect_orientation(binary: &BinaryImage) -> (Orientation, f32) {
    let (w, h) = (binary.width() as usize, binary.height() as usize);
    if w < 12 || h < 12 || binary.ink_count() < 20 {
        return (Orientation::Deg0, 0.0);
    }

    let h_var = projection_variation(binary, CutAxis::Horizontal);
    let v_var = projection_variation(binary, CutAxis::Vertical);
    let is_vertical_lines = v_var > h_var * 1.25;
    let axis_conf = if is_vertical_lines {
        ((v_var - h_var) / v_var.max(1.0)).clamp(0.0, 1.0)
    } else {
        ((h_var - v_var) / h_var.max(1.0)).clamp(0.0, 1.0)
    };

    if !is_vertical_lines {
        let asym = upright_asymmetry_score(binary);
        if asym < -0.06 {
            (
                Orientation::Deg180,
                (axis_conf * 0.5 + asym.abs().min(0.5)).clamp(0.0, 1.0) as f32,
            )
        } else {
            (
                Orientation::Deg0,
                (axis_conf * 0.5 + asym.clamp(0.0, 0.5)).clamp(0.0, 1.0) as f32,
            )
        }
    } else {
        // Test both 90° CW (straightened by 270° CW) and 270° CW (straightened by 90° CW).
        let score_90 = upright_asymmetry_score(&binary.rotate_270_cw());
        let score_270 = upright_asymmetry_score(&binary.rotate_90_cw());
        if score_90 >= score_270 {
            let margin = (score_90 - score_270).abs().min(0.5);
            (
                Orientation::Deg90,
                (axis_conf * 0.5 + margin).clamp(0.0, 1.0) as f32,
            )
        } else {
            let margin = (score_270 - score_90).abs().min(0.5);
            (
                Orientation::Deg270,
                (axis_conf * 0.5 + margin).clamp(0.0, 1.0) as f32,
            )
        }
    }
}

fn projection_variation(binary: &BinaryImage, axis: CutAxis) -> f64 {
    let (w, h) = (binary.width() as usize, binary.height() as usize);
    let mask = binary.as_slice();
    match axis {
        CutAxis::Horizontal => {
            let mut prev = 0.0_f64;
            let mut sum = 0.0_f64;
            for y in 0..h {
                let row = y * w;
                let count: u32 = mask[row..row + w].iter().map(|&b| u32::from(b)).sum();
                let cur = f64::from(count) / w.max(1) as f64;
                if y > 0 {
                    let d = cur - prev;
                    sum += d * d;
                }
                prev = cur;
            }
            sum / h.max(1) as f64
        }
        CutAxis::Vertical => {
            let mut col = vec![0_u32; w];
            for y in 0..h {
                let row = y * w;
                for x in 0..w {
                    col[x] += u32::from(mask[row + x]);
                }
            }
            let mut sum = 0.0_f64;
            for pair in col.windows(2) {
                let d = (f64::from(pair[1]) - f64::from(pair[0])) / h.max(1) as f64;
                sum += d * d;
            }
            sum / w.max(1) as f64
        }
    }
}

/// Positive when upright text bands have heavier upper-third (ascender/cap) density than
/// lower-third (descender) density; negative when upside-down.
fn upright_asymmetry_score(binary: &BinaryImage) -> f64 {
    let (w, h) = (binary.width() as usize, binary.height() as usize);
    let mask = binary.as_slice();
    let mut row_counts = vec![0_u32; h];
    for (y, slot) in row_counts.iter_mut().enumerate() {
        let row = y * w;
        *slot = mask[row..row + w].iter().map(|&b| u32::from(b)).sum();
    }
    let mut upper_total = 0_u64;
    let mut lower_total = 0_u64;
    let mut y = 0_usize;
    while y < h {
        while y < h && row_counts[y] == 0 {
            y += 1;
        }
        let start = y;
        while y < h && row_counts[y] > 0 {
            y += 1;
        }
        let band_h = y - start;
        if band_h < 6 {
            continue;
        }
        let third = (band_h / 3).max(1);
        for &c in &row_counts[start..start + third] {
            upper_total += u64::from(c);
        }
        for &c in &row_counts[y - third..y] {
            lower_total += u64::from(c);
        }
    }
    let denom = (upper_total + lower_total) as f64;
    if denom < 10.0 {
        return 0.0;
    }
    (upper_total as f64 - lower_total as f64) / denom
}

/// Classifies the likely script of a region from visual connected-component morphology
/// (square CJK boxes, Devanagari headline bar, wide cursive Arabic ligatures, or Latin default).
#[must_use]
pub fn classify_region_script(binary: &BinaryImage, components: &[ConnectedComponent]) -> Script {
    let valid: Vec<&ConnectedComponent> = components
        .iter()
        .filter(|c| c.bounds.width() >= 3 && c.bounds.height() >= 4 && c.area >= 6)
        .collect();
    if valid.is_empty() {
        return Script::Unknown;
    }

    let mut aspects: Vec<f32> = valid
        .iter()
        .map(|c| c.bounds.width() as f32 / c.bounds.height().max(1) as f32)
        .collect();
    aspects.sort_by(f32::total_cmp);
    let median_aspect = aspects[aspects.len() / 2];

    let mut heights: Vec<u32> = valid.iter().map(|c| c.bounds.height()).collect();
    heights.sort_unstable();
    let median_h = heights[heights.len() / 2].max(1);

    // Check for Devanagari headline (shirorekha): wide components with a continuous dark bar near
    // the upper 25% of the component height.
    let mut shirorekha_hits = 0_usize;
    let mut wide_cursive = 0_usize;
    let mut square_complex = 0_usize;
    let w = binary.width() as usize;
    let mask = binary.as_slice();

    for c in &valid {
        let bw = c.bounds.width();
        let bh = c.bounds.height();
        let aspect = bw as f32 / bh.max(1) as f32;
        if aspect > 2.2 && bh >= median_h / 2 {
            wide_cursive += 1;
            let top_end = c.bounds.y0 + (bh as i32 / 3).max(1);
            let mut max_row_fill = 0.0_f32;
            for y in c.bounds.y0..top_end {
                let row = y as usize * w;
                let mut ink = 0_u32;
                for x in c.bounds.x0..c.bounds.x1 {
                    ink += u32::from(mask[row + x as usize]);
                }
                max_row_fill = max_row_fill.max(ink as f32 / bw.max(1) as f32);
            }
            if max_row_fill >= 0.78 {
                shirorekha_hits += 1;
            }
        }
        let fill = c.area as f32 / (bw as f32 * bh as f32).max(1.0);
        if (0.8..=1.25).contains(&aspect) && (0.28..=0.62).contains(&fill) && bh >= 10 {
            square_complex += 1;
        }
    }

    let n = valid.len() as f32;
    if shirorekha_hits as f32 / n >= 0.25 {
        Script::Devanagari
    } else if wide_cursive as f32 / n >= 0.35 && median_aspect > 1.35 {
        Script::Arabic
    } else if square_complex as f32 / n >= 0.55 && (0.85..=1.2).contains(&median_aspect) {
        Script::Han
    } else {
        Script::Latin
    }
}

/// Segments an upright [`BinaryImage`] into reading-order blocks, lines, words, and character
/// boxes.
///
/// # Errors
///
/// Returns [`OcrError::Cancelled`] or [`OcrError::LimitExceeded`] on cancellation or overflow.
pub fn segment_page(binary: &BinaryImage, cancel: &CancelToken) -> Result<PageLayout, OcrError> {
    let (orientation, orientation_confidence) = detect_orientation(binary);
    let components = find_connected_components(binary, Connectivity::Eight, cancel)?;
    let glyph_comps: Vec<ConnectedComponent> = filter_text_components(&components, binary);
    if glyph_comps.is_empty() {
        return Ok(PageLayout {
            blocks: Vec::new(),
            orientation,
            orientation_confidence,
        });
    }

    let median_h = median_height(&glyph_comps).max(6);
    let min_v_gap = (median_h * 2).max(16);
    let min_h_gap = (median_h * 3 / 2).max(12);
    let mut block_rects = xy_cut_blocks(binary, min_h_gap, min_v_gap, 12, cancel)?;
    if block_rects.is_empty() {
        block_rects.push(IntRect::new(
            0,
            0,
            binary.width() as i32,
            binary.height() as i32,
        ));
    }

    let mut blocks = Vec::new();
    for rect in block_rects {
        cancel.check()?;
        let local: Vec<ConnectedComponent> = glyph_comps
            .iter()
            .copied()
            .filter(|c| {
                let cx = (c.bounds.x0 + c.bounds.x1) / 2;
                let cy = (c.bounds.y0 + c.bounds.y1) / 2;
                rect.contains(cx, cy)
            })
            .collect();
        if local.is_empty() {
            continue;
        }
        let script_hint = classify_region_script(binary, &local);
        let lines = group_components_into_lines(&local);
        if lines.is_empty() {
            continue;
        }
        let block_bounds = lines
            .iter()
            .fold(IntRect::default(), |acc, l| acc.union(l.bounds));
        blocks.push(LayoutBlock {
            bounds: block_bounds,
            lines,
            script_hint,
        });
    }

    Ok(PageLayout {
        blocks,
        orientation,
        orientation_confidence,
    })
}

/// Filters out huge page borders / photo backgrounds and single-pixel noise from components.
fn filter_text_components(
    components: &[ConnectedComponent],
    binary: &BinaryImage,
) -> Vec<ConnectedComponent> {
    let max_w = (binary.width() * 9 / 10).max(20);
    let max_h = (binary.height() * 6 / 10).max(20);
    components
        .iter()
        .copied()
        .filter(|c| {
            let bw = c.bounds.width();
            let bh = c.bounds.height();
            // Reject full-page borders/frames and huge solid images, while keeping tiny periods/dots.
            c.area >= 2
                && !(bw > max_w && bh > max_h)
                && !(bw > max_w && bh <= 3)
                && !(bh > max_h && bw <= 3)
        })
        .collect()
}

fn median_height(comps: &[ConnectedComponent]) -> u32 {
    let mut heights: Vec<u32> = comps
        .iter()
        .map(|c| c.bounds.height())
        .filter(|&h| h >= 4)
        .collect();
    if heights.is_empty() {
        return 12;
    }
    heights.sort_unstable();
    heights[heights.len() / 2]
}

/// Groups connected components within one block into top-to-bottom baseline-aligned lines,
/// merges vertically stacked sub-components (dots on `i`/`j`, `:`/`;`/`!`/`?`, accents), and
/// splits each line into words with dynamic gap estimation.
pub(crate) fn group_components_into_lines(comps: &[ConnectedComponent]) -> Vec<LayoutLine> {
    if comps.is_empty() {
        return Vec::new();
    }
    let median_h = median_height(comps).max(6) as f32;
    let body_min_h = median_h * 0.55;
    // Bucket body-height glyphs first so small diacritics (dots on `i`/`j`, accents) never
    // seed a separate line ahead of the taller glyphs they belong to.
    let mut body_comps = Vec::with_capacity(comps.len());
    let mut small_comps = Vec::new();
    for &comp in comps {
        if (comp.bounds.height() as f32) >= body_min_h {
            body_comps.push(comp);
        } else {
            small_comps.push(comp);
        }
    }
    body_comps.sort_by_key(|c| (c.bounds.y0, c.bounds.x0));
    small_comps.sort_by_key(|c| (c.bounds.y0, c.bounds.x0));

    struct LineBucket {
        bounds: IntRect,
        comps: Vec<ConnectedComponent>,
    }

    let mut buckets: Vec<LineBucket> = Vec::new();
    for comp in body_comps.into_iter().chain(small_comps) {
        let cy = (comp.bounds.y0 + comp.bounds.y1) as f32 * 0.5;
        let ch = comp.bounds.height().max(1) as f32;
        let best_idx = buckets
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                let by0 = b.bounds.y0 as f32;
                let by1 = b.bounds.y1 as f32;
                let bh = b.bounds.height().max(1) as f32;
                let overlap_y =
                    (by1.min(comp.bounds.y1 as f32) - by0.max(comp.bounds.y0 as f32)).max(0.0);
                let min_h = bh.min(ch);
                let b_mid = (by0 + by1) * 0.5;
                let dist = (cy - b_mid).abs();
                // Allow either substantial vertical overlap OR small diacritics/dots just above/below a line.
                let is_diacritic = ch.min(bh) < body_min_h && dist <= median_h * 0.95;
                let is_same_line =
                    overlap_y >= min_h * 0.35 || dist <= median_h * 0.48 || is_diacritic;
                is_same_line.then_some((i, dist))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i);

        if let Some(idx) = best_idx {
            buckets[idx].bounds = buckets[idx].bounds.union(comp.bounds);
            buckets[idx].comps.push(comp);
        } else {
            buckets.push(LineBucket {
                bounds: comp.bounds,
                comps: vec![comp],
            });
        }
    }

    buckets.sort_by_key(|b| b.bounds.y0);

    let mut lines = Vec::with_capacity(buckets.len());
    for bucket in buckets {
        let mut char_boxes = merge_character_parts(&bucket.comps, median_h);
        if char_boxes.is_empty() {
            continue;
        }
        char_boxes.sort_by_key(|r| r.x0);
        let baseline_y = estimate_line_baseline(&char_boxes, bucket.bounds);
        let words = split_line_into_words(&char_boxes, bucket.bounds.height().max(6) as f32);
        let bounds = words
            .iter()
            .fold(IntRect::default(), |acc, w| acc.union(w.bounds));
        if !bounds.is_empty() {
            lines.push(LayoutLine {
                bounds,
                baseline_y,
                words,
            });
        }
    }
    lines
}

/// Merges vertically aligned sub-parts of the same glyph (e.g., dot over `i`/`j`, `:`/`;`/`=`,
/// accented characters) whose horizontal projections substantially overlap.
fn merge_character_parts(comps: &[ConnectedComponent], median_h: f32) -> Vec<IntRect> {
    let mut rects: Vec<IntRect> = comps.iter().map(|c| c.bounds).collect();
    rects.sort_by_key(|r| (r.x0, r.y0));
    let mut merged: Vec<IntRect> = Vec::with_capacity(rects.len());

    for r in rects {
        if let Some(prev) = merged.last_mut() {
            let x_overlap = prev.x1.min(r.x1) - prev.x0.max(r.x0);
            let min_w = prev.width().min(r.width()).max(1) as i32;
            let combined = prev.union(r);
            let x_center_dist = ((prev.x0 + prev.x1) - (r.x0 + r.x1)).abs() as f32 * 0.5;
            let vertically_disjoint = r.y0 >= prev.y1 || prev.y0 >= r.y1;
            let should_merge = (x_overlap > 0 && x_overlap * 2 >= min_w)
                || (vertically_disjoint
                    && x_center_dist <= (prev.width().max(r.width()) as f32 * 0.65).max(2.0)
                    && (combined.height() as f32) <= median_h * 1.85);
            if should_merge {
                *prev = combined;
                continue;
            }
        }
        merged.push(r);
    }
    merged
}

fn estimate_line_baseline(char_boxes: &[IntRect], line_bounds: IntRect) -> f32 {
    let mut bottoms: Vec<i32> = char_boxes
        .iter()
        .filter(|r| r.height() as f32 >= line_bounds.height() as f32 * 0.45)
        .map(|r| r.y1)
        .collect();
    if bottoms.is_empty() {
        return line_bounds.y0 as f32 + line_bounds.height() as f32 * 0.82;
    }
    bottoms.sort_unstable();
    // 70th percentile of character bottoms tracks baseline reliably even with descenders (g, p, q, y).
    bottoms[(bottoms.len() * 7 / 10).min(bottoms.len() - 1)] as f32
}

fn split_line_into_words(char_boxes: &[IntRect], line_height: f32) -> Vec<LayoutWord> {
    if char_boxes.is_empty() {
        return Vec::new();
    }
    let mut gaps: Vec<f32> = char_boxes
        .windows(2)
        .map(|w| (w[1].x0 - w[0].x1).max(0) as f32)
        .collect();
    let mut widths: Vec<f32> = char_boxes.iter().map(|r| r.width() as f32).collect();
    widths.sort_by(f32::total_cmp);
    let median_w = widths[widths.len() / 2].max(2.0);

    // Estimate word gap threshold from bimodal gap distribution or fallback to height/width heuristic.
    let heuristic_thresh = (line_height * 0.34).max(median_w * 0.55).max(3.0);
    let space_thresh = if gaps.len() >= 3 {
        gaps.sort_by(f32::total_cmp);
        let small = gaps[gaps.len() / 3];
        let large = gaps[gaps.len() - 1];
        if large > small * 2.4 && large >= heuristic_thresh * 0.75 {
            ((small + large) * 0.5).clamp(heuristic_thresh * 0.7, heuristic_thresh * 1.6)
        } else {
            heuristic_thresh
        }
    } else {
        heuristic_thresh
    };

    let mut words = Vec::new();
    let mut cur = vec![char_boxes[0]];
    for pair in char_boxes.windows(2) {
        let gap = (pair[1].x0 - pair[0].x1) as f32;
        if gap >= space_thresh {
            let bounds = cur.iter().fold(IntRect::default(), |acc, &r| acc.union(r));
            words.push(LayoutWord {
                bounds,
                char_boxes: std::mem::take(&mut cur),
            });
        }
        cur.push(pair[1]);
    }
    if !cur.is_empty() {
        let bounds = cur.iter().fold(IntRect::default(), |acc, &r| acc.union(r));
        words.push(LayoutWord {
            bounds,
            char_boxes: cur,
        });
    }
    words
}

#[cfg(test)]
mod tests {
    use rupdf_core::Limits;

    use super::*;

    fn draw_rect(bin: &mut BinaryImage, x0: u32, y0: u32, x1: u32, y1: u32) {
        for y in y0..y1 {
            for x in x0..x1 {
                bin.set_ink(x, y);
            }
        }
    }

    #[test]
    fn cca_and_line_word_segmentation_separate_two_lines_and_words() {
        let limits = Limits::default();
        let cancel = CancelToken::new();
        let mut bin = BinaryImage::new(200, 90, &limits).expect("bin");

        // Line 1: Word 1 ("AB") at x=10..34, Word 2 ("CD") at x=56..80
        draw_rect(&mut bin, 10, 12, 20, 30);
        draw_rect(&mut bin, 23, 12, 33, 30);
        draw_rect(&mut bin, 56, 12, 66, 30);
        draw_rect(&mut bin, 69, 12, 79, 30);

        // Line 2: Word 1 ("iX") with dot over 'i'
        draw_rect(&mut bin, 12, 50, 16, 53); // dot
        draw_rect(&mut bin, 12, 56, 16, 70); // stem
        draw_rect(&mut bin, 20, 52, 30, 70);

        let comps = find_connected_components(&bin, Connectivity::Eight, &cancel).expect("cca");
        assert_eq!(comps.len(), 7);

        let layout = segment_page(&bin, &cancel).expect("layout");
        assert_eq!(layout.blocks.len(), 1);
        assert_eq!(layout.blocks[0].lines.len(), 2);
        assert_eq!(layout.blocks[0].lines[0].words.len(), 2);
        assert_eq!(layout.blocks[0].lines[0].words[0].char_boxes.len(), 2);
        assert_eq!(layout.blocks[0].lines[0].words[1].char_boxes.len(), 2);
        // Dot + stem of 'i' merged into one char box + 'X' = 2 chars in 1 word.
        assert_eq!(layout.blocks[0].lines[1].words.len(), 1);
        assert_eq!(layout.blocks[0].lines[1].words[0].char_boxes.len(), 2);
    }

    #[test]
    fn xy_cut_separates_two_columns_and_orientation_round_trips() {
        let limits = Limits::default();
        let cancel = CancelToken::new();
        let mut bin = BinaryImage::new(240, 120, &limits).expect("bin");
        // Left column at x=10..80, right column at x=150..220 (wide 70px gutter).
        for row in 0..4 {
            let y = 12 + row * 24;
            draw_rect(&mut bin, 10, y, 80, y + 12);
            draw_rect(&mut bin, 150, y, 220, y + 12);
        }
        let cols = xy_cut_blocks(&bin, 40, 30, 6, &cancel).expect("xy_cut");
        assert_eq!(cols.len(), 2);
        assert!(cols[0].x1 <= 80 && cols[1].x0 >= 150);

        // Verify exact coordinate inversion for all four orientations.
        let r = Rect::new(10.0, 20.0, 40.0, 35.0);
        assert_eq!(Orientation::Deg0.map_rect_to_original(r, 100.0, 80.0), r);
        let mapped_180 = Orientation::Deg180.map_rect_to_original(r, 100.0, 80.0);
        assert_eq!(mapped_180, Rect::new(60.0, 45.0, 90.0, 60.0));
        let mapped_90 = Orientation::Deg90.map_rect_to_original(r, 100.0, 80.0);
        assert_eq!(mapped_90, Rect::new(65.0, 10.0, 80.0, 40.0));
        let mapped_270 = Orientation::Deg270.map_rect_to_original(r, 100.0, 80.0);
        assert_eq!(mapped_270, Rect::new(20.0, 40.0, 35.0, 70.0));
    }

    #[test]
    fn rlsa_bridges_horizontal_and_vertical_runs() {
        let limits = Limits::default();
        let cancel = CancelToken::new();
        let mut bin = BinaryImage::new(60, 40, &limits).expect("bin");
        draw_rect(&mut bin, 4, 10, 14, 20);
        draw_rect(&mut bin, 18, 10, 28, 20); // 4px horizontal gap
        let blocks = rlsa_blocks(&bin, 8, 4, &cancel).expect("rlsa");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0], IntRect::new(4, 10, 28, 20));
    }
}
