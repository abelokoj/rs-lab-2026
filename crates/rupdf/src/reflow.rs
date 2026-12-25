//! Fixed-to-reflow bridge turning fixed-layout documents into reflowable HTML books.

use std::sync::Arc;

use rupdf_core::{CancelToken, DocumentFormat};
use rupdf_display::{Layout, LinkTarget, MetadataKey, OutlineItem, PagedDocument};
use rupdf_reflow::ReflowError;
use rupdf_reflow::html::{Book, Chapter, HtmlSource, TocEntry};
use rupdf_stext::{
    ImageOutput, OutputFormat as StextOutputFormat, OutputOptions as StextOutputOptions,
    StextOptions, TextWriter,
};

use crate::document::{Backend, Document};
use crate::error::Error;
use crate::open::OpenOptions;

/// How pages from a fixed-layout document are grouped when building a reflowable [`Book`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReflowMode {
    /// Each source page becomes a deferred chapter so large documents open in `O(1)` time and lay
    /// out pages lazily and in parallel.
    #[default]
    PerPage,
    /// All source pages are merged into one continuous XHTML flow without forced page breaks
    /// between original pages.
    Continuous,
}

/// Settings for [`reflow_document_with`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ReflowOptions {
    /// Chapter-splitting strategy.
    pub mode: ReflowMode,
    /// Structured text extraction settings (defaults to [`StextOptions::semantic`]).
    pub text_options: StextOptions,
    /// Whether extracted images are embedded inline or replaced by descriptions.
    pub images: ImageOutput,
    /// Cooperative cancellation token.
    pub cancel: CancelToken,
}

impl Default for ReflowOptions {
    fn default() -> Self {
        Self {
            mode: ReflowMode::PerPage,
            text_options: StextOptions::semantic(),
            images: ImageOutput::Embed,
            cancel: CancelToken::new(),
        }
    }
}

/// Converts a document into a reflowable [`Document`] laid out to `layout`.
///
/// If `document` is already reflowable (such as EPUB, HTML, Markdown, or DOCX), it is simply
/// re-paginated directly via [`Document::with_layout`] without lossy text extraction.
///
/// For fixed-layout documents (PDF, XPS, SVG, comics, images), each page's semantic text,
/// headings, lists, tables, and images are extracted through `rupdf-stext` as flowing XHTML and
/// opened as a reflowable `html::Book` that supports subsequent [`Document::with_layout`] calls.
///
/// # Errors
///
/// Returns [`Error::PasswordRequired`] if `document` is locked, or another [`Error`] if page
/// counting or extraction fails.
pub fn reflow_document(
    document: &Document,
    layout: &Layout,
    options: &OpenOptions,
) -> Result<Document, Error> {
    let reflow_opts = ReflowOptions {
        cancel: options.cancel.clone(),
        ..ReflowOptions::default()
    };
    reflow_document_with(document, layout, options, &reflow_opts)
}

/// Converts `document` into a reflowable [`Document`] with explicit [`ReflowOptions`].
///
/// # Errors
///
/// Returns [`Error::PasswordRequired`] if `document` is locked, [`Error::Cancelled`] if cancelled,
/// or another [`Error`] if extraction fails.
pub fn reflow_document_with(
    document: &Document,
    layout: &Layout,
    open_options: &OpenOptions,
    reflow_options: &ReflowOptions,
) -> Result<Document, Error> {
    if document.needs_password() {
        return Err(Error::PasswordRequired);
    }
    reflow_options.cancel.check()?;

    if let Some(relaid) = document.with_layout(layout) {
        return Ok(relaid);
    }

    let total = document.try_page_count(&reflow_options.cancel)?;
    let mut effective_open = open_options.clone();
    effective_open.layout = layout.clone();
    let svg_glyphs = effective_open.resolved_svg_glyphs();
    let reflow_open_opts = effective_open.reflow_options(&svg_glyphs);

    let output_opts = StextOutputOptions {
        images: reflow_options.images,
        image_limit: effective_open.limits.max_bitmap,
        ..StextOutputOptions::default()
    };

    let mut builder = Book::builder(DocumentFormat::Xhtml);
    for key in [
        MetadataKey::Title,
        MetadataKey::Author,
        MetadataKey::Subject,
        MetadataKey::Keywords,
        MetadataKey::Creator,
        MetadataKey::Language,
    ] {
        if let Some(value) = document.metadata(key) {
            builder = builder.metadata(key, value);
        }
    }

    match reflow_options.mode {
        ReflowMode::PerPage => {
            for index in 0..total {
                let source_doc = document.clone();
                let stext_opts = reflow_options.text_options.clone();
                let cancel = reflow_options.cancel.clone();
                let chapter_name = page_chapter_href(index);
                builder = builder.chapter(Chapter::deferred(chapter_name.clone(), move || {
                    let page = source_doc
                        .page(index)
                        .map_err(|_| ReflowError::Corrupt("failed to read source page"))?;
                    let text_page = page
                        .text_with(&stext_opts, &cancel)
                        .map_err(|err| map_to_reflow_error(&err))?;
                    let mut out = Vec::new();
                    let mut writer =
                        TextWriter::new(&mut out, StextOutputFormat::Xhtml, output_opts)
                            .map_err(|_| ReflowError::Corrupt("failed to format reflow XHTML"))?;
                    writer
                        .write_page(&text_page, index)
                        .map_err(|_| ReflowError::Corrupt("failed to write reflow page"))?;
                    writer
                        .finish()
                        .map_err(|_| ReflowError::Corrupt("failed to finish reflow XHTML"))?;
                    let xhtml = String::from_utf8_lossy(&out).into_owned();
                    Ok(HtmlSource::xhtml(xhtml, chapter_name.clone()))
                }));
            }
            let toc = map_outline(&document.outline(), ReflowMode::PerPage);
            if !toc.is_empty() {
                builder = builder.toc(toc);
            }
        }
        ReflowMode::Continuous => {
            let mut out = Vec::new();
            let mut writer = TextWriter::new(&mut out, StextOutputFormat::Xhtml, output_opts)?;
            for index in 0..total {
                reflow_options.cancel.check()?;
                let page = document.page(index)?;
                let text_page =
                    page.text_with(&reflow_options.text_options, &reflow_options.cancel)?;
                writer.write_page(&text_page, index)?;
            }
            writer.finish()?;
            let xhtml = String::from_utf8_lossy(&out).into_owned();
            builder = builder.chapter(HtmlSource::xhtml(xhtml, "document.xhtml"));
            let toc = map_outline(&document.outline(), ReflowMode::Continuous);
            if !toc.is_empty() {
                builder = builder.toc(toc);
            }
        }
    }

    let book: Arc<dyn PagedDocument> = Arc::new(builder.build(&reflow_open_opts));
    Ok(Document::from_backend(
        DocumentFormat::Xhtml,
        Backend::Other(book),
        &effective_open,
        svg_glyphs,
    ))
}

fn page_chapter_href(page: usize) -> String {
    format!("page-{page}.xhtml")
}

fn map_outline(items: &[OutlineItem], mode: ReflowMode) -> Vec<TocEntry> {
    items
        .iter()
        .map(|item| {
            let href = item.target.as_ref().and_then(|target| match target {
                LinkTarget::Internal(dest) => Some(match mode {
                    ReflowMode::PerPage => page_chapter_href(dest.page),
                    ReflowMode::Continuous => format!("document.xhtml#page{}", dest.page),
                }),
                LinkTarget::Uri(uri) => Some(uri.clone()),
                _ => None,
            });
            let mut entry = TocEntry::default();
            entry.title = item.title.clone();
            entry.href = href;
            entry.collapsed = !item.open;
            entry.children = map_outline(&item.children, mode);
            entry
        })
        .collect()
}

fn map_to_reflow_error(error: &Error) -> ReflowError {
    match error {
        Error::Cancelled => ReflowError::Cancelled,
        Error::LimitExceeded(what) => ReflowError::LimitExceeded(what),
        _ => ReflowError::Corrupt("failed extracting page for reflow"),
    }
}
