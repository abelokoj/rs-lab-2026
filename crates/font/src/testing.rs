//! Builds tiny fonts in memory for the tests of this crate.

use crate::Font;

pub(crate) const UNITS: u16 = 1000;
pub(crate) const ADVANCE: u16 = 600;

/// A `TrueType` font whose glyphs are polygons; glyph 0 is empty.
#[derive(Clone)]
pub(crate) struct TestFont {
    pub(crate) name: String,
    /// Characters and the corners of their glyphs, clockwise, from glyph 1 on.
    pub(crate) glyphs: Vec<(char, Vec<(i16, i16)>)>,
    /// Platform and encoding of the character map.
    pub(crate) cmap: (u16, u16),
    /// Added to every code in the character map.
    pub(crate) code_offset: u32,
    /// Tables to leave out.
    pub(crate) omit: Vec<[u8; 4]>,
    /// Tables to add or replace.
    pub(crate) extra: Vec<([u8; 4], Vec<u8>)>,
}

impl TestFont {
    /// Gives each character a square whose lower left corner is at (100, 0), each one larger.
    pub(crate) fn squares(name: &str, characters: &str) -> Self {
        let square = |index: usize| {
            let side = 300 + 10 * i16::try_from(index).expect("few characters");
            vec![(100, 0), (100, side), (100 + side, side), (100 + side, 0)]
        };
        Self {
            name: name.to_owned(),
            glyphs: characters
                .chars()
                .enumerate()
                .map(|(index, character)| (character, square(index)))
                .collect(),
            cmap: (3, 10),
            code_offset: 0,
            omit: Vec::new(),
            extra: Vec::new(),
        }
    }

    pub(crate) fn font(&self) -> Font {
        Font::from_bytes(self.build().into(), 0).expect("a valid font")
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        let count = u16::try_from(self.glyphs.len() + 1).expect("few glyphs");
        let mut glyf = Vec::new();
        let mut loca = vec![0; 8];
        for (_, points) in &self.glyphs {
            glyf.extend(glyph(points));
            loca.extend(u32::try_from(glyf.len()).expect("small font").to_be_bytes());
        }

        let mut head = vec![0; 54];
        head[..4].copy_from_slice(&[0, 1, 0, 0]);
        head[12..16].copy_from_slice(&0x5F0F_3CF5_u32.to_be_bytes());
        head[18..20].copy_from_slice(&UNITS.to_be_bytes());
        head[36..44].copy_from_slice(&words(&[0, 0, 600, 800]));
        head[51] = 1;

        let mut hhea = vec![0; 36];
        hhea[..8].copy_from_slice(&words(&[1, 0, 800, -200]));
        hhea[34..36].copy_from_slice(&count.to_be_bytes());

        let mut hmtx = [ADVANCE.to_be_bytes(), [0, 0]].concat();
        for (_, points) in &self.glyphs {
            let left = points.iter().map(|point| point.0).min().unwrap_or(0);
            hmtx.extend(ADVANCE.to_be_bytes());
            hmtx.extend(left.to_be_bytes());
        }

        let mut maxp = vec![0; 32];
        maxp[..4].copy_from_slice(&[0, 1, 0, 0]);
        maxp[4..6].copy_from_slice(&count.to_be_bytes());
        // At most 64 points in one contour, and two zones, as readers check them.
        maxp[7] = 64;
        maxp[9] = 1;
        maxp[15] = 2;

        let mut tables = vec![
            (*b"cmap", self.cmap()),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
            (*b"name", self.names()),
        ];
        tables.retain(|(tag, _)| {
            !self.omit.contains(tag) && !self.extra.iter().any(|(extra, _)| extra == tag)
        });
        tables.extend(self.extra.iter().cloned());
        tables.sort();
        sfnt(&tables)
    }

    /// Writes one subtable of format 12.
    fn cmap(&self) -> Vec<u8> {
        let mut codes: Vec<(u32, u32)> = (1..)
            .zip(&self.glyphs)
            .map(|(glyph, (character, _))| (u32::from(*character) + self.code_offset, glyph))
            .collect();
        codes.sort_unstable();
        let groups = u32::try_from(codes.len()).expect("few characters");
        let mut cmap = Vec::new();
        for value in [0, 1, self.cmap.0, self.cmap.1, 0, 12, 12, 0] {
            cmap.extend(value.to_be_bytes());
        }
        for value in [16 + groups * 12, 0, groups] {
            cmap.extend(value.to_be_bytes());
        }
        for (code, glyph) in codes {
            for value in [code, code, glyph] {
                cmap.extend(value.to_be_bytes());
            }
        }
        cmap
    }

    /// Writes the family name and the PostScript name, which are equal.
    fn names(&self) -> Vec<u8> {
        let text: Vec<u8> = self
            .name
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        let length = u16::try_from(text.len()).expect("short name");
        let mut table: Vec<u8> = Vec::new();
        for value in [
            0, 2, 30, 3, 1, 0x409, 1, length, 0, 3, 1, 0x409, 6, length, 0,
        ] {
            table.extend(value.to_be_bytes());
        }
        table.extend(text);
        table
    }
}

/// Puts tables into a font file.
pub(crate) fn sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let count = u16::try_from(tables.len()).expect("few tables");
    let mut font = vec![0, 1, 0, 0];
    font.extend(count.to_be_bytes());
    font.extend([0; 6]);
    let mut offset = 12 + tables.len() * 16;
    for (tag, table) in tables {
        font.extend(tag);
        font.extend([0; 4]);
        for value in [offset, table.len()] {
            font.extend(u32::try_from(value).expect("small font").to_be_bytes());
        }
        offset += table.len().next_multiple_of(4);
    }
    for (_, table) in tables {
        font.extend(table);
        font.resize(font.len().next_multiple_of(4), 0);
    }
    font
}

/// Writes a glyph with one contour of straight lines, or nothing if there are no points.
fn glyph(points: &[(i16, i16)]) -> Vec<u8> {
    type Axis = fn(&(i16, i16)) -> i16;
    let Some(last) = points.len().checked_sub(1) else {
        return Vec::new();
    };
    let edge = |pick: Axis| {
        let values = || points.iter().map(pick);
        (values().min().unwrap_or(0), values().max().unwrap_or(0))
    };
    let ((left, right), (bottom, top)) = (edge(|point| point.0), edge(|point| point.1));
    let last = i16::try_from(last).expect("few points");
    let mut data = words(&[1, left, bottom, right, top, last, 0]);
    // Every point is on the curve, with coordinates of two bytes.
    data.extend(points.iter().map(|_| 1_u8));
    let axes: [Axis; 2] = [|point| point.0, |point| point.1];
    for pick in axes {
        let mut previous = 0;
        for value in points.iter().map(pick) {
            data.extend((value - previous).to_be_bytes());
            previous = value;
        }
    }
    data.resize(data.len().next_multiple_of(4), 0);
    data
}

fn words(values: &[i16]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

/// Builds a CID-keyed CFF font: glyph 0 is empty, and the others are squares with these CIDs.
pub(crate) fn cid_keyed_cff(cids: &[u16]) -> Vec<u8> {
    /// Writes numbers in the five-byte form, so that the length does not depend on the values.
    fn dict(entries: &[(&[usize], &[u8])]) -> Vec<u8> {
        let mut dict = Vec::new();
        for (numbers, operator) in entries {
            for &number in *numbers {
                dict.push(29);
                dict.extend(u32::try_from(number).expect("small font").to_be_bytes());
            }
            dict.extend(*operator);
        }
        dict
    }
    fn index(items: &[Vec<u8>]) -> Vec<u8> {
        let mut index = u16::try_from(items.len())
            .expect("few items")
            .to_be_bytes()
            .to_vec();
        index.push(2);
        let mut offset = 1;
        for length in std::iter::once(0).chain(items.iter().map(Vec::len)) {
            offset += u16::try_from(length).expect("small items");
            index.extend(offset.to_be_bytes());
        }
        index.extend(items.concat());
        index
    }
    // 500 defaultWidthX
    let private = [28, 1, 0xF4, 20];
    // 100 0 rmoveto, 300 hlineto, 300 vlineto, -300 hlineto, endchar
    let square = vec![
        28, 0, 100, 28, 0, 0, 21, 28, 1, 44, 6, 28, 1, 44, 7, 28, 0xFE, 0xD4, 6, 14,
    ];
    let mut charstrings = vec![vec![14]];
    charstrings.resize(cids.len() + 1, square);
    let charstrings = index(&charstrings);
    let mut charset = vec![0];
    charset.extend(cids.iter().flat_map(|cid| cid.to_be_bytes()));
    let fd_select = vec![0; cids.len() + 2];

    let build = |offsets: [usize; 5]| {
        let [charset_at, select_at, charstrings_at, private_at, fonts_at] = offsets;
        // Strings 391 and 392 are the first two of the font itself.
        let top = dict(&[
            (&[391, 392, 0], &[12, 30]),
            (&[charset_at], &[15]),
            (&[select_at], &[12, 37]),
            (&[charstrings_at], &[17]),
            (&[fonts_at], &[12, 36]),
        ]);
        let mut font = vec![1, 0, 4, 4];
        font.extend(index(&[b"CidTest".to_vec()]));
        font.extend(index(&[top]));
        font.extend(index(&[b"Adobe".to_vec(), b"Identity".to_vec()]));
        font.extend([0, 0]);
        let fonts = index(&[dict(&[(&[private.len(), private_at], &[18])])]);
        let mut offsets = [0; 5];
        let parts = [
            &charset,
            &fd_select,
            &charstrings,
            &private.to_vec(),
            &fonts,
        ];
        for (offset, part) in offsets.iter_mut().zip(parts) {
            *offset = font.len();
            font.extend(part);
        }
        (font, offsets)
    };
    let (_, offsets) = build([0; 5]);
    build(offsets).0
}
