//! Unicode filename round-trip and end-to-end hostile PDF dimension limit tests.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rupdf::{Document, DocumentFormat, IntRect, OpenOptions, RenderConfig, WriteOptions};

const SIMPLE_PDF: &[u8] = b"%PDF-1.7\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 120 80] >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n\
4 0 obj << /Length 25 >>\n\
stream\n\
0 0 1 rg 10 10 40 30 re f\n\
endstream\n\
endobj\n\
trailer << /Root 1 0 R /Size 5 >>\n\
startxref\n\
0\n\
%%EOF\n";

const HUGE_PAGE_PDF: &[u8] = b"%PDF-1.7\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100000 100000] >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n\
4 0 obj << /Length 25 >>\n\
stream\n\
1 0 0 rg 10 10 40 30 re f\n\
endstream\n\
endobj\n\
trailer << /Root 1 0 R /Size 5 >>\n\
startxref\n\
0\n\
%%EOF\n";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("rupdf_{prefix}_{pid}_{id}"));
        fs::create_dir_all(&path).expect("create temporary test directory");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn unicode_filename_pdf_round_trip() {
    let dir = TempDir::new("unicode_pdf");
    let primary_path = dir.path.join("тест_文件.pdf");
    let secondary_path = dir.path.join("копия_文档.pdf");

    let initial = Document::from_bytes(
        Arc::from(SIMPLE_PDF),
        Some("тест_文件.pdf"),
        &OpenOptions::default(),
    )
    .expect("open in-memory PDF");
    assert_eq!(initial.format(), DocumentFormat::Pdf);
    assert_eq!(initial.page_count(), 1);

    initial
        .save_pdf_to_path(&primary_path, &WriteOptions::default())
        .expect("save PDF to Unicode filename");
    assert!(
        primary_path.is_file(),
        "Unicode PDF file must exist on disk"
    );

    let reopened = Document::open(&primary_path).expect("reopen PDF from Unicode filename");
    assert_eq!(reopened.format(), DocumentFormat::Pdf);
    assert_eq!(reopened.page_count(), 1);

    let page = reopened.page(0).expect("page 0");
    let pixmap = page
        .render(&RenderConfig::for_dpi(72.0))
        .expect("render reopened Unicode-path PDF");
    assert_eq!((pixmap.width(), pixmap.height()), (120, 80));

    reopened
        .save_pdf_to_path(&secondary_path, &WriteOptions::default())
        .expect("resave PDF to second Unicode filename");
    let second = Document::open(&secondary_path).expect("reopen second Unicode PDF");
    assert_eq!(second.page_count(), 1);
}

#[test]
fn huge_pdf_page_at_600_dpi_respects_bitmap_limits() {
    let doc = Document::from_bytes(
        Arc::from(HUGE_PAGE_PDF),
        Some("huge.pdf"),
        &OpenOptions::default(),
    )
    .expect("open 100,000pt PDF");
    let page = doc.page(0).expect("page 0");

    let full_render = page.render(&RenderConfig::for_dpi(600.0));
    assert!(
        full_render.is_err(),
        "rendering 100,000pt x 100,000pt PDF at 600 DPI must fail cleanly under limits"
    );

    let clipped = page
        .render_area(&RenderConfig::for_dpi(600.0), IntRect::new(0, 0, 32, 32))
        .expect("clipped 32x32 tile of huge PDF page must render");
    assert_eq!((clipped.width(), clipped.height()), (32, 32));
}
