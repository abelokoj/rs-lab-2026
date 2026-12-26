//! Text extraction: characters, words, lines, paragraphs, and tables in reading order.
//!
//! [`TextPage::from_display_list`] turns a recorded page into a [`TextPage`]. [`TextDevice`] does
//! the same for events that arrive one by one, and can recognize characters by their shapes.
//!
//! - Search: [`Searcher`], with an optional saved [`SearchIndex`].
//! - Selection: [`TextPage::select`], [`TextPage::highlight`], [`TextPage::copy`].
//! - Output: [`TextWriter`] and [`TextPage::write_to`].
//! - Tables: [`TextPage::tables`], and [`join_tables`] for those that continue on the next page.
//!
//! # Examples
//!
//! ```
//! use rupdf_core::{CancelToken, Rect};
//! use rupdf_display::DisplayList;
//! use rupdf_stext::{OutputFormat, OutputOptions, StextOptions, TextPage};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let list = DisplayList::builder(Rect::new(0.0, 0.0, 595.0, 842.0)).finish();
//! let page = TextPage::from_display_list(&list, &StextOptions::semantic(), &CancelToken::new())?;
//! let mut text = Vec::new();
//! page.write_to(&mut text, OutputFormat::Text, 0, &OutputOptions::default())?;
//! assert!(text.is_empty());
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod assemble;
mod autolink;
mod bidi;
mod blocks;
mod cover;
mod decorate;
mod device;
mod flat;
mod frame;
mod fuzzy;
mod index;
mod joined;
mod letters;
mod lines;
mod model;
mod options;
mod order;
mod output;
mod raw;
mod search;
mod select;
mod shapes;
mod style;
mod table;
mod table_multi;
mod tags;
mod tuning;

pub use autolink::{DetectedWebLink, WebLinkKind, detect_web_links};
pub use device::TextDevice;
pub use flat::FlatText;
pub use fuzzy::{CaseMode, FuzzySearchHit, FuzzySearchOptions, OcrConfusionWeights, search_fuzzy};
pub use index::{IndexError, SearchIndex};
pub use joined::{TablePart, join_tables};
pub use model::{
    Block, BlockContent, Cell, FontId, FontInfo, ImageBlock, LanguageId, Line, Metatext,
    StructureBlock, StructureElement, StructureId, Table, TableKind, TextBlock, TextChar, TextPage,
    TextRole, VectorBlock,
};
pub use options::{
    FlattenOptions, NeedleSyntax, ReadingOrder, SearchOptions, StextOptions, TableOptions,
};
pub use output::{ImageOutput, OutputFormat, OutputOptions, TextWriter};
pub use search::{SearchDirection, SearchError, SearchHit, Searcher};
pub use select::{Selection, SelectionMode};
pub use style::Style;
pub use table_multi::{
    ExtractedFormula, RunningMarginConfig, RunningMargins, ScoredTable, TableQualityScore,
    TableStrategy, detect_running_headers_footers, detect_tables_with_strategy,
    extract_mathml_from_page, score_table, strip_running_headers_footers,
};
pub use tuning::Tuning;

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<TextPage>();
    assert_send_sync::<TextDevice>();
    assert_send_sync::<Searcher>();
    assert_send_sync::<SearchIndex>();
    assert_send_sync::<SearchError>();
    assert_send_sync::<IndexError>();
    assert_send_sync::<TextWriter<Vec<u8>>>();
};
