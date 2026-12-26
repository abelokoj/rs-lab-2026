//! Unified [`Document`] handle spanning PDF and every non-PDF format.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use rayon::prelude::*;
use rupdf_core::{CancelToken, Diagnostics, DocumentFormat, Limits, Rect};
use rupdf_display::{
    Destination, DisplayList, Layout, Link, MetadataKey, OutlineItem, PageError, PageOptions,
    PagedDocument,
};
use rupdf_pdf::PdfDocument;
use rupdf_pdf::content::PageChange;
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::write::{WriteOptions, save as save_pdf_file, write as write_pdf_file};
use rupdf_pdf::syntax::{
    Available, File as PdfFile, OpenOptions as PdfOpenOptions, Permissions, SyntaxError,
};
use rupdf_render::SvgGlyphs;
use rupdf_stext::{SearchHit, SearchIndex, SearchOptions, Searcher, StextOptions, TextPage};

use crate::error::Error;
use crate::open::{OpenOptions, build_pdf_document, open_bytes, open_bytes_as, open_path};
use crate::page::Page;

/// State of an encrypted PDF opened without a password.
pub(crate) struct LockedPdf {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) limits: Limits,
    pub(crate) cancel: CancelToken,
    pub(crate) available: Option<Available>,
    pub(crate) loader_options: LoaderOptions,
}

impl fmt::Debug for LockedPdf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LockedPdf")
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// State of an unlocked PDF document.
#[derive(Clone)]
pub(crate) struct PdfBackend {
    pub(crate) doc: PdfDocument,
    pub(crate) loader_options: LoaderOptions,
    pub(crate) available: Option<Available>,
}

/// Internal document implementation selected when opening a file.
#[derive(Clone)]
pub(crate) enum Backend {
    Pdf(Box<PdfBackend>),
    LockedPdf(Arc<LockedPdf>),
    Other(Arc<dyn PagedDocument>),
}

impl fmt::Debug for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pdf(pdf) => f.debug_tuple("Pdf").field(&pdf.doc).finish(),
            Self::LockedPdf(locked) => f.debug_tuple("LockedPdf").field(locked).finish(),
            Self::Other(doc) => f.debug_tuple("Other").field(&doc.format()).finish(),
        }
    }
}

/// Unified multi-format document handle.
///
/// Cloning a [`Document`] is cheap (reference-counted), and every method may be called
/// concurrently from multiple threads without external locking. Edits and relayouts produce a new
/// snapshot while existing clones keep seeing their original state.
#[derive(Clone)]
pub struct Document {
    format: DocumentFormat,
    backend: Backend,
    limits: Limits,
    cancel: CancelToken,
    diagnostics: Diagnostics,
    layout: Layout,
    svg_glyphs: Arc<dyn SvgGlyphs>,
}

impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("format", &self.format)
            .field("backend", &self.backend)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl Document {
    pub(crate) fn from_backend(
        format: DocumentFormat,
        backend: Backend,
        options: &OpenOptions,
        svg_glyphs: Arc<dyn SvgGlyphs>,
    ) -> Self {
        Self {
            format,
            backend,
            limits: options.limits,
            cancel: options.cancel.clone(),
            diagnostics: options.diagnostics.clone(),
            layout: options.layout.clone(),
            svg_glyphs,
        }
    }

    /// Opens a document from a filesystem `path` using default [`OpenOptions`].
    ///
    /// Format detection inspects magic bytes first and falls back to the filename extension.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the file cannot be read, its format is unrecognized, or opening fails.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path, &OpenOptions::default())
    }

    /// Opens a document from a filesystem `path` with explicit [`OpenOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the file cannot be read, its format is unrecognized, or opening fails.
    pub fn open_with(path: impl AsRef<Path>, options: &OpenOptions) -> Result<Self, Error> {
        open_path(path.as_ref(), options)
    }

    /// Opens a document from an in-memory buffer, detecting its format from content and an
    /// optional filename, extension, or MIME `hint`.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the format is unrecognized or the document cannot be opened.
    pub fn from_bytes(
        bytes: Arc<[u8]>,
        hint: Option<&str>,
        options: &OpenOptions,
    ) -> Result<Self, Error> {
        open_bytes(bytes, hint, options)
    }

    /// Opens a document from an in-memory buffer as the explicitly specified [`DocumentFormat`].
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if `format` is unsupported or the document cannot be opened.
    pub fn from_bytes_as(
        bytes: Arc<[u8]>,
        format: DocumentFormat,
        options: &OpenOptions,
    ) -> Result<Self, Error> {
        open_bytes_as(bytes, format, options)
    }

    /// Wraps an already-opened or freshly constructed PDF [`PdfFile`] as a [`Document`].
    ///
    /// Interactive appearance synthesis and `OpenType` SVG glyph hooks are wired automatically.
    #[must_use]
    pub fn from_pdf_file(file: PdfFile, options: &OpenOptions) -> Self {
        let loader_options = options.pdf_loader_options();
        let svg_glyphs = options.resolved_svg_glyphs();
        let doc = build_pdf_document(file, loader_options.clone());
        Self::from_backend(
            DocumentFormat::Pdf,
            Backend::Pdf(Box::new(PdfBackend {
                doc,
                loader_options,
                available: options.available.clone(),
            })),
            options,
            svg_glyphs,
        )
    }

    /// Returns the detected or declared [`DocumentFormat`].
    #[must_use]
    pub const fn format(&self) -> DocumentFormat {
        self.format
    }

    /// Returns the active [`Limits`] for this document.
    #[must_use]
    pub const fn limits(&self) -> Limits {
        self.limits
    }

    /// Returns the default [`CancelToken`] associated with this document.
    #[must_use]
    pub const fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    /// Returns the current [`Layout`] used for reflowable pagination.
    #[must_use]
    pub const fn layout(&self) -> &Layout {
        &self.layout
    }

    pub(crate) const fn svg_glyphs(&self) -> &Arc<dyn SvgGlyphs> {
        &self.svg_glyphs
    }

    /// Returns the number of pages in the document, or `0` if the document is still locked by a
    /// password or counting fails.
    ///
    /// Use [`Self::try_page_count`] when you need to distinguish errors or pass a custom
    /// [`CancelToken`].
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.try_page_count(&self.cancel).unwrap_or(0)
    }

    /// Returns the number of pages in the document, reporting locking, cancellation, or layout
    /// errors.
    ///
    /// # Errors
    ///
    /// Returns [`Error::PasswordRequired`] if the document is locked, [`Error::Cancelled`] if
    /// `cancel` was triggered, or another [`Error`] if page counting fails.
    pub fn try_page_count(&self, cancel: &CancelToken) -> Result<usize, Error> {
        match &self.backend {
            Backend::Pdf(pdf) => Ok(PagedDocument::page_count(&pdf.doc, cancel)?),
            Backend::LockedPdf(_) => Err(Error::PasswordRequired),
            Backend::Other(doc) => Ok(doc.page_count(cancel)?),
        }
    }

    /// Returns `true` when this is an encrypted PDF that still requires a password.
    #[must_use]
    pub const fn needs_password(&self) -> bool {
        matches!(self.backend, Backend::LockedPdf(_))
    }

    /// Attempts to unlock an encrypted PDF (or upgrade user access to owner access) with
    /// `password`.
    ///
    /// Returns `Ok(true)` if the document is now authenticated (including when no password was
    /// needed), and `Ok(false)` if `password` was rejected, leaving the document unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if re-opening fails for a reason other than a wrong password (such as
    /// unsupported encryption or cancellation).
    pub fn authenticate(&mut self, password: &str) -> Result<bool, Error> {
        match self.authenticated(password) {
            Ok(unlocked) => {
                *self = unlocked;
                Ok(true)
            }
            Err(Error::WrongPassword | Error::PasswordRequired) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Returns an authenticated snapshot of this document using `password`, leaving `self`
    /// untouched.
    ///
    /// For unencrypted documents or non-PDF formats, returns a cheap clone of `self`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::WrongPassword`] if the password is rejected, or another [`Error`] if
    /// decryption fails.
    pub fn authenticated(&self, password: &str) -> Result<Self, Error> {
        match &self.backend {
            Backend::LockedPdf(locked) => {
                let pdf_opts = PdfOpenOptions {
                    password: Some(password.to_owned()),
                    limits: locked.limits,
                    cancel: locked.cancel.clone(),
                    available: locked.available.clone(),
                };
                let file = PdfFile::open(Arc::clone(&locked.bytes), &pdf_opts)?;
                for warning in self.diagnostics.take() {
                    file.diagnostics().warn(warning);
                }
                let doc = build_pdf_document(file, locked.loader_options.clone());
                Ok(Self {
                    backend: Backend::Pdf(Box::new(PdfBackend {
                        doc,
                        loader_options: locked.loader_options.clone(),
                        available: locked.available.clone(),
                    })),
                    ..self.clone()
                })
            }
            Backend::Pdf(pdf) => {
                if pdf.doc.file().access().is_none() {
                    return Ok(self.clone());
                }
                let pdf_opts = PdfOpenOptions {
                    password: Some(password.to_owned()),
                    limits: self.limits,
                    cancel: self.cancel.clone(),
                    available: pdf.available.clone(),
                };
                let file = PdfFile::open(Arc::clone(pdf.doc.file().source()), &pdf_opts)?;
                let new_doc = build_pdf_document(file, pdf.loader_options.clone());
                Ok(Self {
                    backend: Backend::Pdf(Box::new(PdfBackend {
                        doc: new_doc,
                        loader_options: pdf.loader_options.clone(),
                        available: pdf.available.clone(),
                    })),
                    ..self.clone()
                })
            }
            Backend::Other(_) => Ok(self.clone()),
        }
    }

    /// Returns the active [`Permissions`] for this document.
    ///
    /// Locked PDFs report [`Permissions::NONE`]; unencrypted PDFs and non-PDF formats report
    /// [`Permissions::ALL`].
    #[must_use]
    pub fn permissions(&self) -> Permissions {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.file().permissions(),
            Backend::LockedPdf(_) => Permissions::NONE,
            Backend::Other(_) => Permissions::ALL,
        }
    }

    /// Returns `true` when this document supports pagination to a new [`Layout`] through
    /// [`Self::with_layout`].
    #[must_use]
    pub const fn is_reflowable(&self) -> bool {
        matches!(
            self.format,
            DocumentFormat::Epub
                | DocumentFormat::Mobi
                | DocumentFormat::Fb2
                | DocumentFormat::Html
                | DocumentFormat::Xhtml
                | DocumentFormat::Markdown
                | DocumentFormat::Text
                | DocumentFormat::Docx
                | DocumentFormat::Xlsx
                | DocumentFormat::Pptx
                | DocumentFormat::Odt
                | DocumentFormat::Ods
                | DocumentFormat::Odp
                | DocumentFormat::Hwpx
        )
    }

    /// Returns a new document snapshot laid out with `layout`, or `None` for fixed-layout
    /// formats.
    #[must_use]
    pub fn with_layout(&self, layout: &Layout) -> Option<Self> {
        match &self.backend {
            Backend::Other(doc) => {
                let relaid = doc.with_layout(layout)?;
                Some(Self {
                    backend: Backend::Other(relaid),
                    layout: layout.clone(),
                    ..self.clone()
                })
            }
            Backend::Pdf(_) | Backend::LockedPdf(_) => None,
        }
    }

    /// Returns a metadata field from the document, if present.
    #[must_use]
    pub fn metadata(&self, key: MetadataKey) -> Option<String> {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.metadata(key),
            Backend::LockedPdf(_) => match key {
                MetadataKey::Format => Some("PDF".to_owned()),
                MetadataKey::Encryption => Some("Encrypted".to_owned()),
                _ => None,
            },
            Backend::Other(doc) => doc.metadata(key),
        }
    }

    /// Returns the document outline (table of contents / bookmarks).
    #[must_use]
    pub fn outline(&self) -> Vec<OutlineItem> {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.outline(),
            Backend::LockedPdf(_) => Vec::new(),
            Backend::Other(doc) => doc.outline(),
        }
    }

    /// Returns the custom display label for 0-based page `index`, if it differs from `index + 1`.
    #[must_use]
    pub fn page_label(&self, index: usize) -> Option<String> {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.page_label(index),
            Backend::LockedPdf(_) => None,
            Backend::Other(doc) => doc.page_label(index),
        }
    }

    /// Resolves a named destination within the document.
    #[must_use]
    pub fn named_destination(&self, name: &str) -> Option<Destination> {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.named_destination(name),
            Backend::LockedPdf(_) => None,
            Backend::Other(doc) => doc.named_destination(name),
        }
    }

    /// Returns the bounding rectangle (in points, origin at top-left) of 0-based page `index`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::PasswordRequired`] if locked, or [`Error::PageOutOfRange`] when `index` is
    /// outside the document.
    pub fn page_bounds(&self, index: usize) -> Result<Rect, Error> {
        let size = match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.page_size(index),
            Backend::LockedPdf(_) => return Err(Error::PasswordRequired),
            Backend::Other(doc) => doc.page_size(index),
        };
        let (width, height) = size.map_err(|err| self.map_page_error(err))?;
        Ok(Rect::new(0.0, 0.0, width, height))
    }

    /// Opens a handle to 0-based page `index`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::PasswordRequired`] if the document is locked, or [`Error::PageOutOfRange`]
    /// if `index` is past the last page.
    pub fn page(&self, index: usize) -> Result<Page, Error> {
        let bounds = self.page_bounds(index)?;
        Ok(Page::new(self.clone(), index, bounds))
    }

    /// Searches every page in parallel (using `rayon`) for any of `needles`, returning hits in
    /// page order.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Search`] if a needle is empty or an invalid regular expression,
    /// [`Error::PasswordRequired`] if locked, or [`Error::Cancelled`] if cancelled.
    pub fn search_all<S: AsRef<str>>(
        &self,
        needles: impl IntoIterator<Item = S>,
        options: &SearchOptions,
    ) -> Result<Vec<SearchHit>, Error> {
        self.search_all_with(needles, options, &StextOptions::default(), &self.cancel)
    }

    /// Searches every page in parallel with custom text extraction options and cancellation token.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Search`] for invalid needles, [`Error::PasswordRequired`] if locked, or
    /// [`Error::Cancelled`] if `cancel` is triggered.
    pub fn search_all_with<S: AsRef<str>>(
        &self,
        needles: impl IntoIterator<Item = S>,
        search_options: &SearchOptions,
        text_options: &StextOptions,
        cancel: &CancelToken,
    ) -> Result<Vec<SearchHit>, Error> {
        let searcher = Searcher::new(needles, search_options)?;
        let total = self.try_page_count(cancel)?;
        searcher.search_all(0..total, cancel, |index| {
            self.page(index)?.text_with(text_options, cancel)
        })
    }

    /// Builds a trigram [`SearchIndex`] across every page of this document in parallel.
    ///
    /// Pass the resulting index to [`Self::search_all_with_index`] to skip extracting pages that
    /// cannot match a plain-text needle.
    ///
    /// # Errors
    ///
    /// Returns [`Error::PasswordRequired`] if locked, [`Error::Cancelled`] if cancelled, or
    /// another [`Error`] if text extraction fails on any page.
    pub fn build_search_index(&self) -> Result<SearchIndex, Error> {
        let total = self.try_page_count(&self.cancel)?;
        let text_options = StextOptions::default();
        let pages: Vec<TextPage> = (0..total)
            .into_par_iter()
            .map(|index| {
                self.cancel.check()?;
                self.page(index)?.text_with(&text_options, &self.cancel)
            })
            .collect::<Result<_, Error>>()?;
        let mut search_index = SearchIndex::new();
        for (number, page) in pages.iter().enumerate() {
            search_index.insert(number, page);
        }
        Ok(search_index)
    }

    /// Searches every page in parallel for `needle`, using [`SearchIndex::may_match`] when `index`
    /// is provided to skip pages that cannot match, and returns `(page_index, hits)` for pages
    /// with at least one match.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Search`] if `needle` is empty or an invalid regular expression,
    /// [`Error::PasswordRequired`] if locked, or [`Error::Cancelled`] if cancelled.
    pub fn search_all_with_index(
        &self,
        needle: &str,
        options: &SearchOptions,
        index: Option<&SearchIndex>,
    ) -> Result<Vec<(usize, Vec<SearchHit>)>, Error> {
        let searcher = Searcher::new([needle], options)?;
        let total = self.try_page_count(&self.cancel)?;
        let text_options = StextOptions::default();
        let candidates: Vec<usize> = (0..total)
            .filter(|&page_idx| index.is_none_or(|idx| idx.may_match(page_idx, &searcher)))
            .collect();
        let per_page: Vec<Option<(usize, Vec<SearchHit>)>> = candidates
            .into_par_iter()
            .map(
                |page_idx| -> Result<Option<(usize, Vec<SearchHit>)>, Error> {
                    self.cancel.check()?;
                    let text = self
                        .page(page_idx)?
                        .text_with(&text_options, &self.cancel)?;
                    let hits = searcher.search_page(&text, page_idx);
                    Ok((!hits.is_empty()).then_some((page_idx, hits)))
                },
            )
            .collect::<Result<_, Error>>()?;
        Ok(per_page.into_iter().flatten().collect())
    }

    /// Returns the shared [`Diagnostics`] warning collector for this document.
    #[must_use]
    pub fn diagnostics(&self) -> &Diagnostics {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.file().diagnostics(),
            Backend::LockedPdf(_) | Backend::Other(_) => &self.diagnostics,
        }
    }

    /// Drains and returns all warnings collected since the last call.
    #[must_use]
    pub fn take_warnings(&self) -> Vec<String> {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.take_warnings(),
            Backend::LockedPdf(_) => self.diagnostics.take(),
            Backend::Other(doc) => {
                let mut warnings = self.diagnostics.take();
                warnings.extend(doc.take_warnings());
                warnings
            }
        }
    }

    /// Returns the underlying [`PdfDocument`] when this document is an unlocked PDF.
    #[must_use]
    pub const fn as_pdf(&self) -> Option<&PdfDocument> {
        match &self.backend {
            Backend::Pdf(pdf) => Some(&pdf.doc),
            Backend::LockedPdf(_) | Backend::Other(_) => None,
        }
    }

    /// Returns the underlying PDF syntax [`PdfFile`] when this document is an unlocked PDF.
    #[must_use]
    pub const fn pdf_file(&self) -> Option<&PdfFile> {
        match &self.backend {
            Backend::Pdf(pdf) => Some(pdf.doc.file()),
            Backend::LockedPdf(_) | Backend::Other(_) => None,
        }
    }

    /// Replaces the PDF snapshot with `file` (for example after a [`rupdf_pdf::syntax::Edit`],
    /// undo/redo, annotation update, redaction, or signing step), preserving resource caches for
    /// unchanged objects and interactive appearance synthesis.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotPdf`] when called on a non-PDF document.
    pub fn with_pdf_file(&self, file: PdfFile) -> Result<Self, Error> {
        match &self.backend {
            Backend::Pdf(pdf) => Ok(Self {
                backend: Backend::Pdf(Box::new(PdfBackend {
                    doc: pdf.doc.with_file(file),
                    loader_options: pdf.loader_options.clone(),
                    available: pdf.available.clone(),
                })),
                ..self.clone()
            }),
            Backend::LockedPdf(locked) => {
                let doc = build_pdf_document(file, locked.loader_options.clone());
                Ok(Self {
                    backend: Backend::Pdf(Box::new(PdfBackend {
                        doc,
                        loader_options: locked.loader_options.clone(),
                        available: locked.available.clone(),
                    })),
                    ..self.clone()
                })
            }
            Backend::Other(_) => Err(Error::NotPdf),
        }
    }

    /// Serializes this PDF snapshot into bytes using [`WriteOptions`].
    ///
    /// Like [`rupdf_pdf::syntax::write::write`], this does not enforce reader [`Permissions`];
    /// callers should check [`Self::permissions`] when appropriate.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotPdf`] for non-PDF documents, [`Error::PasswordRequired`] for locked
    /// PDFs, or [`Error::Syntax`] if writing fails.
    pub fn save_pdf(&self, options: &WriteOptions) -> Result<Vec<u8>, Error> {
        match &self.backend {
            Backend::Pdf(pdf) => Ok(write_pdf_file(pdf.doc.file(), options)?),
            Backend::LockedPdf(_) => Err(Error::PasswordRequired),
            Backend::Other(_) => Err(Error::NotPdf),
        }
    }

    /// Atomically saves this PDF snapshot to `path` using [`WriteOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotPdf`] for non-PDF documents, [`Error::PasswordRequired`] for locked
    /// PDFs, or [`Error::Syntax`] on write or filesystem errors.
    pub fn save_pdf_to_path(
        &self,
        path: impl AsRef<Path>,
        options: &WriteOptions,
    ) -> Result<(), Error> {
        match &self.backend {
            Backend::Pdf(pdf) => Ok(save_pdf_file(pdf.doc.file(), path, options)?),
            Backend::LockedPdf(_) => Err(Error::PasswordRequired),
            Backend::Other(_) => Err(Error::NotPdf),
        }
    }

    /// Reports which regions of page `index` changed visually since `earlier`.
    ///
    /// For PDF snapshots sharing a common ancestor this inspects modified PDF objects and display
    /// events directly; for non-PDF documents it compares backend identity and layout.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if either document is locked or the page cannot be read.
    pub fn page_change_since(
        &self,
        earlier: &Self,
        index: usize,
        options: &PageOptions,
    ) -> Result<PageChange, Error> {
        match (&earlier.backend, &self.backend) {
            (Backend::Pdf(old), Backend::Pdf(new)) => old
                .doc
                .page_change(&new.doc, index, options)
                .map_err(|err| self.map_page_error(err)),
            (Backend::LockedPdf(_), _) | (_, Backend::LockedPdf(_)) => Err(Error::PasswordRequired),
            (Backend::Other(old), Backend::Other(new))
                if Arc::ptr_eq(old, new) && earlier.layout == self.layout =>
            {
                let _ = self.page_bounds(index)?;
                Ok(PageChange::None)
            }
            _ => {
                let _ = self.page_bounds(index)?;
                Ok(PageChange::Everything)
            }
        }
    }

    pub(crate) fn display_list_for(
        &self,
        index: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, Error> {
        let result = match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.display_list(index, options),
            Backend::LockedPdf(_) => return Err(Error::PasswordRequired),
            Backend::Other(doc) => doc.display_list(index, options),
        };
        result.map_err(|err| self.map_page_error(err))
    }

    pub(crate) fn links_for(&self, index: usize) -> Result<Vec<Link>, Error> {
        let result = match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.links(index),
            Backend::LockedPdf(_) => return Err(Error::PasswordRequired),
            Backend::Other(doc) => doc.links(index),
        };
        result.map_err(|err| self.map_page_error(err))
    }

    pub(crate) fn map_page_error(&self, error: PageError) -> Error {
        match error {
            PageError::NoSuchPage(index) => Error::PageOutOfRange {
                index,
                page_count: self.page_count(),
            },
            other => other.into(),
        }
    }
}

impl PagedDocument for Document {
    fn format(&self) -> DocumentFormat {
        self.format
    }

    fn page_count(&self, cancel: &CancelToken) -> Result<usize, PageError> {
        match &self.backend {
            Backend::Pdf(pdf) => PagedDocument::page_count(&pdf.doc, cancel),
            Backend::LockedPdf(_) => {
                Err(PageError::Document(Box::new(SyntaxError::PasswordRequired)))
            }
            Backend::Other(doc) => doc.page_count(cancel),
        }
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.page_size(page),
            Backend::LockedPdf(_) => {
                Err(PageError::Document(Box::new(SyntaxError::PasswordRequired)))
            }
            Backend::Other(doc) => doc.page_size(page),
        }
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.display_list(page, options),
            Backend::LockedPdf(_) => {
                Err(PageError::Document(Box::new(SyntaxError::PasswordRequired)))
            }
            Backend::Other(doc) => doc.display_list(page, options),
        }
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        match &self.backend {
            Backend::Pdf(pdf) => pdf.doc.links(page),
            Backend::LockedPdf(_) => {
                Err(PageError::Document(Box::new(SyntaxError::PasswordRequired)))
            }
            Backend::Other(doc) => doc.links(page),
        }
    }

    fn outline(&self) -> Vec<OutlineItem> {
        Self::outline(self)
    }

    fn page_label(&self, page: usize) -> Option<String> {
        Self::page_label(self, page)
    }

    fn named_destination(&self, name: &str) -> Option<Destination> {
        Self::named_destination(self, name)
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        Self::metadata(self, key)
    }

    fn with_layout(&self, layout: &Layout) -> Option<Arc<dyn PagedDocument>> {
        Self::with_layout(self, layout).map(|doc| Arc::new(doc) as Arc<dyn PagedDocument>)
    }

    fn take_warnings(&self) -> Vec<String> {
        Self::take_warnings(self)
    }
}
