//! Turning text into positioned glyphs.

use std::ops::Range;

use harfrust::{Buffer, Direction, Feature, Language, Script, ShaperFont, Tag};
use read_fonts::TableProvider;

use crate::font::{Face, ModelFace};
use crate::{FallbackQuery, Font, FontLibrary, GlyphId, WritingMode};

/// The size of capitals that stand in for small capitals, relative to full ones.
const SMALL_CAPS_SCALE: f32 = 0.8;

/// The direction a run of text is set in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShapeDirection {
    /// Horizontally from left to right.
    LeftToRight,
    /// Horizontally from right to left.
    RightToLeft,
    /// Vertically from top to bottom.
    TopToBottom,
}

/// How lowercase letters are drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Caps {
    /// As they are.
    #[default]
    Normal,
    /// As small capitals: the font's own, or else full capitals scaled down.
    Small,
}

/// An OpenType feature to turn on, turn off, or set to an alternate.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FeatureSetting {
    /// The tag of the feature, such as `*b"liga"`.
    pub tag: [u8; 4],
    /// Zero for off, one for on, or the number of an alternate.
    pub value: u32,
    /// The bytes of the text it applies to; all of them if `None`.
    pub range: Option<Range<usize>>,
}

/// What [`shape`] should know about a run of text besides its characters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShapeOptions {
    /// The direction; if `None`, the direction of the script.
    pub direction: Option<ShapeDirection>,
    /// The ISO 15924 script, such as `*b"Arab"`; if `None`, found from the text.
    pub script: Option<[u8; 4]>,
    /// The language as a BCP 47 tag, such as `sr` or `zh-Hant`.
    pub language: Option<String>,
    /// Features that differ from the defaults of the script.
    pub features: Vec<FeatureSetting>,
    /// How lowercase letters are drawn.
    pub caps: Caps,
}

/// A glyph with its place in a run. Lengths are in em with y pointing up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedGlyph {
    /// The glyph to draw.
    pub glyph: GlyphId,
    /// Byte offset in the text of the first character this glyph belongs to.
    pub cluster: usize,
    /// How far the position moves right after this glyph.
    pub x_advance: f32,
    /// How far the position moves up after this glyph, so vertical text has negative values.
    pub y_advance: f32,
    /// How far right of the position to draw the glyph.
    pub x_offset: f32,
    /// How far above the position to draw the glyph.
    pub y_offset: f32,
    /// Size of the glyph relative to the font size: 1.0 except for artificial small capitals.
    ///
    /// Advances and offsets are scaled already.
    pub scale: f32,
}

/// Part of a text whose glyphs all come from one font.
#[derive(Clone, Debug)]
pub struct ShapedRun {
    /// The font to draw with.
    pub font: Font,
    /// The bytes of the text this run covers.
    pub range: Range<usize>,
    /// The glyphs, with clusters counted from the start of the whole text.
    pub glyphs: Vec<ShapedGlyph>,
}

/// Shapes text that has one script, one language, and one direction.
///
/// Glyphs come out in drawing order: for text that runs from right to left, the last character is
/// first. Characters the font lacks become [`GlyphId::NOTDEF`]; [`shape_with_fallback`] looks for
/// them in other fonts.
#[must_use]
pub fn shape(font: &Font, text: &str, options: &ShapeOptions) -> Vec<ShapedGlyph> {
    let mut glyphs = Vec::with_capacity(text.len());
    let Face::Model(face) = font.face() else {
        for piece in pieces(text, options.caps) {
            shape_simply(font, &piece, options.direction, &mut glyphs);
        }
        return glyphs;
    };
    let mut features: Vec<Feature> = options.features.iter().map(feature).collect();
    let mut caps = options.caps;
    if caps == Caps::Small && has_small_caps(face) {
        features.push(Feature::new(Tag::new(b"smcp"), 1, ..));
        caps = Caps::Normal;
    }
    // shortcut: artificial small capitals are laid out left to right, so the one right-to-left
    // script with lowercase letters, Adlam, needs a font with real ones.
    for piece in pieces(text, caps) {
        let is_simple = !face.font.charmap().has_unicode()
            || (has_plain_layout(face, options) && piece.is_plain_latin());
        if is_simple || !shape_fully(font, face, &piece, options, &features, &mut glyphs) {
            shape_simply(font, &piece, options.direction, &mut glyphs);
        }
    }
    glyphs
}

/// Characters shaped at one size, each with its byte offset in the text.
struct Piece {
    characters: Vec<(char, usize)>,
    scale: f32,
}

impl Piece {
    /// Whether every character stands alone: printable Latin letters, digits, and signs.
    fn is_plain_latin(&self) -> bool {
        self.characters
            .iter()
            .all(|(character, _)| matches!(character, ' '..='~' | '\u{a1}'..='\u{ac}' | '\u{ae}'..='\u{24f}'))
    }
}

/// Splits text where the size changes because of artificial small capitals.
fn pieces(text: &str, caps: Caps) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = Vec::new();
    for (offset, character) in text.char_indices() {
        let is_small = caps == Caps::Small && character.is_lowercase();
        let scale = if is_small { SMALL_CAPS_SCALE } else { 1.0 };
        if pieces.last().is_none_or(|piece| piece.scale != scale) {
            pieces.push(Piece {
                characters: Vec::new(),
                scale,
            });
        }
        let Some(piece) = pieces.last_mut() else {
            continue;
        };
        if is_small {
            piece
                .characters
                .extend(character.to_uppercase().map(|upper| (upper, offset)));
        } else {
            piece.characters.push((character, offset));
        }
    }
    pieces
}

fn feature(setting: &FeatureSetting) -> Feature {
    let tag = Tag::from_be_bytes(setting.tag);
    match &setting.range {
        Some(range) => Feature::new(tag, setting.value, range.clone()),
        None => Feature::new(tag, setting.value, ..),
    }
}

fn has_small_caps(face: &ModelFace) -> bool {
    let list = face
        .font
        .tables()
        .gsub()
        .and_then(|gsub| gsub.feature_list());
    list.is_ok_and(|list| {
        let mut records = list.feature_records().iter();
        records.any(|record| record.feature_tag() == Tag::new(b"smcp"))
    })
}

/// Whether neither the font nor the options ask for more than one glyph per character.
fn has_plain_layout(face: &ModelFace, options: &ShapeOptions) -> bool {
    const LAYOUT: [&[u8; 4]; 7] = [
        b"GSUB", b"GPOS", b"kern", b"morx", b"mort", b"kerx", b"trak",
    ];
    let is_forward = matches!(options.direction, None | Some(ShapeDirection::LeftToRight));
    is_forward && !LAYOUT.into_iter().any(|tag| face.has_table(tag))
}

/// Maps each character to its glyph and advance, without kerning or substitution.
fn shape_simply(
    font: &Font,
    piece: &Piece,
    direction: Option<ShapeDirection>,
    glyphs: &mut Vec<ShapedGlyph>,
) {
    let start = glyphs.len();
    glyphs.extend(piece.characters.iter().map(|&(character, cluster)| {
        let glyph = font.glyph_for_char(character).unwrap_or(GlyphId::NOTDEF);
        let mut shaped = ShapedGlyph {
            glyph,
            cluster,
            x_advance: 0.0,
            y_advance: 0.0,
            x_offset: 0.0,
            y_offset: 0.0,
            scale: piece.scale,
        };
        if direction == Some(ShapeDirection::TopToBottom) {
            let origin = font.vertical_origin(glyph);
            shaped.y_advance = -font.advance(glyph, WritingMode::Vertical) * piece.scale;
            shaped.x_offset = -origin.x * piece.scale;
            shaped.y_offset = -origin.y * piece.scale;
        } else {
            shaped.x_advance = font.advance(glyph, WritingMode::Horizontal) * piece.scale;
        }
        shaped
    }));
    if direction == Some(ShapeDirection::RightToLeft) {
        glyphs[start..].reverse();
    }
}

/// Shapes with all rules of the font; returns whether that worked.
fn shape_fully(
    font: &Font,
    face: &ModelFace,
    piece: &Piece,
    options: &ShapeOptions,
    features: &[Feature],
    glyphs: &mut Vec<ShapedGlyph>,
) -> bool {
    let mut buffer = Buffer::new();
    if !buffer.reserve(piece.characters.len()) {
        return false;
    }
    for &(character, cluster) in &piece.characters {
        let Ok(cluster) = u32::try_from(cluster) else {
            return false;
        };
        buffer.push(u32::from(character), cluster);
    }
    let script = options.script.map(Tag::from_be_bytes);
    buffer.set_script(script.and_then(Script::from_iso15924_tag));
    buffer.set_language(options.language.as_ref().and_then(Language::new));
    if let Some(direction) = options.direction {
        buffer.set_direction(match direction {
            ShapeDirection::LeftToRight => Direction::LeftToRight,
            ShapeDirection::RightToLeft => Direction::RightToLeft,
            ShapeDirection::TopToBottom => Direction::TopToBottom,
        });
    }
    buffer.guess_segment_properties();
    let shaper = ShaperFont::new(&face.font);
    let shape_options = harfrust::ShapeOptions::new().features(features);
    let result = harfrust::shape(&shaper, &mut buffer, shape_options);
    if result.is_err() || !buffer.allocation_successful() {
        return false;
    }
    let em = |units: i32| units as f32 / font.units_per_em() * piece.scale;
    let infos = buffer.glyph_infos().iter();
    glyphs.extend(
        infos
            .zip(buffer.glyph_positions())
            .map(|(info, position)| ShapedGlyph {
                glyph: GlyphId(info.glyph_id),
                cluster: info.cluster as usize,
                x_advance: em(position.x_advance),
                y_advance: em(position.y_advance),
                x_offset: em(position.x_offset),
                y_offset: em(position.y_offset),
                scale: piece.scale,
            }),
    );
    true
}

/// Shapes text with `font`, taking characters it lacks from the fallback fonts of `library`.
///
/// The text is split where the script or the font changes; runs come out in the order of the text.
/// Mixed left-to-right and right-to-left text has to be split by direction beforehand. The script
/// in `options` applies to characters that have none of their own. `query` says what fallback fonts
/// should be like; its script is ignored, and its language too if `options` has one.
#[must_use]
pub fn shape_with_fallback(
    library: &FontLibrary,
    font: &Font,
    text: &str,
    options: &ShapeOptions,
    query: &FallbackQuery,
) -> Vec<ShapedRun> {
    let mut query = query.clone();
    if options.language.is_some() {
        query.language.clone_from(&options.language);
    } else if query.language.is_none() {
        query.language = east_asian_language(text).map(str::to_owned);
    }
    let mut runs: Vec<ShapedRun> = Vec::new();
    for item in itemize(library, font, text, options.script, query) {
        let mut options = options.clone();
        options.script = item.script;
        for setting in &mut options.features {
            if let Some(range) = &mut setting.range {
                // Clusters of a run count from its own start until they are moved below.
                range.start = range.start.saturating_sub(item.range.start);
                range.end = range.end.saturating_sub(item.range.start);
            }
        }
        options.features.retain(|setting| {
            let range = setting.range.as_ref();
            range.is_none_or(|range| !range.is_empty())
        });
        let part = text.get(item.range.clone()).unwrap_or_default();
        let mut glyphs = shape(&item.font, part, &options);
        for glyph in &mut glyphs {
            glyph.cluster += item.range.start;
        }
        runs.push(ShapedRun {
            font: item.font,
            range: item.range,
            glyphs,
        });
    }
    runs
}

/// Tells Japanese, Korean, and Taiwanese text from other Chinese characters by its letters.
fn east_asian_language(text: &str) -> Option<&'static str> {
    text.chars()
        .filter_map(script_of)
        .find_map(|script| match &script {
            b"Hira" | b"Kana" => Some("ja"),
            b"Hang" => Some("ko"),
            b"Bopo" => Some("zh-TW"),
            _ => None,
        })
}

struct Item {
    font: Font,
    script: Option<[u8; 4]>,
    range: Range<usize>,
}

/// Splits text into stretches with one script and one font.
fn itemize(
    library: &FontLibrary,
    font: &Font,
    text: &str,
    default_script: Option<[u8; 4]>,
    mut query: FallbackQuery,
) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    // Characters without a script before the first one that has one belong to it.
    let mut script = text.chars().find_map(script_of).or(default_script);
    let mut previous = None;
    for (offset, character) in text.char_indices() {
        let end = offset + character.len_utf8();
        script = script_of(character).or(script);
        query.script = script;
        let last = items.last_mut().filter(|item| item.script == script);
        // Marks, joiners, and spaces stay with the text before them.
        let is_attached = is_joined(character, previous)
            || (character.is_whitespace()
                && last
                    .as_ref()
                    .is_some_and(|item| item.font.glyph_for_char(character).is_some()));
        previous = Some(character);
        if is_attached && let Some(last) = last {
            last.range.end = end;
            continue;
        }
        let chosen = if font.glyph_for_char(character).is_some() {
            font.clone()
        } else {
            let fallback = library.fallback(character, &query);
            fallback.unwrap_or_else(|| font.clone())
        };
        match last {
            Some(last) if last.font.id() == chosen.id() => last.range.end = end,
            _ => items.push(Item {
                font: chosen,
                script,
                range: offset..end,
            }),
        }
    }
    items
}

/// Returns the script of a character, or `None` if many scripts share it.
pub(crate) fn script_of(character: char) -> Option<[u8; 4]> {
    let script = harfrust::unicode::script(u32::from(character));
    let is_shared = [Script::COMMON, Script::INHERITED, Script::UNKNOWN].contains(&script);
    (!is_shared).then(|| script.tag().to_be_bytes())
}

/// Whether a character changes the one before it instead of standing on its own.
fn is_joined(character: char, previous: Option<char>) -> bool {
    let code = u32::from(character);
    previous.is_some()
        && (previous == Some('\u{200d}')
            || matches!(character,
                '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}'
                | '\u{e0020}'..='\u{e007f}' | '\u{e0100}'..='\u{e01ef}')
            || harfrust::unicode::script(code) == Script::INHERITED
            || harfrust::unicode::combining_class(code) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestFont;

    /// The advance of every glyph in a test font, in em.
    const ADVANCE: f32 = 0.6;

    fn clusters(glyphs: &[ShapedGlyph]) -> Vec<usize> {
        glyphs.iter().map(|glyph| glyph.cluster).collect()
    }

    #[test]
    fn simple_and_full_shaping_agree() {
        let font = TestFont::squares("Test", "aé").font();
        let glyphs = shape(&font, "aéa", &ShapeOptions::default());
        assert_eq!(clusters(&glyphs), [0, 1, 3]);
        assert_eq!(glyphs[1].glyph, GlyphId(2));
        assert!(
            glyphs
                .iter()
                .all(|glyph| (glyph.x_advance - ADVANCE).abs() < 1e-6)
        );

        let Face::Model(face) = font.face() else {
            panic!("a TrueType font");
        };
        let mut full = Vec::new();
        for piece in pieces("aéa", Caps::Normal) {
            let options = ShapeOptions::default();
            assert!(shape_fully(&font, face, &piece, &options, &[], &mut full));
        }
        assert_eq!(full, glyphs);
    }

    #[test]
    fn right_to_left_comes_out_in_drawing_order() {
        let font = TestFont::squares("Test", "\u{5d0}\u{5d1}").font();
        let glyphs = shape(&font, "\u{5d0}\u{5d1}", &ShapeOptions::default());
        assert_eq!(clusters(&glyphs), [2, 0]);
        assert_eq!(glyphs[0].glyph, GlyphId(2));
    }

    #[test]
    fn vertical_text_moves_down() {
        let font = TestFont::squares("Test", "\u{4e00}").font();
        let options = ShapeOptions {
            direction: Some(ShapeDirection::TopToBottom),
            ..ShapeOptions::default()
        };
        let glyphs = shape(&font, "\u{4e00}", &options);
        assert!(glyphs[0].y_advance < 0.0);
        assert_eq!(glyphs[0].x_advance, 0.0);
    }

    #[test]
    fn small_capitals_are_scaled_without_the_feature() {
        let font = TestFont::squares("Test", "AB").font();
        let options = ShapeOptions {
            caps: Caps::Small,
            ..ShapeOptions::default()
        };
        let glyphs = shape(&font, "Ab", &options);
        assert_eq!(glyphs[0].scale, 1.0);
        assert_eq!(glyphs[1].scale, SMALL_CAPS_SCALE);
        assert_eq!(glyphs[1].glyph, GlyphId(2));
        assert_eq!(glyphs[1].cluster, 1);
        assert!((glyphs[1].x_advance - ADVANCE * SMALL_CAPS_SCALE).abs() < 1e-6);
    }

    #[test]
    fn missing_characters_come_from_the_library() {
        let main = TestFont::squares("Main", "ab ").font();
        let other = TestFont::squares("Other", "\u{431}\u{432}").font();
        let library = FontLibrary::new();
        library.add(other.clone());
        let text = "ab \u{431}\u{432} a";
        let query = FallbackQuery::default();
        let runs = shape_with_fallback(&library, &main, text, &ShapeOptions::default(), &query);
        let ids: Vec<u64> = runs.iter().map(|run| run.font.id()).collect();
        // The space after the Cyrillic word is missing in its font, so it goes back to the main one.
        assert_eq!(ids[..2], [main.id(), other.id()]);
        assert_eq!(runs[1].range, 3..7);
        assert_eq!(clusters(&runs[1].glyphs), [3, 5]);
        assert_eq!(runs.last().map(|run| run.range.end), Some(text.len()));
    }

    #[test]
    fn marks_and_joiners_stay_with_their_base() {
        assert!(is_joined('\u{301}', Some('e')));
        assert!(is_joined('\u{fe0f}', Some('\u{2764}')));
        assert!(is_joined('\u{1f469}', Some('\u{200d}')));
        assert!(!is_joined('\u{301}', None));
        assert!(!is_joined('a', Some('e')));
        assert_eq!(east_asian_language("\u{6f22}\u{5b57}\u{304b}"), Some("ja"));
        assert_eq!(east_asian_language("\u{6f22}\u{5b57}"), None);
    }
}
