//! Interactive canvas annotation tools (`E-71`), alt-text inspector (`E-52`), and calibrated
//! measurement tools (`E-72`).
//!
//! All canvas drafts convert page-space pointer/pen coordinates (origin top-left, y down) into
//! real PDF user-space annotations via [`AnnotationEdit`], committing through [`DocumentTab`] so
//! chronological undo/redo snapshots and surgical tile invalidation stay intact.

use rupdf::Document;
use rupdf_core::{CancelToken, Point, Quad, Rect};
use rupdf_pdf::interactive::{
    AnnotationEdit, AnnotationKind, Appearances, Border, Color, DefaultAppearance, StampContent,
    StandardStamp, TextIcon,
};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::{Edit, File as PdfFile, ObjRef, Object, PdfString};
use rupdf_stext::{BlockContent, StextOptions, TextPage, TextRole};
use serde::{Deserialize, Serialize};

use crate::actions::CursorKind;
use crate::error::ViewerError;
use crate::panels::page_rect_to_pdf_rect;
use crate::tabs::DocumentTab;

/// Minimum dimension in points for point-placed annotations such as sticky notes or stamps.
const MIN_PLACED_SIZE_PT: f32 = 24.0;

/// Maximum vertical distance in points between an image and a nearby caption or text paragraph
/// when synthesizing a deterministic alt-text suggestion.
const CAPTION_PROXIMITY_PT: f32 = 64.0;

// =========================================================================
// 1. Interactive Canvas Annotation Tools (E-71)
// =========================================================================

/// Active interactive pointer/stylus tool on the document canvas.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CanvasTool {
    /// Navigate and pan the document viewport.
    #[default]
    Hand,
    /// Drag to select reading-order text.
    SelectText,
    /// Place a `FreeText` annotation box directly on the page.
    FreeText,
    /// Draw freehand ink strokes with optional stylus pressure samples.
    Ink,
    /// Highlight a rectangular or text-aligned area.
    Highlight,
    /// Underline a rectangular or text-aligned area.
    Underline,
    /// Strike through a rectangular or text-aligned area (`StrikeOut`).
    StrikeOut,
    /// Draw a rectangle (`Square`) shape annotation.
    Rectangle,
    /// Draw an ellipse (`Circle`) shape annotation.
    Ellipse,
    /// Draw a straight line annotation.
    Line,
    /// Place a standard rubber stamp annotation.
    Stamp,
    /// Place a sticky note (`Text`) annotation.
    StickyNote,
    /// Place a raster signature image as a PDF stamp appearance.
    SignatureImage,
    /// Measure calibrated Euclidean distance between two points.
    MeasureDistance,
    /// Measure calibrated polygon area and perimeter.
    MeasureArea,
    /// Drag a rectangular region for on-demand `OCR`.
    OcrRegion,
}

impl CanvasTool {
    /// All canvas tools in toolbar cycle order.
    pub const ALL: &'static [Self] = &[
        Self::Hand,
        Self::SelectText,
        Self::FreeText,
        Self::Ink,
        Self::Highlight,
        Self::Underline,
        Self::StrikeOut,
        Self::Rectangle,
        Self::Ellipse,
        Self::Line,
        Self::Stamp,
        Self::StickyNote,
        Self::SignatureImage,
        Self::MeasureDistance,
        Self::MeasureArea,
        Self::OcrRegion,
    ];

    /// Short display label for the toolbar and status announcements.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Hand => "Hand",
            Self::SelectText => "Select Text",
            Self::FreeText => "FreeText",
            Self::Ink => "Ink",
            Self::Highlight => "Highlight",
            Self::Underline => "Underline",
            Self::StrikeOut => "StrikeOut",
            Self::Rectangle => "Rectangle",
            Self::Ellipse => "Ellipse",
            Self::Line => "Line",
            Self::Stamp => "Stamp",
            Self::StickyNote => "Sticky Note",
            Self::SignatureImage => "Signature Image",
            Self::MeasureDistance => "Measure Distance",
            Self::MeasureArea => "Measure Area",
            Self::OcrRegion => "OCR Region",
        }
    }

    /// Suggested mouse cursor for this tool.
    #[must_use]
    pub const fn cursor(self) -> CursorKind {
        match self {
            Self::Hand => CursorKind::Default,
            Self::SelectText => CursorKind::Text,
            Self::FreeText
            | Self::Ink
            | Self::Highlight
            | Self::Underline
            | Self::StrikeOut
            | Self::Rectangle
            | Self::Ellipse
            | Self::Line
            | Self::Stamp
            | Self::StickyNote
            | Self::SignatureImage
            | Self::MeasureDistance
            | Self::MeasureArea
            | Self::OcrRegion => CursorKind::Crosshair,
        }
    }

    /// Returns `true` when this tool creates a PDF annotation on commit.
    #[must_use]
    pub const fn is_annotation_tool(self) -> bool {
        matches!(
            self,
            Self::FreeText
                | Self::Ink
                | Self::Highlight
                | Self::Underline
                | Self::StrikeOut
                | Self::Rectangle
                | Self::Ellipse
                | Self::Line
                | Self::Stamp
                | Self::StickyNote
                | Self::SignatureImage
        )
    }

    /// Returns `true` when this tool performs calibrated distance/area measurement.
    #[must_use]
    pub const fn is_measure_tool(self) -> bool {
        matches!(self, Self::MeasureDistance | Self::MeasureArea)
    }

    /// Advances to the next tool in [`Self::ALL`] order.
    #[must_use]
    pub fn next(self) -> Self {
        let idx = Self::ALL
            .iter()
            .position(|&candidate| candidate == self)
            .unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }
}

/// One freehand ink sample recorded in page space alongside normalized stylus pressure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InkSample {
    /// Sample position in page space (origin top-left, y down).
    pub point: Point,
    /// Normalized stylus pressure in `0.0..=1.0` (`0.5` for mouse/touch without pressure).
    pub pressure: f32,
}

impl InkSample {
    /// Creates a new ink sample with pressure clamped to `0.0..=1.0`.
    #[must_use]
    pub fn new(point: Point, pressure: f32) -> Self {
        let clamped = if pressure.is_finite() {
            pressure.clamp(0.0, 1.0)
        } else {
            0.5
        };
        Self {
            point,
            pressure: clamped,
        }
    }
}

/// Mutable interactive canvas annotation & drawing tool state owned per document tab.
#[derive(Debug, Clone)]
pub struct CanvasToolState {
    /// Currently selected canvas tool.
    pub active_tool: CanvasTool,
    /// Primary stroke or markup color (`/C`).
    pub stroke_color: Color,
    /// Optional interior fill color (`/IC`) for shapes.
    pub fill_color: Option<Color>,
    /// Base stroke width in PDF points.
    pub stroke_width: f32,
    /// Annotation opacity in `0.0..=1.0`.
    pub opacity: f32,
    /// Font size in points for `FreeText` annotations.
    pub font_size: f32,
    /// Standard PDF rubber stamp name (e.g. `"Approved"`, `"Draft"`, `"Confidential"`).
    pub stamp_name: String,
    /// Optional PNG/JPEG raster signature image bytes used by [`CanvasTool::SignatureImage`].
    pub signature_png: Option<Vec<u8>>,
    /// Default author metadata (`/T`) stamped onto newly created annotations.
    pub author: String,
    /// Draft text contents for `FreeText`, `StickyNote`, or markup comments.
    pub note_text: String,
    /// 0-based page index targeted by the in-progress drag or ink gesture.
    pub active_page: Option<usize>,
    /// In-progress pointer drag points in page space.
    pub drag_points: Vec<Point>,
    /// In-progress ink strokes with pressure samples in page space.
    pub ink_strokes: Vec<Vec<InkSample>>,
    /// Whether a pointer or stylus drag is currently active.
    pub is_drawing: bool,
}

impl Default for CanvasToolState {
    fn default() -> Self {
        Self {
            active_tool: CanvasTool::Hand,
            stroke_color: Color::Rgb([0.95, 0.78, 0.12]),
            fill_color: None,
            stroke_width: 2.0,
            opacity: 1.0,
            font_size: 12.0,
            stamp_name: StandardStamp::Approved.name().to_owned(),
            signature_png: None,
            author: "RuPDF User".to_owned(),
            note_text: String::new(),
            active_page: None,
            drag_points: Vec::new(),
            ink_strokes: Vec::new(),
            is_drawing: false,
        }
    }
}

impl CanvasToolState {
    /// Creates default canvas tool state in [`CanvasTool::Hand`] mode.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Switches to `tool` and clears any uncommitted in-progress draft.
    pub fn select_tool(&mut self, tool: CanvasTool) {
        self.active_tool = tool;
        self.cancel_draft();
    }

    /// Starts a pointer or stylus drag on `page` at page-space `point` with `pressure`.
    pub fn begin_drag(&mut self, page: usize, point: Point, pressure: f32) {
        if self.active_page != Some(page) {
            self.drag_points.clear();
            self.ink_strokes.clear();
        }
        self.active_page = Some(page);
        self.is_drawing = true;
        if self.active_tool == CanvasTool::Ink {
            self.ink_strokes.push(vec![InkSample::new(point, pressure)]);
        } else if self.active_tool == CanvasTool::MeasureArea {
            self.drag_points.push(point);
        } else {
            self.drag_points.clear();
            self.drag_points.push(point);
        }
    }

    /// Appends a movement sample to the active pointer or stylus drag.
    pub fn push_point(&mut self, point: Point, pressure: f32) {
        if !self.is_drawing {
            return;
        }
        if self.active_tool == CanvasTool::Ink {
            if let Some(stroke) = self.ink_strokes.last_mut() {
                stroke.push(InkSample::new(point, pressure));
            } else {
                self.ink_strokes.push(vec![InkSample::new(point, pressure)]);
            }
        } else {
            self.drag_points.push(point);
        }
    }

    /// Discards any active uncommitted drag or ink strokes.
    pub fn cancel_draft(&mut self) {
        self.active_page = None;
        self.drag_points.clear();
        self.ink_strokes.clear();
        self.is_drawing = false;
    }

    /// Returns `true` when there is at least one recorded drag point or ink stroke.
    #[must_use]
    pub fn has_draft(&self) -> bool {
        !self.drag_points.is_empty() || self.ink_strokes.iter().any(|s| !s.is_empty())
    }

    /// Computes the bounding rectangle of the active draft in page space, if any.
    #[must_use]
    pub fn draft_bounds_page_space(&self) -> Option<Rect> {
        let mut bounds = Rect::INVALID;
        for &pt in &self.drag_points {
            bounds = bounds.enclose_point(pt);
        }
        for stroke in &self.ink_strokes {
            for sample in stroke {
                bounds = bounds.enclose_point(sample.point);
            }
        }
        bounds.is_valid().then_some(bounds)
    }

    /// Finalizes the active drag and produces a [`CanvasDraftCommit`] ready to apply to a PDF
    /// document or measurement/OCR controller, clearing the active draft state.
    pub fn finish_drag(&mut self) -> Option<CanvasDraftCommit> {
        let page = self.active_page?;
        let raw_bounds = self.draft_bounds_page_space()?;
        let page_rect = ensure_non_degenerate_rect(raw_bounds, self.active_tool);
        let commit = CanvasDraftCommit {
            tool: self.active_tool,
            page,
            page_rect,
            points: std::mem::take(&mut self.drag_points),
            ink_strokes: std::mem::take(&mut self.ink_strokes),
            stroke_color: self.stroke_color,
            fill_color: self.fill_color,
            stroke_width: self.stroke_width.clamp(0.25, 64.0),
            opacity: self.opacity.clamp(0.0, 1.0),
            font_size: self.font_size.clamp(6.0, 144.0),
            author: self.author.clone(),
            contents: self.note_text.clone(),
            stamp_name: self.stamp_name.clone(),
            signature_png: self.signature_png.clone(),
        };
        self.active_page = None;
        self.is_drawing = false;
        Some(commit)
    }
}

fn ensure_non_degenerate_rect(bounds: Rect, tool: CanvasTool) -> Rect {
    let min_w = match tool {
        CanvasTool::FreeText => 120.0,
        CanvasTool::Stamp | CanvasTool::SignatureImage => 120.0,
        CanvasTool::StickyNote => MIN_PLACED_SIZE_PT,
        _ => 4.0,
    };
    let min_h = match tool {
        CanvasTool::FreeText => 32.0,
        CanvasTool::Stamp | CanvasTool::SignatureImage => 40.0,
        CanvasTool::StickyNote => MIN_PLACED_SIZE_PT,
        _ => 4.0,
    };
    let x1 = if bounds.width() < min_w {
        bounds.x0 + min_w
    } else {
        bounds.x1
    };
    let y1 = if bounds.height() < min_h {
        bounds.y0 + min_h
    } else {
        bounds.y1
    };
    Rect::new(bounds.x0, bounds.y0, x1, y1)
}

/// Completed pointer or stylus draft ready to be committed as a real PDF annotation or inspected
/// by measurement/`OCR` controllers.
#[derive(Debug, Clone)]
pub struct CanvasDraftCommit {
    /// Tool that produced this draft.
    pub tool: CanvasTool,
    /// Target 0-based page index.
    pub page: usize,
    /// Page-space bounding box (origin top-left, y down).
    pub page_rect: Rect,
    /// Recorded drag points in page space.
    pub points: Vec<Point>,
    /// Recorded ink strokes with pressure samples in page space.
    pub ink_strokes: Vec<Vec<InkSample>>,
    /// Primary stroke or highlight color.
    pub stroke_color: Color,
    /// Optional interior fill color.
    pub fill_color: Option<Color>,
    /// Base stroke width in points.
    pub stroke_width: f32,
    /// Annotation opacity (`0.0..=1.0`).
    pub opacity: f32,
    /// Font size in points (for `FreeText`).
    pub font_size: f32,
    /// Author metadata (`/T`).
    pub author: String,
    /// Annotation text contents (`/Contents`).
    pub contents: String,
    /// Rubber stamp name (for `Stamp`).
    pub stamp_name: String,
    /// Raster signature image bytes (for `SignatureImage`).
    pub signature_png: Option<Vec<u8>>,
}

impl CanvasDraftCommit {
    /// Human-readable history entry title for undo/redo snapshots.
    #[must_use]
    pub fn operation_name(&self) -> String {
        format!("Add {}", self.tool.label())
    }

    /// Converts this draft into a real PDF annotation on `file` using [`AnnotationEdit`] and
    /// regenerates its appearance stream, returning `(updated_file, annotation_ref)`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if [`Self::tool`] is not an annotation creation tool, if
    /// [`CanvasTool::SignatureImage`] has no image bytes, or if PDF annotation editing fails.
    pub fn apply_to_pdf(&self, file: &PdfFile) -> Result<(PdfFile, ObjRef), ViewerError> {
        let kind = match self.tool {
            CanvasTool::FreeText => AnnotationKind::FreeText,
            CanvasTool::Ink => AnnotationKind::Ink,
            CanvasTool::Highlight => AnnotationKind::Highlight,
            CanvasTool::Underline => AnnotationKind::Underline,
            CanvasTool::StrikeOut => AnnotationKind::StrikeOut,
            CanvasTool::Rectangle => AnnotationKind::Square,
            CanvasTool::Ellipse => AnnotationKind::Circle,
            CanvasTool::Line => AnnotationKind::Line,
            CanvasTool::Stamp | CanvasTool::SignatureImage => AnnotationKind::Stamp,
            CanvasTool::StickyNote => AnnotationKind::Text,
            _ => {
                return Err(ViewerError::InvalidState(format!(
                    "canvas tool {:?} does not create a PDF annotation",
                    self.tool
                )));
            }
        };

        let to_pdf = file.page(self.page)?.geometry(file).to_pdf();
        let pdf_rect = page_rect_to_pdf_rect(file, self.page, self.page_rect);

        let mut edit = Edit::new(file);
        let mut appearances = Appearances::new(LoaderOptions::default());
        let mut annot = AnnotationEdit::create(&mut edit, self.page, kind, pdf_rect)?;

        if !self.author.is_empty() {
            annot.set_author(&self.author);
        }
        if !self.contents.is_empty() {
            annot.set_contents(&self.contents);
        } else if self.tool == CanvasTool::FreeText {
            annot.set_contents("Note");
        }
        annot.set_color(Some(self.stroke_color));
        annot.set_interior_color(self.fill_color);
        annot.set_opacity(self.opacity);

        let effective_width = self.effective_stroke_width();
        annot.set_border(&Border::solid(effective_width));

        match self.tool {
            CanvasTool::FreeText => {
                let da = DefaultAppearance {
                    font: "Helv".to_owned(),
                    size: self.font_size,
                    color: self.stroke_color,
                };
                annot.set_default_appearance(&da);
            }
            CanvasTool::Ink => {
                let pdf_strokes: Vec<Vec<Point>> = self
                    .ink_strokes
                    .iter()
                    .filter(|stroke| !stroke.is_empty())
                    .map(|stroke| {
                        let mut pts: Vec<Point> = stroke
                            .iter()
                            .map(|sample| to_pdf.transform_point(sample.point))
                            .collect();
                        if pts.len() == 1 {
                            let p = pts[0];
                            pts.push(Point::new(p.x + 0.5, p.y + 0.5));
                        }
                        pts
                    })
                    .collect();
                let final_strokes = if pdf_strokes.is_empty() {
                    vec![vec![
                        Point::new(pdf_rect.x0, pdf_rect.y0),
                        Point::new(pdf_rect.x1, pdf_rect.y1),
                    ]]
                } else {
                    pdf_strokes
                };
                annot.set_ink(&final_strokes);
            }
            CanvasTool::Highlight | CanvasTool::Underline | CanvasTool::StrikeOut => {
                let quad = Quad {
                    ul: Point::new(pdf_rect.x0, pdf_rect.y1),
                    ur: Point::new(pdf_rect.x1, pdf_rect.y1),
                    ll: Point::new(pdf_rect.x0, pdf_rect.y0),
                    lr: Point::new(pdf_rect.x1, pdf_rect.y0),
                };
                annot.set_quads(&[quad]);
            }
            CanvasTool::Line => {
                let (p0, p1) = match (self.points.first(), self.points.last()) {
                    (Some(&start), Some(&end)) => {
                        (to_pdf.transform_point(start), to_pdf.transform_point(end))
                    }
                    _ => (
                        Point::new(pdf_rect.x0, pdf_rect.y0),
                        Point::new(pdf_rect.x1, pdf_rect.y1),
                    ),
                };
                annot.set_line(p0, p1);
            }
            CanvasTool::Stamp => {
                let stamp =
                    StandardStamp::from_name(&self.stamp_name).unwrap_or(StandardStamp::Approved);
                annot.set_stamp(&StampContent::Standard(stamp), &mut appearances)?;
            }
            CanvasTool::SignatureImage => {
                let Some(png) = &self.signature_png else {
                    return Err(ViewerError::InvalidState(
                        "no signature image configured for SignatureImage tool".to_owned(),
                    ));
                };
                annot.set_stamp(&StampContent::Image(png.clone()), &mut appearances)?;
            }
            CanvasTool::StickyNote => {
                annot.set_icon(TextIcon::Note.name());
            }
            CanvasTool::Rectangle | CanvasTool::Ellipse => {}
            _ => {}
        }

        let annot_id = annot.finish(&mut appearances)?;
        appearances.finish(&mut edit)?;
        Ok((edit.commit(), annot_id))
    }

    /// Commits this draft directly onto `tab`, preserving undo/redo history snapshots and
    /// performing surgical tile cache invalidation.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `tab` is not an unlocked PDF or annotation creation fails.
    pub fn commit_to_tab(
        &self,
        tab: &mut DocumentTab,
        cancel: &CancelToken,
    ) -> Result<ObjRef, ViewerError> {
        let file = tab
            .document
            .pdf_file()
            .ok_or_else(|| {
                ViewerError::InvalidState("active tab is not an editable PDF".to_owned())
            })?
            .clone();
        let (next_file, annot_id) = self.apply_to_pdf(&file)?;
        tab.commit_pdf_snapshot(self.operation_name(), next_file, cancel)?;
        Ok(annot_id)
    }

    fn effective_stroke_width(&self) -> f32 {
        if self.tool != CanvasTool::Ink || self.ink_strokes.is_empty() {
            return self.stroke_width;
        }
        let mut sum = 0.0_f32;
        let mut count = 0_usize;
        for stroke in &self.ink_strokes {
            for sample in stroke {
                sum += sample.pressure.clamp(0.0, 1.0);
                count += 1;
            }
        }
        if count == 0 {
            return self.stroke_width;
        }
        let avg_pressure = sum / count as f32;
        (self.stroke_width * (0.4 + 1.2 * avg_pressure)).clamp(0.5, 48.0)
    }
}

// =========================================================================
// 2. Alt-Text Inspector & Suggestion Editor (E-52)
// =========================================================================

/// One figure or raster image inspected for accessibility alternate text.
#[derive(Debug, Clone, PartialEq)]
pub struct AltTextItem {
    /// 0-based figure index in reading order on [`Self::page`].
    pub figure_index: usize,
    /// 0-based page index containing the figure.
    pub page: usize,
    /// Figure bounding rectangle in page space.
    pub bbox: Rect,
    /// Existing `/Alt` description from the document, if any.
    pub current_alt: Option<String>,
    /// Deterministic suggested description synthesized from image dimensions and nearby captions.
    pub suggested_alt: String,
    /// Whether the user has explicitly approved the active alt-text value.
    pub approved: bool,
}

/// Interactive accessibility alt-text inspector and suggestion editor panel (`E-52`).
#[derive(Debug, Clone, Default)]
pub struct AltTextPanel {
    /// Figures discovered on the inspected page.
    pub items: Vec<AltTextItem>,
    /// Selected index inside [`Self::items`].
    pub selected: Option<usize>,
    /// Status message from the latest refresh or export action.
    pub status_message: Option<String>,
}

impl AltTextPanel {
    /// Creates an empty alt-text inspector panel.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enumerates all image/figure blocks on `page` from `text_page` and generates deterministic
    /// alt-text suggestions using dimensions, orientation, and nearby caption/text context.
    pub fn refresh_from_text_page(&mut self, page: usize, text_page: &TextPage) {
        self.items.clear();

        // Collect candidate caption and nearby text snippets with their bounding rectangles.
        let mut text_snippets: Vec<(Rect, bool, String)> = Vec::new();
        for block in text_page.all_blocks() {
            if let BlockContent::Text(tb) = &block.content {
                let joined: String = text_page
                    .block_lines(tb)
                    .iter()
                    .map(|line| text_page.line_text(line))
                    .filter(|s| !s.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let trimmed = joined.trim();
                if !trimmed.is_empty() {
                    let is_caption = tb.role == TextRole::Caption
                        || trimmed.to_ascii_lowercase().starts_with("fig")
                        || trimmed.to_ascii_lowercase().starts_with("figure")
                        || trimmed.to_ascii_lowercase().starts_with("image");
                    text_snippets.push((block.bbox, is_caption, trimmed.to_owned()));
                }
            }
        }

        let mut figure_index = 0_usize;
        for block in text_page.all_blocks() {
            if let BlockContent::Image(img) = &block.content {
                let current_alt = img
                    .alternate
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let suggested_alt = synthesize_alt_suggestion(
                    figure_index,
                    page,
                    block.bbox,
                    img.image.width(),
                    img.image.height(),
                    current_alt.as_deref(),
                    &text_snippets,
                );
                let approved = current_alt.is_some();
                self.items.push(AltTextItem {
                    figure_index,
                    page,
                    bbox: block.bbox,
                    current_alt,
                    suggested_alt,
                    approved,
                });
                figure_index += 1;
            }
        }

        if let Some(sel) = self.selected
            && sel >= self.items.len()
        {
            self.selected = self.items.len().checked_sub(1);
        }
        self.status_message = Some(format!(
            "Page {}: {} figure(s), {} missing alt text",
            page + 1,
            self.items.len(),
            self.missing_alt_count()
        ));
    }

    /// Extracts text blocks for `page` from `document` and refreshes the alt-text list.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if page text extraction fails or is cancelled.
    pub fn refresh_page(
        &mut self,
        document: &Document,
        page: usize,
        cancel: &CancelToken,
    ) -> Result<usize, ViewerError> {
        let text_page = document
            .page(page)?
            .text_with(&StextOptions::semantic(), cancel)?;
        self.refresh_from_text_page(page, &text_page);
        Ok(self.items.len())
    }

    /// Edits the alt text for item `index`, replacing [`AltTextItem::current_alt`] and clearing
    /// approval until explicitly confirmed via [`Self::approve`].
    pub fn edit_alt(&mut self, index: usize, alt: impl Into<String>) -> bool {
        let Some(item) = self.items.get_mut(index) else {
            return false;
        };
        let text = alt.into();
        let trimmed = text.trim();
        item.current_alt = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        item.approved = false;
        true
    }

    /// Accepts [`AltTextItem::suggested_alt`] into [`AltTextItem::current_alt`] (when empty) and
    /// marks item `index` approved.
    pub fn approve(&mut self, index: usize) -> bool {
        let Some(item) = self.items.get_mut(index) else {
            return false;
        };
        if item
            .current_alt
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            item.current_alt = Some(item.suggested_alt.clone());
        }
        item.approved = true;
        true
    }

    /// Approves all currently unapproved figures, returning the number newly approved.
    pub fn approve_all(&mut self) -> usize {
        let mut newly_approved = 0_usize;
        for idx in 0..self.items.len() {
            if !self.items[idx].approved && self.approve(idx) {
                newly_approved += 1;
            }
        }
        newly_approved
    }

    /// Returns the number of inspected figures that lack existing alt text.
    #[must_use]
    pub fn missing_alt_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| {
                item.current_alt
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty())
            })
            .count()
    }

    /// Returns the number of inspected figures awaiting approval.
    #[must_use]
    pub fn unapproved_count(&self) -> usize {
        self.items.iter().filter(|item| !item.approved).count()
    }

    /// Applies approved alt text descriptions onto matching `/Figure` structure elements inside
    /// `file`'s `/StructTreeRoot` when present, returning the updated [`PdfFile`] snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if updating a structure element dictionary fails.
    pub fn apply_approved_to_pdf(&self, file: &PdfFile) -> Result<PdfFile, ViewerError> {
        let approved_alts: Vec<&str> = self
            .items
            .iter()
            .filter(|item| item.approved)
            .filter_map(|item| item.current_alt.as_deref())
            .collect();
        if approved_alts.is_empty() {
            return Ok(file.clone());
        }
        let figure_refs = collect_figure_struct_refs(file);
        if figure_refs.is_empty() {
            return Ok(file.clone());
        }
        let mut edit = Edit::new(file);
        for (obj_ref, alt) in figure_refs.into_iter().zip(approved_alts) {
            edit.update_dict(obj_ref, |dict| {
                dict.set("Alt", Object::String(PdfString::from_text(alt)));
            })?;
        }
        Ok(edit.commit())
    }
}

fn collect_figure_struct_refs(file: &PdfFile) -> Vec<ObjRef> {
    let root = file.root();
    let struct_root = file.get(&root, "StructTreeRoot");
    let Some(struct_dict) = struct_root.as_dict() else {
        return Vec::new();
    };
    let mut stack: Vec<Object> = Vec::new();
    if let Some(kids) = struct_dict.get("K") {
        stack.push(kids.clone());
    }
    let mut out = Vec::new();
    let mut visited = std::collections::HashSet::new();
    while let Some(node) = stack.pop() {
        if let Some(obj_ref) = node.as_reference() {
            if !visited.insert(obj_ref.number) {
                continue;
            }
            let resolved = file.object(obj_ref);
            if let Some(dict) = resolved.as_dict() {
                if dict
                    .get("S")
                    .and_then(Object::as_name)
                    .is_some_and(|name| *name == *"Figure")
                {
                    out.push(obj_ref);
                }
                if let Some(kids) = dict.get("K") {
                    stack.push(kids.clone());
                }
            }
        } else if let Some(arr) = file.resolve(&node).as_array() {
            for item in arr.iter().rev() {
                stack.push(item.clone());
            }
        }
    }
    out
}

fn synthesize_alt_suggestion(
    figure_index: usize,
    page: usize,
    bbox: Rect,
    px_width: u32,
    px_height: u32,
    current_alt: Option<&str>,
    text_snippets: &[(Rect, bool, String)],
) -> String {
    if let Some(existing) = current_alt {
        return existing.to_owned();
    }

    let mut best_caption: Option<(f32, &str)> = None;
    let mut best_nearby: Option<(f32, &str)> = None;
    for (tb_rect, is_caption, text) in text_snippets {
        let horizontal_overlap =
            (bbox.x1.min(tb_rect.x1) - bbox.x0.max(tb_rect.x0)) >= -CAPTION_PROXIMITY_PT;
        if !horizontal_overlap {
            continue;
        }
        let v_gap = if tb_rect.y0 >= bbox.y1 {
            tb_rect.y0 - bbox.y1
        } else if bbox.y0 >= tb_rect.y1 {
            bbox.y0 - tb_rect.y1
        } else {
            0.0
        };
        if v_gap > CAPTION_PROXIMITY_PT {
            continue;
        }
        if *is_caption {
            if best_caption.is_none_or(|(best_d, _)| v_gap < best_d) {
                best_caption = Some((v_gap, text.as_str()));
            }
        } else if best_nearby.is_none_or(|(best_d, _)| v_gap < best_d) {
            best_nearby = Some((v_gap, text.as_str()));
        }
    }

    let orientation = if px_width > px_height.saturating_mul(11) / 10 {
        "landscape"
    } else if px_height > px_width.saturating_mul(11) / 10 {
        "portrait"
    } else {
        "square"
    };
    let dim_desc = if px_width > 0 && px_height > 0 {
        format!("{orientation} image ({px_width}x{px_height} px)")
    } else {
        format!(
            "{orientation} figure ({:.0}x{:.0} pt)",
            bbox.width(),
            bbox.height()
        )
    };

    if let Some((_, caption)) = best_caption {
        let snippet = truncate_snippet(caption, 120);
        return format!("{snippet} [{dim_desc}]");
    }
    if let Some((_, nearby)) = best_nearby {
        let snippet = truncate_snippet(nearby, 96);
        return format!(
            "Figure {} on page {} ({dim_desc}) near: {snippet}",
            figure_index + 1,
            page + 1
        );
    }
    format!(
        "Figure {} on page {} ({dim_desc})",
        figure_index + 1,
        page + 1
    )
}

fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

// =========================================================================
// 3. Scale & PDF `/Measure` Tool (E-72)
// =========================================================================

/// Physical or typographic unit used by [`PageScale`] and [`MeasureTool`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MeasureUnit {
    /// `PostScript` / PDF points (`1/72` inch).
    #[default]
    Points,
    /// Inches (`72` pt).
    Inches,
    /// Millimeters (`72 / 25.4` pt).
    Millimeters,
    /// Centimeters (`72 / 2.54` pt).
    Centimeters,
    /// Meters (`72 / 0.0254` pt).
    Meters,
    /// Feet (`72 * 12` pt).
    Feet,
}

impl MeasureUnit {
    /// Short unit suffix for formatting measurement outputs.
    #[must_use]
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Points => "pt",
            Self::Inches => "in",
            Self::Millimeters => "mm",
            Self::Centimeters => "cm",
            Self::Meters => "m",
            Self::Feet => "ft",
        }
    }

    /// Number of unscaled PDF points (`1/72` in) per single unit of `self`.
    #[must_use]
    pub const fn points_per_unit(self) -> f64 {
        match self {
            Self::Points => 1.0,
            Self::Inches => 72.0,
            Self::Millimeters => 72.0 / 25.4,
            Self::Centimeters => 72.0 / 2.54,
            Self::Meters => 72.0 / 0.0254,
            Self::Feet => 72.0 * 12.0,
        }
    }

    /// Parses a unit label found in a PDF `/Measure` `/U` entry.
    #[must_use]
    pub fn from_pdf_label(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "pt" | "pts" | "point" | "points" => Some(Self::Points),
            "in" | "inch" | "inches" | "\"" => Some(Self::Inches),
            "mm" | "millimeter" | "millimeters" | "millimetre" | "millimetres" => {
                Some(Self::Millimeters)
            }
            "cm" | "centimeter" | "centimeters" | "centimetre" | "centimetres" => {
                Some(Self::Centimeters)
            }
            "m" | "meter" | "meters" | "metre" | "metres" => Some(Self::Meters),
            "ft" | "foot" | "feet" | "'" => Some(Self::Feet),
            _ => None,
        }
    }
}

/// Whether a measured polyline closes back to its first vertex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PolygonClosure {
    /// Open polyline segment chain.
    Open,
    /// Closed loop connecting the last vertex back to the first vertex.
    Closed,
}

/// Active linear and area calibration for a PDF page (from PDF `/VP` `/Measure` or user input).
#[derive(Debug, Clone, PartialEq)]
pub struct PageScale {
    /// Display and calculation unit.
    pub unit: MeasureUnit,
    /// Real-world [`Self::unit`] distance per 1 PDF point (`1/72` inch).
    pub units_per_point: f64,
    /// Optional PDF `/VP` viewport bounding box where this scale applies.
    pub viewport_rect: Option<Rect>,
    /// Human-readable scale label (e.g. `"1:1"` or PDF `/Measure` `/R` ratio string).
    pub ratio_label: String,
}

impl Default for PageScale {
    fn default() -> Self {
        Self::unscaled(MeasureUnit::Points)
    }
}

impl PageScale {
    /// Constructs a 1:1 physical page scale in `unit`.
    #[must_use]
    pub fn unscaled(unit: MeasureUnit) -> Self {
        Self {
            unit,
            units_per_point: 1.0 / unit.points_per_unit(),
            viewport_rect: None,
            ratio_label: "1:1".to_owned(),
        }
    }

    /// Constructs a user-calibrated scale from a measured span `measured_points` corresponding to
    /// `known_distance` in `unit`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] when `measured_points` or `known_distance` is not a
    /// positive finite number.
    pub fn from_calibration(
        measured_points: f64,
        known_distance: f64,
        unit: MeasureUnit,
    ) -> Result<Self, ViewerError> {
        if !measured_points.is_finite() || measured_points <= 0.0 {
            return Err(ViewerError::InvalidState(
                "calibration measured distance must be positive and finite".to_owned(),
            ));
        }
        if !known_distance.is_finite() || known_distance <= 0.0 {
            return Err(ViewerError::InvalidState(
                "calibration known distance must be positive and finite".to_owned(),
            ));
        }
        Ok(Self {
            unit,
            units_per_point: known_distance / measured_points,
            viewport_rect: None,
            ratio_label: format!(
                "{measured_points:.1} pt = {known_distance:.2} {}",
                unit.symbol()
            ),
        })
    }

    /// Reads an ISO 32000-2 `/VP` viewport `/Measure` dictionary from `page` of `file`, if any.
    #[must_use]
    pub fn from_pdf_page(file: &PdfFile, page: usize) -> Option<Self> {
        let pdf_page = file.page(page).ok()?;
        let user_unit = f64::from(pdf_page.geometry(file).user_unit().max(1e-6));
        let page_dict = pdf_page.dict();

        // Standard location: `/VP [ << /Type /Viewport /BBox [...] /Measure << ... >> >> ]`.
        let vp_obj = file.get(page_dict, "VP");
        if let Some(viewports) = vp_obj.as_array() {
            for item in viewports {
                let resolved = file.resolve(item);
                let Some(vp_dict) = resolved.as_dict() else {
                    continue;
                };
                let measure_obj = file.get(vp_dict, "Measure");
                if let Some(measure_dict) = measure_obj.as_dict()
                    && let Some(mut scale) = parse_measure_dict(file, measure_dict, user_unit)
                {
                    scale.viewport_rect = read_pdf_rect(file, vp_dict, "BBox");
                    return Some(scale);
                }
            }
        }

        // Direct fallback if `/Measure` is attached directly to the page dictionary.
        let direct = file.get(page_dict, "Measure");
        direct
            .as_dict()
            .and_then(|measure_dict| parse_measure_dict(file, measure_dict, user_unit))
    }

    /// Converts a linear distance in PDF points into calibrated [`Self::unit`] units.
    #[must_use]
    pub fn points_to_units(&self, points: f64) -> f64 {
        points * self.units_per_point
    }

    /// Converts an area in square PDF points into calibrated square [`Self::unit`] units.
    #[must_use]
    pub fn sq_points_to_sq_units(&self, sq_points: f64) -> f64 {
        sq_points * self.units_per_point * self.units_per_point
    }
}

fn read_pdf_rect(file: &PdfFile, dict: &rupdf_pdf::syntax::Dict, key: &str) -> Option<Rect> {
    let arr = file.get(dict, key);
    let items = arr.as_array()?;
    if items.len() != 4 {
        return None;
    }
    let vals: Vec<f32> = items
        .iter()
        .filter_map(|item| file.resolve(item).as_f64().map(|v| v as f32))
        .collect();
    if vals.len() == 4 {
        Some(Rect::new(vals[0], vals[1], vals[2], vals[3]))
    } else {
        None
    }
}

fn parse_measure_dict(
    file: &PdfFile,
    measure: &rupdf_pdf::syntax::Dict,
    user_unit: f64,
) -> Option<PageScale> {
    let ratio_label = file
        .get(measure, "R")
        .as_string()
        .map(PdfString::to_text)
        .unwrap_or_else(|| "Custom".to_owned());

    // Read `/X` (or `/D` distance) number format array: first dictionary carries `/C` (conversion
    // factor per PDF user-space unit) and `/U` (unit label).
    for format_key in ["X", "D"] {
        let arr_obj = file.get(measure, format_key);
        let Some(items) = arr_obj.as_array() else {
            continue;
        };
        for item in items {
            let resolved = file.resolve(item);
            let Some(fmt_dict) = resolved.as_dict() else {
                continue;
            };
            let factor = file.get(fmt_dict, "C").as_f64()?;
            if !factor.is_finite() || factor <= 0.0 {
                continue;
            }
            let unit = file
                .get(fmt_dict, "U")
                .as_string()
                .map(PdfString::to_text)
                .and_then(|label| MeasureUnit::from_pdf_label(&label))
                .unwrap_or(MeasureUnit::Inches);
            // `factor` converts one PDF user-space unit (`user_unit` points) to `unit`.
            return Some(PageScale {
                unit,
                units_per_point: factor / user_unit,
                viewport_rect: None,
                ratio_label,
            });
        }
    }
    None
}

/// Output produced by [`MeasureTool`] for distance, area, or perimeter queries.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum MeasurementResult {
    /// Calibrated straight-line distance between two points.
    Distance {
        /// Raw Euclidean distance in PDF points.
        points: f64,
        /// Calibrated distance in `unit`.
        scaled_value: f64,
        /// Measurement unit.
        unit: MeasureUnit,
    },
    /// Calibrated enclosed polygon area.
    Area {
        /// Raw area in square PDF points.
        sq_points: f64,
        /// Calibrated area in square `unit`.
        scaled_value: f64,
        /// Measurement unit.
        unit: MeasureUnit,
    },
    /// Calibrated polyline or polygon perimeter length.
    Perimeter {
        /// Raw path length in PDF points.
        points: f64,
        /// Calibrated path length in `unit`.
        scaled_value: f64,
        /// Measurement unit.
        unit: MeasureUnit,
    },
}

impl MeasurementResult {
    /// Formats this measurement for status-bar or panel readout.
    #[must_use]
    pub fn format_display(&self) -> String {
        match *self {
            Self::Distance {
                scaled_value, unit, ..
            } => format!("{scaled_value:.2} {}", unit.symbol()),
            Self::Area {
                scaled_value, unit, ..
            } => format!("{scaled_value:.2} sq {}", unit.symbol()),
            Self::Perimeter {
                scaled_value, unit, ..
            } => format!("Perimeter: {scaled_value:.2} {}", unit.symbol()),
        }
    }
}

/// Stateful calibrated distance, perimeter, and area measurement controller (`E-72`).
#[derive(Debug, Clone, Default)]
pub struct MeasureTool {
    /// Active page calibration scale.
    pub scale: PageScale,
    /// Recorded measurement history for the active tab.
    pub history: Vec<MeasurementResult>,
}

impl MeasureTool {
    /// Creates a measurement controller with an explicit [`PageScale`].
    #[must_use]
    pub const fn new(scale: PageScale) -> Self {
        Self {
            scale,
            history: Vec::new(),
        }
    }

    /// Initializes a [`MeasureTool`] from a PDF page's `/VP` `/Measure` dictionary if present,
    /// falling back to a 1:1 scale in `fallback_unit`.
    #[must_use]
    pub fn for_pdf_page(file: &PdfFile, page: usize, fallback_unit: MeasureUnit) -> Self {
        let scale = PageScale::from_pdf_page(file, page)
            .unwrap_or_else(|| PageScale::unscaled(fallback_unit));
        Self::new(scale)
    }

    /// Calibrates [`Self::scale`] using two reference points `p0` and `p1` (in points) whose real
    /// distance equals `known_distance` in `unit`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] if `p0` and `p1` coincide or `known_distance <= 0`.
    pub fn calibrate(
        &mut self,
        p0: Point,
        p1: Point,
        known_distance: f64,
        unit: MeasureUnit,
    ) -> Result<(), ViewerError> {
        let dist_pt = f64::from(p1.x - p0.x).hypot(f64::from(p1.y - p0.y));
        self.scale = PageScale::from_calibration(dist_pt, known_distance, unit)?;
        Ok(())
    }

    /// Measures straight-line distance between `p0` and `p1` in points, records it in
    /// [`Self::history`], and returns the calibrated [`MeasurementResult::Distance`].
    pub fn measure_distance(&mut self, p0: Point, p1: Point) -> MeasurementResult {
        let points = f64::from(p1.x - p0.x).hypot(f64::from(p1.y - p0.y));
        let result = MeasurementResult::Distance {
            points,
            scaled_value: self.scale.points_to_units(points),
            unit: self.scale.unit,
        };
        self.history.push(result.clone());
        result
    }

    /// Measures the total length of a polyline or closed polygon, records it in [`Self::history`],
    /// and returns [`MeasurementResult::Perimeter`].
    pub fn measure_perimeter(
        &mut self,
        vertices: &[Point],
        closure: PolygonClosure,
    ) -> MeasurementResult {
        let mut points = 0.0_f64;
        for pair in vertices.windows(2) {
            points += f64::from(pair[1].x - pair[0].x).hypot(f64::from(pair[1].y - pair[0].y));
        }
        if closure == PolygonClosure::Closed
            && vertices.len() >= 3
            && let (Some(first), Some(last)) = (vertices.first(), vertices.last())
        {
            points += f64::from(first.x - last.x).hypot(f64::from(first.y - last.y));
        }
        let result = MeasurementResult::Perimeter {
            points,
            scaled_value: self.scale.points_to_units(points),
            unit: self.scale.unit,
        };
        self.history.push(result.clone());
        result
    }

    /// Measures the area of a simple polygon using the shoelace formula, records it in
    /// [`Self::history`], and returns [`MeasurementResult::Area`].
    pub fn measure_area(&mut self, vertices: &[Point]) -> MeasurementResult {
        let sq_points = if vertices.len() < 3 {
            0.0
        } else {
            let mut sum = 0.0_f64;
            for idx in 0..vertices.len() {
                let a = vertices[idx];
                let b = vertices[(idx + 1) % vertices.len()];
                sum += f64::from(a.x) * f64::from(b.y) - f64::from(b.x) * f64::from(a.y);
            }
            0.5 * sum.abs()
        };
        let result = MeasurementResult::Area {
            sq_points,
            scaled_value: self.scale.sq_points_to_sq_units(sq_points),
            unit: self.scale.unit,
        };
        self.history.push(result.clone());
        result
    }

    /// Clears recorded measurements.
    pub fn clear_history(&mut self) {
        self.history.clear();
    }
}

#[cfg(test)]
mod tests {
    use rupdf_pdf::interactive::annotations;
    use rupdf_pdf::syntax::Dict;

    use super::*;

    fn one_page_pdf() -> PdfFile {
        let mut edit = Edit::new(&PdfFile::empty());
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(612),
                Object::Int(792),
            ],
        );
        edit.insert_page(0, page).expect("insert page");
        edit.commit()
    }

    #[test]
    fn canvas_tool_drafts_convert_to_real_pdf_annotations() {
        let file = one_page_pdf();

        // StickyNote
        let mut state = CanvasToolState::new();
        state.select_tool(CanvasTool::StickyNote);
        state.note_text = "Review section 2".to_owned();
        state.begin_drag(0, Point::new(100.0, 120.0), 0.5);
        let commit = state.finish_drag().expect("sticky note draft");
        let (file, _) = commit.apply_to_pdf(&file).expect("apply sticky note");

        // Ink stroke with variable pressure
        state.select_tool(CanvasTool::Ink);
        state.stroke_width = 3.0;
        state.begin_drag(0, Point::new(50.0, 200.0), 0.3);
        state.push_point(Point::new(120.0, 220.0), 0.8);
        state.push_point(Point::new(180.0, 210.0), 0.6);
        let ink_commit = state.finish_drag().expect("ink draft");
        let (file, _) = ink_commit.apply_to_pdf(&file).expect("apply ink");

        // FreeText
        state.select_tool(CanvasTool::FreeText);
        state.note_text = "Approved copy".to_owned();
        state.begin_drag(0, Point::new(60.0, 300.0), 0.5);
        state.push_point(Point::new(240.0, 340.0), 0.5);
        let ft_commit = state.finish_drag().expect("freetext draft");
        let (file, _) = ft_commit.apply_to_pdf(&file).expect("apply freetext");

        let list = annotations(&file, 0).expect("list annotations");
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].kind(), Some(AnnotationKind::Text));
        assert_eq!(list[0].contents(), "Review section 2");
        assert_eq!(list[1].kind(), Some(AnnotationKind::Ink));
        assert_eq!(list[2].kind(), Some(AnnotationKind::FreeText));
    }

    #[test]
    fn measure_tool_reads_pdf_viewport_measure_and_computes_distance_and_area() {
        // Construct a PDF page with `/VP` `/Measure` specifying `1 in = 10 ft` (`C = 10/72`).
        let mut edit = Edit::new(&PdfFile::empty());
        let mut x_fmt = Dict::new();
        x_fmt.set("Type", Object::name("NumberFormat"));
        x_fmt.set("U", Object::String(PdfString::from_text("ft")));
        x_fmt.set("C", 10.0 / 72.0);

        let mut measure = Dict::new();
        measure.set("Type", Object::name("Measure"));
        measure.set("Subtype", Object::name("RL"));
        measure.set("R", Object::String(PdfString::from_text("1 in = 10 ft")));
        measure.set("X", vec![Object::from(x_fmt)]);

        let mut vp = Dict::new();
        vp.set("Type", Object::name("Viewport"));
        vp.set(
            "BBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(612),
                Object::Int(792),
            ],
        );
        vp.set("Measure", measure);

        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(612),
                Object::Int(792),
            ],
        );
        page.set("VP", vec![Object::from(vp)]);
        edit.insert_page(0, page).expect("insert page");
        let file = edit.commit();

        let mut tool = MeasureTool::for_pdf_page(&file, 0, MeasureUnit::Inches);
        assert_eq!(tool.scale.unit, MeasureUnit::Feet);
        assert_eq!(tool.scale.ratio_label, "1 in = 10 ft");

        // 72 pt = 1 inch on paper = 10 ft in drawing scale.
        let dist = tool.measure_distance(Point::new(0.0, 0.0), Point::new(72.0, 0.0));
        match dist {
            MeasurementResult::Distance {
                points,
                scaled_value,
                unit,
            } => {
                assert!((points - 72.0).abs() < 1e-6);
                assert!((scaled_value - 10.0).abs() < 1e-4);
                assert_eq!(unit, MeasureUnit::Feet);
            }
            _ => panic!("expected distance"),
        }

        // 72x144 pt rectangle = 10 ft x 20 ft = 200 sq ft.
        let area = tool.measure_area(&[
            Point::new(0.0, 0.0),
            Point::new(72.0, 0.0),
            Point::new(72.0, 144.0),
            Point::new(0.0, 144.0),
        ]);
        match area {
            MeasurementResult::Area {
                sq_points,
                scaled_value,
                unit,
            } => {
                assert!((sq_points - 10_368.0).abs() < 1e-3);
                assert!((scaled_value - 200.0).abs() < 1e-3);
                assert_eq!(unit, MeasureUnit::Feet);
            }
            _ => panic!("expected area"),
        }
    }
}
