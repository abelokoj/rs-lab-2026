use std::ops::Range;

use unicode_bidi::{BidiClass, Level, ParagraphBidiInfo};
use unicode_normalization::char::is_combining_mark;

/// The main direction of a paragraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BaseDirection {
    /// Taken from the first strongly directional character; left to right if there is none.
    #[default]
    Auto,
    /// Left to right.
    LeftToRight,
    /// Right to left.
    RightToLeft,
}

/// A stretch of text that is laid out in one direction.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BidiRun {
    /// Byte range in the paragraph's text.
    pub range: Range<usize>,
    /// Embedding level. Odd levels run right to left.
    pub level: u8,
}

impl BidiRun {
    /// Returns `true` when the characters of this run are laid out right to left.
    #[must_use]
    pub fn is_rtl(&self) -> bool {
        self.level % 2 == 1
    }
}

/// One paragraph of text with its bidirectional levels (Unicode Standard Annex #9).
///
/// Resolve the levels once for the whole paragraph, break it into lines, then ask for the visual
/// order of each line.
#[derive(Debug, PartialEq)]
pub struct BidiParagraph<'text> {
    info: ParagraphBidiInfo<'text>,
}

impl<'text> BidiParagraph<'text> {
    /// Resolves the levels of `text`, which should hold a single paragraph.
    #[must_use]
    pub fn new(text: &'text str, direction: BaseDirection) -> Self {
        let level = match direction {
            BaseDirection::Auto => None,
            BaseDirection::LeftToRight => Some(Level::ltr()),
            BaseDirection::RightToLeft => Some(Level::rtl()),
        };
        Self {
            info: ParagraphBidiInfo::new(text, level),
        }
    }

    /// Returns the paragraph's text.
    #[must_use]
    pub fn text(&self) -> &'text str {
        self.info.text
    }

    /// Returns the paragraph's own level: 0 for left to right, 1 for right to left.
    #[must_use]
    pub fn base_level(&self) -> u8 {
        self.info.paragraph_level.number()
    }

    /// Returns the level of the character at byte `offset`, before any line is formed.
    #[must_use]
    pub fn level_at(&self, offset: usize) -> Option<u8> {
        self.info.levels.get(offset).map(Level::number)
    }

    /// Returns the runs of one line in visual order, from left to right.
    ///
    /// `line` is a byte range of the text; parts outside the text are ignored. Trailing spaces
    /// take the paragraph's level, as the standard requires.
    #[must_use]
    pub fn visual_runs(&self, line: Range<usize>) -> Vec<BidiRun> {
        let end = line.end.min(self.info.levels.len());
        let start = line.start.min(end);
        let mut runs: Vec<BidiRun> = Vec::new();
        for (index, level) in self.line_levels(start..end).into_iter().enumerate() {
            let offset = start + index;
            match runs.last_mut() {
                Some(run) if run.level == level => run.range.end = offset + 1,
                _ => runs.push(BidiRun {
                    range: offset..offset + 1,
                    level,
                }),
            }
        }
        reorder(&mut runs, |run| run.level);
        runs
    }

    /// Returns one line as it appears from left to right, with brackets mirrored.
    ///
    /// Combining marks stay after the character they belong to.
    #[must_use]
    pub fn visual_text(&self, line: Range<usize>) -> String {
        let mut out = String::new();
        for run in self.visual_runs(line) {
            let text = self.info.text.get(run.range.clone()).unwrap_or_default();
            if !run.is_rtl() {
                out.push_str(text);
                continue;
            }
            let mut marks = Vec::new();
            for c in text.chars().rev() {
                if is_combining_mark(c) {
                    marks.push(c);
                } else {
                    out.push(mirrored(c).unwrap_or(c));
                    out.extend(marks.drain(..).rev());
                }
            }
            out.extend(marks.drain(..).rev());
        }
        out
    }

    /// Applies rule L1: separators, and the spaces before them or at the end of the line, take
    /// the paragraph's level. There is one level for each byte.
    fn line_levels(&self, line: Range<usize>) -> Vec<u8> {
        let base = self.base_level();
        let mut levels: Vec<u8> = self
            .info
            .levels
            .get(line.clone())
            .unwrap_or_default()
            .iter()
            .map(Level::number)
            .collect();
        let classes = self.info.original_classes.get(line).unwrap_or_default();
        let mut trailing = true;
        for (level, class) in levels.iter_mut().zip(classes).rev() {
            match class {
                BidiClass::B | BidiClass::S => trailing = true,
                BidiClass::WS
                | BidiClass::BN
                | BidiClass::FSI
                | BidiClass::LRI
                | BidiClass::RLI
                | BidiClass::PDI
                | BidiClass::LRE
                | BidiClass::RLE
                | BidiClass::LRO
                | BidiClass::RLO
                | BidiClass::PDF => {}
                _ => trailing = false,
            }
            if trailing {
                *level = base;
            }
        }
        levels
    }
}

/// Returns the logical index of each visual position, given the level of every item on a line.
#[must_use]
pub fn visual_order(levels: &[u8]) -> Vec<usize> {
    let mut items: Vec<(usize, u8)> = levels.iter().copied().enumerate().collect();
    reorder(&mut items, |item| item.1);
    items.into_iter().map(|(index, _)| index).collect()
}

/// Returns the character drawn in place of `c` in right-to-left text, such as `)` for `(`.
#[must_use]
pub fn mirrored(c: char) -> Option<char> {
    unicode_bidi_mirroring::get_mirrored(c)
}

/// Applies rule L2: reverses every sequence at each level, from the highest to the lowest odd one.
fn reorder<T>(items: &mut [T], level: impl Fn(&T) -> u8) {
    let highest = items.iter().map(&level).max();
    let lowest_odd = items.iter().map(&level).filter(|l| l % 2 == 1).min();
    let (Some(highest), Some(lowest_odd)) = (highest, lowest_odd) else {
        return;
    };
    for threshold in (lowest_odd..=highest).rev() {
        for sequence in items.split_mut(|item| level(item) < threshold) {
            sequence.reverse();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_to_right_text_is_one_run() {
        let paragraph = BidiParagraph::new("plain text", BaseDirection::Auto);
        assert_eq!(paragraph.base_level(), 0);
        assert_eq!(
            paragraph.visual_runs(0..10),
            [BidiRun {
                range: 0..10,
                level: 0
            }]
        );
    }

    #[test]
    fn mixed_text_is_reordered_and_mirrored() {
        // Hebrew alef, bet, and a bracketed gimel after Latin text.
        let paragraph =
            BidiParagraph::new("ab \u{5d0}\u{5d1}(\u{5d2})", BaseDirection::LeftToRight);
        assert_eq!(
            paragraph.visual_text(0..paragraph.text().len()),
            "ab (\u{5d2})\u{5d1}\u{5d0}"
        );
    }

    #[test]
    fn right_to_left_base_puts_latin_on_the_left() {
        let text = "\u{5d0} abc ";
        let paragraph = BidiParagraph::new(text, BaseDirection::Auto);
        assert_eq!(paragraph.base_level(), 1);
        assert_eq!(paragraph.visual_text(0..text.len()), " abc \u{5d0}");
    }

    #[test]
    fn marks_follow_their_base() {
        let paragraph = BidiParagraph::new("\u{5d0}\u{5b8}\u{5d1}", BaseDirection::Auto);
        assert_eq!(paragraph.visual_text(0..6), "\u{5d1}\u{5d0}\u{5b8}");
    }

    #[test]
    fn visual_order_matches_the_standard() {
        assert_eq!(
            visual_order(&[0, 0, 0, 1, 1, 1, 2, 2]),
            [0, 1, 2, 6, 7, 5, 4, 3]
        );
        assert!(visual_order(&[]).is_empty());
    }

    #[test]
    fn odd_ranges_do_not_panic() {
        let paragraph = BidiParagraph::new("\u{5d0}b", BaseDirection::Auto);
        let _ = paragraph.visual_text(1..900);
        assert!(paragraph.visual_runs(50..60).is_empty());
        assert_eq!(paragraph.level_at(99), None);
        let deep = "\u{202b}".repeat(5000) + "a";
        let paragraph = BidiParagraph::new(&deep, BaseDirection::Auto);
        assert!(!paragraph.visual_runs(0..deep.len()).is_empty());
    }
}
