//! Builds small OpenType fonts out of the outlines of any font.
//!
//! Web browsers refuse Type 1 fonts and many damaged or restricted ones, and find glyphs by
//! character only. So every font is rebuilt with the glyphs in use, each under the character that
//! the page shows with it.

use rupdf_core::{Path, PathSegment, Point, Rect};
use rupdf_font::{Font, GlyphId, WritingMode};

/// Most characters in one font, so that a character map always fits its 16-bit size.
pub(crate) const MAX_GLYPHS: usize = 8000;
/// Standard strings in every CFF font; own strings come after them.
const STANDARD_STRINGS: u16 = 391;

/// Builds a font file with a glyph for each character. Characters without a glyph show nothing.
///
/// `glyphs` must be sorted by character and hold each only once, and at most [`MAX_GLYPHS`].
pub(crate) fn build(name: &str, font: &Font, glyphs: &[(char, Option<GlyphId>)]) -> Vec<u8> {
    let glyphs = &glyphs[..glyphs.len().min(MAX_GLYPHS)];
    let stated = font.units_per_em();
    let units = if stated.fract() == 0.0 && (16.0..=16_384.0).contains(&stated) {
        stated
    } else {
        1000.0
    };
    let shapes = glyphs.iter().map(|(character, id)| {
        let outline = id.and_then(|id| font.outline(id)).unwrap_or_default();
        let advance = id.map_or(0.0, |id| font.advance(id, WritingMode::Horizontal));
        (*character, Glyph::draw(&outline, advance.max(0.0), units))
    });
    let facts = Facts {
        name,
        units,
        ascent: font.ascent(),
        descent: font.descent(),
        is_bold: font.is_bold(),
        is_italic: font.is_italic(),
        is_monospace: font.is_monospace(),
    };
    write(&facts, shapes)
}

fn to_units(em: f32, units: f32) -> i16 {
    (em * units).round().clamp(-32_000.0, 32_000.0) as i16
}

/// What a font says about itself.
struct Facts<'a> {
    name: &'a str,
    /// Units per em.
    units: f32,
    ascent: f32,
    descent: f32,
    is_bold: bool,
    is_italic: bool,
    is_monospace: bool,
}

fn write(facts: &Facts<'_>, glyphs: impl Iterator<Item = (char, Glyph)>) -> Vec<u8> {
    let Facts {
        name,
        units,
        is_bold,
        is_italic,
        ..
    } = *facts;
    let to_units = |em: f32| to_units(em, units);
    // The first glyph stands for characters that the font does not have.
    let mut drawn = vec![Glyph::draw(&Path::new(), 0.0, units)];
    let mut characters = Vec::new();
    for (character, glyph) in glyphs {
        characters.push(u32::from(character));
        drawn.push(glyph);
    }
    let bounds = drawn.iter().fold([0; 4], |area: [i16; 4], glyph| {
        [
            area[0].min(glyph.bounds[0]),
            area[1].min(glyph.bounds[1]),
            area[2].max(glyph.bounds[2]),
            area[3].max(glyph.bounds[3]),
        ]
    });
    let widest = drawn.iter().map(|glyph| glyph.advance).max().unwrap_or(0);
    let count = drawn.len() as u16;
    let (ascent, descent) = (to_units(facts.ascent), to_units(facts.descent));
    let style = u16::from(is_bold) | u16::from(is_italic) << 1;

    let mut head = Bytes::default();
    head.u32(0x0001_0000).u32(0x0001_0000).u32(0);
    head.u32(0x5F0F_3CF5).u16(3).u16(units as u16);
    // No dates, so that the same page always gives the same file.
    head.u32(0).u32(0).u32(0).u32(0);
    for side in bounds {
        head.i16(side);
    }
    head.u16(style).u16(8).i16(2).u16(0).u16(0);

    let mut hhea = Bytes::default();
    hhea.u32(0x0001_0000).i16(ascent).i16(descent).u16(0);
    hhea.i16(widest).i16(bounds[0]).i16(0).i16(bounds[2]);
    hhea.u16(1).u16(0).u16(0);
    hhea.u32(0).u32(0).u16(0).u16(count);

    let mut hmtx = Bytes::default();
    for glyph in &drawn {
        hmtx.i16(glyph.advance).i16(glyph.bounds[0]);
    }

    let mut maxp = Bytes::default();
    maxp.u32(0x0000_5000).u16(count);

    let mut post = Bytes::default();
    post.u32(0x0003_0000).u32(0).i16(0).i16(0);
    post.u32(u32::from(facts.is_monospace));
    post.u32(0).u32(0).u32(0).u32(0);

    let tables = [
        (b"CFF ", cff(name, units, bounds, &drawn)),
        (
            b"OS/2",
            os2(&characters, (is_bold, is_italic), (ascent, descent), widest),
        ),
        (b"cmap", cmap(&characters)),
        (b"head", head.0),
        (b"hhea", hhea.0),
        (b"hmtx", hmtx.0),
        (b"maxp", maxp.0),
        (b"name", name_table(name, is_bold, is_italic)),
        (b"post", post.0),
    ];
    assemble(&tables)
}

/// Big-endian output.
#[derive(Default)]
struct Bytes(Vec<u8>);

impl Bytes {
    fn u8(&mut self, value: u8) -> &mut Self {
        self.0.push(value);
        self
    }

    fn u16(&mut self, value: u16) -> &mut Self {
        self.0.extend(value.to_be_bytes());
        self
    }

    fn i16(&mut self, value: i16) -> &mut Self {
        self.0.extend(value.to_be_bytes());
        self
    }

    fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend(value.to_be_bytes());
        self
    }

    fn raw(&mut self, value: &[u8]) -> &mut Self {
        self.0.extend_from_slice(value);
        self
    }
}

/// A glyph as a Type 2 charstring.
struct Glyph {
    code: Vec<u8>,
    advance: i16,
    /// Left, bottom, right, and top.
    bounds: [i16; 4],
}

/// Collects numbers for as many operators of one kind as the stack can hold.
struct Pen {
    code: Vec<u8>,
    at: (i32, i32),
    operator: u8,
    operands: Vec<i32>,
}

const LINE: u8 = 5;
const END: u8 = 14;
const MOVE: u8 = 21;
const CURVE: u8 = 8;
/// Numbers that an operator may take.
const STACK: usize = 48;

impl Pen {
    fn flush(&mut self) {
        if self.operands.is_empty() {
            return;
        }
        for operand in self.operands.drain(..) {
            push_number(&mut self.code, operand);
        }
        self.code.push(self.operator);
    }

    fn add(&mut self, operator: u8, points: &[(i32, i32)]) {
        let is_full = self.operands.len() + points.len() * 2 > STACK;
        if self.operator != operator || operator == MOVE || is_full {
            self.flush();
        }
        self.operator = operator;
        for point in points {
            self.operands.push(point.0 - self.at.0);
            self.operands.push(point.1 - self.at.1);
            self.at = *point;
        }
    }
}

impl Glyph {
    fn draw(outline: &Path, advance: f32, units: f32) -> Self {
        let advance = to_units(advance, units);
        // Steps between two points must fit 16 bits.
        let round = |v: f32| (v * units).round().clamp(-16_000.0, 16_000.0) as i32;
        let place = |point: Point| (round(point.x), round(point.y));
        let mut pen = Pen {
            code: Vec::new(),
            at: (0, 0),
            operator: 0,
            operands: Vec::new(),
        };
        // The width comes before everything else.
        push_number(&mut pen.code, i32::from(advance));
        let mut start = (0, 0);
        let mut is_closed = false;
        for segment in outline.segments() {
            // Outlines are always closed, so only going on from there needs a move.
            let was_closed = std::mem::replace(&mut is_closed, *segment == PathSegment::Close);
            if was_closed && !matches!(segment, PathSegment::MoveTo(_) | PathSegment::Close) {
                pen.add(MOVE, &[start]);
            }
            match *segment {
                PathSegment::MoveTo(point) => {
                    start = place(point);
                    pen.add(MOVE, &[start]);
                }
                PathSegment::LineTo(point) => pen.add(LINE, &[place(point)]),
                PathSegment::CurveTo(a, b, end) => {
                    pen.add(CURVE, &[place(a), place(b), place(end)]);
                }
                PathSegment::Close => {}
            }
        }
        pen.flush();
        pen.code.push(END);
        let area = outline.bounds();
        let area = if area.is_valid() && !outline.is_empty() {
            area
        } else {
            Rect::new(0.0, 0.0, 0.0, 0.0)
        };
        let bounds = [
            (area.x0 * units).floor(),
            (area.y0 * units).floor(),
            (area.x1 * units).ceil(),
            (area.y1 * units).ceil(),
        ];
        Self {
            code: pen.code,
            advance,
            bounds: bounds.map(|side| side.clamp(-16_000.0, 16_000.0) as i16),
        }
    }
}

/// Adds a number to a charstring. It must fit 16 bits.
fn push_number(code: &mut Vec<u8>, value: i32) {
    match value {
        -107..=107 => code.push((value + 139) as u8),
        108..=1131 => {
            let rest = value - 108;
            code.extend([(rest / 256 + 247) as u8, (rest % 256) as u8]);
        }
        -1131..=-108 => {
            let rest = -value - 108;
            code.extend([(rest / 256 + 251) as u8, (rest % 256) as u8]);
        }
        _ => {
            code.push(28);
            code.extend((value as i16).to_be_bytes());
        }
    }
}

/// Adds a number to a dictionary, always in five bytes.
fn push_long(dict: &mut Vec<u8>, value: usize) {
    dict.push(29);
    dict.extend((value as u32).to_be_bytes());
}

/// Adds a decimal fraction to a dictionary.
fn push_real(dict: &mut Vec<u8>, value: f64) {
    let mut nibbles: Vec<u8> = value
        .to_string()
        .bytes()
        .map(|byte| match byte {
            b'.' => 0xa,
            b'-' => 0xe,
            digit => digit.wrapping_sub(b'0') & 0xf,
        })
        .collect();
    nibbles.push(0xf);
    if nibbles.len() % 2 == 1 {
        nibbles.push(0xf);
    }
    dict.push(30);
    dict.extend(
        nibbles
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0] << 4 | pair[1]),
    );
}

/// Packs items into a CFF index.
fn index<'a>(items: impl ExactSizeIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut out = (items.len() as u16).to_be_bytes().to_vec();
    if items.len() == 0 {
        return out;
    }
    out.push(4);
    let mut data = Vec::new();
    out.extend(1_u32.to_be_bytes());
    for item in items {
        data.extend_from_slice(item);
        out.extend((data.len() as u32 + 1).to_be_bytes());
    }
    out.extend(data);
    out
}

fn cff(name: &str, units: f32, bounds: [i16; 4], glyphs: &[Glyph]) -> Vec<u8> {
    let names: Vec<String> = (1..glyphs.len())
        .map(|number| format!("g{number}"))
        .collect();
    let header = [1, 0, 4, 4];
    let name_index = index([name.as_bytes()].into_iter());
    let string_index = index(names.iter().map(String::as_bytes));
    let subroutines = index([].into_iter());
    // Default and nominal width 0.
    let private = [139, 20, 139, 21];
    let charstrings = index(glyphs.iter().map(|glyph| glyph.code.as_slice()));
    let mut charset = vec![2];
    if glyphs.len() > 1 {
        charset.extend(STANDARD_STRINGS.to_be_bytes());
        charset.extend((glyphs.len() as u16 - 2).to_be_bytes());
    }

    let dict = |charset_at: usize, charstrings_at: usize, private_at: usize| {
        let mut dict = Vec::new();
        if units != 1000.0 {
            let scale = 1.0 / f64::from(units);
            for value in [scale, 0.0, 0.0, scale, 0.0, 0.0] {
                push_real(&mut dict, value);
            }
            dict.extend([12, 7]);
        }
        for side in bounds {
            // Numbers in charstrings and dictionaries look the same.
            push_number(&mut dict, i32::from(side));
        }
        dict.push(5);
        push_long(&mut dict, charset_at);
        dict.push(15);
        push_long(&mut dict, charstrings_at);
        dict.push(17);
        push_long(&mut dict, private.len());
        push_long(&mut dict, private_at);
        dict.push(18);
        index([dict.as_slice()].into_iter())
    };
    // Offsets always take the same room, so the first try gives the final size.
    let start = header.len()
        + name_index.len()
        + dict(0, 0, 0).len()
        + string_index.len()
        + subroutines.len();
    let private_at = start + charset.len();
    let dict = dict(start, private_at + private.len(), private_at);
    [
        &header[..],
        &name_index,
        &dict,
        &string_index,
        &subroutines,
        &charset,
        &private,
        &charstrings,
    ]
    .concat()
}

/// Runs of neighboring characters: first, last, and the glyph of the first.
fn runs(characters: &[u32]) -> Vec<(u32, u32, u32)> {
    let mut runs: Vec<(u32, u32, u32)> = Vec::new();
    for (&character, glyph) in characters.iter().zip(1..) {
        match runs.last_mut() {
            Some((_, last, _)) if *last + 1 == character => *last = character,
            _ => runs.push((character, character, glyph)),
        }
    }
    runs
}

fn cmap(characters: &[u32]) -> Vec<u8> {
    let all = runs(characters);
    let mut short: Vec<(u16, u16, u16)> = Vec::new();
    for (first, last, glyph) in &all {
        if let Ok(first) = u16::try_from(*first)
            && first < u16::MAX
        {
            let last = u16::try_from(*last)
                .unwrap_or(u16::MAX - 1)
                .min(u16::MAX - 1);
            short.push((first, last, (*glyph as u16).wrapping_sub(first)));
        }
    }
    short.push((u16::MAX, u16::MAX, 1));

    let mut table = Bytes::default();
    let count = short.len() as u16;
    let length = 16 + 8 * count;
    // Two maps for Windows: the first 65,536 characters, and all of them.
    table.u16(0).u16(2);
    table.u16(3).u16(1).u32(20);
    table.u16(3).u16(10).u32(20 + u32::from(length));

    let step = 1_u16 << count.ilog2();
    table.u16(4).u16(length).u16(0).u16(count * 2);
    table.u16(step * 2).u16(count.ilog2() as u16);
    table.u16((count - step) * 2);
    for (_, last, _) in &short {
        table.u16(*last);
    }
    table.u16(0);
    for (first, _, _) in &short {
        table.u16(*first);
    }
    for (_, _, delta) in &short {
        table.u16(*delta);
    }
    for _ in &short {
        table.u16(0);
    }

    let count = all.len() as u32;
    table.u16(12).u16(0).u32(16 + 12 * count).u32(0).u32(count);
    for (first, last, glyph) in all {
        table.u32(first).u32(last).u32(glyph);
    }
    table.0
}

fn os2(
    characters: &[u32],
    (is_bold, is_italic): (bool, bool),
    (ascent, descent): (i16, i16),
    widest: i16,
) -> Vec<u8> {
    let code = |code: Option<&u32>| code.map_or(0, |code| u16::try_from(*code).unwrap_or(u16::MAX));
    let mut table = Bytes::default();
    table.u16(4).i16(widest);
    table.u16(if is_bold { 700 } else { 400 }).u16(5).u16(0);
    // Sizes and positions of subscripts, superscripts, and strikeout, then the family class.
    for _ in 0..11 {
        table.u16(0);
    }
    // Panose numbers, and Unicode ranges.
    table.raw(&[0; 26]).raw(b"RuPD");
    table.u16(match (is_bold, is_italic) {
        (false, false) => 0x40,
        _ => u16::from(is_italic) | u16::from(is_bold) << 5,
    });
    table
        .u16(code(characters.first()))
        .u16(code(characters.last()));
    table.i16(ascent).i16(descent).u16(0);
    table.u16(ascent.unsigned_abs()).u16(descent.unsigned_abs());
    table.u32(0).u32(0).u16(0).u16(0).u16(0).u16(32).u16(0);
    table.0
}

fn name_table(name: &str, is_bold: bool, is_italic: bool) -> Vec<u8> {
    let style = match (is_bold, is_italic) {
        (false, false) => "Regular",
        (true, false) => "Bold",
        (false, true) => "Italic",
        (true, true) => "Bold Italic",
    };
    let names = [
        (1, name),
        (2, style),
        (3, name),
        (4, name),
        (5, "Version 1.0"),
        (6, name),
    ];
    let mut table = Bytes::default();
    let mut text: Vec<u8> = Vec::new();
    table.u16(0).u16(names.len() as u16);
    table.u16(6 + 12 * names.len() as u16);
    for (number, value) in names {
        let start = text.len();
        text.extend(value.encode_utf16().flat_map(u16::to_be_bytes));
        // Windows, Unicode, American English.
        table.u16(3).u16(1).u16(0x409).u16(number);
        table.u16((text.len() - start) as u16).u16(start as u16);
    }
    table.raw(&text);
    table.0
}

fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0, |sum: u32, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// Joins tables, which must be sorted by name, to a font file.
fn assemble(tables: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let count = tables.len() as u16;
    let step = 1_u16 << count.ilog2();
    let mut out = Bytes::default();
    out.raw(b"OTTO").u16(count).u16(step * 16);
    out.u16(count.ilog2() as u16).u16((count - step) * 16);
    let mut offset = 12 + 16 * tables.len();
    let mut head = 0;
    for (tag, data) in tables {
        if *tag == b"head" {
            head = offset;
        }
        out.raw(*tag).u32(checksum(data));
        out.u32(offset as u32).u32(data.len() as u32);
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in tables {
        out.raw(data);
        while out.0.len() % 4 != 0 {
            out.u8(0);
        }
    }
    let mut file = out.0;
    let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(checksum(&file));
    if let Some(field) = file.get_mut(head + 8..head + 12) {
        field.copy_from_slice(&adjustment.to_be_bytes());
    }
    file
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use super::*;

    /// A font whose glyphs are squares of half an em, each 0.6 em wide.
    pub(crate) fn squares(name: &str, units: f32, characters: &str) -> Font {
        let facts = Facts {
            name,
            units,
            ascent: 0.8,
            descent: -0.2,
            is_bold: false,
            is_italic: false,
            is_monospace: false,
        };
        let mut square = Path::new();
        square.rect(Rect::new(0.0, 0.0, 0.5, 0.5));
        let glyphs = characters.chars().map(|c| {
            let outline = if c == ' ' {
                Path::new()
            } else {
                square.clone()
            };
            (c, Glyph::draw(&outline, 0.6, units))
        });
        Font::from_bytes(Arc::from(write(&facts, glyphs)), 0).expect("a sound font")
    }

    /// A proportional test font whose `'i'` and `'M'` have different widths so `rupdf-font` does
    /// not classify it as monospace.
    pub(crate) fn proportional(name: &str, units: f32, characters: &str) -> Font {
        let facts = Facts {
            name,
            units,
            ascent: 0.8,
            descent: -0.2,
            is_bold: false,
            is_italic: false,
            is_monospace: false,
        };
        let mut square = Path::new();
        square.rect(Rect::new(0.0, 0.0, 0.5, 0.5));
        let glyphs = characters.chars().map(|c| {
            let width = match c {
                'i' | 'l' => 0.3,
                'M' | 'W' => 0.8,
                _ => 0.6,
            };
            let outline = if c == ' ' {
                Path::new()
            } else {
                square.clone()
            };
            (c, Glyph::draw(&outline, width, units))
        });
        Font::from_bytes(Arc::from(write(&facts, glyphs)), 0).expect("a sound font")
    }

    #[test]
    fn fonts_read_back() {
        assert!(!proportional("Prop", 1000.0, " iM").is_monospace());
        for units in [1000.0, 2048.0] {
            let font = squares("Squares", units, " Az\u{4e00}\u{4e01}\u{1f600}");
            assert_eq!(font.name(), "Squares");
            assert!((font.ascent() - 0.8).abs() < 0.001);
            for (c, number) in [(' ', 1), ('A', 2), ('\u{4e01}', 5), ('\u{1f600}', 6)] {
                assert_eq!(font.glyph_for_char(c), Some(GlyphId(number)), "{c:?}");
            }
            assert_eq!(font.glyph_for_char('B'), None);
            let advance = font.advance(GlyphId(2), WritingMode::Horizontal);
            assert!((advance - 0.6).abs() < 0.001);
            let bounds = font.glyph_bounds(GlyphId(2));
            assert!((bounds.x1 - 0.5).abs() < 0.001 && (bounds.y1 - 0.5).abs() < 0.001);
        }
    }

    #[test]
    fn glyphs_can_stand_for_other_characters() {
        let font = squares("Squares", 1000.0, "AB");
        let glyphs = [('\u{e000}', Some(GlyphId(2))), ('\u{e001}', None)];
        let file = build("Subset", &font, &glyphs);
        assert_eq!(file, build("Subset", &font, &glyphs));
        let subset = Font::from_bytes(file.into(), 0).expect("a sound font");
        assert_eq!(subset.glyph_count(), 3);
        let bounds = subset.glyph_bounds(GlyphId(1));
        assert!((bounds.x1 - 0.5).abs() < 0.001);
        assert_eq!(subset.advance(GlyphId(2), WritingMode::Horizontal), 0.0);
    }

    #[test]
    fn curves_and_large_steps_survive() {
        let mut path = Path::new();
        path.move_to(Point::new(-1.0, 0.25));
        for i in 0..20 {
            let x = i as f32 * 0.5;
            path.curve_to(
                Point::new(x, 0.0),
                Point::new(x + 0.1, 1.5),
                Point::new(x + 0.3, 0.25),
            );
        }
        path.close();
        let facts = Facts {
            name: "Curves",
            units: 1000.0,
            ascent: 1.0,
            descent: 0.0,
            is_bold: true,
            is_italic: true,
            is_monospace: true,
        };
        let glyph = Glyph::draw(&path, 1.0, 1000.0);
        let file = write(&facts, [('x', glyph)].into_iter());
        let font = Font::from_bytes(file.into(), 0).expect("a sound font");
        let read = font.outline(GlyphId(1)).expect("an outline").bounds();
        let want = path.bounds();
        assert!((read.x0 - want.x0).abs() < 0.002 && (read.x1 - want.x1).abs() < 0.002);
        assert!((read.y0 - want.y0).abs() < 0.002 && (read.y1 - want.y1).abs() < 0.002);
        assert!(font.is_bold() && font.is_italic());
    }
}
