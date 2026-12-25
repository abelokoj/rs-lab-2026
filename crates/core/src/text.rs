//! Text encodings, normalization, search folding, scripts, bidirectional order, and line breaks.

mod bidi;
mod encoding;
mod fold;
mod script;

use icu_segmenter::LineSegmenter;
use icu_segmenter::options::LineBreakOptions;
use unicode_normalization::UnicodeNormalization;

pub use bidi::{BaseDirection, BidiParagraph, BidiRun, mirrored, visual_order};
pub use encoding::{Encoding, decode, detect_encoding};
pub use fold::{FoldOptions, FoldedText, fold_for_search, fold_with};
pub use script::Script;

/// Returns `text` in Unicode Normalization Form C (canonical composition).
#[must_use]
pub fn normalize_nfc(text: &str) -> String {
    text.nfc().collect()
}

/// Returns `text` in Unicode Normalization Form KC (compatibility composition).
#[must_use]
pub fn normalize_nfkc(text: &str) -> String {
    text.nfkc().collect()
}

/// Whether a line may or must end at a [`LineBreak`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BreakKind {
    /// The line may end here if it is full.
    Allowed,
    /// The line must end here, because a line-ending character comes just before.
    Mandatory,
}

/// A place where a line of text can end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineBreak {
    /// Byte offset of the first character after the break.
    pub offset: usize,
    /// Whether the break is optional.
    pub kind: BreakKind,
}

/// Finds the line-break opportunities in `text`, following Unicode Standard Annex #14.
///
/// Thai, Lao, Khmer, and Burmese text also breaks between words, although those scripts write no
/// spaces. The start and the end of the text are not reported.
#[must_use]
pub fn line_breaks(text: &str) -> Vec<LineBreak> {
    LineSegmenter::new_auto(LineBreakOptions::default())
        .segment_str(text)
        .filter(|&offset| offset > 0 && offset < text.len())
        .map(|offset| {
            let ends_line = text
                .get(..offset)
                .is_some_and(|before| before.ends_with(is_line_ending));
            LineBreak {
                offset,
                kind: if ends_line {
                    BreakKind::Mandatory
                } else {
                    BreakKind::Allowed
                },
            }
        })
        .collect()
}

fn is_line_ending(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BidiParagraph<'_>>();
    assert_send_sync::<FoldedText>();
    assert_send_sync::<Encoding>();
    assert_send_sync::<Script>();
    assert_send_sync::<LineBreak>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_composes() {
        assert_eq!(normalize_nfc("e\u{301}"), "\u{e9}");
        assert_eq!(normalize_nfc("\u{fb01}"), "\u{fb01}");
        assert_eq!(normalize_nfkc("\u{fb01}\u{ff21}"), "fiA");
    }

    #[test]
    fn line_breaks_after_spaces_and_newlines() {
        let breaks = line_breaks("one two\nthree");
        assert_eq!(
            breaks,
            [
                LineBreak {
                    offset: 4,
                    kind: BreakKind::Allowed
                },
                LineBreak {
                    offset: 8,
                    kind: BreakKind::Mandatory
                },
            ]
        );
        assert!(line_breaks("").is_empty());
        assert!(line_breaks("word").is_empty());
    }

    #[test]
    fn line_breaks_between_ideographs_but_not_at_nbsp() {
        assert_eq!(line_breaks("漢字").len(), 1);
        assert!(line_breaks("a\u{a0}b").is_empty());
    }
}
