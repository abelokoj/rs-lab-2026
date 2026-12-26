//! Recognizing characters by the shapes of their glyphs.
//!
//! Some PDF files embed fonts that name nothing: no character map, no glyph names, no `ToUnicode`.
//! Comparing their outlines with those of a known font still tells what most glyphs mean.

use rupdf_core::{Path, PathSegment, Point, Rect};

use crate::{Font, GlyphId, WritingMode};

/// Rows and columns of the grid that a shape is reduced to.
const GRID: usize = 16;
/// Lines traced through each row of the grid.
const LINES_PER_ROW: usize = 4;
/// Straight pieces a curve is cut into; enough at the resolution of the grid.
const CURVE_PIECES: usize = 8;
/// Glyphs with more segments than this are drawings, not characters.
const MAX_SEGMENTS: usize = 4096;
/// Shapes further apart than this are different characters.
///
/// shortcut: set by judgment, not measured; tune it on a corpus of real fonts.
const MAX_DISTANCE: f32 = 0.2;

/// The character a glyph seems to show.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphMatch {
    /// The character of the most similar reference glyph.
    pub character: char,
    /// How similar the shapes are, from 0 to 1 for equal ones.
    pub confidence: f32,
}

/// Recognizes glyphs by comparing them with those of known fonts.
///
/// Shapes that look alike in the reference, such as capital I and lowercase l in many sans serif
/// fonts, cannot be told apart: the character listed first wins. References in the style of the
/// unknown font (serif or not, bold or not) give the best results.
#[derive(Clone, Debug, Default)]
pub struct GlyphMatcher {
    references: Vec<(char, Fingerprint)>,
}

impl GlyphMatcher {
    /// Creates a matcher that knows no characters yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Learns the shapes of these characters from a font; those it lacks are skipped.
    pub fn add(&mut self, reference: &Font, characters: impl IntoIterator<Item = char>) {
        self.references
            .extend(characters.into_iter().filter_map(|character| {
                let glyph = reference.glyph_for_char(character)?;
                Some((character, Fingerprint::new(&reference.outline(glyph)?)?))
            }));
    }

    /// Returns the character a glyph most likely shows, or `None` if nothing is similar.
    ///
    /// A glyph without ink that moves the text position counts as a space.
    #[must_use]
    pub fn identify(&self, font: &Font, glyph: GlyphId) -> Option<GlyphMatch> {
        let outline = font.outline(glyph)?;
        if outline.is_empty() {
            let is_space = font.advance(glyph, WritingMode::Horizontal) > 0.0;
            return is_space.then_some(GlyphMatch {
                character: ' ',
                confidence: 1.0,
            });
        }
        let unknown = Fingerprint::new(&outline)?;
        let (character, distance) = self
            .references
            .iter()
            .map(|(character, known)| (*character, known.distance(&unknown)))
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        (distance < MAX_DISTANCE).then_some(GlyphMatch {
            character,
            confidence: 1.0 - distance / MAX_DISTANCE,
        })
    }
}

/// A shape reduced to its extent and the ink in each cell of a grid over it.
#[derive(Clone, Debug)]
struct Fingerprint {
    bounds: Rect,
    /// Share of each cell that is inside the shape.
    ink: [f32; GRID * GRID],
}

impl Fingerprint {
    fn new(path: &Path) -> Option<Self> {
        if path.segments().len() > MAX_SEGMENTS {
            return None;
        }
        let bounds = path.bounds();
        let (width, height) = (bounds.width(), bounds.height());
        let is_usable = width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0;
        if !is_usable {
            return None;
        }
        // One unit is one cell from here on.
        let grid = GRID as f32;
        let edges: Vec<(Point, Point)> = edges(path)
            .into_iter()
            .map(|(from, to)| {
                let cell = |point: Point| {
                    Point::new(
                        (point.x - bounds.x0) / width * grid,
                        (point.y - bounds.y0) / height * grid,
                    )
                };
                (cell(from), cell(to))
            })
            .collect();
        let mut ink = [0.0; GRID * GRID];
        let mut crossings: Vec<(f32, i32)> = Vec::new();
        for (row, cells) in ink.as_chunks_mut::<GRID>().0.iter_mut().enumerate() {
            for line in 0..LINES_PER_ROW {
                let y = row as f32 + (line as f32 + 0.5) / LINES_PER_ROW as f32;
                crossings.clear();
                crossings.extend(edges.iter().filter_map(|(from, to)| {
                    let winding = i32::from(from.y <= y) - i32::from(to.y <= y);
                    let share = (y - from.y) / (to.y - from.y);
                    (winding != 0).then_some((from.x + share * (to.x - from.x), winding))
                }));
                crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut winding = 0;
                for pair in crossings.windows(2) {
                    winding += pair[0].1;
                    if winding != 0 {
                        fill(cells, pair[0].0, pair[1].0);
                    }
                }
            }
        }
        for cell in &mut ink {
            *cell /= LINES_PER_ROW as f32;
        }
        Some(Self { bounds, ink })
    }

    /// Returns 0 for equal shapes and about 1 for shapes with nothing in common.
    fn distance(&self, other: &Self) -> f32 {
        let pairs = self.ink.iter().zip(&other.ink);
        let ink: f32 = pairs.map(|(a, b)| (a - b).abs()).sum();
        let (a, b) = (self.bounds, other.bounds);
        // Size and height above the baseline tell o from O, and a comma from a quotation mark.
        let extent =
            (a.y0 - b.y0).abs() + (a.y1 - b.y1).abs() + (a.width() - b.width()).abs() / 2.0;
        ink / (GRID * GRID) as f32 + extent / 2.0
    }
}

/// Adds the part of each cell that lies between two positions on a line.
fn fill(cells: &mut [f32], from: f32, to: f32) {
    for (column, cell) in cells.iter_mut().enumerate() {
        let left = column as f32;
        *cell += (to.min(left + 1.0) - from.max(left)).max(0.0);
    }
}

/// Cuts an outline into straight edges and closes every contour.
fn edges(path: &Path) -> Vec<(Point, Point)> {
    let mut edges = Vec::new();
    let (mut start, mut current) = (Point::default(), Point::default());
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(point) => {
                edges.push((current, start));
                (start, current) = (point, point);
            }
            PathSegment::LineTo(point) => {
                edges.push((current, point));
                current = point;
            }
            PathSegment::CurveTo(a, b, end) => {
                let from = current;
                for piece in 1..=CURVE_PIECES {
                    let t = piece as f32 / CURVE_PIECES as f32;
                    let s = 1.0 - t;
                    let at = |p0: f32, p1: f32, p2: f32, p3: f32| {
                        s * s * s * p0
                            + 3.0 * s * s * t * p1
                            + 3.0 * s * t * t * p2
                            + t * t * t * p3
                    };
                    let point =
                        Point::new(at(from.x, a.x, b.x, end.x), at(from.y, a.y, b.y, end.y));
                    edges.push((current, point));
                    current = point;
                }
            }
            PathSegment::Close => {
                edges.push((current, start));
                current = start;
            }
        }
    }
    edges.push((current, start));
    edges
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestFont;

    const L: &[(i16, i16)] = &[
        (100, 0),
        (100, 700),
        (200, 700),
        (200, 100),
        (500, 100),
        (500, 0),
    ];
    const T: &[(i16, i16)] = &[
        (250, 0),
        (250, 600),
        (50, 600),
        (50, 700),
        (550, 700),
        (550, 600),
        (350, 600),
        (350, 0),
    ];

    fn reference() -> Font {
        let mut font = TestFont::squares("Reference", "");
        font.glyphs = vec![('L', L.to_vec()), ('T', T.to_vec())];
        font.font()
    }

    #[test]
    fn shapes_are_recognized_in_a_font_without_names() {
        let mut matcher = GlyphMatcher::new();
        matcher.add(&reference(), "LTX".chars());
        let moved = |points: &[(i16, i16)]| points.iter().map(|&(x, y)| (x + 10, y)).collect();
        let mut unknown = TestFont::squares("Unknown", "");
        unknown.omit = vec![*b"cmap"];
        unknown.glyphs = vec![('1', moved(T)), ('2', moved(L)), ('3', Vec::new())];
        let unknown = unknown.font();
        for (glyph, want) in [(1, 'T'), (2, 'L'), (3, ' ')] {
            let found = matcher.identify(&unknown, GlyphId(glyph));
            let found = found.expect("a similar glyph");
            assert_eq!(found.character, want);
            assert!(found.confidence > 0.9, "{found:?}");
        }
    }

    #[test]
    fn other_shapes_and_sizes_do_not_match() {
        let mut matcher = GlyphMatcher::new();
        matcher.add(&reference(), ['L']);
        assert!(matcher.identify(&reference(), GlyphId(2)).is_none());
        let half = L.iter().map(|&(x, y)| (x / 2, y / 2)).collect();
        let mut small = TestFont::squares("Small", "");
        small.glyphs = vec![('x', half)];
        assert!(matcher.identify(&small.font(), GlyphId(1)).is_none());
    }

    #[test]
    fn ink_covers_a_full_square_and_leaves_the_counter_empty() {
        let mut path = Path::new();
        path.rect(Rect::new(0.0, 0.0, 1.0, 1.0));
        let full = Fingerprint::new(&path).expect("a square");
        assert!(full.ink.iter().all(|ink| (ink - 1.0).abs() < 1e-3));
        // A smaller square drawn the other way around cuts a hole.
        let counter = [(0.25, 0.25), (0.25, 0.75), (0.75, 0.75), (0.75, 0.25)];
        for (index, (x, y)) in counter.into_iter().enumerate() {
            let point = Point::new(x, y);
            if index == 0 {
                path.move_to(point);
            } else {
                path.line_to(point);
            }
        }
        path.close();
        let ring = Fingerprint::new(&path).expect("a ring");
        assert!(ring.ink[8 * GRID + 8].abs() < 1e-3);
        assert!((ring.ink[0] - 1.0).abs() < 1e-3);
    }

    #[test]
    fn curved_glyphs_rank_by_shape_distance_and_zero_advance_blanks_do_not_match() {
        let mut oval = Path::new();
        oval.move_to(Point::new(0.3, 0.0));
        oval.curve_to(
            Point::new(0.55, 0.0),
            Point::new(0.55, 0.7),
            Point::new(0.3, 0.7),
        );
        oval.curve_to(
            Point::new(0.05, 0.7),
            Point::new(0.05, 0.0),
            Point::new(0.3, 0.0),
        );
        oval.close();

        let mut slightly_shifted_oval = Path::new();
        slightly_shifted_oval.move_to(Point::new(0.31, 0.0));
        slightly_shifted_oval.curve_to(
            Point::new(0.56, 0.01),
            Point::new(0.56, 0.69),
            Point::new(0.31, 0.7),
        );
        slightly_shifted_oval.curve_to(
            Point::new(0.06, 0.69),
            Point::new(0.06, 0.01),
            Point::new(0.31, 0.0),
        );
        slightly_shifted_oval.close();

        let mut stem = Path::new();
        stem.rect(Rect::new(0.25, 0.0, 0.35, 0.7));

        let fp_oval = Fingerprint::new(&oval).expect("oval fingerprint");
        let fp_shifted = Fingerprint::new(&slightly_shifted_oval).expect("shifted fingerprint");
        let fp_stem = Fingerprint::new(&stem).expect("stem fingerprint");

        assert!(fp_oval.distance(&fp_oval) < 1e-6);
        let d_near = fp_oval.distance(&fp_shifted);
        let d_far = fp_oval.distance(&fp_stem);
        assert!(
            d_near < 0.08 && d_near < d_far,
            "expected curved oval distance {d_near} < stem distance {d_far}"
        );

        let matcher = GlyphMatcher::new();
        let mut zero_adv = TestFont::squares("ZeroAdv", " ");
        zero_adv.glyphs[0].1.clear();
        zero_adv.extra = vec![(*b"hmtx", vec![0_u8; 8])];
        let zero_font = zero_adv.font();
        assert_eq!(matcher.identify(&zero_font, GlyphId(1)), None);
    }
}
