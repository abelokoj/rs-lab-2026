//! Options for extraction, tables, flattening, and search.

use rupdf_core::Rect;
use rupdf_core::options::{OptionError, Options};

use crate::Tuning;

/// How blocks are put in reading order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReadingOrder {
    /// Structure tags when most of the page has them, the layout of the page otherwise.
    #[default]
    Automatic,
    /// The order in which the document paints its content.
    Stream,
    /// The layout of the page: columns, sidebars, footnotes, headers, and footers.
    Layout,
    /// Structure tags, however little of the page they cover.
    Tags,
}

/// Options for finding tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TableOptions {
    /// Keeps the lines of a cell with borders on all sides together in one row.
    ///
    /// Otherwise a row whose cells hold the same number of aligned lines becomes several rows.
    pub vertically_collapse_bordered_cells: bool,
}

impl TableOptions {
    /// Takes the table options out of a set of options.
    ///
    /// # Errors
    ///
    /// Returns [`OptionError::InvalidValue`] for a value of the wrong kind.
    pub fn take(options: &mut Options) -> Result<Self, OptionError> {
        Ok(Self {
            vertically_collapse_bordered_cells: options
                .take_bool("vertically-collapse-bordered-cells")?
                .unwrap_or(false),
        })
    }
}

/// Options for [`TextDevice`](crate::TextDevice).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StextOptions {
    /// Keeps images as blocks.
    pub preserve_images: bool,
    /// Keeps ligature characters instead of splitting them into letters.
    pub preserve_ligatures: bool,
    /// Starts a new line wherever the font, size, color, or style changes.
    pub preserve_spans: bool,
    /// Keeps every kind of white space instead of turning it into single spaces.
    pub preserve_whitespace: bool,
    /// Adds no spaces where the text only leaves a gap.
    pub inhibit_spaces: bool,
    /// Splits blocks where a paragraph or list item starts.
    pub paragraph_break: bool,
    /// Joins words that were hyphenated at the end of a line.
    pub dehyphenate: bool,
    /// Extracts the painted characters even if the document names a replacement.
    pub ignore_actual_text: bool,
    /// Uses the character code of characters whose Unicode value is unknown.
    pub use_code_for_unknown: bool,
    /// Uses the glyph number of characters whose Unicode value is unknown.
    pub use_glyph_for_unknown: bool,
    /// Recovers unknown Unicode characters by matching glyph outline shapes against bundled
    /// reference fonts.
    pub recover_text: bool,
    /// Measures character boxes from glyph outlines.
    pub accurate_bboxes: bool,
    /// Measures the height of a font from its letters instead of trusting its stated metrics.
    pub accurate_ascenders: bool,
    /// Widens character boxes to hold the whole glyph.
    pub accurate_side_bearings: bool,
    /// Looks for underlines, strikeouts, highlights, and bold text made by painting twice.
    pub collect_styles: bool,
    /// Leaves out characters, images, and vectors that are completely clipped.
    pub clip: bool,
    /// Leaves out everything that does not touch this area.
    pub clip_rect: Option<Rect>,
    /// Puts the blocks into blocks for the document's structure elements.
    pub structured: bool,
    /// Adds a block for each painted path.
    pub vectors: bool,
    /// Merges touching horizontal and vertical vectors.
    pub fuzzy_vectors: bool,
    /// Puts each part of the page, such as a column, into a block of its own.
    pub segment: bool,
    /// Finds tables.
    pub table_hunt: bool,
    /// How tables are found.
    pub tables: TableOptions,
    /// How blocks are ordered.
    pub reading_order: ReadingOrder,
    /// Thresholds.
    pub tuning: Tuning,
}

impl StextOptions {
    /// Returns options suited to rebuilding documents, as XHTML and Markdown output need them.
    #[must_use]
    pub fn semantic() -> Self {
        Self {
            preserve_images: true,
            paragraph_break: true,
            dehyphenate: true,
            collect_styles: true,
            clip: true,
            table_hunt: true,
            ..Self::default()
        }
    }

    /// Reads an option string; also returns warnings about unknown options.
    ///
    /// The names are those of `MuPDF`, plus `reading-order`, which is `auto`, `stream`, `layout`,
    /// or `tags`. The option `lazy-vectors` is accepted without effect, because vectors never
    /// split a line here.
    ///
    /// # Errors
    ///
    /// Returns [`OptionError`] if the text is malformed or a value is of the wrong kind.
    ///
    /// # Examples
    ///
    /// ```
    /// use rupdf_stext::StextOptions;
    ///
    /// # fn main() -> Result<(), rupdf_core::options::OptionError> {
    /// let (options, warnings) = StextOptions::parse("preserve-images,clip-rect=0:0:200:100")?;
    /// assert!(options.preserve_images && warnings.is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn parse(text: &str) -> Result<(Self, Vec<String>), OptionError> {
        let mut options = Options::parse(text)?;
        let parsed = Self::take(&mut options)?;
        Ok((parsed, options.finish()))
    }

    /// Takes the extraction and table options out of a set of options.
    ///
    /// # Errors
    ///
    /// Returns [`OptionError::InvalidValue`] for a value of the wrong kind.
    pub fn take(options: &mut Options) -> Result<Self, OptionError> {
        let mut flag = |name: &str| options.take_bool(name).map(Option::unwrap_or_default);
        // Known so that it gives no warning; see `parse`.
        flag("lazy-vectors")?;
        let mut parsed = Self {
            preserve_images: flag("preserve-images")?,
            preserve_ligatures: flag("preserve-ligatures")?,
            preserve_spans: flag("preserve-spans")?,
            preserve_whitespace: flag("preserve-whitespace")?,
            inhibit_spaces: flag("inhibit-spaces")?,
            paragraph_break: flag("paragraph-break")?,
            dehyphenate: flag("dehyphenate")?,
            ignore_actual_text: flag("ignore-actualtext")?,
            use_code_for_unknown: flag("use-cid-for-unknown-unicode")?,
            use_glyph_for_unknown: flag("use-gid-for-unknown-unicode")?,
            recover_text: flag("recover-text")?,
            accurate_bboxes: flag("accurate-bboxes")?,
            accurate_ascenders: flag("accurate-ascenders")?,
            accurate_side_bearings: flag("accurate-side-bearings")?,
            collect_styles: flag("collect-styles")?,
            clip: flag("clip")?,
            structured: flag("structured")?,
            vectors: flag("vectors")?,
            fuzzy_vectors: flag("fuzzy-vectors")?,
            segment: flag("segment")?,
            table_hunt: flag("table-hunt")?,
            ..Self::default()
        };
        parsed.clip_rect = match options.take_string("clip-rect") {
            Some(value) => Some(parse_rect("clip-rect", value)?),
            None => None,
        };
        parsed.reading_order = match options.take_string("reading-order") {
            None => ReadingOrder::Automatic,
            Some(value) => match value.as_str() {
                "auto" => ReadingOrder::Automatic,
                "stream" => ReadingOrder::Stream,
                "layout" => ReadingOrder::Layout,
                "tags" => ReadingOrder::Tags,
                _ => {
                    return Err(OptionError::InvalidValue {
                        name: "reading-order".to_owned(),
                        value,
                        expected: "auto, stream, layout, or tags",
                    });
                }
            },
        };
        parsed.tables = TableOptions::take(options)?;
        Ok(parsed)
    }
}

/// Reads `x0:y0:x1:y1`.
fn parse_rect(name: &str, value: String) -> Result<Rect, OptionError> {
    let sides: Vec<f32> = value
        .split(':')
        .filter_map(|side| side.trim().parse().ok())
        .filter(|side: &f32| side.is_finite())
        .collect();
    match sides[..] {
        [x0, y0, x1, y1] if value.matches(':').count() == 3 => Ok(Rect::new(x0, y0, x1, y1)),
        _ => Err(OptionError::InvalidValue {
            name: name.to_owned(),
            value,
            expected: "four numbers separated by colons",
        }),
    }
}

/// How the lines of a page become one string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FlattenOptions {
    /// Ends lines with a line break instead of a space.
    pub keep_lines: bool,
    /// Ends paragraphs with a line break instead of a space.
    pub keep_paragraphs: bool,
    /// Leaves words that were hyphenated at the end of a line as they are.
    pub keep_hyphens: bool,
}

/// What a search needle means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum NeedleSyntax {
    /// Text; ligatures, quotation marks, dashes, and widths may be written differently.
    #[default]
    Text,
    /// Text that must be found exactly as written.
    Exact,
    /// A regular expression.
    Regexp,
}

/// Options for [`Searcher`](crate::Searcher).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SearchOptions {
    /// What the needles mean.
    pub syntax: NeedleSyntax,
    /// Treats upper and lower case as equal.
    pub ignore_case: bool,
    /// Treats letters with and without accents as equal.
    pub ignore_diacritics: bool,
    /// Finds only matches that are not part of a longer word.
    pub whole_words: bool,
    /// How the page is turned into the text that is searched.
    pub flatten: FlattenOptions,
}

impl SearchOptions {
    /// Reads an option string; also returns warnings about unknown options.
    ///
    /// The names are those of `MuPDF`, plus `whole-words`.
    ///
    /// # Errors
    ///
    /// Returns [`OptionError`] if the text is malformed or a value is of the wrong kind.
    pub fn parse(text: &str) -> Result<(Self, Vec<String>), OptionError> {
        let mut options = Options::parse(text)?;
        let parsed = Self::take(&mut options)?;
        Ok((parsed, options.finish()))
    }

    /// Takes the search options out of a set of options.
    ///
    /// # Errors
    ///
    /// Returns [`OptionError::InvalidValue`] for a value of the wrong kind.
    pub fn take(options: &mut Options) -> Result<Self, OptionError> {
        let mut flag = |name: &str| options.take_bool(name).map(Option::unwrap_or_default);
        let (exact, regexp) = (flag("exact")?, flag("regexp")?);
        Ok(Self {
            syntax: if regexp {
                NeedleSyntax::Regexp
            } else if exact {
                NeedleSyntax::Exact
            } else {
                NeedleSyntax::Text
            },
            ignore_case: flag("ignore-case")?,
            ignore_diacritics: flag("ignore-diacritics")?,
            whole_words: flag("whole-words")?,
            flatten: FlattenOptions {
                keep_lines: flag("keep-lines")?,
                keep_paragraphs: flag("keep-paragraphs")?,
                keep_hyphens: flag("keep-hyphens")?,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_options_use_the_known_names() {
        let (options, warnings) = StextOptions::parse(
            "preserve-ligatures,use-cid-for-unknown-unicode,recover-text,clip-rect=10:20:5:40,\
             vertically-collapse-bordered-cells=yes,lazy-vectors,reading-order=stream,segmnt",
        )
        .expect("valid options");
        assert!(options.preserve_ligatures && options.use_code_for_unknown && options.recover_text);
        assert_eq!(options.clip_rect, Some(Rect::new(5.0, 20.0, 10.0, 40.0)));
        assert!(options.tables.vertically_collapse_bordered_cells);
        assert_eq!(options.reading_order, ReadingOrder::Stream);
        assert_eq!(
            warnings,
            ["unknown option \"segmnt\"; did you mean \"segment\"?"]
        );
    }

    #[test]
    fn bad_values_are_errors() {
        for text in ["clip-rect=1:2:3", "clip-rect=1:2:x:3:4", "reading-order=up"] {
            assert!(StextOptions::parse(text).is_err(), "options {text:?}");
        }
    }

    #[test]
    fn search_options_use_the_known_names() {
        let (options, warnings) =
            SearchOptions::parse("regexp,ignore-case,keep-hyphens").expect("valid options");
        assert_eq!(options.syntax, NeedleSyntax::Regexp);
        assert!(options.ignore_case && options.flatten.keep_hyphens);
        assert!(!options.ignore_diacritics && warnings.is_empty());
    }
}
