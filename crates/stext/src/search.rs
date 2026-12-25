//! Finds text on pages.

use std::borrow::Borrow;
use std::error::Error;
use std::fmt;
use std::ops::Range;

use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use rupdf_core::text::{FoldOptions, FoldedText, fold_with};
use rupdf_core::{CancelToken, Cancelled, Quad};

use crate::letters::{is_ideographic, is_mark};
use crate::{FlatText, NeedleSyntax, SearchOptions, TextPage};

/// Why a search cannot start.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SearchError {
    /// A needle has nothing to look for.
    EmptyNeedle,
    /// A regular expression is wrong or too large.
    InvalidRegexp(String),
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyNeedle => f.write_str("empty search text"),
            Self::InvalidRegexp(message) => write!(f, "invalid regular expression: {message}"),
        }
    }
}

impl Error for SearchError {}

/// A place where a needle was found.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// Number of the page, as given by the caller.
    pub page: usize,
    /// Which needle was found, counted from 0.
    pub needle: usize,
    /// The characters found, as indexes into [`TextPage::chars`].
    pub chars: Range<u32>,
    /// Their areas, one for each line.
    pub quads: Vec<Quad>,
}

/// Order in which [`Searcher::hits`] returns the hits of a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SearchDirection {
    /// From the start of the page to its end.
    #[default]
    Forward,
    /// From the end of the page to its start.
    Backward,
}

/// A prepared search for one or more needles. Threads can share it.
#[derive(Debug, Clone)]
pub struct Searcher {
    options: SearchOptions,
    needles: Vec<Needle>,
}

#[derive(Debug, Clone)]
struct Needle {
    text: String,
    pattern: Regex,
    /// The folded needle, if it has hyphens that a line break may hide.
    hyphenated: Option<Vec<char>>,
    /// Whether a match may contain line breaks.
    spans_lines: bool,
}

/// The text of a page in the form that needles are compared with.
struct Haystack {
    flat: FlatText,
    folded: Option<FoldedText>,
}

impl Searcher {
    /// Prepares a search for several needles.
    ///
    /// Accents are only ignored for [`NeedleSyntax::Text`] and [`NeedleSyntax::Regexp`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError`] if a needle is empty or not a valid regular expression.
    ///
    /// # Examples
    ///
    /// ```
    /// use rupdf_stext::{SearchOptions, Searcher, TextPage};
    ///
    /// # fn main() -> Result<(), rupdf_stext::SearchError> {
    /// let searcher = Searcher::new(["first", "second"], &SearchOptions::default())?;
    /// assert!(searcher.search_page(&TextPage::default(), 0).is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn new<S: AsRef<str>>(
        needles: impl IntoIterator<Item = S>,
        options: &SearchOptions,
    ) -> Result<Self, SearchError> {
        Ok(Self {
            options: *options,
            needles: needles
                .into_iter()
                .map(|needle| Needle::new(needle.as_ref(), options))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Returns the texts searched for, or `None` if a needle is a regular expression.
    pub(crate) fn plain_needles(&self) -> Option<impl Iterator<Item = &str>> {
        (self.options.syntax != NeedleSyntax::Regexp)
            .then(|| self.needles.iter().map(|needle| needle.text.as_str()))
    }

    /// Finds every hit on one page, in reading order.
    #[must_use]
    pub fn search_page(&self, page: &TextPage, number: usize) -> Vec<SearchHit> {
        let haystack = self.haystack(page);
        let mut hits = Vec::new();
        for (index, needle) in self.needles.iter().enumerate() {
            for bytes in haystack.find(needle, self.options.whole_words) {
                let chars = haystack.flat.chars(bytes);
                if !chars.is_empty() {
                    hits.push(SearchHit {
                        page: number,
                        needle: index,
                        quads: page.quads(chars.clone()),
                        chars,
                    });
                }
            }
        }
        hits.sort_by_key(|hit| (hit.chars.start, hit.needle));
        hits
    }

    /// Searches pages in parallel and returns every hit in page order.
    ///
    /// `load` extracts a page; it runs on several threads at once.
    ///
    /// # Errors
    ///
    /// Returns the first error of `load`, or an error made of [`Cancelled`] once `cancel` is
    /// cancelled.
    pub fn search_all<P, E>(
        &self,
        pages: Range<usize>,
        cancel: &CancelToken,
        load: impl Fn(usize) -> Result<P, E> + Sync,
    ) -> Result<Vec<SearchHit>, E>
    where
        P: Borrow<TextPage>,
        E: From<Cancelled> + Send,
    {
        let hits: Vec<Vec<SearchHit>> = pages
            .into_par_iter()
            .map(|number| -> Result<Vec<SearchHit>, E> {
                cancel.check()?;
                Ok(self.search_page(load(number)?.borrow(), number))
            })
            .collect::<Result<_, _>>()?;
        Ok(hits.into_iter().flatten().collect())
    }

    /// Searches page after page and loads each one only when its hits are asked for.
    ///
    /// Give the pages in the order of the search, for example from the current page to the last and
    /// then from the first. The iterator ends after the first error, which is made of [`Cancelled`]
    /// once `cancel` is cancelled.
    pub fn hits<P, E>(
        &self,
        pages: impl IntoIterator<Item = usize>,
        direction: SearchDirection,
        cancel: &CancelToken,
        mut load: impl FnMut(usize) -> Result<P, E>,
    ) -> impl Iterator<Item = Result<SearchHit, E>>
    where
        P: Borrow<TextPage>,
        E: From<Cancelled>,
    {
        let mut has_failed = false;
        pages
            .into_iter()
            .map_while(move |number| {
                if has_failed {
                    return None;
                }
                let page = match cancel.check().map_err(E::from).and_then(|()| load(number)) {
                    Ok(page) => page,
                    Err(error) => {
                        has_failed = true;
                        return Some(vec![Err(error)]);
                    }
                };
                let mut hits = self.search_page(page.borrow(), number);
                if direction == SearchDirection::Backward {
                    hits.reverse();
                }
                Some(hits.into_iter().map(Ok).collect())
            })
            .flatten()
    }

    fn haystack(&self, page: &TextPage) -> Haystack {
        let flat = page.flatten(&self.options.flatten);
        let fold = match self.options.syntax {
            NeedleSyntax::Text => Some(fold_options(&self.options)),
            // The expression itself decides about case.
            NeedleSyntax::Regexp if self.options.ignore_diacritics => {
                let mut fold = FoldOptions::default();
                fold.ignore_case = false;
                Some(fold)
            }
            NeedleSyntax::Regexp | NeedleSyntax::Exact => None,
        };
        let folded = fold.map(|fold| fold_with(flat.as_str(), fold));
        Haystack { flat, folded }
    }
}

fn fold_options(options: &SearchOptions) -> FoldOptions {
    let mut fold = FoldOptions::default();
    fold.ignore_case = options.ignore_case;
    fold.ignore_accents = options.ignore_diacritics;
    fold
}

impl Needle {
    fn new(text: &str, options: &SearchOptions) -> Result<Self, SearchError> {
        if text.trim().is_empty() {
            return Err(SearchError::EmptyNeedle);
        }
        let mut hyphenated = None;
        let mut ignores_case = options.ignore_case;
        let pattern = match options.syntax {
            NeedleSyntax::Text => {
                // The page is folded in the same way, case included.
                ignores_case = false;
                let folded = fold_with(text, fold_options(options));
                if folded.as_str().trim().is_empty() {
                    return Err(SearchError::EmptyNeedle);
                }
                if folded.as_str().contains('-') && !options.flatten.keep_hyphens {
                    hyphenated = Some(folded.as_str().chars().collect());
                }
                literal(folded.as_str(), hyphenated.is_some())
            }
            NeedleSyntax::Exact => regex::escape(text),
            NeedleSyntax::Regexp if options.ignore_diacritics => without_accents(text),
            NeedleSyntax::Regexp => text.to_owned(),
        };
        let pattern = RegexBuilder::new(&pattern)
            .case_insensitive(ignores_case)
            .multi_line(true)
            .build()
            .map_err(|error| SearchError::InvalidRegexp(error.to_string()))?;
        Ok(Self {
            text: text.to_owned(),
            pattern,
            hyphenated,
            spans_lines: options.syntax != NeedleSyntax::Text || text.contains('\n'),
        })
    }

    /// Returns `true` when every hyphen that the match lacks was left out at a line break.
    fn has_its_hyphens(&self, found: &str, start: usize, haystack: &Haystack) -> bool {
        let Some(needle) = &self.hyphenated else {
            return true;
        };
        let end = start + found.len();
        let mut found = found.char_indices().peekable();
        let mut needle = needle.iter().copied().peekable();
        while let Some(expected) = needle.next() {
            if expected == ' ' {
                // Any number of spaces stands for any other.
                while needle.next_if_eq(&' ').is_some() {}
                while found.next_if(|(_, c)| *c == ' ').is_some() {}
            } else if found.next_if(|(_, c)| *c == expected).is_none() {
                let at = found.peek().map_or(end, |(offset, _)| start + offset);
                if !haystack.flat.is_join(haystack.original(at)) {
                    return false;
                }
            }
        }
        true
    }
}

/// Writes an expression that matches folded text.
fn literal(text: &str, has_optional_hyphens: bool) -> String {
    let mut pattern = String::with_capacity(text.len() * 2);
    let mut was_space = false;
    for c in text.chars() {
        if c == ' ' {
            if !was_space {
                pattern.push_str(" +");
            }
        } else if c == '-' && has_optional_hyphens {
            pattern.push_str("-?");
        } else {
            pattern.push_str(&regex::escape(c.encode_utf8(&mut [0; 4])));
        }
        was_space = c == ' ';
    }
    pattern
}

/// Removes the accents of the letters of a regular expression.
fn without_accents(pattern: &str) -> String {
    let mut fold = FoldOptions::default();
    fold.ignore_case = false;
    let mut plain = String::with_capacity(pattern.len());
    for c in pattern.chars() {
        // Folding other characters could change what the expression means.
        if c.is_alphabetic() && !c.is_ascii() {
            plain.push_str(fold_with(c.encode_utf8(&mut [0; 4]), fold).as_str());
        } else {
            plain.push(c);
        }
    }
    plain
}

impl Haystack {
    fn text(&self) -> &str {
        self.folded
            .as_ref()
            .map_or(self.flat.as_str(), FoldedText::as_str)
    }

    /// Returns the place in the flat text of a place in the searched text.
    fn original(&self, offset: usize) -> usize {
        self.folded
            .as_ref()
            .map_or(offset, |folded| folded.original_offset(offset))
    }

    /// Finds a needle and returns the matching bytes of the flat text.
    fn find(&self, needle: &Needle, whole_words: bool) -> impl Iterator<Item = Range<usize>> {
        let text = self.text();
        needle
            .pattern
            .find_iter(text)
            .filter(move |found| {
                !found.is_empty()
                    && !(self.folded.is_some() && ends_before_mark(text, found.end()))
                    && (!whole_words || is_whole(text, found.range()))
                    && needle.has_its_hyphens(found.as_str(), found.start(), self)
            })
            .map(move |found| match &self.folded {
                Some(folded) => folded.original_range(found.range()),
                None => found.range(),
            })
            .filter(move |found| {
                // Folding turned the line breaks that the caller wants to keep into spaces.
                needle.spans_lines
                    || !self
                        .flat
                        .as_str()
                        .get(found.clone())
                        .is_some_and(|text| text.contains('\n'))
            })
    }
}

/// Returns `true` when the letter before `end` has an accent that the match leaves out. Folded text
/// keeps accents that count as characters of their own.
fn ends_before_mark(text: &str, end: usize) -> bool {
    text.get(end..)
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| is_mark(c) || matches!(c, '\u{3099}' | '\u{309A}'))
}

/// Returns `true` when a match does not start or end inside a word.
fn is_whole(text: &str, found: Range<usize>) -> bool {
    let is_letter = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() && !is_ideographic(c));
    let (before, rest) = text.split_at(found.start);
    let (found, after) = rest.split_at(found.len());
    !(is_letter(before.chars().next_back()) && is_letter(found.chars().next()))
        && !(is_letter(found.chars().next_back()) && is_letter(after.chars().next()))
}
