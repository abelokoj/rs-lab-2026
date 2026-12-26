//! Parallel multi-page document OCR and all 7 Phase 12 OCR output formats.
//!
//! Supported formats ([`OcrOutputFormat`]):
//! - `ocr.txt` -- plain extracted text
//! - `ocr.html` -- positioned HTML
//! - `ocr.xhtml` -- semantic XHTML
//! - `ocr.stext` -- structured text XML
//! - `ocr.stext.json` -- structured text JSON
//! - `ocr.trace` -- XML display-event trace including emitted `ignore_text` OCR events
//! - `ocr.pdf` -- searchable PDF with aligned invisible (`3 Tr`) OCR text layer

use std::fmt;
use std::io::Write;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rupdf_core::Rect;
use rupdf_core::number::format_real_f32;
use rupdf_display::{Device, DisplayList, PageOptions, PagedDocument, ReplayOptions, TraceDevice};
use rupdf_font::Font;
use rupdf_pdf::writer::{OcrLayerOptions, PdfWriteOptions, PdfWriter};
use rupdf_stext::{
    OutputFormat as StextOutputFormat, OutputOptions as StextOutputOptions, StextOptions, Style,
    TextPage, TextWriter,
};

use crate::OcrError;
use crate::device::{emit_ocr_result, run_ocr_for_decision};
use crate::engine::{OcrEngine, OcrOptions, OcrResult};
use crate::selective::{InvisibleTextPolicy, OcrScope, PageOcrDecision, analyze_display_list};

/// All seven Phase 12 OCR output formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OcrOutputFormat {
    /// Plain text (`ocr.txt`).
    OcrTxt,
    /// Positioned HTML (`ocr.html`).
    OcrHtml,
    /// Semantic XHTML (`ocr.xhtml`).
    OcrXhtml,
    /// Structured text XML (`ocr.stext`).
    OcrStext,
    /// Structured text JSON (`ocr.stext.json`).
    OcrStextJson,
    /// XML drawing event trace including invisible OCR spans (`ocr.trace`).
    OcrTrace,
    /// Searchable PDF with aligned invisible OCR text layer (`ocr.pdf`).
    OcrPdf,
}

impl OcrOutputFormat {
    /// All supported OCR output formats in canonical order.
    pub const ALL: [Self; 7] = [
        Self::OcrTxt,
        Self::OcrHtml,
        Self::OcrXhtml,
        Self::OcrStext,
        Self::OcrStextJson,
        Self::OcrTrace,
        Self::OcrPdf,
    ];

    /// Parses a format name such as `"ocr.txt"`, `"ocr.stext.json"`, or `"ocr.pdf"`.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidOptions`] for unrecognized format names.
    pub fn from_name(name: &str) -> Result<Self, OcrError> {
        let lower = name.trim().trim_start_matches('.').to_ascii_lowercase();
        match lower.as_str() {
            "ocr.txt" | "ocr.text" => Ok(Self::OcrTxt),
            "ocr.html" | "ocr.htm" => Ok(Self::OcrHtml),
            "ocr.xhtml" => Ok(Self::OcrXhtml),
            "ocr.stext" | "ocr.stext.xml" | "ocr.xml" => Ok(Self::OcrStext),
            "ocr.stext.json" | "ocr.json" => Ok(Self::OcrStextJson),
            "ocr.trace" => Ok(Self::OcrTrace),
            "ocr.pdf" => Ok(Self::OcrPdf),
            _ => Err(OcrError::InvalidOptions(format!(
                "unknown OCR output format {name:?}; expected one of ocr.txt, ocr.html, ocr.xhtml, \
                 ocr.stext, ocr.stext.json, ocr.trace, ocr.pdf"
            ))),
        }
    }

    /// Infers an [`OcrOutputFormat`] from a file path suffix such as `"scan.ocr.pdf"` or
    /// `"out.ocr.stext.json"`.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidOptions`] if the file name does not end with a known OCR suffix.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, OcrError> {
        let file_name = path
            .as_ref()
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        for &(suffix, fmt_val) in &[
            (".ocr.stext.json", Self::OcrStextJson),
            (".ocr.stext.xml", Self::OcrStext),
            (".ocr.stext", Self::OcrStext),
            (".ocr.xhtml", Self::OcrXhtml),
            (".ocr.html", Self::OcrHtml),
            (".ocr.trace", Self::OcrTrace),
            (".ocr.txt", Self::OcrTxt),
            (".ocr.pdf", Self::OcrPdf),
        ] {
            if file_name.ends_with(suffix) {
                return Ok(fmt_val);
            }
        }
        Err(OcrError::InvalidOptions(format!(
            "cannot infer OCR output format from path {:?}",
            path.as_ref().display()
        )))
    }

    /// Returns the canonical `MuPDF`-compatible format name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::OcrTxt => "ocr.txt",
            Self::OcrHtml => "ocr.html",
            Self::OcrXhtml => "ocr.xhtml",
            Self::OcrStext => "ocr.stext",
            Self::OcrStextJson => "ocr.stext.json",
            Self::OcrTrace => "ocr.trace",
            Self::OcrPdf => "ocr.pdf",
        }
    }

    /// Returns the MIME media type for this format.
    #[must_use]
    pub const fn media_type(self) -> &'static str {
        match self {
            Self::OcrTxt => "text/plain",
            Self::OcrHtml => "text/html",
            Self::OcrXhtml => "application/xhtml+xml",
            Self::OcrStext | Self::OcrTrace => "application/xml",
            Self::OcrStextJson => "application/json",
            Self::OcrPdf => "application/pdf",
        }
    }
}

impl fmt::Display for OcrOutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for OcrOutputFormat {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_name(s)
    }
}

/// Settings controlling how OCR results are serialized by [`write_ocr_output`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OcrWriteOptions {
    /// Text extraction options for `ocr.txt`, `ocr.html`, `ocr.xhtml`, `ocr.stext`, and
    /// `ocr.stext.json`.
    pub stext: StextOptions,
    /// Output formatting options passed to [`rupdf_stext::TextWriter`].
    pub stext_output: StextOutputOptions,
    /// PDF writer options used when writing `ocr.pdf`.
    pub pdf: PdfWriteOptions,
    /// Optional font used for invisible OCR text in `ocr.pdf` (when `None`, `rupdf-pdf`
    /// synthesizes a compact embedded glyphless Type 3 font automatically).
    pub layer_font: Option<Font>,
    /// Whether to insert separating spaces between consecutive OCR words in `ocr.pdf`.
    pub insert_spaces: bool,
}

impl Default for OcrWriteOptions {
    fn default() -> Self {
        Self {
            stext: StextOptions::default(),
            stext_output: StextOutputOptions::default(),
            pdf: PdfWriteOptions::default(),
            layer_font: None,
            insert_spaces: true,
        }
    }
}

/// OCR output for one page of a document.
#[derive(Debug, Clone)]
pub struct OcrDocumentPage {
    /// Zero-based page index in the source document.
    pub page_index: usize,
    /// Original visual display list of the page.
    pub display_list: Arc<DisplayList>,
    /// Display list combining the original visual events with aligned invisible OCR text.
    pub ocr_display_list: Arc<DisplayList>,
    /// Structured OCR result, or `None` when selective OCR skipped the page.
    pub result: Option<OcrResult>,
    /// Selective OCR decision applied to this page.
    pub decision: PageOcrDecision,
}

/// Complete result of running OCR across one or more pages of a document.
#[derive(Debug, Clone, Default)]
pub struct OcrDocumentResult {
    /// Pages in exact document order.
    pub pages: Vec<OcrDocumentPage>,
    /// Non-fatal warnings collected across all pages.
    pub warnings: Vec<String>,
}

/// Runs selective OCR on a single [`DisplayList`], returning both the structured [`OcrResult`]
/// and an augmented [`DisplayList`] carrying aligned invisible [`Event::IgnoreText`](rupdf_display::Event::IgnoreText).
///
/// # Errors
///
/// Returns [`OcrError`] on rendering, recognition, cancellation, or limit errors.
pub fn ocr_display_list(
    page_index: usize,
    list: Arc<DisplayList>,
    engine: &dyn OcrEngine,
    options: &OcrOptions,
    layer_font: Option<&Font>,
) -> Result<OcrDocumentPage, OcrError> {
    options.cancel.check()?;
    let analysis = analyze_display_list(&list, &options.selective, &options.cancel)?;
    let mut result = run_ocr_for_decision(&list, &analysis.decision, engine, options)?;

    if options.selective.scope != OcrScope::AllPages
        && options.selective.invisible_text == InvisibleTextPolicy::CountAsExisting
        && let Some(ref mut res) = result
    {
        filter_existing_text_overlaps(&list, res, &options.cancel)?;
    }

    let ocr_display_list = if let Some(ref res) = result {
        let mut builder = DisplayList::builder(list.bounds());
        let replay = ReplayOptions {
            cancel: options.cancel.clone(),
            ..ReplayOptions::default()
        };
        list.replay(&mut builder, &replay)?;
        emit_ocr_result(&mut builder, res, layer_font)?;
        Arc::new(builder.finish())
    } else {
        Arc::clone(&list)
    };

    Ok(OcrDocumentPage {
        page_index,
        display_list: list,
        ocr_display_list,
        result,
        decision: analysis.decision,
    })
}

/// Drops recognized OCR words whose bounding boxes are already covered by existing searchable text
/// on hybrid pages so captions or overlaid labels are never emitted twice.
fn filter_existing_text_overlaps(
    list: &DisplayList,
    res: &mut OcrResult,
    cancel: &rupdf_core::CancelToken,
) -> Result<(), OcrError> {
    let stext_opts = StextOptions {
        clip: true,
        ..StextOptions::default()
    };
    let text_page = TextPage::from_display_list(list, &stext_opts, cancel)?;
    let existing_boxes: Vec<Rect> = text_page
        .chars()
        .iter()
        .filter(|ch| {
            !ch.c.is_whitespace() && ch.c != '\u{FFFD}' && !ch.style.contains(Style::INVISIBLE)
        })
        .map(|ch| ch.quad.bounds())
        .filter(|r| r.is_valid() && !r.is_empty())
        .collect();
    if existing_boxes.is_empty() {
        return Ok(());
    }
    for block in &mut res.blocks {
        for line in &mut block.lines {
            line.words.retain(|word| {
                let word_area = (word.bounds.width() * word.bounds.height()).max(1e-3);
                let covered: f32 = existing_boxes
                    .iter()
                    .map(|eb| {
                        let inter = word.bounds.intersect(*eb);
                        if inter.is_empty() {
                            0.0
                        } else {
                            inter.width() * inter.height()
                        }
                    })
                    .sum();
                (covered / word_area) < 0.45
            });
            if !line.words.is_empty() {
                line.bounds = line
                    .words
                    .iter()
                    .fold(Rect::INVALID, |acc, w| acc.enclose(w.bounds));
            }
        }
        block.lines.retain(|l| !l.words.is_empty());
        if !block.lines.is_empty() {
            block.bounds = block
                .lines
                .iter()
                .fold(Rect::INVALID, |acc, l| acc.enclose(l.bounds));
        }
    }
    res.blocks.retain(|b| !b.lines.is_empty());
    Ok(())
}

/// Runs OCR across selected pages (or all pages when `pages` is `None`) of any [`PagedDocument`]
/// in parallel using `rayon`, preserving deterministic page order and respecting `CancelToken`
/// and `Limits`.
///
/// # Errors
///
/// Returns the first [`OcrError`] encountered while reading, rendering, or recognizing any page.
pub fn ocr_document(
    document: &dyn PagedDocument,
    pages: Option<&[usize]>,
    engine: &dyn OcrEngine,
    options: &OcrOptions,
    layer_font: Option<&Font>,
) -> Result<OcrDocumentResult, OcrError> {
    options.cancel.check()?;
    let total = document.page_count(&options.cancel)?;
    let selected: Vec<usize> = match pages {
        Some(indices) => indices.to_vec(),
        None => (0..total).collect(),
    };

    let mut page_opts = PageOptions::default();
    page_opts.cancel = options.cancel.clone();

    // Process all selected pages concurrently; rayon's `collect` preserves exact input order.
    let processed: Vec<OcrDocumentPage> = selected
        .par_iter()
        .map(|&page_index| {
            options.cancel.check()?;
            let list = document.display_list(page_index, &page_opts)?;
            ocr_display_list(page_index, list, engine, options, layer_font)
        })
        .collect::<Result<Vec<_>, OcrError>>()?;

    let mut warnings = options.diagnostics.take();
    for page in &processed {
        if let Some(ref res) = page.result {
            warnings.extend(res.warnings.iter().cloned());
        }
    }

    Ok(OcrDocumentResult {
        pages: processed,
        warnings,
    })
}

/// Serializes an [`OcrDocumentResult`] into any of the 7 Phase 12 [`OcrOutputFormat`]s.
///
/// # Errors
///
/// Returns [`OcrError`] on I/O, cancellation, extraction, or PDF writing errors.
pub fn write_ocr_output<W: Write>(
    result: &OcrDocumentResult,
    format: OcrOutputFormat,
    mut out: W,
    write_options: &OcrWriteOptions,
) -> Result<W, OcrError> {
    let cancel = &write_options.pdf.cancel;
    match format {
        OcrOutputFormat::OcrPdf => {
            let mut writer = PdfWriter::new(out, write_options.pdf.clone())?;
            let mut layer_opts = OcrLayerOptions::new();
            layer_opts.font = write_options.layer_font.clone();
            layer_opts.insert_spaces = write_options.insert_spaces;

            for page in &result.pages {
                cancel.check()?;
                if let Some(ref res) = page.result {
                    let pdf_ocr = res.to_pdf_ocr_page();
                    writer.add_ocr_page(&page.display_list, &pdf_ocr, &layer_opts)?;
                } else {
                    writer.add_page(&page.display_list)?;
                }
            }
            Ok(writer.finish()?)
        }
        OcrOutputFormat::OcrTrace => {
            out.write_all(b"<?xml version=\"1.0\"?>\n<document>\n")?;
            for (i, page) in result.pages.iter().enumerate() {
                cancel.check()?;
                let bounds = page.ocr_display_list.bounds();
                let mediabox = if bounds.is_infinite() {
                    "infinite".to_owned()
                } else {
                    format!(
                        "{} {} {} {}",
                        format_real_f32(bounds.x0),
                        format_real_f32(bounds.y0),
                        format_real_f32(bounds.x1),
                        format_real_f32(bounds.y1),
                    )
                };
                writeln!(out, "<page number=\"{}\" mediabox=\"{mediabox}\">", i + 1)?;
                let mut trace = TraceDevice::new(&mut out);
                let replay = ReplayOptions {
                    cancel: cancel.clone(),
                    ..ReplayOptions::default()
                };
                page.ocr_display_list.replay(&mut trace, &replay)?;
                trace.finish()?;
                out.write_all(b"</page>\n")?;
            }
            out.write_all(b"</document>\n")?;
            out.flush()?;
            Ok(out)
        }
        OcrOutputFormat::OcrTxt
        | OcrOutputFormat::OcrHtml
        | OcrOutputFormat::OcrXhtml
        | OcrOutputFormat::OcrStext
        | OcrOutputFormat::OcrStextJson => {
            let stext_fmt = match format {
                OcrOutputFormat::OcrTxt => StextOutputFormat::Text,
                OcrOutputFormat::OcrHtml => StextOutputFormat::Html,
                OcrOutputFormat::OcrXhtml => StextOutputFormat::Xhtml,
                OcrOutputFormat::OcrStext => StextOutputFormat::Xml,
                OcrOutputFormat::OcrStextJson => StextOutputFormat::Json,
                OcrOutputFormat::OcrTrace | OcrOutputFormat::OcrPdf => unreachable!(),
            };
            let mut stext_opts = write_options.stext.clone();
            if matches!(format, OcrOutputFormat::OcrHtml | OcrOutputFormat::OcrXhtml) {
                stext_opts.preserve_images = true;
            }
            let mut writer = TextWriter::new(out, stext_fmt, write_options.stext_output)?;
            for (i, page) in result.pages.iter().enumerate() {
                cancel.check()?;
                let extracted =
                    TextPage::from_display_list(&page.ocr_display_list, &stext_opts, cancel)?;
                writer.write_page(&extracted, i + 1)?;
            }
            Ok(writer.finish()?)
        }
    }
}

/// Convenience entry point that runs parallel [`ocr_document`] and writes the requested
/// [`OcrOutputFormat`] directly into `out`.
///
/// # Errors
///
/// Returns [`OcrError`] if OCR or output serialization fails.
pub fn ocr_document_to_writer<W: Write>(
    document: &dyn PagedDocument,
    pages: Option<&[usize]>,
    engine: &dyn OcrEngine,
    ocr_options: &OcrOptions,
    format: OcrOutputFormat,
    out: W,
    write_options: &OcrWriteOptions,
) -> Result<W, OcrError> {
    let result = ocr_document(
        document,
        pages,
        engine,
        ocr_options,
        write_options.layer_font.as_ref(),
    )?;
    write_ocr_output(&result, format, out, write_options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_output_format_names_and_paths_round_trip() {
        for fmt_val in OcrOutputFormat::ALL {
            assert_eq!(
                OcrOutputFormat::from_name(fmt_val.name()).expect("known name"),
                fmt_val
            );
            let sample_path = format!("scan.{}", fmt_val.name());
            assert_eq!(
                OcrOutputFormat::from_path(&sample_path).expect("known path"),
                fmt_val
            );
            assert!(!fmt_val.media_type().is_empty());
        }
        assert!(OcrOutputFormat::from_name("png").is_err());
        assert!(OcrOutputFormat::from_path("plain.pdf").is_err());
    }
}
