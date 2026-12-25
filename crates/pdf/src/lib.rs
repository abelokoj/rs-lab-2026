//! PDF 1.7 and 2.0 documents.
//!
//! [`syntax`] reads, repairs, edits, and writes files. [`resource`] loads fonts, images, and
//! colors. [`content`] draws pages and rewrites their content. [`PdfDocument`] is the document that
//! the `rupdf` facade shows.

pub mod content;
pub mod interactive;
pub mod protect;
pub mod resource;
pub mod syntax;
pub mod writer;

pub use content::document::PdfDocument;
pub use syntax::{ObjRef, Object as PdfObject, PdfVersion, SyntaxError as ParsePdfError};

#[cfg(test)]
mod tests {
    use rupdf_core::Rect;

    use super::*;

    // The offset after `startxref` is wrong on purpose.
    const TWO_PAGES: &[u8] = b"%PDF-1.7\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 30 40] >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /Rotate 90 >> endobj\n\
startxref\n198\n%%EOF\n";

    #[test]
    fn pages_come_from_the_page_tree() {
        let document = PdfDocument::from_bytes(TWO_PAGES).expect("opens");
        assert_eq!(document.version(), PdfVersion::new(1, 7));
        assert_eq!(document.page_count(), 2);
        let list = document.build_display_list(1).expect("page 2");
        assert_eq!(list.bounds(), Rect::new(0.0, 0.0, 40.0, 30.0));
        assert!(document.build_display_list(2).is_none());
        assert_eq!(
            PdfDocument::from_bytes(b"no document").err(),
            Some(ParsePdfError::NotPdf)
        );
    }
}
