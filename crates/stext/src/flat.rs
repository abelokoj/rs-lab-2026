//! The text of a page as one string.

use std::ops::Range;

use crate::letters::{is_broken_word, is_ideographic};
use crate::{FlattenOptions, Line, Style, TextChar, TextPage};

/// The text of a page as one string, with a map back to its characters.
///
/// Lines are joined into running text unless [`FlattenOptions`] asks for line breaks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlatText {
    text: String,
    /// Where each character of the page starts in `text`, and its index. Both numbers grow.
    sources: Vec<(u32, u32)>,
    /// Where a hyphen at the end of a line was left out.
    joins: Vec<u32>,
}

/// What stands between two lines of running text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Joint {
    Nothing,
    Space,
    /// The hyphen at the end of the first line only marks the break of a word.
    Hyphen,
}

impl FlatText {
    /// Returns the text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns the characters that stand in a range of bytes, as indexes into
    /// [`TextPage::chars`].
    ///
    /// The result is empty when the range only holds breaks between lines.
    #[must_use]
    pub fn chars(&self, bytes: Range<usize>) -> Range<u32> {
        let start = self
            .sources
            .partition_point(|(offset, _)| (*offset as usize) < bytes.start);
        let end = self
            .sources
            .partition_point(|(offset, _)| (*offset as usize) < bytes.end);
        match (
            self.sources.get(start),
            self.sources.get(end.wrapping_sub(1)),
        ) {
            (Some((_, first)), Some((_, last))) if start < end => *first..*last + 1,
            _ => 0..0,
        }
    }

    /// Returns `true` when a hyphen was left out at this byte offset.
    pub(crate) fn is_join(&self, offset: usize) -> bool {
        u32::try_from(offset).is_ok_and(|offset| self.joins.binary_search(&offset).is_ok())
    }

    /// Returns the current length, or `None` when the text is too long for the map.
    fn offset(&self) -> Option<u32> {
        u32::try_from(self.text.len()).ok()
    }
}

impl TextPage {
    /// Returns the text of the page in reading order as one string.
    #[must_use]
    pub fn flatten(&self, options: &FlattenOptions) -> FlatText {
        let mut flat = FlatText {
            text: String::with_capacity(self.chars.len()),
            sources: Vec::with_capacity(self.chars.len()),
            joins: Vec::new(),
        };
        for (index, line) in self.lines.iter().enumerate() {
            let next = self.lines.get(index + 1);
            let joint = next.map(|next| self.searchable_joint(line, next));
            let drops_hyphen = joint == Some(Joint::Hyphen) && !options.keep_hyphens;
            let chars = self.line_chars(line);
            let kept = chars.len() - usize::from(drops_hyphen);
            for (index, ch) in (line.chars.start..).zip(chars.iter().take(kept)) {
                let Some(offset) = flat.offset() else {
                    return flat;
                };
                flat.sources.push((offset, index));
                flat.text.push(ch.c);
            }
            let (Some(next), Some(joint)) = (next, joint) else {
                break;
            };
            if drops_hyphen {
                flat.joins.extend(flat.offset());
            } else if next.is_joined {
                // The next line only looks different.
            } else if next.starts_block && options.keep_paragraphs {
                flat.text
                    .push_str(if options.keep_lines { "\n\n" } else { "\n" });
            } else if options.keep_lines {
                flat.text.push('\n');
            } else if joint == Joint::Space {
                flat.text.push(' ');
            }
        }
        flat
    }

    /// Returns the characters of some lines as one line: with spaces between lines, and without the
    /// hyphens that only break words.
    pub(crate) fn running_text(&self, lines: &[Line]) -> Vec<TextChar> {
        let mut text: Vec<TextChar> = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            text.extend_from_slice(self.line_chars(line));
            let joint = lines
                .get(index + 1)
                .map_or(Joint::Nothing, |next| self.joint(line, next));
            match joint {
                Joint::Nothing => {}
                Joint::Space => {
                    if let Some(mut space) = text.last().copied() {
                        space.c = ' ';
                        text.push(space);
                    }
                }
                Joint::Hyphen => {
                    text.pop();
                }
            }
        }
        text
    }

    /// Decides how two lines that follow each other are joined.
    pub(crate) fn joint(&self, line: &Line, next: &Line) -> Joint {
        let last = self.line_chars(line).last();
        let first = self.line_chars(next).first();
        let (Some(last), Some(first)) = (last, first) else {
            return Joint::Nothing;
        };
        if last.style.contains(Style::LINE_HYPHEN) {
            return Joint::Hyphen;
        }
        let is_one_word = is_ideographic(last.c) && is_ideographic(first.c);
        if next.is_joined || is_one_word || last.c.is_whitespace() || first.c.is_whitespace() {
            Joint::Nothing
        } else {
            Joint::Space
        }
    }

    /// Like [`Self::joint`], but recognizes broken words even if extraction did not look for them.
    fn searchable_joint(&self, line: &Line, next: &Line) -> Joint {
        let letters = self.line_chars(line).iter().map(|ch| ch.c);
        let first = self.line_chars(next).first();
        if !next.is_joined && first.is_some_and(|first| is_broken_word(letters, first.c)) {
            Joint::Hyphen
        } else {
            self.joint(line, next)
        }
    }
}
