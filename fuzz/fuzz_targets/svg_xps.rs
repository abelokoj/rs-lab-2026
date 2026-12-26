#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use rupdf_core::xml::Document as XmlDocument;
use rupdf_core::{CancelToken, Limits};
use rupdf_display::PageOptions;
use rupdf_font::FontLibrary;
use rupdf_reflow::OpenOptions;
use rupdf_reflow::fixed::svg::{self, SvgOptions};
use rupdf_reflow::fixed::xps;

fn fuzz_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_decoded_stream = 2 * 1024 * 1024;
    limits.max_bitmap = 4 * 1024 * 1024;
    limits.max_depth = 32;
    limits
}

fuzz_target!(|data: &[u8]| {
    let mut opts = OpenOptions::default();
    opts.limits = fuzz_limits();
    opts.fonts = Arc::new(FontLibrary::new());

    let cancel = CancelToken::new();
    let shared: Arc<[u8]> = Arc::from(data);

    if let Ok(doc) = svg::open(Arc::clone(&shared), &opts) {
        let _ = doc.page_count(&cancel);
        let _ = doc.display_list(0, &PageOptions::default());
    }

    let xml = XmlDocument::parse_lenient(data);
    let _ = svg::render(&xml, &SvgOptions::from(&opts));

    if let Ok(doc) = xps::open(shared, &opts) {
        let _ = doc.page_count(&cancel);
        let _ = doc.display_list(0, &PageOptions::default());
    }
});
