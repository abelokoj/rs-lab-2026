//! What every paged document offers, whatever its format.

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use rupdf_core::{CancelToken, Cancelled, DocumentFormat, Matrix, Quad};

use crate::DisplayList;

/// An open document with numbered pages.
///
/// Page numbers start at 0. Documents never change; operations that change one, such as a new
/// layout, return another document.
pub trait PagedDocument: Send + Sync {
    /// Returns the file format.
    fn format(&self) -> DocumentFormat;

    /// Returns the number of pages. Reflowable documents lay out their content first.
    ///
    /// # Errors
    ///
    /// Returns [`PageError`] when the pages cannot be counted.
    fn page_count(&self, cancel: &CancelToken) -> Result<usize, PageError>;

    /// Returns the size of a page in points.
    ///
    /// # Errors
    ///
    /// Returns [`PageError`] when there is no such page.
    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError>;

    /// Returns the drawing events of a page, whose bounds start at (0, 0).
    ///
    /// # Errors
    ///
    /// Returns [`PageError`] when nothing of the page can be drawn. Lesser damage gives a warning.
    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError>;

    /// Returns the links of a page in reading order.
    ///
    /// # Errors
    ///
    /// Returns [`PageError`] when there is no such page.
    fn links(&self, page: usize) -> Result<Vec<Link>, PageError>;

    /// Returns the table of contents.
    fn outline(&self) -> Vec<OutlineItem> {
        Vec::new()
    }

    /// Returns the label shown for a page, such as `iv`, if it differs from its number.
    fn page_label(&self, _page: usize) -> Option<String> {
        None
    }

    /// Finds a named place in the document.
    fn named_destination(&self, _name: &str) -> Option<Destination> {
        None
    }

    /// Returns a piece of metadata.
    fn metadata(&self, _key: MetadataKey) -> Option<String> {
        None
    }

    /// Returns a copy laid out for another page size, or `None` for fixed pages.
    fn with_layout(&self, _layout: &Layout) -> Option<Arc<dyn PagedDocument>> {
        None
    }

    /// Returns the warnings collected since the last call.
    fn take_warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Settings for [`PagedDocument::display_list`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PageOptions {
    /// What the page is drawn for, which decides about layers and annotations.
    pub usage: Usage,
    /// Which parts of the page to draw.
    pub parts: PageParts,
    /// Stops the work early.
    pub cancel: CancelToken,
}

/// What a page is drawn for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Usage {
    /// Reading on a screen.
    #[default]
    View,
    /// Printing on paper.
    Print,
    /// Converting to another format.
    Export,
}

/// Which parts of a page are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PageParts {
    /// Contents, annotations, and form fields.
    #[default]
    All,
    /// Only the page contents.
    Contents,
    /// Only annotations and form fields.
    Annotations,
}

/// Page size and text size for reflowable documents.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// Page width in points.
    pub width: f32,
    /// Page height in points; 0 gives one endless page per chapter.
    pub height: f32,
    /// Default text size in points.
    pub font_size: f32,
    /// CSS rules applied after those of the document.
    pub user_css: String,
    /// Whether the style sheets of the document are used.
    pub document_css: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            width: 420.0,
            height: 595.0,
            font_size: 12.0,
            user_css: String::new(),
            document_css: true,
        }
    }
}

/// An area of a page that leads somewhere.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    /// Areas that react to a click, in page space.
    pub areas: Vec<Quad>,
    /// Where the link leads.
    pub target: LinkTarget,
    /// Describes the link to readers who cannot see it.
    pub description: Option<String>,
}

/// Where a link or outline item leads.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum LinkTarget {
    /// A place in this document.
    Internal(Destination),
    /// A web address or other URI.
    Uri(String),
    /// A place in another file.
    File {
        /// Path as written in the document. Never open it without asking the reader.
        path: String,
        /// Place in the other file, if given.
        destination: Option<Box<Self>>,
    },
    /// A file attached to this document.
    Attachment {
        /// Name of the attached file.
        name: String,
        /// Place in the attached file, if given.
        destination: Option<Box<Self>>,
    },
    /// A named place that the target file must look up.
    Named(String),
    /// A viewer command such as `NextPage`.
    Command(String),
    /// A program to start. Never do so without asking the reader.
    Launch(String),
    /// A script to run; its source text.
    Script(String),
}

/// A place in a document.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Destination {
    /// Page number, starting at 0.
    pub page: usize,
    /// How the page is shown.
    pub view: DestinationView,
}

/// How a [`Destination`] shows its page. Lengths are in page space.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum DestinationView {
    /// Shows a point at the top left. Missing values stay as they are.
    Position {
        /// Horizontal position.
        x: Option<f32>,
        /// Vertical position.
        y: Option<f32>,
        /// Magnification, where 1 is full size.
        zoom: Option<f32>,
    },
    /// Fits the whole page.
    Fit,
    /// Fits the page width, with this vertical position at the top.
    FitWidth(Option<f32>),
    /// Fits the page height, with this horizontal position at the left.
    FitHeight(Option<f32>),
    /// Fits a rectangle.
    FitArea(rupdf_core::Rect),
}

/// One entry of a table of contents.
#[derive(Debug, Clone, PartialEq)]
pub struct OutlineItem {
    /// Text shown to the reader.
    pub title: String,
    /// Where the entry leads.
    pub target: Option<LinkTarget>,
    /// Whether the children are shown at first.
    pub open: bool,
    /// Whether the title is bold.
    pub bold: bool,
    /// Whether the title is italic.
    pub italic: bool,
    /// Text color as red, green, and blue from 0 to 1.
    pub color: Option<[f32; 3]>,
    /// Entries below this one.
    pub children: Vec<Self>,
}

/// Metadata found in most formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MetadataKey {
    /// Format name and version, such as `PDF 1.7`.
    Format,
    /// How the document is encrypted.
    Encryption,
    /// Title.
    Title,
    /// Author.
    Author,
    /// Subject or description.
    Subject,
    /// Keywords.
    Keywords,
    /// Program that made the original document.
    Creator,
    /// Program that made this file.
    Producer,
    /// Creation date in RFC 3339 form.
    CreationDate,
    /// Date of the last change in RFC 3339 form.
    ModificationDate,
    /// Main language as a BCP 47 tag.
    Language,
}

/// Why a page could not be produced.
#[derive(Debug)]
#[non_exhaustive]
pub enum PageError {
    /// There is no page with this number.
    NoSuchPage(usize),
    /// The caller cancelled the work.
    Cancelled,
    /// A size limit was reached.
    LimitExceeded(&'static str),
    /// More of the file is needed; these are the first missing bytes.
    MissingData(std::ops::Range<u64>),
    /// The document is too damaged, or something in it is unsupported.
    Document(Box<dyn Error + Send + Sync>),
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuchPage(page) => write!(f, "there is no page with index {page}"),
            Self::Cancelled => f.write_str("page loading was cancelled"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::MissingData(range) => {
                write!(f, "bytes {} to {} are missing", range.start, range.end)
            }
            Self::Document(error) => write!(f, "cannot read document: {error}"),
        }
    }
}

impl Error for PageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Document(error) => Some(&**error),
            _ => None,
        }
    }
}

impl From<Cancelled> for PageError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl Destination {
    /// Returns the top of a page at the current magnification.
    #[must_use]
    pub const fn page_top(page: usize) -> Self {
        Self {
            page,
            view: DestinationView::Position {
                x: None,
                y: Some(0.0),
                zoom: None,
            },
        }
    }
}

impl Link {
    /// Returns this link with its areas moved by `matrix`.
    #[must_use]
    pub fn transformed(mut self, matrix: Matrix) -> Self {
        for area in &mut self.areas {
            *area = matrix.transform_quad(*area);
        }
        self
    }
}
