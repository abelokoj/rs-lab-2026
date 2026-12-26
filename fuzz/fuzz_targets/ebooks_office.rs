#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use rupdf_core::{CancelToken, DocumentFormat, Limits};
use rupdf_display::PageOptions;
use rupdf_font::FontLibrary;
use rupdf_reflow::{OpenOptions, books};

const FORMATS: [DocumentFormat; 11] = [
    DocumentFormat::Epub,
    DocumentFormat::Mobi,
    DocumentFormat::Fb2,
    DocumentFormat::Docx,
    DocumentFormat::Xlsx,
    DocumentFormat::Pptx,
    DocumentFormat::Odt,
    DocumentFormat::Ods,
    DocumentFormat::Odp,
    DocumentFormat::Hwpx,
    DocumentFormat::Markdown,
];

fn fuzz_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_decoded_stream = 2 * 1024 * 1024;
    limits.max_bitmap = 4 * 1024 * 1024;
    limits.max_depth = 32;
    limits
}

fuzz_target!(|data: &[u8]| {
    let Some((&tag, payload)) = data.split_first() else {
        return;
    };

    let mut opts = OpenOptions::default();
    opts.limits = fuzz_limits();
    opts.fonts = Arc::new(FontLibrary::new());

    let cancel = CancelToken::new();
    let shared: Arc<[u8]> = Arc::from(payload);

    if let Some(detected) = DocumentFormat::detect(payload, None)
        && FORMATS.contains(&detected)
        && let Ok(doc) = books::open_as(detected, Arc::clone(&shared), &opts)
    {
        let _ = doc.page_count(&cancel);
        let _ = doc.display_list(0, &PageOptions::default());
    }

    let format = FORMATS[usize::from(tag) % FORMATS.len()];
    if let Ok(doc) = books::open_as(format, shared, &opts) {
        let _ = doc.page_count(&cancel);
        let _ = doc.display_list(0, &PageOptions::default());
    }
});
