//! A font and shortcuts for the tests of this module.

use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_display::{DisplayList, Event, Layout, PageOptions, PagedDocument};
use rupdf_font::{Font, FontLibrary};

use super::{Book, HtmlSource};
use crate::OpenOptions;

/// Characters of the font: ASCII and the Hebrew letters.
const RANGES: [(u32, u32); 2] = [(0x20, 0x7e), (0x5d0, 0x5ea)];

/// Builds a TrueType font whose glyphs are empty and half an em wide. The ascent is 0.8 em, the
/// descent 0.2 em, so that lines are 1 em high.
fn font() -> Font {
    let count: u32 = 1 + RANGES
        .iter()
        .map(|(first, last)| last - first + 1)
        .sum::<u32>();
    let count = u16::try_from(count).expect("few glyphs");
    let mut cmap = Vec::new();
    for value in [0_u16, 1, 3, 10, 0, 12, 12, 0] {
        cmap.extend(value.to_be_bytes());
    }
    let groups = u32::try_from(RANGES.len()).expect("few ranges");
    for value in [16 + groups * 12, 0, groups] {
        cmap.extend(value.to_be_bytes());
    }
    let mut glyph = 1;
    for (first, last) in RANGES {
        for value in [first, last, glyph] {
            cmap.extend(value.to_be_bytes());
        }
        glyph += last - first + 1;
    }
    let mut head = vec![0; 54];
    head[1] = 1;
    head[12..16].copy_from_slice(&0x5f0f_3cf5_u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
    head[51] = 1;
    let mut hhea = vec![0; 36];
    hhea[1] = 1;
    hhea[4..6].copy_from_slice(&800_i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
    hhea[34..36].copy_from_slice(&count.to_be_bytes());
    let mut maxp = vec![0; 32];
    maxp[1] = 1;
    maxp[4..6].copy_from_slice(&count.to_be_bytes());
    maxp[15] = 2;
    let mut name = Vec::new();
    for value in [0_u16, 1, 18, 3, 1, 0x409, 1, 8, 0] {
        name.extend(value.to_be_bytes());
    }
    name.extend("Test".encode_utf16().flat_map(u16::to_be_bytes));
    let tables: [(&[u8; 4], Vec<u8>); 8] = [
        (b"cmap", cmap),
        (b"glyf", vec![0; 4]),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", [1, 244, 0, 0].repeat(usize::from(count))),
        (b"loca", vec![0; 4 * (usize::from(count) + 1)]),
        (b"maxp", maxp),
        (b"name", name),
    ];
    let mut file: Vec<u8> = vec![0, 1, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0];
    let mut offset = 12 + tables.len() * 16;
    for (tag, table) in &tables {
        file.extend(*tag);
        file.extend([0; 4]);
        for value in [offset, table.len()] {
            file.extend(u32::try_from(value).expect("small file").to_be_bytes());
        }
        offset += table.len().next_multiple_of(4);
    }
    for (_, table) in &tables {
        file.extend(table);
        file.resize(file.len().next_multiple_of(4), 0);
    }
    Font::from_bytes(Arc::from(file), 0).expect("a valid font")
}

/// Returns options with a text size of 10 points and pages of this size, with margins of 10 points
/// on each side.
pub(super) fn options(width: f32, height: f32) -> OpenOptions {
    let library = FontLibrary::new();
    library.add(font());
    OpenOptions {
        fonts: Arc::new(library),
        layout: Layout {
            width,
            height,
            font_size: 10.0,
            user_css: "@page { margin: 10pt }".to_owned(),
            ..Layout::default()
        },
        ..OpenOptions::default()
    }
}

/// Opens one chapter on pages of this size.
pub(super) fn book(html: &str, width: f32, height: f32) -> Book {
    Book::builder(DocumentFormat::Html)
        .chapter(HtmlSource::new(html, "one.html"))
        .build(&options(width, height))
}

/// Returns the pieces of text on a page with the place where each starts, rounded to whole points.
pub(super) fn page_text(book: &Book, page: usize) -> Vec<(String, i32, i32)> {
    let list = book
        .display_list(page, &PageOptions::default())
        .expect("the page exists");
    text_of(&list)
}

pub(super) fn text_of(list: &DisplayList) -> Vec<(String, i32, i32)> {
    let mut found = Vec::new();
    for event in list.events() {
        let Event::FillText {
            text, transform, ..
        } = event
        else {
            continue;
        };
        for span in &text.spans {
            let Some(first) = span.glyphs.first() else {
                continue;
            };
            let place = transform.transform_point(first.origin);
            found.push((
                span.text().to_owned(),
                place.x.round() as i32,
                place.y.round() as i32,
            ));
        }
    }
    found
}
