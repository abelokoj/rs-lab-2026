//! The common interface of all writers.

use std::fmt;
use std::sync::Arc;

use rupdf_core::options::Options;
use rupdf_core::{CancelToken, Diagnostics, Limits, Rect};
use rupdf_display::{Device, DisplayList, DisplayListBuilder, Link};
use rupdf_render::{RenderOptions, SvgGlyphs};

use crate::{OutputError, OutputFormat, Sink, cbz, office, print, raster, svg, text};

/// Writes a document page by page.
///
/// Pages come as finished display lists, or as events for the device that
/// [`begin_page`](Self::begin_page) returns. The file is only complete after
/// [`finish`](Self::finish).
pub trait DocumentWriter: Send {
    /// Starts a page and returns the device that takes its drawing events.
    ///
    /// A page that is still open is ended first.
    ///
    /// # Errors
    ///
    /// Fails if the page before cannot be written.
    fn begin_page(&mut self, bounds: Rect) -> Result<&mut dyn Device, OutputError>;

    /// Ends the page started with [`begin_page`](Self::begin_page). Does nothing without one.
    ///
    /// # Errors
    ///
    /// Fails if the page cannot be written.
    fn end_page(&mut self) -> Result<(), OutputError>;

    /// Writes a whole page together with its links.
    ///
    /// # Errors
    ///
    /// Fails if the page cannot be written.
    fn add_page_with(&mut self, page: &DisplayList, extras: &PageExtras)
    -> Result<(), OutputError>;

    /// Writes a whole page.
    ///
    /// # Errors
    ///
    /// Fails if the page cannot be written.
    fn add_page(&mut self, page: &DisplayList) -> Result<(), OutputError> {
        self.add_page_with(page, &PageExtras::default())
    }

    /// Sets the title and other facts about the document. Formats without a place for them ignore
    /// the call. Call it before the first page, because some formats store them at the start.
    fn set_info(&mut self, _info: &DocumentInfo) {}

    /// Ends the last page and completes the file.
    ///
    /// # Errors
    ///
    /// Fails if the rest of the file cannot be written.
    fn finish(self: Box<Self>) -> Result<(), OutputError>;
}

/// What belongs to a page besides its drawing.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PageExtras {
    /// Links in page space.
    pub links: Vec<Link>,
}

/// Facts about a whole document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DocumentInfo {
    /// Title.
    pub title: Option<String>,
    /// Author.
    pub author: Option<String>,
    /// Subject or description.
    pub subject: Option<String>,
    /// Keywords.
    pub keywords: Option<String>,
    /// Main language as a BCP 47 tag.
    pub language: Option<String>,
    /// Date of the last change in RFC 3339 form, in UTC.
    ///
    /// Writers never look at the clock, because the same input must give the same file.
    pub modified: Option<String>,
}

/// Settings of a writer: the options of its format, and limits and callbacks for all formats.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct WriterOptions {
    /// The named options, such as `resolution=300`; see `docs/design/output-formats.md`.
    pub options: Options,
    /// Memory limits.
    pub limits: Limits,
    /// Stops the work early.
    pub cancel: CancelToken,
    /// Receives warnings about unknown options and about content that a format cannot hold.
    pub diagnostics: Diagnostics,
    /// Draws glyphs that fonts store as SVG documents.
    pub svg_glyphs: Option<Arc<dyn SvgGlyphs>>,
    /// Optional mapping from 0-based source page index to 0-based output page index (`usize::MAX`
    /// marks pages outside the converted subset whose internal links are dropped).
    pub page_map: Option<Arc<[usize]>>,
}

impl WriterOptions {
    /// Reads named options in any syntax of [`rupdf_core::options`].
    ///
    /// # Errors
    ///
    /// Returns [`OutputError::Option`] if the text is malformed.
    pub fn parse(text: &str) -> Result<Self, OutputError> {
        Ok(Options::parse(text)?.into())
    }

    /// Attaches an optional source-to-output 0-based `page_map` for remapping internal links when
    /// converting a subset of pages (`usize::MAX` marks excluded source pages).
    #[must_use]
    pub fn with_page_map(mut self, page_map: Option<&[usize]>) -> Self {
        self.page_map = page_map.map(Arc::from);
        self
    }
}

impl From<Options> for WriterOptions {
    fn from(options: Options) -> Self {
        Self {
            options,
            ..Self::default()
        }
    }
}

/// The settings that all writers share.
#[derive(Debug, Clone)]
pub(crate) struct Context {
    pub(crate) limits: Limits,
    pub(crate) cancel: CancelToken,
    pub(crate) diagnostics: Diagnostics,
    pub(crate) svg_glyphs: Option<Arc<dyn SvgGlyphs>>,
    pub(crate) page_map: Option<Arc<[usize]>>,
}

impl Context {
    /// Returns options for drawing with these limits and callbacks.
    pub(crate) fn render_options(&self) -> RenderOptions {
        let mut options = RenderOptions::default();
        options.limits = self.limits;
        options.cancel = self.cancel.clone();
        options.diagnostics = self.diagnostics.clone();
        options.svg_glyphs.clone_from(&self.svg_glyphs);
        options
    }

    /// Returns the optional source-to-output 0-based page map.
    pub(crate) fn page_map(&self) -> Option<&[usize]> {
        self.page_map.as_deref()
    }
}

/// Maps a 0-based `source_page` through an optional `page_map`, returning `None` when the target
/// page lies outside the converted subset (`usize::MAX` or out of bounds).
pub(crate) fn remap_page(page_map: Option<&[usize]>, source_page: usize) -> Option<usize> {
    match page_map {
        None => Some(source_page),
        Some(map) => map
            .get(source_page)
            .copied()
            .filter(|&out_page| out_page != usize::MAX),
    }
}

/// What a format has to do; [`Pages`] adds the rest.
pub(crate) trait PageWriter: Send {
    fn set_info(&mut self, _info: &DocumentInfo) {}
    fn page(&mut self, page: &DisplayList, extras: &PageExtras) -> Result<(), OutputError>;
    fn finish(self: Box<Self>) -> Result<(), OutputError>;
}

/// Starts a writer for one of the formats a module is responsible for.
type Start =
    fn(OutputFormat, &mut Options, Context, Sink) -> Result<Box<dyn PageWriter>, OutputError>;

/// Records pages that arrive as events.
struct Pages {
    writer: Box<dyn PageWriter>,
    open: Option<DisplayListBuilder>,
    cancel: CancelToken,
}

impl fmt::Debug for Pages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pages").finish_non_exhaustive()
    }
}

impl DocumentWriter for Pages {
    fn begin_page(&mut self, bounds: Rect) -> Result<&mut dyn Device, OutputError> {
        self.end_page()?;
        Ok(self.open.insert(DisplayList::builder(bounds)))
    }

    fn end_page(&mut self) -> Result<(), OutputError> {
        match self.open.take() {
            Some(page) => {
                self.cancel.check()?;
                self.writer.page(&page.finish(), &PageExtras::default())
            }
            None => Ok(()),
        }
    }

    fn add_page_with(
        &mut self,
        page: &DisplayList,
        extras: &PageExtras,
    ) -> Result<(), OutputError> {
        self.end_page()?;
        self.cancel.check()?;
        self.writer.page(page, extras)
    }

    fn set_info(&mut self, info: &DocumentInfo) {
        self.writer.set_info(info);
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        self.end_page()?;
        self.writer.finish()
    }
}

/// Starts a document in the given format.
///
/// Unknown options are reported to [`WriterOptions::diagnostics`].
///
/// # Errors
///
/// Fails if an option has a wrong value, if the output cannot be created, or if another crate
/// writes the format, as with PDF.
pub fn create_writer(
    format: OutputFormat,
    options: WriterOptions,
    sink: Sink,
) -> Result<Box<dyn DocumentWriter>, OutputError> {
    let WriterOptions {
        mut options,
        limits,
        cancel,
        diagnostics,
        svg_glyphs,
        page_map,
    } = options;
    let context = Context {
        limits,
        cancel: cancel.clone(),
        diagnostics: diagnostics.clone(),
        svg_glyphs,
        page_map,
    };
    let start: Start = match format {
        OutputFormat::Pdf => {
            return Err(OutputError::Unsupported(
                "PDF output, which rupdf-pdf writes",
            ));
        }
        OutputFormat::Png
        | OutputFormat::Jpeg
        | OutputFormat::Jpeg2000
        | OutputFormat::Tiff
        | OutputFormat::Psd
        | OutputFormat::Pnm
        | OutputFormat::Pgm
        | OutputFormat::Ppm
        | OutputFormat::Pam
        | OutputFormat::Pbm
        | OutputFormat::Pkm => raster::writer,
        OutputFormat::Pwg
        | OutputFormat::Urf
        | OutputFormat::Pcl
        | OutputFormat::Pclm
        | OutputFormat::PostScript => print::writer,
        OutputFormat::Cbz => cbz::writer,
        OutputFormat::Svg => svg::writer,
        OutputFormat::Text
        | OutputFormat::FlatText
        | OutputFormat::Html
        | OutputFormat::Xhtml
        | OutputFormat::StextXml
        | OutputFormat::StextJson
        | OutputFormat::Markdown
        | OutputFormat::Csv
        | OutputFormat::Trace => text::writer,
        OutputFormat::Docx
        | OutputFormat::Odt
        | OutputFormat::Xlsx
        | OutputFormat::Ods
        | OutputFormat::Pptx
        | OutputFormat::Epub => office::writer,
    };
    let writer = start(format, &mut options, context, sink)?;
    for warning in options.finish() {
        diagnostics.warn(warning);
    }
    Ok(Box::new(Pages {
        writer,
        open: None,
        cancel,
    }))
}
