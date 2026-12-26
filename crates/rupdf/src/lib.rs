//! High-level pure-Rust multi-format document engine (`RuPDF`).
//!
//! `rupdf` unifies all workspace crates behind one `Send + Sync` facade:
//!
//! - [`Document`] and [`Page`] open, authenticate, inspect, render, extract text from, and search
//!   PDF, XPS, SVG, comic archives, raster images, EPUB, MOBI/KF8, `FictionBook` 2, HTML, XHTML,
//!   Markdown, plain text, DOCX, XLSX, PPTX, ODT, ODS, ODP, HWPX, and gzip-wrapped files.
//! - Cross-crate hooks are wired automatically: `rupdf-render` draws pixel-based SVG filters for
//!   `rupdf-reflow`, [`SvgGlyphRenderer`] draws `OpenType` `SVG ` color glyphs for `rupdf-render`,
//!   and `InteractiveAppearances` synthesizes missing PDF annotation and widget appearances.
//! - [`create_writer`] and [`convert_document`] handle both PDF (`PDF/A`, `PDF/UA`) and all 33
//!   non-PDF formats in [`OutputFormat`] through one unified [`DocumentWriter`] API.
//! - [`reflow_document`] turns fixed-layout documents into reflowable HTML books.
//! - [`compare_documents`] diffs two documents in parallel by both text and rendered appearance.
//! - [`validate_pdf`] checks PDF structure alongside `PDF/A` and `PDF/UA` conformance profiles.
//! - Submodules ([`core`], [`codec`], [`color`], [`font`], [`display`], [`render`], [`stext`],
//!   [`output`], [`pdf`], [`reflow`], [`js`]) expose every lower-level crate without version drift.

#![forbid(unsafe_code)]

mod compare;
mod document;
mod edit_ext;
mod error;
mod hooks;
mod open;
mod page;
#[path = "reflow.rs"]
mod reflow_bridge;
mod validate;
mod write;

#[cfg(test)]
mod tests;

pub use rupdf_codec as codec;
pub use rupdf_color as color;
pub use rupdf_core as core;
pub use rupdf_display as display;
pub use rupdf_font as font;
pub use rupdf_js as js;
pub use rupdf_output as output;
pub use rupdf_pdf as pdf;
pub use rupdf_reflow as reflow;
pub use rupdf_render as render;
pub use rupdf_stext as stext;

pub use rupdf_color::{ColorParams, ColorSpace, RenderingIntent, Separations};
pub use rupdf_core::options::{OptionError, Options};
pub use rupdf_core::{
    CancelToken, Cancelled, ColorRgba8, Diagnostics, DocumentFormat, IntRect, Limits, Matrix, Path,
    PathSegment, Point, Quad, Rect,
};
pub use rupdf_display::{
    BlendMode, Destination, DestinationView, Device, DisplayList, Event, FillRule, Layout, Link,
    LinkTarget, MetadataKey, OutlineItem, PageOptions, PageParts, PagedDocument, Paint,
    StrokeStyle, StructureRole, Usage,
};
pub use rupdf_font::{Font, FontLibrary, GlyphId, WritingMode};
pub use rupdf_output::{
    DocumentInfo, DocumentWriter, OutputFormat, PageExtras, PagePattern, SharedBuffer,
    WriterOptions,
};
pub use rupdf_pdf::PdfDocument;
pub use rupdf_pdf::content::{PageChange, Presentation, Transition as PdfTransition};
pub use rupdf_pdf::interactive::Annotation;
pub use rupdf_pdf::syntax::{
    Access, CheckReport, Edit, File as PdfFile, History, ObjRef, Object as PdfObject, PdfVersion,
    Permissions, WriteOptions,
};
pub use rupdf_pdf::writer::{
    Conformance, ConformanceMode, ConformanceReport, ConformanceViolation, PdfALevel, PdfUaLevel,
    PdfWriteOptions, PdfWriter,
};
pub use rupdf_reflow::books::text::LineMode;
pub use rupdf_reflow::html::{Book, Bookmark, Story};
pub use rupdf_reflow::{NotesPlacement, OfficeOptions, TrackedChanges};
pub use rupdf_render::{
    AlphaChannel, AntiAliasing, Background, Bitmap, Depth, Dithering, ImageFilter, OverprintMode,
    PixelFormat, Pixmap, Progress, ProgressListener, RasterDevice, RenderOptions, Renderer,
    Samples, Splitting, SvgGlyphs, Transition as RenderTransition,
};
pub use rupdf_stext::{
    SearchDirection, SearchHit, SearchIndex, SearchOptions, Searcher, Selection, SelectionMode,
    StextOptions, Table, TextDevice, TextPage, join_tables,
};

pub use compare::{
    CompareMode, CompareOptions, ComparisonReport, DiffRegion, PageComparison, PagePresence,
    TextChange, TextChangeKind, TextDiff, VisualDiff, compare_documents,
};
pub use document::Document;
pub use edit_ext::{
    InsertTextOptions, add_detected_web_links, insert_htmlbox, insert_image, insert_text,
};
pub use error::Error;
pub use hooks::SvgGlyphRenderer;
pub use open::OpenOptions;
pub use page::{DisplayOptions, Page, RenderConfig, TextOptions};
pub use reflow_bridge::{ReflowMode, ReflowOptions, reflow_document, reflow_document_with};
pub use validate::{ValidationReport, validate_pdf, validate_pdf_detailed};
pub use write::{
    Sink, convert_document, convert_document_to_pdf, create_pdf_writer, create_writer,
};

const _: () = {
    const fn assert_send_sync_static<T: Send + Sync + 'static>() {}
    const fn assert_send_static<T: Send + 'static>() {}

    assert_send_sync_static::<Document>();
    assert_send_sync_static::<Page>();
    assert_send_sync_static::<OpenOptions>();
    assert_send_sync_static::<RenderConfig>();
    assert_send_sync_static::<ComparisonReport>();
    assert_send_sync_static::<Error>();
    assert_send_sync_static::<SvgGlyphRenderer>();
    assert_send_sync_static::<ReflowMode>();
    assert_send_sync_static::<ReflowOptions>();
    assert_send_sync_static::<CompareMode>();
    assert_send_sync_static::<CompareOptions>();
    assert_send_sync_static::<PageComparison>();
    assert_send_sync_static::<PagePresence>();
    assert_send_sync_static::<TextDiff>();
    assert_send_sync_static::<TextChange>();
    assert_send_sync_static::<TextChangeKind>();
    assert_send_sync_static::<VisualDiff>();
    assert_send_sync_static::<DiffRegion>();
    assert_send_sync_static::<ValidationReport>();
    assert_send_static::<Sink>();
};
