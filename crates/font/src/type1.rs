//! Type 1 font programs.
//!
//! [`Type1Font`] reads the text (PFA) and binary (PFB) forms and the bare form that PDF files
//! embed. The parser is ours, because embedded fonts are often damaged in ways that strict
//! parsers refuse. Charstrings run in the interpreter of the `read-fonts` crate, which handles
//! flex, hint replacement, accented characters, multiple masters, and limits on depth and time.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

use read_fonts::model::Error as GlyphError;
use read_fonts::ps::charstring::{self, CharstringContext, CharstringKind, CommandSink};
use read_fonts::types::Fixed;
use rupdf_core::{Matrix, Path, PathSegment, Point, Rect};

use crate::FontError;
use crate::cmap::lexer::{self, Lexer, Token};
use crate::encoding::{BaseEncoding, Encoding};

/// The key that encrypts the private part of the file, from the Type 1 specification.
const PRIVATE_KEY: u16 = 55665;

/// The key that encrypts charstrings and subroutines, from the Type 1 specification.
const CHARSTRING_KEY: u16 = 4330;

/// How many random bytes start the private part.
const PRIVATE_PADDING: usize = 4;

/// The size of the array that multiple master fonts compute in. Real fonts use fewer than 40.
const BUILD_CHAR_LEN: usize = 64;

/// The most numbers read from one array. A weight vector has at most 16.
const MAX_ARRAY: usize = 16;

/// The differences between `ISOLatin1Encoding` in `PostScript` and ISO 8859-1.
const ISO_LATIN_1_CHANGES: [(u8, &str); 17] = [
    (0x27, "quoteright"),
    (0x2D, "minus"),
    (0x60, "quoteleft"),
    (0x90, "dotlessi"),
    (0x91, "grave"),
    (0x92, "acute"),
    (0x93, "circumflex"),
    (0x94, "tilde"),
    (0x95, "macron"),
    (0x96, "breve"),
    (0x97, "dotaccent"),
    (0x98, "dieresis"),
    (0x9A, "ring"),
    (0x9B, "cedilla"),
    (0x9D, "hungarumlaut"),
    (0x9E, "ogonek"),
    (0x9F, "caron"),
];

/// A parsed Type 1 font.
///
/// Glyph 0 is always `.notdef`; an empty one is added if the font has none. The other glyphs
/// keep the order of the file. Coordinates are in font units, with y pointing up.
#[derive(Clone)]
pub struct Type1Font {
    name: String,
    /// From charstring coordinates to font units. The identity for almost every font.
    matrix: Matrix,
    units_per_em: f32,
    bbox: Rect,
    encoding: Encoding,
    weights: Vec<Fixed>,
    subroutines: HashMap<u32, Vec<u8>>,
    glyphs: Vec<Glyph>,
    glyph_indices: HashMap<String, u32>,
}

#[derive(Clone)]
struct Glyph {
    name: String,
    charstring: Vec<u8>,
}

impl fmt::Debug for Type1Font {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Type1Font")
            .field("name", &self.name)
            .field("glyphs", &self.glyphs.len())
            .field("units_per_em", &self.units_per_em)
            .finish_non_exhaustive()
    }
}

impl Type1Font {
    /// Parses a font program in PFA, PFB, or embedded form.
    ///
    /// Damaged entries are skipped, and a font that is cut short keeps the glyphs before the cut.
    ///
    /// # Errors
    ///
    /// Returns [`FontError::Corrupt`] if the data contains no glyphs.
    pub fn parse(data: &[u8]) -> Result<Self, FontError> {
        let data = strip_segment_headers(data);
        let start = find_encrypted_part(&data).unwrap_or(data.len());
        let (clear, encrypted) = data.split_at(start);
        let decrypted = decrypt(&to_binary(encrypted), PRIVATE_KEY, PRIVATE_PADDING);
        let mut reader = Reader::default();
        reader.read(clear);
        reader.read(&decrypted);
        if reader.glyphs.is_empty() {
            // Some producers leave the private part unencrypted.
            reader.read(encrypted);
        }
        reader.finish()
    }

    /// Returns the number of glyphs, including `.notdef`.
    #[must_use]
    pub fn glyph_count(&self) -> u32 {
        u32::try_from(self.glyphs.len()).unwrap_or(u32::MAX)
    }

    /// Returns the name of a glyph.
    #[must_use]
    pub fn glyph_name(&self, glyph: u32) -> Option<&str> {
        self.glyph(glyph).map(|glyph| &*glyph.name)
    }

    /// Returns the glyph called `name`.
    #[must_use]
    pub fn glyph_index(&self, name: &str) -> Option<u32> {
        self.glyph_indices.get(name).copied()
    }

    /// Returns the outline of a glyph, which is empty for a space.
    ///
    /// If the charstring is damaged, the part before the damage is returned. The result is
    /// `None` if there is no such glyph or nothing of it can be drawn.
    #[must_use]
    pub fn outline(&self, glyph: u32) -> Option<Path> {
        let glyph = self.glyph(glyph)?;
        let mut pen = Pen {
            path: Path::new(),
            matrix: self.matrix,
            is_open: false,
        };
        let result = charstring::evaluate(&Program(self), None, &glyph.charstring, &mut pen);
        if result.is_err() {
            if pen.path.segments().is_empty() {
                return None;
            }
            if pen.is_open {
                pen.close();
            }
        }
        Some(pen.path)
    }

    /// Returns the advance width of a glyph, or 0 if it has none.
    #[must_use]
    pub fn advance(&self, glyph: u32) -> f32 {
        self.glyph(glyph)
            .and_then(|glyph| {
                charstring::evaluate_width(&Program(self), None, &glyph.charstring).ok()?
            })
            .map_or(0.0, |width| width.to_f32() * self.matrix.a)
    }

    /// Returns how many font units make one em, usually 1000.
    #[must_use]
    pub fn units_per_em(&self) -> f32 {
        self.units_per_em
    }

    /// Returns the glyph name that the font's own encoding gives `code`.
    #[must_use]
    pub fn encoding(&self, code: u8) -> Option<&str> {
        self.encoding.name(code)
    }

    /// Returns the `PostScript` name, which is empty if the font does not state it.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the bounding box that the font states, which is empty if it does not.
    #[must_use]
    pub fn bbox(&self) -> Rect {
        self.bbox
    }

    fn glyph(&self, glyph: u32) -> Option<&Glyph> {
        self.glyphs.get(usize::try_from(glyph).ok()?)
    }
}

/// Gives the charstring interpreter access to a font.
struct Program<'a>(&'a Type1Font);

impl CharstringContext for Program<'_> {
    fn kind(&self) -> CharstringKind {
        CharstringKind::Type1
    }

    fn seac_components(&self, base_code: i32, accent_code: i32) -> Result<[&[u8]; 2], GlyphError> {
        let component = |code: i32| {
            let name = BaseEncoding::Standard.name(u8::try_from(code).ok()?)?;
            let glyph = self.0.glyph(self.0.glyph_index(name)?)?;
            Some(&*glyph.charstring)
        };
        match (component(base_code), component(accent_code)) {
            (Some(base), Some(accent)) => Ok([base, accent]),
            _ => Err(GlyphError::MissingResource),
        }
    }

    fn global_subr(&self, _index: i32) -> Result<&[u8], GlyphError> {
        Err(GlyphError::MissingResource)
    }

    fn subr(&self, index: i32) -> Result<&[u8], GlyphError> {
        u32::try_from(index)
            .ok()
            .and_then(|index| self.0.subroutines.get(&index))
            .map(Vec::as_slice)
            .ok_or(GlyphError::MissingResource)
    }

    fn weight_vector(&self) -> &[Fixed] {
        &self.0.weights
    }

    fn build_char_len(&self) -> usize {
        BUILD_CHAR_LEN
    }
}

/// Collects drawing commands into a path in font units.
struct Pen {
    path: Path,
    matrix: Matrix,
    is_open: bool,
}

impl Pen {
    fn point(&self, x: Fixed, y: Fixed) -> Point {
        self.matrix
            .transform_point(Point::new(x.to_f32(), y.to_f32()))
    }
}

impl CommandSink for Pen {
    fn move_to(&mut self, x: Fixed, y: Fixed) {
        self.path.push(PathSegment::MoveTo(self.point(x, y)));
        self.is_open = true;
    }

    fn line_to(&mut self, x: Fixed, y: Fixed) {
        self.path.push(PathSegment::LineTo(self.point(x, y)));
    }

    fn curve_to(&mut self, cx0: Fixed, cy0: Fixed, cx1: Fixed, cy1: Fixed, x: Fixed, y: Fixed) {
        self.path.push(PathSegment::CurveTo(
            self.point(cx0, cy0),
            self.point(cx1, cy1),
            self.point(x, y),
        ));
    }

    fn close(&mut self) {
        self.path.push(PathSegment::Close);
        self.is_open = false;
    }
}

/// Collects the entries of a font program, still encrypted.
#[derive(Default)]
struct Reader<'a> {
    name: Option<String>,
    matrix: Option<[f64; 6]>,
    bbox: Option<[f64; 4]>,
    encoding: Option<Encoding>,
    weights: Vec<Fixed>,
    /// How many random bytes start each charstring. Negative if they are not encrypted.
    padding: Option<i64>,
    subroutines: HashMap<u32, &'a [u8]>,
    glyphs: Vec<(&'a [u8], &'a [u8])>,
}

impl<'a> Reader<'a> {
    /// Reads the entries this crate needs. The first good copy of each entry is kept.
    fn read(&mut self, data: &'a [u8]) {
        let mut lexer = Lexer::new(data);
        while let Some(token) = lexer.next() {
            let Token::Name(key) = token else { continue };
            let start = lexer.offset();
            let value = match key {
                b"FontName" if self.name.is_none() => self.read_name(&mut lexer),
                b"FontMatrix" if self.matrix.is_none() => {
                    read_numbers(&mut lexer).and_then(|numbers| {
                        self.matrix = Some(numbers.try_into().ok()?);
                        Some(())
                    })
                }
                b"FontBBox" if self.bbox.is_none() => {
                    read_numbers(&mut lexer).and_then(|numbers| {
                        self.bbox = Some(numbers.try_into().ok()?);
                        Some(())
                    })
                }
                b"WeightVector" if self.weights.is_empty() => {
                    read_numbers(&mut lexer).map(|numbers| {
                        self.weights = numbers.into_iter().map(Fixed::from_f64).collect();
                    })
                }
                b"Encoding" if self.encoding.is_none() => {
                    read_encoding(&mut lexer).map(|encoding| self.encoding = Some(encoding))
                }
                b"lenIV" if self.padding.is_none() => match lexer.next() {
                    Some(Token::Int(padding)) => {
                        self.padding = Some(padding);
                        Some(())
                    }
                    _ => None,
                },
                b"Subrs" if self.subroutines.is_empty() => self.read_subroutines(&mut lexer),
                b"CharStrings" if self.glyphs.is_empty() => self.read_glyphs(&mut lexer),
                _ => Some(()),
            };
            if value.is_none() {
                lexer.seek(start);
            }
        }
    }

    fn read_name(&mut self, lexer: &mut Lexer<'a>) -> Option<()> {
        self.name = match lexer.next()? {
            Token::Name(name) => Some(decode_name(name)),
            Token::Str(name) => Some(decode_name(&name)),
            _ => return None,
        };
        Some(())
    }

    /// Reads `dup <number> <length> RD <bytes> NP` entries up to the next name.
    fn read_subroutines(&mut self, lexer: &mut Lexer<'a>) -> Option<()> {
        let Token::Int(_) = lexer.next()? else {
            return None;
        };
        loop {
            let start = lexer.offset();
            match lexer.next() {
                None => return Some(()),
                Some(Token::Name(_)) => {
                    lexer.seek(start);
                    return Some(());
                }
                Some(Token::Word(b"dup")) => {
                    let start = lexer.offset();
                    let Some(Token::Int(index)) = lexer.next() else {
                        lexer.seek(start);
                        continue;
                    };
                    match (u32::try_from(index), read_binary(lexer)) {
                        (Ok(index), Some(bytes)) => {
                            self.subroutines.entry(index).or_insert(bytes);
                        }
                        (_, None) => lexer.seek(start),
                        (Err(_), Some(_)) => {}
                    }
                }
                Some(_) => {}
            }
        }
    }

    /// Reads `/<name> <length> RD <bytes> ND` entries up to `end`.
    fn read_glyphs(&mut self, lexer: &mut Lexer<'a>) -> Option<()> {
        let Token::Int(_) = lexer.next()? else {
            return None;
        };
        loop {
            match lexer.next() {
                None => return Some(()),
                Some(Token::Word(b"end")) if !self.glyphs.is_empty() => return Some(()),
                Some(Token::Name(name)) => {
                    let start = lexer.offset();
                    match read_binary(lexer) {
                        Some(bytes) => self.glyphs.push((name, bytes)),
                        None => lexer.seek(start),
                    }
                }
                Some(_) => {}
            }
        }
    }

    fn finish(self) -> Result<Type1Font, FontError> {
        if self.glyphs.is_empty() {
            return Err(FontError::Corrupt("no glyphs in the Type 1 font"));
        }
        let padding = self.padding.unwrap_or(4);
        let decode = |bytes: &[u8]| match usize::try_from(padding) {
            Ok(padding) => decrypt(bytes, CHARSTRING_KEY, padding),
            Err(_) => bytes.to_vec(),
        };
        let mut glyphs: Vec<Glyph> = Vec::with_capacity(self.glyphs.len() + 1);
        for (name, bytes) in self.glyphs {
            glyphs.push(Glyph {
                name: decode_name(name),
                charstring: decode(bytes),
            });
        }
        match glyphs.iter().position(|glyph| glyph.name == ".notdef") {
            Some(index) => {
                let notdef = glyphs.remove(index);
                glyphs.insert(0, notdef);
            }
            None => glyphs.insert(
                0,
                Glyph {
                    name: ".notdef".to_owned(),
                    // 0 0 hsbw endchar
                    charstring: vec![139, 139, 13, 14],
                },
            ),
        }
        let mut glyph_indices = HashMap::with_capacity(glyphs.len());
        for (index, glyph) in (0..).zip(&glyphs) {
            glyph_indices.entry(glyph.name.clone()).or_insert(index);
        }
        let (matrix, units_per_em) = self
            .matrix
            .and_then(normalize_matrix)
            .unwrap_or((Matrix::IDENTITY, 1000.0));
        let bbox = self.bbox.map_or_else(Rect::default, |[x0, y0, x1, y1]| {
            matrix.transform_rect(Rect::new(x0 as f32, y0 as f32, x1 as f32, y1 as f32))
        });
        Ok(Type1Font {
            name: self.name.unwrap_or_default(),
            matrix,
            units_per_em,
            bbox,
            encoding: self.encoding.unwrap_or_default(),
            weights: self.weights,
            subroutines: self
                .subroutines
                .into_iter()
                .map(|(index, bytes)| (index, decode(bytes)))
                .collect(),
            glyphs,
            glyph_indices,
        })
    }
}

/// Splits a font matrix into the units per em and what is left after scaling by them.
fn normalize_matrix(matrix: [f64; 6]) -> Option<(Matrix, f32)> {
    let [a, _, _, d, ..] = matrix;
    let scale = if d == 0.0 { a.abs() } else { d.abs() };
    let units_per_em = 1.0 / scale;
    let [a, b, c, d, e, f] = matrix.map(|value| (value * units_per_em) as f32);
    let is_usable = [a, b, c, d, e, f, units_per_em as f32]
        .iter()
        .all(|value| value.is_finite())
        && a * d - b * c != 0.0;
    is_usable.then_some((Matrix { a, b, c, d, e, f }, units_per_em as f32))
}

/// Reads an array of numbers in brackets or braces. Nested arrays are refused.
fn read_numbers(lexer: &mut Lexer<'_>) -> Option<Vec<f64>> {
    let Token::Word(b"[" | b"{") = lexer.next()? else {
        return None;
    };
    let mut numbers = Vec::new();
    loop {
        match lexer.next()? {
            Token::Int(number) => numbers.push(number as f64),
            Token::Real(number) => numbers.push(number),
            Token::Word(b"]" | b"}") => return Some(numbers),
            _ => return None,
        }
        if numbers.len() > MAX_ARRAY {
            return None;
        }
    }
}

fn read_encoding(lexer: &mut Lexer<'_>) -> Option<Encoding> {
    let mut encoding = Encoding::default();
    match lexer.next()? {
        Token::Word(b"StandardEncoding") => {
            return Some(Encoding::new(Some(BaseEncoding::Standard)));
        }
        Token::Word(b"ISOLatin1Encoding") => {
            let mut encoding = Encoding::new(Some(BaseEncoding::Iso8859_1));
            for (code, name) in ISO_LATIN_1_CHANGES {
                encoding.set_difference(code, name);
            }
            return Some(encoding);
        }
        // `[ /name /name ... ]`
        Token::Word(b"[") => {
            for code in 0..=u8::MAX {
                let Some(Token::Name(name)) = lexer.next() else {
                    break;
                };
                set_name(&mut encoding, code, name);
            }
        }
        // `256 array ... dup <code> /<name> put ... def`
        Token::Int(_) => loop {
            match lexer.next() {
                None | Some(Token::Word(b"def" | b"readonly")) => break,
                Some(Token::Word(b"dup")) => {
                    let start = lexer.offset();
                    match (lexer.next(), lexer.next()) {
                        (Some(Token::Int(code)), Some(Token::Name(name))) => {
                            if let Ok(code) = u8::try_from(code) {
                                set_name(&mut encoding, code, name);
                            }
                        }
                        _ => lexer.seek(start),
                    }
                }
                Some(_) => {}
            }
        },
        _ => return None,
    }
    Some(encoding)
}

fn set_name(encoding: &mut Encoding, code: u8, name: &[u8]) {
    if name != b".notdef" {
        encoding.set_difference(code, &decode_name(name));
    }
}

/// Reads `<length> RD <bytes>`. Fonts choose their own name for the `RD` operator.
fn read_binary<'a>(lexer: &mut Lexer<'a>) -> Option<&'a [u8]> {
    let Token::Int(len) = lexer.next()? else {
        return None;
    };
    let Token::Word(_) = lexer.next()? else {
        return None;
    };
    let len = usize::try_from(len).ok()?;
    // Exactly one space separates the operator from the bytes.
    lexer.take_bytes(1);
    Some(lexer.take_bytes(len))
}

/// Names are ASCII by the specification. Other bytes are read as Latin-1, so none are lost.
fn decode_name(name: &[u8]) -> String {
    match std::str::from_utf8(name) {
        Ok(name) => name.to_owned(),
        Err(_) => name.iter().copied().map(char::from).collect(),
    }
}

/// Joins the segments of a PFB file. Other data is returned unchanged.
fn strip_segment_headers(data: &[u8]) -> Cow<'_, [u8]> {
    if data.first() != Some(&0x80) {
        return Cow::Borrowed(data);
    }
    let mut joined = Vec::with_capacity(data.len());
    let mut rest = data;
    while let [0x80, 1 | 2, a, b, c, d, tail @ ..] = rest {
        let len = u32::from_le_bytes([*a, *b, *c, *d]);
        let len = usize::try_from(len).unwrap_or(usize::MAX).min(tail.len());
        let (segment, after) = tail.split_at(len);
        joined.extend_from_slice(segment);
        rest = after;
    }
    // Without an end marker the last length was wrong, so the rest belongs to the font.
    if !rest.starts_with(&[0x80, 3]) {
        joined.extend_from_slice(rest);
    }
    Cow::Owned(joined)
}

/// Finds the first byte after the `eexec` operator and its white space.
fn find_encrypted_part(data: &[u8]) -> Option<usize> {
    const OPERATOR: &[u8] = b"eexec";
    let is_line_end = |b: &u8| matches!(b, b'\n' | b'\r');
    let mut line_start = 0;
    // Comments may mention the operator, so look at each line up to its comment.
    for line in data.split_inclusive(is_line_end) {
        let code = line.split(|&b| b == b'%').next().unwrap_or_default();
        let found = code.windows(OPERATOR.len()).position(|w| w == OPERATOR);
        if let Some(found) = found {
            let before = found.checked_sub(1).and_then(|i| line.get(i));
            let end = found + OPERATOR.len();
            let is_whole_word = before.is_none_or(|&b| lexer::is_space(b))
                && line.get(end).is_none_or(|&b| lexer::is_space(b));
            if is_whole_word {
                let rest = data.get(line_start + end..)?;
                let spaces = rest
                    .iter()
                    .take_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                    .count();
                return Some(line_start + end + spaces);
            }
        }
        line_start += line.len();
    }
    None
}

/// Converts the private part to bytes if it is written in hexadecimal digits.
fn to_binary(encrypted: &[u8]) -> Cow<'_, [u8]> {
    let is_hex = encrypted
        .get(..4)
        .is_some_and(|start| start.iter().all(u8::is_ascii_hexdigit));
    if !is_hex {
        return Cow::Borrowed(encrypted);
    }
    let digits: Vec<u8> = encrypted
        .iter()
        .take_while(|b| b.is_ascii_hexdigit() || lexer::is_space(**b))
        .filter_map(|&b| lexer::hex_value(b))
        .collect();
    Cow::Owned(lexer::join_hex(&digits))
}

/// Decrypts bytes and drops the random ones at the start.
fn decrypt(bytes: &[u8], mut key: u16, padding: usize) -> Vec<u8> {
    bytes
        .iter()
        .map(|&cipher| {
            let plain = cipher ^ key.to_be_bytes()[0];
            key = u16::from(cipher)
                .wrapping_add(key)
                .wrapping_mul(52845)
                .wrapping_add(22719);
            plain
        })
        .skip(padding)
        .collect()
}

/// A Type 1 font program in the form that a PDF `/FontFile` stream needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbeddedType1 {
    /// The clear text, the encrypted part in binary, and the zeros at the end.
    pub data: Vec<u8>,
    /// The sizes of the three parts, for `/Length1`, `/Length2`, and `/Length3`.
    pub lengths: [usize; 3],
}

impl EmbeddedType1 {
    /// Converts a PFA or PFB file.
    ///
    /// # Errors
    ///
    /// Returns [`FontError::Corrupt`] if the font has no encrypted part.
    pub fn from_font(data: &[u8]) -> Result<Self, FontError> {
        let data = strip_segment_headers(data);
        let start = find_encrypted_part(&data)
            .ok_or(FontError::Corrupt("no encrypted part in the Type 1 font"))?;
        let (clear, rest) = data.split_at(start);
        let (encrypted, trailer) = rest.split_at(find_trailer(rest));
        let encrypted = to_binary(encrypted);
        Ok(Self {
            lengths: [clear.len(), encrypted.len(), trailer.len()],
            data: [clear, &*encrypted, trailer].concat(),
        })
    }
}

/// Finds the 512 zeros and `cleartomark` that end the file. Returns the length if there are none.
fn find_trailer(data: &[u8]) -> usize {
    const OPERATOR: &[u8] = b"cleartomark";
    let Some(mut start) = data
        .windows(OPERATOR.len())
        .rposition(|window| window == OPERATOR)
    else {
        return data.len();
    };
    let mut zeros = 0;
    while let Some(previous) = start.checked_sub(1) {
        match data.get(previous) {
            Some(b'0') if zeros < 512 => zeros += 1,
            Some(&b) if zeros < 512 && lexer::is_space(b) => {}
            _ => break,
        }
        start = previous;
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encrypt(plain: &[u8], mut key: u16, padding: usize) -> Vec<u8> {
        std::iter::repeat_n(&0, padding)
            .chain(plain)
            .map(|&plain| {
                let cipher = plain ^ key.to_be_bytes()[0];
                key = u16::from(cipher)
                    .wrapping_add(key)
                    .wrapping_mul(52845)
                    .wrapping_add(22719);
                cipher
            })
            .collect()
    }

    /// Assembles a charstring from a readable list of numbers and operators.
    fn assemble(source: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for word in source.split_ascii_whitespace() {
            let operator: &[u8] = match word {
                "vstem" => &[3],
                "rlineto" => &[5],
                "closepath" => &[9],
                "callsubr" => &[10],
                "return" => &[11],
                "hsbw" => &[13],
                "endchar" => &[14],
                "rmoveto" => &[21],
                "seac" => &[12, 6],
                "div" => &[12, 12],
                "callothersubr" => &[12, 16],
                "pop" => &[12, 17],
                "setcurrentpoint" => &[12, 33],
                number => {
                    let number: i32 = number.parse().unwrap();
                    if (-107..=107).contains(&number) {
                        out.push(u8::try_from(number + 139).unwrap());
                    } else {
                        out.push(255);
                        out.extend(number.to_be_bytes());
                    }
                    continue;
                }
            };
            out.extend(operator);
        }
        out
    }

    const CLEAR: &str = "%!PS-AdobeFont-1.0: Test\n% not here: eexec \n\
        /FontName /Test def\n/FontMatrix [0.001 0 0 0.001 0 0] readonly def\n\
        /FontBBox {-10 -20 1000 900} readonly def\n\
        /Encoding 256 array\n0 1 255 {1 index exch /.notdef put} for\n\
        dup 65 /A put\ndup 8#102 /B put\nreadonly def\ncurrentfile eexec\n";

    /// Builds the private part with the usual subroutines.
    fn private(padding: i64) -> Vec<u8> {
        let encode = |source: &str| match usize::try_from(padding) {
            Ok(padding) => encrypt(&assemble(source), CHARSTRING_KEY, padding),
            Err(_) => assemble(source),
        };
        let subroutines = [
            "3 0 callothersubr pop pop setcurrentpoint return",
            "0 1 callothersubr return",
            "0 2 callothersubr return",
            "return",
            "1 3 callothersubr pop callsubr return",
        ];
        let glyphs = [
            (
                "A",
                "10 1000 2 div hsbw 0 0 rmoveto 100 0 rlineto 0 700 rlineto closepath endchar",
            ),
            (
                "B",
                "0 600 hsbw 3 4 callsubr 0 50 vstem 100 0 rmoveto 1 callsubr
                 50 0 rmoveto 2 callsubr -40 0 rmoveto 2 callsubr 20 5 rmoveto 2 callsubr
                 20 0 rmoveto 2 callsubr 20 0 rmoveto 2 callsubr 20 -5 rmoveto 2 callsubr
                 10 0 rmoveto 2 callsubr 50 200 0 0 callsubr 0 -10 rlineto closepath endchar",
            ),
            (".notdef", "0 250 hsbw endchar"),
            (
                "grave",
                "0 300 hsbw 0 0 rmoveto 10 10 rlineto closepath endchar",
            ),
            ("Agrave", "10 500 hsbw 0 50 100 65 193 seac"),
            ("loop", "0 100 hsbw 99 callsubr"),
        ];
        let mut out = format!("dup /Private 8 dict dup begin\n/lenIV {padding} def\n").into_bytes();
        out.extend(b"/Subrs 5 array\n");
        for (index, source) in subroutines.iter().enumerate() {
            let code = encode(source);
            out.extend(format!("dup {index} {} RD ", code.len()).bytes());
            out.extend(code);
            out.extend(b" NP\n");
        }
        out.extend(b"ND\n2 index /CharStrings 6 dict dup begin\n");
        for (name, source) in glyphs {
            let code = encode(source);
            out.extend(format!("/{name} {} -| ", code.len()).bytes());
            out.extend(code);
            out.extend(b" |-\n");
        }
        out.extend(b"end\nend\nreadonly put\nmark currentfile closefile\n");
        out
    }

    fn trailer() -> Vec<u8> {
        let mut out = "0000000000000000\n".repeat(32).into_bytes();
        out.extend(b"cleartomark\n");
        out
    }

    fn binary_font(padding: i64) -> Vec<u8> {
        let encrypted = encrypt(&private(padding), PRIVATE_KEY, 4);
        [CLEAR.as_bytes(), &encrypted, &trailer()].concat()
    }

    fn hex_font() -> Vec<u8> {
        let hex: String = encrypt(&private(4), PRIVATE_KEY, 4)
            .chunks(32)
            .map(|line| {
                let digits: String = line.iter().map(|b| format!("{b:02x}")).collect();
                digits + "\n"
            })
            .collect();
        [CLEAR.as_bytes(), hex.as_bytes(), &trailer()].concat()
    }

    fn pfb_font() -> Vec<u8> {
        let mut out = Vec::new();
        let encrypted = encrypt(&private(4), PRIVATE_KEY, 4);
        for (kind, part) in [
            (1, CLEAR.as_bytes()),
            (2, &encrypted[..100]),
            (2, &encrypted[100..]),
            (1, &trailer()[..]),
        ] {
            out.extend([0x80, kind]);
            out.extend(u32::try_from(part.len()).unwrap().to_le_bytes());
            out.extend(part);
        }
        out.extend([0x80, 3]);
        out
    }

    fn check(data: &[u8]) {
        let font = Type1Font::parse(data).unwrap();
        assert_eq!(font.name(), "Test");
        assert_eq!(font.units_per_em(), 1000.0);
        assert_eq!(font.bbox(), Rect::new(-10.0, -20.0, 1000.0, 900.0));
        assert_eq!(font.glyph_count(), 6);
        assert_eq!(font.glyph_name(0), Some(".notdef"));
        assert_eq!(font.encoding(65), Some("A"));
        assert_eq!(font.encoding(66), Some("B"));
        assert_eq!(font.encoding(67), None);

        let a = font.glyph_index("A").unwrap();
        assert_eq!(font.advance(a), 500.0);
        assert_eq!(
            font.outline(a).unwrap().segments(),
            [
                PathSegment::MoveTo(Point::new(10.0, 0.0)),
                PathSegment::LineTo(Point::new(110.0, 0.0)),
                PathSegment::LineTo(Point::new(110.0, 700.0)),
                PathSegment::Close,
            ]
        );
    }

    #[test]
    fn reads_every_container_and_padding() {
        for padding in [4, 0, 1, 7, -1] {
            check(&binary_font(padding));
        }
        check(&hex_font());
        check(&pfb_font());
        check(&[CLEAR.as_bytes(), &private(4)].concat());
    }

    #[test]
    fn draws_flex_and_hint_replacement() {
        let font = Type1Font::parse(&binary_font(4)).unwrap();
        let b = font.glyph_index("B").unwrap();
        let p = Point::new;
        assert_eq!(
            font.outline(b).unwrap().segments(),
            [
                PathSegment::MoveTo(p(100.0, 0.0)),
                PathSegment::CurveTo(p(110.0, 0.0), p(130.0, 5.0), p(150.0, 5.0)),
                PathSegment::CurveTo(p(170.0, 5.0), p(190.0, 0.0), p(200.0, 0.0)),
                PathSegment::LineTo(p(200.0, -10.0)),
                PathSegment::Close,
            ]
        );
    }

    #[test]
    fn builds_accented_characters_from_two_glyphs() {
        let font = Type1Font::parse(&binary_font(4)).unwrap();
        let outline = |name| font.outline(font.glyph_index(name).unwrap()).unwrap();
        let accented = outline("Agrave");
        let base = outline("A");
        assert!(accented.segments().starts_with(base.segments()));
        assert_eq!(
            accented.segments().len(),
            base.segments().len() + outline("grave").segments().len()
        );
        assert_eq!(font.advance(font.glyph_index("Agrave").unwrap()), 500.0);
    }

    #[test]
    fn slanted_matrix_and_large_em_are_normalized() {
        let clear = CLEAR.replace("[0.001 0 0 0.001 0 0]", "[0.0005 0 0.0001 0.0005 0 0]");
        let encrypted = encrypt(&private(4), PRIVATE_KEY, 4);
        let font = Type1Font::parse(&[clear.as_bytes(), &encrypted].concat()).unwrap();
        assert!((font.units_per_em() - 2000.0).abs() < 0.01);
        let a = font.outline(font.glyph_index("A").unwrap()).unwrap();
        let Some(PathSegment::LineTo(top)) = a.segments().get(2) else {
            panic!("expected a line");
        };
        assert!((top.x - 250.0).abs() < 0.01 && (top.y - 700.0).abs() < 0.01);
    }

    #[test]
    fn embedded_form_has_three_parts() {
        for font in [binary_font(4), hex_font(), pfb_font()] {
            let embedded = EmbeddedType1::from_font(&font).unwrap();
            let [clear, encrypted, zeros] = embedded.lengths;
            assert_eq!(clear, CLEAR.len());
            assert_eq!(encrypted, private(4).len() + 4);
            assert_eq!(zeros, trailer().len());
            check(&embedded.data);
        }
        assert!(EmbeddedType1::from_font(b"%!").is_err());
    }

    #[test]
    fn damaged_fonts_keep_what_can_be_read() {
        let font = Type1Font::parse(&binary_font(4)).unwrap();
        let broken = font.glyph_index("loop").unwrap();
        assert_eq!(font.outline(broken), None);
        assert_eq!(font.outline(999), None);
        assert_eq!(font.advance(999), 0.0);

        // Cut the file everywhere, and flip a bit everywhere.
        let data = binary_font(4);
        for cut in 0..data.len() {
            let _ = Type1Font::parse(&data[..cut]);
        }
        for index in 0..data.len() {
            let mut data = data.clone();
            data[index] ^= 0x10;
            if let Ok(font) = Type1Font::parse(&data) {
                for glyph in 0..font.glyph_count() {
                    let _ = (font.outline(glyph), font.advance(glyph));
                }
            }
        }
        assert!(Type1Font::parse(b"").is_err());
        assert!(Type1Font::parse(b"/CharStrings 1 dict /A 99999999999 RD ").is_ok());
        assert!(Type1Font::parse(b"/CharStrings /CharStrings 1 (").is_err());
        assert!(Type1Font::parse(&[0x80, 1, 0xFF, 0xFF, 0xFF, 0xFF, b'%']).is_err());
    }
}
