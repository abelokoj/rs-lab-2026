//! Electronic books, office files, Markdown, and plain text.
//!
//! Every reader turns its format into the chapters of a [`Book`](crate::html::Book), which lays
//! them out. [`open`] finds the reader by the content of the file. The modules open one format
//! each, some with settings of their own: [`text::open_with`] can keep the lines of a text, and
//! [`docx::open_with`] can show tracked changes.
//!
//! Books protected against copying give [`ReflowError::Encrypted`]. Nothing is ever loaded from
//! the network.

pub mod chm;
pub mod epub;
pub mod fb2;
pub mod markdown;
mod markup;
mod math;
pub mod mobi;
mod office;
mod package;
pub mod text;

use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_display::PagedDocument;

use crate::fixed::{self, comics, djvu, gunzip, images, is_gzip, ofd, svg, xps};
use crate::{OpenOptions, ReflowError, html};

pub use office::{NotesPlacement, docx, hwpx, legacy, odp, ods, odt, pptx, xlsx};

/// Files wrapped in gzip more often than this are refused.
const MAX_WRAPPERS: usize = 4;

/// The direction in which the pages of a book are turned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PageProgression {
    /// The next page is on the right, as in English books.
    #[default]
    LeftToRight,
    /// The next page is on the left, as in Arabic books and Japanese comics.
    RightToLeft,
}

/// Opens a document of any format in this crate, recognized by its content.
///
/// Markdown looks like plain text; use [`open_as`] for it.
///
/// # Errors
///
/// Fails if the format is unknown or belongs to another crate, or if its reader fails.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let format = DocumentFormat::detect(&data, None)
        .ok_or(ReflowError::Unsupported("unknown kind of file"))?;
    open_as(format, data, options)
}

/// Opens a document of a known format.
///
/// The content of a gzip file is unpacked and recognized by itself and by the name that the gzip
/// file gives it.
///
/// # Errors
///
/// Fails if the format belongs to another crate, as PDF does, or if its reader fails.
pub fn open_as(
    format: DocumentFormat,
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    match format {
        DocumentFormat::Epub => epub::open(data, options),
        DocumentFormat::Mobi => mobi::open(data, options),
        DocumentFormat::Fb2 => fb2::open(data, options),
        DocumentFormat::Markdown => markdown::open(data, options),
        DocumentFormat::Text => text::open(data, options),
        DocumentFormat::Html | DocumentFormat::Xhtml => html::open(data, options),
        DocumentFormat::Docx => docx::open(data, options),
        DocumentFormat::Xlsx => xlsx::open(data, options),
        DocumentFormat::Pptx => pptx::open(data, options),
        DocumentFormat::Hwpx => hwpx::open(data, options),
        DocumentFormat::Odt => odt::open(data, options),
        DocumentFormat::Ods => ods::open(data, options),
        DocumentFormat::Odp => odp::open(data, options),
        DocumentFormat::DjVu => djvu::open(data, options),
        DocumentFormat::Ofd => ofd::open(data, options),
        DocumentFormat::Chm => chm::open(data, options),
        DocumentFormat::Rtf => legacy::open_rtf(data, options),
        DocumentFormat::Eml => legacy::open_eml(data, options),
        DocumentFormat::Doc => legacy::open_legacy_doc(data, options),
        DocumentFormat::Xls => legacy::open_legacy_xls(data, options),
        DocumentFormat::Ppt => legacy::open_legacy_ppt(data, options),
        DocumentFormat::Svg => svg::open(data, options),
        DocumentFormat::Xps => xps::open(data, options),
        DocumentFormat::Cbz => comics::open(data, options),
        DocumentFormat::Image => images::open(data, options),
        DocumentFormat::Gzip => {
            let (format, data) = unpack(data, options)?;
            if format == DocumentFormat::Gzip {
                return Err(ReflowError::LimitExceeded("files wrapped in gzip"));
            }
            open_as(format, data, options)
        }
        _ => Err(ReflowError::Unsupported("this format has its own reader")),
    }
}

/// Unpacks a gzip file and recognizes what is in it, for callers that open more formats than this
/// crate does.
///
/// # Errors
///
/// Fails if the data cannot be unpacked, is larger than the limit, or is of an unknown kind.
pub fn unpack(
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<(DocumentFormat, Arc<[u8]>), ReflowError> {
    let mut data = data;
    let mut name = None;
    for _ in 0..MAX_WRAPPERS {
        if !is_gzip(&data) {
            break;
        }
        name = stored_name(&data).or(name);
        data = gunzip(&data, options.limits.max_decoded_stream)?.into();
    }
    let hint = name.as_deref().map(|name| {
        let is_wrapped = name.to_ascii_lowercase().ends_with(".gz");
        if is_wrapped {
            &name[..name.len() - 3]
        } else {
            name
        }
    });
    let format = DocumentFormat::detect(&data, hint).ok_or(ReflowError::Unsupported(
        "unknown kind of file in gzip data",
    ))?;
    Ok((format, data))
}

/// Returns the name of the packed file, which a gzip header may hold (RFC 1952).
fn stored_name(data: &[u8]) -> Option<String> {
    const HAS_EXTRA: u8 = 4;
    const HAS_NAME: u8 = 8;
    let flags = *data.get(3)?;
    if flags & HAS_NAME == 0 {
        return None;
    }
    let mut rest = data.get(10..)?;
    if flags & HAS_EXTRA != 0 {
        let length = u16::from_le_bytes([*rest.first()?, *rest.get(1)?]);
        rest = rest.get(2 + usize::from(length)..)?;
    }
    let end = rest.iter().take(4096).position(|&byte| byte == 0)?;
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

/// Returns the direction in which the pages of an EPUB or Kindle book are turned.
///
/// Other formats do not say, and count as left to right.
///
/// # Errors
///
/// Fails if the book cannot be read.
pub fn page_progression(
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<PageProgression, ReflowError> {
    match DocumentFormat::detect(&data, None) {
        Some(DocumentFormat::Epub) => epub::page_progression(data, options),
        Some(DocumentFormat::Mobi) => mobi::page_progression(data),
        _ => Ok(PageProgression::LeftToRight),
    }
}

/// Reads at most `limit` bytes of zlib data; damaged data gives the part before the damage.
fn inflate(data: &[u8], limit: usize) -> Option<Vec<u8>> {
    let filter = rupdf_codec::Filter::Flate(rupdf_codec::Predictor::default());
    let decoded = rupdf_codec::decode(data, &filter, limit);
    (!decoded.data.is_empty()).then_some(decoded.data)
}

/// Decodes base 64.
fn base64(text: &str) -> Vec<u8> {
    fixed::uri::data_uri(&format!("data:;base64,{text}")).unwrap_or_default()
}

const _: () = {
    const fn assert_shared<T: Send + Sync>() {}
    assert_shared::<PageProgression>();
    assert_shared::<text::LineMode>();
    assert_shared::<docx::TrackedChanges>();
    assert_shared::<docx::DocxOptions>();
    assert_shared::<NotesPlacement>();
    assert_shared::<pptx::PptxOptions>();
    assert_shared::<odp::OdpOptions>();
};

#[cfg(test)]
mod tests {
    use rupdf_core::archive::MemoryArchive;

    use super::*;

    /// One stored block with the text `# T`, behind the file name `a.md`.
    const PACKED: &[u8] =
        b"\x1f\x8b\x08\x08\0\0\0\0\0\x03a.md\0\x01\x03\0\xfc\xff# T\0\0\0\0\x03\0\0\0";

    #[test]
    fn gzip_files_open_as_their_content() {
        let options = OpenOptions::default();
        let (format, data) = unpack(PACKED.into(), &options).expect("it can be unpacked");
        assert_eq!(format, DocumentFormat::Markdown);
        assert_eq!(&*data, b"# T");
        let document = open(PACKED.into(), &options).expect("it opens");
        assert_eq!(document.format(), DocumentFormat::Markdown);
    }

    #[test]
    fn html_and_xhtml_open_using_only_caller_resources() {
        let mut resources = MemoryArchive::new();
        resources.insert("style.css", *b"p { color: navy }");
        let options = OpenOptions {
            resources: Some(Arc::new(resources)),
            ..OpenOptions::default()
        };
        let html = b"<!DOCTYPE html><html><head><link rel=\"stylesheet\" href=\"style.css\"/></head><body><p>Hi</p></body></html>";
        let doc = open(html.as_slice().into(), &options).expect("HTML opens");
        assert_eq!(doc.format(), DocumentFormat::Html);

        let xhtml = b"<?xml version=\"1.0\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>Hi</p></body></html>";
        let xdoc = open(xhtml.as_slice().into(), &options).expect("XHTML opens");
        assert_eq!(xdoc.format(), DocumentFormat::Xhtml);
    }

    #[test]
    fn foreign_formats_are_refused() {
        let options = OpenOptions::default();
        let result = open(b"%PDF-1.7\n".as_slice().into(), &options);
        assert!(matches!(result, Err(ReflowError::Unsupported(_))));
    }

    #[test]
    fn base64_is_decoded() {
        assert_eq!(base64("SGVs\n bG8="), b"Hello");
    }
}
