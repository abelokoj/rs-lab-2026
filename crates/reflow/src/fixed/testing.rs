//! A tiny font for the tests of the readers.

use std::sync::Arc;

use rupdf_font::{Font, FontLibrary};

use crate::OpenOptions;

/// Builds a TrueType font named `Test`.
///
/// Every listed character is a square of half an em on the baseline and advances by one em. The
/// ascent is 0.8 em and the descent 0.2 em. Characters must be sorted.
pub(super) fn font_file(characters: &str) -> Vec<u8> {
    let count = characters.chars().count() as u16 + 1;
    let square = words(&[
        1, 0, 0, 500, 500, 3, 0, // One contour with four points and no instructions.
        0x0101, 0x0101, // Flags: all on the curve.
        0, 0, 500, 0, 0, 500, 0, -500,
    ]);
    let mut loca = vec![0, 0, 0, 0];
    for glyph in 0..u32::from(count) {
        loca.extend((glyph * square.len() as u32).to_be_bytes());
    }

    let mut cmap = words(&[0, 1, 3, 10, 0, 12, 12, 0]);
    let groups = u32::from(count - 1);
    for value in [16 + groups * 12, 0, groups] {
        cmap.extend(value.to_be_bytes());
    }
    for (character, glyph) in characters.chars().zip(1_u32..) {
        for value in [u32::from(character), u32::from(character), glyph] {
            cmap.extend(value.to_be_bytes());
        }
    }

    let mut head = vec![0; 54];
    head[1] = 1;
    head[12..16].copy_from_slice(&0x5f0f_3cf5_u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
    head[36..44].copy_from_slice(&words(&[0, 0, 500, 500]));
    head[51] = 1;

    let mut hhea = vec![0; 36];
    hhea[..8].copy_from_slice(&words(&[1, 0, 800, -200]));
    hhea[34..].copy_from_slice(&count.to_be_bytes());

    let mut maxp = vec![0; 32];
    maxp[1] = 1;
    maxp[4..6].copy_from_slice(&count.to_be_bytes());
    maxp[7] = 4;
    maxp[9] = 1;
    maxp[15] = 2;

    let name = words(&[0, 2, 30, 3, 1, 0x409, 1, 8, 0, 3, 1, 0x409, 6, 8, 0])
        .into_iter()
        .chain("Test".bytes().flat_map(|byte| [0, byte]))
        .collect();
    let tables: [(&[u8; 4], Vec<u8>); 8] = [
        (b"cmap", cmap),
        (b"glyf", square.repeat(usize::from(count) - 1)),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", words(&[1000, 0]).repeat(usize::from(count))),
        (b"loca", loca),
        (b"maxp", maxp),
        (b"name", name),
    ];
    let mut file = words(&[1, 0, 8, 0, 0, 0]);
    let mut offset = 12 + 16 * tables.len();
    for (tag, table) in &tables {
        file.extend(*tag);
        file.extend([0; 4]);
        file.extend((offset as u32).to_be_bytes());
        file.extend((table.len() as u32).to_be_bytes());
        offset += table.len().next_multiple_of(4);
    }
    for (_, table) in &tables {
        file.extend(table);
        file.resize(file.len().next_multiple_of(4), 0);
    }
    file
}

/// Returns options whose only font is the test font with these characters.
pub(super) fn options(characters: &str) -> OpenOptions {
    let library = FontLibrary::new();
    let font = Font::from_bytes(font_file(characters).into(), 0).expect("a valid font");
    library.add(font);
    OpenOptions {
        fonts: Arc::new(library),
        ..OpenOptions::default()
    }
}

fn words(values: &[i16]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

#[test]
fn the_test_font_has_its_glyphs() {
    let font = Font::from_bytes(font_file("AB").into(), 0).expect("a valid font");
    let glyph = font.glyph_for_char('B').expect("a glyph");
    assert_eq!(glyph.0, 2);
    let bounds = font.glyph_bounds(glyph);
    assert_eq!((bounds.width(), bounds.height()), (0.5, 0.5));
}
