//! Writes pages as pictures, print jobs, SVG, text, and office files.
//!
//! [`create_writer`] starts a file in any [`OutputFormat`]. The [`DocumentWriter`] it returns takes
//! pages as display lists, one after the other, and keeps only the current one where the format
//! allows it. The same pages and options always give the same bytes.
//!
//! PDF files are written by `rupdf-pdf`, whose writer implements the same trait.
//!
//! # Examples
//!
//! ```
//! use rupdf_core::Rect;
//! use rupdf_display::DisplayList;
//! use rupdf_output::{DocumentWriter, OutputFormat, Sink, WriterOptions, create_writer};
//!
//! # fn main() -> Result<(), rupdf_output::OutputError> {
//! let (sink, buffer) = Sink::memory();
//! let options = WriterOptions::parse("resolution=36,colorspace=gray")?;
//! let mut writer = create_writer(OutputFormat::Pgm, options, sink)?;
//! writer.add_page(&DisplayList::builder(Rect::new(0.0, 0.0, 4.0, 2.0)).finish())?;
//! writer.finish()?;
//! assert_eq!(buffer.take(), b"P5\n2 1\n255\n\xff\xff");
//! # Ok(())
//! # }
//! ```

mod cbz;
mod deflate;
mod error;
mod exact_html;
mod format;
mod hocr_alto;
mod office;
mod pages;
mod params;
mod picture;
mod print;
mod raster;
mod sink;
mod svg;
mod text;
mod webfont;
mod zip;

pub use error::OutputError;
pub use exact_html::{
    ChunkBBox, ChunkBoundary, ChunkOptions, DocumentChunk, ExactHtmlOptions, PageShadowMode,
    TableLayoutMode, extract_rag_chunks, write_chunks_json, write_exact_html,
};
pub use format::OutputFormat;
pub use hocr_alto::{write_alto_v4, write_bbox_layout_xhtml, write_hocr, write_tsv_words};
pub use pages::{DocumentInfo, DocumentWriter, PageExtras, WriterOptions, create_writer};
pub use sink::{PagePattern, SharedBuffer, Sink};
pub use zip::{ZipEntry, ZipMethod, ZipWriter};

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    const fn assert_send<T: Send + ?Sized>() {}
    assert_send_sync::<DocumentInfo>();
    assert_send_sync::<OutputError>();
    assert_send_sync::<OutputFormat>();
    assert_send_sync::<PageExtras>();
    assert_send_sync::<PagePattern>();
    assert_send_sync::<SharedBuffer>();
    assert_send_sync::<WriterOptions>();
    assert_send_sync::<ZipEntry>();
    assert_send_sync::<ZipMethod>();
    assert_send_sync::<ZipWriter<Vec<u8>>>();
    assert_send::<Sink>();
    assert_send::<dyn DocumentWriter>();
};
