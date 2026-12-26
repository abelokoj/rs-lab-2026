//! Semantic document intelligence: layout block classification, vector chart-to-table extraction,
//! and form/invoice key-value pair extraction.
//!
//! - **Layout block classifier ([`LayoutClassifier`]):** Classifies [`TextPage`] blocks into
//!   semantic [`DocBlockKind`] categories using normalized geometric/typographic features, with
//!   an optional `Safetensors` linear or two-layer `MLP` head powered by [`crate::nn`].
//! - **Chart-to-table extractor ([`extract_charts_from_display_list`]):** Detects vector bar,
//!   line, and scatter charts from [`DisplayList`] path events, fits numeric axis scales from
//!   [`TextPage`] tick labels, and reconstructs structured [`ExtractedChartTable`] rows.
//! - **Key-value extractor ([`extract_key_value_pairs`]):** Extracts inline `Key: Value` pairs,
//!   two-column aligned invoice header pairs, and label-above-value stacked boxes from a
//!   [`TextPage`].

use rupdf_core::{Matrix, Path, PathSegment, Point, Rect};
use rupdf_display::{DisplayList, Event};
use rupdf_stext::{Block, BlockContent, Line, Style, TextBlock, TextPage, TextRole};

use crate::OcrError;
use crate::model::{ActivationKind, SafetensorsFile};
use crate::nn::{Tensor, apply_activation_in_place, linear, softmax_last_dim};

/// Number of normalized geometric and typographic features extracted per block.
const BLOCK_FEATURE_DIM: usize = 12;
/// Maximum tensor elements permitted when loading a classification head.
const MAX_CLASSIFIER_ELEMENTS: usize = 1_048_576;

// ===========================================================================
// 1. Semantic Layout Block Classifier (`E-39`)
// ===========================================================================

/// Semantic role assigned to a page block by [`LayoutClassifier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DocBlockKind {
    /// Document or article main title.
    Title,
    /// Section or subsection heading.
    Heading,
    /// Ordinary body prose paragraph.
    Paragraph,
    /// Bulleted or numbered list item.
    ListItem,
    /// Tabular grid of cells.
    Table,
    /// Raster image, illustration, or diagram region.
    Figure,
    /// Caption describing a figure, table, or chart.
    Caption,
    /// Displayed mathematical expression or equation.
    Formula,
    /// Running header near the top margin.
    PageHeader,
    /// Running footer or page number near the bottom margin.
    PageFooter,
}

impl DocBlockKind {
    /// Canonical class order matching logit indices `0..10` for neural classifier weights.
    pub const ALL: [Self; 10] = [
        Self::Title,
        Self::Heading,
        Self::Paragraph,
        Self::ListItem,
        Self::Table,
        Self::Figure,
        Self::Caption,
        Self::Formula,
        Self::PageHeader,
        Self::PageFooter,
    ];
}

/// One classified semantic region on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassifiedBlock {
    /// Predicted semantic category.
    pub kind: DocBlockKind,
    /// Bounding rectangle in page space.
    pub bbox: Rect,
    /// Prediction confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Concatenated text of the block (empty for pure image figures).
    pub text: String,
}

#[derive(Debug, Clone)]
enum ClassifierHead {
    Linear {
        weight: Tensor,
        bias: Option<Vec<f32>>,
    },
    Mlp {
        fc1_weight: Tensor,
        fc1_bias: Option<Vec<f32>>,
        fc2_weight: Tensor,
        fc2_bias: Option<Vec<f32>>,
    },
}

/// Classifies [`TextPage`] blocks into semantic [`DocBlockKind`] categories.
///
/// Defaults to a deterministic geometric/typographic classifier when created with
/// [`LayoutClassifier::new`], and optionally runs a `Safetensors` linear or two-layer `MLP`
/// classification head when loaded via [`LayoutClassifier::from_safetensors`].
#[derive(Debug, Clone, Default)]
pub struct LayoutClassifier {
    head: Option<ClassifierHead>,
}

impl LayoutClassifier {
    /// Creates a deterministic geometric/typographic layout classifier.
    #[must_use]
    pub const fn new() -> Self {
        Self { head: None }
    }

    /// Returns the input feature dimension expected by `Safetensors` classification heads.
    #[must_use]
    pub const fn feature_dim() -> usize {
        BLOCK_FEATURE_DIM
    }

    /// Loads an optional linear or two-layer `MLP` classification head from a [`SafetensorsFile`].
    ///
    /// Supported tensor naming conventions:
    /// - Single linear layer: `classifier.weight` (`[10, 12]`) and optional `classifier.bias`
    ///   (`[10]`).
    /// - Two-layer `ReLU` `MLP`: `fc1.weight` (`[H, 12]`), optional `fc1.bias` (`[H]`),
    ///   `fc2.weight` (`[10, H]`), and optional `fc2.bias` (`[10]`).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidModelFormat`] or [`OcrError::TensorShape`] if required tensors
    /// are missing or have incompatible dimensions.
    pub fn from_safetensors(weights: &SafetensorsFile) -> Result<Self, OcrError> {
        let num_classes = DocBlockKind::ALL.len();
        if weights.info("fc1.weight").is_some() {
            let (s1, d1) = weights.tensor_f32("fc1.weight", MAX_CLASSIFIER_ELEMENTS)?;
            let [hidden, in_dim] = match s1.as_slice() {
                &[h, d] if d == BLOCK_FEATURE_DIM && h > 0 => [h, d],
                _ => {
                    return Err(OcrError::TensorShape(format!(
                        "fc1.weight must be [H, {BLOCK_FEATURE_DIM}], got {s1:?}"
                    )));
                }
            };
            let fc1_weight = Tensor::from_vec(vec![hidden, in_dim], d1)?;
            let fc1_bias = optional_bias(weights, "fc1.bias", hidden)?;

            let (s2, d2) = weights.tensor_f32("fc2.weight", MAX_CLASSIFIER_ELEMENTS)?;
            if s2 != [num_classes, hidden] {
                return Err(OcrError::TensorShape(format!(
                    "fc2.weight must be [{num_classes}, {hidden}], got {s2:?}"
                )));
            }
            let fc2_weight = Tensor::from_vec(s2, d2)?;
            let fc2_bias = optional_bias(weights, "fc2.bias", num_classes)?;

            return Ok(Self {
                head: Some(ClassifierHead::Mlp {
                    fc1_weight,
                    fc1_bias,
                    fc2_weight,
                    fc2_bias,
                }),
            });
        }

        let (shape, data) = weights.tensor_f32("classifier.weight", MAX_CLASSIFIER_ELEMENTS)?;
        if shape != [num_classes, BLOCK_FEATURE_DIM] {
            return Err(OcrError::TensorShape(format!(
                "classifier.weight must be [{num_classes}, {BLOCK_FEATURE_DIM}], got {shape:?}"
            )));
        }
        let weight = Tensor::from_vec(shape, data)?;
        let bias = optional_bias(weights, "classifier.bias", num_classes)?;
        Ok(Self {
            head: Some(ClassifierHead::Linear { weight, bias }),
        })
    }

    /// Classifies every semantic block on `page` in reading order.
    #[must_use]
    pub fn classify_page(&self, page: &TextPage) -> Vec<ClassifiedBlock> {
        let median_size = page_median_font_size(page);
        let bounds = effective_page_bounds(page);
        let mut out = Vec::new();
        self.visit_blocks(page, page.blocks(), bounds, median_size, &mut out);
        out
    }

    fn visit_blocks(
        &self,
        page: &TextPage,
        blocks: &[Block],
        bounds: Rect,
        median_size: f32,
        out: &mut Vec<ClassifiedBlock>,
    ) {
        for block in blocks {
            match &block.content {
                BlockContent::Structure(structure) => {
                    self.visit_blocks(page, &structure.children, bounds, median_size, out);
                }
                BlockContent::Grid(table) => {
                    let mut text = String::new();
                    for cell in &table.cells {
                        for inner in &cell.blocks {
                            if let BlockContent::Text(tb) = &inner.content {
                                append_block_text(page, tb, &mut text);
                            }
                        }
                    }
                    out.push(ClassifiedBlock {
                        kind: DocBlockKind::Table,
                        bbox: block.bbox,
                        confidence: 0.95,
                        text: text.trim().to_owned(),
                    });
                }
                BlockContent::Image(img) => {
                    let alt = img
                        .alternate
                        .as_deref()
                        .map(str::to_owned)
                        .unwrap_or_default();
                    out.push(ClassifiedBlock {
                        kind: DocBlockKind::Figure,
                        bbox: block.bbox,
                        confidence: 0.95,
                        text: alt,
                    });
                }
                BlockContent::Text(tb) => {
                    let text = block_text(page, tb);
                    if text.trim().is_empty() {
                        continue;
                    }
                    let features =
                        extract_block_features(page, tb, block.bbox, &text, bounds, median_size);
                    let (kind, confidence) =
                        self.predict(&features, tb, block.bbox, &text, bounds, median_size);
                    out.push(ClassifiedBlock {
                        kind,
                        bbox: block.bbox,
                        confidence,
                        text,
                    });
                }
                BlockContent::Vector(_) => {}
                _ => {}
            }
        }
    }

    fn predict(
        &self,
        features: &[f32; BLOCK_FEATURE_DIM],
        tb: &TextBlock,
        bbox: Rect,
        text: &str,
        bounds: Rect,
        median_size: f32,
    ) -> (DocBlockKind, f32) {
        if let Some(head) = &self.head
            && let Ok(pred) = run_classifier_head(head, features)
        {
            return pred;
        }
        classify_geometric(features, tb, bbox, text, bounds, median_size)
    }
}

fn optional_bias(
    weights: &SafetensorsFile,
    name: &str,
    expected_len: usize,
) -> Result<Option<Vec<f32>>, OcrError> {
    if weights.info(name).is_none() {
        return Ok(None);
    }
    let (shape, data) = weights.tensor_f32(name, MAX_CLASSIFIER_ELEMENTS)?;
    if shape != [expected_len] {
        return Err(OcrError::TensorShape(format!(
            "{name} must have shape [{expected_len}], got {shape:?}"
        )));
    }
    Ok(Some(data))
}

fn run_classifier_head(
    head: &ClassifierHead,
    features: &[f32; BLOCK_FEATURE_DIM],
) -> Result<(DocBlockKind, f32), OcrError> {
    let input = Tensor::from_vec(vec![1, BLOCK_FEATURE_DIM], features.to_vec())?;
    let logits = match head {
        ClassifierHead::Linear { weight, bias } => {
            linear(&input, weight, bias.as_deref(), MAX_CLASSIFIER_ELEMENTS)?
        }
        ClassifierHead::Mlp {
            fc1_weight,
            fc1_bias,
            fc2_weight,
            fc2_bias,
        } => {
            let mut hidden = linear(
                &input,
                fc1_weight,
                fc1_bias.as_deref(),
                MAX_CLASSIFIER_ELEMENTS,
            )?;
            apply_activation_in_place(&mut hidden, ActivationKind::Relu);
            linear(
                &hidden,
                fc2_weight,
                fc2_bias.as_deref(),
                MAX_CLASSIFIER_ELEMENTS,
            )?
        }
    };
    let probs = softmax_last_dim(&logits)?;
    let (best_idx, best_prob) = probs
        .as_slice()
        .iter()
        .copied()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .unwrap_or((2, 0.5));
    let kind = DocBlockKind::ALL
        .get(best_idx)
        .copied()
        .unwrap_or(DocBlockKind::Paragraph);
    Ok((kind, best_prob.clamp(0.0, 1.0)))
}

fn classify_geometric(
    features: &[f32; BLOCK_FEATURE_DIM],
    tb: &TextBlock,
    bbox: Rect,
    text: &str,
    bounds: Rect,
    median_size: f32,
) -> (DocBlockKind, f32) {
    let trimmed = text.trim();
    let page_h = bounds.height().max(1.0);
    let y_rel_top = (bbox.y0 - bounds.y0) / page_h;
    let y_rel_bottom = (bbox.y1 - bounds.y0) / page_h;
    let rel_size = features[4];
    let bold_ratio = features[5];
    let math_density = features[8];
    let is_list_prefix = features[9] > 0.5;
    let is_caption_prefix = features[10] > 0.5;
    let line_count = (tb.lines.end - tb.lines.start).max(1);

    if tb.role == TextRole::Header
        || (y_rel_top < 0.08 && line_count <= 2 && trimmed.len() <= 100 && rel_size <= 1.15)
    {
        return (DocBlockKind::PageHeader, 0.88);
    }
    if tb.role == TextRole::Footer
        || (y_rel_bottom > 0.92 && line_count <= 2 && trimmed.len() <= 100 && rel_size <= 1.15)
    {
        return (DocBlockKind::PageFooter, 0.88);
    }
    if tb.role == TextRole::Caption || is_caption_prefix {
        return (DocBlockKind::Caption, 0.90);
    }
    if math_density >= 0.14 && line_count <= 3 && trimmed.len() <= 160 {
        return (DocBlockKind::Formula, 0.84);
    }
    if tb.role == TextRole::ListItem || is_list_prefix {
        return (DocBlockKind::ListItem, 0.88);
    }
    if rel_size >= 1.45 && y_rel_top < 0.35 && line_count <= 3 && trimmed.len() <= 180 {
        return (DocBlockKind::Title, 0.92);
    }
    if matches!(tb.role, TextRole::Heading(_))
        || (line_count <= 2
            && trimmed.len() <= 140
            && (rel_size >= 1.15
                || (bold_ratio >= 0.7 && rel_size >= 0.98 && !trimmed.ends_with('.'))))
    {
        let conf = if rel_size >= 1.25 || median_size > 0.0 && bold_ratio >= 0.8 {
            0.88
        } else {
            0.80
        };
        return (DocBlockKind::Heading, conf);
    }
    (DocBlockKind::Paragraph, 0.85)
}

fn extract_block_features(
    page: &TextPage,
    tb: &TextBlock,
    bbox: Rect,
    text: &str,
    bounds: Rect,
    median_size: f32,
) -> [f32; BLOCK_FEATURE_DIM] {
    let page_w = bounds.width().max(1.0);
    let page_h = bounds.height().max(1.0);
    let lines = page.block_lines(tb);

    let mut total_chars = 0_usize;
    let mut bold_chars = 0_usize;
    let mut italic_chars = 0_usize;
    let mut mono_chars = 0_usize;
    let mut size_sum = 0.0_f32;

    for line in lines {
        for ch in page.line_chars(line) {
            if ch.c.is_whitespace() {
                continue;
            }
            total_chars += 1;
            size_sum += ch.size;
            if ch.style.contains(Style::BOLD) {
                bold_chars += 1;
            }
            if ch.style.contains(Style::ITALIC) {
                italic_chars += 1;
            }
            if ch.style.contains(Style::MONOSPACE) {
                mono_chars += 1;
            }
        }
    }

    let denom = total_chars.max(1) as f32;
    let avg_size = if total_chars > 0 {
        size_sum / denom
    } else {
        median_size
    };
    let math_chars = text.chars().filter(|&c| is_math_symbol(c)).count();
    let trimmed = text.trim();

    [
        ((bbox.x0 - bounds.x0) / page_w).clamp(0.0, 1.0),
        ((bbox.y0 - bounds.y0) / page_h).clamp(0.0, 1.0),
        (bbox.width() / page_w).clamp(0.0, 1.0),
        (bbox.height() / page_h).clamp(0.0, 1.0),
        (avg_size / median_size.max(1.0)).clamp(0.1, 5.0),
        bold_chars as f32 / denom,
        italic_chars as f32 / denom,
        mono_chars as f32 / denom,
        math_chars as f32 / denom,
        if has_list_prefix(trimmed) { 1.0 } else { 0.0 },
        if has_caption_prefix(trimmed) {
            1.0
        } else {
            0.0
        },
        (lines.len() as f32 / 10.0).clamp(0.0, 1.0),
    ]
}

fn is_math_symbol(c: char) -> bool {
    matches!(
        c,
        '=' | '+' | '^' | '±' | '×' | '÷' | '≤' | '≥' | '≠' | '≈' | '∑' | '∏' | '∫' | '√' | '∞'
            | '∂' | '∇' | '∈' | '∉' | '∀' | '∃' | 'α'..='ω' | 'Α'..='Ω'
    )
}

fn has_list_prefix(text: &str) -> bool {
    let Some(first) = text.chars().next() else {
        return false;
    };
    if matches!(
        first,
        '\u{2022}' | '\u{25E6}' | '\u{25AA}' | '\u{2023}' | '\u{2013}' | '\u{2014}'
    ) {
        return true;
    }
    if matches!(first, '-' | '*') && text.get(1..2) == Some(" ") {
        return true;
    }
    // Numbered items like `1. `, `2) `, `(a) `.
    let bytes = text.as_bytes();
    let digit_end = bytes
        .iter()
        .take(4)
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digit_end > 0
        && let Some(&sep) = bytes.get(digit_end)
        && matches!(sep, b'.' | b')')
        && bytes.get(digit_end + 1) == Some(&b' ')
    {
        return true;
    }
    bytes.len() >= 4
        && bytes[0] == b'('
        && bytes[1].is_ascii_alphanumeric()
        && bytes[2] == b')'
        && bytes[3] == b' '
}

fn has_caption_prefix(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    for prefix in [
        "figure ", "fig. ", "fig ", "table ", "tab. ", "chart ", "diagram ",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix)
            && rest.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn page_median_font_size(page: &TextPage) -> f32 {
    let mut sizes: Vec<f32> = page
        .lines()
        .iter()
        .map(|l| l.size)
        .filter(|&s| s > 0.0 && s.is_finite())
        .collect();
    if sizes.is_empty() {
        return 11.0;
    }
    sizes.sort_by(f32::total_cmp);
    sizes[sizes.len() / 2]
}

fn effective_page_bounds(page: &TextPage) -> Rect {
    let bounds = page.bounds();
    if bounds.is_valid() && !bounds.is_empty() && !bounds.is_infinite() {
        return bounds;
    }
    let mut union = Rect::INVALID;
    for block in page.blocks() {
        union = union.enclose(block.bbox);
    }
    if union.is_valid() && !union.is_empty() {
        union
    } else {
        Rect::new(0.0, 0.0, 612.0, 792.0)
    }
}

fn block_text(page: &TextPage, tb: &TextBlock) -> String {
    let mut out = String::new();
    append_block_text(page, tb, &mut out);
    out
}

fn append_block_text(page: &TextPage, tb: &TextBlock, out: &mut String) {
    for line in page.block_lines(tb) {
        let lt = page.line_text(line);
        let trimmed = lt.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(trimmed);
    }
}

// ===========================================================================
// 2. Vector Chart-to-Table Extractor (`E-41`)
// ===========================================================================

/// Type of vector chart recognized from a [`DisplayList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChartKind {
    /// Vertical bar chart aligned to an X axis baseline.
    Bar,
    /// Multi-vertex polyline trend chart.
    Line,
    /// Scatter plot of discrete geometric markers.
    Scatter,
}

/// Structured numeric table reconstructed from a vector chart on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedChartTable {
    /// Detected chart geometry kind.
    pub kind: ChartKind,
    /// Optional title detected immediately above the plot area.
    pub title: Option<String>,
    /// Bounding rectangle enclosing the detected chart axes and series.
    pub bbox: Rect,
    /// Column headers (for example `["Category", "Value"]` or `["X", "Y"]`).
    pub headers: Vec<String>,
    /// Extracted data rows formatted as strings.
    pub rows: Vec<Vec<String>>,
    /// Extraction confidence in `0.0..=1.0`.
    pub confidence: f32,
}

#[derive(Debug, Clone, Copy)]
struct Segment {
    p0: Point,
    p1: Point,
}

impl Segment {
    fn is_horizontal(self) -> bool {
        (self.p0.y - self.p1.y).abs() <= 1.5 && (self.p1.x - self.p0.x).abs() >= 25.0
    }

    fn is_vertical(self) -> bool {
        (self.p0.x - self.p1.x).abs() <= 1.5 && (self.p1.y - self.p0.y).abs() >= 25.0
    }

    fn x_min(self) -> f32 {
        self.p0.x.min(self.p1.x)
    }

    fn x_max(self) -> f32 {
        self.p0.x.max(self.p1.x)
    }

    fn y_min(self) -> f32 {
        self.p0.y.min(self.p1.y)
    }

    fn y_max(self) -> f32 {
        self.p0.y.max(self.p1.y)
    }
}

#[derive(Debug, Clone, Copy)]
struct AxisFrame {
    origin_x: f32,
    origin_y: f32,
    x_end: f32,
    y_top: f32,
}

impl AxisFrame {
    fn plot_rect(self) -> Rect {
        Rect::new(self.origin_x, self.y_top, self.x_end, self.origin_y)
    }
}

/// Extracts vector bar, line, and scatter charts from `list` and maps their geometry against
/// axis tick and category labels from `page` into structured numeric tables.
#[must_use]
pub fn extract_charts_from_display_list(
    list: &DisplayList,
    page: &TextPage,
) -> Vec<ExtractedChartTable> {
    let mut segments = Vec::new();
    let mut filled_rects = Vec::new();
    let mut polylines = Vec::new();
    let mut markers = Vec::new();

    for event in list.events() {
        match event {
            Event::StrokePath {
                path, transform, ..
            } => {
                collect_stroked_geometry(path, *transform, &mut segments, &mut polylines);
            }
            Event::FillPath {
                path, transform, ..
            } => {
                collect_filled_geometry(
                    path,
                    *transform,
                    &mut segments,
                    &mut filled_rects,
                    &mut markers,
                );
            }
            _ => {}
        }
    }

    let frames = detect_axis_frames(&segments);
    let mut charts = Vec::new();

    for frame in frames {
        let plot = frame.plot_rect();
        if plot.width() < 25.0 || plot.height() < 20.0 {
            continue;
        }
        let y_scale = fit_y_axis_scale(page, frame);
        let x_labels = collect_x_labels(page, frame);
        let title = find_chart_title(page, frame);

        // 1. Check for vertical bars seated on the X-axis baseline.
        let mut bars: Vec<Rect> = filled_rects
            .iter()
            .copied()
            .filter(|r| {
                r.x0 >= frame.origin_x - 3.0
                    && r.x1 <= frame.x_end + 3.0
                    && r.y0 >= frame.y_top - 4.0
                    && (r.y1 - frame.origin_y).abs() <= 4.0
                    && r.height() >= 2.0
                    && r.width() >= 2.0
                    && r.width() < plot.width() * 0.6
            })
            .collect();
        bars.sort_by(|a, b| a.x0.total_cmp(&b.x0));

        if bars.len() >= 2 {
            let mut rows = Vec::with_capacity(bars.len());
            for (idx, bar) in bars.iter().enumerate() {
                let cx = 0.5 * (bar.x0 + bar.x1);
                let label = nearest_x_label(&x_labels, cx, bar.width().max(24.0))
                    .unwrap_or_else(|| format!("Item {}", idx + 1));
                let val = y_scale.map_y(bar.y0);
                rows.push(vec![label, format_number(val)]);
            }
            let conf = if y_scale.is_fitted { 0.92 } else { 0.72 };
            charts.push(ExtractedChartTable {
                kind: ChartKind::Bar,
                title,
                bbox: expand_chart_bbox(plot, &x_labels),
                headers: vec!["Category".to_owned(), "Value".to_owned()],
                rows,
                confidence: conf,
            });
            continue;
        }

        // 2. Check for multi-point line series inside the plot area.
        let mut best_line: Option<&Vec<Point>> = None;
        for poly in &polylines {
            if poly.len() < 3 {
                continue;
            }
            let inside = poly.iter().all(|p| {
                p.x >= frame.origin_x - 3.0
                    && p.x <= frame.x_end + 3.0
                    && p.y >= frame.y_top - 3.0
                    && p.y <= frame.origin_y + 3.0
            });
            let monotonic_x = poly.windows(2).all(|w| w[1].x > w[0].x + 0.5);
            if inside && monotonic_x && best_line.is_none_or(|b| poly.len() > b.len()) {
                best_line = Some(poly);
            }
        }
        if let Some(poly) = best_line {
            let mut rows = Vec::with_capacity(poly.len());
            for (idx, pt) in poly.iter().enumerate() {
                let label = nearest_x_label(&x_labels, pt.x, plot.width() / poly.len() as f32)
                    .unwrap_or_else(|| format!("{}", idx + 1));
                let val = y_scale.map_y(pt.y);
                rows.push(vec![label, format_number(val)]);
            }
            let conf = if y_scale.is_fitted { 0.90 } else { 0.70 };
            charts.push(ExtractedChartTable {
                kind: ChartKind::Line,
                title,
                bbox: expand_chart_bbox(plot, &x_labels),
                headers: vec!["X".to_owned(), "Y".to_owned()],
                rows,
                confidence: conf,
            });
            continue;
        }

        // 3. Check for discrete scatter plot markers inside the plot area.
        let mut pts: Vec<Point> = markers
            .iter()
            .copied()
            .filter(|p| {
                p.x >= frame.origin_x + 1.0
                    && p.x <= frame.x_end - 1.0
                    && p.y >= frame.y_top + 1.0
                    && p.y <= frame.origin_y - 1.0
            })
            .collect();
        pts.sort_by(|a, b| a.x.total_cmp(&b.x));
        if pts.len() >= 3 {
            let x_scale = fit_x_axis_scale(page, frame);
            let mut rows = Vec::with_capacity(pts.len());
            for pt in &pts {
                let xv = x_scale.map_x(pt.x);
                let yv = y_scale.map_y(pt.y);
                rows.push(vec![format_number(xv), format_number(yv)]);
            }
            let conf = if y_scale.is_fitted && x_scale.is_fitted {
                0.88
            } else {
                0.68
            };
            charts.push(ExtractedChartTable {
                kind: ChartKind::Scatter,
                title,
                bbox: expand_chart_bbox(plot, &x_labels),
                headers: vec!["X".to_owned(), "Y".to_owned()],
                rows,
                confidence: conf,
            });
        }
    }

    charts
}

fn collect_stroked_geometry(
    path: &Path,
    transform: Matrix,
    segments: &mut Vec<Segment>,
    polylines: &mut Vec<Vec<Point>>,
) {
    let mut current_poly: Vec<Point> = Vec::new();
    let mut start: Option<Point> = None;
    for seg in path.segments() {
        match *seg {
            PathSegment::MoveTo(p) => {
                flush_polyline(&mut current_poly, segments, polylines);
                let tp = transform.transform_point(p);
                start = Some(tp);
                current_poly.push(tp);
            }
            PathSegment::LineTo(p) => {
                let tp = transform.transform_point(p);
                current_poly.push(tp);
            }
            PathSegment::CurveTo(_, _, end) => {
                let tp = transform.transform_point(end);
                current_poly.push(tp);
            }
            PathSegment::Close => {
                if let Some(s) = start {
                    current_poly.push(s);
                }
                flush_polyline(&mut current_poly, segments, polylines);
            }
        }
    }
    flush_polyline(&mut current_poly, segments, polylines);
}

fn flush_polyline(
    poly: &mut Vec<Point>,
    segments: &mut Vec<Segment>,
    polylines: &mut Vec<Vec<Point>>,
) {
    if poly.len() == 2 {
        segments.push(Segment {
            p0: poly[0],
            p1: poly[1],
        });
    } else if poly.len() >= 3 {
        // Also emit individual straight axis segments from L-shaped axes drawn as 3-point paths.
        for pair in poly.windows(2) {
            segments.push(Segment {
                p0: pair[0],
                p1: pair[1],
            });
        }
        polylines.push(std::mem::take(poly));
    }
    poly.clear();
}

fn collect_filled_geometry(
    path: &Path,
    transform: Matrix,
    segments: &mut Vec<Segment>,
    rects: &mut Vec<Rect>,
    markers: &mut Vec<Point>,
) {
    let transformed = path.transformed(transform);
    let bounds = transformed.bounds();
    if !bounds.is_valid() || bounds.is_empty() {
        return;
    }
    // Thin filled rectangles act as axis rules in many PDF generators.
    if bounds.height() <= 2.5 && bounds.width() >= 25.0 {
        let mid_y = 0.5 * (bounds.y0 + bounds.y1);
        segments.push(Segment {
            p0: Point::new(bounds.x0, mid_y),
            p1: Point::new(bounds.x1, mid_y),
        });
        return;
    }
    if bounds.width() <= 2.5 && bounds.height() >= 25.0 {
        let mid_x = 0.5 * (bounds.x0 + bounds.x1);
        segments.push(Segment {
            p0: Point::new(mid_x, bounds.y0),
            p1: Point::new(mid_x, bounds.y1),
        });
        return;
    }
    if bounds.width() <= 10.0 && bounds.height() <= 10.0 {
        markers.push(Point::new(
            0.5 * (bounds.x0 + bounds.x1),
            0.5 * (bounds.y0 + bounds.y1),
        ));
    }
    rects.push(bounds);
}

fn detect_axis_frames(segments: &[Segment]) -> Vec<AxisFrame> {
    let horizontals: Vec<Segment> = segments
        .iter()
        .copied()
        .filter(|s| s.is_horizontal())
        .collect();
    let verticals: Vec<Segment> = segments
        .iter()
        .copied()
        .filter(|s| s.is_vertical())
        .collect();
    let mut frames = Vec::new();

    for h in &horizontals {
        let hy = 0.5 * (h.p0.y + h.p1.y);
        for v in &verticals {
            let vx = 0.5 * (v.p0.x + v.p1.x);
            let touches_origin = (vx - h.x_min()).abs() <= 6.0 && (hy - v.y_max()).abs() <= 6.0;
            if !touches_origin {
                continue;
            }
            let candidate = AxisFrame {
                origin_x: vx,
                origin_y: hy,
                x_end: h.x_max(),
                y_top: v.y_min(),
            };
            let duplicate = frames.iter().any(|existing: &AxisFrame| {
                (existing.origin_x - candidate.origin_x).abs() < 8.0
                    && (existing.origin_y - candidate.origin_y).abs() < 8.0
            });
            if !duplicate {
                frames.push(candidate);
            }
        }
    }
    frames
}

struct LinearAxisScale {
    /// Value = `slope * coord + intercept`.
    slope: f64,
    intercept: f64,
    is_fitted: bool,
}

impl LinearAxisScale {
    fn map_y(&self, y: f32) -> f64 {
        self.slope * f64::from(y) + self.intercept
    }

    fn map_x(&self, x: f32) -> f64 {
        self.slope * f64::from(x) + self.intercept
    }
}

fn fit_y_axis_scale(page: &TextPage, frame: AxisFrame) -> LinearAxisScale {
    let mut samples: Vec<(f64, f64)> = Vec::new();
    for line in page.lines() {
        let b = line.bbox;
        let cy = 0.5 * (b.y0 + b.y1);
        if b.x1 <= frame.origin_x + 4.0
            && frame.origin_x - b.x1 <= 60.0
            && cy >= frame.y_top - 10.0
            && cy <= frame.origin_y + 10.0
        {
            let txt = page.line_text(line);
            if let Some(val) = parse_axis_number(&txt) {
                samples.push((f64::from(cy), val));
            }
        }
    }
    if let Some((slope, intercept)) = linear_least_squares(&samples) {
        return LinearAxisScale {
            slope,
            intercept,
            is_fitted: true,
        };
    }
    // Fallback: normalize height 0..100 from bottom to top.
    let span = f64::from((frame.origin_y - frame.y_top).max(1.0));
    let slope = -100.0 / span;
    let intercept = -slope * f64::from(frame.origin_y);
    LinearAxisScale {
        slope,
        intercept,
        is_fitted: false,
    }
}

fn fit_x_axis_scale(page: &TextPage, frame: AxisFrame) -> LinearAxisScale {
    let mut samples: Vec<(f64, f64)> = Vec::new();
    for line in page.lines() {
        let b = line.bbox;
        let cx = 0.5 * (b.x0 + b.x1);
        if b.y0 >= frame.origin_y - 2.0
            && b.y0 - frame.origin_y <= 30.0
            && cx >= frame.origin_x - 10.0
            && cx <= frame.x_end + 10.0
        {
            let txt = page.line_text(line);
            if let Some(val) = parse_axis_number(&txt) {
                samples.push((f64::from(cx), val));
            }
        }
    }
    if let Some((slope, intercept)) = linear_least_squares(&samples) {
        return LinearAxisScale {
            slope,
            intercept,
            is_fitted: true,
        };
    }
    let span = f64::from((frame.x_end - frame.origin_x).max(1.0));
    let slope = 100.0 / span;
    let intercept = -slope * f64::from(frame.origin_x);
    LinearAxisScale {
        slope,
        intercept,
        is_fitted: false,
    }
}

fn linear_least_squares(samples: &[(f64, f64)]) -> Option<(f64, f64)> {
    if samples.len() < 2 {
        return None;
    }
    let n = samples.len() as f64;
    let mean_x = samples.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let mean_y = samples.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in samples {
        let dx = x - mean_x;
        num += dx * (y - mean_y);
        den += dx * dx;
    }
    if den.abs() < 1e-9 {
        return None;
    }
    let slope = num / den;
    let intercept = mean_y - slope * mean_x;
    Some((slope, intercept))
}

fn collect_x_labels(page: &TextPage, frame: AxisFrame) -> Vec<(f32, Rect, String)> {
    let mut out = Vec::new();
    for line in page.lines() {
        let b = line.bbox;
        if b.y0 < frame.origin_y - 2.0 || b.y0 - frame.origin_y > 32.0 {
            continue;
        }
        let words: Vec<std::ops::Range<u32>> = page.words(line).collect();
        if words.len() > 1 && b.width() > (frame.x_end - frame.origin_x) * 0.45 {
            // Multiple category labels laid out on a single baseline beneath the X axis.
            for range in words {
                let chars = &page.chars()[range.start as usize..range.end as usize];
                let mut wb = Rect::INVALID;
                let mut label = String::new();
                for ch in chars {
                    wb = wb.enclose(ch.quad.bounds());
                    label.push(ch.c);
                }
                let cx = 0.5 * (wb.x0 + wb.x1);
                if cx >= frame.origin_x - 16.0 && cx <= frame.x_end + 16.0 {
                    out.push((cx, wb, label));
                }
            }
        } else {
            let cx = 0.5 * (b.x0 + b.x1);
            let txt = page.line_text(line).trim().to_owned();
            if !txt.is_empty() && cx >= frame.origin_x - 16.0 && cx <= frame.x_end + 16.0 {
                out.push((cx, b, txt));
            }
        }
    }
    out
}

fn nearest_x_label(labels: &[(f32, Rect, String)], x: f32, max_dist: f32) -> Option<String> {
    labels
        .iter()
        .min_by(|a, b| (a.0 - x).abs().total_cmp(&(b.0 - x).abs()))
        .filter(|(lx, _, _)| (*lx - x).abs() <= max_dist.max(20.0))
        .map(|(_, _, text)| text.clone())
}

fn find_chart_title(page: &TextPage, frame: AxisFrame) -> Option<String> {
    let plot_cx = 0.5 * (frame.origin_x + frame.x_end);
    page.lines()
        .iter()
        .filter(|line| {
            let b = line.bbox;
            let cx = 0.5 * (b.x0 + b.x1);
            b.y1 <= frame.y_top + 4.0
                && frame.y_top - b.y1 <= 45.0
                && (cx - plot_cx).abs() <= (frame.x_end - frame.origin_x) * 0.6
        })
        .min_by(|a, b| (frame.y_top - a.bbox.y1).total_cmp(&(frame.y_top - b.bbox.y1)))
        .map(|line| page.line_text(line).trim().to_owned())
        .filter(|t| !t.is_empty())
}

fn expand_chart_bbox(plot: Rect, labels: &[(f32, Rect, String)]) -> Rect {
    labels
        .iter()
        .fold(plot, |acc, (_, rect, _)| acc.enclose(*rect))
}

fn parse_axis_number(text: &str) -> Option<f64> {
    let cleaned: String = text
        .trim()
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    cleaned.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn format_number(value: f64) -> String {
    let rounded = (value * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        format!("{}", rounded.round() as i64)
    } else {
        format!("{rounded:.2}")
    }
}

// ===========================================================================
// 3. Form & Invoice Key-Value Extractor (`E-44`)
// ===========================================================================

/// One extracted `(key, value)` field pair from a form or invoice page.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyValuePair {
    /// Normalized field label or key name.
    pub key: String,
    /// Extracted field value text.
    pub value: String,
    /// Bounding box of the key label in page space.
    pub key_bbox: Rect,
    /// Bounding box of the value text in page space.
    pub value_bbox: Rect,
    /// Extraction confidence in `0.0..=1.0`.
    pub confidence: f32,
}

/// Extracts structured key-value pairs from a form or invoice [`TextPage`].
///
/// Combines three complementary layout detectors:
/// 1. Inline `Key: Value` pairs within a single line (supporting full-width `：` and multi-pair
///    lines separated by wide horizontal gaps).
/// 2. Aligned two-column horizontal `Label    Value` rows on the same baseline.
/// 3. Stacked label-above-value form boxes.
#[must_use]
pub fn extract_key_value_pairs(page: &TextPage) -> Vec<KeyValuePair> {
    let lines = page.lines();
    let mut pairs = Vec::new();
    let mut consumed_lines = vec![false; lines.len()];

    // Strategy 1: Inline `Key: Value` pairs (splitting wide multi-column segments first).
    for (idx, line) in lines.iter().enumerate() {
        let segments = split_line_into_columns(page, line);
        let mut found_in_line = false;
        for seg in &segments {
            if let Some(pair) = parse_inline_kv(seg) {
                pairs.push(pair);
                found_in_line = true;
            }
        }
        // If a single line was split into two columns where the left column is a label and the
        // right column is its value, capture it directly.
        if !found_in_line
            && segments.len() == 2
            && let Some(pair) = try_column_pair(&segments[0], &segments[1])
        {
            pairs.push(pair);
            found_in_line = true;
        }
        if found_in_line {
            consumed_lines[idx] = true;
        }
    }

    // Strategy 2: Two separate lines on the same baseline (left label, right value).
    for (i, left) in lines.iter().enumerate() {
        if consumed_lines[i] {
            continue;
        }
        let left_text = page.line_text(left).trim().to_owned();
        if left_text.is_empty() || !looks_like_field_label(&left_text, line_is_bold(page, left)) {
            continue;
        }
        let left_cy = 0.5 * (left.bbox.y0 + left.bbox.y1);
        let mut best_right: Option<(usize, f32)> = None;
        for (j, right) in lines.iter().enumerate() {
            if i == j || consumed_lines[j] {
                continue;
            }
            let right_cy = 0.5 * (right.bbox.y0 + right.bbox.y1);
            let same_row = (left_cy - right_cy).abs() <= left.size.max(8.0) * 0.6;
            let gap = right.bbox.x0 - left.bbox.x1;
            if same_row
                && gap >= left.size.max(6.0) * 0.8
                && gap <= 350.0
                && best_right.is_none_or(|(_, best_gap)| gap < best_gap)
            {
                best_right = Some((j, gap));
            }
        }
        if let Some((j, _)) = best_right {
            let right = &lines[j];
            let right_text = page.line_text(right).trim().to_owned();
            if !right_text.is_empty() {
                let key = clean_key(&left_text);
                let conf = if left_text.ends_with(':') || left_text.ends_with('：') {
                    0.90
                } else {
                    0.82
                };
                pairs.push(KeyValuePair {
                    key,
                    value: right_text,
                    key_bbox: left.bbox,
                    value_bbox: right.bbox,
                    confidence: conf,
                });
                consumed_lines[i] = true;
                consumed_lines[j] = true;
            }
        }
    }

    // Strategy 3: Label-above-value stacked boxes.
    for (i, upper) in lines.iter().enumerate() {
        if consumed_lines[i] {
            continue;
        }
        let upper_text = page.line_text(upper).trim().to_owned();
        if upper_text.is_empty() || upper_text.len() > 48 {
            continue;
        }
        let upper_is_label = upper_text.ends_with(':')
            || upper_text.ends_with('：')
            || is_uppercase_label(&upper_text)
            || (line_is_bold(page, upper) && upper_text.split_whitespace().count() <= 4);
        if !upper_is_label {
            continue;
        }
        let line_h = upper.bbox.height().max(upper.size).max(8.0);
        let mut best_below: Option<(usize, f32)> = None;
        for (j, lower) in lines.iter().enumerate() {
            if i == j || consumed_lines[j] {
                continue;
            }
            let dy = lower.bbox.y0 - upper.bbox.y1;
            let dx = (lower.bbox.x0 - upper.bbox.x0).abs();
            if dy >= -1.0
                && dy <= line_h * 1.8
                && dx <= upper.size.max(10.0) * 1.5
                && best_below.is_none_or(|(_, best_dy)| dy < best_dy)
            {
                best_below = Some((j, dy));
            }
        }
        if let Some((j, _)) = best_below {
            let lower = &lines[j];
            let lower_text = page.line_text(lower).trim().to_owned();
            if !lower_text.is_empty() && !is_uppercase_label(&lower_text) {
                pairs.push(KeyValuePair {
                    key: clean_key(&upper_text),
                    value: lower_text,
                    key_bbox: upper.bbox,
                    value_bbox: lower.bbox,
                    confidence: 0.78,
                });
                consumed_lines[i] = true;
                consumed_lines[j] = true;
            }
        }
    }

    pairs.sort_by(|a, b| {
        a.key_bbox
            .y0
            .total_cmp(&b.key_bbox.y0)
            .then_with(|| a.key_bbox.x0.total_cmp(&b.key_bbox.x0))
    });
    pairs
}

struct LineSegment {
    text: String,
    chars: Vec<(char, Rect)>,
    bbox: Rect,
    is_bold: bool,
}

fn split_line_into_columns(page: &TextPage, line: &Line) -> Vec<LineSegment> {
    let chars = page.line_chars(line);
    if chars.is_empty() {
        return Vec::new();
    }
    let gap_threshold = line.size.max(8.0) * 2.2;
    let mut groups: Vec<Vec<(char, Rect, bool)>> = vec![Vec::new()];
    let mut prev_x1: Option<f32> = None;

    for ch in chars {
        let cb = ch.quad.bounds();
        if let Some(px1) = prev_x1
            && !ch.c.is_whitespace()
            && cb.x0 - px1 >= gap_threshold
            && groups.last().is_some_and(|g| !g.is_empty())
        {
            groups.push(Vec::new());
        }
        if let Some(last) = groups.last_mut() {
            last.push((ch.c, cb, ch.style.contains(Style::BOLD)));
        }
        if !ch.c.is_whitespace() {
            prev_x1 = Some(cb.x1);
        }
    }

    groups
        .into_iter()
        .filter_map(|group| {
            let mut text = String::new();
            let mut pairs = Vec::new();
            let mut bbox = Rect::INVALID;
            let mut bold_n = 0_usize;
            let mut non_ws = 0_usize;
            for (c, r, bold) in group {
                text.push(c);
                pairs.push((c, r));
                if !c.is_whitespace() {
                    bbox = bbox.enclose(r);
                    non_ws += 1;
                    if bold {
                        bold_n += 1;
                    }
                }
            }
            if non_ws == 0 || !bbox.is_valid() {
                return None;
            }
            Some(LineSegment {
                text,
                chars: pairs,
                bbox,
                is_bold: bold_n * 2 >= non_ws,
            })
        })
        .collect()
}

fn parse_inline_kv(seg: &LineSegment) -> Option<KeyValuePair> {
    let colon_idx = seg
        .chars
        .iter()
        .position(|(c, _)| matches!(c, ':' | '：'))?;
    let key_raw: String = seg.chars[..colon_idx].iter().map(|(c, _)| *c).collect();
    let val_raw: String = seg.chars[colon_idx + 1..].iter().map(|(c, _)| *c).collect();
    let key = key_raw.trim();
    let val = val_raw.trim();
    if key.is_empty() || val.is_empty() || key.len() > 64 {
        return None;
    }
    // Reject URLs (`http://`, `https://`, `mailto:`).
    let key_lower = key.to_ascii_lowercase();
    if matches!(key_lower.as_str(), "http" | "https" | "ftp" | "mailto") || val.starts_with("//") {
        return None;
    }

    let mut key_bbox = Rect::INVALID;
    for (c, r) in &seg.chars[..=colon_idx] {
        if !c.is_whitespace() {
            key_bbox = key_bbox.enclose(*r);
        }
    }
    let mut value_bbox = Rect::INVALID;
    for (c, r) in &seg.chars[colon_idx + 1..] {
        if !c.is_whitespace() {
            value_bbox = value_bbox.enclose(*r);
        }
    }
    if !key_bbox.is_valid() {
        key_bbox = seg.bbox;
    }
    if !value_bbox.is_valid() {
        value_bbox = seg.bbox;
    }

    Some(KeyValuePair {
        key: key.to_owned(),
        value: val.to_owned(),
        key_bbox,
        value_bbox,
        confidence: 0.94,
    })
}

fn try_column_pair(left: &LineSegment, right: &LineSegment) -> Option<KeyValuePair> {
    let left_trimmed = left.text.trim();
    let right_trimmed = right.text.trim();
    if left_trimmed.is_empty() || right_trimmed.is_empty() {
        return None;
    }
    if !looks_like_field_label(left_trimmed, left.is_bold) {
        return None;
    }
    let conf = if left_trimmed.ends_with(':') || left_trimmed.ends_with('：') {
        0.90
    } else {
        0.84
    };
    Some(KeyValuePair {
        key: clean_key(left_trimmed),
        value: right_trimmed.to_owned(),
        key_bbox: left.bbox,
        value_bbox: right.bbox,
        confidence: conf,
    })
}

fn line_is_bold(page: &TextPage, line: &Line) -> bool {
    let mut bold = 0_usize;
    let mut total = 0_usize;
    for ch in page.line_chars(line) {
        if !ch.c.is_whitespace() {
            total += 1;
            if ch.style.contains(Style::BOLD) {
                bold += 1;
            }
        }
    }
    total > 0 && bold * 2 >= total
}

fn looks_like_field_label(text: &str, is_bold: bool) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 48 {
        return false;
    }
    if trimmed.ends_with(':') || trimmed.ends_with('：') || is_bold || is_uppercase_label(trimmed)
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    const KEYWORDS: [&str; 14] = [
        "invoice", "total", "subtotal", "tax", "amount", "balance", "date", "due", "customer",
        "account", "order", "number", "address", "name",
    ];
    trimmed.split_whitespace().count() <= 4 && KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn is_uppercase_label(text: &str) -> bool {
    let letters: Vec<char> = text.chars().filter(|c| c.is_alphabetic()).collect();
    letters.len() >= 3
        && letters.len() <= 40
        && letters.iter().all(|c| c.is_uppercase())
        && text.split_whitespace().count() <= 5
}

fn clean_key(raw: &str) -> String {
    raw.trim().trim_end_matches([':', '：']).trim().to_owned()
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<DocBlockKind>();
    assert_shared::<ClassifiedBlock>();
    assert_shared::<LayoutClassifier>();
    assert_shared::<ChartKind>();
    assert_shared::<ExtractedChartTable>();
    assert_shared::<KeyValuePair>();
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use rupdf_core::CancelToken;
    use rupdf_display::{
        DisplayListBuilder, FillRule, GlyphDrawing, GlyphProgram, Paint, StrokeStyle, Text,
        TextFont, TextSpan,
    };
    use rupdf_font::{GlyphId, WritingMode};
    use rupdf_stext::StextOptions;

    use super::*;
    use crate::model::{SafetensorsEntry, TensorDType, serialize_safetensors};

    struct TestGlyphProgram {
        name: &'static str,
    }

    impl GlyphProgram for TestGlyphProgram {
        fn name(&self) -> &'static str {
            self.name
        }

        fn glyph_bounds(&self, _glyph: GlyphId) -> Rect {
            Rect::new(0.0, -0.2, 0.55, 0.8)
        }

        fn glyph(&self, _glyph: GlyphId) -> Option<GlyphDrawing> {
            None
        }
    }

    fn push_text(
        builder: &mut DisplayListBuilder,
        text_str: &str,
        x: f32,
        y: f32,
        size: f32,
        bold: bool,
    ) {
        let program: Arc<dyn GlyphProgram> = Arc::new(TestGlyphProgram {
            name: if bold { "Helvetica-Bold" } else { "Helvetica" },
        });
        let matrix = Matrix::new(size, 0.0, 0.0, -size, 0.0, 0.0);
        let mut span = TextSpan::new(TextFont::Program(program), matrix, WritingMode::Horizontal);
        let mut cx = x;
        let mut buf = [0_u8; 4];
        for ch in text_str.chars() {
            let s = ch.encode_utf8(&mut buf);
            let code = u32::from(ch);
            span.push(Some(GlyphId(code)), Point::new(cx, y), 0.55, code, s);
            cx += 0.55 * size;
        }
        builder.push(Event::FillText {
            text: Arc::new(Text { spans: vec![span] }),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
    }

    #[test]
    fn geometric_and_neural_layout_classifiers_label_blocks() {
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 600.0, 800.0));
        push_text(&mut b, "Journal of Pure Rust", 50.0, 28.0, 9.0, false);
        push_text(&mut b, "Vector Layout Intelligence", 50.0, 95.0, 22.0, true);
        push_text(&mut b, "1. Introduction", 50.0, 145.0, 14.0, true);
        push_text(
            &mut b,
            "This body paragraph explains the architecture in detail.",
            50.0,
            185.0,
            11.0,
            false,
        );
        push_text(&mut b, "- First bullet item", 60.0, 225.0, 11.0, false);
        push_text(
            &mut b,
            "Figure 1: System overview",
            50.0,
            270.0,
            10.0,
            false,
        );
        push_text(&mut b, "∑ α + β = √γ", 50.0, 320.0, 11.0, false);
        push_text(&mut b, "Page 1", 280.0, 775.0, 9.0, false);

        let list = b.finish();
        let page =
            TextPage::from_display_list(&list, &StextOptions::semantic(), &CancelToken::new())
                .expect("text page");

        let clf = LayoutClassifier::new();
        let classified = clf.classify_page(&page);
        let kinds: Vec<DocBlockKind> = classified.iter().map(|c| c.kind).collect();
        assert!(
            kinds.contains(&DocBlockKind::PageHeader),
            "kinds: {kinds:?}"
        );
        assert!(kinds.contains(&DocBlockKind::Title), "kinds: {kinds:?}");
        assert!(kinds.contains(&DocBlockKind::Heading), "kinds: {kinds:?}");
        assert!(kinds.contains(&DocBlockKind::Paragraph), "kinds: {kinds:?}");
        assert!(kinds.contains(&DocBlockKind::ListItem), "kinds: {kinds:?}");
        assert!(kinds.contains(&DocBlockKind::Caption), "kinds: {kinds:?}");
        assert!(kinds.contains(&DocBlockKind::Formula), "kinds: {kinds:?}");
        assert!(
            kinds.contains(&DocBlockKind::PageFooter),
            "kinds: {kinds:?}"
        );

        // Verify optional Safetensors linear head overrides predictions cleanly.
        let weights = vec![0.0_f32; DocBlockKind::ALL.len() * LayoutClassifier::feature_dim()];
        let mut bias = vec![0.0_f32; DocBlockKind::ALL.len()];
        bias[1] = 10.0; // Strongly favor `DocBlockKind::Heading`
        let w_bytes: Vec<u8> = weights.iter().flat_map(|v| v.to_le_bytes()).collect();
        let b_bytes: Vec<u8> = bias.iter().flat_map(|v| v.to_le_bytes()).collect();
        let st_bytes = serialize_safetensors(
            &[
                SafetensorsEntry {
                    name: "classifier.weight",
                    dtype: TensorDType::F32,
                    shape: &[DocBlockKind::ALL.len(), LayoutClassifier::feature_dim()],
                    bytes: &w_bytes,
                },
                SafetensorsEntry {
                    name: "classifier.bias",
                    dtype: TensorDType::F32,
                    shape: &[DocBlockKind::ALL.len()],
                    bytes: &b_bytes,
                },
            ],
            &BTreeMap::new(),
        )
        .expect("serialize safetensors");
        let st = SafetensorsFile::parse(Arc::from(st_bytes)).expect("parse safetensors");
        let neural_clf = LayoutClassifier::from_safetensors(&st).expect("load head");
        let neural_out = neural_clf.classify_page(&page);
        assert!(!neural_out.is_empty());
        assert!(
            neural_out
                .iter()
                .all(|c| c.kind == DocBlockKind::Heading && c.confidence > 0.99)
        );
    }

    #[test]
    fn extracts_bar_and_line_charts_from_display_list() {
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 500.0, 400.0));
        // Axes: origin (100, 300), X -> (400, 300), Y -> (100, 100) => 2px per unit (0..100).
        let mut x_axis = Path::new();
        x_axis
            .move_to(Point::new(100.0, 300.0))
            .line_to(Point::new(400.0, 300.0));
        b.push(Event::StrokePath {
            path: Arc::new(x_axis),
            style: Arc::new(StrokeStyle::default()),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
        let mut y_axis = Path::new();
        y_axis
            .move_to(Point::new(100.0, 100.0))
            .line_to(Point::new(100.0, 300.0));
        b.push(Event::StrokePath {
            path: Arc::new(y_axis),
            style: Arc::new(StrokeStyle::default()),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });

        // 3 vertical bars: values 25 (y0=250), 75 (y0=150), 50 (y0=200).
        for (x0, y0) in [(135.0, 250.0), (235.0, 150.0), (335.0, 200.0)] {
            let mut bar = Path::new();
            bar.rect(Rect::new(x0, y0, x0 + 30.0, 300.0));
            b.push(Event::FillPath {
                path: Arc::new(bar),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(0.2, 0.4, 0.8),
            });
        }

        // Title, Y ticks, and X category labels.
        push_text(&mut b, "Quarterly Revenue", 190.0, 82.0, 12.0, true);
        push_text(&mut b, "100", 68.0, 103.0, 9.0, false);
        push_text(&mut b, "50", 72.0, 203.0, 9.0, false);
        push_text(&mut b, "0", 78.0, 303.0, 9.0, false);
        push_text(&mut b, "Q1", 142.0, 316.0, 9.0, false);
        push_text(&mut b, "Q2", 242.0, 316.0, 9.0, false);
        push_text(&mut b, "Q3", 342.0, 316.0, 9.0, false);

        let list = b.finish();
        let page =
            TextPage::from_display_list(&list, &StextOptions::semantic(), &CancelToken::new())
                .expect("text page");
        let charts = extract_charts_from_display_list(&list, &page);
        assert_eq!(charts.len(), 1);
        let chart = &charts[0];
        assert_eq!(chart.kind, ChartKind::Bar);
        assert_eq!(chart.title.as_deref(), Some("Quarterly Revenue"));
        assert_eq!(chart.rows.len(), 3);
        assert_eq!(chart.rows[0][0], "Q1");
        assert_eq!(chart.rows[1][0], "Q2");
        assert_eq!(chart.rows[2][0], "Q3");
        let v0: f64 = chart.rows[0][1].parse().expect("numeric bar 0");
        let v1: f64 = chart.rows[1][1].parse().expect("numeric bar 1");
        let v2: f64 = chart.rows[2][1].parse().expect("numeric bar 2");
        assert!((v0 - 25.0).abs() < 2.0, "bar 0 value {v0}");
        assert!((v1 - 75.0).abs() < 2.0, "bar 1 value {v1}");
        assert!((v2 - 50.0).abs() < 2.0, "bar 2 value {v2}");

        // Also test a polyline chart.
        let mut lb = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 300.0));
        let mut lx = Path::new();
        lx.move_to(Point::new(60.0, 220.0))
            .line_to(Point::new(300.0, 220.0));
        let mut ly = Path::new();
        ly.move_to(Point::new(60.0, 60.0))
            .line_to(Point::new(60.0, 220.0));
        let mut series = Path::new();
        series
            .move_to(Point::new(80.0, 180.0))
            .line_to(Point::new(160.0, 140.0))
            .line_to(Point::new(240.0, 100.0));
        for p in [lx, ly, series] {
            lb.push(Event::StrokePath {
                path: Arc::new(p),
                style: Arc::new(StrokeStyle::default()),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        push_text(&mut lb, "0", 40.0, 223.0, 9.0, false);
        push_text(&mut lb, "160", 30.0, 63.0, 9.0, false);
        let llist = lb.finish();
        let lpage =
            TextPage::from_display_list(&llist, &StextOptions::semantic(), &CancelToken::new())
                .expect("line text page");
        let lcharts = extract_charts_from_display_list(&llist, &lpage);
        assert_eq!(lcharts.len(), 1);
        assert_eq!(lcharts[0].kind, ChartKind::Line);
        assert_eq!(lcharts[0].rows.len(), 3);
    }

    #[test]
    fn extracts_inline_two_column_and_stacked_invoice_key_value_pairs() {
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 600.0, 400.0));
        push_text(
            &mut b,
            "Invoice Number: INV-2026-042",
            40.0,
            60.0,
            11.0,
            false,
        );
        push_text(&mut b, "Total Due", 40.0, 100.0, 11.0, true);
        push_text(&mut b, "$1,250.00", 220.0, 100.0, 11.0, false);
        push_text(&mut b, "CUSTOMER NAME", 40.0, 150.0, 9.0, true);
        push_text(&mut b, "Ada Lovelace", 40.0, 164.0, 11.0, false);

        let list = b.finish();
        let page =
            TextPage::from_display_list(&list, &StextOptions::semantic(), &CancelToken::new())
                .expect("invoice page");
        let pairs = extract_key_value_pairs(&page);
        assert!(
            pairs
                .iter()
                .any(|p| p.key == "Invoice Number" && p.value == "INV-2026-042"),
            "missing inline pair: {pairs:?}"
        );
        assert!(
            pairs
                .iter()
                .any(|p| p.key == "Total Due" && p.value == "$1,250.00"),
            "missing two-column pair: {pairs:?}"
        );
        assert!(
            pairs
                .iter()
                .any(|p| p.key == "CUSTOMER NAME" && p.value == "Ada Lovelace"),
            "missing stacked pair: {pairs:?}"
        );
    }
}
