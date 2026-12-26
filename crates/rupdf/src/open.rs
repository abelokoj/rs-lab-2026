//! Opening documents of every supported format with cross-crate hooks wired automatically.

use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use rupdf_core::archive::{Archive, FolderArchive};
use rupdf_core::{CancelToken, Diagnostics, DocumentFormat, Limits};
use rupdf_display::{Layout, PagedDocument};
use rupdf_font::FontLibrary;
use rupdf_font::cmap::{BundledCMaps, CMapSource};
use rupdf_pdf::PdfDocument;
use rupdf_pdf::interactive::InteractiveAppearances;
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::{Available, File as PdfFile, OpenOptions as PdfOpenOptions, SyntaxError};
use rupdf_reflow::books::text::LineMode;
use rupdf_reflow::fixed::svg::Rasterizer;
use rupdf_reflow::fixed::{comics, djvu, gunzip, images, is_gzip, ofd, svg, xps};
use rupdf_reflow::{OfficeOptions, OpenOptions as ReflowOpenOptions, books, html};
use rupdf_render::SvgGlyphs;

use crate::document::{Backend, Document, LockedPdf, PdfBackend};
use crate::error::Error;
use crate::hooks::{SvgFilterRasterizer, SvgGlyphRenderer};

/// Maximum nested gzip layers unwrapped transparently.
const MAX_GZIP_WRAPPERS: usize = 4;

/// Maximum length scanned for the RFC 1952 `FNAME` field in a gzip header.
const MAX_GZIP_NAME_BYTES: usize = 4096;

/// Settings controlling how a [`Document`] is opened and configured.
///
/// Start from [`OpenOptions::default`] and override only the fields you need. Passwords are
/// redacted in [`fmt::Debug`] output.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct OpenOptions {
    /// Optional password for encrypted PDF files.
    ///
    /// When `None`, opening an encrypted PDF that requires a password still returns a locked
    /// [`Document`] (`needs_password() == true`) so callers can prompt and call
    /// [`Document::authenticate`]. When `Some`, opening fails immediately with
    /// [`Error::WrongPassword`] if the password does not unlock the file.
    pub password: Option<String>,
    /// Memory, stream, bitmap, cache, and nesting limits.
    pub limits: Limits,
    /// Cooperative cancellation token for opening and default document operations.
    pub cancel: CancelToken,
    /// Shared warning collector.
    pub diagnostics: Diagnostics,
    /// Initial page size, font size, and CSS configuration for reflowable formats.
    pub layout: Layout,
    /// Line-break handling when opening plain-text documents.
    pub text_line_mode: LineMode,
    /// Slide notes, tracked changes, comments, and hidden-content policy for Office documents.
    pub office: OfficeOptions,
    /// Font library used for fallback and substitution; `None` shares the lazily initialized
    /// bundled and system font library.
    pub fonts: Option<Arc<FontLibrary>>,
    /// Predefined `CMap` provider for PDF CJK encodings; `None` uses [`BundledCMaps`].
    pub cmaps: Option<Arc<dyn CMapSource + Send + Sync>>,
    /// External resource archive for formats without a container of their own (such as standalone
    /// HTML or SVG files referencing sibling assets).
    ///
    /// When opening from a filesystem path with [`Document::open`] or [`Document::open_with`] and
    /// `resources` is `None`, the file's parent directory is attached automatically as a read-only
    /// [`FolderArchive`]. Nothing is ever loaded from the network.
    pub resources: Option<Arc<dyn Archive>>,
    /// Byte ranges available so far for progressive loading of linearized PDFs.
    pub available: Option<Available>,
    /// Custom `OpenType` SVG glyph renderer; `None` wires [`SvgGlyphRenderer`].
    pub svg_glyphs: Option<Arc<dyn SvgGlyphs>>,
    /// Custom SVG filter rasterizer; `None` wires a `rupdf-render`-backed rasterizer.
    pub rasterizer: Option<Arc<dyn Rasterizer>>,
}

impl OpenOptions {
    /// Creates default open options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the password used to unlock an encrypted PDF.
    #[must_use]
    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    /// Sets resource limits for the document.
    #[must_use]
    pub const fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the initial layout for reflowable formats.
    #[must_use]
    pub fn with_layout(mut self, layout: Layout) -> Self {
        self.layout = layout;
        self
    }

    /// Sets line-break handling for plain-text documents.
    #[must_use]
    pub const fn with_text_line_mode(mut self, mode: LineMode) -> Self {
        self.text_line_mode = mode;
        self
    }

    /// Sets Office document conversion options (notes, tracked changes, comments, hidden content).
    #[must_use]
    pub const fn with_office(mut self, office: OfficeOptions) -> Self {
        self.office = office;
        self
    }

    /// Sets the cooperative cancellation token.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Sets the font library used for fallback and substitution.
    #[must_use]
    pub fn with_fonts(mut self, fonts: Arc<FontLibrary>) -> Self {
        self.fonts = Some(fonts);
        self
    }

    /// Sets the archive used to resolve sibling resources for standalone HTML/SVG files.
    #[must_use]
    pub fn with_resources(mut self, resources: Arc<dyn Archive>) -> Self {
        self.resources = Some(resources);
        self
    }

    /// Resolves the [`LoaderOptions`] used for PDF resources and interactive appearances.
    pub(crate) fn pdf_loader_options(&self) -> LoaderOptions {
        let mut options = LoaderOptions::default();
        options.fonts = self.fonts.clone().unwrap_or_else(default_fonts);
        options.cmaps = self.cmaps.clone().unwrap_or_else(default_cmaps);
        options
    }

    /// Resolves the SVG glyph renderer hook.
    pub(crate) fn resolved_svg_glyphs(&self) -> Arc<dyn SvgGlyphs> {
        self.svg_glyphs
            .clone()
            .unwrap_or_else(|| Arc::new(SvgGlyphRenderer::new(self.limits)))
    }

    /// Resolves the [`ReflowOpenOptions`] with the `rupdf-render`-backed SVG filter rasterizer.
    pub(crate) fn reflow_options(&self, svg_glyphs: &Arc<dyn SvgGlyphs>) -> ReflowOpenOptions {
        let fonts = self.fonts.clone().unwrap_or_else(default_fonts);
        let rasterizer = self.rasterizer.clone().unwrap_or_else(|| {
            Arc::new(SvgFilterRasterizer::new(
                self.limits,
                self.diagnostics.clone(),
                Arc::clone(svg_glyphs),
            ))
        });
        let mut options = ReflowOpenOptions::default();
        options.limits = self.limits;
        options.fonts = fonts;
        options.resources = self.resources.clone();
        options.layout = self.layout.clone();
        options.text_line_mode = self.text_line_mode;
        options.office = self.office;
        options.diagnostics = self.diagnostics.clone();
        options.rasterizer = Some(rasterizer);
        options
    }

    /// Builds [`PdfOpenOptions`] with an optional password override.
    pub(crate) fn pdf_open_options(&self, password: Option<String>) -> PdfOpenOptions {
        PdfOpenOptions {
            password,
            limits: self.limits,
            cancel: self.cancel.clone(),
            available: self.available.clone(),
        }
    }
}

impl fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenOptions")
            .field("has_password", &self.password.is_some())
            .field("limits", &self.limits)
            .field("layout", &self.layout)
            .field("text_line_mode", &self.text_line_mode)
            .field("office", &self.office)
            .field("has_fonts", &self.fonts.is_some())
            .field("has_cmaps", &self.cmaps.is_some())
            .field("has_resources", &self.resources.is_some())
            .field("available", &self.available)
            .field("has_svg_glyphs", &self.svg_glyphs.is_some())
            .field("has_rasterizer", &self.rasterizer.is_some())
            .finish_non_exhaustive()
    }
}

/// Shared default [`FontLibrary`] combining bundled standard fonts with system fallback fonts.
fn default_fonts() -> Arc<FontLibrary> {
    static FONTS: LazyLock<Arc<FontLibrary>> =
        LazyLock::new(|| Arc::new(FontLibrary::bundled().with_system_fonts()));
    Arc::clone(&FONTS)
}

/// Shared default predefined [`CMapSource`].
fn default_cmaps() -> Arc<dyn CMapSource + Send + Sync> {
    static CMAPS: LazyLock<Arc<dyn CMapSource + Send + Sync>> =
        LazyLock::new(|| Arc::new(BundledCMaps));
    Arc::clone(&CMAPS)
}

/// Builds a [`PdfDocument`] with [`InteractiveAppearances`] wired automatically.
pub(crate) fn build_pdf_document(file: PdfFile, loader_options: LoaderOptions) -> PdfDocument {
    let appearances = Arc::new(InteractiveAppearances::new(loader_options.clone()));
    PdfDocument::new(file, loader_options).with_appearance_builder(appearances)
}

/// Opens a document from a filesystem path.
pub(crate) fn open_path(path: &Path, options: &OpenOptions) -> Result<Document, Error> {
    options.cancel.check()?;
    let bytes: Arc<[u8]> = fs::read(path)?.into();
    let hint = path
        .file_name()
        .and_then(|name| name.to_str())
        .or_else(|| path.extension().and_then(|ext| ext.to_str()));

    if options.resources.is_some() {
        return open_bytes(bytes, hint, options);
    }
    let mut with_folder = options.clone();
    let folder = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Some(parent),
        Some(_) => Some(Path::new(".")),
        None => None,
    };
    if let Some(dir) = folder
        && let Ok(archive) = FolderArchive::open(dir)
    {
        with_folder.resources = Some(Arc::new(archive));
    }
    open_bytes(bytes, hint, &with_folder)
}

/// Detects format from `bytes` and `hint` and opens the document.
pub(crate) fn open_bytes(
    bytes: Arc<[u8]>,
    hint: Option<&str>,
    options: &OpenOptions,
) -> Result<Document, Error> {
    options.cancel.check()?;
    let format = DocumentFormat::detect(&bytes, hint).ok_or(Error::UnrecognizedFormat)?;
    if format == DocumentFormat::Gzip {
        let (inner_format, unpacked) = unpack_gzip(bytes, hint, options)?;
        return open_bytes_as(unpacked, inner_format, options);
    }
    open_bytes_as(bytes, format, options)
}

/// Opens `bytes` as the explicitly supplied [`DocumentFormat`].
pub(crate) fn open_bytes_as(
    bytes: Arc<[u8]>,
    format: DocumentFormat,
    options: &OpenOptions,
) -> Result<Document, Error> {
    options.cancel.check()?;
    let svg_glyphs = options.resolved_svg_glyphs();
    match format {
        DocumentFormat::Gzip => {
            let (inner_format, unpacked) = unpack_gzip(bytes, None, options)?;
            open_bytes_as(unpacked, inner_format, options)
        }
        DocumentFormat::Pdf => open_pdf(bytes, options, svg_glyphs),
        DocumentFormat::Xps => {
            let doc = xps::open(bytes, &options.reflow_options(&svg_glyphs))?;
            Ok(Document::from_backend(
                DocumentFormat::Xps,
                Backend::Other(doc),
                options,
                svg_glyphs,
            ))
        }
        DocumentFormat::DjVu => {
            let doc = djvu::open(bytes, &options.reflow_options(&svg_glyphs))?;
            Ok(Document::from_backend(
                DocumentFormat::DjVu,
                Backend::Other(doc),
                options,
                svg_glyphs,
            ))
        }
        DocumentFormat::Ofd => {
            let doc = ofd::open(bytes, &options.reflow_options(&svg_glyphs))?;
            Ok(Document::from_backend(
                DocumentFormat::Ofd,
                Backend::Other(doc),
                options,
                svg_glyphs,
            ))
        }
        DocumentFormat::Svg => {
            let doc = svg::open(bytes, &options.reflow_options(&svg_glyphs))?;
            Ok(Document::from_backend(
                DocumentFormat::Svg,
                Backend::Other(doc),
                options,
                svg_glyphs,
            ))
        }
        DocumentFormat::Cbz => {
            let doc = comics::open(bytes, &options.reflow_options(&svg_glyphs))?;
            Ok(Document::from_backend(
                DocumentFormat::Cbz,
                Backend::Other(doc),
                options,
                svg_glyphs,
            ))
        }
        DocumentFormat::Image => {
            let doc = images::open(bytes, &options.reflow_options(&svg_glyphs))?;
            Ok(Document::from_backend(
                DocumentFormat::Image,
                Backend::Other(doc),
                options,
                svg_glyphs,
            ))
        }
        DocumentFormat::Html | DocumentFormat::Xhtml => {
            let doc = html::open(bytes, &options.reflow_options(&svg_glyphs))?;
            Ok(Document::from_backend(
                format,
                Backend::Other(doc),
                options,
                svg_glyphs,
            ))
        }
        DocumentFormat::Epub
        | DocumentFormat::Mobi
        | DocumentFormat::Fb2
        | DocumentFormat::Markdown
        | DocumentFormat::Text
        | DocumentFormat::Docx
        | DocumentFormat::Xlsx
        | DocumentFormat::Pptx
        | DocumentFormat::Odt
        | DocumentFormat::Ods
        | DocumentFormat::Odp
        | DocumentFormat::Hwpx
        | DocumentFormat::Chm
        | DocumentFormat::Rtf
        | DocumentFormat::Eml
        | DocumentFormat::Doc
        | DocumentFormat::Xls
        | DocumentFormat::Ppt => {
            let doc: Arc<dyn PagedDocument> =
                books::open_as(format, bytes, &options.reflow_options(&svg_glyphs))?;
            Ok(Document::from_backend(
                format,
                Backend::Other(doc),
                options,
                svg_glyphs,
            ))
        }
        _ => Err(Error::UnrecognizedFormat),
    }
}

fn open_pdf(
    bytes: Arc<[u8]>,
    options: &OpenOptions,
    svg_glyphs: Arc<dyn SvgGlyphs>,
) -> Result<Document, Error> {
    let loader_options = options.pdf_loader_options();
    let pdf_opts = options.pdf_open_options(options.password.clone());
    match PdfFile::open(Arc::clone(&bytes), &pdf_opts) {
        Ok(file) => {
            for warning in options.diagnostics.take() {
                file.diagnostics().warn(warning);
            }
            let pdf = build_pdf_document(file, loader_options.clone());
            Ok(Document::from_backend(
                DocumentFormat::Pdf,
                Backend::Pdf(Box::new(PdfBackend {
                    doc: pdf,
                    loader_options,
                    available: options.available.clone(),
                })),
                options,
                svg_glyphs,
            ))
        }
        Err(SyntaxError::PasswordRequired) if options.password.is_none() => {
            let locked = Arc::new(LockedPdf {
                bytes,
                limits: options.limits,
                cancel: options.cancel.clone(),
                available: options.available.clone(),
                loader_options,
            });
            Ok(Document::from_backend(
                DocumentFormat::Pdf,
                Backend::LockedPdf(locked),
                options,
                svg_glyphs,
            ))
        }
        Err(err) => Err(err.into()),
    }
}

/// Transparently unpacks up to [`MAX_GZIP_WRAPPERS`] gzip layers and detects the inner format.
fn unpack_gzip(
    mut data: Arc<[u8]>,
    outer_hint: Option<&str>,
    options: &OpenOptions,
) -> Result<(DocumentFormat, Arc<[u8]>), Error> {
    let mut stored_name = None;
    for _ in 0..MAX_GZIP_WRAPPERS {
        options.cancel.check()?;
        if !is_gzip(&data) {
            break;
        }
        stored_name = gzip_stored_name(&data).or(stored_name);
        data = gunzip(&data, options.limits.max_decoded_stream)?.into();
    }
    if is_gzip(&data) {
        return Err(Error::LimitExceeded("nested gzip wrappers"));
    }
    let derived_hint = stored_name
        .as_deref()
        .map(strip_gzip_suffix)
        .or_else(|| outer_hint.map(strip_gzip_suffix));
    let format =
        DocumentFormat::detect(&data, derived_hint.as_deref()).ok_or(Error::UnrecognizedFormat)?;
    if format == DocumentFormat::Gzip {
        return Err(Error::LimitExceeded("nested gzip wrappers"));
    }
    Ok((format, data))
}

/// Reads the optional RFC 1952 `FNAME` field from a gzip header.
fn gzip_stored_name(data: &[u8]) -> Option<String> {
    const HAS_EXTRA: u8 = 4;
    const HAS_NAME: u8 = 8;
    let flags = *data.get(3)?;
    if flags & HAS_NAME == 0 {
        return None;
    }
    let mut rest = data.get(10..)?;
    if flags & HAS_EXTRA != 0 {
        let len = u16::from_le_bytes([*rest.first()?, *rest.get(1)?]);
        rest = rest.get(2 + usize::from(len)..)?;
    }
    let end = rest
        .iter()
        .take(MAX_GZIP_NAME_BYTES)
        .position(|&byte| byte == 0)?;
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

/// Strips outer gzip extensions (`.gz`, `.gzip`, `.svgz`, `.tgz`) from a filename or hint.
fn strip_gzip_suffix(hint: &str) -> String {
    let trimmed = hint.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".svgz") || lower == "svgz" {
        "svg".to_owned()
    } else if lower.ends_with(".tgz") || lower == "tgz" {
        "tar".to_owned()
    } else if lower.ends_with(".gzip") {
        trimmed[..trimmed.len() - 5].to_owned()
    } else if lower.ends_with(".gz") {
        trimmed[..trimmed.len() - 3].to_owned()
    } else {
        trimmed.to_owned()
    }
}
