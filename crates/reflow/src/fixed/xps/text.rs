//! Runs of glyphs.

use std::sync::Arc;

use rupdf_core::xml::Node;
use rupdf_core::{Cancelled, Matrix, Point};
use rupdf_display::{Event, Text, TextFont, TextSpan};
use rupdf_font::{FallbackQuery, Font, GlyphId, WritingMode};

use super::assets::{Simulation, simulate};
use super::brush::Brush;
use super::drawing::{Opacity, Painter, State};
use super::markup::Place;
use super::shapes::number;
use crate::fixed::geometry::Scanner;

/// How much simulated bold widens a glyph, in em.
const BOLD_ADVANCE: f32 = 0.02;

impl Painter<'_> {
    pub(super) fn glyphs(
        &mut self,
        node: Node<'_>,
        place: &Place,
        state: State,
    ) -> Result<(), Cancelled> {
        let Some(effects) = self.effects(node, place, state, Opacity::OfPaint)? else {
            return Ok(());
        };
        if let Some(span) = self.span(node, place) {
            let text = Arc::new(Text { spans: vec![span] });
            let transform = effects.state.transform;
            let area = transform.transform_rect(text.bounds());
            self.cover(area, effects.state);
            let brush = place
                .property(node, "Fill")
                .map_or(Brush::Nothing, |value| self.brush(value, place));
            if let Brush::Nothing = brush {
                self.out.push(Event::IgnoreText { text, transform });
            } else {
                let clip = Event::ClipText {
                    text: Arc::clone(&text),
                    transform,
                };
                self.paint(&brush, area, &effects, clip, |paint| Event::FillText {
                    text,
                    transform,
                    paint,
                })?;
            }
        }
        self.finish(effects);
        Ok(())
    }

    /// Finds the font of a run, and says whether it is the one that its glyph numbers mean.
    fn run_font(&self, node: Node<'_>, place: &Place) -> Option<(Font, bool, bool)> {
        let style = node.attr("StyleSimulations").unwrap_or("None");
        let style = Simulation {
            is_bold: style.contains("Bold"),
            is_italic: style.contains("Italic"),
        };
        let own = node
            .attr("FontUri")
            .filter(|reference| !reference.trim().is_empty())
            .and_then(|reference| self.assets.font(&place.part, reference.trim(), style));
        if let Some(font) = own {
            return Some((font, true, style.is_bold));
        }
        let query = FallbackQuery {
            weight: if style.is_bold { 700 } else { 400 },
            italic: style.is_italic,
            ..FallbackQuery::default()
        };
        let name = node.attr("DeviceFontName").unwrap_or_default();
        self.warn(place, &format!("a font is missing; {name:?} is replaced"));
        let font = self.assets.library.find(name, &query)?;
        // Fonts of the library may have the style already.
        let missing = Simulation {
            is_bold: style.is_bold && !font.is_bold(),
            is_italic: style.is_italic && !font.is_italic(),
        };
        Some((simulate(font, missing), false, missing.is_bold))
    }

    /// Places the glyphs of a run.
    fn span(&self, node: Node<'_>, place: &Place) -> Option<TextSpan> {
        let string = node.attr("UnicodeString").unwrap_or_default();
        // Braces in front keep a string from being read as a reference.
        let string = string.strip_prefix("{}").unwrap_or(string);
        let indices = node.attr("Indices").unwrap_or_default();
        if string.is_empty() && indices.trim().is_empty() {
            return None;
        }
        let size = number(node, "FontRenderingEmSize").filter(|size| *size > 0.0)?;
        let x = number(node, "OriginX").unwrap_or(0.0);
        let y = number(node, "OriginY").unwrap_or(0.0);
        let level: u8 = node
            .attr("BidiLevel")
            .and_then(|level| level.trim().parse().ok())
            .unwrap_or(0);
        let is_leftward = level % 2 == 1;
        let is_sideways = node
            .attr("IsSideways")
            .is_some_and(|value| matches!(value.trim(), "true" | "1"));
        let (font, is_own_font, is_bold) = self.run_font(node, place)?;

        let (matrix, mode) = if is_sideways {
            // Turned to the left, so that the way down a glyph leads along the line.
            let matrix = Matrix::new(0.0, -size, -size, 0.0, 0.0, 0.0);
            (matrix, WritingMode::Vertical)
        } else {
            (Matrix::scale(size, -size), WritingMode::Horizontal)
        };
        let mut span = TextSpan::new(TextFont::Font(font.clone()), matrix, mode);
        span.bidi_level = level;
        span.language = std::iter::successors(Some(node), |node| node.parent())
            .find_map(|node| node.attr("xml:lang"))
            .filter(|language| !language.is_empty() && *language != "und")
            .map(Arc::from);

        let mut pen = 0.0;
        for cluster in clusters(string, indices) {
            let character = cluster.text.chars().next();
            for (position, entry) in cluster.glyphs.iter().enumerate() {
                let glyph = entry
                    .glyph
                    .filter(|_| is_own_font)
                    .map(GlyphId)
                    .or_else(|| font.glyph_for_char(character?))
                    .unwrap_or(GlyphId::NOTDEF);
                let advance = entry.advance.unwrap_or_else(|| {
                    let widened = if is_bold { BOLD_ADVANCE } else { 0.0 };
                    font.advance(glyph, mode) + widened
                });
                let along = if is_leftward {
                    -(pen + advance + entry.along)
                } else {
                    pen + entry.along
                };
                let origin = if is_sideways {
                    // The top center of the glyph lies on the pen position.
                    let top = font.vertical_origin(glyph);
                    Point::new(along + top.y, top.x - entry.up)
                } else {
                    Point::new(along, -entry.up)
                };
                let origin = Point::new(x + origin.x * size, y + origin.y * size);
                let text = if position == 0 { cluster.text } else { "" };
                span.push(Some(glyph), origin, advance, glyph.0, text);
                pen += advance;
            }
        }
        (!span.glyphs.is_empty()).then_some(span)
    }
}

/// Characters that are drawn together, and their glyphs.
struct Cluster<'a> {
    text: &'a str,
    glyphs: Vec<Entry>,
}

/// One entry of `Indices`; lengths are in em.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Entry {
    /// `None` for the glyph that the font gives the character.
    glyph: Option<u32>,
    /// `None` for the advance that the font states.
    advance: Option<f32>,
    along: f32,
    up: f32,
}

/// Splits a string into clusters as `Indices` tells.
fn clusters<'a>(string: &'a str, indices: &str) -> Vec<Cluster<'a>> {
    let mut entries = indices.split(';');
    let mut rest = string;
    let mut found = Vec::new();
    loop {
        let entry = entries.next();
        match entry {
            None if rest.is_empty() => break,
            // The last semicolon may be followed by nothing.
            Some(entry) if rest.is_empty() && entry.trim().is_empty() => continue,
            _ => {}
        }
        let entry = entry.unwrap_or_default().trim();
        let mapping = entry
            .strip_prefix('(')
            .and_then(|entry| entry.split_once(')'));
        let (units, glyphs, first) = match mapping {
            Some((counts, first)) => {
                let (units, glyphs) = counts.split_once(':').unwrap_or((counts, "1"));
                let count = |text: &str| text.trim().parse().unwrap_or(1_usize).max(1);
                (count(units), count(glyphs), first)
            }
            // A character outside the basic plane has two units but is still one character.
            None => (rest.chars().next().map_or(1, char::len_utf16), 1, entry),
        };
        let (text, after) = split_units(rest, units);
        rest = after;
        let more = entries.by_ref().take(glyphs - 1).map(read_entry);
        found.push(Cluster {
            text,
            glyphs: std::iter::once(read_entry(first)).chain(more).collect(),
        });
    }
    found
}

/// Splits off this many UTF-16 units, without cutting a character.
fn split_units(text: &str, units: usize) -> (&str, &str) {
    let mut count = 0;
    let end = text
        .char_indices()
        .find(|(_, character)| {
            let is_past = count >= units;
            count += character.len_utf16();
            is_past
        })
        .map_or(text.len(), |(index, _)| index);
    text.split_at(end)
}

/// Reads `glyph,advance,along,up`, any of which may be left out.
fn read_entry(entry: &str) -> Entry {
    let mut parts = entry.split(',').map(str::trim);
    let glyph = parts.next().and_then(|glyph| glyph.parse().ok());
    let mut length = || {
        let hundredths = Scanner::new(parts.next()?).number()?;
        Some(hundredths / 100.0)
    };
    Entry {
        glyph,
        advance: length(),
        along: length().unwrap_or(0.0),
        up: length().unwrap_or(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indices_map_characters_to_glyphs() {
        let found = clusters("a\u{1d400}bcde", "7,50;;(2:3)1;2,,5,-10;3;;");
        let texts: Vec<&str> = found.iter().map(|cluster| cluster.text).collect();
        assert_eq!(texts, ["a", "\u{1d400}", "bc", "d", "e"]);
        assert_eq!(found[0].glyphs[0].advance, Some(0.5));
        assert_eq!(found[1].glyphs[0], Entry::default());
        let expected = Entry {
            glyph: Some(2),
            advance: None,
            along: 0.05,
            up: -0.1,
        };
        assert_eq!(found[2].glyphs.len(), 3);
        assert_eq!(found[2].glyphs[1], expected);
    }

    #[test]
    fn damaged_indices_end() {
        assert_eq!(clusters("ab", "(9:9)1").len(), 1);
        assert_eq!(clusters("", "4;5").len(), 2);
        assert_eq!(clusters("ab", "(x:0),;;;;").len(), 2);
        assert!(clusters("", ";").is_empty());
    }
}
