#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use rupdf_core::xml::Document as XmlDocument;
use rupdf_core::{CancelToken, Limits};
use rupdf_display::PageOptions;
use rupdf_font::FontLibrary;
use rupdf_reflow::OpenOptions;
use rupdf_reflow::html::{self, Dom};

fuzz_target!(|data: &[u8]| {
    let _ = XmlDocument::parse(data);
    let xml = XmlDocument::parse_lenient(data);
    let _ = xml.to_xml();
    if let Some(root) = xml.root() {
        let _ = root.text();
    }

    let capped = data.get(..64 * 1024).unwrap_or(data);
    let text = String::from_utf8_lossy(capped);
    let dom = Dom::parse(&text);
    let _ = dom.text(dom.root());

    let mut limits = Limits::default();
    limits.max_decoded_stream = 1024 * 1024;
    limits.max_bitmap = 2 * 1024 * 1024;
    limits.max_depth = 32;

    let mut opts = OpenOptions::default();
    opts.limits = limits;
    opts.fonts = Arc::new(FontLibrary::new());

    if let Ok(doc) = html::open(Arc::from(capped), &opts) {
        let _ = doc.page_count(&CancelToken::new());
        let _ = doc.display_list(0, &PageOptions::default());
    }
});
