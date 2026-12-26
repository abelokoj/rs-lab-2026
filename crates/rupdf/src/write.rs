//! Unified document writing across all 34 [`OutputFormat`]s (33 `rupdf-output` formats + PDF).

use std::fs::File as FsFile;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::{fmt, mem};

use rupdf_core::Rect;
use rupdf_core::options::{OptionError, Options};
use rupdf_display::{Device, DisplayList, MetadataKey};
use rupdf_output::{
    DocumentInfo, DocumentWriter, OutputError, OutputFormat, PageExtras, SharedBuffer,
    Sink as OutputSink, WriterOptions, create_writer as create_output_writer,
};
use rupdf_pdf::syntax::{PdfDate, PdfVersion};
use rupdf_pdf::writer::{
    Conformance, ConformanceMode, DocumentMetadata as PdfDocumentMetadata, ImageCompression,
    PdfALevel, PdfUaLevel, PdfWriteOptions, PdfWriter, WritePdfError, convert_document_pages,
};

use crate::document::Document;
use crate::error::Error;
use crate::hooks::SvgGlyphRenderer;
use crate::page::DisplayOptions;

/// Destination for [`create_writer`], [`create_pdf_writer`], [`convert_document`], and
/// [`convert_document_to_pdf`].
///
/// Works identically for [`OutputFormat::Pdf`] (written through `rupdf-pdf`) and all 33 non-PDF
/// formats (written through `rupdf-output`).
pub struct Sink(SinkKind);

enum SinkKind {
    Stream(Box<dyn Write + Send>),
    Path(PathBuf),
}

impl fmt::Debug for Sink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            SinkKind::Stream(_) => f.write_str("Sink::Stream"),
            SinkKind::Path(path) => f.debug_tuple("Sink::Path").field(path).finish(),
        }
    }
}

impl Sink {
    /// Directs output to a single writer stream.
    #[must_use]
    pub fn stream(out: impl Write + Send + 'static) -> Self {
        Self(SinkKind::Stream(Box::new(out)))
    }

    /// Directs output to a filesystem path (or printf-style per-page pattern such as
    /// `page-%03d.png` for single-page-per-file formats).
    #[must_use]
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self(SinkKind::Path(path.into()))
    }

    /// Collects output in an in-memory [`SharedBuffer`].
    #[must_use]
    pub fn memory() -> (Self, SharedBuffer) {
        let buffer = SharedBuffer::default();
        (Self::stream(buffer.clone()), buffer)
    }

    fn into_output_sink(self) -> OutputSink {
        match self.0 {
            SinkKind::Stream(out) => OutputSink::stream(out),
            SinkKind::Path(path) => OutputSink::path(path),
        }
    }

    fn into_single_writer(self) -> io::Result<Box<dyn Write + Send>> {
        match self.0 {
            SinkKind::Stream(out) => Ok(out),
            SinkKind::Path(path) => Ok(Box::new(BufWriter::new(FsFile::create(path)?))),
        }
    }
}

/// Adapts [`PdfWriter`] to the [`DocumentWriter`] trait so PDF and non-PDF formats share one
/// streaming writer interface.
struct PdfDocumentWriter {
    writer: PdfWriter<Box<dyn Write + Send>>,
    metadata: PdfDocumentMetadata,
}

impl fmt::Debug for PdfDocumentWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PdfDocumentWriter")
            .field("page_count", &self.writer.page_count())
            .finish_non_exhaustive()
    }
}

impl DocumentWriter for PdfDocumentWriter {
    fn begin_page(&mut self, bounds: Rect) -> Result<&mut dyn Device, OutputError> {
        self.writer
            .begin_page(bounds)
            .map_err(write_pdf_to_output_error)
    }

    fn end_page(&mut self) -> Result<(), OutputError> {
        self.writer.end_page().map_err(write_pdf_to_output_error)
    }

    fn add_page_with(
        &mut self,
        page: &DisplayList,
        extras: &PageExtras,
    ) -> Result<(), OutputError> {
        self.writer
            .add_page_with(page, &extras.links)
            .map_err(write_pdf_to_output_error)
    }

    fn set_info(&mut self, info: &DocumentInfo) {
        merge_document_info(&mut self.metadata, info);
        self.writer.set_metadata(self.metadata.clone());
    }

    fn finish(self: Box<Self>) -> Result<(), OutputError> {
        let mut sink = self.writer.finish().map_err(write_pdf_to_output_error)?;
        sink.flush()?;
        Ok(())
    }
}

/// Creates a streaming [`DocumentWriter`] for any [`OutputFormat`], including [`OutputFormat::Pdf`].
///
/// Automatically wires [`SvgGlyphRenderer`] when `options.svg_glyphs` is `None`. When `format` is
/// [`OutputFormat::Pdf`], recognized PDF writer keys (`version`, `pdfa`, `pdfua`,
/// `conformance-mode`, `subset-fonts`, `object-streams`, `deterministic`, `write-xmp`/`xmp`,
/// `pass-through-images`, `image-compression`, `quality`, `title`, `author`, `subject`,
/// `keywords`, `creator`, `producer`, `language`) are parsed from `options.options`, and any
/// unknown keys are reported to `options.diagnostics`.
///
/// # Errors
///
/// Returns [`Error`] if an option value is invalid or initializing the underlying writer fails.
pub fn create_writer(
    format: OutputFormat,
    mut options: WriterOptions,
    sink: Sink,
) -> Result<Box<dyn DocumentWriter>, Error> {
    if options.svg_glyphs.is_none() {
        options.svg_glyphs = Some(Arc::new(SvgGlyphRenderer::new(options.limits)));
    }
    if format == OutputFormat::Pdf {
        let pdf_options = pdf_write_options_from_writer_options(options)?;
        return create_pdf_writer(pdf_options, sink);
    }
    Ok(create_output_writer(
        format,
        options,
        sink.into_output_sink(),
    )?)
}

/// Creates a streaming PDF [`DocumentWriter`] directly from typed [`PdfWriteOptions`] (supporting
/// `PDF/A`, `PDF/UA`, custom output intents, and viewer preferences).
///
/// # Errors
///
/// Returns [`Error`] if the sink cannot be opened or `options` combines incompatible standards.
pub fn create_pdf_writer(
    options: PdfWriteOptions,
    sink: Sink,
) -> Result<Box<dyn DocumentWriter>, Error> {
    let metadata = options.metadata.clone();
    let out = sink.into_single_writer()?;
    let writer = PdfWriter::new(out, options)?;
    Ok(Box::new(PdfDocumentWriter { writer, metadata }))
}

/// Converts all or selected 0-based `pages` of `document` into any [`OutputFormat`] (including
/// PDF, `PDF/A`, and `PDF/UA`).
///
/// When `format` is [`OutputFormat::Pdf`], delegates to [`convert_document_pages`] so outlines,
/// page labels, named destinations, and remapped internal links are preserved alongside page
/// content.
///
/// # Errors
///
/// Returns [`Error::PasswordRequired`] if `document` is locked, [`Error::PageOutOfRange`] if any
/// index in `pages` exceeds the page count, or another [`Error`] if reading or writing fails.
pub fn convert_document(
    document: &Document,
    format: OutputFormat,
    mut options: WriterOptions,
    sink: Sink,
    pages: Option<&[usize]>,
) -> Result<(), Error> {
    if document.needs_password() {
        return Err(Error::PasswordRequired);
    }
    let cancel = options.cancel.clone();
    let total = document.try_page_count(&cancel)?;
    if let Some(selected) = pages {
        for &index in selected {
            if index >= total {
                return Err(Error::PageOutOfRange {
                    index,
                    page_count: total,
                });
            }
        }
    }

    if format == OutputFormat::Pdf {
        let pdf_options = pdf_write_options_from_writer_options(options)?;
        return convert_document_to_pdf(document, pdf_options, sink, pages);
    }

    if options.svg_glyphs.is_none() {
        options.svg_glyphs = Some(Arc::clone(document.svg_glyphs()));
    }
    if let Some(selected) = pages
        && options.page_map.is_none()
    {
        let mut map = vec![usize::MAX; total];
        for (out_idx, &src_idx) in selected.iter().enumerate() {
            if let Some(slot) = map.get_mut(src_idx)
                && *slot == usize::MAX
            {
                *slot = out_idx;
            }
        }
        options.page_map = Some(map.into());
    }
    let mut writer = create_writer(format, options, sink)?;
    writer.set_info(&document_info_from(document));

    let mut page_opts = DisplayOptions::default();
    page_opts.cancel = cancel.clone();
    let indices: Vec<usize> = match pages {
        Some(selected) => selected.to_vec(),
        None => (0..total).collect(),
    };
    for index in indices {
        cancel.check()?;
        let page = document.page(index)?;
        let list = page.display_list_with(&page_opts)?;
        let mut extras = PageExtras::default();
        extras.links = page.links().unwrap_or_default();
        writer.add_page_with(&list, &extras)?;
    }
    writer.finish()?;
    Ok(())
}

/// Converts all or selected 0-based `pages` of `document` to PDF using typed [`PdfWriteOptions`].
///
/// # Errors
///
/// Returns [`Error::PasswordRequired`] if locked, [`Error::PageOutOfRange`] if any requested page
/// index is out of range, or [`Error::WritePdf`] if writing or conformance checking fails.
pub fn convert_document_to_pdf(
    document: &Document,
    options: PdfWriteOptions,
    sink: Sink,
    pages: Option<&[usize]>,
) -> Result<(), Error> {
    if document.needs_password() {
        return Err(Error::PasswordRequired);
    }
    let total = document.try_page_count(&options.cancel)?;
    if let Some(selected) = pages {
        for &index in selected {
            if index >= total {
                return Err(Error::PageOutOfRange {
                    index,
                    page_count: total,
                });
            }
        }
    }
    let out = sink.into_single_writer()?;
    let mut out = convert_document_pages(document, pages, out, options)?;
    out.flush()?;
    Ok(())
}

fn document_info_from(document: &Document) -> DocumentInfo {
    let mut info = DocumentInfo::default();
    info.title = document.metadata(MetadataKey::Title);
    info.author = document.metadata(MetadataKey::Author);
    info.subject = document.metadata(MetadataKey::Subject);
    info.keywords = document.metadata(MetadataKey::Keywords);
    info.language = document.metadata(MetadataKey::Language);
    info.modified = document.metadata(MetadataKey::ModificationDate);
    info
}

fn merge_document_info(target: &mut PdfDocumentMetadata, info: &DocumentInfo) {
    if let Some(title) = &info.title {
        target.title = Some(title.clone());
    }
    if let Some(author) = &info.author {
        target.author = Some(author.clone());
    }
    if let Some(subject) = &info.subject {
        target.subject = Some(subject.clone());
    }
    if let Some(keywords) = &info.keywords {
        target.keywords = Some(keywords.clone());
    }
    if let Some(language) = &info.language {
        target.language = Some(language.clone());
    }
    if let Some(modified) = &info.modified
        && let Some(date) = parse_date(modified)
    {
        target.modified = Some(date);
    }
}

fn pdf_write_options_from_writer_options(
    mut writer_options: WriterOptions,
) -> Result<PdfWriteOptions, Error> {
    let mut opts = PdfWriteOptions::default();
    opts.limits = writer_options.limits;
    opts.cancel = writer_options.cancel.clone();
    opts.diagnostics = writer_options.diagnostics.clone();

    let mut parsed = mem::take(&mut writer_options.options);

    if let Some(version) = parsed.take_string("version") {
        opts.version = parse_pdf_version("version", version)?;
    }
    let pdf_a = match parsed
        .take_string("pdfa")
        .or_else(|| parsed.take_string("pdf-a"))
    {
        Some(value) => parse_pdf_a("pdfa", value)?,
        None => None,
    };
    let pdf_ua = match parsed
        .take_string("pdfua")
        .or_else(|| parsed.take_string("pdf-ua"))
    {
        Some(value) => parse_pdf_ua("pdfua", value)?,
        None => None,
    };
    if pdf_a.is_some() || pdf_ua.is_some() {
        opts.conformance = Some(Conformance { pdf_a, pdf_ua });
    }
    if let Some(mode) = parsed.take_string("conformance-mode") {
        opts.conformance_mode = match mode.to_ascii_lowercase().as_str() {
            "strict" => ConformanceMode::Strict,
            "omit" | "lenient" | "omit-claim" => ConformanceMode::OmitClaimOnFailure,
            _ => {
                return Err(invalid_option("conformance-mode", mode, "strict or omit"));
            }
        };
    }
    if let Some(flag) = parsed.take_bool("subset-fonts")? {
        opts.subset_fonts = flag;
    }
    if let Some(flag) = parsed.take_bool("object-streams")? {
        opts.object_streams = flag;
    }
    if let Some(flag) = parsed.take_bool("deterministic")? {
        opts.deterministic = flag;
    }
    if let Some(flag) = parsed.take_bool("write-xmp")? {
        opts.write_xmp = flag;
    }
    if let Some(flag) = parsed.take_bool("xmp")? {
        opts.write_xmp = flag;
    }
    if let Some(flag) = parsed.take_bool("pass-through-images")? {
        opts.pass_through_images = flag;
    }
    let quality = take_quality(&mut parsed)?;
    if let Some(compression) = parsed.take_string("image-compression") {
        let q = quality.unwrap_or(85);
        opts.image_compression = match compression.to_ascii_lowercase().as_str() {
            "lossless" | "flate" => ImageCompression::Lossless,
            "jpeg" | "jpg" | "dct" => ImageCompression::Jpeg { quality: q },
            "auto" => ImageCompression::Auto { quality: q },
            _ => {
                return Err(invalid_option(
                    "image-compression",
                    compression,
                    "lossless, jpeg, or auto",
                ));
            }
        };
    } else if let Some(q) = quality {
        opts.image_compression = ImageCompression::Auto { quality: q };
    }

    opts.metadata.title = parsed.take_string("title");
    opts.metadata.author = parsed.take_string("author");
    opts.metadata.subject = parsed.take_string("subject");
    opts.metadata.keywords = parsed.take_string("keywords");
    opts.metadata.creator = parsed.take_string("creator");
    opts.metadata.producer = parsed.take_string("producer");
    opts.metadata.language = parsed.take_string("language");

    for warning in parsed.finish() {
        writer_options.diagnostics.warn(warning);
    }
    Ok(opts)
}

fn take_quality(options: &mut Options) -> Result<Option<u8>, Error> {
    let Some(number) = options.take_number("quality")? else {
        return Ok(None);
    };
    let rounded = number.round();
    if !(1.0..=100.0).contains(&rounded) {
        return Err(invalid_option(
            "quality",
            number.to_string(),
            "an integer from 1 to 100",
        ));
    }
    Ok(Some(rounded as u8))
}

fn parse_pdf_version(name: &str, value: String) -> Result<PdfVersion, Error> {
    match value.trim() {
        "1.4" => Ok(PdfVersion::new(1, 4)),
        "1.5" => Ok(PdfVersion::new(1, 5)),
        "1.6" => Ok(PdfVersion::new(1, 6)),
        "1.7" => Ok(PdfVersion::new(1, 7)),
        "2.0" => Ok(PdfVersion::new(2, 0)),
        _ => Err(invalid_option(name, value, "1.4, 1.5, 1.6, 1.7, or 2.0")),
    }
}

fn parse_pdf_a(name: &str, value: String) -> Result<Option<PdfALevel>, Error> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" | "" => Ok(None),
        "1b" | "pdf/a-1b" => Ok(Some(PdfALevel::A1b)),
        "2b" | "pdf/a-2b" => Ok(Some(PdfALevel::A2b)),
        "2u" | "pdf/a-2u" => Ok(Some(PdfALevel::A2u)),
        "3b" | "pdf/a-3b" => Ok(Some(PdfALevel::A3b)),
        "4" | "pdf/a-4" => Ok(Some(PdfALevel::A4)),
        "4f" | "pdf/a-4f" => Ok(Some(PdfALevel::A4f)),
        _ => Err(invalid_option(
            name,
            value,
            "1b, 2b, 2u, 3b, 4, 4f, or none",
        )),
    }
}

fn parse_pdf_ua(name: &str, value: String) -> Result<Option<PdfUaLevel>, Error> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" | "" => Ok(None),
        "1" | "pdf/ua-1" => Ok(Some(PdfUaLevel::Ua1)),
        "2" | "pdf/ua-2" => Ok(Some(PdfUaLevel::Ua2)),
        _ => Err(invalid_option(name, value, "1, 2, or none")),
    }
}

fn invalid_option(name: &str, value: String, expected: &'static str) -> Error {
    Error::Option(OptionError::InvalidValue {
        name: name.to_owned(),
        value,
        expected,
    })
}

fn write_pdf_to_output_error(err: WritePdfError) -> OutputError {
    match err {
        WritePdfError::Cancelled => OutputError::Cancelled,
        WritePdfError::Io(io_err) => OutputError::Io(io_err),
        WritePdfError::LimitExceeded(what) => OutputError::LimitExceeded(what),
        WritePdfError::Codec(codec_err) => OutputError::Codec(codec_err),
        WritePdfError::Unsupported(what) => OutputError::Unsupported(what),
        other => OutputError::Device(rupdf_display::DeviceError::Other(Box::new(other))),
    }
}

/// Parses either a PDF date string (`D:YYYY...`) or an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
fn parse_date(text: &str) -> Option<PdfDate> {
    let trimmed = text.trim();
    if trimmed.contains('-')
        && let Some(date) = parse_rfc3339(trimmed)
    {
        return Some(date);
    }
    PdfDate::parse(trimmed)
}

fn parse_rfc3339(text: &str) -> Option<PdfDate> {
    let bytes = text.as_bytes();
    let parse_u16 = |range: std::ops::Range<usize>| -> Option<u16> {
        std::str::from_utf8(bytes.get(range)?).ok()?.parse().ok()
    };
    let parse_u8 = |range: std::ops::Range<usize>| -> Option<u8> {
        std::str::from_utf8(bytes.get(range)?).ok()?.parse().ok()
    };
    let year = parse_u16(0..4)?;
    if bytes.get(4) != Some(&b'-') {
        return None;
    }
    let month = parse_u8(5..7).filter(|m| (1..=12).contains(m))?;
    if bytes.get(7) != Some(&b'-') {
        return None;
    }
    let day = parse_u8(8..10).filter(|d| (1..=31).contains(d))?;
    if bytes.len() == 10 {
        return Some(PdfDate {
            year,
            month,
            day,
            hour: 0,
            minute: 0,
            second: 0,
            utc_offset: None,
        });
    }
    if !matches!(bytes.get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let hour = parse_u8(11..13).filter(|h| *h <= 23)?;
    if bytes.get(13) != Some(&b':') {
        return None;
    }
    let minute = parse_u8(14..16).filter(|m| *m <= 59)?;
    let (second, mut rest) = if bytes.get(16) == Some(&b':') {
        let second = parse_u8(17..19).filter(|s| *s <= 60)?.min(59);
        (second, bytes.get(19..).unwrap_or_default())
    } else {
        (0, bytes.get(16..).unwrap_or_default())
    };
    // Skip optional fractional seconds.
    if rest.starts_with(b".") {
        let frac = rest[1..].iter().take_while(|b| b.is_ascii_digit()).count();
        rest = rest.get(1 + frac..).unwrap_or_default();
    }
    let utc_offset = match rest.first() {
        Some(b'Z' | b'z') => Some(0),
        Some(sign @ (b'+' | b'-')) => {
            let tz_h = std::str::from_utf8(rest.get(1..3)?)
                .ok()?
                .parse::<i16>()
                .ok()?;
            let min_slice = if rest.get(3) == Some(&b':') {
                rest.get(4..6)?
            } else {
                rest.get(3..5)?
            };
            let tz_m = std::str::from_utf8(min_slice).ok()?.parse::<i16>().ok()?;
            let total = tz_h.checked_mul(60)?.checked_add(tz_m)?;
            Some(if *sign == b'-' { -total } else { total })
        }
        _ => None,
    };
    Some(PdfDate {
        year,
        month,
        day,
        hour,
        minute,
        second,
        utc_offset,
    })
}
