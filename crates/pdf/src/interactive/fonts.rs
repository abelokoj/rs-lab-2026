//! Fonts for appearances: finding them, turning text into glyphs, and embedding what was used.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

use rupdf_codec::crypto::md5;
use rupdf_codec::encode_flate;
use rupdf_font::cmap::write_to_unicode;
use rupdf_font::encoding::BaseEncoding;
use rupdf_font::subset::{CffKeying, EmbedOptions, FontFile, FontFileKind, font_file};
use rupdf_font::{
    FallbackQuery, Font, FontFormat, FontLibrary, GlyphId, ShapeDirection, ShapeOptions,
    WritingMode, shape_with_fallback,
};

use super::error::InteractiveError;
use super::read;
use crate::resource::{Loader, LoaderOptions, PdfFont};
use crate::syntax::{Dict, Edit, File, ObjRef, Object, PdfString, Stream};

const FLATE_LEVEL: u8 = 9;

/// The widths of Helvetica for the codes 32 to 126, in thousandths of an em (Adobe font metrics).
const HELVETICA_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722, 722, 667,
    611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667,
    667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500,
    222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];

/// A font to set text with.
#[derive(Debug, Clone)]
pub(super) enum Face {
    /// A font program, whose used glyphs get embedded.
    Program(Program),
    /// A font that the document has already, or that every reader has.
    Simple(Arc<SimpleFace>),
}

/// A font program, with the styles it lacks.
#[derive(Debug, Clone)]
pub(super) struct Program {
    pub(super) font: Font,
    /// Whether to thicken the strokes, because no bold font was found.
    pub(super) embolden: bool,
    /// Whether to slant the glyphs, because no italic font was found.
    pub(super) slant: bool,
}

/// A font with one-byte codes.
#[derive(Debug)]
pub(super) struct SimpleFace {
    name: String,
    object: Object,
    /// The code and width in em of each character.
    codes: HashMap<char, (u8, f32)>,
    ascent: f32,
    descent: f32,
    /// Which fonts stand in for missing characters.
    query: FallbackQuery,
}

impl Face {
    /// The height of a line above the baseline, in em.
    pub(super) fn ascent(&self) -> f32 {
        let ascent = match self {
            Self::Program(program) => program.font.ascent(),
            Self::Simple(face) => face.ascent,
        };
        if (0.3..=2.0).contains(&ascent) {
            ascent
        } else {
            0.8
        }
    }

    /// The depth of a line below the baseline, in em, as a negative number.
    pub(super) fn descent(&self) -> f32 {
        let descent = match self {
            Self::Program(program) => program.font.descent(),
            Self::Simple(face) => face.descent,
        };
        if (-1.0..=0.0).contains(&descent) {
            descent
        } else {
            -0.2
        }
    }

    fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Program(a), Self::Program(b)) => {
                a.font.id() == b.font.id() && a.embolden == b.embolden && a.slant == b.slant
            }
            (Self::Simple(a), Self::Simple(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// A character or glyph with its place. Lengths are in em.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Glyph {
    /// The glyph number, or the character code in a simple font.
    pub(super) code: u32,
    /// The advance that the font has for this code, as the document states it.
    pub(super) native: f32,
    /// How far to move right after this glyph.
    pub(super) advance: f32,
    pub(super) dx: f32,
    pub(super) dy: f32,
    /// The byte offset of the first character that this glyph belongs to.
    pub(super) cluster: usize,
}

/// Glyphs that come from one font.
#[derive(Debug, Clone)]
pub(super) struct Piece {
    pub(super) face: Face,
    pub(super) glyphs: Vec<Glyph>,
}

/// The glyphs of a font program that a document uses, and the objects that hold the font.
#[derive(Debug)]
struct Embedded {
    font: Font,
    id: ObjRef,
    descendant: ObjRef,
    descriptor: ObjRef,
    file: ObjRef,
    to_unicode: ObjRef,
    name: String,
    /// Each glyph with the text it stands for.
    used: BTreeMap<u32, String>,
    is_written: bool,
}

/// Finds fonts, shapes text, and collects the glyphs to embed.
#[derive(Debug)]
pub(super) struct Fonts {
    loader: Option<Loader>,
    options: LoaderOptions,
    embedded: Vec<Embedded>,
    /// The position in `embedded` of each font.
    places: HashMap<u64, usize>,
    standard: Option<Face>,
}

impl Fonts {
    pub(super) fn new(options: LoaderOptions) -> Self {
        Self {
            loader: None,
            options,
            embedded: Vec::new(),
            places: HashMap::new(),
            standard: None,
        }
    }

    fn library(&self) -> &FontLibrary {
        &self.options.fonts
    }

    /// Finds a font by family and style.
    pub(super) fn find(&mut self, family: &str, query: &FallbackQuery) -> Face {
        let library = self.library();
        let font = library
            .find(family, query)
            .filter(is_embeddable)
            .or_else(|| {
                let generic = if query.monospace {
                    "Courier"
                } else if query.serif {
                    "Times-Roman"
                } else {
                    "Helvetica"
                };
                library.find(generic, query).filter(is_embeddable)
            });
        match font {
            Some(font) => Face::Program(Program {
                embolden: query.weight >= 600 && !font.is_bold(),
                slant: query.italic && !font.is_italic(),
                font,
            }),
            None => self.standard(),
        }
    }

    /// Finds the font that a default appearance names: in the resources, or by its name.
    pub(super) fn named(&mut self, file: &File, name: &str, resources: &[&Dict]) -> Face {
        let entry = resources.iter().find_map(|resources| {
            let fonts = file.get(resources, "Font");
            fonts.as_dict()?.get(name).cloned()
        });
        let Some(entry) = entry else {
            let (family, query) = style_of(full_name(name));
            return self.find(family, &query);
        };
        let loader = match self.loader.take() {
            Some(loader) => loader.with_file(file.clone()),
            None => Loader::new(file.clone(), self.options.clone()),
        };
        let font = loader.font(&entry);
        self.loader = Some(loader);
        let dict = file.resolve(&entry);
        let base = dict
            .as_dict()
            .and_then(|dict| read::name_text(file, dict, "BaseFont"));
        let base = base.as_deref().unwrap_or(name);
        let (family, query) = style_of(base);
        if let Ok(font) = font
            && let Some(face) = SimpleFace::from_document(name, entry, &font, query.clone())
        {
            return Face::Simple(Arc::new(face));
        }
        self.find(family, &query)
    }

    /// Helvetica, which every reader has. Used when there are no fonts to embed.
    fn standard(&mut self) -> Face {
        let make = || {
            let mut codes = HashMap::new();
            for code in 32..=u8::MAX {
                let Some(text) = BaseEncoding::WinAnsi.unicode(code) else {
                    continue;
                };
                let Some(character) = single_char(&text) else {
                    continue;
                };
                codes
                    .entry(character)
                    .or_insert((code, helvetica_width(character)));
            }
            let mut dict = Dict::new();
            dict.set("Type", Object::name("Font"));
            dict.set("Subtype", Object::name("Type1"));
            dict.set("BaseFont", Object::name("Helvetica"));
            dict.set("Encoding", Object::name("WinAnsiEncoding"));
            Face::Simple(Arc::new(SimpleFace {
                name: "Helv".to_owned(),
                object: dict.into(),
                codes,
                ascent: 0.75,
                descent: -0.21,
                query: FallbackQuery::default(),
            }))
        };
        self.standard.get_or_insert_with(make).clone()
    }

    /// Turns text of one direction into glyphs, from left to right.
    ///
    /// `offset` is added to the clusters.
    pub(super) fn shape(
        &mut self,
        face: &Face,
        text: &str,
        offset: usize,
        direction: ShapeDirection,
    ) -> Vec<Piece> {
        let is_backward = direction == ShapeDirection::RightToLeft;
        let mut pieces = Vec::new();
        match face {
            Face::Program(program) => {
                pieces = self.shape_program(program, text, offset, direction);
            }
            Face::Simple(simple) => {
                for (range, is_known) in simple.split(text, direction) {
                    let part = text.get(range.clone()).unwrap_or_default();
                    let start = offset + range.start;
                    if is_known {
                        pieces.push(Piece {
                            face: face.clone(),
                            glyphs: simple.glyphs(part, start),
                        });
                        continue;
                    }
                    match self.find("Helvetica", &simple.query) {
                        Face::Program(program) => {
                            let mut found = self.shape_program(&program, part, start, direction);
                            if is_backward {
                                // All pieces are turned around together below.
                                found.reverse();
                            }
                            pieces.append(&mut found);
                        }
                        Face::Simple(standard) => pieces.push(Piece {
                            glyphs: standard.glyphs(part, start),
                            face: Face::Simple(standard),
                        }),
                    }
                }
                if is_backward {
                    pieces.reverse();
                }
            }
        }
        pieces.retain(|piece| !piece.glyphs.is_empty());
        pieces
    }

    fn shape_program(
        &self,
        program: &Program,
        text: &str,
        offset: usize,
        direction: ShapeDirection,
    ) -> Vec<Piece> {
        let options = ShapeOptions {
            direction: Some(direction),
            ..ShapeOptions::default()
        };
        let query = FallbackQuery {
            weight: if program.embolden || program.font.is_bold() {
                700
            } else {
                400
            },
            italic: program.slant || program.font.is_italic(),
            serif: program.font.is_serif(),
            monospace: program.font.is_monospace(),
            ..FallbackQuery::default()
        };
        let runs = shape_with_fallback(self.library(), &program.font, text, &options, &query);
        let mut pieces: Vec<Piece> = Vec::with_capacity(runs.len());
        for run in runs {
            let (font, glyphs) = if is_embeddable(&run.font) {
                (run.font, run.glyphs)
            } else {
                let part = text.get(run.range.clone()).unwrap_or_default();
                let mut glyphs = rupdf_font::shape(&program.font, part, &options);
                for glyph in &mut glyphs {
                    glyph.cluster += run.range.start;
                }
                (program.font.clone(), glyphs)
            };
            let face = Face::Program(Program {
                embolden: query.weight >= 600 && !font.is_bold(),
                slant: query.italic && !font.is_italic(),
                font: font.clone(),
            });
            let glyphs = glyphs.iter().map(|glyph| Glyph {
                code: glyph.glyph.0,
                native: stated_width(&font, glyph.glyph),
                advance: glyph.x_advance,
                dx: glyph.x_offset,
                dy: glyph.y_offset,
                cluster: glyph.cluster + offset,
            });
            pieces.push(Piece {
                face,
                glyphs: glyphs.collect(),
            });
        }
        if direction == ShapeDirection::RightToLeft {
            // Runs come out in the order of the text.
            pieces.reverse();
        }
        pieces
    }

    /// Notes that glyphs are drawn, and returns the resource name and object of their font.
    ///
    /// `text` is the text that the clusters count in, and `end` where the glyphs' part ends.
    pub(super) fn use_glyphs(
        &mut self,
        edit: &mut Edit,
        face: &Face,
        glyphs: &[Glyph],
        text: &str,
        end: usize,
    ) -> (String, Object) {
        let program = match face {
            Face::Simple(simple) => return (simple.name.clone(), simple.object.clone()),
            Face::Program(program) => program,
        };
        let place = *self.places.entry(program.font.id()).or_insert_with(|| {
            self.embedded
                .push(Embedded::new(edit, program.font.clone()));
            self.embedded.len() - 1
        });
        let embedded = &mut self.embedded[place];
        let mut starts: Vec<usize> = glyphs.iter().map(|glyph| glyph.cluster).collect();
        starts.push(end);
        starts.sort_unstable();
        starts.dedup();
        let mut last = None;
        for glyph in glyphs {
            // Only the first glyph of a cluster stands for its text.
            let is_first = last != Some(glyph.cluster);
            last = Some(glyph.cluster);
            let next = starts.partition_point(|start| *start <= glyph.cluster);
            let range = glyph.cluster..starts.get(next).copied().unwrap_or(end);
            let meaning = if is_first {
                text.get(range).unwrap_or_default()
            } else {
                ""
            };
            let known = embedded.used.entry(glyph.code).or_insert_with(|| {
                embedded.is_written = false;
                String::new()
            });
            if known.is_empty() && !meaning.is_empty() {
                meaning.clone_into(known);
                embedded.is_written = false;
            }
        }
        (format!("F{place}"), embedded.id.into())
    }

    /// Embeds the fonts whose glyphs were used since the last call.
    pub(super) fn write(&mut self, edit: &mut Edit) -> Result<(), InteractiveError> {
        for font in &mut self.embedded {
            if !font.is_written {
                font.write(edit)?;
                font.is_written = true;
            }
        }
        Ok(())
    }
}

impl SimpleFace {
    /// Returns `None` if the font has other codes than single bytes, or no usable ones.
    fn from_document(
        name: &str,
        object: Object,
        font: &PdfFont,
        query: FallbackQuery,
    ) -> Option<Self> {
        if font.is_type3() || font.writing_mode() == WritingMode::Vertical {
            return None;
        }
        let mut codes = HashMap::new();
        for code in 32..=u8::MAX {
            let bytes = [code];
            let found = font.decode(&bytes).next()?;
            if found.code != u32::from(code) || found.len != 1 {
                return None;
            }
            // A missing glyph matters only if there is a font to look in.
            let is_shown =
                found.glyph.is_some_and(|glyph| glyph != GlyphId::NOTDEF) || font.font().is_none();
            let Some(character) = single_char(found.text.as_str()).filter(|_| is_shown) else {
                continue;
            };
            let width = if found.width > 0.0 {
                found.width
            } else {
                helvetica_width(character)
            };
            codes.entry(character).or_insert((code, width));
        }
        // A composite font may read one byte as a whole code, but it has no plain text then.
        if codes.len() < 2 {
            return None;
        }
        if let Some(space) = codes.get(&' ').copied() {
            codes.entry('\u{a0}').or_insert(space);
        }
        Some(Self {
            name: name.to_owned(),
            object,
            codes,
            ascent: font.font().map_or(0.75, Font::ascent),
            descent: font.font().map_or(-0.21, Font::descent),
            query,
        })
    }

    /// Splits text into parts that this font has, and parts that it lacks.
    ///
    /// Scripts that join or reorder letters need a real font.
    fn split(&self, text: &str, direction: ShapeDirection) -> Vec<(Range<usize>, bool)> {
        let mut parts: Vec<(Range<usize>, bool)> = Vec::new();
        for (at, character) in text.char_indices() {
            let is_known =
                direction == ShapeDirection::LeftToRight && self.codes.contains_key(&character);
            let end = at + character.len_utf8();
            match parts.last_mut() {
                Some((range, known)) if *known == is_known => range.end = end,
                _ => parts.push((at..end, is_known)),
            }
        }
        parts
    }

    fn glyphs(&self, text: &str, offset: usize) -> Vec<Glyph> {
        let unknown = self.codes.get(&'?').copied().unwrap_or((b'?', 0.5));
        let glyphs = text.char_indices().map(|(at, character)| {
            let (code, width) = self.codes.get(&character).copied().unwrap_or(unknown);
            Glyph {
                code: code.into(),
                native: width,
                advance: width,
                dx: 0.0,
                dy: 0.0,
                cluster: offset + at,
            }
        });
        glyphs.collect()
    }
}

impl Embedded {
    fn new(edit: &mut Edit, font: Font) -> Self {
        // The name says that this is a subset. It depends on the object, so no two are the same.
        let id = edit.allocate();
        let seed = md5(format!("{} {}", font.name(), id.number).as_bytes());
        let tag = seed.iter().take(6).map(|byte| char::from(b'A' + byte % 26));
        let plain = font.name().chars().filter(char::is_ascii_graphic);
        let name = tag.chain(['+']).chain(plain).collect();
        Self {
            id,
            descendant: edit.allocate(),
            descriptor: edit.allocate(),
            file: edit.allocate(),
            to_unicode: edit.allocate(),
            name,
            font,
            used: BTreeMap::new(),
            is_written: false,
        }
    }

    fn subset(&self) -> Result<FontFile, InteractiveError> {
        let glyphs: BTreeSet<u32> = if self.font.embedding_rights().no_subsetting {
            (0..self.font.glyph_count()).collect()
        } else {
            self.used.keys().copied().collect()
        };
        let bytes = self
            .font
            .to_bytes()
            .ok_or_else(|| InteractiveError::Font(self.font.name().to_owned()))?;
        let options = EmbedOptions {
            keying: CffKeying::Identity,
            ..EmbedOptions::default()
        };
        font_file(&bytes, 0, &glyphs, &options)
            .map_err(|error| InteractiveError::Font(format!("{}: {error}", self.font.name())))
    }

    fn write(&self, edit: &mut Edit) -> Result<(), InteractiveError> {
        let file = self.subset()?;
        let mut dict = Dict::new();
        dict.set("Filter", Object::name("FlateDecode"));
        for (key, length) in ["Length1", "Length2", "Length3"].iter().zip(&file.lengths) {
            dict.set(key, i64::try_from(*length).unwrap_or(i64::MAX));
        }
        if let Some(subtype) = file.kind.stream_subtype() {
            dict.set("Subtype", Object::name(subtype));
        }
        edit.set(
            self.file,
            Stream::new(dict, encode_flate(&file.data, FLATE_LEVEL)),
        );

        edit.set(self.descriptor, self.descriptor_dict(&file));
        edit.set(self.descendant, self.descendant_dict(&file));

        let mut dict = Dict::new();
        dict.set("Filter", Object::name("FlateDecode"));
        let map = write_to_unicode(&self.used, 2);
        edit.set(
            self.to_unicode,
            Stream::new(dict, encode_flate(&map, FLATE_LEVEL)),
        );

        let mut dict = Dict::new();
        dict.set("Type", Object::name("Font"));
        dict.set("Subtype", Object::name("Type0"));
        dict.set("BaseFont", Object::name(&self.name));
        dict.set("Encoding", Object::name("Identity-H"));
        dict.set("DescendantFonts", vec![Object::from(self.descendant)]);
        dict.set("ToUnicode", self.to_unicode);
        edit.set(self.id, dict);
        Ok(())
    }

    fn descriptor_dict(&self, file: &FontFile) -> Dict {
        const FIXED_PITCH: i32 = 1;
        const SERIF: i32 = 1 << 1;
        const SYMBOLIC: i32 = 1 << 2;
        const ITALIC: i32 = 1 << 6;
        let font = &self.font;
        let metrics = font.metrics();
        let em = |value: f32| read::num((value * 1000.0).round());
        let mut flags = SYMBOLIC;
        for (is_set, flag) in [
            (font.is_monospace(), FIXED_PITCH),
            (font.is_serif(), SERIF),
            (font.is_italic(), ITALIC),
        ] {
            if is_set {
                flags |= flag;
            }
        }
        let bbox = font.bbox();
        let mut dict = Dict::new();
        dict.set("Type", Object::name("FontDescriptor"));
        dict.set("FontName", Object::name(&self.name));
        dict.set("Flags", flags);
        dict.set(
            "FontBBox",
            vec![em(bbox.x0), em(bbox.y0), em(bbox.x1), em(bbox.y1)],
        );
        dict.set("ItalicAngle", read::num(metrics.italic_angle));
        dict.set("Ascent", em(metrics.ascent));
        dict.set("Descent", em(metrics.descent));
        dict.set(
            "CapHeight",
            em(metrics.cap_height.unwrap_or(metrics.ascent)),
        );
        // Fonts do not state the thickness of their stems; readers use it for substitutes only.
        dict.set("StemV", if font.is_bold() { 140 } else { 80 });
        dict.set(file.kind.descriptor_key(), self.file);
        dict
    }

    fn descendant_dict(&self, file: &FontFile) -> Dict {
        let mut info = Dict::new();
        info.set("Registry", PdfString::new("Adobe"));
        info.set("Ordering", PdfString::new("Identity"));
        info.set("Supplement", 0);
        // Glyphs that follow each other share one list of widths.
        let mut widths: Vec<Object> = Vec::new();
        let mut run: Vec<Object> = Vec::new();
        let mut next = None;
        for &glyph in self.used.keys() {
            if next != Some(glyph) {
                if !run.is_empty() {
                    widths.push(std::mem::take(&mut run).into());
                }
                widths.push(Object::from(glyph));
            }
            run.push(read::num(
                (stated_width(&self.font, GlyphId(glyph)) * 1000.0).round(),
            ));
            next = glyph.checked_add(1);
        }
        if !run.is_empty() {
            widths.push(run.into());
        }
        let is_truetype = file.kind == FontFileKind::TrueType;
        let subtype = if is_truetype {
            "CIDFontType2"
        } else {
            "CIDFontType0"
        };
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Font"));
        dict.set("Subtype", Object::name(subtype));
        dict.set("BaseFont", Object::name(&self.name));
        dict.set("CIDSystemInfo", info);
        dict.set("FontDescriptor", self.descriptor);
        dict.set("W", widths);
        if is_truetype {
            dict.set("CIDToGIDMap", Object::name("Identity"));
        }
        dict
    }
}

/// Returns whether two faces draw the same way.
pub(super) fn same_face(a: &Face, b: &Face) -> bool {
    a.is_same(b)
}

/// The advance of a glyph as the document states it, in whole thousandths.
fn stated_width(font: &Font, glyph: GlyphId) -> f32 {
    (font.advance(glyph, WritingMode::Horizontal) * 1000.0).round() / 1000.0
}

/// Whether a font can be embedded as a composite font, and allows it.
fn is_embeddable(font: &Font) -> bool {
    font.format() != FontFormat::Type1
        && font.table(b"CFF2").is_none()
        && font.glyph_count() <= 0x1_0000
        && font.embedding_rights().allows_outlines()
}

fn helvetica_width(character: char) -> f32 {
    /// About the average of the accented letters and signs outside ASCII.
    const OTHER: u16 = 556;
    let index = usize::try_from(u32::from(character).saturating_sub(32)).unwrap_or(usize::MAX);
    let width = HELVETICA_WIDTHS.get(index).copied().unwrap_or(OTHER);
    f32::from(width) / 1000.0
}

fn single_char(text: &str) -> Option<char> {
    let mut characters = text.chars();
    characters.next().filter(|_| characters.next().is_none())
}

/// Writes out the short font names that Acrobat's forms use.
fn full_name(name: &str) -> &str {
    match name {
        "Helv" | "HeOb" => "Helvetica",
        "HeBo" => "Helvetica-Bold",
        "HeBO" => "Helvetica-BoldOblique",
        "TiRo" => "Times-Roman",
        "TiBo" => "Times-Bold",
        "TiIt" => "Times-Italic",
        "TiBI" => "Times-BoldItalic",
        "Cour" => "Courier",
        "CoBo" => "Courier-Bold",
        "CoOb" => "Courier-Oblique",
        "CoBO" => "Courier-BoldOblique",
        "Symb" => "Symbol",
        "ZaDb" => "ZapfDingbats",
        _ => name,
    }
}

/// Guesses the style of a font from its name, for finding a similar one.
fn style_of(name: &str) -> (&str, FallbackQuery) {
    let lower = name.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let query = FallbackQuery {
        weight: if has(&["bold", "black", "heavy"]) {
            700
        } else {
            400
        },
        italic: has(&["italic", "oblique"]),
        serif: has(&["times", "serif", "roman", "georgia", "garamond"]) && !has(&["sans"]),
        monospace: has(&["courier", "mono", "consolas"]),
        ..FallbackQuery::default()
    };
    (name, query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_fonts() -> Fonts {
        let options = LoaderOptions {
            fonts: Arc::new(FontLibrary::new()),
            ..LoaderOptions::default()
        };
        Fonts::new(options)
    }

    #[test]
    fn helvetica_stands_in_when_there_are_no_fonts() {
        let mut fonts = no_fonts();
        let face = fonts.find("Arial", &FallbackQuery::default());
        let pieces = fonts.shape(&face, "A \u{4e00}", 5, ShapeDirection::LeftToRight);
        let glyphs: Vec<(u32, usize)> = pieces
            .iter()
            .flat_map(|piece| &piece.glyphs)
            .map(|glyph| (glyph.code, glyph.cluster))
            .collect();
        assert_eq!(glyphs, [(65, 5), (32, 6), (63, 7)]);
        assert_eq!(pieces[0].glyphs[0].advance, 0.667);
    }

    #[test]
    fn fonts_of_the_document_are_used_again() {
        let mut font = Dict::new();
        font.set("Type", Object::name("Font"));
        font.set("Subtype", Object::name("Type1"));
        font.set("BaseFont", Object::name("Helvetica-Bold"));
        font.set("Encoding", Object::name("WinAnsiEncoding"));
        font.set("FirstChar", 65);
        font.set("Widths", vec![Object::Int(700)]);
        let mut edit = Edit::new(&File::empty());
        let id = edit.add(font);
        let mut entries = Dict::new();
        entries.set("HeBo", id);
        let mut resources = Dict::new();
        resources.set("Font", entries);
        let mut fonts = no_fonts();
        let face = fonts.named(edit.file(), "HeBo", &[&resources]);
        let glyphs = fonts.shape(&face, "A", 0, ShapeDirection::LeftToRight);
        assert_eq!(glyphs[0].glyphs[0].advance, 0.7);
        let used = fonts.use_glyphs(&mut edit, &face, &glyphs[0].glyphs, "A", 1);
        assert_eq!(used, ("HeBo".to_owned(), Object::from(id)));
    }
}
