//! Collects the text of a page from its drawing events.

use std::collections::HashMap;
use std::mem;
use std::num::NonZeroU16;
use std::sync::{Arc, OnceLock};

use rupdf_color::{ColorSpace, Converter};
use rupdf_core::{CancelToken, ColorRgba8, Matrix, Path, Point, Quad, Rect};
use rupdf_display::{
    Device, DeviceError, DisplayList, Event, Image, MetatextKind, Paint, ReplayOptions, Text,
    TextFont, TextGlyph, TextSpan,
};
use rupdf_font::{Font, FontLibrary, GlyphMatcher, WritingMode};

use crate::frame::{Frame, overlap, touches};
use crate::letters::{is_mark, is_private, is_rtl, split_ligature};
use crate::raw::{RawBlock, RawChar, RawContent, RawImage, Shapes};
use crate::shapes::{PaintedPath, Painting, is_rectangle};
use crate::tags::{TagTree, structure_id};
use crate::{
    FontId, FontInfo, LanguageId, Metatext, StextOptions, Style, TextChar, TextPage, VectorBlock,
    assemble,
};

/// How many events are handled between two checks for cancellation.
const CANCEL_INTERVAL: u32 = 64;
/// Height above and depth below the baseline of fonts that do not state them, in em.
const DEFAULT_ASCENT: f32 = 0.8;
const DEFAULT_DESCENT: f32 = -0.2;
/// Taller stated metrics, in em, are not believed.
const MAX_ASCENT: f32 = 3.0;
/// Where vertical text places a glyph of a font without metrics, seen from its origin, in em.
const DEFAULT_VERTICAL_ORIGIN: Point = Point::new(0.5, 0.88);
/// Characters compared when looking for an earlier copy at one place.
const MAX_COPIES_CHECKED: usize = 8;
/// Open descriptions searched for the alternate text of an image.
const MAX_METATEXT_CHECKED: usize = 16;
/// Vectors compared when merging those that touch.
const MAX_VECTORS_CHECKED: usize = 8;
/// Greatest gap in points between vectors that touch.
const VECTOR_GAP: f32 = 1.0;
/// Copies closer than this, in em, are at the same place.
const SAME_PLACE: f32 = 0.005;

static BUNDLED_MATCHER: OnceLock<Arc<GlyphMatcher>> = OnceLock::new();

/// Lazily builds a glyph-shape matcher from the 14 bundled standard PDF fonts.
fn bundled_glyph_matcher() -> &'static Arc<GlyphMatcher> {
    BUNDLED_MATCHER.get_or_init(|| {
        let library = FontLibrary::bundled();
        let mut matcher = GlyphMatcher::new();
        const LATIN_FONTS: [&str; 12] = [
            "Helvetica",
            "Helvetica-Bold",
            "Helvetica-Oblique",
            "Helvetica-BoldOblique",
            "Times-Roman",
            "Times-Bold",
            "Times-Italic",
            "Times-BoldItalic",
            "Courier",
            "Courier-Bold",
            "Courier-Oblique",
            "Courier-BoldOblique",
        ];
        const EXTRA_PUNCTUATION: [char; 19] = [
            '\u{2013}', '\u{2014}', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201C}', '\u{201D}',
            '\u{201E}', '\u{2020}', '\u{2021}', '\u{2022}', '\u{2026}', '\u{2030}', '\u{2039}',
            '\u{203A}', '\u{20AC}', '\u{2122}', '\u{FB01}', '\u{FB02}',
        ];
        for name in LATIN_FONTS {
            if let Some(font) = library.standard14(name) {
                matcher.add(&font, '!'..='~');
                matcher.add(&font, '\u{00A1}'..='\u{017F}');
                matcher.add(&font, EXTRA_PUNCTUATION);
            }
        }
        if let Some(symbol) = library.standard14("Symbol") {
            matcher.add(&symbol, '\u{0391}'..='\u{03C9}');
        }
        Arc::new(matcher)
    })
}

/// The current clip.
#[derive(Debug, Clone, Copy)]
struct Scope {
    area: Rect,
    /// Inside a soft mask, which is not page content.
    is_hidden: bool,
}

/// Tells fonts apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FontKey {
    File(u64),
    Program(usize),
}

/// Where a character was painted, in steps that depend on its size.
type Place = (char, i32, i64, i64);

/// Metatext that has not ended yet.
#[derive(Debug)]
struct OpenMetatext {
    kind: MetatextKind,
    text: Arc<str>,
    area: Rect,
    /// Whether the text replaces the characters inside it.
    replaces: bool,
}

/// How the text of a glyph was found.
enum Reading {
    /// The glyph only extends the character before it.
    Continues,
    /// The letters are in the buffer.
    Letters(Style),
}

/// Extracts the text of one page from its drawing events.
///
/// Send it the events of a page without a restricted area, then call
/// [`TextDevice::into_page`]. [`TextPage::from_display_list`] does both.
#[derive(Debug)]
pub struct TextDevice {
    bounds: Rect,
    options: StextOptions,
    matcher: Option<Arc<GlyphMatcher>>,
    cancel: CancelToken,
    scope: Scope,
    outer: Vec<Scope>,
    chars: Vec<RawChar>,
    /// Images and vectors.
    blocks: Vec<RawBlock>,
    shapes: Shapes,
    fonts: Vec<FontInfo>,
    font_ids: HashMap<FontKey, FontId>,
    languages: Vec<Arc<str>>,
    tags: TagTree,
    open_metatext: Vec<OpenMetatext>,
    metatext: Vec<Metatext>,
    /// Characters painted inside replacement text.
    replaced: Option<Vec<RawChar>>,
    copies: HashMap<Place, Vec<usize>>,
    /// Characters found for glyphs without a Unicode value.
    recovered: HashMap<(FontId, u32), Option<char>>,
    last_paint: Option<(Paint, ColorRgba8)>,
    /// Letters of the current glyph.
    letters: Vec<char>,
    seq: u32,
    warnings: Vec<String>,
    has_dropped_chars: bool,
    has_dropped_shapes: bool,
}

/// Everything the glyphs of a span have in common.
struct SpanLook {
    /// Maps em space to page space, without translation.
    linear: Matrix,
    frame: Frame,
    is_vertical: bool,
    size: f32,
    color: ColorRgba8,
    style: Style,
    font: FontId,
    ascent: f32,
    descent: f32,
    language: Option<LanguageId>,
}

impl TextDevice {
    /// Creates a device for a page with the given bounds.
    #[must_use]
    pub fn new(bounds: Rect, options: StextOptions) -> Self {
        let matcher = options
            .recover_text
            .then(|| Arc::clone(bundled_glyph_matcher()));
        Self {
            bounds,
            options,
            matcher,
            cancel: CancelToken::new(),
            scope: Scope {
                area: Rect::INFINITE,
                is_hidden: false,
            },
            outer: Vec::new(),
            chars: Vec::new(),
            blocks: Vec::new(),
            shapes: Shapes::default(),
            fonts: Vec::new(),
            font_ids: HashMap::new(),
            languages: Vec::new(),
            tags: TagTree::default(),
            open_metatext: Vec::new(),
            metatext: Vec::new(),
            replaced: None,
            copies: HashMap::new(),
            recovered: HashMap::new(),
            last_paint: None,
            letters: Vec::new(),
            seq: 0,
            warnings: Vec::new(),
            has_dropped_chars: false,
            has_dropped_shapes: false,
        }
    }

    /// Recognizes characters without a Unicode value by their shapes.
    #[must_use]
    pub fn with_glyph_matcher(mut self, matcher: Arc<GlyphMatcher>) -> Self {
        self.matcher = Some(matcher);
        self
    }

    /// Stops the work when `cancel` is cancelled.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Groups what was collected and returns the finished page.
    ///
    /// # Errors
    ///
    /// Returns [`DeviceError::Cancelled`] when the work was cancelled.
    pub fn into_page(mut self) -> Result<TextPage, DeviceError> {
        while !self.open_metatext.is_empty() {
            self.end_metatext();
        }
        if self.has_dropped_chars {
            self.warnings.push(format!(
                "the page has more than {} characters; the rest was left out",
                self.options.tuning.max_characters
            ));
        }
        if self.has_dropped_shapes {
            self.warnings.push(format!(
                "the page has more than {} lines or boxes; tables and underlines may be missed",
                self.options.tuning.max_rules
            ));
        }
        let page = TextPage {
            bounds: self.bounds,
            fonts: self.fonts,
            languages: self.languages,
            metatext: self.metatext,
            warnings: self.warnings,
            ..TextPage::default()
        };
        let content = assemble::Content {
            chars: self.chars,
            blocks: self.blocks,
            shapes: self.shapes,
            tags: self.tags.finish(),
        };
        Ok(assemble::build(page, content, &self.options, &self.cancel)?)
    }

    fn push_scope(&mut self, area: Rect, is_hidden: bool) {
        self.outer.push(self.scope);
        self.scope = Scope { area, is_hidden };
    }

    fn narrow(&mut self, area: Rect) {
        self.push_scope(overlap(area, self.scope.area), self.scope.is_hidden);
    }

    /// Notes that something was painted, for the area of open metatext.
    fn touch(&mut self, area: Rect) {
        if let Some(open) = self.open_metatext.last_mut() {
            open.area = open.area.enclose(area);
        }
    }

    /// Returns `true` when the options exclude content of this area.
    fn is_excluded(&self, area: Rect) -> bool {
        (self.options.clip && !touches(area, self.scope.area))
            || self
                .options
                .clip_rect
                .is_some_and(|clip| !touches(area, clip))
    }

    fn color(&mut self, paint: &Paint) -> ColorRgba8 {
        if let Some((last, color)) = &self.last_paint
            && last.space == paint.space
            && last.components == paint.components
            && last.alpha == paint.alpha
            && last.params == paint.params
        {
            return *color;
        }
        let mut rgb = [0.0; 3];
        if let Ok(converter) = Converter::new(&paint.space, &ColorSpace::device_rgb(), paint.params)
        {
            converter.convert(&paint.components, &mut rgb);
        }
        // Float-to-integer casts saturate, and NaN becomes 0.
        let [r, g, b, a] =
            [rgb[0], rgb[1], rgb[2], paint.alpha].map(|v: f32| (v * 255.0).round() as u8);
        let color = ColorRgba8::rgba(r, g, b, a);
        self.last_paint = Some((paint.clone(), color));
        color
    }

    fn font(&mut self, font: &TextFont) -> FontId {
        let key = match font {
            TextFont::Font(font) => FontKey::File(font.id()),
            TextFont::Program(program) => {
                FontKey::Program(Arc::as_ptr(program).cast::<()>() as usize)
            }
        };
        if let Some(&id) = self.font_ids.get(&key) {
            return id;
        }
        let Ok(number) = u16::try_from(self.fonts.len()) else {
            // More fonts than any real page has share the last number.
            return FontId(u16::MAX);
        };
        self.fonts
            .push(describe(font, self.options.accurate_ascenders));
        self.font_ids.insert(key, FontId(number));
        FontId(number)
    }

    fn language(&mut self, tag: &Arc<str>) -> Option<LanguageId> {
        // Pages use few languages, so a search is fast enough; the limit keeps it so.
        const MAX_LANGUAGES: usize = 256;
        let index = match self.languages.iter().position(|known| known == tag) {
            Some(index) => index,
            None if self.languages.len() < MAX_LANGUAGES => {
                self.languages.push(Arc::clone(tag));
                self.languages.len() - 1
            }
            None => return None,
        };
        let number = u16::try_from(index + 1).ok()?;
        NonZeroU16::new(number).map(LanguageId)
    }

    fn add_text(&mut self, text: &Text, transform: Matrix, paint: Option<&Paint>, painted: Style) {
        if self.scope.is_hidden {
            return;
        }
        let color = paint.map_or(ColorRgba8::BLACK, |paint| self.color(paint));
        for span in &text.spans {
            self.add_span(span, transform, color, painted);
        }
    }

    fn add_span(&mut self, span: &TextSpan, transform: Matrix, color: ColorRgba8, painted: Style) {
        let without_offset = |matrix: Matrix| Matrix {
            e: 0.0,
            f: 0.0,
            ..matrix
        };
        let linear = without_offset(span.matrix).concat(without_offset(transform));
        // The height decides the size, so that condensed text keeps its size.
        let height = linear.c.hypot(linear.d);
        let size = if height > 0.0 {
            height
        } else {
            linear.expansion()
        };
        if !(linear.is_finite() && size.is_finite() && size > 0.0) {
            return;
        }
        let is_vertical = span.writing_mode == WritingMode::Vertical;
        let font = self.font(&span.font);
        let (style, ascent, descent) = self.fonts.get(usize::from(font.0)).map_or(
            (Style::default(), DEFAULT_ASCENT, DEFAULT_DESCENT),
            |info| (info.style, info.ascent, info.descent),
        );
        let look = SpanLook {
            linear,
            frame: Frame::new(if is_vertical {
                Point::new(-linear.c, -linear.d)
            } else {
                Point::new(linear.a, linear.b)
            }),
            is_vertical,
            size,
            color,
            style: style | painted,
            font,
            ascent,
            descent,
            language: span.language.as_ref().and_then(|tag| self.language(tag)),
        };
        // Whether the glyph before this one was kept, so that this one can extend it.
        let mut has_previous = false;
        for glyph in &span.glyphs {
            has_previous = self.add_glyph(span, glyph, transform, &look, has_previous);
        }
    }

    /// Adds a glyph and returns whether it was kept.
    fn add_glyph(
        &mut self,
        span: &TextSpan,
        glyph: &TextGlyph,
        transform: Matrix,
        look: &SpanLook,
        has_previous: bool,
    ) -> bool {
        let origin = transform.transform_point(glyph.origin);
        if !(origin.x.is_finite() && origin.y.is_finite()) {
            return false;
        }
        let place = Matrix {
            e: origin.x,
            f: origin.y,
            ..look.linear
        };
        let advance = if glyph.advance.is_finite() {
            glyph.advance
        } else {
            0.0
        };
        let (pen, end, area) = self.measure(span, glyph, advance, look);
        let (pen, end) = (place.transform_point(pen), place.transform_point(end));
        let quad = place.transform_quad(Quad {
            ul: Point::new(area.x0, area.y1),
            ur: Point::new(area.x1, area.y1),
            ll: Point::new(area.x0, area.y0),
            lr: Point::new(area.x1, area.y0),
        });
        let bounds = quad.bounds();
        self.touch(bounds);
        let reading = self.read_letters(span, glyph, look.font, has_previous);
        let Reading::Letters(found) = reading else {
            let last = match &mut self.replaced {
                Some(replaced) => replaced.last_mut(),
                None => self.chars.last_mut(),
            };
            if let Some(last) = last {
                extend(last, pen, end, quad);
            }
            return true;
        };
        if self.letters.is_empty() || self.is_excluded(bounds) {
            return false;
        }
        let mut style = look.style | found;
        if !touches(bounds, self.scope.area) {
            style |= Style::CLIPPED;
        }
        let letters = mem::take(&mut self.letters);
        let whole = RawChar {
            ch: TextChar {
                c: letters.first().copied().unwrap_or(' '),
                origin,
                quad,
                size: look.size,
                color: look.color,
                style,
                bidi_level: span.bidi_level,
                font: look.font,
                language: look.language,
                structure: structure_id(self.tags.current()),
            },
            pen,
            end,
            frame: look.frame,
            is_vertical: look.is_vertical,
            starts: !(has_previous && letters.first().is_some_and(|c| is_mark(*c))),
            node: self.tags.current(),
            seq: self.seq,
        };
        let is_kept = if let Some(replaced) = &mut self.replaced {
            replaced.extend(split(&whole, &letters));
            true
        } else {
            self.keep(&whole, &letters)
        };
        self.letters = letters;
        is_kept
    }

    /// Returns the start and end of a glyph on its baseline, and its box, all in em.
    fn measure(
        &self,
        span: &TextSpan,
        glyph: &TextGlyph,
        advance: f32,
        look: &SpanLook,
    ) -> (Point, Point, Rect) {
        let (pen, end, mut area) = if look.is_vertical {
            let top = match (&span.font, glyph.id) {
                (TextFont::Font(font), Some(id)) => font.vertical_origin(id),
                _ => DEFAULT_VERTICAL_ORIGIN,
            };
            let end = Point::new(top.x, top.y - advance);
            (top, end, Rect::new(top.x - 0.5, end.y, top.x + 0.5, top.y))
        } else {
            (
                Point::new(0.0, 0.0),
                Point::new(advance, 0.0),
                Rect::new(0.0, look.descent, advance, look.ascent),
            )
        };
        if self.options.accurate_bboxes || self.options.accurate_side_bearings {
            let ink = glyph
                .id
                .map_or(Rect::INVALID, |id| span.font.glyph_bounds(id));
            if !ink.is_empty() {
                if self.options.accurate_bboxes {
                    area = ink;
                } else {
                    area.x0 = area.x0.min(ink.x0);
                    area.x1 = area.x1.max(ink.x1);
                }
            }
        }
        (pen, end, area)
    }

    /// Finds the letters that a glyph stands for and puts them into the buffer.
    fn read_letters(
        &mut self,
        span: &TextSpan,
        glyph: &TextGlyph,
        font: FontId,
        has_previous: bool,
    ) -> Reading {
        let text = span.glyph_text(glyph);
        // Glyphs with a code come from a document that could not say what they mean. Without one
        // they were shaped, and an empty text means that they belong to the glyph before.
        if text.is_empty() && glyph.code == 0 && has_previous {
            return Reading::Continues;
        }
        self.letters.clear();
        let is_meaningful = |c: char| c != char::REPLACEMENT_CHARACTER && !is_private(c);
        if text.chars().any(is_meaningful) {
            add_letters(&mut self.letters, text, &self.options);
            return Reading::Letters(Style::default());
        }
        let has_private = text.chars().any(is_private);
        if let Some(c) = self.recover(span, glyph, font, has_private) {
            add_letters(&mut self.letters, c.encode_utf8(&mut [0; 4]), &self.options);
            return Reading::Letters(Style::default());
        }
        if has_private {
            self.letters.extend(text.chars());
            return Reading::Letters(Style::default());
        }
        let code = (self.options.use_code_for_unknown && glyph.code != 0).then_some(glyph.code);
        let number = glyph
            .id
            .filter(|_| self.options.use_glyph_for_unknown)
            .map(|id| id.0);
        let stand_in = code
            .or(number)
            .and_then(char::from_u32)
            .filter(|c| !c.is_control());
        self.letters
            .push(stand_in.unwrap_or(char::REPLACEMENT_CHARACTER));
        Reading::Letters(Style::UNKNOWN)
    }

    /// Asks the font, then the glyph matcher, what a glyph means.
    fn recover(
        &mut self,
        span: &TextSpan,
        glyph: &TextGlyph,
        font_id: FontId,
        has_private: bool,
    ) -> Option<char> {
        let (TextFont::Font(font), Some(glyph)) = (&span.font, glyph.id) else {
            return None;
        };
        let matcher = self.matcher.as_deref().or_else(|| {
            self.options
                .recover_text
                .then(|| bundled_glyph_matcher().as_ref())
        });
        *self.recovered.entry((font_id, glyph.0)).or_insert_with(|| {
            let stated = if has_private {
                None
            } else {
                font.char_for_glyph(glyph)
            };
            stated
                .filter(|c| !is_private(*c) && !c.is_control())
                .or_else(|| Some(matcher?.identify(font, glyph)?.character))
        })
    }

    /// Stores the letters of a glyph, unless it repeats one that is already there.
    fn keep(&mut self, whole: &RawChar, letters: &[char]) -> bool {
        if !self.has_room(letters.len()) || self.is_copy(whole) {
            return false;
        }
        self.chars.extend(split(whole, letters));
        true
    }

    /// Returns `true` when more characters fit, and remembers when they do not.
    fn has_room(&mut self, count: usize) -> bool {
        let fits = self.chars.len().saturating_add(count) <= self.options.tuning.max_characters;
        self.has_dropped_chars |= !fits;
        fits
    }

    /// Looks for the same character at the same place, and adds what the copy tells about it.
    ///
    /// Documents paint text twice to make it bold, to outline it, or to give it a shadow.
    fn is_copy(&mut self, new: &RawChar) -> bool {
        let tuning = &self.options.tuning;
        // Sizes that share an exponent share a grid, whose cells are as wide as the limit.
        let exponent = new.ch.size.log2().ceil();
        let step = tuning.duplicate_distance * exponent.exp2();
        let column = (new.pen.x / step).floor() as i64;
        let row = (new.pen.y / step).floor() as i64;
        let place = |x: i64, y: i64| (new.ch.c, exponent as i32, x, y);
        let size = new.ch.size;
        let mut found = None;
        'search: for x in column.saturating_sub(1)..=column.saturating_add(1) {
            for y in row.saturating_sub(1)..=row.saturating_add(1) {
                let Some(known) = self.copies.get(&place(x, y)) else {
                    continue;
                };
                for &index in known.iter().rev().take(MAX_COPIES_CHECKED) {
                    let Some(old) = self.chars.get(index) else {
                        continue;
                    };
                    let distance = (old.pen.x - new.pen.x).hypot(old.pen.y - new.pen.y) / size;
                    if distance <= tuning.duplicate_distance
                        && (old.ch.size - size).abs() <= 0.1 * size
                        && old.frame.is_parallel(new.frame, 0.1)
                    {
                        found = Some((index, distance));
                        break 'search;
                    }
                }
            }
        }
        let Some((index, distance)) = found else {
            self.copies
                .entry(place(column, row))
                .or_default()
                .push(self.chars.len());
            return false;
        };
        let detects_bold = self.options.collect_styles && distance <= tuning.fake_bold_distance;
        // The letters of a split ligature all belong to the glyph that was painted twice.
        let cluster = self
            .chars
            .get_mut(index..)
            .unwrap_or_default()
            .iter_mut()
            .enumerate()
            .take_while(|(offset, raw)| *offset == 0 || !raw.starts)
            .map(|(_, raw)| &mut raw.ch);
        for old in cluster {
            let was_visible = !old.style.contains(Style::INVISIBLE);
            if !new.ch.style.contains(Style::CLIPPED) {
                old.style = old.style.without(Style::CLIPPED);
            }
            if new.ch.style.contains(Style::INVISIBLE) {
                continue;
            }
            let same_color = old.color == new.ch.color;
            let painted = Style::FILLED | Style::STROKED;
            let (before, now) = (
                old.style.intersection(painted),
                new.ch.style.intersection(painted),
            );
            // The same color on top of itself, moved a little or as an outline, thickens the text.
            let is_thicker =
                !before.is_empty() && !now.is_empty() && (distance > SAME_PLACE || before != now);
            if detects_bold && was_visible && same_color && is_thicker {
                old.style |= Style::BOLD;
            }
            old.style = old.style.without(Style::INVISIBLE) | now;
            if !now.is_empty() {
                old.color = new.ch.color;
            }
        }
        true
    }

    fn begin_metatext(&mut self, kind: MetatextKind, text: &Arc<str>) {
        let replaces = kind == MetatextKind::ActualText
            && !self.options.ignore_actual_text
            && !self.scope.is_hidden
            && self.replaced.is_none();
        if replaces {
            self.replaced = Some(Vec::new());
        }
        self.open_metatext.push(OpenMetatext {
            kind,
            text: Arc::clone(text),
            area: Rect::INVALID,
            replaces,
        });
    }

    fn end_metatext(&mut self) {
        let Some(ended) = self.open_metatext.pop() else {
            return;
        };
        self.touch(ended.area);
        if ended.replaces {
            let painted = self.replaced.take().unwrap_or_default();
            self.replace(&ended.text, painted, ended.area);
        }
        self.metatext.push(Metatext {
            kind: ended.kind,
            text: ended.text,
            bbox: ended.area,
        });
    }

    /// Stores `text` in the places of the characters painted for it.
    fn replace(&mut self, text: &str, mut painted: Vec<RawChar>, area: Rect) {
        let mut letters = Vec::new();
        add_letters(&mut letters, text, &self.options);
        let Some(&first) = letters.first() else {
            return;
        };
        if painted.is_empty() {
            // The text was drawn as a picture.
            if let Some(whole) = self.stand_in(area, first) {
                self.keep(&whole, &letters);
            }
            return;
        }
        let runs_left = matches!(
            (painted.first(), painted.last()),
            (Some(first), Some(last)) if first.frame.u(first.pen) > first.frame.u(last.pen)
        );
        if letters.iter().any(|c| is_rtl(*c)) && !runs_left {
            painted.reverse();
        }
        // The letters can be closer together than copies, so only the first one is checked.
        let placed = distribute(&letters, &painted);
        let is_copy = placed.first().is_some_and(|first| self.is_copy(first));
        if !is_copy && self.has_room(placed.len()) {
            self.chars.extend(placed);
        }
    }

    /// Returns a character that fills an area without any glyphs.
    fn stand_in(&self, area: Rect, c: char) -> Option<RawChar> {
        if !area.is_valid() || area.is_infinite() || self.is_excluded(area) {
            return None;
        }
        let size = area.height().max(1.0);
        let baseline = area.y1 + size * DEFAULT_DESCENT;
        let pen = Point::new(area.x0, baseline);
        Some(RawChar {
            ch: TextChar {
                c,
                origin: pen,
                quad: Quad::from_rect(area),
                size,
                color: ColorRgba8::BLACK,
                style: Style::FILLED,
                bidi_level: 0,
                font: FontId(u16::MAX),
                language: None,
                structure: structure_id(self.tags.current()),
            },
            pen,
            end: Point::new(area.x1, baseline),
            frame: Frame::HORIZONTAL,
            is_vertical: false,
            starts: true,
            node: self.tags.current(),
            seq: self.seq,
        })
    }

    fn add_path(&mut self, bounds: Rect, path: &Path, transform: Matrix, painting: Painting) {
        if self.scope.is_hidden || !bounds.is_valid() {
            return;
        }
        self.touch(overlap(bounds, self.scope.area));
        if self.is_excluded(bounds) {
            return;
        }
        let (color, is_stroked) = match painting {
            Painting::Fill(color) => (color, false),
            Painting::Stroke(color, _) => (color, true),
        };
        if self.options.vectors {
            let vector = VectorBlock {
                is_stroked,
                is_rectangle: is_rectangle(path, transform),
                color,
            };
            self.add_vector(vector, bounds);
        }
        if color.a == 0 {
            return;
        }
        let painted = PaintedPath {
            path,
            transform,
            painting,
            clip: self.scope.area,
            seq: self.seq,
        };
        if !self.shapes.add(&painted, &self.options.tuning) {
            self.has_dropped_shapes = true;
        }
    }

    fn add_vector(&mut self, vector: VectorBlock, bounds: Rect) {
        if self.options.fuzzy_vectors {
            let touching = self
                .blocks
                .iter_mut()
                .rev()
                .take(MAX_VECTORS_CHECKED)
                .find(|known| {
                    matches!(&known.content, RawContent::Vector(other) if *other == vector)
                        && is_continued(known.bbox, bounds)
                });
            if let Some(known) = touching {
                known.bbox = known.bbox.enclose(bounds);
                return;
            }
        }
        self.blocks.push(RawBlock {
            content: RawContent::Vector(vector),
            bbox: bounds,
            node: self.tags.current(),
            seq: self.seq,
        });
    }

    fn add_image(
        &mut self,
        image: &Image,
        transform: Matrix,
        bounds: Rect,
        stencil_color: Option<ColorRgba8>,
    ) {
        if self.scope.is_hidden || !bounds.is_valid() {
            return;
        }
        let visible = overlap(bounds, self.scope.area);
        self.touch(visible);
        if !self.options.preserve_images || self.is_excluded(bounds) {
            return;
        }
        let alternate = self
            .open_metatext
            .iter()
            .rev()
            .take(MAX_METATEXT_CHECKED)
            .find(|open| open.kind == MetatextKind::Alternate)
            .map(|open| Arc::clone(&open.text));
        self.blocks.push(RawBlock {
            content: RawContent::Image(RawImage {
                image: image.clone(),
                transform,
                alternate,
                stencil_color,
            }),
            bbox: if visible.is_valid() { visible } else { bounds },
            node: self.tags.current(),
            seq: self.seq,
        });
    }
}

impl Device for TextDevice {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        self.seq = self.seq.saturating_add(1);
        if self.seq.is_multiple_of(CANCEL_INTERVAL) {
            self.cancel.check()?;
        }
        match event {
            Event::FillText {
                text,
                transform,
                paint,
            } => self.add_text(text, *transform, Some(paint), Style::FILLED),
            Event::StrokeText {
                text,
                transform,
                paint,
                ..
            } => self.add_text(text, *transform, Some(paint), Style::STROKED),
            Event::IgnoreText { text, transform } => {
                self.add_text(text, *transform, None, Style::INVISIBLE);
            }
            Event::ClipText { text, transform }
            | Event::ClipStrokeText {
                text, transform, ..
            } => {
                self.add_text(text, *transform, None, Style::default());
                self.narrow(event.bounds());
            }
            Event::FillPath {
                path,
                transform,
                paint,
                ..
            } => {
                let painting = Painting::Fill(self.color(paint));
                self.add_path(event.bounds(), path, *transform, painting);
            }
            Event::StrokePath {
                path,
                style,
                transform,
                paint,
            } => {
                let width = style.width.abs() * transform.expansion();
                let painting = Painting::Stroke(self.color(paint), width);
                self.add_path(event.bounds(), path, *transform, painting);
            }
            Event::FillImage {
                image, transform, ..
            } => self.add_image(image, *transform, event.bounds(), None),
            Event::FillStencil {
                image,
                transform,
                paint,
            } => {
                let color = self.color(paint);
                self.add_image(image, *transform, event.bounds(), Some(color));
            }
            Event::FillShading { .. } => {
                if !self.scope.is_hidden {
                    self.touch(overlap(event.bounds(), self.scope.area));
                }
            }
            Event::ClipPath { .. }
            | Event::ClipStrokePath { .. }
            | Event::ClipStencil { .. }
            | Event::BeginGroup(_) => self.narrow(event.bounds()),
            Event::BeginMask(_) => {
                self.push_scope(overlap(event.bounds(), self.scope.area), true);
            }
            // The finished mask clips until its `PopClip`.
            Event::EndMask => {
                self.scope.is_hidden = self.outer.last().is_some_and(|outer| outer.is_hidden);
            }
            // The first cell is read where it is defined; its copies show the same text.
            Event::BeginTile(_) => self.push_scope(Rect::INFINITE, self.scope.is_hidden),
            Event::PopClip | Event::EndGroup | Event::EndTile => {
                if let Some(outer) = self.outer.pop() {
                    self.scope = outer;
                }
            }
            Event::BeginStructure { role, name, index } => self.tags.begin(*role, name, *index),
            Event::EndStructure => self.tags.end(),
            Event::BeginMetatext { kind, text } => self.begin_metatext(*kind, text),
            Event::EndMetatext => self.end_metatext(),
            _ => {}
        }
        Ok(())
    }
}

impl TextPage {
    /// Extracts the text of a recorded page.
    ///
    /// # Errors
    ///
    /// Returns [`DeviceError::Cancelled`] when `cancel` was cancelled.
    pub fn from_display_list(
        list: &DisplayList,
        options: &StextOptions,
        cancel: &CancelToken,
    ) -> Result<Self, DeviceError> {
        let mut device =
            TextDevice::new(list.bounds(), options.clone()).with_cancel(cancel.clone());
        let replay = ReplayOptions {
            cancel: cancel.clone(),
            ..ReplayOptions::default()
        };
        list.replay(&mut device, &replay)?;
        device.into_page()
    }
}

/// Collects what is known about a font.
fn describe(font: &TextFont, measures_letters: bool) -> FontInfo {
    let mut style = Style::default();
    let (mut ascent, mut descent) = (DEFAULT_ASCENT, DEFAULT_DESCENT);
    match font {
        TextFont::Font(font) => {
            for (has_it, property) in [
                (font.is_bold(), Style::BOLD),
                (font.is_italic(), Style::ITALIC),
                (font.is_serif(), Style::SERIF),
                (font.is_monospace(), Style::MONOSPACE),
            ] {
                if has_it {
                    style |= property;
                }
            }
            (ascent, descent) = (font.ascent(), font.descent());
            if measures_letters {
                (ascent, descent) = measure_letters(font).unwrap_or((ascent, descent));
            }
        }
        TextFont::Program(program) => {
            let name = program.name().to_ascii_lowercase();
            for (part, property) in [
                ("bold", Style::BOLD),
                ("italic", Style::ITALIC),
                ("oblique", Style::ITALIC),
                ("mono", Style::MONOSPACE),
                ("courier", Style::MONOSPACE),
            ] {
                if name.contains(part) {
                    style |= property;
                }
            }
        }
    }
    let height = ascent - descent;
    if !(height > 0.0 && ascent.abs() <= MAX_ASCENT && descent.abs() <= MAX_ASCENT) {
        (ascent, descent) = (DEFAULT_ASCENT, DEFAULT_DESCENT);
    }
    FontInfo {
        name: font.name().to_owned(),
        style,
        ascent,
        descent,
        source: font.clone(),
    }
}

/// Measures the height and depth of a font's letters.
fn measure_letters(font: &Font) -> Option<(f32, f32)> {
    let area = "AHbdfhklgjpqy(|"
        .chars()
        .filter_map(|c| font.glyph_for_char(c))
        .map(|glyph| font.glyph_bounds(glyph))
        .filter(|bounds| !bounds.is_empty())
        .fold(Rect::INVALID, Rect::enclose);
    (area.is_valid() && area.y1 > 0.0).then_some((area.y1, area.y0.min(0.0)))
}

/// Adds the characters of `text` as the options ask for them.
fn add_letters(letters: &mut Vec<char>, text: &str, options: &StextOptions) {
    for c in text.chars() {
        if c.is_whitespace() {
            letters.push(if options.preserve_whitespace { c } else { ' ' });
        } else if c.is_control() {
            // Control characters show nothing.
        } else if let Some(parts) = split_ligature(c).filter(|_| !options.preserve_ligatures) {
            letters.extend(parts.chars());
        } else {
            letters.push(c);
        }
    }
}

/// Divides a character between the letters it stands for.
fn split<'a>(whole: &'a RawChar, letters: &'a [char]) -> impl Iterator<Item = RawChar> + 'a {
    let count = letters.len().max(1) as f32;
    let is_rtl = letters.iter().any(|c| is_rtl(*c));
    letters.iter().enumerate().map(move |(index, &c)| {
        let place = if is_rtl {
            letters.len() - 1 - index
        } else {
            index
        };
        let mut raw = part(whole, place as f32 / count, (place + 1) as f32 / count);
        raw.ch.c = c;
        raw.starts = whole.starts && index == 0;
        raw
    })
}

/// Makes a character cover the glyph after it as well.
fn extend(raw: &mut RawChar, pen: Point, end: Point, quad: Quad) {
    let frame = raw.frame;
    if frame.u(end) > frame.u(raw.end) {
        raw.end = end;
        (raw.ch.quad.ur, raw.ch.quad.lr) = (quad.ur, quad.lr);
    } else if frame.u(pen) < frame.u(raw.pen) {
        raw.pen = pen;
        (raw.ch.quad.ul, raw.ch.quad.ll) = (quad.ul, quad.ll);
    }
}

/// Returns the part of a character between two shares of its advance.
fn part(whole: &RawChar, from: f32, to: f32) -> RawChar {
    if from <= 0.0 && to >= 1.0 {
        return *whole;
    }
    let between = |a: Point, b: Point, share: f32| {
        Point::new(a.x + (b.x - a.x) * share, a.y + (b.y - a.y) * share)
    };
    let mut raw = *whole;
    let Quad { ul, ur, ll, lr } = whole.ch.quad;
    raw.ch.quad = if whole.is_vertical {
        Quad {
            ul: between(ul, ll, from),
            ur: between(ur, lr, from),
            ll: between(ul, ll, to),
            lr: between(ur, lr, to),
        }
    } else {
        Quad {
            ul: between(ul, ur, from),
            ur: between(ul, ur, to),
            ll: between(ll, lr, from),
            lr: between(ll, lr, to),
        }
    };
    raw.pen = between(whole.pen, whole.end, from);
    raw.end = between(whole.pen, whole.end, to);
    raw.ch.origin = Point::new(
        whole.ch.origin.x + raw.pen.x - whole.pen.x,
        whole.ch.origin.y + raw.pen.y - whole.pen.y,
    );
    raw
}

/// Places letters on the glyphs painted for them.
///
/// Equal letters at the start and end keep their own glyphs; the letters between share the glyphs
/// between evenly.
fn distribute(letters: &[char], painted: &[RawChar]) -> Vec<RawChar> {
    let is_same = |(letter, raw): &(&char, &RawChar)| **letter == raw.ch.c;
    let start = letters.iter().zip(painted).take_while(is_same).count();
    let (rest, rest_painted) = (&letters[start..], &painted[start..]);
    let end = rest
        .iter()
        .rev()
        .zip(rest_painted.iter().rev())
        .take_while(is_same)
        .count();
    let middle = &rest[..rest.len() - end];
    let glyphs = &rest_painted[..rest_painted.len() - end];
    let mut placed = Vec::with_capacity(letters.len());
    placed.extend_from_slice(&painted[..start]);
    for (index, &letter) in middle.iter().enumerate() {
        let mut raw = if glyphs.is_empty() {
            // Nothing was painted for these letters: they get no width, beside their neighbor.
            let Some(neighbor) = painted.get(start.saturating_sub(1)) else {
                break;
            };
            let edge = if start == 0 { 0.0 } else { 1.0 };
            let mut raw = part(neighbor, edge, edge);
            raw.starts = start == 0 && index == 0;
            raw
        } else if middle.len() >= glyphs.len() {
            let glyph = rescale(index, middle.len(), glyphs.len());
            // First letter of this glyph and of the next one.
            let first = rescale_up(glyph, glyphs.len(), middle.len());
            let next = rescale_up(glyph + 1, glyphs.len(), middle.len());
            let count = (next - first).max(1) as f32;
            let place = (index - first) as f32;
            let mut raw = part(&glyphs[glyph], place / count, (place + 1.0) / count);
            raw.starts = index == first;
            raw
        } else {
            let first = rescale(index, middle.len(), glyphs.len());
            let next = rescale(index + 1, middle.len(), glyphs.len());
            let mut raw = glyphs[first];
            if let Some(last) = glyphs.get(next - 1) {
                let same_line = (raw.frame.v(last.pen) - raw.frame.v(raw.pen)).abs() < raw.ch.size;
                if same_line && !raw.is_vertical {
                    raw.end = last.end;
                    raw.ch.quad.ur = last.ch.quad.ur;
                    raw.ch.quad.lr = last.ch.quad.lr;
                }
            }
            raw.starts = true;
            raw
        };
        raw.ch.c = letter;
        raw.ch.style = raw.ch.style.without(Style::UNKNOWN);
        placed.push(raw);
    }
    placed.extend_from_slice(&rest_painted[rest_painted.len() - end..]);
    placed
}

/// Returns `index * to / from`, rounded down, without overflow. `from` must not be 0.
const fn rescale(index: usize, from: usize, to: usize) -> usize {
    (index as u64 * to as u64 / from as u64) as usize
}

/// Like [`rescale`], but rounded up.
const fn rescale_up(index: usize, from: usize, to: usize) -> usize {
    (index as u64 * to as u64).div_ceil(from as u64) as usize
}

/// Returns `true` when two lines lie on one axis and touch.
fn is_continued(a: Rect, b: Rect) -> bool {
    let near = |a: f32, b: f32| (a - b).abs() <= VECTOR_GAP / 2.0;
    let meet = |a0: f32, a1: f32, b0: f32, b1: f32| a0 <= b1 + VECTOR_GAP && b0 <= a1 + VECTOR_GAP;
    let is_level = |r: Rect| r.width() >= r.height();
    if is_level(a) && is_level(b) {
        near(a.y0, b.y0) && near(a.y1, b.y1) && meet(a.x0, a.x1, b.x0, b.x1)
    } else if !is_level(a) && !is_level(b) {
        near(a.x0, b.x0) && near(a.x1, b.x1) && meet(a.y0, a.y1, b.y0, b.y1)
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FlattenOptions;

    #[test]
    fn recover_text_option_uses_bundled_glyph_matcher_automatically() {
        let library = FontLibrary::bundled();
        let font = library
            .standard14("Helvetica")
            .expect("bundled Helvetica font");
        let mut span = TextSpan::new(
            TextFont::Font(font.clone()),
            Matrix::new(16.0, 0.0, 0.0, -16.0, 0.0, 0.0),
            WritingMode::Horizontal,
        );
        let mut x = 20.0_f32;
        for (idx, ch) in "Hello".chars().enumerate() {
            let gid = font.glyph_for_char(ch).expect("glyph id");
            let adv = font.advance(gid, WritingMode::Horizontal);
            let pua = char::from_u32(0xE000 + idx as u32).expect("pua char");
            let mut buf = [0_u8; 4];
            span.push(
                Some(gid),
                Point::new(x, 60.0),
                adv,
                u32::from(pua),
                pua.encode_utf8(&mut buf),
            );
            x += adv * 16.0;
        }
        let bounds = Rect::new(0.0, 0.0, 300.0, 120.0);
        let mut builder = DisplayList::builder(bounds);
        builder.push(Event::FillText {
            text: Arc::new(Text { spans: vec![span] }),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
        let list = builder.finish();

        let (without_opts, _) = StextOptions::parse("").expect("default options");
        let unrecovered = TextPage::from_display_list(&list, &without_opts, &CancelToken::new())
            .expect("text page");
        assert_ne!(
            unrecovered
                .flatten(&FlattenOptions::default())
                .as_str()
                .trim(),
            "Hello"
        );

        let (recover_opts, warnings) =
            StextOptions::parse("recover-text").expect("recover-text options");
        assert!(warnings.is_empty());
        let recovered = TextPage::from_display_list(&list, &recover_opts, &CancelToken::new())
            .expect("recovered text page");
        assert_eq!(
            recovered
                .flatten(&FlattenOptions::default())
                .as_str()
                .trim(),
            "Hello"
        );
    }
}
