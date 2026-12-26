#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use rupdf_font::cmap::{CMap, NoCMaps};
use rupdf_font::type1::Type1Font;
use rupdf_font::{Font, GlyphId, WritingMode};

fuzz_target!(|data: &[u8]| {
    if let Ok(font) = Font::from_bytes(Arc::from(data), 0) {
        let _ = font.name();
        let _ = font.family();
        let _ = font.metrics();
        let _ = font.bbox();
        let count = font.glyph_count();
        let _ = font.glyph_for_char('A');
        let _ = font.glyph_for_name("A");
        let _ = font.glyph_for_cid(1);
        for gid in 0..count.min(8) {
            let id = GlyphId(gid);
            let _ = font.advance(id, WritingMode::Horizontal);
            let _ = font.advance(id, WritingMode::Vertical);
            let _ = font.outline(id);
            let _ = font.glyph_bounds(id);
        }
        let _ = font.to_bytes();
    }

    if let Ok(t1) = Type1Font::parse(data) {
        for gid in 0..t1.glyph_count().min(8) {
            let _ = t1.advance(gid);
            let _ = t1.outline(gid);
        }
    }

    if let Ok(cmap) = CMap::parse(data, &NoCMaps) {
        let _ = cmap.name();
        let _ = cmap.writing_mode();
        let _ = cmap.next_code(b"\x00\x41");
        let _ = cmap.cid(0x41);
        let _ = cmap.unicode(0x41);
    }
});
