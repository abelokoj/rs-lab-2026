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
    Dict, Edit, File, Lexer, ObjRef, Object, OpenOptions, Page, PdfString, Stream, SyntaxError,
    Token, decode_pdf_doc,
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
    /// Optional overlay text drawn inside the box.
    pub text: Option<String>,
    /// RGB color of the overlay text (each channel in `0.0..=1.0`).
    pub text_color: [f32; 3],
    /// Optional explicit font size in points. Automatically fitted when `None`.
    pub font_size: Option<f32>,
    /// Optional RGB border color.
    pub border_color: Option<[f32; 3]>,
    /// Horizontal alignment of [`Self::text`] (`/Q`).
    pub align: crate::interactive::TextAlign,
    /// Repeat [`Self::text`] to fill the redaction box (`/Repeat`).
    pub repeat: bool,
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
            align: crate::interactive::TextAlign::Center,
            repeat: false,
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
            align: crate::interactive::TextAlign::Center,
            repeat: false,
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
    /// Embedded files (`/Names /EmbeddedFiles` and `/FileAttachment` annotations) that were not
    /// text-redacted (for example when `scrub_attachments` is disabled, or binary/embedded PDF
    /// payloads that require separate inspection).
    pub uninspected_attachments: Vec<String>,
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
    let mut unredacted_page_text = String::new();
    for page_index in 0..page_count {
        if !by_page.contains_key(&page_index)
            && let Ok(unredacted_page) = file.page(page_index)
        {
            let _ = extract_page_text(file, loader, &unredacted_page, &mut unredacted_page_text);
            unredacted_page_text.push(' ');
        }
    }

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
        let page_bounds = edit
            .file()
            .page(page_index)
            .map(|p| p.geometry(edit.file()).bounds())
            .unwrap_or(Rect::new(0.0, 0.0, 612.0, 792.0));
        let mut filter = PageRedactor::new(quads, page_bounds, options);
        rewrite_pages(&mut edit, loader, &[page_index], &mut filter, cancel)?;
        filter.merge_into(&mut report, &mut unredacted_page_text);
    }

    // 2. Delete page thumbnails & `/PieceInfo`, remove overlapping annotations/links, & append
    // overlay rectangles in PDF user space.
    for (&page_index, page_areas) in &by_page {
        cancel.check()?;
        let quads: Vec<Quad> = page_areas
            .iter()
            .flat_map(|area| area.quads.iter().copied())
            .filter(|q| !q.is_empty())
            .collect();
        scrub_redacted_page_artifacts(&mut edit, page_index)?;
        if options.annotations == RedactAnnotations::RemoveOverlapping {
            report.removed_annotations +=
                remove_overlapping_annotations(&mut edit, page_index, &quads)?;
        }
        draw_overlays(&mut edit, page_index, page_areas, options)?;
    }

    if !by_page.is_empty() {
        // Also strip catalog `/PieceInfo` so application private data cannot retain pre-redaction
        // page state.
        edit.update_root(|root| {
            root.remove("PieceInfo");
        });
    }

    // Collect terms to scrub from structure, metadata, outlines, form values, and attachments.
    let mut scrub_terms: Vec<String> = Vec::new();
    let mut strict_terms: Vec<String> = Vec::new();
    for term in &options.extra_terms {
        let trimmed = term.trim();
        if !trimmed.is_empty() {
            if !scrub_terms.iter().any(|t| t == trimmed) {
                scrub_terms.push(trimmed.to_owned());
            }
            if !strict_terms.iter().any(|t| t == trimmed) {
                strict_terms.push(trimmed.to_owned());
            }
        }
    }
    let folded_kept = fold_for_search(&unredacted_page_text);
    for run in &report.removed_text {
        let trimmed = run.trim();
        if trimmed.chars().count() >= 2 && !scrub_terms.iter().any(|t| t == trimmed) {
            scrub_terms.push(trimmed.to_owned());
            let folded_run = fold_for_search(trimmed);
            let needle = folded_run.as_str().trim();
            if !needle.is_empty() && !folded_kept.as_str().contains(needle) {
                strict_terms.push(trimmed.to_owned());
            }
        }
    }

    // 3. Scrub structure tree ActualText / Alt / E / T.
    if options.scrub_structure && !scrub_terms.is_empty() {
        report.scrubbed_structure_entries += scrub_structure_tree(&mut edit, &scrub_terms);
    }

    // 4. Scrub metadata (/Info, XMP, and page /Metadata), outlines, and form field values.
    if options.scrub_metadata && !scrub_terms.is_empty() {
        report.scrubbed_metadata_entries += scrub_metadata_and_navigation(&mut edit, &scrub_terms);
    }

    // 5. Scrub attachments on request.
    let scrubbed_text_attachments = options.scrub_attachments && !scrub_terms.is_empty();
    if scrubbed_text_attachments {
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
    let clean =
        File::open_with_security(Arc::from(rewritten_bytes), &open_opts, committed.security())?;

    report.uninspected_attachments =
        collect_uninspected_attachments(&clean, scrubbed_text_attachments);

    // 7. Post-redaction verification check.
    if options.verify_removed {
        let check_loader = loader.with_file(clean.clone());
        let att_check = if options.scrub_attachments {
            AttachmentCheck::Include
        } else {
            AttachmentCheck::Skip
        };
        // Verify geometrically that no non-overlay glyphs remain inside any redacted area (even
        // for fonts without `ToUnicode` or single-character redactions).
        if options.text != RedactTextMode::Keep {
            verify_areas_clear(&check_loader, &by_page, options.text, cancel)?;
        }
        if !strict_terms.is_empty() {
            verify_text_absent(&clean, &check_loader, &strict_terms, att_check, cancel)?;
        }
        // Even for terms that legitimately also exist on unredacted parts of the document, verify
        // they were scrubbed from metadata, bookmarks, and structure when scrubbing is enabled.
        if !scrub_terms.is_empty() {
            verify_non_page_places_absent(
                &clean,
                &scrub_terms,
                options.scrub_metadata,
                options.scrub_structure,
                att_check,
                cancel,
            )?;
        }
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
            let committed_annots = edit.commit();
            let bytes = write(
                &committed_annots,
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
            result = File::open_with_security(
                Arc::from(bytes),
                &open_opts,
                committed_annots.security(),
            )?;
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

    // 7. Live reachable auxiliary text/XML streams (such as /XFA packets or JavaScript streams)
    // and garbage-collected / raw file string & dead-revision inspection.
    for id in reachable_object_ids(file) {
        cancel.check()?;
        if let Object::Stream(stream) = file.object(id) {
            let subtype = read::name(file, &stream.dict, "Subtype");
            let obj_type = read::name(file, &stream.dict, "Type");
            if matches!(obj_type.as_deref(), Some("XRef" | "ObjStm" | "Metadata"))
                || matches!(
                    subtype.as_deref(),
                    Some("Image" | "Form" | "Type1C" | "CIDFontType0C" | "OpenType")
                )
                || stream.dict.contains_key("Length1")
                || (attachments == AttachmentCheck::Skip
                    && obj_type.as_deref() == Some("EmbeddedFile"))
            {
                continue;
            }
            let decoded = file.stream_bytes(&stream);
            // If it begins like XML/HTML (e.g. XFA packet), inspect its UTF-8 text; otherwise
            // inspect any PDF string literals inside it.
            let trimmed_bytes = trim_ascii_ws(&decoded.data);
            if trimmed_bytes.starts_with(b"<")
                && let Ok(xml_text) = std::str::from_utf8(&decoded.data)
            {
                check_str(&format!("stream object {}", id.number), xml_text)?;
            } else {
                scan_pdf_strings_in_bytes(
                    &decoded.data,
                    false,
                    &format!("stream object {}", id.number),
                    &check_str,
                )?;
            }
        }
    }

    // When `file` has uncommitted in-memory edits (`file.is_changed()`), `file.source()` still
    // holds the pre-edit buffer before garbage-collected serialization; materialize a compacted
    // rewrite so we check the actual output bytes rather than stale pre-edit bytes. When
    // `!file.is_changed()`, scan `file.source()` directly so leaked older incremental revisions or
    // unreferenced dead objects in a saved file are caught without false positives on PDF syntax
    // names/keywords like `/Page` or `/Font`.
    let owned_rewritten;
    let raw_bytes: &[u8] = if file.is_changed() {
        owned_rewritten = write(
            file,
            &WriteOptions {
                mode: WriteMode::Rewrite,
                garbage: Garbage::Compact,
                ..WriteOptions::default()
            },
        )?;
        &owned_rewritten
    } else {
        file.source()
    };
    if !raw_bytes.is_empty() {
        let excluded_att_streams = if attachments == AttachmentCheck::Skip {
            collect_embedded_file_stream_offsets(raw_bytes, file)
        } else {
            Vec::new()
        };
        scan_raw_pdf_bytes(raw_bytes, &excluded_att_streams, &check_str, cancel)?;
    }

    Ok(())
}

fn verify_non_page_places_absent(
    file: &File,
    terms: &[String],
    check_meta: bool,
    check_struct: bool,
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
    if check_meta {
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
        if let Object::Dict(info) = file.get(file.trailer(), "Info") {
            for (key, value) in info.iter() {
                if let Some(text) = file.resolve(value).as_string().map(PdfString::to_text) {
                    check_str(&format!("/Info /{key}"), &text)?;
                }
            }
        }
        if let Object::Stream(xmp) = file.get(&file.root(), "Metadata") {
            let data = file.stream_bytes(&xmp).data;
            check_str("XMP metadata", &String::from_utf8_lossy(&data))?;
        }
        let outlines = file.get(&file.root(), "Outlines");
        if let Some(dict) = outlines.as_dict() {
            let mut seen = HashSet::new();
            check_outline_nodes(file, dict, &mut seen, &check_str)?;
        }
    }
    if check_struct {
        let struct_root = file.get(&file.root(), "StructTreeRoot");
        if let Some(dict) = struct_root.as_dict() {
            let mut seen = HashSet::new();
            check_struct_node(file, dict, &mut seen, 0, &check_str)?;
        }
    }
    if attachments == AttachmentCheck::Include {
        for (name, spec) in file.attachments() {
            cancel.check()?;
            check_str(&format!("attachment name {name}"), &name)?;
            if let Some(decoded) = spec.data(file)
                && let Ok(text) = std::str::from_utf8(&decoded.data)
            {
                check_str(&format!("attachment {name} data"), text)?;
            }
        }
    }
    Ok(())
}

fn verify_areas_clear(
    loader: &Loader,
    by_page: &BTreeMap<usize, Vec<&RedactionArea>>,
    text_mode: RedactTextMode,
    cancel: &CancelToken,
) -> Result<(), ProtectError> {
    struct AreaInspector {
        quads: Vec<Quad>,
        text_mode: RedactTextMode,
        leaked: Option<String>,
    }
    impl ContentFilter for AreaInspector {
        fn operation(
            &mut self,
            operation: &Operation,
            context: &mut FilterContext<'_>,
        ) -> Result<Step, ContentError> {
            if self.leaked.is_some() || !operation.shows_text() {
                return Ok(Step::Keep);
            }
            let state = context.state();
            // Skip our own redaction overlay label font.
            if let Some(font) = &state.text.font
                && font.name() == "Helvetica"
                && state
                    .text
                    .font_object
                    .as_dict()
                    .is_some_and(|d| !d.contains_key("Widths") && !d.contains_key("FontDescriptor"))
            {
                // Still check below unless it came from /RuRedactF; check font operator via name:
            }
            let mut text = state.text.clone();
            if self.text_mode == RedactTextMode::RemoveInvisibleOnly
                && text.mode.painting != GlyphPainting::Invisible
            {
                return Ok(Step::Keep);
            }
            // Ignore overlay labels drawn with /RuRedactF.
            if let Some(res_fonts) = context
                .resources()
                .get("Font")
                .and_then(|o| context.loader().file().resolve(o).as_dict().cloned())
                && let Some(overlay_font) = res_fonts.get("RuRedactF")
                && *overlay_font == text.font_object
            {
                return Ok(Step::Keep);
            }
            let ctm = state.ctm;
            if let Some(font) = text.font.clone() {
                let mode = font.writing_mode();
                text.show(operation, |code, glyph_mat| {
                    if self.leaked.is_some() {
                        return;
                    }
                    let advance = match (mode, &code.vertical) {
                        (WritingMode::Vertical, Some(v)) => v.advance,
                        _ => code.width,
                    };
                    let em_box = glyph_em_box(&font, code, mode, advance);
                    let full = glyph_mat.concat(ctm);
                    let page_box = full.transform_rect(em_box);
                    let origin = full.transform_point(Point::new(0.0, 0.0));
                    let end_pt = full.transform_point(match mode {
                        WritingMode::Horizontal => Point::new(advance, 0.0),
                        WritingMode::Vertical => Point::new(0.0, advance),
                    });
                    if glyph_intersects_quads(page_box, origin, end_pt, &self.quads) {
                        let label = if code.text.as_str().is_empty() {
                            format!("unmapped glyph code {:#x}", code.code)
                        } else {
                            code.text.as_str().to_owned()
                        };
                        self.leaked = Some(label);
                    }
                });
            }
            Ok(Step::Keep)
        }

        fn needs_position(&self) -> bool {
            true
        }
    }

    for (&page_index, page_areas) in by_page {
        cancel.check()?;
        let quads: Vec<Quad> = page_areas
            .iter()
            .flat_map(|a| a.quads.iter().copied())
            .filter(|q| !q.is_empty())
            .collect();
        if quads.is_empty() {
            continue;
        }
        let mut inspector = AreaInspector {
            quads,
            text_mode,
            leaked: None,
        };
        crate::content::inspect_page(loader, page_index, &mut inspector, cancel)?;
        if let Some(leaked) = inspector.leaked {
            return Err(ProtectError::TextRemains(format!(
                "page {} redacted area ({leaked})",
                page_index + 1
            )));
        }
    }
    Ok(())
}

fn trim_ascii_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn reachable_object_ids(file: &File) -> Vec<ObjRef> {
    let mut visited = HashSet::new();
    let mut queue = Vec::new();
    let mut order = Vec::new();

    let enqueue_from = |obj: &Object, queue: &mut Vec<Object>| {
        let mut stack = vec![obj.clone()];
        while let Some(cur) = stack.pop() {
            match cur {
                Object::Reference(id) => queue.push(Object::Reference(id)),
                Object::Array(items) => {
                    for item in items.iter() {
                        stack.push(item.clone());
                    }
                }
                Object::Dict(dict) => {
                    for (_, val) in dict.iter() {
                        stack.push(val.clone());
                    }
                }
                Object::Stream(stream) => {
                    for (_, val) in stream.dict.iter() {
                        stack.push(val.clone());
                    }
                }
                _ => {}
            }
        }
    };

    for (key, val) in file.trailer().iter() {
        if key != "Prev" && key != "Encrypt" {
            enqueue_from(val, &mut queue);
        }
    }
    while let Some(obj) = queue.pop() {
        if let Object::Reference(id) = obj
            && visited.insert(id.number)
        {
            order.push(id);
            let target = file.object(id);
            enqueue_from(&target, &mut queue);
        }
    }
    order
}

fn collect_embedded_file_stream_offsets(_raw: &[u8], file: &File) -> Vec<u32> {
    let mut ids = Vec::new();
    for id in file.object_ids() {
        if let Object::Stream(s) = file.object(id)
            && read::name(file, &s.dict, "Type").as_deref() == Some("EmbeddedFile")
        {
            ids.push(id.number);
        }
    }
    ids
}

fn scan_raw_pdf_bytes(
    raw: &[u8],
    excluded_obj_nums: &[u32],
    check_str: &dyn Fn(&str, &str) -> Result<(), ProtectError>,
    cancel: &CancelToken,
) -> Result<(), ProtectError> {
    let mut lexer = Lexer::new(raw, 0);
    let mut current_obj_num: Option<u32> = None;
    let mut prev_int1: Option<i64> = None;
    let mut prev_int2: Option<i64> = None;
    let mut last_dict_flate = false;
    let mut in_dict_depth = 0_usize;
    let mut joined_strings = String::new();

    loop {
        cancel.check()?;
        let token = lexer.next_token();
        match token {
            Token::Eof => break,
            Token::Int(n) => {
                prev_int1 = prev_int2;
                prev_int2 = Some(n);
            }
            Token::DictOpen => {
                if in_dict_depth == 0 {
                    last_dict_flate = false;
                }
                in_dict_depth += 1;
            }
            Token::DictClose => {
                in_dict_depth = in_dict_depth.saturating_sub(1);
            }
            Token::Name(name) => {
                if in_dict_depth > 0 && name == "FlateDecode" {
                    last_dict_flate = true;
                }
            }
            Token::String(s) => {
                prev_int1 = None;
                prev_int2 = None;
                let skip = current_obj_num.is_some_and(|n| excluded_obj_nums.contains(&n));
                if !skip {
                    let text = s.to_text();
                    check_str("raw file bytes", &text)?;
                    joined_strings.push_str(&text);
                }
            }
            Token::Keyword(kw) => {
                if kw == b"obj" {
                    current_obj_num = prev_int1.and_then(|n| u32::try_from(n).ok());
                    joined_strings.clear();
                } else if kw == b"endobj" {
                    if !joined_strings.is_empty() {
                        check_str("raw file bytes", &joined_strings)?;
                        joined_strings.clear();
                    }
                    current_obj_num = None;
                    last_dict_flate = false;
                } else if matches!(kw, b"Tj" | b"TJ" | b"'" | b"\"") {
                    if !joined_strings.is_empty() {
                        check_str("raw file bytes", &joined_strings)?;
                        joined_strings.clear();
                    }
                } else if kw == b"stream" {
                    if !joined_strings.is_empty() {
                        check_str("raw file bytes", &joined_strings)?;
                        joined_strings.clear();
                    }
                    let mut stream_start = lexer.position();
                    if raw.get(stream_start) == Some(&b'\r') {
                        stream_start += 1;
                    }
                    if raw.get(stream_start) == Some(&b'\n') {
                        stream_start += 1;
                    }
                    let rest = raw.get(stream_start..).unwrap_or_default();
                    let rel_end = rest
                        .windows(9)
                        .position(|w| w == b"endstream")
                        .unwrap_or(rest.len());
                    let mut payload = &rest[..rel_end];
                    if payload.ends_with(b"\r\n") {
                        payload = &payload[..payload.len() - 2];
                    } else if payload.ends_with(b"\n") || payload.ends_with(b"\r") {
                        payload = &payload[..payload.len() - 1];
                    }
                    let skip = current_obj_num.is_some_and(|n| excluded_obj_nums.contains(&n));
                    if !skip {
                        if last_dict_flate {
                            let decoded = rupdf_codec::decode(
                                payload,
                                &rupdf_codec::Filter::Flate(rupdf_codec::Predictor::default()),
                                4 * 1024 * 1024,
                            );
                            if decoded.error.is_none() && !decoded.data.is_empty() {
                                scan_pdf_strings_in_bytes(
                                    &decoded.data,
                                    true,
                                    "raw file bytes",
                                    check_str,
                                )?;
                            }
                        } else {
                            scan_pdf_strings_in_bytes(payload, true, "raw file bytes", check_str)?;
                        }
                    }
                    let next_pos = (stream_start + rel_end + 9).min(raw.len());
                    lexer.seek(next_pos);
                    last_dict_flate = false;
                }
                prev_int1 = None;
                prev_int2 = None;
            }
            _ => {
                prev_int1 = None;
                prev_int2 = None;
            }
        }
    }
    if !joined_strings.is_empty() {
        check_str("raw file bytes", &joined_strings)?;
    }
    Ok(())
}

fn scan_pdf_strings_in_bytes(
    data: &[u8],
    also_check_xml: bool,
    place: &str,
    check_str: &dyn Fn(&str, &str) -> Result<(), ProtectError>,
) -> Result<(), ProtectError> {
    let trimmed = trim_ascii_ws(data);
    if also_check_xml
        && trimmed.starts_with(b"<")
        && let Ok(xml) = std::str::from_utf8(data)
    {
        return check_str(place, xml);
    }
    // Only lex streams that look like printable ASCII / PDF content rather than binary font/image data.
    if data
        .iter()
        .take(256)
        .filter(|&&b| b < 0x09 || (b > 0x0D && b < 0x20))
        .count()
        > 8
    {
        return Ok(());
    }
    let mut sub = Lexer::new(data, 0);
    let mut run = String::new();
    loop {
        match sub.next_token() {
            Token::Eof => break,
            Token::String(s) => {
                let t = s.to_text();
                check_str(place, &t)?;
                run.push_str(&t);
            }
            Token::Keyword(b"Tj" | b"TJ" | b"'" | b"\"" | b"ET") if !run.is_empty() => {
                check_str(place, &run)?;
                run.clear();
            }
            _ => {}
        }
    }
    if !run.is_empty() {
        check_str(place, &run)?;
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
    page_bounds: Rect,
    options: &'a RedactOptions,
    /// Per-stream-depth buffered paths (since Form `XObject`s nest).
    paths: BTreeMap<usize, BufferedPath>,
    /// Per-stream-depth active clip rectangle and `q`/`Q` clip stack in page space.
    active_clips: BTreeMap<usize, Option<Rect>>,
    clip_stacks: BTreeMap<usize, Vec<Option<Rect>>>,
    removed_glyphs: usize,
    removed_runs: Vec<String>,
    pending_removed_run: String,
    last_removed_end: Option<(Point, f32)>,
    kept_text: String,
    blanked_images: usize,
    removed_images: usize,
    removed_paths: usize,
    scrubbed_marked: usize,
}

impl<'a> PageRedactor<'a> {
    fn new(quads: Vec<Quad>, page_bounds: Rect, options: &'a RedactOptions) -> Self {
        Self {
            quads,
            page_bounds,
            options,
            paths: BTreeMap::new(),
            active_clips: BTreeMap::new(),
            clip_stacks: BTreeMap::new(),
            removed_glyphs: 0,
            removed_runs: Vec::new(),
            pending_removed_run: String::new(),
            last_removed_end: None,
            kept_text: String::new(),
            blanked_images: 0,
            removed_images: 0,
            removed_paths: 0,
            scrubbed_marked: 0,
        }
    }

    fn flush_removed_run(&mut self) {
        if !self.pending_removed_run.is_empty() {
            let run = std::mem::take(&mut self.pending_removed_run);
            self.removed_runs.push(run);
        }
        self.last_removed_end = None;
    }

    fn push_removed_glyph_text(&mut self, piece: &str, origin: Point, end_pt: Point, em_px: f32) {
        if let Some((prev_end, prev_em)) = self.last_removed_end {
            let ref_em = prev_em.max(em_px).max(1.0);
            let dist = ((origin.x - prev_end.x).hypot(origin.y - prev_end.y)).abs();
            let dy = (origin.y - prev_end.y).abs();
            if dy <= ref_em * 0.65 && dist <= ref_em * 2.5 {
                if dist > ref_em * 0.22
                    && !self.pending_removed_run.is_empty()
                    && !self.pending_removed_run.ends_with(' ')
                    && !piece.starts_with(' ')
                {
                    self.pending_removed_run.push(' ');
                }
            } else {
                self.flush_removed_run();
            }
        }
        self.pending_removed_run.push_str(piece);
        self.last_removed_end = Some((end_pt, em_px));
    }

    fn merge_into(mut self, report: &mut RedactionReport, unredacted_page_text: &mut String) {
        self.flush_removed_run();
        if !self.kept_text.is_empty() {
            unredacted_page_text.push_str(&self.kept_text);
            unredacted_page_text.push(' ');
        }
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
        let font = text.font.clone();
        let ctm = state.ctm;
        let mode = font
            .as_ref()
            .map_or(WritingMode::Horizontal, |f| f.writing_mode());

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
                    if let Some(font) = &font {
                        let mut offset = 0;
                        for code in font.decode(raw) {
                            let step = code.len.max(1).min(raw.len().saturating_sub(offset));
                            let slice = raw.get(offset..offset + step).unwrap_or_default();
                            offset += step;

                            let mut glyph_mat =
                                Matrix::scale(code.scale_x, 1.0).concat(text.glyph_matrix());
                            let mut advance = code.width;
                            if let (WritingMode::Vertical, Some(vertical)) = (mode, &code.vertical)
                            {
                                glyph_mat = Matrix::scale(code.scale_x, 1.0)
                                    .concat(Matrix::translate(
                                        -vertical.origin.x,
                                        -vertical.origin.y,
                                    ))
                                    .concat(text.glyph_matrix());
                                advance = vertical.advance;
                            }

                            let em_box = glyph_em_box(font, &code, mode, advance);
                            let full = glyph_mat.concat(ctm);
                            let page_box = full.transform_rect(em_box);
                            let origin = full.transform_point(Point::new(0.0, 0.0));
                            let end_pt = full.transform_point(match mode {
                                WritingMode::Horizontal => Point::new(advance, 0.0),
                                WritingMode::Vertical => Point::new(0.0, advance),
                            });
                            let em_px = full
                                .transform_vector(Point::new(0.0, 1.0))
                                .x
                                .hypot(full.transform_vector(Point::new(0.0, 1.0)).y)
                                .max(
                                    full.transform_vector(Point::new(1.0, 0.0))
                                        .x
                                        .hypot(full.transform_vector(Point::new(1.0, 0.0)).y),
                                );

                            let mut dist = advance * text.size + text.char_spacing;
                            if code.is_space {
                                dist += text.word_spacing;
                            }
                            advance_text(&mut text, dist, mode);

                            if glyph_intersects_quads(page_box, origin, end_pt, &self.quads) {
                                any_removed = true;
                                self.removed_glyphs += 1;
                                self.push_removed_glyph_text(
                                    code.text.as_str(),
                                    origin,
                                    end_pt,
                                    em_px,
                                );
                                flush_kept(&mut kept_bytes, &mut out_items);
                                pending_skip_dist += dist;
                            } else {
                                self.flush_removed_run();
                                self.kept_text.push_str(code.text.as_str());
                                flush_skip(&mut pending_skip_dist, text.size, &mut out_items);
                                kept_bytes.extend_from_slice(slice);
                            }
                        }
                    } else {
                        // Missing or damaged font resource: approximate 0.5 em advance per byte so
                        // text inside a redacted area is never left behind.
                        for &byte in raw {
                            let full = text.glyph_matrix().concat(ctm);
                            let advance = 0.5_f32;
                            let em_box = Rect::new(0.0, -0.22, advance, 0.85);
                            let page_box = full.transform_rect(em_box);
                            let origin = full.transform_point(Point::new(0.0, 0.0));
                            let end_pt = full.transform_point(Point::new(advance, 0.0));
                            let em_px = full
                                .transform_vector(Point::new(0.0, 1.0))
                                .x
                                .hypot(full.transform_vector(Point::new(0.0, 1.0)).y);
                            let piece = decode_pdf_doc(&[byte]);
                            let mut dist = advance * text.size + text.char_spacing;
                            if byte == b' ' {
                                dist += text.word_spacing;
                            }
                            advance_text(&mut text, dist, WritingMode::Horizontal);

                            if glyph_intersects_quads(page_box, origin, end_pt, &self.quads) {
                                any_removed = true;
                                self.removed_glyphs += 1;
                                self.push_removed_glyph_text(&piece, origin, end_pt, em_px);
                                flush_kept(&mut kept_bytes, &mut out_items);
                                pending_skip_dist += dist;
                            } else {
                                self.flush_removed_run();
                                self.kept_text.push_str(&piece);
                                flush_skip(&mut pending_skip_dist, text.size, &mut out_items);
                                kept_bytes.push(byte);
                            }
                        }
                    }
                }
            }
        }

        if !self.kept_text.ends_with(' ') && !self.kept_text.is_empty() {
            self.kept_text.push(' ');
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
                if is_inline
                    && !blanked.dict.contains_key("SMask")
                    && !blanked.dict.contains_key("Mask")
                {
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

        // Track q / Q graphics state stack for active clip bounds used by `sh` shading redaction.
        if matches!(operation, Operation::Save) {
            let cur = self.active_clips.get(&depth).copied().flatten();
            self.clip_stacks.entry(depth).or_default().push(cur);
        } else if matches!(operation, Operation::Restore) {
            let prev = self
                .clip_stacks
                .get_mut(&depth)
                .and_then(Vec::pop)
                .flatten();
            self.active_clips.insert(depth, prev);
        }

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
            let raw_clip_bounds = buf.path.transformed(context.state().ctm).bounds();
            let mut page_bounds = raw_clip_bounds;
            if buf.clip.is_some() && raw_clip_bounds.is_valid() {
                let next_clip = match self.active_clips.get(&depth).copied().flatten() {
                    Some(prev) => prev.intersect(raw_clip_bounds),
                    None => raw_clip_bounds,
                };
                self.active_clips.insert(depth, Some(next_clip));
            }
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
            Operation::Shading(name) if self.options.graphics != RedactGraphicsMode::Keep => {
                let ctm = context.state().ctm;
                let active_clip = self.active_clips.get(&depth).copied().flatten();
                let mut bounds = context
                    .resource(ResourceKind::Shading, name)
                    .and_then(|listed| {
                        let file = context.loader().file();
                        let resolved = file.resolve(&listed);
                        let dict = resolved.as_dict()?;
                        let bbox = read::rect(file, dict, "BBox")?;
                        Some(ctm.transform_rect(bbox))
                    })
                    .unwrap_or_else(|| active_clip.unwrap_or(self.page_bounds));
                if let Some(clip) = active_clip {
                    bounds = bounds.intersect(clip);
                }
                let remove_shading = match self.options.graphics {
                    RedactGraphicsMode::Keep => false,
                    RedactGraphicsMode::RemoveIfTouched => self.touches_area(bounds),
                    RedactGraphicsMode::RemoveIfCovered => self.covered_by_area(bounds),
                };
                if remove_shading {
                    self.removed_paths += 1;
                    return Ok(Step::Drop);
                }
            }
            // Strip ActualText / Alt / E from inline or named BDC property dictionaries when
            // scrubbing structure.
            Operation::BeginMarked {
                tag,
                properties: Some(Properties::Inline(dict)),
            } if self.options.scrub_structure
                && (dict.contains_key("ActualText")
                    || dict.contains_key("Alt")
                    || dict.contains_key("E")) =>
            {
                let mut cleaned = Dict::clone(dict);
                cleaned.remove("ActualText");
                cleaned.remove("Alt");
                cleaned.remove("E");
                self.scrubbed_marked += 1;
                return Ok(Step::Replace(vec![Operation::BeginMarked {
                    tag: tag.clone(),
                    properties: Some(Properties::Inline(Arc::new(cleaned))),
                }]));
            }
            Operation::BeginMarked {
                tag,
                properties: Some(Properties::Named(prop_name)),
            } if self.options.scrub_structure => {
                if let Some(prop_obj) = context.resource(ResourceKind::Properties, prop_name) {
                    let file = context.loader().file();
                    if let Some(dict) = file.resolve(&prop_obj).as_dict()
                        && (dict.contains_key("ActualText")
                            || dict.contains_key("Alt")
                            || dict.contains_key("E"))
                    {
                        let mut cleaned = Dict::clone(dict);
                        cleaned.remove("ActualText");
                        cleaned.remove("Alt");
                        cleaned.remove("E");
                        self.scrubbed_marked += 1;
                        return Ok(Step::Replace(vec![Operation::BeginMarked {
                            tag: tag.clone(),
                            properties: Some(Properties::Inline(Arc::new(cleaned))),
                        }]));
                    }
                }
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

fn glyph_em_box(
    font: &PdfFont,
    code: &crate::resource::CharCode,
    mode: WritingMode,
    advance: f32,
) -> Rect {
    let cell_box = match mode {
        WritingMode::Horizontal => {
            if let Some(t3_bounds) = font.type3().and_then(|t3| t3.bounds) {
                t3_bounds
            } else {
                let w = if code.width > 0.01 { code.width } else { 0.25 };
                Rect::new(0.0, -0.22, w, 0.85)
            }
        }
        WritingMode::Vertical => {
            let h = if advance < -0.01 { advance } else { -0.25 };
            Rect::new(-0.5, h, 0.5, 0.0)
        }
    };
    let outline_box = font
        .font()
        .and_then(|f| {
            code.glyph
                .filter(|g| *g != rupdf_font::GlyphId::NOTDEF)
                .map(|g| f.glyph_bounds(g))
        })
        .filter(|r| !r.is_empty());
    match outline_box {
        Some(ob) => ob.enclose(cell_box),
        None => cell_box,
    }
}

fn glyph_intersects_quads(page_box: Rect, origin: Point, end_pt: Point, quads: &[Quad]) -> bool {
    if !page_box.is_empty()
        && quads
            .iter()
            .any(|quad| rect_intersects_quad(page_box, *quad))
    {
        return true;
    }
    // Handle zero-size or 1D collapsed matrices (hidden 0 pt text).
    quads.iter().any(|quad| {
        quad.contains(origin)
            || quad.contains(end_pt)
            || [
                (quad.ul, quad.ur),
                (quad.ur, quad.lr),
                (quad.lr, quad.ll),
                (quad.ll, quad.ul),
            ]
            .iter()
            .any(|&(q0, q1)| segments_intersect(origin, end_pt, q0, q1))
    })
}

fn pixel_bounds_for_quads(
    width: usize,
    height: usize,
    inv: Matrix,
    quads: &[Quad],
) -> Option<(usize, usize, usize, usize)> {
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
        let y0 = ((1.0 - img_rect.y1) * height as f32).floor().max(0.0) as usize;
        let y1 = ((1.0 - img_rect.y0) * height as f32)
            .ceil()
            .min(height as f32) as usize;
        px_min = px_min.min(x0);
        px_max = px_max.max(x1);
        py_min = py_min.min(y0);
        py_max = py_max.max(y1);
    }
    (px_min < px_max && py_min < py_max).then_some((px_min, px_max, py_min, py_max))
}

fn pixel_touches_quads(
    px: usize,
    py: usize,
    width: usize,
    height: usize,
    ctm: Matrix,
    quads: &[Quad],
) -> bool {
    let u = (px as f32 + 0.5) / width as f32;
    let v = 1.0 - (py as f32 + 0.5) / height as f32;
    let center = ctm.transform_point(Point::new(u, v));
    if quads.iter().any(|q| q.contains(center)) {
        return true;
    }
    // Also catch sub-pixel redaction boxes lying inside a coarse pixel without bleeding across
    // exact grid boundaries into adjacent pixels.
    let u0 = (px as f32 + 0.05) / width as f32;
    let u1 = (px as f32 + 0.95) / width as f32;
    let v0 = 1.0 - (py as f32 + 0.95) / height as f32;
    let v1 = 1.0 - (py as f32 + 0.05) / height as f32;
    let pixel_rect = ctm.transform_rect(Rect::new(u0, v0, u1, v1));
    !pixel_rect.is_empty() && quads.iter().any(|q| rect_intersects_quad(pixel_rect, *q))
}

fn pixel_covered_by_quads(
    px: usize,
    py: usize,
    width: usize,
    height: usize,
    ctm: Matrix,
    quads: &[Quad],
) -> bool {
    let u0 = (px as f32 + 0.05) / width as f32;
    let u1 = (px as f32 + 0.95) / width as f32;
    let v0 = 1.0 - (py as f32 + 0.95) / height as f32;
    let v1 = 1.0 - (py as f32 + 0.05) / height as f32;
    let corners = [
        ctm.transform_point(Point::new(u0, v0)),
        ctm.transform_point(Point::new(u1, v0)),
        ctm.transform_point(Point::new(u1, v1)),
        ctm.transform_point(Point::new(u0, v1)),
    ];
    corners
        .iter()
        .all(|&pt| quads.iter().any(|q| q.contains(pt)))
}

enum BlankedExternalMask {
    None,
    SoftMask {
        stream: Stream,
        changed: bool,
        dims: (usize, usize),
        matte: Option<Object>,
    },
    StencilMask {
        stream: Stream,
        changed: bool,
        dims: (usize, usize),
    },
}

fn blank_external_mask(
    orig_stream: &Stream,
    image: &Image,
    request: ImageRequest,
    ctm: Matrix,
    inv: Matrix,
    quads: &[Quad],
    context: &FilterContext<'_>,
) -> Result<Option<BlankedExternalMask>, ContentError> {
    let file = context.loader().file();
    let orig_smask = file.get(&orig_stream.dict, "SMask");
    let orig_mask = file.get(&orig_stream.dict, "Mask");
    let is_smask_stream = matches!(orig_smask, Object::Stream(_));
    let is_explicit_mask_stream = !is_smask_stream && matches!(orig_mask, Object::Stream(_));
    let has_non_none_smask = orig_stream.dict.contains_key("SMask")
        && !matches!(orig_smask, Object::Null)
        && orig_smask.as_name().is_none_or(|n| n != "None");

    if !is_smask_stream && !is_explicit_mask_stream {
        if has_non_none_smask {
            // Unreadable or damaged /SMask entry: signal caller not to copy it untouched.
            return Ok(None);
        }
        return Ok(Some(BlankedExternalMask::None));
    }

    let Some(mask_img) = image.soft_mask() else {
        // Damaged external mask stream: never leave the image or its mask unredacted.
        return Ok(None);
    };
    let mask_raster = mask_img.decode(request, context.cancel_token())?;
    let mw = mask_raster.width as usize;
    let mh = mask_raster.height as usize;
    if mw == 0 || mh == 0 {
        return Ok(None);
    }
    let mask_ch = usize::from(mask_raster.components) + usize::from(mask_raster.has_alpha);
    let mut mask_changed = false;

    if is_explicit_mask_stream {
        let mut samples_u8 = Vec::with_capacity(mw * mh);
        match &mask_raster.samples {
            RasterSamples::Eight(s) => {
                for px in s.chunks_exact(mask_ch.max(1)) {
                    samples_u8.push(px[0]);
                }
            }
            RasterSamples::Sixteen(s) => {
                for px in s.chunks_exact(mask_ch.max(1)) {
                    samples_u8.push((px[0] >> 8) as u8);
                }
            }
        }
        if let Some((mx0, mx1, my0, my1)) = pixel_bounds_for_quads(mw, mh, inv, quads) {
            for my in my0..my1 {
                for mx in mx0..mx1 {
                    if pixel_touches_quads(mx, my, mw, mh, ctm, quads)
                        && let Some(slot) = samples_u8.get_mut(my * mw + mx)
                        && *slot != 0
                    {
                        *slot = 0;
                        mask_changed = true;
                    }
                }
            }
        }
        let row_bytes = mw.div_ceil(8);
        let mut packed = vec![0_u8; row_bytes * mh];
        for my in 0..mh {
            for mx in 0..mw {
                if samples_u8.get(my * mw + mx).copied().unwrap_or(0) >= 128 {
                    packed[my * row_bytes + mx / 8] |= 0x80_u8 >> (mx % 8);
                }
            }
        }
        let mut mdict = Dict::new();
        mdict.set("Type", Object::name("XObject"));
        mdict.set("Subtype", Object::name("Image"));
        mdict.set("Width", mask_raster.width);
        mdict.set("Height", mask_raster.height);
        mdict.set("BitsPerComponent", 1);
        mdict.set("ImageMask", true);
        mdict.set("Decode", vec![Object::Int(1), Object::Int(0)]);
        mdict.set("Filter", Object::name("FlateDecode"));
        return Ok(Some(BlankedExternalMask::StencilMask {
            stream: Stream::new(mdict, encode_flate(&packed, FLATE_LEVEL)),
            changed: mask_changed,
            dims: (mw, mh),
        }));
    }

    // Soft mask stream (`/SMask`): blank covered opacity samples to 0 (transparent).
    let matte = match &orig_smask {
        Object::Stream(s) => s.dict.get("Matte").cloned(),
        _ => None,
    };
    let (mask_bits, mask_bytes) = match &mask_raster.samples {
        RasterSamples::Eight(s) => {
            let mut gray: Vec<u8> = s.chunks_exact(mask_ch.max(1)).map(|px| px[0]).collect();
            if let Some((mx0, mx1, my0, my1)) = pixel_bounds_for_quads(mw, mh, inv, quads) {
                for my in my0..my1 {
                    for mx in mx0..mx1 {
                        if pixel_touches_quads(mx, my, mw, mh, ctm, quads)
                            && let Some(slot) = gray.get_mut(my * mw + mx)
                        {
                            *slot = 0;
                            mask_changed = true;
                        }
                    }
                }
            }
            (8_u8, gray)
        }
        RasterSamples::Sixteen(s) => {
            let mut gray: Vec<u16> = s.chunks_exact(mask_ch.max(1)).map(|px| px[0]).collect();
            if let Some((mx0, mx1, my0, my1)) = pixel_bounds_for_quads(mw, mh, inv, quads) {
                for my in my0..my1 {
                    for mx in mx0..mx1 {
                        if pixel_touches_quads(mx, my, mw, mh, ctm, quads)
                            && let Some(slot) = gray.get_mut(my * mw + mx)
                        {
                            *slot = 0;
                            mask_changed = true;
                        }
                    }
                }
            }
            let mut bytes = Vec::with_capacity(gray.len() * 2);
            for v in gray {
                bytes.extend_from_slice(&v.to_be_bytes());
            }
            (16_u8, bytes)
        }
    };
    let mut mdict = Dict::new();
    mdict.set("Type", Object::name("XObject"));
    mdict.set("Subtype", Object::name("Image"));
    mdict.set("Width", mask_raster.width);
    mdict.set("Height", mask_raster.height);
    mdict.set("BitsPerComponent", i64::from(mask_bits));
    mdict.set("ColorSpace", Object::name("DeviceGray"));
    mdict.set("Filter", Object::name("FlateDecode"));
    Ok(Some(BlankedExternalMask::SoftMask {
        stream: Stream::new(mdict, encode_flate(&mask_bytes, FLATE_LEVEL)),
        changed: mask_changed,
        dims: (mw, mh),
        matte,
    }))
}

/// Blanks every pixel of `image` (and any `/SMask` or `/Mask` stream) overlapping `quads`.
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

    let Some(ext_mask) =
        blank_external_mask(orig_stream, image, request, ctm, inv, quads, context)?
    else {
        // An undecodable external mask cannot be safely partially blanked; tell caller to drop.
        return Err(ContentError::Unsupported(
            "cannot safely blank damaged image mask during redaction",
        ));
    };
    let (ext_mask_changed, ext_mask_dims) = match &ext_mask {
        BlankedExternalMask::None => (false, None),
        BlankedExternalMask::SoftMask { changed, dims, .. }
        | BlankedExternalMask::StencilMask { changed, dims, .. } => (*changed, Some(*dims)),
    };
    let has_higher_res_mask = ext_mask_dims.is_some_and(|(mw, mh)| mw > width || mh > height);

    let base_bounds = pixel_bounds_for_quads(width, height, inv, quads);
    if base_bounds.is_none() && !ext_mask_changed {
        return Ok(None);
    }
    let (px_min, px_max, py_min, py_max) = base_bounds.unwrap_or((0, 0, 0, 0));

    let should_blank_base = |px: usize, py: usize| -> bool {
        if has_higher_res_mask {
            pixel_covered_by_quads(px, py, width, height, ctm, quads)
        } else {
            pixel_touches_quads(px, py, width, height, ctm, quads)
        }
    };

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
            for px in px_min..px_max {
                if should_blank_base(px, py) {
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
        if !changed && !ext_mask_changed {
            return Ok(None);
        }
        (8_u8, 3_usize, rgb, alpha)
    } else {
        match &raster.samples {
            RasterSamples::Eight(samples) => {
                let mut work = samples.clone();
                for py in py_min..py_max {
                    for px in px_min..px_max {
                        if should_blank_base(px, py) {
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
                if !changed && !ext_mask_changed {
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
                    for px in px_min..px_max {
                        if should_blank_base(px, py) {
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
                if !changed && !ext_mask_changed {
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
    } else {
        match ext_mask {
            BlankedExternalMask::None => {}
            BlankedExternalMask::SoftMask {
                mut stream, matte, ..
            } => {
                if non_device_space.is_none()
                    && let Some(m) = matte
                {
                    stream.dict.set("Matte", m);
                }
                let mask_ref = context.add_object(stream);
                dict.set("SMask", mask_ref);
            }
            BlankedExternalMask::StencilMask { stream, .. } => {
                let mask_ref = context.add_object(stream);
                dict.set("Mask", mask_ref);
            }
        }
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

fn scrub_redacted_page_artifacts(edit: &mut Edit, page_index: usize) -> Result<(), ProtectError> {
    let file = edit.file().clone();
    let page = file.page(page_index)?;
    let Some(page_id) = page.id() else {
        return Ok(());
    };
    let thumb_ref = page.dict().get("Thumb").and_then(Object::as_reference);
    let piece_ref = page.dict().get("PieceInfo").and_then(Object::as_reference);
    let has_thumb = page.dict().contains_key("Thumb");
    let has_piece = page.dict().contains_key("PieceInfo");
    if let Some(id) = thumb_ref {
        edit.delete(id);
    }
    if let Some(id) = piece_ref {
        edit.delete(id);
    }
    if has_thumb || has_piece {
        edit.update_dict(page_id, |dict| {
            dict.remove("Thumb");
            dict.remove("PieceInfo");
        })?;
    }
    Ok(())
}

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
    let mut parent_field_ids: HashSet<u32> = HashSet::new();
    let mut removed = 0;

    for item in annots {
        let resolved = file.resolve(&item);
        let Some(dict) = resolved.as_dict() else {
            kept.push(item);
            continue;
        };
        let rect_overlaps = read::rect(&file, dict, "Rect").is_some_and(|pdf_rect| {
            let page_rect = to_page.transform_rect(pdf_rect);
            quads.iter().any(|q| rect_intersects_quad(page_rect, *q))
        });
        let quad_overlaps = redact_annot_quads(&file, dict, to_page)
            .into_iter()
            .any(|aq| {
                let bounds = aq.bounds();
                !bounds.is_empty() && quads.iter().any(|q| rect_intersects_quad(bounds, *q))
            });
        if rect_overlaps || quad_overlaps {
            removed += 1;
            if let Some(parent_id) = dict.get("Parent").and_then(Object::as_reference) {
                parent_field_ids.insert(parent_id.number);
            }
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
        // Prune deleted widget references from parent `/Kids` chains and `/AcroForm /Fields`.
        for parent_num in parent_field_ids {
            let parent_ref = ObjRef::new(parent_num, 0);
            let snap = edit.file().clone();
            if let Object::Dict(parent_dict) = snap.object(parent_ref) {
                let kids = read::array(&snap, &parent_dict, "Kids");
                let remaining_kids: Vec<Object> = kids
                    .into_iter()
                    .filter(|k| {
                        k.as_reference()
                            .is_none_or(|id| !removed_ids.contains(&id.number))
                    })
                    .collect();
                if remaining_kids.is_empty() {
                    removed_ids.insert(parent_num);
                    let _ = edit.update_dict(parent_ref, |d| {
                        d.remove("Kids");
                        d.remove("V");
                        d.remove("DV");
                        d.remove("RV");
                        d.remove("AP");
                    });
                } else {
                    let _ = edit.update_dict(parent_ref, |d| d.set("Kids", remaining_kids));
                }
            }
        }
        if !removed_ids.is_empty() {
            let root = edit.file().root();
            let mut acro = read::dict(edit.file(), &root, "AcroForm");
            if !acro.is_empty() {
                acro.remove("XFA");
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
                    let acro_ref = root.get("AcroForm").and_then(Object::as_reference);
                    match acro_ref {
                        Some(id) => edit.set(id, acro),
                        None => edit.update_root(|root| root.set("AcroForm", acro)),
                    }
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
                if !bounds.is_empty() {
                    let unit_em_w = estimate_winansi_em_width(text).max(0.3);
                    let size = overlay.font_size.unwrap_or_else(|| {
                        if overlay.repeat {
                            (bounds.height() * 0.7).clamp(4.0, 12.0)
                        } else {
                            (bounds.height() * 0.7)
                                .min(bounds.width() / (unit_em_w * 1.08))
                                .clamp(4.0, 24.0)
                        }
                    });
                    let [tr, tg, tb] = overlay.text_color;
                    overlay_stream.push_str(&format!(
                        "{} {} {} {} re W n\n{} {} {} rg\nBT /RuRedactF {} Tf\n",
                        num(bounds.x0),
                        num(bounds.y0),
                        num(bounds.width()),
                        num(bounds.height()),
                        num(tr.clamp(0.0, 1.0)),
                        num(tg.clamp(0.0, 1.0)),
                        num(tb.clamp(0.0, 1.0)),
                        num(size),
                    ));
                    if overlay.repeat {
                        let unit_with_space = format!("{text} ");
                        let unit_pts =
                            (estimate_winansi_em_width(&unit_with_space) * size).max(1.0);
                        let cols = ((bounds.width() / unit_pts).ceil() as usize + 1).clamp(1, 512);
                        let line_text = unit_with_space.repeat(cols);
                        let line_text = line_text.trim_end();
                        let line_w = estimate_winansi_em_width(line_text) * size;
                        let line_h = (size * 1.15).max(1.0);
                        let rows = ((bounds.height() / line_h).ceil() as usize).clamp(1, 512);
                        let encoded = encode_winansi_pdf_literal(line_text);
                        for row in 0..rows {
                            let ty = bounds.y1 - size * 0.85 - (row as f32) * line_h;
                            if row > 0 && ty + size < bounds.y0 {
                                break;
                            }
                            let tx = aligned_overlay_x(bounds, line_w, overlay.align);
                            overlay_stream.push_str(&format!(
                                "1 0 0 1 {} {} Tm ({}) Tj\n",
                                num(tx),
                                num(ty),
                                encoded,
                            ));
                        }
                    } else {
                        let est_w = unit_em_w * size;
                        let tx = aligned_overlay_x(bounds, est_w, overlay.align);
                        let ty = bounds.y0 + (bounds.height() - size * 0.72) * 0.5;
                        overlay_stream.push_str(&format!(
                            "1 0 0 1 {} {} Tm ({}) Tj\n",
                            num(tx),
                            num(ty),
                            encode_winansi_pdf_literal(text),
                        ));
                    }
                    overlay_stream.push_str("ET\n");
                }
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

    // 3. Form field values (/V, /DV, /RV, /TU) and /AcroForm /XFA.
    let mut scrubbed_any_field = false;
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
        let rv_hit =
            read::text(&file, &field.dict, "RV").is_some_and(|s| contains_any_term(&s, terms));
        let tu_hit =
            read::text(&file, &field.dict, "TU").is_some_and(|s| contains_any_term(&s, terms));
        if val_hit || dv_hit || rv_hit || tu_hit {
            scrubbed_any_field = true;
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
                if rv_hit {
                    dict.remove("RV");
                    count += 1;
                }
                if tu_hit {
                    dict.remove("TU");
                    count += 1;
                }
            });
        }
    }

    // Check or strip `/AcroForm /XFA` if any field was scrubbed or XFA contains a redacted term.
    let snap = edit.file().clone();
    let root = snap.root();
    let mut acro = read::dict(&snap, &root, "AcroForm");
    if acro.contains_key("XFA") {
        let xfa_hit = scrubbed_any_field || xfa_contains_terms(&snap, &acro, terms);
        if xfa_hit {
            acro.remove("XFA");
            let acro_ref = root.get("AcroForm").and_then(Object::as_reference);
            match acro_ref {
                Some(id) => edit.set(id, acro),
                None => edit.update_root(|r| r.set("AcroForm", acro)),
            }
            count += 1;
        }
    }

    count
}

fn xfa_contains_terms(file: &File, acro: &Dict, terms: &[String]) -> bool {
    match file.get(acro, "XFA") {
        Object::Stream(s) => {
            let data = file.stream_bytes(&s).data;
            contains_any_term(&String::from_utf8_lossy(&data), terms)
        }
        Object::Array(items) => items.iter().any(|item| {
            if let Object::Stream(s) = file.resolve(item) {
                let data = file.stream_bytes(&s).data;
                contains_any_term(&String::from_utf8_lossy(&data), terms)
            } else {
                false
            }
        }),
        _ => false,
    }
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
            .filter(|d| !is_binary_or_pdf_payload(&name, &spec, &d.data, d.error.is_some()))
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

    // Also scrub matching `/FileAttachment` annotations on pages.
    let snap = edit.file().clone();
    for page_index in 0..snap.page_count() {
        let Ok(page) = snap.page(page_index) else {
            continue;
        };
        let Some(page_id) = page.id() else {
            continue;
        };
        let annots = read::array(&snap, page.dict(), "Annots");
        if annots.is_empty() {
            continue;
        }
        let mut page_removed = 0_usize;
        let kept: Vec<Object> = annots
            .into_iter()
            .filter(|item| {
                let resolved = snap.resolve(item);
                let Some(adict) = resolved.as_dict() else {
                    return true;
                };
                if read::name(&snap, adict, "Subtype").as_deref() != Some("FileAttachment") {
                    return true;
                }
                let Some(fs_obj) = adict.get("FS") else {
                    return true;
                };
                let Some(spec) = crate::syntax::FileSpec::read(&snap, fs_obj) else {
                    return true;
                };
                let name_hit = contains_any_term(&spec.name, terms);
                let desc_hit = spec
                    .description
                    .as_deref()
                    .is_some_and(|d| contains_any_term(d, terms));
                let data_hit = spec
                    .data(&snap)
                    .filter(|d| {
                        !is_binary_or_pdf_payload(&spec.name, &spec, &d.data, d.error.is_some())
                    })
                    .and_then(|d| String::from_utf8(d.data).ok())
                    .is_some_and(|text| contains_any_term(&text, terms));
                if name_hit || desc_hit || data_hit {
                    page_removed += 1;
                    false
                } else {
                    true
                }
            })
            .collect();
        if page_removed > 0 {
            removed += page_removed;
            let _ = edit.update_dict(page_id, |d| {
                if kept.is_empty() {
                    d.remove("Annots");
                } else {
                    d.set("Annots", kept);
                }
            });
        }
    }
    removed
}

fn is_binary_or_pdf_payload(
    label: &str,
    spec: &crate::syntax::FileSpec,
    bytes: &[u8],
    has_decode_error: bool,
) -> bool {
    if has_decode_error {
        return true;
    }
    let lower_label = label.to_ascii_lowercase();
    let lower_spec = spec.name.to_ascii_lowercase();
    if lower_label.ends_with(".pdf")
        || lower_spec.ends_with(".pdf")
        || spec
            .mime_type
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("application/pdf"))
    {
        return true;
    }
    let trimmed = trim_ascii_ws(bytes);
    if trimmed.starts_with(b"%PDF-") {
        return true;
    }
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

fn collect_uninspected_attachments(file: &File, scrubbed_text_attachments: bool) -> Vec<String> {
    let mut uninspected: Vec<String> = Vec::new();
    let mut record = |label: String| {
        let display = if label.trim().is_empty() {
            "<unnamed attachment>".to_owned()
        } else {
            label
        };
        if !uninspected.contains(&display) {
            uninspected.push(display);
        }
    };

    for (tree_name, spec) in file.attachments() {
        let label = if !spec.name.is_empty() {
            spec.name.clone()
        } else {
            tree_name.clone()
        };
        let needs_report = if !scrubbed_text_attachments {
            true
        } else {
            match spec.data(file) {
                None => true,
                Some(d) => is_binary_or_pdf_payload(&tree_name, &spec, &d.data, d.error.is_some()),
            }
        };
        if needs_report {
            record(label);
        }
    }

    for page_index in 0..file.page_count() {
        let Ok(page) = file.page(page_index) else {
            continue;
        };
        for item in read::array(file, page.dict(), "Annots") {
            let resolved = file.resolve(&item);
            let Some(adict) = resolved.as_dict() else {
                continue;
            };
            if read::name(file, adict, "Subtype").as_deref() != Some("FileAttachment") {
                continue;
            }
            let spec_opt = adict
                .get("FS")
                .and_then(|fs| crate::syntax::FileSpec::read(file, fs));
            let fallback_name = read::text(file, adict, "Contents")
                .or_else(|| read::text(file, adict, "NM"))
                .unwrap_or_else(|| format!("page_{}_file_attachment", page_index + 1));
            match spec_opt {
                None => record(fallback_name),
                Some(spec) => {
                    let label = if !spec.name.is_empty() {
                        spec.name.clone()
                    } else {
                        fallback_name
                    };
                    let needs_report = if !scrubbed_text_attachments {
                        true
                    } else {
                        match spec.data(file) {
                            None => true,
                            Some(d) => {
                                is_binary_or_pdf_payload(&label, &spec, &d.data, d.error.is_some())
                            }
                        }
                    };
                    if needs_report {
                        record(label);
                    }
                }
            }
        }
    }

    uninspected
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
    let props_res = read::dict(file, resources, "Properties");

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
                for key in ["ActualText", "Alt", "E"] {
                    if let Some(t) = read::text(file, &dict, key) {
                        out.push(' ');
                        out.push_str(&t);
                    }
                }
            }
            Operation::BeginMarked {
                properties: Some(Properties::Named(name)),
                ..
            } => {
                if let Some(prop_obj) = props_res.get_bytes(name.as_bytes())
                    && let Some(dict) = file.resolve(prop_obj).as_dict()
                {
                    for key in ["ActualText", "Alt", "E"] {
                        if let Some(t) = read::text(file, dict, key) {
                            out.push(' ');
                            out.push_str(&t);
                        }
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
    let repeat = file.get(dict, "Repeat").as_bool() == Some(true);
    let has_da = dict.contains_key("DA");
    let has_q = dict.contains_key("Q");
    if ic.is_empty() && text.is_none() && !repeat && !has_da && !has_q {
        return None;
    }
    let fill_color = match ic.as_slice() {
        [g] => [*g, *g, *g],
        [r, g, b, ..] => [*r, *g, *b],
        _ => [0.0, 0.0, 0.0],
    };
    let (da_size, da_color) = read::text(file, dict, "DA")
        .map(|da| parse_redact_da(&da))
        .unwrap_or((None, None));
    let luminance = 0.299 * fill_color[0] + 0.587 * fill_color[1] + 0.114 * fill_color[2];
    let default_text_color = if luminance > 0.5 {
        [0.0, 0.0, 0.0]
    } else {
        [1.0, 1.0, 1.0]
    };
    let align = crate::interactive::TextAlign::from_quadding(&file.get(dict, "Q"));
    Some(RedactOverlay {
        fill_color,
        text,
        text_color: da_color.unwrap_or(default_text_color),
        font_size: da_size,
        border_color: None,
        align,
        repeat,
    })
}

fn parse_redact_da(da: &str) -> (Option<f32>, Option<[f32; 3]>) {
    let mut font_size = None;
    let mut color = None;
    let mut nums: Vec<f32> = Vec::new();
    for token in da.split_whitespace() {
        if let Ok(v) = token.parse::<f32>() {
            if v.is_finite() {
                nums.push(v);
            }
            continue;
        }
        match token {
            "Tf" => {
                if let Some(&sz) = nums.last()
                    && sz > 0.0
                {
                    font_size = Some(sz);
                }
                nums.clear();
            }
            "g" | "G" => {
                if let Some(&g) = nums.last() {
                    let v = g.clamp(0.0, 1.0);
                    color = Some([v, v, v]);
                }
                nums.clear();
            }
            "rg" | "RG" => {
                if nums.len() >= 3 {
                    let n = nums.len();
                    color = Some([
                        nums[n - 3].clamp(0.0, 1.0),
                        nums[n - 2].clamp(0.0, 1.0),
                        nums[n - 1].clamp(0.0, 1.0),
                    ]);
                }
                nums.clear();
            }
            "k" | "K" => {
                if nums.len() >= 4 {
                    let n = nums.len();
                    let c = nums[n - 4].clamp(0.0, 1.0);
                    let m = nums[n - 3].clamp(0.0, 1.0);
                    let y = nums[n - 2].clamp(0.0, 1.0);
                    let k = nums[n - 1].clamp(0.0, 1.0);
                    color = Some([
                        (1.0 - c) * (1.0 - k),
                        (1.0 - m) * (1.0 - k),
                        (1.0 - y) * (1.0 - k),
                    ]);
                }
                nums.clear();
            }
            _ => nums.clear(),
        }
    }
    (font_size, color)
}

fn aligned_overlay_x(bounds: Rect, text_w: f32, align: crate::interactive::TextAlign) -> f32 {
    let pad = 2.0_f32.min(bounds.width() * 0.1);
    match align {
        crate::interactive::TextAlign::Left | crate::interactive::TextAlign::Justify => {
            bounds.x0 + pad
        }
        crate::interactive::TextAlign::Center => {
            bounds.x0 + ((bounds.width() - text_w) * 0.5).max(0.0)
        }
        crate::interactive::TextAlign::Right => (bounds.x1 - text_w - pad).max(bounds.x0),
    }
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

fn unicode_to_winansi(ch: char) -> Option<u8> {
    let code = u32::from(ch);
    match code {
        0x20..=0x7E | 0xA0..=0xFF => Some(code as u8),
        0x20AC => Some(0x80),
        0x201A => Some(0x82),
        0x0192 => Some(0x83),
        0x201E => Some(0x84),
        0x2026 => Some(0x85),
        0x2020 => Some(0x86),
        0x2021 => Some(0x87),
        0x02C6 => Some(0x88),
        0x2030 => Some(0x89),
        0x0160 => Some(0x8A),
        0x2039 => Some(0x8B),
        0x0152 => Some(0x8C),
        0x017D => Some(0x8E),
        0x2018 => Some(0x91),
        0x2019 => Some(0x92),
        0x201C => Some(0x93),
        0x201D => Some(0x94),
        0x2022 => Some(0x95),
        0x2013 => Some(0x96),
        0x2014 => Some(0x97),
        0x02DC => Some(0x98),
        0x2122 => Some(0x99),
        0x0161 => Some(0x9A),
        0x203A => Some(0x9B),
        0x0153 => Some(0x9C),
        0x017E => Some(0x9E),
        0x0178 => Some(0x9F),
        _ => None,
    }
}

fn estimate_winansi_em_width(text: &str) -> f32 {
    text.chars()
        .map(|ch| match ch {
            ' ' | 'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' => 0.28,
            'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '-' => 0.34,
            'm' | 'w' | 'M' | 'W' => 0.82,
            'A'..='Z' => 0.67,
            '0'..='9' => 0.56,
            _ => 0.54,
        })
        .sum()
}

fn encode_winansi_pdf_literal(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        let byte = unicode_to_winansi(ch).unwrap_or(b'?');
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(char::from(byte));
            }
            0x20..=0x7E => out.push(char::from(byte)),
            _ => {
                let _ = write!(out, "\\{byte:03o}");
            }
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

    #[test]
    fn redacting_image_blanks_smask_and_explicit_stencil_mask_streams() {
        // 1. MRC-style 1x1 black foreground image with a 2x2 /SMask stream containing secret pixels.
        let smask = stream(
            "/Type/XObject/Subtype/Image/Width 2/Height 2/BitsPerComponent 8/ColorSpace/DeviceGray",
            "~~~~",
        );
        let base_smask = stream(
            "/Type/XObject/Subtype/Image/Width 1/Height 1/BitsPerComponent 8/ColorSpace/DeviceGray/SMask 7 0 R",
            "\x00",
        );
        let file1 = page_file(
            "/Resources<</XObject<</Im1 6 0 R>>>>",
            "q 100 0 0 100 0 0 cm /Im1 Do Q",
            &format!("6 0 obj{base_smask}endobj 7 0 obj{smask}endobj"),
        );
        let loader1 = test_loader(file1.clone());
        let area = RedactionArea::rect(0, Rect::new(0.0, 0.0, 50.0, 50.0));
        let opts = RedactOptions {
            default_overlay: None,
            ..RedactOptions::default()
        };
        let (clean1, rep1) = redact(
            &file1,
            &loader1,
            std::slice::from_ref(&area),
            &opts,
            &CancelToken::default(),
        )
        .expect("redacts MRC SMask image");
        assert_eq!(rep1.blanked_images, 1);

        let res1 = read::page_resources(&clean1, &clean1.page(0).expect("p0"));
        let im1_obj = read::dict(&clean1, &res1, "XObject")
            .iter()
            .next()
            .expect("xobj")
            .1
            .clone();
        let Object::Stream(im1_stream) = clean1.resolve(&im1_obj) else {
            panic!("image stream");
        };
        let Object::Stream(new_smask) = clean1.get(&im1_stream.dict, "SMask") else {
            panic!("expected redacted SMask stream");
        };
        let smask_data = clean1.stream_bytes(&new_smask).data;
        // Top-left mask pixel (0,0) must be zeroed (transparent); remaining pixels stay 126 ('~')!
        assert_eq!(smask_data, vec![0, b'~', b'~', b'~']);
        // And the 1x1 black foreground base pixel stayed black for unredacted letters!
        assert_eq!(clean1.stream_bytes(&im1_stream).data, vec![0]);

        // 2. Image with an explicit 1-bit `/Mask` stencil stream (2x1: both pixels painted = 0x00
        // under default /Decode [0 1]).
        let mut stencil_dict = Dict::new();
        stencil_dict.set("Type", Object::name("XObject"));
        stencil_dict.set("Subtype", Object::name("Image"));
        stencil_dict.set("Width", 2);
        stencil_dict.set("Height", 1);
        stencil_dict.set("BitsPerComponent", 1);
        stencil_dict.set("ImageMask", true);
        let mut edit2 = Edit::new(&page_file("", "", ""));
        let mask_ref = edit2.add(Stream::new(stencil_dict, vec![0x00_u8]));
        let mut img_dict = Dict::new();
        img_dict.set("Type", Object::name("XObject"));
        img_dict.set("Subtype", Object::name("Image"));
        img_dict.set("Width", 2);
        img_dict.set("Height", 1);
        img_dict.set("BitsPerComponent", 8);
        img_dict.set("ColorSpace", Object::name("DeviceGray"));
        img_dict.set("Mask", mask_ref);
        let img_ref = edit2.add(Stream::new(img_dict, vec![40_u8, 40_u8]));
        let mut xobjs = Dict::new();
        xobjs.set("Im1", img_ref);
        let mut res = Dict::new();
        res.set("XObject", xobjs);
        let c_ref = edit2.add(Stream::new(
            Dict::new(),
            b"q 100 0 0 100 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let pid = edit2.file().page(0).expect("p").id().expect("id");
        edit2
            .update_dict(pid, |d| {
                d.set("Resources", res);
                d.set("Contents", c_ref);
            })
            .expect("updates");
        let file2 = edit2.commit();
        let loader2 = test_loader(file2.clone());
        let (clean2, rep2) = redact(&file2, &loader2, &[area], &opts, &CancelToken::default())
            .expect("redacts explicit Mask image");
        assert_eq!(rep2.blanked_images, 1);
        let res2 = read::page_resources(&clean2, &clean2.page(0).expect("p0"));
        let im2_obj = read::dict(&clean2, &res2, "XObject")
            .iter()
            .next()
            .expect("xobj")
            .1
            .clone();
        let Object::Stream(im2_stream) = clean2.resolve(&im2_obj) else {
            panic!("image stream");
        };
        let Object::Stream(new_mask) = clean2.get(&im2_stream.dict, "Mask") else {
            panic!("explicit /Mask stream must be preserved and redacted");
        };
        // With /Decode [1 0], bit 1 paints and bit 0 is transparent: left pixel cleared (0), right kept (1) => 0x40.
        assert_eq!(clean2.stream_bytes(&new_mask).data, vec![0x40]);
    }

    #[test]
    fn redacts_unmapped_glyphs_single_letter_operators_and_deletes_page_thumb() {
        // Symbolic font without ToUnicode or standard encoding names for codes 1, 2, 3, plus
        // page /Thumb and /PieceInfo, plus single-glyph Tj operators on a second line.
        let sym_font = "5 0 obj<</Type/Font/Subtype/Type1/FirstChar 1/LastChar 3/Widths[600 600 600]/Encoding<</Type/Encoding/Differences[1 /g1 /g2 /g3]>>>>endobj";
        let helv =
            "6 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>endobj";
        let thumb = stream(
            "/Type/XObject/Subtype/Image/Width 1/Height 1/BitsPerComponent 8/ColorSpace/DeviceGray",
            "~",
        );
        let content = "BT /F1 10 Tf 10 80 Td <010203> Tj ET \
                       BT /F2 10 Tf 10 50 Td (P) Tj 6 0 Td (a) Tj 6 0 Td (g) Tj 6 0 Td (e) Tj ET";
        let file = crate::protect::testing::page_file_with(
            "/PieceInfo<</App<</Private(secret)>>>>",
            "/Resources<</Font<</F1 5 0 R/F2 6 0 R>>>>/Thumb 7 0 R/PieceInfo<</PageApp<<>>>>",
            content,
            &format!("{sym_font} {helv} 7 0 obj{thumb}endobj"),
        );
        let loader = test_loader(file.clone());

        // Redact middle unmapped glyph <02> (at x ~ 16..22, y_page ~ 12..23) AND single-letter
        // "Page" word (which also tests no false positive against `/Type /Page` syntax!).
        let areas = [
            RedactionArea::rect(0, Rect::new(16.5, 10.0, 21.5, 25.0)),
            RedactionArea::rect(0, Rect::new(9.0, 40.0, 40.0, 55.0)),
        ];
        let (clean, report) = redact(
            &file,
            &loader,
            &areas,
            &RedactOptions::default(),
            &CancelToken::default(),
        )
        .expect("redacts unmapped glyph and word 'Page'");

        // 1 unmapped glyph (<02>) + 4 single-letter glyphs ("Page") = 5 removed glyphs.
        assert_eq!(report.removed_glyphs, 5);
        assert!(
            report.removed_text.iter().any(|t| t == "Page"),
            "single-letter Tj operators must join into 'Page': {:?}",
            report.removed_text
        );
        let p0 = clean.page(0).expect("page 0");
        assert!(!p0.dict().contains_key("Thumb"), "/Thumb must be deleted");
        assert!(
            !p0.dict().contains_key("PieceInfo"),
            "page /PieceInfo must be deleted"
        );
        assert!(
            !clean.root().contains_key("PieceInfo"),
            "catalog /PieceInfo must be deleted"
        );
    }

    #[test]
    fn verify_text_absent_handles_in_memory_edits_and_catches_leaked_revisions() {
        let orig = page_file(
            "/Resources<</Font<</F1 5 0 R>>>>",
            "BT /F1 12 Tf 10 50 Td (TOPSECRET) Tj ET",
            "5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>endobj",
        );
        // Serialize orig so it has raw `source()` bytes containing "TOPSECRET".
        let orig_bytes = write(&orig, &WriteOptions::default()).expect("writes orig");
        let saved_orig =
            File::open(Arc::from(orig_bytes), &OpenOptions::default()).expect("opens orig");

        // Replace page content in memory via Edit::commit() WITHOUT rewriting to bytes yet.
        // `edited.source()` still holds `saved_orig`'s pre-edit bytes!
        let mut edit = Edit::new(&saved_orig);
        let clean_stream = edit.add(Stream::new(
            Dict::new(),
            b"BT /F1 12 Tf 10 50 Td (PUBLIC) Tj ET".to_vec(),
        ));
        let pid = saved_orig.page(0).expect("p").id().expect("id");
        edit.update_dict(pid, |d| d.set("Contents", clean_stream))
            .expect("replaces content");
        let edited = edit.commit();
        assert!(edited.is_changed());

        // 1. In-memory edited snapshot must pass verify_text_absent!
        let edited_loader = test_loader(edited.clone());
        verify_text_absent(
            &edited,
            &edited_loader,
            &["TOPSECRET".into()],
            AttachmentCheck::Skip,
            &CancelToken::default(),
        )
        .expect("in-memory edited File must pass verification");

        // 2. If saved incrementally (leaving "TOPSECRET" in revision 0 of raw bytes!), verification
        // MUST catch the real leak in `source()`!
        let inc_bytes = write(
            &edited,
            &WriteOptions {
                mode: WriteMode::Incremental,
                ..WriteOptions::default()
            },
        )
        .expect("writes incremental");
        let leaked_inc =
            File::open(Arc::from(inc_bytes), &OpenOptions::default()).expect("opens inc");
        let leaked_loader = test_loader(leaked_inc.clone());
        let err = verify_text_absent(
            &leaked_inc,
            &leaked_loader,
            &["TOPSECRET".into()],
            AttachmentCheck::Skip,
            &CancelToken::default(),
        );
        assert!(
            matches!(err, Err(ProtectError::TextRemains(_))),
            "incremental save retaining old revision must fail verification, got {err:?}"
        );
    }

    #[test]
    fn redacts_shading_operators_and_reports_uninspected_embedded_attachments() {
        let mut edit = Edit::new(&page_file(
            "/Shading << /Sh1 << /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 100 0] /BBox [10 10 90 90] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >> >>",
            "q /Sh1 sh Q",
            "",
        ));
        let mut pdf_spec = crate::syntax::FileSpec::default();
        pdf_spec.name = "nested.pdf".to_owned();
        pdf_spec.mime_type = Some("application/pdf".to_owned());
        edit.attach_file(&pdf_spec, b"%PDF-1.7\n%%EOF\n");
        let file = edit.commit();

        let loader = test_loader(file.clone());
        let area = RedactionArea::rect(0, Rect::new(5.0, 5.0, 95.0, 95.0));
        let opts = RedactOptions {
            scrub_attachments: true,
            extra_terms: vec!["SECRET".to_owned()],
            ..RedactOptions::default()
        };
        let (clean, report) =
            redact(&file, &loader, &[area], &opts, &CancelToken::default()).expect("redacts");

        assert_eq!(report.removed_paths, 1, "expected shading op to be removed");
        assert!(
            report
                .uninspected_attachments
                .iter()
                .any(|n| n == "nested.pdf"),
            "expected nested.pdf in uninspected_attachments, got {:?}",
            report.uninspected_attachments
        );
        let content = read::page_content(&clean, &clean.page(0).expect("page")).expect("content");
        assert!(
            !String::from_utf8_lossy(&content).contains("/Sh1 sh"),
            "shading operator must be stripped"
        );
    }

    #[test]
    fn redacts_authenticated_encrypted_file_without_password_in_options() {
        use crate::syntax::write::EncryptionChange;
        use crate::syntax::{EncryptionMethod, EncryptionSettings};

        let plain = page_file(
            "/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >>",
            "BT /F1 12 Tf 20 50 Td (CONFIDENTIAL) Tj ET",
            "",
        );
        let enc_bytes = write(
            &plain,
            &WriteOptions {
                deterministic: true,
                encryption: EncryptionChange::Set(EncryptionSettings {
                    method: EncryptionMethod::Aes256,
                    user_password: "pw".into(),
                    owner_password: "owner".into(),
                    ..EncryptionSettings::default()
                }),
                ..WriteOptions::default()
            },
        )
        .expect("encrypts");
        let authed = File::open(
            Arc::from(enc_bytes),
            &OpenOptions {
                password: Some("pw".into()),
                ..OpenOptions::default()
            },
        )
        .expect("opens encrypted");
        let loader = test_loader(authed.clone());

        // RedactOptions::default() has password: None -- must preserve existing authentication!
        let area = RedactionArea::rect(0, Rect::new(0.0, 0.0, 200.0, 100.0));
        let (clean, report) = redact(
            &authed,
            &loader,
            &[area],
            &RedactOptions::default(),
            &CancelToken::default(),
        )
        .expect("redacts encrypted file");
        assert!(clean.is_encrypted());
        assert!(report.removed_glyphs > 0);
    }

    #[test]
    fn redact_annotation_overlay_honors_da_quadding_repeat_and_winansi_encoding() {
        let mut edit = Edit::new(&page_file("", "BT ET", ""));
        let page_id = edit.file().page(0).expect("p0").id().expect("p0 id");
        let mut annot = Dict::new();
        annot.set("Type", Object::name("Annot"));
        annot.set("Subtype", Object::name("Redact"));
        annot.set(
            "Rect",
            vec![
                Object::Int(10),
                Object::Int(20),
                Object::Int(180),
                Object::Int(60),
            ],
        );
        annot.set("IC", vec![Object::Int(1), Object::Int(1), Object::Int(1)]);
        annot.set(
            "OverlayText",
            PdfString::from_text("Caf\u{00E9} \u{20AC} \u{201C}X\u{201D}"),
        );
        annot.set("DA", PdfString::from_text("/Helv 11 Tf 0.8 0.1 0.2 rg"));
        annot.set("Q", 2);
        annot.set("Repeat", true);
        let annot_id = edit.add(annot);
        edit.update_dict(page_id, |d| d.set("Annots", vec![Object::from(annot_id)]))
            .expect("sets annots");
        let file = edit.commit();

        let loader = test_loader(file.clone());
        let (clean, _report) = apply_redact_annotations(
            &file,
            &loader,
            &RedactOptions::default(),
            &CancelToken::default(),
        )
        .expect("applies redact annot");
        let raw_content = read::page_content(&clean, &clean.page(0).expect("p0")).expect("content");
        let text = String::from_utf8_lossy(&raw_content);
        assert!(
            text.contains("/RuRedactF 11 Tf"),
            "expected /DA size 11: {text}"
        );
        assert!(
            text.contains("0.8 0.1 0.2 rg"),
            "expected /DA color: {text}"
        );
        // WinAnsi octal escapes: e-acute = 0xE9 = \351, Euro = 0x80 = \200, left quote = 0x93 = \223.
        assert!(
            text.contains("\\351") && text.contains("\\200") && text.contains("\\223"),
            "expected WinAnsi octal escapes, got: {text}"
        );
        assert!(
            !text.contains('?'),
            "WinAnsi characters must not become '?': {text}"
        );
    }
}
