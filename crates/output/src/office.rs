//! Office and e-book writers: DOCX, ODT, XLSX, ODS, PPTX, and EPUB.
//!
//! Every format uses [`ZipWriter`](crate::ZipWriter) so output is deterministic and never depends
//! on system clocks or hash-table iteration order.

mod common;
mod docx;
mod epub;
mod ods;
mod odt;
mod pptx;
mod xlsx;

use rupdf_core::options::Options;

use crate::pages::{Context, PageWriter};
use crate::{OutputError, OutputFormat, Sink};

pub(crate) fn writer(
    format: OutputFormat,
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    match format {
        OutputFormat::Docx => docx::writer(options, context, sink),
        OutputFormat::Odt => odt::writer(options, context, sink),
        OutputFormat::Xlsx => xlsx::writer(options, context, sink),
        OutputFormat::Ods => ods::writer(options, context, sink),
        OutputFormat::Pptx => pptx::writer(options, context, sink),
        OutputFormat::Epub => epub::writer(options, context, sink),
        _ => Err(OutputError::Unsupported("this format as an office file")),
    }
}
