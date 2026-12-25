//! Scalable Vector Graphics: SVG 1.1 and the commonly used parts of SVG 2.
//!
//! [`open`] shows a file as a document with one page. [`render`] draws an image that is part of
//! something else. [`GlyphPainter`] draws the glyphs of fonts with an `SVG ` table.
//!
//! Scripts, animations, and `foreignObject` are left out. Nothing is loaded from the network.

mod cascade;
mod drawing;
mod filter;
mod glyphs;
mod paint;
mod shapes;
mod style;
#[cfg(test)]
mod tests;
mod text;

use std::fmt;
use std::sync::Arc;

use rupdf_core::archive::Archive;
use rupdf_core::xml::{Document, Node};
use rupdf_core::{CancelToken, Diagnostics, DocumentFormat, Limits, Matrix};
use rupdf_display::{
    Destination, DisplayList, Link, LinkTarget, MetadataKey, PageError, PageOptions, PagedDocument,
};
use rupdf_font::FontLibrary;

use self::style::Length;
use crate::{OpenOptions, ReflowError};

pub use self::glyphs::GlyphPainter;

/// Points in one CSS pixel.
const PIXEL: f32 = 0.75;
/// Size in pixels of a drawing that states none, as in web browsers.
const DEFAULT_SIZE: (f32, f32) = (300.0, 150.0);
/// Longest side of a drawing in pixels; larger ones are mistakes.
const MAX_SIDE: f32 = 1e6;

/// Turns drawing events into pixels, for filters that need them.
pub trait Rasterizer: Send + Sync {
    /// Draws a list on a transparent background.
    ///
    /// `transform` maps the coordinates of the list to pixels. The result has `size.0 * size.1`
    /// pixels of four bytes each, from top to bottom: red, green, and blue in sRGB, multiplied by
    /// the opacity that follows them. `None` means that the list cannot be drawn.
    fn rasterize(
        &self,
        list: &DisplayList,
        transform: Matrix,
        size: (u32, u32),
        cancel: &CancelToken,
    ) -> Option<Vec<u8>>;
}

/// How [`render`] draws.
#[derive(Clone)]
#[non_exhaustive]
pub struct SvgOptions {
    /// Width and height in points; `None` for the size that the drawing asks for.
    pub size: Option<(f32, f32)>,
    /// Applied to the finished drawing, whose top left corner is the origin.
    pub transform: Matrix,
    /// Draws only the element with this id, without the clip of the drawing.
    pub element: Option<String>,
    /// Path of the drawing, from which references to images start.
    pub base: String,
    /// Files that the drawing may refer to; without it, such references are left out.
    pub resources: Option<Arc<dyn Archive>>,
    /// Fonts for text.
    pub fonts: Arc<FontLibrary>,
    /// The sRGB value of `currentColor`, unless the drawing sets a color.
    pub color: [f32; 3],
    /// Limits on memory and nesting.
    pub limits: Limits,
    /// Collects warnings about damaged or unsupported content.
    pub diagnostics: Diagnostics,
    /// Stops the work early; the drawing is then incomplete.
    pub cancel: CancelToken,
    /// Draws the inputs of filters that compute with pixels, such as blurs.
    pub rasterizer: Option<Arc<dyn Rasterizer>>,
}

impl Default for SvgOptions {
    fn default() -> Self {
        Self::from(&OpenOptions::default())
    }
}

impl From<&OpenOptions> for SvgOptions {
    fn from(options: &OpenOptions) -> Self {
        Self {
            size: None,
            transform: Matrix::IDENTITY,
            element: None,
            base: String::new(),
            resources: options.resources.clone(),
            fonts: Arc::clone(&options.fonts),
            color: [0.0; 3],
            limits: options.limits,
            diagnostics: options.diagnostics.clone(),
            cancel: CancelToken::new(),
            rasterizer: options.rasterizer.clone(),
        }
    }
}

impl fmt::Debug for SvgOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SvgOptions")
            .field("size", &self.size)
            .field("transform", &self.transform)
            .field("element", &self.element)
            .field("base", &self.base)
            .field("has_resources", &self.resources.is_some())
            .field("has_rasterizer", &self.rasterizer.is_some())
            .finish_non_exhaustive()
    }
}

/// The size that a drawing asks for, in points.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NaturalSize {
    /// The width, unless it is missing or a percentage.
    pub width: Option<f32>,
    /// The height, unless it is missing or a percentage.
    pub height: Option<f32>,
    /// Width divided by height, from the two sides or else from the `viewBox`.
    pub ratio: Option<f32>,
}

/// Returns the size that a drawing asks for, without drawing it.
#[must_use]
pub fn natural_size(document: &Document) -> NaturalSize {
    let Some(root) = root(document) else {
        return NaturalSize::default();
    };
    let side = |name| match Length::parse(root.attr(name)?, style::FONT_SIZE)? {
        Length::Px(side) if side > 0.0 && side <= MAX_SIDE => Some(side * PIXEL),
        _ => None,
    };
    let (width, height) = (side("width"), side("height"));
    let ratio = match (width, height) {
        (Some(width), Some(height)) => Some(width / height),
        _ => shapes::view_box(root).map(|area| area.width() / area.height()),
    };
    NaturalSize {
        width,
        height,
        ratio,
    }
}

/// Finds the outermost `svg` element.
fn root(document: &Document) -> Option<Node<'_>> {
    let root = document.root()?;
    if root.matches("svg") {
        Some(root)
    } else {
        root.find("svg")
    }
}

/// Returns the size in pixels at which a drawing is shown.
fn pixel_size(document: &Document, options: &SvgOptions) -> (f32, f32) {
    let natural = natural_size(document);
    let points = options.size.or(match natural {
        NaturalSize {
            width: Some(width),
            height: Some(height),
            ..
        } => Some((width, height)),
        NaturalSize {
            width: Some(width),
            ratio: Some(ratio),
            ..
        } => Some((width, width / ratio)),
        NaturalSize {
            height: Some(height),
            ratio: Some(ratio),
            ..
        } => Some((height * ratio, height)),
        _ => None,
    });
    let (width, height) = points
        .map(|(width, height)| (width / PIXEL, height / PIXEL))
        .or_else(|| {
            let area = shapes::view_box(root(document)?)?;
            Some((area.width(), area.height()))
        })
        .unwrap_or((
            natural.width.map_or(DEFAULT_SIZE.0, |side| side / PIXEL),
            natural.height.map_or(DEFAULT_SIZE.1, |side| side / PIXEL),
        ));
    let side = |side: f32| {
        if side > 0.0 {
            side.min(MAX_SIDE)
        } else {
            // Also for values that are not numbers.
            1.0
        }
    };
    (side(width), side(height))
}

/// Draws an SVG document.
///
/// The bounds of the result are the area of the drawing after [`SvgOptions::transform`]. Without
/// that, the top left corner is the origin and lengths are in points. Mistakes in the drawing are
/// reported to [`SvgOptions::diagnostics`], and what can be drawn is drawn.
///
/// # Examples
///
/// ```
/// use rupdf_core::xml::Document;
/// use rupdf_reflow::fixed::svg::{SvgOptions, render};
///
/// let drawing = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'>
///     <circle cx='10' cy='10' r='5'/></svg>";
/// let list = render(&Document::parse_lenient(drawing), &SvgOptions::default());
/// assert_eq!(list.bounds().width(), 30.0);
/// ```
#[must_use]
pub fn render(document: &Document, options: &SvgOptions) -> DisplayList {
    drawing::draw(document, options, pixel_size(document, options)).list
}

/// Opens an SVG file, which may be compressed with gzip, as a document with one page.
///
/// A drawing without a size gets that of its `viewBox`, or else that of its contents.
///
/// # Errors
///
/// Fails if the file has no `svg` element or is larger than the limits allow.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let document = parse(&data, options.limits.max_decoded_stream)?;
    let root = root(&document).ok_or(ReflowError::Corrupt("no svg element"))?;
    for warning in document.warnings() {
        options.diagnostics.warn(warning.as_str());
    }
    let mut svg = SvgOptions::from(options);
    let natural = natural_size(&document);
    let has_size =
        natural.width.is_some() || natural.height.is_some() || shapes::view_box(root).is_some();
    let mut size = pixel_size(&document, &svg);
    if !has_size {
        size = drawing::extent(&document, &svg, size).unwrap_or(size);
    }
    svg.size = Some((size.0 * PIXEL, size.1 * PIXEL));
    Ok(Arc::new(SvgDocument {
        document,
        options: svg,
    }))
}

/// Reads the markup of a drawing.
fn parse(data: &[u8], limit: usize) -> Result<Document, ReflowError> {
    if super::is_gzip(data) {
        Ok(Document::parse_lenient(&super::gunzip(data, limit)?))
    } else {
        Ok(Document::parse_lenient(data))
    }
}

struct SvgDocument {
    document: Document,
    /// Options with a size.
    options: SvgOptions,
}

impl SvgDocument {
    fn draw(&self, options: &SvgOptions) -> Result<drawing::Drawn, PageError> {
        let drawn = drawing::draw(&self.document, options, pixel_size(&self.document, options));
        options.cancel.check()?;
        Ok(drawn)
    }
}

impl PagedDocument for SvgDocument {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Svg
    }

    fn page_count(&self, _cancel: &CancelToken) -> Result<usize, PageError> {
        Ok(1)
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        match (page, self.options.size) {
            (0, Some(size)) => Ok(size),
            _ => Err(PageError::NoSuchPage(page)),
        }
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        self.page_size(page)?;
        let options = SvgOptions {
            cancel: options.cancel.clone(),
            ..self.options.clone()
        };
        Ok(Arc::new(self.draw(&options)?.list))
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        self.page_size(page)?;
        // The page reports the warnings; finding its links would only repeat them.
        let options = SvgOptions {
            diagnostics: Diagnostics::new(),
            ..self.options.clone()
        };
        Ok(self
            .draw(&options)?
            .links
            .into_iter()
            .map(|link| Link {
                areas: vec![link.area],
                target: if link.address.starts_with('#') {
                    LinkTarget::Internal(Destination::page_top(0))
                } else {
                    LinkTarget::Uri(link.address)
                },
                description: link.title,
            })
            .collect())
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        let root = root(&self.document)?;
        let text = |node: Node<'_>| Some(node.text().trim().to_owned()).filter(|t| !t.is_empty());
        match key {
            MetadataKey::Format => Some("SVG".to_owned()),
            MetadataKey::Title => root.child("title").and_then(text),
            MetadataKey::Subject => root.child("desc").and_then(text),
            MetadataKey::Language => root
                .attr("lang")
                .or_else(|| root.attr("xml:lang"))
                .map(str::to_owned),
            _ => None,
        }
    }

    fn take_warnings(&self) -> Vec<String> {
        self.options.diagnostics.take()
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<GlyphPainter>();
    assert_send_sync::<SvgDocument>();
    assert_send_sync::<SvgOptions>();
};
