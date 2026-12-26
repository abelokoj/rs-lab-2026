//! Font faces: loading, names, metrics, and outlines.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use read_fonts::TableProvider;
use read_fonts::model::attribute::{Attributes, Style};
use read_fonts::model::glyph::outline::{DrawMemory, DrawOptions, DrawnMetrics, PathSink};
use read_fonts::model::metrics::Decoration;
use read_fonts::model::{Blob, Font as ModelFont};
use read_fonts::ps::cff::CffFontRef;
use read_fonts::types::{GlyphId as RawGlyphId, NameId};
use rupdf_core::{Path, Point, Rect};
use skrifa::ScalerFont;

use crate::encoding::{glyph_name_to_unicode, unicode_to_glyph_name, zapf_dingbats_char_to_name};
use crate::sfnt::{self, Sfnt, SharedSlice};
use crate::synthetic::SyntheticStyle;
use crate::type1::Type1Font;
use crate::{CmapTable, FontError, GlyphId, WritingMode};

/// How far below the top of its em box a glyph without vertical metrics has its baseline.
///
/// This and the advance of one em are the defaults PDF gives vertical fonts (ISO 32000-2, 9.7.4.3).
const DEFAULT_VERTICAL_ORIGIN: f32 = 0.88;

/// The kind of file a [`Font`] was read from, after unpacking WOFF.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FontFormat {
    /// An sfnt file with `TrueType` outlines, or with bitmaps or SVG documents only.
    TrueType,
    /// An sfnt file with CFF or CFF2 outlines.
    OpenTypeCff,
    /// A CFF font set without sfnt tables around it.
    Cff,
    /// An Adobe Type 1 font.
    Type1,
}

/// Measurements that hold for a whole font, where 1.0 is one em and y points up.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct FontMetrics {
    /// Height of a line above the baseline.
    pub ascent: f32,
    /// Depth of a line below the baseline, as a negative number.
    pub descent: f32,
    /// Extra space the font asks for between lines.
    pub line_gap: f32,
    /// Height of a lowercase x.
    pub x_height: Option<f32>,
    /// Height of capital letters.
    pub cap_height: Option<f32>,
    /// Angle of the strokes in degrees counterclockwise from the vertical, negative for italics.
    pub italic_angle: f32,
    /// Where to underline text.
    pub underline: Option<Stroke>,
    /// Where to strike text out.
    pub strikeout: Option<Stroke>,
}

/// A horizontal line that decorates text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stroke {
    /// Distance of the top of the line above the baseline, in em.
    pub position: f32,
    /// Thickness of the line in em.
    pub thickness: f32,
}

/// A font face, ready to measure, draw, and shape with.
///
/// Clones share one face, and any number of threads may use them at once. Lengths are in em, where
/// 1.0 is the font size, and y points up.
#[derive(Clone)]
pub struct Font {
    inner: Arc<Inner>,
}

struct Inner {
    id: u64,
    face: Face,
    synthetic: SyntheticStyle,
    traits: Traits,
    chars: OnceLock<HashMap<u32, char>>,
}

/// What [`Font::from_bytes`] works out once.
#[derive(Clone)]
struct Traits {
    name: String,
    family: String,
    units: f32,
    weight: f32,
    is_italic: bool,
    is_serif: bool,
    is_monospace: bool,
}

#[derive(Clone)]
pub(crate) enum Face {
    Model(ModelFace),
    Type1(Arc<Type1Font>),
}

/// A face that `read-fonts` reads.
#[derive(Clone)]
pub(crate) struct ModelFace {
    pub(crate) font: ModelFont,
    pub(crate) file: FontFile,
    /// Runs the instructions of the few fonts whose glyphs are wrong without them.
    hinter: Option<Arc<ScalerFont>>,
    /// Glyphs by CID, for a CID-keyed CFF table inside an sfnt font.
    cids: Arc<OnceLock<HashMap<u16, u32>>>,
}

#[derive(Clone)]
pub(crate) enum FontFile {
    Sfnt(Arc<Sfnt>),
    Cff(SharedSlice),
}

impl ModelFace {
    fn new(font: ModelFont, file: FontFile) -> Self {
        // At one pixel per unit, instructions run but hardly round anything.
        let hinter = font.is_hint_reliant().then(|| {
            let ppem = f32::from(font.units_per_em());
            Arc::new(ScalerFont::unhinted(font.clone(), Some(ppem)))
        });
        Self {
            font,
            file,
            hinter,
            cids: Arc::default(),
        }
    }

    pub(crate) fn has_table(&self, tag: &[u8; 4]) -> bool {
        matches!(&self.file, FontFile::Sfnt(sfnt) if sfnt.has(tag))
    }

    /// Draws a glyph in font units; `None` if it does not exist or cannot be read.
    fn draw(&self, glyph: GlyphId, sink: &mut PathBuilder) -> Option<DrawnMetrics> {
        let raw = RawGlyphId::new(glyph.0);
        if let Some(outline) = self.hinter.as_ref().and_then(|hinter| hinter.outline(raw)) {
            if let Ok(metrics) = outline.draw(DrawMemory::Scratch, sink) {
                return Some(metrics);
            }
            sink.path = Path::new();
        }
        let outlines = self.font.outline_glyphs();
        match outlines.get(raw) {
            Some(outline) => outline
                .draw(&DrawOptions::new(), DrawMemory::Scratch, sink)
                .ok(),
            // A glyph without contours, such as a space.
            None => (!outlines.is_empty() && glyph.0 < self.font.num_glyphs())
                .then(DrawnMetrics::default),
        }
    }

    fn cids(&self) -> &HashMap<u16, u32> {
        self.cids.get_or_init(|| {
            let outlines = self.font.outline_glyphs();
            let charset = outlines
                .cff_font()
                .filter(|cff| cff.is_cid())
                .and_then(CffFontRef::charset);
            let mut cids = HashMap::new();
            for (glyph, cid) in charset.iter().flat_map(|charset| charset.iter()) {
                cids.entry(cid.to_u16()).or_insert(glyph.to_u32());
            }
            cids
        })
    }

    fn is_cid_keyed(&self) -> bool {
        self.font.is_cid_keyed()
            || self
                .font
                .outline_glyphs()
                .cff_font()
                .is_some_and(CffFontRef::is_cid)
    }
}

impl Font {
    /// Reads a font from the bytes of a file.
    ///
    /// Accepts `TrueType`, OpenType, collections of both, WOFF, WOFF2, bare CFF, and Type 1.
    /// `index` selects a font in a collection and is zero for every other file. Damaged fonts load
    /// as long as their outlines can be found: tables that are missing or contradict the outlines
    /// are rebuilt.
    ///
    /// # Errors
    ///
    /// Fails if the format is unknown, no font has this index, there is no glyph data, or a
    /// compressed font would unpack to an unreasonable size.
    pub fn from_bytes(data: Arc<[u8]>, index: u32) -> Result<Self, FontError> {
        let data = match sfnt::unpack_woff(&data)? {
            Some(unpacked) => unpacked.into(),
            None => data,
        };
        if sfnt::is_sfnt(&data) {
            let sfnt = Arc::new(Sfnt::read(&data, index)?);
            let font = ModelFont::new(sfnt.table_function(), 0)
                .ok_or(FontError::Corrupt("unreadable font tables"))?;
            return Ok(Self::from_model(font, FontFile::Sfnt(sfnt), None));
        }
        if let Some(start) = sfnt::find_cff(&data) {
            let cff = SharedSlice::new(Arc::clone(&data), start..data.len());
            let font = ModelFont::new(Blob::from(cff.clone()), index)
                .ok_or(FontError::Corrupt("no font with this index"))?;
            return Ok(Self::from_model(font, FontFile::Cff(cff), None));
        }
        if is_type1(&data) {
            return Type1Font::parse(&data).map(Self::from_type1);
        }
        Err(FontError::Unsupported("unknown font format"))
    }

    pub(crate) fn from_model(
        font: ModelFont,
        file: FontFile,
        attributes: Option<Attributes>,
    ) -> Self {
        let traits = Traits::from_model(&font, attributes);
        Self::new(
            Face::Model(ModelFace::new(font, file)),
            traits,
            SyntheticStyle::default(),
        )
    }

    fn from_type1(font: Type1Font) -> Self {
        let name = font.name().to_owned();
        let family = name.split('-').next().unwrap_or_default().to_owned();
        let advance = |name| font.glyph_index(name).map(|glyph| font.advance(glyph));
        let is_monospace = matches!((advance("i"), advance("M")), (Some(i), Some(m)) if i == m);
        let units = font.units_per_em();
        let traits = Traits {
            weight: weight_from_name(&name).unwrap_or(400.0),
            is_italic: is_italic_name(&name),
            is_serif: is_serif_name(&name),
            is_monospace,
            units: if units > 0.0 { units } else { 1000.0 },
            name,
            family,
        };
        Self::new(
            Face::Type1(Arc::new(font)),
            traits,
            SyntheticStyle::default(),
        )
    }

    fn new(face: Face, traits: Traits, synthetic: SyntheticStyle) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self {
            inner: Arc::new(Inner {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                face,
                synthetic,
                traits,
                chars: OnceLock::new(),
            }),
        }
    }

    pub(crate) fn face(&self) -> &Face {
        &self.inner.face
    }

    /// Returns a number that only this face and its clones have; use it as a cache key.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// Returns the PostScript name, or the full or family name if there is none.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.inner.traits.name
    }

    /// Returns the family name.
    #[must_use]
    pub fn family(&self) -> &str {
        &self.inner.traits.family
    }

    /// Returns the kind of file the font came from.
    #[must_use]
    pub fn format(&self) -> FontFormat {
        match &self.inner.face {
            Face::Type1(_) => FontFormat::Type1,
            Face::Model(face) => match &face.file {
                FontFile::Cff(_) => FontFormat::Cff,
                FontFile::Sfnt(sfnt)
                    if !sfnt.has(b"glyf") && (sfnt.has(b"CFF ") || sfnt.has(b"CFF2")) =>
                {
                    FontFormat::OpenTypeCff
                }
                FontFile::Sfnt(_) => FontFormat::TrueType,
            },
        }
    }

    /// Returns the font as a file of its own, ready to embed or subset.
    ///
    /// A font from a collection comes out alone, WOFF comes out unpacked, and damaged tables come
    /// out repaired. A Type 1 font returns `None`, because its parser does not keep the file.
    #[must_use]
    pub fn to_bytes(&self) -> Option<Vec<u8>> {
        match &self.inner.face {
            Face::Type1(_) => None,
            Face::Model(face) => Some(match &face.file {
                FontFile::Sfnt(sfnt) => sfnt.to_bytes(),
                FontFile::Cff(cff) => cff.as_ref().to_vec(),
            }),
        }
    }

    /// Returns the bytes of an sfnt table, such as `b"CFF "` or `b"MATH"`.
    #[must_use]
    pub fn table(&self, tag: &[u8; 4]) -> Option<&[u8]> {
        match &self.inner.face {
            Face::Model(ModelFace {
                file: FontFile::Sfnt(sfnt),
                ..
            }) if sfnt.has(tag) => Some(sfnt.table(tag)),
            _ => None,
        }
    }

    /// Returns the weight from 1 to 1000, where 400 is regular and 700 is bold.
    #[must_use]
    pub fn weight(&self) -> f32 {
        if self.inner.synthetic.embolden > 0.0 {
            return self.inner.traits.weight.max(700.0);
        }
        self.inner.traits.weight
    }

    /// Returns whether the font is bold, by design or by [`Font::with_synthetic`].
    #[must_use]
    pub fn is_bold(&self) -> bool {
        self.weight() >= 600.0
    }

    /// Returns whether the font is italic or slanted, by design or by [`Font::with_synthetic`].
    #[must_use]
    pub fn is_italic(&self) -> bool {
        self.inner.traits.is_italic || self.inner.synthetic.slant != 0.0
    }

    /// Returns whether the strokes end in serifs, judged by the font's own data or its name.
    #[must_use]
    pub fn is_serif(&self) -> bool {
        self.inner.traits.is_serif
    }

    /// Returns whether all glyphs have the same width.
    #[must_use]
    pub fn is_monospace(&self) -> bool {
        self.inner.traits.is_monospace
    }

    /// Returns the size of the em square in the units of the font file.
    #[must_use]
    pub fn units_per_em(&self) -> f32 {
        self.inner.traits.units
    }

    /// Returns the height of a line above the baseline.
    #[must_use]
    pub fn ascent(&self) -> f32 {
        self.metrics().ascent
    }

    /// Returns the depth of a line below the baseline, as a negative number.
    #[must_use]
    pub fn descent(&self) -> f32 {
        self.metrics().descent
    }

    /// Returns the measurements that hold for the whole font.
    #[must_use]
    pub fn metrics(&self) -> FontMetrics {
        let units = self.units_per_em();
        let mut metrics = FontMetrics::default();
        if let Face::Model(face) = &self.inner.face {
            let stated = face.font.metrics();
            let style = face.font.style_metrics();
            let em = |value: read_fonts::types::F48Dot16| value.to_f32() / units;
            if let Some(line) = stated.h_line() {
                metrics.ascent = em(line.ascender);
                // Some fonts state the depth as a positive number.
                metrics.descent = -em(line.descender).abs();
                metrics.line_gap = em(line.line_gap);
            }
            metrics.x_height = stated.x_height.map(em).filter(|&height| height > 0.0);
            metrics.cap_height = stated.cap_height.map(em).filter(|&height| height > 0.0);
            metrics.italic_angle = style.italic_angle.map_or(0.0, |angle| angle.to_f32());
            let stroke = |line: Decoration| Stroke {
                position: em(line.position),
                thickness: em(line.thickness),
            };
            metrics.underline = style.underline.map(stroke);
            metrics.strikeout = style.strike_through.map(stroke);
        }
        if metrics.ascent == 0.0 && metrics.descent == 0.0 {
            let bbox = self.stated_bbox().unwrap_or(Rect::new(0.0, -0.2, 1.0, 0.8));
            metrics.ascent = bbox.y1.max(0.0);
            metrics.descent = bbox.y0.min(0.0);
        }
        metrics.italic_angle -= self.inner.synthetic.slant.atan().to_degrees();
        metrics
    }

    /// Returns a box that encloses every glyph, as the font states it.
    #[must_use]
    pub fn bbox(&self) -> Rect {
        self.stated_bbox().unwrap_or_else(|| {
            let metrics = self.metrics();
            Rect::new(0.0, metrics.descent, 1.0, metrics.ascent)
        })
    }

    fn stated_bbox(&self) -> Option<Rect> {
        let units = self.units_per_em();
        let bbox = match &self.inner.face {
            Face::Type1(font) => font.bbox(),
            Face::Model(face) => {
                let bounds = &face.font.metrics().bounds;
                Rect::new(
                    bounds.x_min.to_f32(),
                    bounds.y_min.to_f32(),
                    bounds.x_max.to_f32(),
                    bounds.y_max.to_f32(),
                )
            }
        };
        (!bbox.is_empty()).then(|| {
            Rect::new(
                bbox.x0 / units,
                bbox.y0 / units,
                bbox.x1 / units,
                bbox.y1 / units,
            )
        })
    }

    /// Returns the number of glyphs.
    #[must_use]
    pub fn glyph_count(&self) -> u32 {
        match &self.inner.face {
            Face::Model(face) => face.font.num_glyphs(),
            Face::Type1(font) => font.glyph_count(),
        }
    }

    /// Returns the glyph of a character.
    ///
    /// Fonts without a Unicode table, or symbol fonts whose Unicode table covers only one-byte
    /// codes, are also searched by symbol code and by glyph name.
    #[must_use]
    pub fn glyph_for_char(&self, character: char) -> Option<GlyphId> {
        let by_name = || {
            let standard = unicode_to_glyph_name(character);
            standard
                .and_then(|name| self.glyph_for_name(name))
                .or_else(|| {
                    self.is_zapf_dingbats()
                        .then(|| zapf_dingbats_char_to_name(character))
                        .flatten()
                        .and_then(|name| self.glyph_for_name(name))
                })
                .or_else(|| self.glyph_for_name(&format!("uni{:04X}", u32::from(character))))
        };
        let Face::Model(face) = &self.inner.face else {
            return by_name();
        };
        let charmap = face.font.charmap();
        if let Some(glyph) = charmap.map_unicode(character) {
            return Some(GlyphId(glyph.to_u32()));
        }
        if self.has_cmap(CmapTable::WindowsSymbol)
            && let Some(glyph) = self.cmap_glyph(CmapTable::WindowsSymbol, u32::from(character))
        {
            return Some(glyph);
        }
        if !charmap.has_unicode() || !character.is_ascii() {
            by_name()
        } else {
            None
        }
    }

    fn is_zapf_dingbats(&self) -> bool {
        let key = crate::library::normalized(self.name());
        key == "d050000l" || key.contains("zapfdingbats")
    }

    /// Returns the character a glyph stands for, from the font's own character map and names.
    ///
    /// Where several characters share the glyph, this is the one with the lowest code. Use
    /// [`GlyphMatcher`](crate::GlyphMatcher) for fonts that name nothing.
    #[must_use]
    pub fn char_for_glyph(&self, glyph: GlyphId) -> Option<char> {
        let chars = self.inner.chars.get_or_init(|| {
            let mut chars = HashMap::new();
            if let Face::Model(face) = &self.inner.face {
                for (code, glyph) in face.font.charmap().unicodes() {
                    // Private codes say nothing about the meaning.
                    let character = char::from_u32(code)
                        .filter(|character| !matches!(character, '\u{e000}'..='\u{f8ff}'));
                    if let Some(character) = character {
                        let known = chars.entry(glyph.to_u32()).or_insert(character);
                        *known = character.min(*known);
                    }
                }
            }
            chars
        });
        chars.get(&glyph.0).copied().or_else(|| {
            let text = glyph_name_to_unicode(&self.glyph_name(glyph)?)?;
            let mut characters = text.chars();
            characters.next().filter(|_| characters.next().is_none())
        })
    }

    /// Returns the glyph with a PostScript name.
    #[must_use]
    pub fn glyph_for_name(&self, name: &str) -> Option<GlyphId> {
        match &self.inner.face {
            Face::Model(face) => face
                .font
                .glyph_by_name(name)
                .map(|glyph| GlyphId(glyph.to_u32())),
            Face::Type1(font) => font.glyph_index(name).map(GlyphId),
        }
    }

    /// Returns the glyph for a character identifier (CID) of a PDF composite font.
    ///
    /// CID-keyed CFF fonts look it up in their charset; in all others the CID is the glyph number.
    #[must_use]
    pub fn glyph_for_cid(&self, cid: u16) -> Option<GlyphId> {
        if let Face::Model(face) = &self.inner.face
            && face.is_cid_keyed()
        {
            return face.cids().get(&cid).copied().map(GlyphId);
        }
        (u32::from(cid) < self.glyph_count()).then_some(GlyphId(u32::from(cid)))
    }

    /// Returns the PostScript name of a glyph, if the font stores one.
    #[must_use]
    pub fn glyph_name(&self, glyph: GlyphId) -> Option<String> {
        match &self.inner.face {
            Face::Model(face) => face
                .font
                .glyph_name(RawGlyphId::new(glyph.0))
                .filter(|name| !name.is_synthesized())
                .map(|name| name.as_str().to_owned()),
            Face::Type1(font) => font.glyph_name(glyph.0).map(str::to_owned),
        }
    }

    /// Returns how far a glyph moves the text position along the line.
    ///
    /// Vertical advances are positive too and point down the page. A font without vertical metrics
    /// advances by one em.
    #[must_use]
    pub fn advance(&self, glyph: GlyphId, mode: WritingMode) -> f32 {
        if glyph.0 >= self.glyph_count() {
            return 0.0;
        }
        let raw = RawGlyphId::new(glyph.0);
        let units = match (&self.inner.face, mode) {
            (Face::Type1(font), WritingMode::Horizontal) => font.advance(glyph.0),
            (Face::Model(face), WritingMode::Horizontal) => {
                let states_widths =
                    matches!(face.file, FontFile::Cff(_)) || face.has_table(b"hmtx");
                let drawn = if states_widths {
                    None
                } else {
                    let mut sink = PathBuilder::new(1.0);
                    face.draw(glyph, &mut sink)
                        .and_then(|metrics| metrics.h_advance)
                };
                drawn.unwrap_or_else(|| face.font.glyph_metrics().h_advance(raw))
            }
            (Face::Model(face), WritingMode::Vertical)
                if face.has_table(b"vhea") && face.has_table(b"vmtx") =>
            {
                face.font.glyph_metrics().v_advance(raw)
            }
            (_, WritingMode::Vertical) => return 1.0,
        };
        units / self.units_per_em()
    }

    /// Returns where the vertical origin of a glyph lies, seen from its horizontal origin.
    ///
    /// Vertical text places this point, the middle of the top of the glyph, on the text position.
    #[must_use]
    pub fn vertical_origin(&self, glyph: GlyphId) -> Point {
        let x = self.advance(glyph, WritingMode::Horizontal) / 2.0;
        let y = match &self.inner.face {
            Face::Model(face) if face.has_table(b"VORG") || face.has_table(b"vmtx") => {
                let y = face
                    .font
                    .glyph_metrics()
                    .v_origin_y(RawGlyphId::new(glyph.0));
                y / self.units_per_em()
            }
            _ => DEFAULT_VERTICAL_ORIGIN,
        };
        Point::new(x, y)
    }

    /// Returns the outline of a glyph.
    ///
    /// The path is empty for glyphs such as the space, and `None` if the glyph does not exist,
    /// cannot be read, or consists of a bitmap only.
    #[must_use]
    pub fn outline(&self, glyph: GlyphId) -> Option<Path> {
        let path = self.design_outline(glyph)?;
        Some(self.inner.synthetic.apply(path))
    }

    /// Returns the outline without synthetic styles.
    pub(crate) fn design_outline(&self, glyph: GlyphId) -> Option<Path> {
        let scale = self.units_per_em().recip();
        match &self.inner.face {
            Face::Type1(font) => {
                let path = font.outline(glyph.0)?;
                Some(path.transformed(rupdf_core::Matrix::scale(scale, scale)))
            }
            Face::Model(face) => {
                let mut sink = PathBuilder::new(scale);
                face.draw(glyph, &mut sink)?;
                Some(sink.path)
            }
        }
    }

    /// Returns the exact bounds of a glyph, empty for glyphs without ink.
    #[must_use]
    pub fn glyph_bounds(&self, glyph: GlyphId) -> Rect {
        let bounds = self
            .outline(glyph)
            .map_or(Rect::INVALID, |path| path.bounds());
        if bounds.is_valid() {
            return bounds;
        }
        // Color and bitmap glyphs have no outline of their own.
        let Face::Model(face) = &self.inner.face else {
            return Rect::default();
        };
        let extents = face.font.glyph_metrics().extents(RawGlyphId::new(glyph.0));
        extents.map_or_else(Rect::default, |extents| {
            let units = self.units_per_em();
            Rect::new(
                extents.x_bearing / units,
                (extents.y_bearing - extents.height) / units,
                (extents.x_bearing + extents.width) / units,
                extents.y_bearing / units,
            )
        })
    }

    /// Returns this font with artificial bold or slanted outlines, replacing earlier ones.
    ///
    /// Use it where a style is wanted that the family does not have. Advances stay the same.
    #[must_use]
    pub fn with_synthetic(&self, style: SyntheticStyle) -> Self {
        Self::new(self.inner.face.clone(), self.inner.traits.clone(), style)
    }

    /// Returns the artificial styles applied to the outlines.
    #[must_use]
    pub fn synthetic(&self) -> SyntheticStyle {
        self.inner.synthetic
    }
}

impl fmt::Debug for Font {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Font")
            .field("name", &self.name())
            .field("format", &self.format())
            .field("glyph_count", &self.glyph_count())
            .finish_non_exhaustive()
    }
}

impl Traits {
    fn from_model(font: &ModelFont, attributes: Option<Attributes>) -> Self {
        let find = |id| {
            let name = font.names().get(id)?.english_or_first()?;
            let name = name.name().to_string().replace('\0', "");
            Some(name.trim().to_owned()).filter(|name| !name.is_empty())
        };
        let family = find(NameId::TYPOGRAPHIC_FAMILY_NAME).or_else(|| find(NameId::FAMILY_NAME));
        let name = find(NameId::POSTSCRIPT_NAME)
            .or_else(|| find(NameId::FULL_NAME))
            .or_else(|| family.clone())
            .unwrap_or_default();
        let attributes = attributes.unwrap_or_else(|| font.default_attributes());
        let tables = font.tables();
        let os2 = tables.os2().ok();
        let mut weight = attributes.weight.value();
        if os2.is_none() {
            weight = weight.max(weight_from_name(&name).unwrap_or(weight));
        }
        let panose = os2.as_ref().map(|os2| os2.panose_10()).unwrap_or_default();
        let raw_units = font.metrics().raw_units_per_em;
        let units = if raw_units == 0 {
            font.units_per_em()
        } else {
            raw_units
        };
        let advance = |character: char| {
            let glyph = font.charmap().map_unicode(character)?;
            Some(font.glyph_metrics().h_advance(glyph))
        };
        let is_monospace = font.style_metrics().is_fixed_pitch == Some(true)
            || matches!(panose, [2, _, _, 9, ..])
            || matches!((advance('i'), advance('M')), (Some(i), Some(m)) if i == m && i > 0.0);
        // The high byte of the family class is the class: 1 to 5 and 7 have serifs, 8 has none.
        let class = os2.as_ref().map_or(0, |os2| os2.s_family_class() >> 8);
        let is_serif = match (panose, class) {
            ([2, 2..=10, ..], _) => true,
            ([2, 11..=15, ..], _) => false,
            (_, 1..=5 | 7) => true,
            (_, 8) => false,
            _ => is_serif_name(&name),
        };
        Self {
            family: family.unwrap_or_else(|| name.clone()),
            is_italic: attributes.style != Style::Normal || is_italic_name(&name),
            units: f32::from(units.max(1)),
            weight,
            is_serif,
            is_monospace,
            name,
        }
    }
}

fn is_type1(data: &[u8]) -> bool {
    let start = data.get(..1024).unwrap_or(data);
    let contains = |text: &[u8]| start.windows(text.len()).any(|window| window == text);
    data.starts_with(&[0x80, 1]) || contains(b"%!") || contains(b"/FontType")
}

fn name_contains(name: &str, words: &[&str]) -> bool {
    let name = name.to_ascii_lowercase();
    words.iter().any(|word| name.contains(word))
}

fn weight_from_name(name: &str) -> Option<f32> {
    if name_contains(name, &["black", "heavy"]) {
        Some(900.0)
    } else if name_contains(name, &["semibold", "demi"]) {
        Some(600.0)
    } else if name_contains(name, &["bold"]) {
        Some(700.0)
    } else {
        None
    }
}

fn is_italic_name(name: &str) -> bool {
    name_contains(name, &["italic", "oblique", "slanted"])
}

fn is_serif_name(name: &str) -> bool {
    const SERIF: [&str; 13] = [
        "serif", "times", "roman", "georgia", "garamond", "palatino", "bookman", "century",
        "cambria", "minion", "charis", "song", "mincho",
    ];
    name_contains(name, &SERIF) && !name_contains(name, &["sans"])
}

/// Collects an outline, scaled on the way.
struct PathBuilder {
    path: Path,
    scale: f32,
}

impl PathBuilder {
    fn new(scale: f32) -> Self {
        Self {
            path: Path::new(),
            scale,
        }
    }

    fn point(&self, x: f32, y: f32) -> Point {
        Point::new(x * self.scale, y * self.scale)
    }
}

impl PathSink for PathBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(self.point(x, y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(self.point(x, y));
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.path.quad_to(self.point(cx0, cy0), self.point(x, y));
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.path
            .curve_to(self.point(cx0, cy0), self.point(cx1, cy1), self.point(x, y));
    }

    fn close(&mut self) {
        self.path.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestFont, cid_keyed_cff};

    fn close(got: f32, want: f32) -> bool {
        (got - want).abs() < 1e-5
    }

    #[test]
    fn reads_names_metrics_and_outlines() {
        let font = TestFont::squares("Test Font", "ab").font();
        assert_eq!((font.name(), font.family()), ("Test Font", "Test Font"));
        assert_eq!(font.format(), FontFormat::TrueType);
        assert_eq!(font.glyph_count(), 3);
        assert!(close(font.units_per_em(), 1000.0));
        assert!(close(font.ascent(), 0.8) && close(font.descent(), -0.2));
        assert!(!font.is_bold() && !font.is_italic());

        let glyph = font.glyph_for_char('b').expect("mapped character");
        assert_eq!(glyph, GlyphId(2));
        assert_eq!(font.glyph_for_char('c'), None);
        assert_eq!(font.char_for_glyph(glyph), Some('b'));
        assert_eq!(font.glyph_for_cid(2), Some(glyph));
        assert_eq!(font.glyph_for_cid(3), None);
        assert!(close(font.advance(glyph, WritingMode::Horizontal), 0.6));
        assert!(close(font.advance(glyph, WritingMode::Vertical), 1.0));
        assert!(close(
            font.vertical_origin(glyph).y,
            DEFAULT_VERTICAL_ORIGIN
        ));
        let bounds = font.glyph_bounds(glyph);
        assert!(close(bounds.x0, 0.1) && close(bounds.x1, 0.41) && close(bounds.y1, 0.31));
        assert!(font.outline(GlyphId(0)).is_some_and(|path| path.is_empty()));
        assert!(font.outline(GlyphId(3)).is_none());
        assert!(font.color_glyph(glyph).is_none());
        assert!(font.variation_axes().is_empty());
    }

    #[test]
    fn missing_tables_do_not_stop_outlines() {
        for tag in [
            b"cmap", b"name", b"hmtx", b"hhea", b"head", b"maxp", b"loca",
        ] {
            let mut damaged = TestFont::squares("Test", "ab");
            damaged.omit = vec![*tag];
            let font = damaged.font();
            let drawn = (0..font.glyph_count())
                .filter_map(|glyph| font.outline(GlyphId(glyph)))
                .filter(|path| !path.is_empty());
            assert_eq!(drawn.count(), 2, "without {}", tag.escape_ascii());
        }
    }

    #[test]
    fn missing_loca_keeps_glyph_ids_after_empty_glyphs() {
        let mut damaged = TestFont::squares("Test", "a b");
        damaged.glyphs[1].1.clear();
        damaged.omit = vec![*b"loca"];
        let font = damaged.font();
        assert_eq!(font.glyph_count(), 4);
        assert!(font.outline(GlyphId(0)).is_some_and(|path| path.is_empty()));
        assert!(font.outline(GlyphId(2)).is_some_and(|path| path.is_empty()));

        let glyph_a = font.glyph_for_char('a').expect("mapped a");
        let glyph_b = font.glyph_for_char('b').expect("mapped b");
        assert_eq!(glyph_a, GlyphId(1));
        assert_eq!(glyph_b, GlyphId(3));

        let bounds_a = font.glyph_bounds(glyph_a);
        assert!(close(bounds_a.x0, 0.1) && close(bounds_a.x1, 0.4) && close(bounds_a.y1, 0.3));
        let bounds_b = font.glyph_bounds(glyph_b);
        assert!(close(bounds_b.x0, 0.1) && close(bounds_b.x1, 0.42) && close(bounds_b.y1, 0.32));
    }

    #[test]
    fn missing_widths_keep_glyphs_in_place() {
        let mut damaged = TestFont::squares("Test", "a");
        damaged.omit = vec![*b"hmtx"];
        let font = damaged.font();
        assert!(close(font.glyph_bounds(GlyphId(1)).x0, 0.1));
        assert!(font.advance(GlyphId(1), WritingMode::Horizontal) > 0.3);
    }

    #[test]
    fn symbol_codes_are_found_with_and_without_the_private_range() {
        let mut symbol = TestFont::squares("Symbols", "ab");
        symbol.cmap = (3, 0);
        symbol.code_offset = 0xF000;
        let font = symbol.font();
        assert!(font.has_cmap(CmapTable::WindowsSymbol));
        assert!(!font.has_cmap(CmapTable::WindowsUnicode));
        for code in [0x62, 0xF062] {
            let glyph = font.cmap_glyph(CmapTable::WindowsSymbol, code);
            assert_eq!(glyph, Some(GlyphId(2)));
        }
        assert_eq!(font.cmap_glyph(CmapTable::MacRoman, 0x62), None);
        assert_eq!(font.glyph_for_char('b'), Some(GlyphId(2)));
        assert_eq!(font.char_for_glyph(GlyphId(2)), None);
    }

    #[test]
    fn written_files_read_back_the_same() {
        let font = TestFont::squares("Test", "abc").font();
        let bytes = font.to_bytes().expect("an sfnt font");
        let again = Font::from_bytes(bytes.into(), 0).expect("a valid font");
        assert_eq!(again.name(), font.name());
        for glyph in (0..4).map(GlyphId) {
            assert_eq!(again.outline(glyph), font.outline(glyph));
        }
    }

    #[test]
    fn cid_keyed_fonts_use_their_charset() {
        let font = Font::from_bytes(cid_keyed_cff(&[5, 900]).into(), 0).expect("a valid font");
        assert_eq!(font.format(), FontFormat::Cff);
        assert_eq!(font.glyph_for_cid(900), Some(GlyphId(2)));
        assert_eq!(font.glyph_for_cid(1), None);
        let bounds = font.glyph_bounds(GlyphId(2));
        assert!(close(bounds.x0, 0.1) && close(bounds.x1, 0.4) && close(bounds.y1, 0.3));
        assert!(close(
            font.advance(GlyphId(2), WritingMode::Horizontal),
            0.5
        ));
    }

    #[test]
    fn synthetic_styles_show_in_the_traits() {
        let font = TestFont::squares("Test", "a").font();
        let styled = font.with_synthetic(SyntheticStyle {
            embolden: SyntheticStyle::BOLD_STRENGTH,
            slant: SyntheticStyle::ITALIC_SLANT,
        });
        assert!(styled.is_bold() && styled.is_italic());
        assert_ne!(styled.id(), font.id());
        let (plain, bold) = (
            font.glyph_bounds(GlyphId(1)),
            styled.glyph_bounds(GlyphId(1)),
        );
        assert!(bold.y1 > plain.y1 && bold.y0 < plain.y0 && bold.x1 > plain.x1);
    }

    #[test]
    fn damaged_files_never_panic() {
        assert!(Font::from_bytes(Arc::from(&b"not a font"[..]), 0).is_err());
        assert!(Font::from_bytes(Arc::from(&b"wOF2\0\x01\0\0"[..]), 0).is_err());
        for file in [
            TestFont::squares("Test", "ab").build(),
            cid_keyed_cff(&[5, 9]),
        ] {
            assert!(Font::from_bytes(file.clone().into(), 1).is_err());
            for length in 0..file.len() {
                if let Ok(font) = Font::from_bytes(Arc::from(&file[..length]), 0) {
                    let _ = font.outline(GlyphId(1));
                    let _ = font.metrics();
                }
            }
        }
    }

    fn build_ttc(faces: &[Vec<u8>]) -> Vec<u8> {
        let header_len = (12 + faces.len() * 4).next_multiple_of(4);
        let mut ttc = Vec::new();
        ttc.extend_from_slice(b"ttcf");
        ttc.extend_from_slice(&[0, 1, 0, 0]);
        ttc.extend_from_slice(&(faces.len() as u32).to_be_bytes());

        let mut face_starts = Vec::with_capacity(faces.len());
        let mut cursor = header_len;
        for face in faces {
            face_starts.push(cursor);
            cursor += face.len().next_multiple_of(4);
        }
        for &start in &face_starts {
            ttc.extend_from_slice(&(start as u32).to_be_bytes());
        }
        ttc.resize(header_len, 0);

        for (face, &start) in faces.iter().zip(&face_starts) {
            let mut shifted = face.clone();
            let num_tables = usize::from(u16::from_be_bytes([shifted[4], shifted[5]]));
            for idx in 0..num_tables {
                let off_pos = 12 + idx * 16 + 8;
                let old_off = u32::from_be_bytes(
                    shifted[off_pos..off_pos + 4]
                        .try_into()
                        .expect("4-byte offset"),
                );
                let new_off = old_off + start as u32;
                shifted[off_pos..off_pos + 4].copy_from_slice(&new_off.to_be_bytes());
            }
            ttc.extend_from_slice(&shifted);
            ttc.resize(ttc.len().next_multiple_of(4), 0);
        }
        ttc
    }

    #[test]
    fn ttc_collection_indexes_distinct_faces_and_rejects_out_of_range() {
        let face0 = TestFont::squares("CollectionZero", "ab").build();
        let face1 = TestFont::squares("CollectionOne", "xyz").build();
        let ttc: Arc<[u8]> = build_ttc(&[face0, face1]).into();

        let f0 = Font::from_bytes(Arc::clone(&ttc), 0).expect("TTC face 0 loads");
        let f1 = Font::from_bytes(Arc::clone(&ttc), 1).expect("TTC face 1 loads");
        assert!(Font::from_bytes(Arc::clone(&ttc), 2).is_err());

        assert_eq!(f0.name(), "CollectionZero");
        assert_eq!(f0.glyph_count(), 3);
        assert_eq!(f0.glyph_for_char('a'), Some(GlyphId(1)));
        assert_eq!(f0.glyph_for_char('z'), None);

        assert_eq!(f1.name(), "CollectionOne");
        assert_eq!(f1.glyph_count(), 4);
        assert_eq!(f1.glyph_for_char('z'), Some(GlyphId(3)));
        assert_eq!(f1.glyph_for_char('a'), None);

        let subset1 = crate::subset::subset_truetype_with(
            &ttc,
            1,
            &std::collections::BTreeSet::from([3]),
            &crate::subset::CmapPolicy::Keep,
        )
        .expect("TTC face 1 subsets cleanly");
        let loaded_subset1 =
            Font::from_bytes(subset1.into(), 0).expect("subset of TTC face 1 loads");
        assert_eq!(loaded_subset1.outline(GlyphId(3)), f1.outline(GlyphId(3)));
    }
}
