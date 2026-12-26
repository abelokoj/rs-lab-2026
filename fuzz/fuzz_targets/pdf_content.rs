#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use rupdf_core::Limits;
use rupdf_display::{PageOptions, PagedDocument};
use rupdf_font::FontLibrary;
use rupdf_font::cmap::NoCMaps;
use rupdf_pdf::PdfDocument;
use rupdf_pdf::content::{Operation, OperationParser, write_operations};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::{ContentParser, File, OpenOptions};

fn wrap_as_single_page_pdf(content: &[u8]) -> Vec<u8> {
    let header = format!(
        "%PDF-1.7\n\
         1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
         2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >> endobj\n\
         3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n\
         4 0 obj << /Length {} >>\nstream\n",
        content.len()
    );
    let mut bytes = Vec::with_capacity(header.len() + content.len() + 96);
    bytes.extend_from_slice(header.as_bytes());
    bytes.extend_from_slice(content);
    bytes.extend_from_slice(
        b"\nendstream\nendobj\ntrailer << /Root 1 0 R /Size 5 >>\nstartxref\n0\n%%EOF\n",
    );
    bytes
}

fuzz_target!(|data: &[u8]| {
    for _ in ContentParser::new(data, 64).take(1024) {}

    let ops: Vec<Operation> = OperationParser::new(data, 64).take(1024).collect();
    let _ = write_operations(&ops);

    let capped = data.get(..64 * 1024).unwrap_or(data);
    let pdf_bytes = wrap_as_single_page_pdf(capped);
    let mut limits = Limits::default();
    limits.max_decoded_stream = 1024 * 1024;
    limits.max_bitmap = 2 * 1024 * 1024;
    limits.max_depth = 32;
    let options = OpenOptions {
        limits,
        ..OpenOptions::default()
    };
    if let Ok(file) = File::open(Arc::from(pdf_bytes), &options) {
        let mut loader = LoaderOptions::default();
        loader.fonts = Arc::new(FontLibrary::new());
        loader.cmaps = Arc::new(NoCMaps);
        let doc = PdfDocument::new(file, loader);
        let _ = doc.display_list(0, &PageOptions::default());
    }
});
