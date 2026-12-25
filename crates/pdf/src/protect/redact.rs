//! True PDF redaction: permanently removes text (glyph by glyph without shifting remaining
//! text), images (by pixels on cloned streams or whole), vector paths, form `XObject`s,
//! annotations, links, structure text (`ActualText`/`Alt`), metadata, and attachments, followed
//! by a full rewrite without earlier revisions and a post-redaction verification pass.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_color::{ColorSpace, ColorSpaceKind, Converter, ExtraChannels};
use rupdf_core::number::format_real_f32;
use rupdf_core::text::fold_for_search;
use rupdf_core::{CancelToken, Matrix, Path, Point, Quad, Rect};
use rupdf_display::{FillRule, Image, ImageKind, ImageRequest, RasterSamples};
use rupdf_font::WritingMode;

use super::ProtectError;
use super::fields::read_fields;
use super::metadata::{read_metadata, set_metadata};
use super::read;
use crate::content::{
    ContentError, ContentFilter, FilterContext, GlyphPainting, Operation, OperationParser,
    PaintTarget, PathPainting, Properties, ResourceKind, Step, TextItem, TextState, rewrite_pages,
};
use crate::resource::{Loader, PdfFont};
use crate::syntax::write::{Garbage, WriteMode, WriteOptions, write};
use crate::syntax::{
    Dict, Edit, File, ObjRef, Object, OpenOptions, Page, PdfString, Stream, SyntaxError,
    decode_pdf_doc,
};

const FLATE_LEVEL: u8 = 6;
const MAX_STRUCT_DEPTH: usize = 256;

/// How redaction handles text inside a redacted area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RedactTextMode {
    /// Remove every glyph overlapping the area while preserving positions of remaining glyphs.
    #[default]
    Remove,
    /// Leave all text untouched.
    Keep,
    /// Remove only invisible glyphs (`Tr 3` / `Tr 7`, such as OCR layers).
    RemoveInvisibleOnly,
}

/// How redaction handles images overlapping a redacted area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RedactImageMode {
    /// Blank only the pixels covered by the redacted area on a fresh copy of the image so
    /// other pages sharing the original image stay unchanged.
    #[default]
    BlankPixels,
    /// Remove the entire image draw operation when it overlaps the area.
    Remove,
    /// Remove the image unless it is fully transparent (`ca == 0`).
    RemoveUnlessInvisible,
    /// Leave all images untouched.
    Keep,
}

/// How redaction handles vector paths (line art) overlapping a redacted area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RedactGraphicsMode {
    /// Remove any path whose painted bounds intersect the redacted area.
    #[default]
    RemoveIfTouched,
    /// Remove a path only when its painted bounds lie completely inside the redacted area.
    RemoveIfCovered,
    /// Leave all vector paths untouched.
    Keep,
}

/// How redaction handles annotations and links overlapping a redacted area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RedactAnnotations {
    /// Remove annotations and links whose rectangle overlaps the redacted area.
    #[default]
    RemoveOverlapping,
    /// Leave non-redact annotations untouched.
    Keep,
}

/// Whether [`verify_text_absent`] also scans embedded attachments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AttachmentCheck {
    /// Do not scan embedded file attachments.
    #[default]
    Skip,
    /// Scan embedded file names and UTF-8 / text content.
    Include,
}

/// Visual overlay box drawn over a redacted region after content removal.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RedactOverlay {
    /// RGB fill color of the box (each channel in `0.0..=1.0`).
    pub fill_color: [f32; 3],
    /// Optional overlay text centered inside the box.
    pub text: Option<String>,
    /// RGB color of the overlay text (each channel in `0.0..=1.0`).
    pub text_color: [f32; 3],
    /// Optional explicit font size in points. Automatically fitted when `None`.
    pub font_size: Option<f32>,
    /// Optional RGB border color.
    pub border_color: Option<[f32; 3]>,
}

impl RedactOverlay {
    /// Solid black redaction box with no text.
    #[must_use]
    pub const fn black() -> Self {
        Self {
            fill_color: [0.0, 0.0, 0.0],
            text: None,
            text_color: [1.0, 1.0, 1.0],
            font_size: None,
            border_color: None,
        }
    }

    /// Solid box with custom fill color and centered label text.
    #[must_use]
    pub fn with_text(fill_color: [f32; 3], text: impl Into<String>, text_color: [f32; 3]) -> Self {
        Self {
            fill_color,
            text: Some(text.into()),
            text_color,
            font_size: None,
            border_color: None,
        }
    }
}

impl Default for RedactOverlay {
    fn default() -> Self {
        Self::black()
    }
}

/// One region to redact on a page.
///
/// Coordinates are in **page space** (origin at top-left of the visible page, y pointing down,
/// in points), matching `rupdf_core::page_space::PageGeometry`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RedactionArea {
    /// Zero-based page index.
    pub page: usize,
    /// Quadrilaterals to redact on `page`, in page space.
    pub quads: Vec<Quad>,
    /// Optional overlay box overriding [`RedactOptions::default_overlay`] for this area.
    pub overlay: Option<RedactOverlay>,
}

impl RedactionArea {
    /// Creates a rectangular redaction area on `page` (in page space).
    #[must_use]
    pub fn rect(page: usize, rect: Rect) -> Self {
        Self {
            page,
            quads: vec![Quad::from_rect(rect)],
            overlay: None,
        }
    }

    /// Creates a redaction area from one or more quadrilaterals on `page` (in page space).
    #[must_use]
    pub fn quads(page: usize, quads: Vec<Quad>) -> Self {
        Self {
            page,
            quads,
            overlay: None,
        }
    }

    /// Sets a custom overlay box for this area.
    #[must_use]
    pub fn with_overlay(mut self, overlay: RedactOverlay) -> Self {
        self.overlay = Some(overlay);
        self
    }
}

/// Options controlling [`redact`] and [`apply_redact_annotations`].
///
/// The default chooses the safe settings: remove text, blank covered image pixels, remove touched
/// line art, remove overlapping annotations, draw black boxes, scrub matching text from structure
/// and metadata, rewrite without old revisions, and verify the removed text is absent.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RedactOptions {
    /// How to redact text.
    pub text: RedactTextMode,
    /// How to redact images.
    pub images: RedactImageMode,
    /// How to redact line art / vector paths.
    pub graphics: RedactGraphicsMode,
    /// How to redact annotations and links.
    pub annotations: RedactAnnotations,
    /// Default overlay drawn over areas that do not specify their own. `None` draws no overlay.
    pub default_overlay: Option<RedactOverlay>,
    /// Scrub redacted text from structure tree (`ActualText`, `Alt`, `E`, `T`) and `BDC` properties.
    pub scrub_structure: bool,
    /// Scrub redacted text from `/Info`, XMP `/Metadata`, `/Outlines`, and form values.
    pub scrub_metadata: bool,
    /// Also remove or scrub attachments whose name or text contains redacted strings.
    pub scrub_attachments: bool,
    /// Extra literal terms to scrub from structure/metadata/attachments and verify absent.
    pub extra_terms: Vec<String>,
    /// Verify that no removed text remains in the rewritten file; return
    /// [`ProtectError::TextRemains`] if any is found.
    pub verify_removed: bool,
    /// Password used to reopen an encrypted document after full rewrite.
    pub password: Option<String>,
}

impl Default for RedactOptions {
    fn default() -> Self {
        Self {
            text: RedactTextMode::Remove,
            images: RedactImageMode::BlankPixels,
            graphics: RedactGraphicsMode::RemoveIfTouched,
            annotations: RedactAnnotations::RemoveOverlapping,
            default_overlay: Some(RedactOverlay::black()),
            scrub_structure: true,
            scrub_metadata: true,
            scrub_attachments: false,
            extra_terms: Vec::new(),
            verify_removed: true,
            password: None,
        }
    }
}

/// Summary of what a redaction removed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct RedactionReport {
    /// Number of glyphs permanently removed.
    pub removed_glyphs: usize,
    /// Distinct non-empty text fragments removed from page contents.
    pub removed_text: Vec<String>,
    /// Images whose covered pixels were blanked on cloned streams.
    pub blanked_images: usize,
    /// Images removed whole.
    pub removed_images: usize,
    /// Vector path paint operations removed.
    pub removed_paths: usize,
    /// Annotations and links removed.
    pub removed_annotations: usize,
    /// Structure tree / marked content text entries scrubbed.
    pub scrubbed_structure_entries: usize,
    /// Metadata, outline, or form entries scrubbed.
    pub scrubbed_metadata_entries: usize,
    /// Attachments removed because they contained redacted terms.
    pub removed_attachments: usize,
}

/// Redacts all `areas` from `file`, performs a full rewrite without earlier revisions, and
/// optionally verifies that removed text cannot be found in the output.
///
/// # Errors
///
/// Fails if any page index is out of range, rewriting fails, `options.verify_removed` detects
/// remaining text ([`ProtectError::TextRemains`]), or `cancel` is cancelled.
pub fn redact(
    file: &File,
    loader: &Loader,
    areas: &[RedactionArea],
    options: &RedactOptions,
    cancel: &CancelToken,
) -> Result<(File, RedactionReport), ProtectError> {
    cancel.check()?;
    let page_count = file.page_count();
    let mut by_page: BTreeMap<usize, Vec<&RedactionArea>> = BTreeMap::new();
    for area in areas {
        if area.page >= page_count {
            return Err(SyntaxError::PageOutOfRange {
                index: area.page,
                count: page_count,
            }
            .into());
        }
        if !area.quads.is_empty() {
            by_page.entry(area.page).or_default().push(area);
        }
    }

    let mut report = RedactionReport::default();
    let mut edit = Edit::new(file);

    // 1. Rewrite each affected page's content streams, forms, patterns, and appearances.
    for (&page_index, page_areas) in &by_page {
        cancel.check()?;
        let quads: Vec<Quad> = page_areas
            .iter()
            .flat_map(|area| area.quads.iter().copied())
            .filter(|q| !q.is_empty())
            .collect();
        if quads.is_empty() {
            continue;
        }
        let mut filter = PageRedactor::new(quads, options);
        rewrite_pages(&mut edit, loader, &[page_index], &mut filter, cancel)?;
        filter.merge_into(&mut report);
    }

    // 2. Remove overlapping annotations/links & append overlay rectangles in PDF user space.
    for (&page_index, page_areas) in &by_page {
        cancel.check()?;
        let quads: Vec<Quad> = page_areas
            .iter()
            .flat_map(|area| area.quads.iter().copied())
            .filter(|q| !q.is_empty())
            .collect();
        if options.annotations == RedactAnnotations::RemoveOverlapping {
            report.removed_annotations +=
                remove_overlapping_annotations(&mut edit, page_index, &quads)?;
        }
        draw_overlays(&mut edit, page_index, page_areas, options)?;
    }

    // Collect terms to scrub from structure, metadata, outlines, form values, and attachments.
    let mut scrub_terms: Vec<String> = Vec::new();
    for term in &options.extra_terms {
        let trimmed = term.trim();
        if !trimmed.is_empty() && !scrub_terms.iter().any(|t| t == trimmed) {
            scrub_terms.push(trimmed.to_owned());
        }
    }
    for run in &report.removed_text {
        let trimmed = run.trim();
        // Avoid scrubbing single-character punctuation/whitespace noise from metadata; scrub
        // multi-character removed runs (and any single-char explicit `extra_terms` above).
        if trimmed.chars().count() >= 2 && !scrub_terms.iter().any(|t| t == trimmed) {
            scrub_terms.push(trimmed.to_owned());
        }
    }

    // 3. Scrub structure tree ActualText / Alt / E / T.
    if options.scrub_structure && !scrub_terms.is_empty() {
        report.scrubbed_structure_entries += scrub_structure_tree(&mut edit, &scrub_terms);
    }

    // 4. Scrub metadata (/Info and XMP), outlines, and form field values.
    if options.scrub_metadata && !scrub_terms.is_empty() {
        report.scrubbed_metadata_entries += scrub_metadata_and_navigation(&mut edit, &scrub_terms);
    }

    // 5. Scrub attachments on request.
    if options.scrub_attachments && !scrub_terms.is_empty() {
        report.removed_attachments += scrub_attachments(&mut edit, &scrub_terms);
    }

    // 6. Full clean rewrite without any earlier incremental revisions or unreachable objects.
    let committed = edit.commit();
    let rewritten_bytes = write(
        &committed,
        &WriteOptions {
            mode: WriteMode::Rewrite,
            garbage: Garbage::Compact,
            ..WriteOptions::default()
        },
    )?;
    let open_opts = OpenOptions {
        password: options.password.clone(),
        ..OpenOptions::default()
    };
    let clean = File::open(Arc::from(rewritten_bytes), &open_opts)?;

    // 7. Post-redaction verification check.
    if options.verify_removed && !scrub_terms.is_empty() {
        let check_loader = loader.with_file(clean.clone());
        let att_check = if options.scrub_attachments {
            AttachmentCheck::Include
        } else {
            AttachmentCheck::Skip
        };
        verify_text_absent(&clean, &check_loader, &scrub_terms, att_check, cancel)?;
    }

    Ok((clean, report))
}

/// Finds all `/Subtype /Redact` annotations in `file`, applies them as true redactions, and
/// removes the redact annotations from the output.
///
/// # Errors
///
/// Returns the errors of [`redact`].
pub fn apply_redact_annotations(
    file: &File,
    loader: &Loader,
    options: &RedactOptions,
    cancel: &CancelToken,
) -> Result<(File, RedactionReport), ProtectError> {
    let mut areas = Vec::new();
    for page_index in 0..file.page_count() {
        cancel.check()?;
        let page = file.page(page_index)?;
        let to_page = page.geometry(file).to_page();
        for item in read::array(file, page.dict(), "Annots") {
            let resolved = file.resolve(&item);
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            if read::name(file, dict, "Subtype").as_deref() != Some("Redact") {
                continue;
            }
            let quads = redact_annot_quads(file, dict, to_page);
            if quads.is_empty() {
                continue;
            }
            let overlay =
                redact_annot_overlay(file, dict).or_else(|| options.default_overlay.clone());
            areas.push(RedactionArea {
                page: page_index,
                quads,
                overlay,
            });
        }
    }
    if areas.is_empty() {
        // Still strip any degenerate /Redact annotations if present and return cleanly.
        return redact(file, loader, &[], options, cancel);
    }
    // Ensure /Redact annotations themselves are always removed even if options.annotations == Keep.
    let (mut result, mut report) = redact(file, loader, &areas, options, cancel)?;
    if options.annotations == RedactAnnotations::Keep {
        let mut edit = Edit::new(&result);
        let mut removed = 0;
        for page_index in 0..result.page_count() {
            let page = result.page(page_index)?;
            let Some(page_id) = page.id() else {
                continue;
            };
            let annots = read::array(&result, page.dict(), "Annots");
            let kept: Vec<Object> = annots
                .into_iter()
                .filter(|item| {
                    let is_redact = result
                        .resolve(item)
                        .as_dict()
                        .and_then(|d| read::name(&result, d, "Subtype"))
                        .as_deref()
                        == Some("Redact");
                    if is_redact {
                        removed += 1;
                    }
                    !is_redact
                })
                .collect();
            if removed > 0 {
                edit.update_dict(page_id, |dict| {
                    if kept.is_empty() {
                        dict.remove("Annots");
                    } else {
                        dict.set("Annots", kept);
                    }
                })?;
            }
        }
        if removed > 0 {
            let bytes = write(
                &edit.commit(),
                &WriteOptions {
                    mode: WriteMode::Rewrite,
                    garbage: Garbage::Compact,
                    ..WriteOptions::default()
                },
            )?;
            let open_opts = OpenOptions {
                password: options.password.clone(),
                ..OpenOptions::default()
            };
            result = File::open(Arc::from(bytes), &open_opts)?;
            report.removed_annotations += removed;
        }
    }
    Ok((result, report))
}

/// Checks that none of `terms` appear anywhere in `file`: decompressed page contents, Form
/// `XObject`s, annotations, form fields, outlines, structure tree, `/Info`, XMP `/Metadata`, raw
/// file bytes, and optionally embedded attachments.
///
/// # Errors
///
/// Returns [`ProtectError::TextRemains`] describing the first location where a term is found, or
/// [`ProtectError::Cancelled`] if cancelled.
pub fn verify_text_absent(
    file: &File,
    loader: &Loader,
    terms: &[String],
    attachments: AttachmentCheck,
    cancel: &CancelToken,
) -> Result<(), ProtectError> {
    let folded_terms: Vec<String> = terms
        .iter()
        .map(|term| fold_for_search(term).as_str().trim().to_owned())
        .filter(|term| !term.is_empty())
        .collect();
    if folded_terms.is_empty() {
        return Ok(());
    }

    let check_str = |place: &str, text: &str| -> Result<(), ProtectError> {
        let folded = fold_for_search(text);
        let haystack = folded.as_str();
        for term in &folded_terms {
            if haystack.contains(term.as_str()) {
                return Err(ProtectError::TextRemains(format!("{place} ({term})")));
            }
        }
        Ok(())
    };

    // 1. Decoded text shown on every page (via content extraction).
    for page_index in 0..file.page_count() {
        cancel.check()?;
        let page = file.page(page_index)?;
        let mut extracted = String::new();
        extract_page_text(file, loader, &page, &mut extracted)?;
        check_str(&format!("page {} content", page_index + 1), &extracted)?;

        // Annotations on this page.
        for item in read::array(file, page.dict(), "Annots") {
            let resolved = file.resolve(&item);
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            for key in ["Contents", "T", "Subj", "RC", "OverlayText"] {
                if let Some(text) = read::text(file, dict, key) {
                    check_str(&format!("page {} annotation /{key}", page_index + 1), &text)?;
                }
            }
        }
    }

    // 2. Form fields.
    for field in read_fields(file) {
        cancel.check()?;
        if let Some(text) = file
            .resolve(&field.value)
            .as_string()
            .map(PdfString::to_text)
        {
            check_str(&format!("form field {}", field.name), &text)?;
        }
        if let Some(text) = read::text(file, &field.dict, "DV") {
            check_str(&format!("form field {} default value", field.name), &text)?;
        }
    }

    // 3. Info dictionary & XMP metadata.
    if let Object::Dict(info) = file.get(file.trailer(), "Info") {
        for (key, value) in info.iter() {
            if let Some(text) = file.resolve(value).as_string().map(PdfString::to_text) {
                check_str(&format!("/Info /{key}"), &text)?;
            }
        }
    }
    if let Object::Stream(xmp) = file.get(&file.root(), "Metadata") {
        let data = file.stream_bytes(&xmp).data;
        let text = String::from_utf8_lossy(&data);
        check_str("XMP metadata", &text)?;
    }

    // 4. Outlines (bookmarks).
    let outlines = file.get(&file.root(), "Outlines");
    if let Some(dict) = outlines.as_dict() {
        let mut seen = HashSet::new();
        check_outline_nodes(file, dict, &mut seen, &check_str)?;
    }

    // 5. Structure tree ActualText / Alt / E / T.
    let struct_root = file.get(&file.root(), "StructTreeRoot");
    if let Some(dict) = struct_root.as_dict() {
        let mut seen = HashSet::new();
        check_struct_node(file, dict, &mut seen, 0, &check_str)?;
    }

    // 6. Attachments if requested.
    if attachments == AttachmentCheck::Include {
        for (name, spec) in file.attachments() {
            cancel.check()?;
            check_str(&format!("attachment name {name}"), &name)?;
            check_str(&format!("attachment spec {}", spec.name), &spec.name)?;
            if let Some(desc) = &spec.description {
                check_str(&format!("attachment {name} description"), desc)?;
            }
            if let Some(decoded) = spec.data(file)
                && let Ok(text) = std::str::from_utf8(&decoded.data)
            {
                check_str(&format!("attachment {name} data"), text)?;
            }
        }
    }

    // 7. Raw file bytes check (catches leaked older revisions or unreferenced strings).
    if !file.source().is_empty() {
        let raw_lossy = String::from_utf8_lossy(file.source());
        for term in terms {
            let trimmed = term.trim();
            if trimmed.len() >= 3 && raw_lossy.contains(trimmed) {
                return Err(ProtectError::TextRemains(format!(
                    "raw file bytes ({trimmed})"
                )));
            }
        }
    }

    Ok(())
}

// =========================================================================
// Page ContentFilter for redaction
// =========================================================================

/// Buffered vector path operation along with the geometric path constructed so far.
struct BufferedPath {
    operations: Vec<Operation>,
    path: Path,
    clip: Option<FillRule>,
}

impl BufferedPath {
    fn new() -> Self {
        Self {
            operations: Vec::new(),
            path: Path::new(),
            clip: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.operations.is_empty() && self.clip.is_none()
    }

    fn push(&mut self, operation: &Operation) {
        self.operations.push(operation.clone());
        match *operation {
            Operation::MoveTo(pt) => {
                self.path.move_to(pt);
            }
            Operation::LineTo(pt) => {
                self.path.line_to(pt);
            }
            Operation::CurveTo(c1, c2, end) => {
                self.path.curve_to(c1, c2, end);
            }
            Operation::CurveFromCurrent(c2, end) => {
                let c1 = self.path.current_point().unwrap_or(c2);
                self.path.curve_to(c1, c2, end);
            }
            Operation::CurveToFinal(c1, end) => {
                self.path.curve_to(c1, end, end);
            }
            Operation::ClosePath => {
                self.path.close();
            }
            Operation::Rectangle {
                origin,
                width,
                height,
            } => {
                self.path.rect(Rect::new(
                    origin.x,
                    origin.y,
                    origin.x + width,
                    origin.y + height,
                ));
            }
            _ => {}
        }
    }
}

struct PageRedactor<'a> {
    quads: Vec<Quad>,
    options: &'a RedactOptions,
    /// Per-stream-depth buffered paths (since Form `XObject`s nest).
    paths: BTreeMap<usize, BufferedPath>,
    removed_glyphs: usize,
    removed_runs: Vec<String>,
    blanked_images: usize,
    removed_images: usize,
    removed_paths: usize,
    scrubbed_marked: usize,
}

impl<'a> PageRedactor<'a> {
    fn new(quads: Vec<Quad>, options: &'a RedactOptions) -> Self {
        Self {
            quads,
            options,
            paths: BTreeMap::new(),
            removed_glyphs: 0,
            removed_runs: Vec::new(),
            blanked_images: 0,
            removed_images: 0,
            removed_paths: 0,
            scrubbed_marked: 0,
        }
    }

    fn merge_into(self, report: &mut RedactionReport) {
        report.removed_glyphs += self.removed_glyphs;
        for run in self.removed_runs {
            let trimmed = run.trim();
            if !trimmed.is_empty() && !report.removed_text.iter().any(|r| r == trimmed) {
                report.removed_text.push(trimmed.to_owned());
            }
        }
        report.blanked_images += self.blanked_images;
        report.removed_images += self.removed_images;
        report.removed_paths += self.removed_paths;
        report.scrubbed_structure_entries += self.scrubbed_marked;
    }

    fn touches_area(&self, rect: Rect) -> bool {
        !rect.is_empty()
            && self
                .quads
                .iter()
                .any(|quad| rect_intersects_quad(rect, *quad))
    }

    fn covered_by_area(&self, rect: Rect) -> bool {
        rect.is_valid()
            && self
                .quads
                .iter()
                .any(|quad| quad.contains_quad(Quad::from_rect(rect)))
    }

    fn redact_text(&mut self, operation: &Operation, context: &FilterContext<'_>) -> Step {
        if self.options.text == RedactTextMode::Keep {
            return Step::Keep;
        }
        let state = context.state();
        let mut text = state.text.clone();
        if self.options.text == RedactTextMode::RemoveInvisibleOnly
            && text.mode.painting != GlyphPainting::Invisible
        {
            return Step::Keep;
        }
        let Some(font) = text.font.clone() else {
            return Step::Keep;
        };
        let ctm = state.ctm;
        let mode = font.writing_mode();

        let mut prefix_ops = Vec::new();
        let items: Vec<TextItem> = match operation {
            Operation::ShowText(s) => vec![TextItem::Text(s.clone())],
            Operation::ShowAdjusted(items) => items.to_vec(),
            Operation::NextLineShow(s) => {
                prefix_ops.push(Operation::NextLine);
                advance_line(&mut text);
                vec![TextItem::Text(s.clone())]
            }
            Operation::NextLineShowSpaced {
                word_spacing,
                char_spacing,
                text: s,
            } => {
                prefix_ops.push(Operation::WordSpacing(*word_spacing));
                prefix_ops.push(Operation::CharSpacing(*char_spacing));
                prefix_ops.push(Operation::NextLine);
                text.word_spacing = *word_spacing;
                text.char_spacing = *char_spacing;
                advance_line(&mut text);
                vec![TextItem::Text(s.clone())]
            }
            _ => return Step::Keep,
        };

        let mut any_removed = false;
        let mut out_items: Vec<TextItem> = Vec::new();
        let mut kept_bytes: Vec<u8> = Vec::new();
        let mut pending_skip_dist = 0.0_f32;
        let mut current_removed = String::new();

        let flush_kept = |kept: &mut Vec<u8>, out: &mut Vec<TextItem>| {
            if !kept.is_empty() {
                out.push(TextItem::Text(PdfString::new(std::mem::take(kept))));
            }
        };
        let flush_skip = |skip_dist: &mut f32, size: f32, out: &mut Vec<TextItem>| {
            if skip_dist.abs() > 1e-6 && size.abs() > 1e-6 {
                let adjust = -(*skip_dist / size) * 1000.0;
                if let Some(TextItem::Adjust(prev)) = out.last_mut() {
                    *prev += adjust;
                } else {
                    out.push(TextItem::Adjust(adjust));
                }
            }
            *skip_dist = 0.0;
        };

        for item in items {
            match item {
                TextItem::Adjust(by) => {
                    let dist = -by / 1000.0 * text.size;
                    advance_text(&mut text, dist, mode);
                    if pending_skip_dist.abs() > 1e-6 {
                        pending_skip_dist += dist;
                    } else {
                        flush_kept(&mut kept_bytes, &mut out_items);
                        out_items.push(TextItem::Adjust(by));
                    }
                }
                TextItem::Text(s) => {
                    let raw = s.as_bytes();
                    let mut offset = 0;
                    for code in font.decode(raw) {
                        let step = code.len.max(1).min(raw.len().saturating_sub(offset));
                        let slice = raw.get(offset..offset + step).unwrap_or_default();
                        offset += step;

                        let mut glyph_mat =
                            Matrix::scale(code.scale_x, 1.0).concat(text.glyph_matrix());
                        let mut advance = code.width;
                        if let (WritingMode::Vertical, Some(vertical)) = (mode, &code.vertical) {
                            glyph_mat = Matrix::scale(code.scale_x, 1.0)
                                .concat(Matrix::translate(-vertical.origin.x, -vertical.origin.y))
                                .concat(text.glyph_matrix());
                            advance = vertical.advance;
                        }

                        let em_box = font
                            .font()
                            .and_then(|f| code.glyph.map(|g| f.glyph_bounds(g)))
                            .filter(|r| !r.is_empty())
                            .unwrap_or_else(|| match mode {
                                WritingMode::Horizontal => {
                                    Rect::new(0.0, -0.22, code.width.max(0.25), 0.85)
                                }
                                WritingMode::Vertical => {
                                    Rect::new(-0.5, advance.min(-0.25), 0.5, 0.0)
                                }
                            });
                        let page_box = glyph_mat.concat(ctm).transform_rect(em_box);

                        let mut dist = advance * text.size + text.char_spacing;
                        if code.is_space {
                            dist += text.word_spacing;
                        }
                        advance_text(&mut text, dist, mode);

                        if self.touches_area(page_box) {
                            any_removed = true;
                            self.removed_glyphs += 1;
                            current_removed.push_str(code.text.as_str());
                            flush_kept(&mut kept_bytes, &mut out_items);
                            pending_skip_dist += dist;
                        } else {
                            if !current_removed.is_empty() {
                                self.removed_runs.push(std::mem::take(&mut current_removed));
                            }
                            flush_skip(&mut pending_skip_dist, text.size, &mut out_items);
                            kept_bytes.extend_from_slice(slice);
                        }
                    }
                }
            }
        }

        if !current_removed.is_empty() {
            self.removed_runs.push(current_removed);
        }
        if !any_removed {
            return Step::Keep;
        }
        flush_kept(&mut kept_bytes, &mut out_items);
        flush_skip(&mut pending_skip_dist, text.size, &mut out_items);

        let mut ops = prefix_ops;
        if !out_items.is_empty() {
            ops.push(Operation::ShowAdjusted(out_items.into()));
        }
        if ops.is_empty() {
            Step::Drop
        } else {
            Step::Replace(ops)
        }
    }

    fn redact_image(
        &mut self,
        stream: &Arc<Stream>,
        is_inline: bool,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        if self.options.images == RedactImageMode::Keep {
            return Ok(Step::Keep);
        }
        let ctm = context.state().ctm;
        let img_bounds = ctm.transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
        if !self.touches_area(img_bounds) {
            return Ok(Step::Keep);
        }

        match self.options.images {
            RedactImageMode::Keep => Ok(Step::Keep),
            RedactImageMode::Remove => {
                self.removed_images += 1;
                Ok(Step::Drop)
            }
            RedactImageMode::RemoveUnlessInvisible => {
                if context.state().fill_alpha <= 0.0 {
                    Ok(Step::Keep)
                } else {
                    self.removed_images += 1;
                    Ok(Step::Drop)
                }
            }
            RedactImageMode::BlankPixels => {
                // If completely covered by one redaction quad, simply drop the image draw call.
                if self.covered_by_area(img_bounds) {
                    self.removed_images += 1;
                    return Ok(Step::Drop);
                }
                let Ok(image) = context.loader().image(stream, &context.resources()) else {
                    self.removed_images += 1;
                    return Ok(Step::Drop);
                };
                let Some(blanked) = blank_image_pixels(stream, &image, ctm, &self.quads, context)?
                else {
                    return Ok(Step::Keep);
                };
                self.blanked_images += 1;
                if is_inline && !blanked.dict.contains_key("SMask") {
                    Ok(Step::Replace(vec![Operation::InlineImage(Arc::new(
                        blanked,
                    ))]))
                } else {
                    let obj = context.add_object(blanked);
                    let name = context.add_resource(ResourceKind::XObject, obj);
                    Ok(Step::Replace(vec![Operation::XObject(name)]))
                }
            }
        }
    }
}

impl ContentFilter for PageRedactor<'_> {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        let depth = context.depth();

        // 1. Path construction & painting.
        if operation.builds_path() {
            if self.options.graphics == RedactGraphicsMode::Keep {
                return Ok(Step::Keep);
            }
            self.paths
                .entry(depth)
                .or_insert_with(BufferedPath::new)
                .push(operation);
            return Ok(Step::Drop);
        }
        if let Operation::Clip(rule) = operation {
            if self.options.graphics == RedactGraphicsMode::Keep {
                return Ok(Step::Keep);
            }
            self.paths
                .entry(depth)
                .or_insert_with(BufferedPath::new)
                .clip = Some(*rule);
            return Ok(Step::Drop);
        }
        if let Operation::PaintPath(painting) = operation {
            if self.options.graphics == RedactGraphicsMode::Keep {
                return Ok(Step::Keep);
            }
            let Some(buf) = self.paths.remove(&depth) else {
                return Ok(Step::Keep);
            };
            if buf.is_empty() {
                return Ok(Step::Keep);
            }
            let mut page_bounds = buf.path.transformed(context.state().ctm).bounds();
            if painting.strokes() && page_bounds.is_valid() {
                let half = (context.state().line.width * context.state().ctm.max_expansion()) * 0.5;
                page_bounds = page_bounds.inset(-half, -half);
            }
            let remove_paint = *painting != PathPainting::Discard
                && match self.options.graphics {
                    RedactGraphicsMode::Keep => false,
                    RedactGraphicsMode::RemoveIfTouched => self.touches_area(page_bounds),
                    RedactGraphicsMode::RemoveIfCovered => self.covered_by_area(page_bounds),
                };
            if remove_paint {
                self.removed_paths += 1;
                if let Some(clip) = buf.clip {
                    // Keep the clip path so later content remains clipped accurately, but do not paint.
                    let mut ops = buf.operations;
                    ops.push(Operation::Clip(clip));
                    ops.push(Operation::PaintPath(PathPainting::Discard));
                    return Ok(Step::Replace(ops));
                }
                return Ok(Step::Drop);
            }
            let mut ops = buf.operations;
            if let Some(clip) = buf.clip {
                ops.push(Operation::Clip(clip));
            }
            ops.push(Operation::PaintPath(*painting));
            return Ok(Step::Replace(ops));
        }

        // 2. Text operators.
        if operation.shows_text() {
            return Ok(self.redact_text(operation, context));
        }

        // 3. Images (XObject and Inline).
        match operation {
            Operation::XObject(name) => {
                if let Some(listed) = context.resource(ResourceKind::XObject, name) {
                    let file = context.loader().file();
                    if let Object::Stream(stream) = file.resolve(&listed)
                        && read::name(file, &stream.dict, "Subtype").as_deref() == Some("Image")
                    {
                        return self.redact_image(&stream, false, context);
                    }
                }
            }
            Operation::InlineImage(stream) => {
                return self.redact_image(stream, true, context);
            }
            // Strip ActualText / Alt from inline BDC property dictionaries when scrubbing structure.
            Operation::BeginMarked {
                tag,
                properties: Some(Properties::Inline(dict)),
            } if self.options.scrub_structure
                && (dict.contains_key("ActualText") || dict.contains_key("Alt")) =>
            {
                let mut cleaned = Dict::clone(dict);
                cleaned.remove("ActualText");
                cleaned.remove("Alt");
                self.scrubbed_marked += 1;
                return Ok(Step::Replace(vec![Operation::BeginMarked {
                    tag: tag.clone(),
                    properties: Some(Properties::Inline(Arc::new(cleaned))),
                }]));
            }
            _ => {}
        }

        Ok(Step::Keep)
    }

    fn needs_position(&self) -> bool {
        true
    }
}

fn advance_line(text: &mut TextState) {
    let moved = Matrix::translate(0.0, -text.leading).concat(text.line_matrix);
    if moved.is_finite() {
        text.line_matrix = moved;
        text.matrix = moved;
    }
}

fn advance_text(text: &mut TextState, distance: f32, mode: WritingMode) {
    let step = match mode {
        WritingMode::Horizontal => Matrix::translate(distance * text.horizontal_scale, 0.0),
        WritingMode::Vertical => Matrix::translate(0.0, distance),
    };
    let moved = step.concat(text.matrix);
    if moved.is_finite() {
        text.matrix = moved;
    }
}

/// Blanks every pixel of `image` whose page-space center lies inside `quads`.
/// Returns `Ok(None)` if no pixels were touched, or `Ok(Some(new_stream))` with a fresh stream.
fn blank_image_pixels(
    orig_stream: &Stream,
    image: &Image,
    ctm: Matrix,
    quads: &[Quad],
    context: &mut FilterContext<'_>,
) -> Result<Option<Stream>, ContentError> {
    let Some(inv) = ctm.invert() else {
        return Ok(None);
    };
    let request = ImageRequest {
        reduce: 0,
        limit: context.loader().limits().max_bitmap,
    };
    let raster = image.decode(request, context.cancel_token())?;
    let width = raster.width as usize;
    let height = raster.height as usize;
    if width == 0 || height == 0 {
        return Ok(None);
    }

    // Compute pixel bounding box covering all quads in image space to avoid scanning whole image.
    let mut px_min = width;
    let mut px_max = 0_usize;
    let mut py_min = height;
    let mut py_max = 0_usize;
    for quad in quads {
        let img_rect = inv.transform_quad(*quad).bounds();
        if img_rect.is_empty() {
            continue;
        }
        let x0 = (img_rect.x0 * width as f32).floor().max(0.0) as usize;
        let x1 = (img_rect.x1 * width as f32).ceil().min(width as f32) as usize;
        // PDF unit square y = 1 is row 0, y = 0 is row height.
        let y0 = ((1.0 - img_rect.y1) * height as f32).floor().max(0.0) as usize;
        let y1 = ((1.0 - img_rect.y0) * height as f32)
            .ceil()
            .min(height as f32) as usize;
        px_min = px_min.min(x0);
        px_max = px_max.max(x1);
        py_min = py_min.min(y0);
        py_max = py_max.max(y1);
    }
    if px_min >= px_max || py_min >= py_max {
        return Ok(None);
    }

    let is_stencil = matches!(image.kind(), ImageKind::Stencil);
    let non_device_space = match image.kind() {
        ImageKind::Color(space)
            if !matches!(
                space.kind(),
                ColorSpaceKind::Gray | ColorSpaceKind::Rgb | ColorSpaceKind::Cmyk
            ) =>
        {
            Some(space)
        }
        _ => None,
    };
    let is_cmyk = non_device_space.is_none()
        && image
            .color_space()
            .is_some_and(|space| space.kind() == ColorSpaceKind::Cmyk);
    // Paper white for Gray/RGB (max sample), zero ink for CMYK, and 0 (unpainted) for stencil.
    let fill_u8: u8 = if is_stencil || is_cmyk { 0 } else { 255 };
    let fill_u16: u16 = if is_stencil || is_cmyk { 0 } else { u16::MAX };

    let orig_color_ch = usize::from(raster.components);
    let orig_total_ch = orig_color_ch + usize::from(raster.has_alpha);
    let mut changed = false;

    let (bits, color_ch, color_bytes, alpha_bytes) = if let Some(orig_space) = non_device_space {
        // Convert Indexed / Separation / DeviceN / Lab / ICC images to DeviceRGB so blanked
        // pixels paint pure white even if white is not in the palette.
        let pixels = width.saturating_mul(height);
        let mut src_color = Vec::with_capacity(pixels * orig_color_ch);
        let mut alpha = raster.has_alpha.then(|| Vec::with_capacity(pixels));
        match &raster.samples {
            RasterSamples::Eight(samples) => {
                for pixel in samples.chunks_exact(orig_total_ch) {
                    src_color.extend_from_slice(&pixel[..orig_color_ch]);
                    if let Some(a) = &mut alpha {
                        a.push(pixel[orig_color_ch]);
                    }
                }
            }
            RasterSamples::Sixteen(samples) => {
                for pixel in samples.chunks_exact(orig_total_ch) {
                    for &s in &pixel[..orig_color_ch] {
                        src_color.push((s >> 8) as u8);
                    }
                    if let Some(a) = &mut alpha {
                        a.push((pixel[orig_color_ch] >> 8) as u8);
                    }
                }
            }
        }
        let params = context.state().color_params(PaintTarget::Fill);
        let defaults = context.default_color_spaces();
        let from = defaults.resolve(orig_space);
        let to = defaults.resolve(&ColorSpace::device_rgb());
        let converter = Converter::new(&from, &to, params)
            .map_err(|_| ContentError::Unsupported("nested color space during redaction"))?;
        let mut rgb = vec![0_u8; pixels * 3];
        converter.convert_pixels_8(&src_color, &mut rgb, ExtraChannels::default());
        for py in py_min..py_max {
            let v = 1.0 - (py as f32 + 0.5) / height as f32;
            for px in px_min..px_max {
                let u = (px as f32 + 0.5) / width as f32;
                let pt = ctm.transform_point(Point::new(u, v));
                if quads.iter().any(|q| q.contains(pt)) {
                    let pixel_idx = py * width + px;
                    if let Some(pixel) = rgb.get_mut(pixel_idx * 3..pixel_idx * 3 + 3) {
                        pixel.fill(255);
                        if let Some(a) = &mut alpha
                            && let Some(slot) = a.get_mut(pixel_idx)
                        {
                            *slot = 0;
                        }
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return Ok(None);
        }
        (8_u8, 3_usize, rgb, alpha)
    } else {
        match &raster.samples {
            RasterSamples::Eight(samples) => {
                let mut work = samples.clone();
                for py in py_min..py_max {
                    let v = 1.0 - (py as f32 + 0.5) / height as f32;
                    for px in px_min..px_max {
                        let u = (px as f32 + 0.5) / width as f32;
                        let pt = ctm.transform_point(Point::new(u, v));
                        if quads.iter().any(|q| q.contains(pt)) {
                            let base = (py * width + px) * orig_total_ch;
                            if let Some(pixel) = work.get_mut(base..base + orig_total_ch) {
                                for sample in &mut pixel[..orig_color_ch] {
                                    *sample = fill_u8;
                                }
                                if raster.has_alpha {
                                    pixel[orig_color_ch] = 0;
                                }
                                changed = true;
                            }
                        }
                    }
                }
                if !changed {
                    return Ok(None);
                }
                if raster.has_alpha {
                    let mut color = Vec::with_capacity(width * height * orig_color_ch);
                    let mut alpha = Vec::with_capacity(width * height);
                    for pixel in work.chunks_exact(orig_total_ch) {
                        color.extend_from_slice(&pixel[..orig_color_ch]);
                        alpha.push(pixel[orig_color_ch]);
                    }
                    (8_u8, orig_color_ch, color, Some(alpha))
                } else {
                    (8_u8, orig_color_ch, work, None)
                }
            }
            RasterSamples::Sixteen(samples) => {
                let mut work = samples.clone();
                for py in py_min..py_max {
                    let v = 1.0 - (py as f32 + 0.5) / height as f32;
                    for px in px_min..px_max {
                        let u = (px as f32 + 0.5) / width as f32;
                        let pt = ctm.transform_point(Point::new(u, v));
                        if quads.iter().any(|q| q.contains(pt)) {
                            let base = (py * width + px) * orig_total_ch;
                            if let Some(pixel) = work.get_mut(base..base + orig_total_ch) {
                                for sample in &mut pixel[..orig_color_ch] {
                                    *sample = fill_u16;
                                }
                                if raster.has_alpha {
                                    pixel[orig_color_ch] = 0;
                                }
                                changed = true;
                            }
                        }
                    }
                }
                if !changed {
                    return Ok(None);
                }
                let mut color = Vec::with_capacity(width * height * orig_color_ch * 2);
                let mut alpha = raster
                    .has_alpha
                    .then(|| Vec::with_capacity(width * height * 2));
                for pixel in work.chunks_exact(orig_total_ch) {
                    for &s in &pixel[..orig_color_ch] {
                        color.extend_from_slice(&s.to_be_bytes());
                    }
                    if let Some(alpha_buf) = &mut alpha {
                        alpha_buf.extend_from_slice(&pixel[orig_color_ch].to_be_bytes());
                    }
                }
                (16_u8, orig_color_ch, color, alpha)
            }
        }
    };

    let mut dict = Dict::new();
    dict.set("Type", Object::name("XObject"));
    dict.set("Subtype", Object::name("Image"));
    dict.set("Width", raster.width);
    dict.set("Height", raster.height);
    if is_stencil {
        // ISO 32000-2 table 89 requires 1-bit samples for /ImageMask true.
        // With /Decode [1 0], bit 1 paints (original sample >= 128) and bit 0 is transparent.
        let row_bytes = width.div_ceil(8);
        let mut packed = vec![0_u8; row_bytes * height];
        for py in 0..height {
            for px in 0..width {
                let sample = color_bytes.get(py * width + px).copied().unwrap_or(0);
                if sample >= 128 {
                    packed[py * row_bytes + px / 8] |= 0x80_u8 >> (px % 8);
                }
            }
        }
        dict.set("BitsPerComponent", 1);
        dict.set("ImageMask", true);
        dict.set("Decode", vec![Object::Int(1), Object::Int(0)]);
        dict.set("Filter", Object::name("FlateDecode"));
        return Ok(Some(Stream::new(dict, encode_flate(&packed, FLATE_LEVEL))));
    }
    dict.set("BitsPerComponent", i64::from(bits));
    let cs = match color_ch {
        1 => Object::name("DeviceGray"),
        3 => Object::name("DeviceRGB"),
        4 => Object::name("DeviceCMYK"),
        _ => orig_stream
            .dict
            .get("ColorSpace")
            .cloned()
            .unwrap_or_else(|| Object::name("DeviceRGB")),
    };
    dict.set("ColorSpace", cs);
    if let Some(alpha) = alpha_bytes {
        let mut mask_dict = Dict::new();
        mask_dict.set("Type", Object::name("XObject"));
        mask_dict.set("Subtype", Object::name("Image"));
        mask_dict.set("Width", raster.width);
        mask_dict.set("Height", raster.height);
        mask_dict.set("BitsPerComponent", i64::from(bits));
        mask_dict.set("ColorSpace", Object::name("DeviceGray"));
        mask_dict.set("Filter", Object::name("FlateDecode"));
        let mask_ref =
            context.add_object(Stream::new(mask_dict, encode_flate(&alpha, FLATE_LEVEL)));
        dict.set("SMask", mask_ref);
    } else if let Some(smask_obj) = orig_stream.dict.get("SMask") {
        dict.set("SMask", smask_obj.clone());
    }
    dict.set("Filter", Object::name("FlateDecode"));
    Ok(Some(Stream::new(
        dict,
        encode_flate(&color_bytes, FLATE_LEVEL),
    )))
}

// =========================================================================
// Annotations, overlays, structure, metadata, and attachments
// =========================================================================

fn remove_overlapping_annotations(
    edit: &mut Edit,
    page_index: usize,
    quads: &[Quad],
) -> Result<usize, ProtectError> {
    let file = edit.file().clone();
    let page = file.page(page_index)?;
    let Some(page_id) = page.id() else {
        return Ok(0);
    };
    let to_page = page.geometry(&file).to_page();
    let annots = read::array(&file, page.dict(), "Annots");
    if annots.is_empty() {
        return Ok(0);
    }
    let mut kept = Vec::with_capacity(annots.len());
    let mut removed_ids: HashSet<u32> = HashSet::new();
    let mut removed = 0;

    for item in annots {
        let resolved = file.resolve(&item);
        let Some(dict) = resolved.as_dict() else {
            kept.push(item);
            continue;
        };
        let is_redact = read::name(&file, dict, "Subtype").as_deref() == Some("Redact");
        let overlaps = read::rect(&file, dict, "Rect").is_some_and(|pdf_rect| {
            let page_rect = to_page.transform_rect(pdf_rect);
            quads.iter().any(|q| rect_intersects_quad(page_rect, *q))
        });
        if is_redact || overlaps {
            removed += 1;
            if let Some(id) = item.as_reference() {
                removed_ids.insert(id.number);
                edit.delete(id);
            }
        } else {
            kept.push(item);
        }
    }

    if removed > 0 {
        edit.update_dict(page_id, |dict| {
            if kept.is_empty() {
                dict.remove("Annots");
            } else {
                dict.set("Annots", kept);
            }
        })?;
        // Also prune deleted widget references from /AcroForm /Fields.
        if !removed_ids.is_empty() {
            let root = edit.file().root();
            let mut acro = read::dict(edit.file(), &root, "AcroForm");
            if !acro.is_empty() {
                let fields = read::array(edit.file(), &acro, "Fields");
                let remaining: Vec<Object> = fields
                    .into_iter()
                    .filter(|obj| {
                        obj.as_reference()
                            .is_none_or(|id| !removed_ids.contains(&id.number))
                    })
                    .collect();
                if remaining.is_empty() {
                    edit.update_root(|root| {
                        root.remove("AcroForm");
                    });
                } else {
                    acro.set("Fields", remaining);
                    edit.update_root(|root| root.set("AcroForm", acro));
                }
            }
        }
    }
    Ok(removed)
}

fn draw_overlays(
    edit: &mut Edit,
    page_index: usize,
    areas: &[&RedactionArea],
    options: &RedactOptions,
) -> Result<(), ProtectError> {
    let file = edit.file().clone();
    let page = file.page(page_index)?;
    let Some(page_id) = page.id() else {
        return Ok(());
    };
    let to_pdf = page.geometry(&file).to_pdf();
    let num = format_real_f32;
    let mut overlay_stream = String::new();
    let mut needs_font = false;

    for area in areas {
        let Some(overlay) = area.overlay.as_ref().or(options.default_overlay.as_ref()) else {
            continue;
        };
        let [fr, fg, fb] = overlay.fill_color;
        for quad in &area.quads {
            if quad.is_empty() {
                continue;
            }
            let pdf_quad = to_pdf.transform_quad(*quad);
            overlay_stream.push_str("q\n");
            overlay_stream.push_str(&format!(
                "{} {} {} rg\n{} {} m {} {} l {} {} l {} {} l h f\n",
                num(fr.clamp(0.0, 1.0)),
                num(fg.clamp(0.0, 1.0)),
                num(fb.clamp(0.0, 1.0)),
                num(pdf_quad.ul.x),
                num(pdf_quad.ul.y),
                num(pdf_quad.ur.x),
                num(pdf_quad.ur.y),
                num(pdf_quad.lr.x),
                num(pdf_quad.lr.y),
                num(pdf_quad.ll.x),
                num(pdf_quad.ll.y),
            ));
            if let Some([br, bg, bb]) = overlay.border_color {
                overlay_stream.push_str(&format!(
                    "0.5 w {} {} {} RG\n{} {} m {} {} l {} {} l {} {} l h S\n",
                    num(br.clamp(0.0, 1.0)),
                    num(bg.clamp(0.0, 1.0)),
                    num(bb.clamp(0.0, 1.0)),
                    num(pdf_quad.ul.x),
                    num(pdf_quad.ul.y),
                    num(pdf_quad.ur.x),
                    num(pdf_quad.ur.y),
                    num(pdf_quad.lr.x),
                    num(pdf_quad.lr.y),
                    num(pdf_quad.ll.x),
                    num(pdf_quad.ll.y),
                ));
            }
            if let Some(text) = overlay.text.as_deref().filter(|t| !t.is_empty()) {
                needs_font = true;
                let bounds = pdf_quad.bounds();
                let chars = text.chars().count().max(1) as f32;
                let size = overlay.font_size.unwrap_or_else(|| {
                    (bounds.height() * 0.7)
                        .min(bounds.width() / (chars * 0.58))
                        .clamp(4.0, 24.0)
                });
                let est_w = chars * size * 0.52;
                let tx = bounds.x0 + ((bounds.width() - est_w) * 0.5).max(1.0);
                let ty = bounds.y0 + (bounds.height() - size * 0.72) * 0.5;
                let [tr, tg, tb] = overlay.text_color;
                overlay_stream.push_str(&format!(
                    "{} {} {} {} re W n\n{} {} {} rg\nBT /RuRedactF {} Tf 1 0 0 1 {} {} Tm ({}) Tj ET\n",
                    num(bounds.x0),
                    num(bounds.y0),
                    num(bounds.width()),
                    num(bounds.height()),
                    num(tr.clamp(0.0, 1.0)),
                    num(tg.clamp(0.0, 1.0)),
                    num(tb.clamp(0.0, 1.0)),
                    num(size),
                    num(tx),
                    num(ty),
                    escape_pdf_literal(text)
                ));
            }
            overlay_stream.push_str("Q\n");
        }
    }

    if overlay_stream.is_empty() {
        return Ok(());
    }

    // Wrap original page content in q ... Q and append the overlay stream.
    let existing = read::page_content(&file, &page)?;
    let mut combined = Vec::with_capacity(existing.len() + overlay_stream.len() + 8);
    if !existing.is_empty() {
        combined.extend_from_slice(b"q\n");
        combined.extend_from_slice(&existing);
        combined.extend_from_slice(b"\nQ\n");
    }
    combined.extend_from_slice(overlay_stream.as_bytes());

    let mut stream_dict = Dict::new();
    stream_dict.set("Filter", Object::name("FlateDecode"));
    let new_content = edit.add(Stream::new(
        stream_dict,
        encode_flate(&combined, FLATE_LEVEL),
    ));

    let mut resources = Dict::clone(&read::page_resources(&file, &page));
    if needs_font {
        let mut fonts = read::dict(&file, &resources, "Font");
        let mut helv = Dict::new();
        helv.set("Type", Object::name("Font"));
        helv.set("Subtype", Object::name("Type1"));
        helv.set("BaseFont", Object::name("Helvetica"));
        helv.set("Encoding", Object::name("WinAnsiEncoding"));
        fonts.set("RuRedactF", helv);
        resources.set("Font", fonts);
    }

    edit.update_dict(page_id, |dict| {
        dict.set("Contents", new_content);
        if needs_font {
            dict.set("Resources", resources);
        }
    })?;
    Ok(())
}

fn scrub_structure_tree(edit: &mut Edit, terms: &[String]) -> usize {
    let file = edit.file().clone();
    let root = file.root();
    let Some(struct_ref) = root.get("StructTreeRoot").and_then(Object::as_reference) else {
        return 0;
    };
    let mut visited = HashSet::new();
    let mut count = 0;
    scrub_struct_object(edit, struct_ref, terms, &mut visited, 0, &mut count);
    count
}

fn scrub_struct_object(
    edit: &mut Edit,
    id: ObjRef,
    terms: &[String],
    visited: &mut HashSet<u32>,
    depth: usize,
    count: &mut usize,
) {
    if depth >= MAX_STRUCT_DEPTH || !visited.insert(id.number) {
        return;
    }
    let file = edit.file().clone();
    let obj = file.object(id);
    let Some(dict) = obj.as_dict() else {
        return;
    };
    let mut updated = dict.clone();
    let mut modified = false;
    for key in ["ActualText", "Alt", "E", "T"] {
        if let Some(text) = read::text(&file, dict, key)
            && contains_any_term(&text, terms)
        {
            updated.remove(key);
            modified = true;
            *count += 1;
        }
    }
    if modified {
        edit.set(id, updated);
    }
    // Recurse into children (/K).
    let kids = match file.get(dict, "K") {
        Object::Array(items) => Vec::clone(&items),
        other => vec![other],
    };
    for kid in kids {
        if let Some(kid_ref) = kid.as_reference() {
            scrub_struct_object(edit, kid_ref, terms, visited, depth + 1, count);
        }
    }
}

fn scrub_metadata_and_navigation(edit: &mut Edit, terms: &[String]) -> usize {
    let mut count = 0;

    // 1. Metadata (/Info and XMP together via metadata module).
    let file = edit.file().clone();
    let mut meta = read_metadata(&file);
    let mut meta_changed = false;
    let scrub_opt = |field: &mut Option<String>, changed: &mut bool, cnt: &mut usize| {
        if let Some(val) = field.as_deref()
            && contains_any_term(val, terms)
        {
            *field = None;
            *changed = true;
            *cnt += 1;
        }
    };
    scrub_opt(&mut meta.title, &mut meta_changed, &mut count);
    scrub_opt(&mut meta.author, &mut meta_changed, &mut count);
    scrub_opt(&mut meta.subject, &mut meta_changed, &mut count);
    scrub_opt(&mut meta.keywords, &mut meta_changed, &mut count);
    scrub_opt(&mut meta.creator, &mut meta_changed, &mut count);
    scrub_opt(&mut meta.producer, &mut meta_changed, &mut count);
    let custom_keys: Vec<String> = meta
        .custom
        .iter()
        .filter(|(_, v)| contains_any_term(v, terms))
        .map(|(k, _)| k.clone())
        .collect();
    for key in custom_keys {
        meta.custom.remove(&key);
        meta_changed = true;
        count += 1;
    }
    if meta_changed {
        let updated = set_metadata(edit.file(), &meta);
        *edit = Edit::new(&updated);
    } else if let Object::Stream(xmp) = edit.file().get(&edit.file().root(), "Metadata") {
        // Also check raw XMP XML in case it had custom tags outside standard fields.
        let data = edit.file().stream_bytes(&xmp).data;
        let text = String::from_utf8_lossy(&data);
        if contains_any_term(&text, terms) {
            let updated = set_metadata(edit.file(), &meta);
            *edit = Edit::new(&updated);
            count += 1;
        }
    }

    // 2. Outlines (bookmarks).
    let file = edit.file().clone();
    if let Some(outline_ref) = file.root().get("Outlines").and_then(Object::as_reference) {
        let mut seen = HashSet::new();
        scrub_outline_node(edit, outline_ref, terms, &mut seen, &mut count);
    }

    // 3. Form field values (/V and /DV).
    let fields = read_fields(edit.file());
    for field in fields {
        let Some(field_id) = field.id else {
            continue;
        };
        let file = edit.file().clone();
        let val_hit = file
            .resolve(&field.value)
            .as_string()
            .is_some_and(|s| contains_any_term(&s.to_text(), terms));
        let dv_hit =
            read::text(&file, &field.dict, "DV").is_some_and(|s| contains_any_term(&s, terms));
        if val_hit || dv_hit {
            let _ = edit.update_dict(field_id, |dict| {
                if val_hit {
                    dict.remove("V");
                    dict.remove("AP");
                    count += 1;
                }
                if dv_hit {
                    dict.remove("DV");
                    count += 1;
                }
            });
        }
    }

    count
}

fn scrub_outline_node(
    edit: &mut Edit,
    id: ObjRef,
    terms: &[String],
    seen: &mut HashSet<u32>,
    count: &mut usize,
) {
    if !seen.insert(id.number) {
        return;
    }
    let file = edit.file().clone();
    let obj = file.object(id);
    let Some(dict) = obj.as_dict() else {
        return;
    };
    if let Some(title) = read::text(&file, dict, "Title")
        && contains_any_term(&title, terms)
    {
        let _ = edit.update_dict(id, |d| d.set("Title", PdfString::from_text("[Redacted]")));
        *count += 1;
    }
    if let Some(first) = dict.get("First").and_then(Object::as_reference) {
        scrub_outline_node(edit, first, terms, seen, count);
    }
    if let Some(next) = dict.get("Next").and_then(Object::as_reference) {
        scrub_outline_node(edit, next, terms, seen, count);
    }
}

fn scrub_attachments(edit: &mut Edit, terms: &[String]) -> usize {
    let file = edit.file().clone();
    let mut to_remove = Vec::new();
    for (name, spec) in file.attachments() {
        let name_hit = contains_any_term(&name, terms) || contains_any_term(&spec.name, terms);
        let desc_hit = spec
            .description
            .as_deref()
            .is_some_and(|d| contains_any_term(d, terms));
        let data_hit = spec
            .data(&file)
            .and_then(|d| String::from_utf8(d.data).ok())
            .is_some_and(|text| contains_any_term(&text, terms));
        if name_hit || desc_hit || data_hit {
            to_remove.push(name);
        }
    }
    let mut removed = 0;
    for name in to_remove {
        if edit.remove_attachment(&name) {
            removed += 1;
        }
    }
    removed
}

// =========================================================================
// Text extraction and verification helpers
// =========================================================================

fn extract_page_text(
    file: &File,
    loader: &Loader,
    page: &Page,
    out: &mut String,
) -> Result<(), ProtectError> {
    let resources = read::page_resources(file, page);
    let bytes = read::page_content(file, page)?;
    let mut visited_forms = HashSet::new();
    extract_stream_text(file, loader, &bytes, &resources, &mut visited_forms, 0, out);
    Ok(())
}

fn extract_stream_text(
    file: &File,
    loader: &Loader,
    bytes: &[u8],
    resources: &Arc<Dict>,
    visited_forms: &mut HashSet<u32>,
    depth: usize,
    out: &mut String,
) {
    if depth > 16 {
        return;
    }
    let mut current_font = None;
    let fonts = read::dict(file, resources, "Font");
    let xobjects = read::dict(file, resources, "XObject");

    for op in OperationParser::new(bytes, file.limits().max_depth) {
        match op {
            Operation::Font { name, .. } => {
                if let Some(font_obj) = fonts.get_bytes(name.as_bytes()) {
                    current_font = loader.font(font_obj).ok();
                }
            }
            Operation::ShowText(s)
            | Operation::NextLineShow(s)
            | Operation::NextLineShowSpaced { text: s, .. } => {
                decode_text_into(current_font.as_deref(), s.as_bytes(), out);
            }
            Operation::ShowAdjusted(items) => {
                for item in items.iter() {
                    if let TextItem::Text(s) = item {
                        decode_text_into(current_font.as_deref(), s.as_bytes(), out);
                    }
                }
            }
            Operation::BeginMarked {
                properties: Some(Properties::Inline(dict)),
                ..
            } => {
                for key in ["ActualText", "Alt"] {
                    if let Some(t) = read::text(file, &dict, key) {
                        out.push(' ');
                        out.push_str(&t);
                    }
                }
            }
            Operation::XObject(name) => {
                if let Some(obj) = xobjects.get_bytes(name.as_bytes()) {
                    let ok = obj
                        .as_reference()
                        .is_none_or(|id| visited_forms.insert(id.number));
                    if ok
                        && let Object::Stream(stream) = file.resolve(obj)
                        && read::name(file, &stream.dict, "Subtype").as_deref() == Some("Form")
                    {
                        let form_res = match file.get(&stream.dict, "Resources") {
                            Object::Dict(d) => d,
                            _ => Arc::clone(resources),
                        };
                        let decoded = file.stream_bytes(&stream).data;
                        extract_stream_text(
                            file,
                            loader,
                            &decoded,
                            &form_res,
                            visited_forms,
                            depth + 1,
                            out,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn decode_text_into(font: Option<&PdfFont>, bytes: &[u8], out: &mut String) {
    match font {
        Some(font) => {
            for code in font.decode(bytes) {
                out.push_str(code.text.as_str());
            }
        }
        None => {
            out.push_str(&decode_pdf_doc(bytes));
        }
    }
}

fn check_outline_nodes(
    file: &File,
    parent: &Dict,
    seen: &mut HashSet<u32>,
    check: &dyn Fn(&str, &str) -> Result<(), ProtectError>,
) -> Result<(), ProtectError> {
    let mut next = parent.get("First").and_then(Object::as_reference);
    while let Some(id) = next {
        if !seen.insert(id.number) {
            break;
        }
        let obj = file.object(id);
        let Some(dict) = obj.as_dict() else {
            break;
        };
        if let Some(title) = read::text(file, dict, "Title") {
            check("outline title", &title)?;
        }
        check_outline_nodes(file, dict, seen, check)?;
        next = dict.get("Next").and_then(Object::as_reference);
    }
    Ok(())
}

fn check_struct_node(
    file: &File,
    dict: &Dict,
    seen: &mut HashSet<u32>,
    depth: usize,
    check: &dyn Fn(&str, &str) -> Result<(), ProtectError>,
) -> Result<(), ProtectError> {
    if depth >= MAX_STRUCT_DEPTH {
        return Ok(());
    }
    for key in ["ActualText", "Alt", "E", "T"] {
        if let Some(text) = read::text(file, dict, key) {
            check(&format!("structure /{key}"), &text)?;
        }
    }
    let kids = match file.get(dict, "K") {
        Object::Array(items) => Vec::clone(&items),
        other => vec![other],
    };
    for kid in kids {
        if let Some(id) = kid.as_reference() {
            if !seen.insert(id.number) {
                continue;
            }
            if let Object::Dict(child) = file.object(id) {
                check_struct_node(file, &child, seen, depth + 1, check)?;
            }
        } else if let Some(child) = kid.as_dict() {
            check_struct_node(file, child, seen, depth + 1, check)?;
        }
    }
    Ok(())
}

fn contains_any_term(text: &str, terms: &[String]) -> bool {
    let folded = fold_for_search(text);
    let hay = folded.as_str();
    terms.iter().any(|term| {
        let needle = fold_for_search(term);
        let needle = needle.as_str().trim();
        !needle.is_empty() && hay.contains(needle)
    })
}

fn redact_annot_quads(file: &File, dict: &Dict, to_page: Matrix) -> Vec<Quad> {
    let nums = read::numbers(file, dict, "QuadPoints");
    if nums.len() >= 8 {
        let mut quads = Vec::with_capacity(nums.len() / 8);
        for chunk in nums.as_chunks::<8>().0 {
            let quad = Quad {
                ul: Point::new(chunk[0], chunk[1]),
                ur: Point::new(chunk[2], chunk[3]),
                ll: Point::new(chunk[4], chunk[5]),
                lr: Point::new(chunk[6], chunk[7]),
            };
            quads.push(to_page.transform_quad(quad));
        }
        return quads;
    }
    match read::rect(file, dict, "Rect") {
        Some(pdf_rect) => vec![to_page.transform_quad(Quad::from_rect(pdf_rect))],
        None => Vec::new(),
    }
}

fn redact_annot_overlay(file: &File, dict: &Dict) -> Option<RedactOverlay> {
    let ic = read::numbers(file, dict, "IC");
    let text = read::text(file, dict, "OverlayText").filter(|s| !s.is_empty());
    if ic.is_empty() && text.is_none() {
        return None;
    }
    let fill_color = match ic.as_slice() {
        [g] => [*g, *g, *g],
        [r, g, b, ..] => [*r, *g, *b],
        _ => [0.0, 0.0, 0.0],
    };
    Some(RedactOverlay {
        fill_color,
        text,
        text_color: [1.0, 1.0, 1.0],
        font_size: None,
        border_color: None,
    })
}

/// Tests whether an axis-aligned rectangle overlaps a convex quadrilateral.
fn rect_intersects_quad(rect: Rect, quad: Quad) -> bool {
    let q_bounds = quad.bounds();
    if rect.intersect(q_bounds).is_empty() {
        return false;
    }
    // Check if any corner or center of rect is in quad, or any corner of quad is in rect.
    let rect_pts = [
        Point::new(rect.x0, rect.y0),
        Point::new(rect.x1, rect.y0),
        Point::new(rect.x1, rect.y1),
        Point::new(rect.x0, rect.y1),
        Point::new((rect.x0 + rect.x1) * 0.5, (rect.y0 + rect.y1) * 0.5),
    ];
    if rect_pts.iter().any(|&p| quad.contains(p)) {
        return true;
    }
    let quad_pts = [quad.ul, quad.ur, quad.lr, quad.ll];
    if quad_pts.iter().any(|&p| rect.contains(p)) {
        return true;
    }
    // Check edge-edge intersections for diagonal quads crossing through a rect.
    let r_edges = [
        (rect_pts[0], rect_pts[1]),
        (rect_pts[1], rect_pts[2]),
        (rect_pts[2], rect_pts[3]),
        (rect_pts[3], rect_pts[0]),
    ];
    let q_edges = [
        (quad.ul, quad.ur),
        (quad.ur, quad.lr),
        (quad.lr, quad.ll),
        (quad.ll, quad.ul),
    ];
    for (a0, a1) in r_edges {
        for (b0, b1) in q_edges {
            if segments_intersect(a0, a1, b0, b1) {
                return true;
            }
        }
    }
    false
}

fn segments_intersect(a0: Point, a1: Point, b0: Point, b1: Point) -> bool {
    let orient = |p: Point, q: Point, r: Point| -> f64 {
        (f64::from(q.x) - f64::from(p.x)) * (f64::from(r.y) - f64::from(p.y))
            - (f64::from(q.y) - f64::from(p.y)) * (f64::from(r.x) - f64::from(p.x))
    };
    let o1 = orient(a0, a1, b0);
    let o2 = orient(a0, a1, b1);
    let o3 = orient(b0, b1, a0);
    let o4 = orient(b0, b1, a1);
    (o1 * o2 < 0.0) && (o3 * o4 < 0.0)
}

fn escape_pdf_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let byte = if ch.is_ascii() && (0x20..=0x7E).contains(&(ch as u8)) {
            ch as u8
        } else {
            b'?'
        };
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(char::from(byte));
            }
            _ => out.push(char::from(byte)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::NoCMaps;

    use super::*;
    use crate::protect::testing::{open_text, page_file, page_text, stream};
    use crate::resource::LoaderOptions;

    fn test_loader(file: File) -> Loader {
        Loader::new(
            file,
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        )
    }

    #[test]
    fn redacts_glyph_by_glyph_preserving_remaining_text_position_and_verifies_absent() {
        // Page is 200x100 (MediaBox [0 0 200 100]).
        // Text "AB SECRET CD" at (10, 50) in PDF space -> y_page = 100 - 50 = 50.
        let font = "5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding/FirstChar 32/LastChar 90/Widths[278 278 355 556 556 889 667 191 333 333 389 584 278 333 278 278 556 556 556 556 556 556 556 556 556 556 278 278 584 584 584 556 1015 667 667 722 722 667 611 778 722 278 500 667 556 833 722 778 667 778 722 667 611 722 667 944 667 667 611]>>endobj";
        let content = "BT /F1 10 Tf 10 50 Td (AB SECRET CD) Tj ET";
        let file = page_file("/Resources<</Font<</F1 5 0 R>>>>", content, font);
        let loader = test_loader(file.clone());

        // "AB " ends near x = 10 + (6.67 + 6.67 + 2.78) = 26.12; "SECRET" spans ~26..66.
        let area = RedactionArea::rect(0, Rect::new(25.0, 38.0, 67.0, 55.0));
        let opts = RedactOptions {
            default_overlay: Some(RedactOverlay::black()),
            extra_terms: vec!["SECRET".into()],
            verify_removed: true,
            ..RedactOptions::default()
        };
        let (clean, report) =
            redact(&file, &loader, &[area], &opts, &CancelToken::default()).expect("redacts");
        assert!(report.removed_glyphs >= 6);
        let text_out = page_text(&clean, 0);
        // "SECRET" is completely gone, "AB" and "CD" remain, and a TJ adjustment keeps CD in place!
        assert!(!text_out.contains("SECRET"), "stream: {text_out}");
        assert!(text_out.contains("AB"), "stream: {text_out}");
        assert!(text_out.contains("CD"), "stream: {text_out}");
        assert!(
            text_out.contains("TJ"),
            "expected TJ adjustment: {text_out}"
        );
        // Raw source must not contain "SECRET" either (no old revisions).
        assert!(!String::from_utf8_lossy(clean.source()).contains("SECRET"));
    }

    #[test]
    fn redacting_shared_image_keeps_other_page_intact() {
        // Two pages sharing image object 6 (2x2 gray image filled with 100).
        let img = stream(
            "/Type/XObject/Subtype/Image/Width 2/Height 2/BitsPerComponent 8/ColorSpace/DeviceGray",
            "dddd",
        );
        let c1 = stream("", "q 100 0 0 100 0 0 cm /Im1 Do Q");
        let file = open_text(&format!(
            "1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj \
             2 0 obj<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2/MediaBox[0 0 100 100]>>endobj \
             3 0 obj<</Type/Page/Parent 2 0 R/Resources<</XObject<</Im1 6 0 R>>>>/Contents 5 0 R>>endobj \
             4 0 obj<</Type/Page/Parent 2 0 R/Resources<</XObject<</Im1 6 0 R>>>>/Contents 5 0 R>>endobj \
             5 0 obj{c1}endobj \
             6 0 obj{img}endobj"
        ));
        let loader = test_loader(file.clone());
        // Blank top-left quadrant of page 0 only.
        let area = RedactionArea::rect(0, Rect::new(0.0, 0.0, 50.0, 50.0));
        let opts = RedactOptions {
            default_overlay: None,
            verify_removed: false,
            ..RedactOptions::default()
        };
        let (clean, report) =
            redact(&file, &loader, &[area], &opts, &CancelToken::default()).expect("redacts");
        assert_eq!(report.blanked_images, 1);

        // Page 0 and Page 1 must now point to DIFFERENT image objects (original stays whole on page 1).
        let p0_res = read::page_resources(&clean, &clean.page(0).expect("p0"));
        let p1_res = read::page_resources(&clean, &clean.page(1).expect("p1"));
        let im0 = read::dict(&clean, &p0_res, "XObject")
            .iter()
            .next()
            .map(|(_, v)| v.clone())
            .expect("im0");
        let im1 = read::dict(&clean, &p1_res, "XObject")
            .iter()
            .next()
            .map(|(_, v)| v.clone())
            .expect("im1");
        assert_ne!(im0, im1);
        let Object::Stream(s0) = clean.resolve(&im0) else {
            panic!("stream 0");
        };
        let Object::Stream(s1) = clean.resolve(&im1) else {
            panic!("stream 1");
        };
        let d0 = clean.stream_bytes(&s0).data;
        let d1 = clean.stream_bytes(&s1).data;
        // Page 0 pixel (0,0) blanked to 255; page 1 still all 100 ('d').
        assert_eq!(d0[0], 255);
        assert_eq!(d1, b"dddd");
    }
}
