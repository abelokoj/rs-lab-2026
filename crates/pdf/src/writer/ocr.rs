//! Invisible OCR text layer builder over page images (`Tr = 3`).
//!
//! Aligns invisible searchable text accurately to word bounding boxes so scanned pages support
//! text selection, copy-paste, search, and accessibility without changing visual appearance.

use std::io::Write as _;
use std::sync::Arc;

use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::{Device, Event, Text, TextFont, TextSpan};
use rupdf_font::{Font, ShapeOptions, WritingMode, shape};

use super::conformance::WriterConformanceState;
use super::error::WritePdfError;
use super::fonts::FontStore;
use super::objects::{Target, pack, print_string};
use super::page_device::{LocalResources, emit_tm};
use crate::syntax::{Dict, Edit, ObjRef, Object, PdfString};

/// One recognized word and its location on the page.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrWord {
    /// Recognized UTF-8 text of the word.
    pub text: String,
    /// Bounding box in page space (origin top-left, y pointing down).
    pub bounds: Rect,
    /// Optional baseline y coordinate in page space; defaults to 82% down `bounds`.
    pub baseline: Option<f32>,
    /// Optional recognition confidence from `0.0` to `1.0`.
    pub confidence: Option<f32>,
}

/// One line of recognized words.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    /// Words in reading order.
    pub words: Vec<OcrWord>,
    /// Line bounding box in page space.
    pub bounds: Rect,
    /// Optional BCP 47 language tag for this line.
    pub language: Option<String>,
    /// Writing direction of the line.
    pub writing_mode: WritingMode,
}

/// Recognized text for a whole page.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrPage {
    /// Lines in reading order.
    pub lines: Vec<OcrLine>,
    /// Page dimensions in points (origin top-left, y down).
    pub bounds: Rect,
    /// Optional default BCP 47 language tag for the page.
    pub language: Option<String>,
}

/// Settings controlling how an OCR text layer is emitted.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct OcrLayerOptions {
    /// Font used for invisible text metrics and embedding.
    ///
    /// When `None`, a compact embedded glyphless Type 3 font with exact `/ToUnicode` mappings is
    /// synthesized automatically (no external font file required).
    pub font: Option<Font>,
    /// Insert a separating space between consecutive words on the same line.
    pub insert_spaces: bool,
}

impl OcrLayerOptions {
    /// Creates default OCR layer options with inter-word spaces enabled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            font: None,
            insert_spaces: true,
        }
    }
}

/// Emits an [`OcrPage`] as invisible [`Event::IgnoreText`] events into any [`Device`] (such as
/// [`PdfWriter::begin_page`](super::PdfWriter::begin_page) or a `DisplayListBuilder`).
///
/// Requires `options.font` to be `Some`; for fontless PDF-only injection use
/// [`add_ocr_layer_to_page`] or [`PageBuilder::add_ocr_layer`](super::PageBuilder::add_ocr_layer).
///
/// # Errors
///
/// Returns [`WritePdfError::InvalidInput`] if `options.font` is `None`, or any device error.
pub fn emit_ocr_events(
    device: &mut dyn Device,
    ocr: &OcrPage,
    options: &OcrLayerOptions,
) -> Result<(), WritePdfError> {
    let font = options.font.as_ref().ok_or(WritePdfError::InvalidInput(
        "emit_ocr_events requires OcrLayerOptions::font",
    ))?;
    let mut text = Text::default();

    for line in &ocr.lines {
        let lang: Option<Arc<str>> = line
            .language
            .as_deref()
            .or(ocr.language.as_deref())
            .map(Arc::from);
        for (word_idx, word) in line.words.iter().enumerate() {
            if word.text.is_empty() || word.bounds.is_empty() {
                continue;
            }
            let word_text = if options.insert_spaces && word_idx + 1 < line.words.len() {
                format!("{} ", word.text)
            } else {
                word.text.clone()
            };
            let span = shape_ocr_word(
                font,
                &word_text,
                word.bounds,
                word.baseline,
                line.writing_mode,
                lang.clone(),
            );
            if !span.glyphs.is_empty() {
                text.spans.push(span);
            }
        }
    }

    if !text.is_empty() {
        device.event(&Event::IgnoreText {
            text: Arc::new(text),
            transform: Matrix::IDENTITY,
        })?;
    }
    Ok(())
}

/// Overlays an invisible searchable OCR text layer (`3 Tr`) onto an existing page of `edit`
/// without altering the page's existing visual streams.
///
/// Works both with a caller-supplied [`Font`] and without any external font (by synthesizing a
/// minimal embedded glyphless Type 3 font with exact `/ToUnicode` entries).
///
/// # Errors
///
/// Returns [`WritePdfError::Syntax`] if `page_index` is out of range or the page cannot be updated.
pub fn add_ocr_layer_to_page(
    edit: &mut Edit,
    page_index: usize,
    ocr: &OcrPage,
    options: &OcrLayerOptions,
) -> Result<(), WritePdfError> {
    let page = edit.file().page(page_index)?;
    let page_id = page.id().ok_or(WritePdfError::InvalidInput(
        "page is not an indirect object",
    ))?;
    let geometry = page.geometry(edit.file());
    let to_pdf = geometry.to_pdf();
    let existing_res = page
        .attribute("Resources")
        .map(|o| edit.file().resolve(o))
        .and_then(|o| o.as_dict().cloned())
        .unwrap_or_default();

    let mut fonts = FontStore::new(true);
    let mut conformance = WriterConformanceState::default();
    let (stream_bytes, ocr_fonts) =
        build_ocr_content_stream(edit, &mut fonts, ocr, to_pdf, options)?;
    fonts.finish(edit, None, &mut conformance)?;

    if stream_bytes.is_empty() {
        return Ok(());
    }

    let overlay_ref = edit.add(pack(Dict::new(), stream_bytes));

    // Merge OCR font entries into page /Resources /Font using non-colliding names.
    let mut updated_res = existing_res;
    let mut font_dict = updated_res
        .get("Font")
        .map(|o| edit.file().resolve(o))
        .and_then(|o| o.as_dict().cloned())
        .unwrap_or_default();
    for (name, fref) in ocr_fonts {
        font_dict.set(&name, fref);
    }
    updated_res.set("Font", font_dict);

    // Append the overlay stream to /Contents while keeping existing content intact.
    let existing_contents = page.dict().get("Contents").cloned();
    let new_contents: Object = match existing_contents {
        None => Object::Reference(overlay_ref),
        Some(Object::Array(arr)) => {
            let mut list = arr.as_ref().clone();
            list.push(Object::Reference(overlay_ref));
            list.into()
        }
        Some(single) => vec![single, Object::Reference(overlay_ref)].into(),
    };

    edit.update_dict(page_id, |dict| {
        dict.set("Contents", new_contents);
        dict.set("Resources", updated_res);
    })?;
    Ok(())
}

/// Content stream bytes paired with the `(resource_name, font_ref)` bindings they reference.
pub(super) type OcrStream = (Vec<u8>, Vec<(String, ObjRef)>);

/// Builds a self-contained `q BT 3 Tr ... ET Q` invisible text content stream and returns
/// `(content_bytes, font_resource_bindings)`.
pub(super) fn build_ocr_content_stream<T: Target + ?Sized>(
    target: &mut T,
    fonts: &mut FontStore,
    ocr: &OcrPage,
    to_pdf: Matrix,
    options: &OcrLayerOptions,
) -> Result<OcrStream, WritePdfError> {
    let mut out = Vec::new();
    let mut local_res = LocalResources::default();
    let mut bindings: Vec<(String, ObjRef)> = Vec::new();
    let mut emitted_any = false;

    out.extend_from_slice(b"q\nBT\n3 Tr\n");
    let mut active_font: Option<String> = None;

    for line in &ocr.lines {
        for (word_idx, word) in line.words.iter().enumerate() {
            if word.text.is_empty() || word.bounds.is_empty() {
                continue;
            }
            let word_text = if options.insert_spaces && word_idx + 1 < line.words.len() {
                format!("{} ", word.text)
            } else {
                word.text.clone()
            };
            let b = word.bounds;
            let font_size = b.height().max(1.0);
            let baseline_y = word.baseline.unwrap_or(b.y0 + b.height() * 0.82);

            if let Some(font) = &options.font {
                let shaped = shape(font, &word_text, &ShapeOptions::default());
                let raw_width: f32 = shaped.iter().map(|g| g.x_advance).sum::<f32>().max(0.01);
                let scale_x = (b.width() / (raw_width * font_size)).clamp(0.05, 20.0);
                let tm = Matrix::new(font_size * scale_x, 0.0, 0.0, -font_size, b.x0, baseline_y)
                    .concat(to_pdf);
                emit_tm(&mut out, tm);
                let mut current_ref: Option<ObjRef> = None;
                let mut buf = Vec::new();
                for (i, sg) in shaped.iter().enumerate() {
                    let cluster_end = shaped
                        .get(i + 1)
                        .map_or(word_text.len(), |next| next.cluster.max(sg.cluster));
                    let slice = word_text
                        .get(sg.cluster..cluster_end.min(word_text.len()))
                        .unwrap_or("");
                    let enc = fonts.record_font_glyph(
                        target,
                        font,
                        line.writing_mode,
                        sg.glyph,
                        sg.x_advance,
                        slice,
                    )?;
                    if current_ref != Some(enc.font_ref) {
                        if !buf.is_empty() {
                            print_string(&mut out, &PdfString::new_hex(&buf));
                            out.extend_from_slice(b" Tj\n");
                            buf.clear();
                        }
                        let name = register_ocr_font(&mut local_res, &mut bindings, enc.font_ref);
                        if active_font.as_deref() != Some(&name) {
                            let _ = writeln!(out, "/{name} 1 Tf");
                            active_font = Some(name);
                        }
                        current_ref = Some(enc.font_ref);
                    }
                    buf.extend_from_slice(&enc.bytes[..enc.byte_len]);
                }
                if !buf.is_empty() {
                    print_string(&mut out, &PdfString::new_hex(&buf));
                    out.extend_from_slice(b" Tj\n");
                }
                emitted_any = true;
            } else {
                // Fontless glyphless Type 3 OCR font: each char has advance 0.5 em (500 units).
                let char_count = word_text.chars().count().max(1) as f32;
                let natural_width = char_count * 0.5 * font_size;
                let scale_x = (b.width() / natural_width.max(0.01)).clamp(0.05, 20.0);
                let tm = Matrix::new(font_size * scale_x, 0.0, 0.0, -font_size, b.x0, baseline_y)
                    .concat(to_pdf);
                emit_tm(&mut out, tm);

                let mut current_ref: Option<ObjRef> = None;
                let mut buf = Vec::new();
                for ch in word_text.chars() {
                    let (fref, code) = fonts.record_ocr_char(target, ch)?;
                    if current_ref != Some(fref) {
                        if !buf.is_empty() {
                            print_string(&mut out, &PdfString::new_hex(&buf));
                            out.extend_from_slice(b" Tj\n");
                            buf.clear();
                        }
                        let name = register_ocr_font(&mut local_res, &mut bindings, fref);
                        if active_font.as_deref() != Some(&name) {
                            let _ = writeln!(out, "/{name} 1 Tf");
                            active_font = Some(name);
                        }
                        current_ref = Some(fref);
                    }
                    buf.push(code);
                }
                if !buf.is_empty() {
                    print_string(&mut out, &PdfString::new_hex(&buf));
                    out.extend_from_slice(b" Tj\n");
                }
                emitted_any = true;
            }
        }
    }

    if !emitted_any {
        return Ok((Vec::new(), Vec::new()));
    }
    out.extend_from_slice(b"ET\nQ\n");
    Ok((out, bindings))
}

fn register_ocr_font(
    local_res: &mut LocalResources,
    bindings: &mut Vec<(String, ObjRef)>,
    fref: ObjRef,
) -> String {
    let base = local_res.font(fref);
    let name = format!("Ocr{base}");
    if !bindings.iter().any(|(existing, _)| existing == &name) {
        bindings.push((name.clone(), fref));
    }
    name
}

fn shape_ocr_word(
    font: &Font,
    word_text: &str,
    bounds: Rect,
    baseline: Option<f32>,
    writing_mode: WritingMode,
    language: Option<Arc<str>>,
) -> TextSpan {
    let font_size = bounds.height().max(1.0);
    let baseline_y = baseline.unwrap_or(bounds.y0 + bounds.height() * 0.82);
    let shaped = shape(font, word_text, &ShapeOptions::default());
    let raw_width: f32 = shaped.iter().map(|g| g.x_advance).sum::<f32>().max(0.01);
    let scale_x = (bounds.width() / (raw_width * font_size)).clamp(0.05, 20.0);
    let matrix = Matrix::new(font_size * scale_x, 0.0, 0.0, -font_size, 0.0, 0.0);
    let mut span = TextSpan::new(TextFont::Font(font.clone()), matrix, writing_mode);
    span.language = language;
    let mut x = bounds.x0;
    for (i, sg) in shaped.iter().enumerate() {
        let end = shaped
            .get(i + 1)
            .map_or(word_text.len(), |next| next.cluster.max(sg.cluster));
        let slice = word_text
            .get(sg.cluster..end.min(word_text.len()))
            .unwrap_or("");
        let origin = Point::new(
            x + sg.x_offset * font_size * scale_x,
            baseline_y - sg.y_offset * font_size,
        );
        span.push(Some(sg.glyph), origin, sg.x_advance, sg.glyph.0, slice);
        x += sg.x_advance * font_size * scale_x;
    }
    span
}
