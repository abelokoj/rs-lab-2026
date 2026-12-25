use std::ops::Range;

use unicode_normalization::char::{canonical_combining_class, compose, decompose_compatible};

/// Which differences [`fold_with`] ignores, besides those it always ignores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct FoldOptions {
    /// Treat upper and lower case as equal.
    pub ignore_case: bool,
    /// Treat letters with and without accents or vowel points as equal.
    pub ignore_accents: bool,
}

impl Default for FoldOptions {
    fn default() -> Self {
        Self {
            ignore_case: true,
            ignore_accents: true,
        }
    }
}

/// Text prepared for searching, with a map back to the original.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FoldedText {
    text: String,
    /// The source character behind each byte of `text`.
    sources: Vec<Range<usize>>,
    source_len: usize,
}

impl FoldedText {
    /// Returns the folded text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns the byte offset in the original of the character behind a folded byte offset.
    ///
    /// Offsets at or past the end of the folded text give the length of the original.
    #[must_use]
    pub fn original_offset(&self, folded: usize) -> usize {
        self.sources
            .get(folded)
            .map_or(self.source_len, |source| source.start)
    }

    /// Returns the byte range of the original text that produced a folded byte range.
    ///
    /// The result covers whole characters, including accents, soft hyphens, and other characters
    /// that folding dropped after the last matched one. An empty range stays empty.
    #[must_use]
    pub fn original_range(&self, folded: Range<usize>) -> Range<usize> {
        let start = self.original_offset(folded.start);
        if folded.end <= folded.start {
            return start..start;
        }
        let last_end = self
            .sources
            .get(folded.end - 1)
            .map_or(self.source_len, |source| source.end);
        start..self.original_offset(folded.end).max(last_end)
    }

    /// Adds a character that came from `source`.
    fn push(&mut self, c: char, source: Range<usize>) {
        // Hangul letters typed one by one are joined, so they match whole syllables.
        if matches!(c, '\u{1161}'..='\u{11C2}')
            && let Some(joined) = self
                .text
                .chars()
                .next_back()
                .and_then(|last| compose(last, c))
        {
            self.text.pop();
            let first = self
                .sources
                .get(self.text.len())
                .map_or(source.start, |s| s.start);
            self.sources.truncate(self.text.len());
            self.append(joined, &(first..source.end));
            return;
        }
        self.append(c, &source);
    }

    fn append(&mut self, c: char, source: &Range<usize>) {
        self.text.push(c);
        self.sources.resize(self.text.len(), source.clone());
    }
}

/// Folds `text` so that a search ignores case, accents, and the differences [`fold_with`] lists.
#[must_use]
pub fn fold_for_search(text: &str) -> FoldedText {
    fold_with(text, FoldOptions::default())
}

/// Folds `text` for searching with chosen options.
///
/// Always folded: ligatures and other compatibility forms, half-width and full-width forms,
/// katakana to hiragana, curly quotes and dashes to plain ones, and white space to a space. Soft
/// hyphens, joiners, and variation selectors are removed. Kana voicing marks and the vowel signs
/// of Indic scripts are letters, not accents, so they are kept.
#[must_use]
pub fn fold_with(text: &str, options: FoldOptions) -> FoldedText {
    let mut folded = FoldedText {
        text: String::with_capacity(text.len()),
        sources: Vec::with_capacity(text.len()),
        source_len: text.len(),
    };
    for (start, c) in text.char_indices() {
        let source = start..start + c.len_utf8();
        if is_ignorable(c) {
            continue;
        }
        if matches!(c, '\u{AC00}'..='\u{D7A3}') {
            folded.push(c, source);
            continue;
        }
        decompose_compatible(c, |part| {
            if options.ignore_accents {
                if is_accent(part) {
                    return;
                }
                if let Some(plain) = without_stroke(part) {
                    for letter in plain.chars() {
                        fold_case(letter, options, |c| folded.push(c, source.clone()));
                    }
                    return;
                }
            }
            fold_case(simplify(part), options, |c| folded.push(c, source.clone()));
        });
    }
    folded
}

/// Characters that carry no visible content of their own.
fn is_ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{AD}' | '\u{34F}' | '\u{61C}' | '\u{640}' | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}'
            | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{E0100}'..='\u{E01EF}'
    )
}

/// Accents, and Hebrew and Arabic points, by canonical combining class.
///
/// Classes 7 to 9 are nukta, kana voicing, and virama; 84 to 132 are vowel signs of South and
/// Southeast Asian scripts. All of those change the letter.
fn is_accent(c: char) -> bool {
    matches!(canonical_combining_class(c), 1 | 10..=36 | 200..=240)
}

/// Letters that Unicode does not decompose although readers see an ordinary letter with a mark.
fn without_stroke(c: char) -> Option<&'static str> {
    Some(match c {
        'Ø' => "O",
        'ø' => "o",
        'Đ' => "D",
        'đ' => "d",
        'Ł' => "L",
        'ł' => "l",
        'Ħ' => "H",
        'ħ' => "h",
        'Ŧ' => "T",
        'ŧ' => "t",
        'Æ' => "AE",
        'æ' => "ae",
        'Œ' => "OE",
        'œ' => "oe",
        _ => return None,
    })
}

fn simplify(c: char) -> char {
    match c {
        '\u{2018}'..='\u{201B}' => '\'',
        '\u{201C}'..='\u{201F}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        // Katakana and hiragana sit 0x60 apart.
        '\u{30A1}'..='\u{30F6}' | '\u{30FD}' | '\u{30FE}' => {
            char::from_u32(u32::from(c) - 0x60).unwrap_or(c)
        }
        _ if c.is_whitespace() => ' ',
        _ => c,
    }
}

fn fold_case(c: char, options: FoldOptions, mut emit: impl FnMut(char)) {
    if !options.ignore_case {
        emit(c);
    } else if c.is_ascii() {
        emit(c.to_ascii_lowercase());
    } else {
        // Going through upper case joins letters whose lower-case forms differ: final sigma
        // with sigma, and sharp s with "ss".
        c.to_lowercase()
            .flat_map(char::to_uppercase)
            .flat_map(char::to_lowercase)
            .filter(|&c| !(options.ignore_accents && is_accent(c)))
            .for_each(emit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fold(text: &str) -> String {
        fold_for_search(text).as_str().to_owned()
    }

    #[test]
    fn folds_case_accents_and_compatibility_forms() {
        for (input, want) in [
            ("Café", "cafe"),
            ("Cafe\u{301}", "cafe"),
            ("STRASSE", "strasse"),
            ("Straße", "strasse"),
            ("ΣΟΦΟΣ", "σοφοσ"),
            ("σοφος", "σοφοσ"),
            ("eﬃcient", "efficient"),
            ("co\u{ad}operate", "cooperate"),
            ("ＡＢＣ", "abc"),
            ("ｶﾞ", "か\u{3099}"),
            ("ガ", "か\u{3099}"),
            ("が", "か\u{3099}"),
            ("Łódź", "lodz"),
            ("don\u{2019}t", "don't"),
            ("a\u{a0}b", "a b"),
            ("\u{1112}\u{1161}\u{11ab}", "한"),
        ] {
            assert_eq!(fold(input), want, "folding {input:?}");
        }
    }

    #[test]
    fn options_keep_case_and_accents() {
        let exact = FoldOptions {
            ignore_case: false,
            ignore_accents: false,
        };
        assert_eq!(fold_with("É", exact).as_str(), "E\u{301}");
        assert_eq!(fold_with("Ø", exact).as_str(), "Ø");
    }

    #[test]
    fn maps_matches_back() {
        let text = "x co\u{ad}öp ﬁn";
        let folded = fold_for_search(text);
        assert_eq!(folded.as_str(), "x coop fin");
        let at = folded.as_str().find("coop").expect("word is present");
        assert_eq!(&text[folded.original_range(at..at + 4)], "co\u{ad}öp");
        // Half of a ligature maps to the whole ligature.
        let at = folded.as_str().find("fin").expect("word is present");
        assert_eq!(&text[folded.original_range(at..at + 1)], "ﬁ");
        assert_eq!(&text[folded.original_range(at + 1..at + 3)], "ﬁn");
        assert_eq!(folded.original_offset(999), text.len());
    }

    #[test]
    fn a_match_includes_the_accent_that_follows() {
        let text = "e\u{301}a";
        let folded = fold_for_search(text);
        assert_eq!(folded.original_range(0..1), 0..3);
        assert_eq!(folded.original_range(1..1), 3..3);
    }

    #[test]
    fn hangul_letters_map_to_one_syllable() {
        let text = "\u{1112}\u{1161}\u{11ab}!";
        let folded = fold_for_search(text);
        assert_eq!(folded.original_range(0.."한".len()), 0..9);
    }
}
