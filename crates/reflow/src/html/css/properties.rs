//! Every property that is understood, and how its value is read.

use std::sync::Arc;

use rupdf_display::BlendMode;

use super::color::{CssColor, parse_color};
use super::sheet::family_name;
use super::style::*;
use super::token::{
    Token, as_function, matching_close, split_at_top, split_commas, split_spaces, trim,
};
use super::values::{
    Length, PIXEL, Size, Units, angle, integer, length, number, number_or_percent, points,
    positive_length, positive_points, size,
};
use crate::html::counters::CounterStyle;

/// Most tracks, areas, and lines on each axis of a grid.
const MAX_TRACKS: i32 = 1000;

/// Most layers of a background and most shadows of a box.
const MAX_LAYERS: usize = 64;

/// Whether an element without a value for a property gets that of its parent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Inheritance {
    Inherited,
    Reset,
}

/// Where values come from that are not written out.
pub(crate) struct Sources<'s> {
    pub(crate) parent: &'s Style,
    pub(crate) units: &'s Units,
}

/// Names of properties that only change the `Style` through others or do nothing on a page.
const IGNORED: [&str; 10] = [
    "border-image",
    "background-attachment",
    "cursor",
    "text-rendering",
    "all",
    "src",
    "size",
    "marks",
    "unicode-range",
    "font-display",
];

macro_rules! longhands {
    ($($name:literal $inheritance:ident $field:ident $(. $part:ident)? = $parse:expr;)*) => {
        fn is_longhand(name: &str) -> bool {
            matches!(name, $($name)|*)
        }

        /// Whether a value is valid for a longhand property.
        fn accepts(name: &str, tokens: &[Token], units: &Units) -> bool {
            match name {
                $($name => $parse(tokens, units).is_some(),)*
                _ => false,
            }
        }

        /// Sets a longhand property; invalid values change nothing.
        pub(crate) fn apply(
            name: &str,
            tokens: &[Token],
            style: &mut Style,
            sources: &Sources<'_>,
        ) {
            let wide = match tokens {
                [Token::Ident(word)] => wide_keyword(word),
                _ => None,
            };
            match name {
                $($name => {
                    let from = match (wide, Inheritance::$inheritance) {
                        (Some(Wide::Inherit), _)
                        | (Some(Wide::Unset), Inheritance::Inherited) => Some(sources.parent),
                        (Some(_), _) => Some(&**Style::initial()),
                        (None, _) => None,
                    };
                    if let Some(from) = from {
                        style.$field $(. $part)? = from.$field $(. $part)?.clone();
                    } else if let Some(value) = $parse(tokens, sources.units) {
                        style.$field $(. $part)? = value;
                    }
                })*
                _ => {}
            }
            if name == "line-height"
                && matches!(style.leading, Leading::Height(_))
                && (wide.is_some() || accepts("line-height", tokens, sources.units))
            {
                style.leading = Leading::Auto;
            }
        }

        impl Style {
            /// Creates the style of an element without rules of its own.
            pub(crate) fn child_of(parent: &Self) -> Self {
                let mut style = Self::clone(Self::initial());
                $(if Inheritance::$inheritance == Inheritance::Inherited {
                    style.$field $(. $part)? = parent.$field $(. $part)?.clone();
                })*
                style.language.clone_from(&parent.language);
                style.custom = Arc::clone(&parent.custom);
                style
            }

            /// Copies the inherited values that differ between two styles into this one, where it
            /// has the value of the first.
            ///
            /// This is how `::first-line` changes the style of the elements in the line.
            pub(crate) fn with_changes(&self, from: &Self, to: &Self) -> Self {
                let mut style = self.clone();
                $(if Inheritance::$inheritance == Inheritance::Inherited
                    && style.$field $(. $part)? == from.$field $(. $part)?
                {
                    style.$field $(. $part)? = to.$field $(. $part)?.clone();
                })*
                style
            }
        }
    };
}

longhands! {
    "color" Inherited color = text_color;
    "text-fill-color" Inherited text_fill_color = parse_color;
    "text-stroke-width" Inherited text_stroke_width = border_width;
    "text-stroke-color" Inherited text_stroke_color = parse_color;
    "font-family" Inherited font_family = font_family;
    "font-size" Inherited font_size = font_size;
    "font-weight" Inherited font_weight = font_weight;
    "font-stretch" Inherited font_stretch = font_stretch;
    "font-style" Inherited font_style = font_style;
    "font-variant-caps" Inherited font_caps = FontCaps::parse;
    "font-variant-ligatures" Inherited font_ligatures = font_ligatures;
    "font-variant-numeric" Inherited font_numeric = font_numeric;
    "font-variant-position" Inherited font_position = font_position;
    "font-kerning" Inherited font_kerning = font_kerning;
    "font-feature-settings" Inherited font_features = font_features;
    "line-height" Inherited line_height = line_height;
    "-mupdf-leading" Inherited leading = mupdf_leading;
    "letter-spacing" Inherited letter_spacing = spacing;
    "word-spacing" Inherited word_spacing = spacing;
    "text-align" Inherited text_align = TextAlign::parse;
    "text-align-last" Inherited text_align_last = TextAlignLast::parse;
    "text-indent" Inherited text_indent = text_indent;
    "text-transform" Inherited text_transform = TextTransform::parse;
    "text-shadow" Inherited text_shadow = shadows;
    "text-underline-offset" Inherited underline_offset = auto_or_points;
    "white-space" Inherited white_space = WhiteSpace::parse;
    "tab-size" Inherited tab_size = tab_size;
    "word-break" Inherited word_break = WordBreak::parse;
    "overflow-wrap" Inherited overflow_wrap = OverflowWrap::parse;
    "hyphens" Inherited hyphens = Hyphens::parse;
    "hyphenate-character" Inherited hyphen_text = hyphen_text;
    "hyphenate-limit-chars" Inherited hyphen_limits = hyphen_limits;
    "direction" Inherited direction = Direction::parse;
    "writing-mode" Inherited writing_mode = WritingMode::parse;
    "text-orientation" Inherited text_orientation = TextOrientation::parse;
    "visibility" Inherited visibility = Visibility::parse;
    "list-style-type" Inherited list_style = list_style;
    "list-style-position" Inherited list_position = ListPosition::parse;
    "list-style-image" Inherited list_image = image;
    "quotes" Inherited quotes = quotes;
    "caption-side" Inherited caption_side = CaptionSide::parse;
    "border-collapse" Inherited border_collapse = BorderCollapse::parse;
    "border-spacing" Inherited border_spacing = border_spacing;
    "empty-cells" Inherited empty_cells = EmptyCells::parse;
    "orphans" Inherited orphans = line_count;
    "widows" Inherited widows = line_count;
    "ruby-position" Inherited ruby_position = RubyPosition::parse;
    "image-rendering" Inherited image_rendering = ImageRendering::parse;
    "page" Inherited page = page_name;
    "display" Reset display = display;
    "position" Reset position = Position::parse;
    "float" Reset float = Float::parse;
    "clear" Reset clear = Clear::parse;
    "top" Reset inset.top = auto_or_length;
    "right" Reset inset.right = auto_or_length;
    "bottom" Reset inset.bottom = auto_or_length;
    "left" Reset inset.left = auto_or_length;
    "z-index" Reset z_index = z_index;
    "width" Reset width = size;
    "height" Reset height = size;
    "min-width" Reset min_width = size;
    "min-height" Reset min_height = size;
    "max-width" Reset max_width = size;
    "max-height" Reset max_height = size;
    "box-sizing" Reset box_sizing = BoxSizing::parse;
    "aspect-ratio" Reset aspect_ratio = aspect_ratio;
    "margin-top" Reset margin.top = auto_or_length;
    "margin-right" Reset margin.right = auto_or_length;
    "margin-bottom" Reset margin.bottom = auto_or_length;
    "margin-left" Reset margin.left = auto_or_length;
    "padding-top" Reset padding.top = positive_length;
    "padding-right" Reset padding.right = positive_length;
    "padding-bottom" Reset padding.bottom = positive_length;
    "padding-left" Reset padding.left = positive_length;
    "border-top-style" Reset border_style.top = BorderStyle::parse;
    "border-right-style" Reset border_style.right = BorderStyle::parse;
    "border-bottom-style" Reset border_style.bottom = BorderStyle::parse;
    "border-left-style" Reset border_style.left = BorderStyle::parse;
    "border-top-width" Reset border_width.top = border_width;
    "border-right-width" Reset border_width.right = border_width;
    "border-bottom-width" Reset border_width.bottom = border_width;
    "border-left-width" Reset border_width.left = border_width;
    "border-top-color" Reset border_color.top = parse_color;
    "border-right-color" Reset border_color.right = parse_color;
    "border-bottom-color" Reset border_color.bottom = parse_color;
    "border-left-color" Reset border_color.left = parse_color;
    "border-top-left-radius" Reset border_radius.top = corner;
    "border-top-right-radius" Reset border_radius.right = corner;
    "border-bottom-right-radius" Reset border_radius.bottom = corner;
    "border-bottom-left-radius" Reset border_radius.left = corner;
    "outline-style" Reset outline_style = BorderStyle::parse;
    "outline-width" Reset outline_width = border_width;
    "outline-color" Reset outline_color = parse_color;
    "outline-offset" Reset outline_offset = points;
    "background-color" Reset background_color = parse_color;
    "background-image" Reset background_image = images;
    "background-position-x" Reset background_position_x = positions_x;
    "background-position-y" Reset background_position_y = positions_y;
    "background-size" Reset background_size = background_sizes;
    "background-repeat" Reset background_repeat = background_repeats;
    "background-origin" Reset background_origin = background_boxes;
    "background-clip" Reset background_clip = background_boxes;
    "box-shadow" Reset box_shadow = shadows;
    "opacity" Reset opacity = opacity;
    "mix-blend-mode" Reset blend_mode = blend_mode;
    "transform" Reset transform = transform;
    "transform-origin" Reset transform_origin = position;
    "overflow" Reset overflow = overflow;
    "vertical-align" Reset vertical_align = vertical_align;
    "unicode-bidi" Reset unicode_bidi = UnicodeBidi::parse;
    "text-decoration-line" Reset decoration_line = decoration_line;
    "text-decoration-style" Reset decoration_style = DecorationStyle::parse;
    "text-decoration-color" Reset decoration_color = parse_color;
    "text-decoration-thickness" Reset decoration_thickness = auto_or_points;
    "content" Reset content = content;
    "counter-reset" Reset counter_reset = counters_from_0;
    "counter-increment" Reset counter_increment = counters_from_1;
    "counter-set" Reset counter_set = counters_from_0;
    "break-before" Reset break_before = Break::parse;
    "break-after" Reset break_after = Break::parse;
    "break-inside" Reset break_inside = BreakInside::parse;
    "column-count" Reset column_count = column_count;
    "column-width" Reset column_width = column_width;
    "column-gap" Reset column_gap = gap;
    "row-gap" Reset row_gap = gap;
    "column-rule-style" Reset column_rule_style = BorderStyle::parse;
    "column-rule-width" Reset column_rule_width = border_width;
    "column-rule-color" Reset column_rule_color = parse_color;
    "column-fill" Reset column_fill = ColumnFill::parse;
    "column-span" Reset column_span = ColumnSpan::parse;
    "flex-direction" Reset flex_direction = FlexDirection::parse;
    "flex-wrap" Reset flex_wrap = FlexWrap::parse;
    "flex-grow" Reset flex_grow = positive_number;
    "flex-shrink" Reset flex_shrink = positive_number;
    "flex-basis" Reset flex_basis = flex_basis;
    "order" Reset order = integer;
    "align-items" Reset align_items = alignment;
    "align-self" Reset align_self = alignment;
    "align-content" Reset align_content = alignment;
    "justify-items" Reset justify_items = alignment;
    "justify-self" Reset justify_self = alignment;
    "justify-content" Reset justify_content = alignment;
    "grid-template-columns" Reset grid_columns = tracks;
    "grid-template-rows" Reset grid_rows = tracks;
    "grid-auto-columns" Reset grid_auto_columns = tracks;
    "grid-auto-rows" Reset grid_auto_rows = tracks;
    "grid-auto-flow" Reset grid_flow = grid_flow;
    "grid-template-areas" Reset grid_areas = grid_areas;
    "grid-row-start" Reset grid_row_start = grid_line;
    "grid-row-end" Reset grid_row_end = grid_line;
    "grid-column-start" Reset grid_column_start = grid_line;
    "grid-column-end" Reset grid_column_end = grid_line;
    "table-layout" Reset table_layout = TableLayout::parse;
    "object-fit" Reset object_fit = ObjectFit::parse;
    "object-position" Reset object_position = position;
}

/// Keywords that every property accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wide {
    Inherit,
    Initial,
    Unset,
}

fn wide_keyword(word: &str) -> Option<Wide> {
    match word.to_ascii_lowercase().as_str() {
        "inherit" => Some(Wide::Inherit),
        "initial" => Some(Wide::Initial),
        // The cascade replaces `revert` where an earlier origin has a value.
        "unset" | "revert" | "revert-layer" => Some(Wide::Unset),
        _ => None,
    }
}

/// Returns the longhands that a shorthand sets.
fn shorthand(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "margin" => &["margin-top", "margin-right", "margin-bottom", "margin-left"],
        "padding" => &[
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
        "inset" => &["top", "right", "bottom", "left"],
        "border-width" => &[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
        ],
        "border-style" => &[
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
        ],
        "border-color" => &[
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
        "border" => &[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
        "border-top" => &["border-top-width", "border-top-style", "border-top-color"],
        "border-right" => &[
            "border-right-width",
            "border-right-style",
            "border-right-color",
        ],
        "border-bottom" => &[
            "border-bottom-width",
            "border-bottom-style",
            "border-bottom-color",
        ],
        "border-left" => &[
            "border-left-width",
            "border-left-style",
            "border-left-color",
        ],
        "border-radius" => &[
            "border-top-left-radius",
            "border-top-right-radius",
            "border-bottom-right-radius",
            "border-bottom-left-radius",
        ],
        "outline" => &["outline-width", "outline-style", "outline-color"],
        "column-rule" => &[
            "column-rule-width",
            "column-rule-style",
            "column-rule-color",
        ],
        "columns" => &["column-width", "column-count"],
        "gap" => &["row-gap", "column-gap"],
        "text-decoration" => &[
            "text-decoration-line",
            "text-decoration-style",
            "text-decoration-thickness",
            "text-decoration-color",
        ],
        "text-stroke" => &["text-stroke-width", "text-stroke-color"],
        "list-style" => &["list-style-type", "list-style-position", "list-style-image"],
        "flex-flow" => &["flex-direction", "flex-wrap"],
        "flex" => &["flex-grow", "flex-shrink", "flex-basis"],
        "place-items" => &["align-items", "justify-items"],
        "place-self" => &["align-self", "justify-self"],
        "place-content" => &["align-content", "justify-content"],
        "grid-row" => &["grid-row-start", "grid-row-end"],
        "grid-column" => &["grid-column-start", "grid-column-end"],
        "grid-area" => &[
            "grid-row-start",
            "grid-column-start",
            "grid-row-end",
            "grid-column-end",
        ],
        "grid-template" => &[
            "grid-template-rows",
            "grid-template-columns",
            "grid-template-areas",
        ],
        "grid" => &[
            "grid-template-rows",
            "grid-template-columns",
            "grid-template-areas",
            "grid-auto-flow",
            "grid-auto-rows",
            "grid-auto-columns",
        ],
        "font-variant" => &[
            "font-variant-caps",
            "font-variant-ligatures",
            "font-variant-numeric",
            "font-variant-position",
        ],
        "font" => &[
            "font-style",
            "font-variant-caps",
            "font-weight",
            "font-stretch",
            "font-size",
            "line-height",
            "font-family",
            "font-variant-ligatures",
            "font-variant-numeric",
            "font-variant-position",
            "font-kerning",
            "font-feature-settings",
        ],
        "background-position" => &["background-position-x", "background-position-y"],
        "background" => &[
            "background-color",
            "background-image",
            "background-position-x",
            "background-position-y",
            "background-size",
            "background-repeat",
            "background-origin",
            "background-clip",
        ],
        _ => return None,
    })
}

/// Returns the usual name of a property that has a vendor prefix or an older name.
pub(crate) fn canonical_name(name: &str) -> &str {
    let bare = ["-webkit-", "-moz-", "-ms-", "-o-", "-epub-"]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .filter(|bare| is_known(canonical_alias(bare)))
        .unwrap_or(name);
    canonical_alias(bare)
}

fn canonical_alias(name: &str) -> &str {
    match name {
        "word-wrap" => "overflow-wrap",
        "font-width" => "font-stretch",
        "page-break-before" | "column-break-before" => "break-before",
        "page-break-after" | "column-break-after" => "break-after",
        "page-break-inside" | "column-break-inside" => "break-inside",
        "grid-gap" => "gap",
        "grid-row-gap" => "row-gap",
        "grid-column-gap" => "column-gap",
        "overflow-x" | "overflow-y" => "overflow",
        name => name,
    }
}

pub(crate) fn is_known(name: &str) -> bool {
    name.starts_with("--")
        || is_longhand(name)
        || shorthand(name).is_some()
        || flow_relative(name, WritingMode::Horizontal, Direction::LeftToRight).is_some()
        || IGNORED.contains(&name)
}

/// Longhands with their values.
pub(crate) type Longhands = Vec<(&'static str, Vec<Token>)>;

/// Splits a declaration into longhands of the page's own sides.
///
/// Returns `None` if the property is a longhand already, and an empty list if the value is invalid.
pub(crate) fn expand(
    name: &str,
    tokens: &[Token],
    (mode, direction): (WritingMode, Direction),
    units: &Units,
) -> Option<Longhands> {
    if let Some(names) = flow_relative(name, mode, direction) {
        return Some(expand_flow_relative(names, tokens));
    }
    if matches!(name, "float" | "clear") {
        let is_start = matches!(tokens, [token] if token.is_ident("inline-start"));
        let is_end = matches!(tokens, [token] if token.is_ident("inline-end"));
        if is_start || is_end {
            let side = if is_start == (direction == Direction::LeftToRight) {
                "left"
            } else {
                "right"
            };
            let name = if name == "float" { "float" } else { "clear" };
            return Some(vec![(name, vec![ident(side)])]);
        }
    }
    let names = shorthand(name)?;
    if let [Token::Ident(word)] = tokens
        && wide_keyword(word).is_some()
    {
        return Some(names.iter().map(|name| (*name, tokens.to_vec())).collect());
    }
    let mut values = expand_shorthand(name, names, tokens, units).unwrap_or_default();
    // A value with one invalid part is invalid as a whole.
    let is_valid = values.iter().all(|(name, value)| {
        accepts(name, value, units)
            || matches!(value.as_slice(), [token] if token.is_ident("initial"))
    });
    if !is_valid {
        values.clear();
    }
    Some(values)
}

/// Properties that `name`, which speaks of the flow of text, stands for on the page.
///
/// The first list has the longhands for the start, the second those for the end.
struct FlowRelative {
    starts: Vec<&'static str>,
    ends: Vec<&'static str>,
}

fn flow_relative(name: &str, mode: WritingMode, direction: Direction) -> Option<FlowRelative> {
    let one = |name| {
        Some(FlowRelative {
            starts: vec![name],
            ends: Vec::new(),
        })
    };
    let is_vertical = mode.is_vertical();
    // Index of a side: top, right, bottom, left.
    let block = match mode {
        WritingMode::Horizontal => [0, 2],
        WritingMode::VerticalRl => [1, 3],
        WritingMode::VerticalLr => [3, 1],
    };
    let mut inline = if is_vertical { [0, 2] } else { [3, 1] };
    if direction == Direction::RightToLeft {
        inline.reverse();
    }
    let sized = |across: &'static str, along: &'static str| {
        if is_vertical { along } else { across }
    };
    match name {
        "inline-size" => return one(sized("width", "height")),
        "block-size" => return one(sized("height", "width")),
        "min-inline-size" => return one(sized("min-width", "min-height")),
        "min-block-size" => return one(sized("min-height", "min-width")),
        "max-inline-size" => return one(sized("max-width", "max-height")),
        "max-block-size" => return one(sized("max-height", "max-width")),
        _ => {}
    }
    if let Some(corner) = name
        .strip_prefix("border-")
        .and_then(|rest| rest.strip_suffix("-radius"))
    {
        let (block_side, inline_side) = match corner {
            "start-start" => (block[0], inline[0]),
            "start-end" => (block[0], inline[1]),
            "end-start" => (block[1], inline[0]),
            "end-end" => (block[1], inline[1]),
            _ => return None,
        };
        let has = |side| block_side == side || inline_side == side;
        return one(match (has(0), has(3)) {
            (true, true) => "border-top-left-radius",
            (true, false) => "border-top-right-radius",
            (false, false) => "border-bottom-right-radius",
            (false, true) => "border-bottom-left-radius",
        });
    }
    let (family, rest) = ["margin", "padding", "inset", "border"]
        .iter()
        .find_map(|family| Some((*family, name.strip_prefix(family)?.strip_prefix('-')?)))?;
    let (sides, rest) = if let Some(rest) = rest.strip_prefix("block") {
        (block, rest)
    } else {
        (inline, rest.strip_prefix("inline")?)
    };
    let (start, end, rest) = if let Some(rest) = rest.strip_prefix("-start") {
        (true, false, rest)
    } else if let Some(rest) = rest.strip_prefix("-end") {
        (false, true, rest)
    } else {
        (true, true, rest)
    };
    let names = |side: usize| -> Option<Vec<&'static str>> {
        const SIDES: [[&str; 6]; 4] = [
            [
                "margin-top",
                "padding-top",
                "top",
                "border-top-width",
                "border-top-style",
                "border-top-color",
            ],
            [
                "margin-right",
                "padding-right",
                "right",
                "border-right-width",
                "border-right-style",
                "border-right-color",
            ],
            [
                "margin-bottom",
                "padding-bottom",
                "bottom",
                "border-bottom-width",
                "border-bottom-style",
                "border-bottom-color",
            ],
            [
                "margin-left",
                "padding-left",
                "left",
                "border-left-width",
                "border-left-style",
                "border-left-color",
            ],
        ];
        let range = match (family, rest) {
            ("margin", "") => 0..1,
            ("padding", "") => 1..2,
            ("inset", "") => 2..3,
            ("border", "") => 3..6,
            ("border", "-width") => 3..4,
            ("border", "-style") => 4..5,
            ("border", "-color") => 5..6,
            _ => return None,
        };
        Some(SIDES[side][range].to_vec())
    };
    let (mut starts, mut ends) = (names(sides[0])?, names(sides[1])?);
    if !end {
        ends.clear();
    }
    if !start {
        starts = std::mem::take(&mut ends);
    }
    Some(FlowRelative { starts, ends })
}

fn expand_flow_relative(names: FlowRelative, tokens: &[Token]) -> Longhands {
    let FlowRelative { starts, ends } = names;
    if starts.len() == 3 {
        // `border-block` and the like take one value for both sides.
        let parts = split_spaces(tokens);
        let is_wide = matches!(tokens, [Token::Ident(word)] if wide_keyword(word).is_some());
        let set = |names: Vec<&'static str>| -> Longhands {
            if is_wide {
                names
                    .into_iter()
                    .map(|name| (name, tokens.to_vec()))
                    .collect()
            } else {
                any_order(&names, &parts, &SAMPLE_UNITS).unwrap_or_default()
            }
        };
        let mut values = set(starts);
        values.extend(set(ends));
        return values;
    }
    let parts = split_spaces(tokens);
    // Sizes and corners take their value as it is.
    let (first, second) = match parts.as_slice() {
        [first, second] if !ends.is_empty() => (*first, *second),
        _ => (tokens, tokens),
    };
    let first = starts.into_iter().map(|name| (name, first.to_vec()));
    let second = ends.into_iter().map(|name| (name, second.to_vec()));
    first.chain(second).collect()
}

/// Units for testing whether a value is valid, which does not depend on their size.
const SAMPLE_UNITS: Units = Units {
    font_size: 10.0,
    root_font_size: 10.0,
    line_height: 12.0,
    viewport: (100.0, 100.0),
};

fn ident(word: &str) -> Token {
    Token::Ident(word.into())
}

fn initial() -> Vec<Token> {
    vec![ident("initial")]
}

/// Gives each part to the first property that accepts it; the others get their initial values.
fn any_order(names: &[&'static str], parts: &[&[Token]], units: &Units) -> Option<Longhands> {
    let mut values: Vec<Option<Vec<Token>>> = vec![None; names.len()];
    for part in parts {
        let slot = names
            .iter()
            .zip(&values)
            .position(|(name, value)| value.is_none() && accepts(name, part, units))?;
        values[slot] = Some(part.to_vec());
    }
    let filled = values
        .into_iter()
        .map(|value| value.unwrap_or_else(initial));
    Some(names.iter().copied().zip(filled).collect())
}

fn split_slashes(tokens: &[Token]) -> Vec<&[Token]> {
    split_at_top(tokens, |token| *token == Token::Delim('/'))
}

fn expand_shorthand(
    name: &str,
    names: &'static [&'static str],
    tokens: &[Token],
    units: &Units,
) -> Option<Longhands> {
    let parts = split_spaces(tokens);
    let pick = |values: [&[Token]; 4]| -> Longhands {
        names
            .iter()
            .zip(values)
            .map(|(name, value)| (*name, value.to_vec()))
            .collect()
    };
    match name {
        "margin" | "padding" | "inset" | "border-width" | "border-style" | "border-color" => {
            four(&parts).map(pick)
        }
        "border" => {
            let sides = any_order(
                &["border-top-width", "border-top-style", "border-top-color"],
                &parts,
                units,
            )?;
            let values = sides.into_iter().flat_map(|(_, value)| vec![value; 4]);
            Some(names.iter().copied().zip(values).collect())
        }
        "border-radius" => {
            let halves = split_slashes(tokens);
            if halves.len() > 2 {
                return None;
            }
            let across = four(&split_spaces(halves.first()?))?;
            let down = match halves.get(1) {
                Some(down) => four(&split_spaces(down))?,
                None => across,
            };
            let corners = across.iter().zip(down).map(|(across, down)| {
                let mut corner = across.to_vec();
                corner.push(Token::Whitespace);
                corner.extend_from_slice(down);
                corner
            });
            Some(names.iter().copied().zip(corners).collect())
        }
        "gap" | "place-items" | "place-self" | "place-content" => match parts.as_slice() {
            [both] => Some(names.iter().map(|name| (*name, both.to_vec())).collect()),
            _ => {
                // `first baseline` and the like are two words.
                let middle = parts.len().div_ceil(2);
                let join = |parts: &[&[Token]]| parts.join(&Token::Whitespace);
                Some(vec![
                    (names[0], join(parts.get(..middle)?)),
                    (names[1], join(parts.get(middle..)?)),
                ])
            }
        },
        "text-decoration" => {
            // Several lines may be given, as in `underline overline`.
            let (lines, others): (Vec<&[Token]>, Vec<&[Token]>) = parts
                .iter()
                .copied()
                .partition(|part| accepts("text-decoration-line", part, units));
            let mut values = any_order(&names[1..], &others, units)?;
            let line = if lines.is_empty() {
                initial()
            } else {
                lines.join(&Token::Whitespace)
            };
            values.push((names[0], line));
            Some(values)
        }
        "grid-row" | "grid-column" => {
            let halves = split_slashes(tokens);
            let end = halves
                .get(1)
                .map_or_else(|| line_after(halves[0]), |end| end.to_vec());
            Some(vec![(names[0], halves[0].to_vec()), (names[1], end)])
        }
        "grid-area" => {
            let lines = split_slashes(tokens);
            let mut values: Vec<Vec<Token>> = lines.iter().map(|line| line.to_vec()).collect();
            // A missing line copies the one across from it: row start, column start, row end,
            // column end.
            while values.len() < 4 {
                let from = usize::from(values.len() == 3);
                values.push(line_after(&values[from]));
            }
            Some(names.iter().copied().zip(values).collect())
        }
        "flex" => expand_flex(&parts, units),
        "grid-template" => expand_grid_template(tokens),
        "grid" => {
            let mut values = expand_grid(tokens)?;
            for name in names {
                if !values.iter().any(|(set, _)| set == name) {
                    values.push((*name, initial()));
                }
            }
            Some(values)
        }
        "font" => expand_font(&parts, units),
        "background-position" => {
            let (mut across, mut down) = (Vec::new(), Vec::new());
            for layer in split_commas(tokens) {
                let (x, y) = position_parts(layer, units)?;
                push_layer(&mut across, x);
                push_layer(&mut down, y);
            }
            Some(vec![(names[0], across), (names[1], down)])
        }
        "background" => expand_background(tokens, units),
        "font-variant" => {
            if matches!(parts.as_slice(), [[token]] if token.is_ident("normal")) {
                return Some(names.iter().map(|name| (*name, initial())).collect());
            }
            // The numeric and ligature lists take several words.
            let mut values = Vec::new();
            for name in names {
                let own: Vec<&[Token]> = parts
                    .iter()
                    .copied()
                    .filter(|part| accepts(name, part, units))
                    .collect();
                let value = if own.is_empty() {
                    initial()
                } else {
                    own.join(&Token::Whitespace)
                };
                values.push((*name, value));
            }
            Some(values)
        }
        _ => any_order(names, &parts, units),
    }
}

/// Fills in the sides that a list of one to four values leaves out.
fn four<'t>(parts: &[&'t [Token]]) -> Option<[&'t [Token]; 4]> {
    Some(match *parts {
        [all] => [all; 4],
        [y, x] => [y, x, y, x],
        [top, x, bottom] => [top, x, bottom, x],
        [top, right, bottom, left] => [top, right, bottom, left],
        _ => return None,
    })
}

/// Returns the end line that goes with a start line: the same name, or `auto`.
fn line_after(start: &[Token]) -> Vec<Token> {
    match start {
        [Token::Ident(word)] if !word.eq_ignore_ascii_case("auto") => start.to_vec(),
        _ => vec![ident("auto")],
    }
}

fn expand_flex(parts: &[&[Token]], units: &Units) -> Option<Longhands> {
    let numbers = |grow: f32, shrink: f32, basis: Vec<Token>| {
        Some(vec![
            ("flex-grow", vec![Token::Number(grow)]),
            ("flex-shrink", vec![Token::Number(shrink)]),
            ("flex-basis", basis),
        ])
    };
    match parts {
        [[token]] if token.is_ident("none") => return numbers(0.0, 0.0, vec![ident("auto")]),
        [[token]] if token.is_ident("auto") => return numbers(1.0, 1.0, vec![ident("auto")]),
        _ => {}
    }
    let mut factors = Vec::new();
    let mut basis = None;
    for part in parts {
        match number(part, units) {
            Some(value) if factors.len() < 2 => factors.push(value),
            _ if basis.is_none() => basis = Some(part.to_vec()),
            _ => return None,
        }
    }
    numbers(
        factors.first().copied().unwrap_or(1.0),
        factors.get(1).copied().unwrap_or(1.0),
        basis.unwrap_or_else(|| vec![Token::Percent(0.0)]),
    )
}

/// Reads `rows / columns`, or lines of area names with row sizes, as in `"a b" 1fr / auto`.
fn expand_grid_template(tokens: &[Token]) -> Option<Longhands> {
    if matches!(tokens, [token] if token.is_ident("none")) {
        return Some(vec![
            ("grid-template-rows", initial()),
            ("grid-template-columns", initial()),
            ("grid-template-areas", initial()),
        ]);
    }
    let halves = split_slashes(tokens);
    let columns = halves.get(1).map_or_else(initial, |half| half.to_vec());
    let rows = halves.first()?;
    if !rows.iter().any(|token| matches!(token, Token::String(_))) {
        return Some(vec![
            ("grid-template-rows", rows.to_vec()),
            ("grid-template-columns", columns),
            ("grid-template-areas", initial()),
        ]);
    }
    let (mut areas, mut sizes) = (Vec::new(), Vec::new());
    let mut needs_size = false;
    for part in split_spaces(rows) {
        if let [Token::String(_)] = part {
            if needs_size {
                push_word(&mut sizes, &[ident("auto")]);
            }
            push_word(&mut areas, part);
            needs_size = true;
        } else {
            needs_size &= matches!(part, [Token::Open('['), ..]);
            push_word(&mut sizes, part);
        }
    }
    if needs_size {
        push_word(&mut sizes, &[ident("auto")]);
    }
    Some(vec![
        ("grid-template-rows", sizes),
        ("grid-template-columns", columns),
        ("grid-template-areas", areas),
    ])
}

fn expand_grid(tokens: &[Token]) -> Option<Longhands> {
    let halves = split_slashes(tokens);
    let flow = |half: &[Token]| -> Option<(bool, Vec<Token>)> {
        let mut is_dense = false;
        let mut has_flow = false;
        let mut sizes = Vec::new();
        for part in split_spaces(half) {
            match part {
                [token] if token.is_ident("auto-flow") => has_flow = true,
                [token] if token.is_ident("dense") => is_dense = true,
                _ => push_word(&mut sizes, part),
            }
        }
        if sizes.is_empty() {
            sizes = initial();
        }
        has_flow.then_some((is_dense, sizes))
    };
    let direction = |word: &str, is_dense: bool| {
        let mut value = vec![ident(word)];
        if is_dense {
            push_word(&mut value, &[ident("dense")]);
        }
        value
    };
    if let [rows, columns] = halves.as_slice() {
        if let Some((is_dense, sizes)) = flow(rows) {
            return Some(vec![
                ("grid-auto-flow", direction("row", is_dense)),
                ("grid-auto-rows", sizes),
                ("grid-template-columns", columns.to_vec()),
            ]);
        }
        if let Some((is_dense, sizes)) = flow(columns) {
            return Some(vec![
                ("grid-auto-flow", direction("column", is_dense)),
                ("grid-auto-columns", sizes),
                ("grid-template-rows", rows.to_vec()),
            ]);
        }
    }
    expand_grid_template(tokens)
}

fn expand_font(parts: &[&[Token]], units: &Units) -> Option<Longhands> {
    const BEFORE_SIZE: [&str; 4] = [
        "font-style",
        "font-variant-caps",
        "font-weight",
        "font-stretch",
    ];
    if let [[Token::Ident(word)]] = parts {
        // Fonts of the user interface.
        return [
            "caption",
            "icon",
            "menu",
            "message-box",
            "small-caption",
            "status-bar",
        ]
        .iter()
        .any(|name| word.eq_ignore_ascii_case(name))
        .then(|| vec![("font-family", vec![ident("sans-serif")])]);
    }
    let mut values: Longhands = Vec::new();
    let mut at = 0;
    for part in parts {
        let is_normal = matches!(part, [token] if token.is_ident("normal"));
        let slot = BEFORE_SIZE
            .iter()
            .find(|name| accepts(name, part, units) && !values.iter().any(|(set, _)| set == *name));
        // Numbers are weights; a size always has a unit.
        match slot {
            _ if is_normal => {}
            Some(name) if !accepts("font-size", part, units) => values.push((*name, part.to_vec())),
            _ => break,
        }
        at += 1;
    }
    // The line height may be written with or without spaces around the slash.
    let rest = parts.get(at..)?.join(&Token::Whitespace);
    let halves = split_slashes(&rest);
    let (size, line_height, family) = match halves.as_slice() {
        [size, after] => {
            let end = match after.first()? {
                Token::Function(_) => matching_close(after, 0) + 1,
                _ => 1,
            };
            (
                size.to_vec(),
                after.get(..end)?.to_vec(),
                trim(&after[end..]).to_vec(),
            )
        }
        [only] => {
            let end = match only.first()? {
                Token::Function(_) => matching_close(only, 0) + 1,
                _ => 1,
            };
            (
                only.get(..end)?.to_vec(),
                initial(),
                trim(&only[end..]).to_vec(),
            )
        }
        _ => return None,
    };
    if family.is_empty() {
        return None;
    }
    values.push(("font-size", size));
    values.push(("line-height", line_height));
    values.push(("font-family", family));
    for name in shorthand("font")? {
        if !values.iter().any(|(set, _)| set == name) {
            values.push((*name, initial()));
        }
    }
    Some(values)
}

fn push_word(value: &mut Vec<Token>, word: &[Token]) {
    if !value.is_empty() {
        value.push(Token::Whitespace);
    }
    value.extend_from_slice(word);
}

fn push_layer(value: &mut Vec<Token>, layer: Vec<Token>) {
    if !value.is_empty() {
        value.push(Token::Comma);
    }
    value.extend(layer);
}

fn expand_background(tokens: &[Token], units: &Units) -> Option<Longhands> {
    let layers = split_commas(tokens);
    let mut color = initial();
    let mut lists: [Vec<Token>; 7] = Default::default();
    let count = layers.len();
    for (index, layer) in layers.into_iter().enumerate() {
        let mut image = None;
        let mut repeat: Vec<Token> = Vec::new();
        let mut boxes: Vec<&[Token]> = Vec::new();
        let mut position: Vec<Token> = Vec::new();
        let mut size: Vec<Token> = Vec::new();
        let halves = split_slashes(layer);
        for (half, tokens) in halves.iter().enumerate() {
            let mut size_words = if half == 0 { 0 } else { 2 };
            for part in split_spaces(tokens) {
                if size_words > 0 && accepts("background-size", part, units) {
                    push_word(&mut size, part);
                    size_words -= 1;
                    continue;
                }
                size_words = 0;
                if accepts("background-image", part, units) {
                    image = Some(part);
                } else if accepts("background-repeat", part, units) {
                    push_word(&mut repeat, part);
                } else if accepts("background-origin", part, units) {
                    boxes.push(part);
                } else if index + 1 == count && accepts("background-color", part, units) {
                    color = part.to_vec();
                } else if matches!(part, [Token::Ident(word)]
                    if matches!(&*word.to_ascii_lowercase(), "scroll" | "fixed" | "local"))
                {
                    // Pages do not scroll.
                } else {
                    push_word(&mut position, part);
                }
            }
        }
        if position.is_empty() {
            position = vec![Token::Percent(0.0), Token::Whitespace, Token::Percent(0.0)];
        }
        let (x, y) = position_parts(&position, units)?;
        let or = |value: Vec<Token>, default: &str| {
            if value.is_empty() {
                vec![ident(default)]
            } else {
                value
            }
        };
        let origin = boxes.first().map_or_else(Vec::new, |part| part.to_vec());
        let clip = boxes.last().map_or_else(Vec::new, |part| part.to_vec());
        let values = [
            image.map_or_else(|| vec![ident("none")], <[Token]>::to_vec),
            x,
            y,
            or(size, "auto"),
            or(repeat, "repeat"),
            or(origin, "padding-box"),
            or(clip, "border-box"),
        ];
        for (list, value) in lists.iter_mut().zip(values) {
            push_layer(list, value);
        }
    }
    let names = shorthand("background")?;
    let mut values = vec![(names[0], color)];
    values.extend(names[1..].iter().copied().zip(lists));
    Some(values)
}

/// Splits a position into the parts for each axis: `right 10px top` gives `right 10px` and `top`.
fn position_parts(tokens: &[Token], units: &Units) -> Option<(Vec<Token>, Vec<Token>)> {
    let parts = split_spaces(tokens);
    let word = |part: &[Token]| match part {
        [Token::Ident(word)] => word.to_ascii_lowercase(),
        _ => String::new(),
    };
    let is_vertical = |part: &[Token]| matches!(word(part).as_str(), "top" | "bottom");
    let is_horizontal = |part: &[Token]| matches!(word(part).as_str(), "left" | "right");
    let center = || vec![ident("center")];
    let result = match parts.as_slice() {
        [one] if is_vertical(one) => (center(), one.to_vec()),
        [one] => (one.to_vec(), center()),
        [a, b] if is_vertical(a) || is_horizontal(b) => (b.to_vec(), a.to_vec()),
        [a, b] => (a.to_vec(), b.to_vec()),
        [_, _, _] | [_, _, _, _] => {
            let (mut x, mut y) = (Vec::new(), Vec::new());
            let mut last_is_vertical = false;
            for part in &parts {
                if is_vertical(part) || is_horizontal(part) {
                    last_is_vertical = is_vertical(part);
                } else if word(part) == "center" {
                    last_is_vertical = !x.is_empty();
                }
                push_word(if last_is_vertical { &mut y } else { &mut x }, part);
            }
            if x.is_empty() {
                x = center();
            }
            if y.is_empty() {
                y = center();
            }
            (x, y)
        }
        _ => return None,
    };
    (axis_position(&result.0, units).is_some() && axis_position(&result.1, units).is_some())
        .then_some(result)
}

/// Reads a position on one axis, such as `right 10px`.
fn axis_position(tokens: &[Token], units: &Units) -> Option<Length> {
    let parts = split_spaces(tokens);
    let (part, offset) = match parts.as_slice() {
        [part] => (*part, None),
        [part, offset] => (*part, Some(length(offset, units)?)),
        _ => return None,
    };
    let [Token::Ident(word)] = part else {
        return if offset.is_none() {
            length(part, units)
        } else {
            None
        };
    };
    match (word.to_ascii_lowercase().as_str(), offset) {
        ("left" | "top", offset) => Some(offset.unwrap_or_default()),
        ("right" | "bottom", offset) => Some(offset.unwrap_or_default().opposite()),
        ("center", None) => Some(Length::fraction(0.5)),
        _ => None,
    }
}

fn position(tokens: &[Token], units: &Units) -> Option<(Length, Length)> {
    // The third part of `transform-origin` is a depth.
    let parts = split_spaces(tokens);
    let tokens = match parts.as_slice() {
        [a, b, z] if points(z, units).is_some() => [*a, *b].join(&Token::Whitespace),
        _ => tokens.to_vec(),
    };
    let (x, y) = position_parts(&tokens, units)?;
    Some((axis_position(&x, units)?, axis_position(&y, units)?))
}

/// Reads a comma-separated list with `item`.
fn list<T>(
    tokens: &[Token],
    units: &Units,
    item: impl Fn(&[Token], &Units) -> Option<T>,
) -> Option<Arc<[T]>> {
    let parts = split_commas(tokens);
    if parts.len() > MAX_LAYERS {
        return None;
    }
    parts.into_iter().map(|part| item(part, units)).collect()
}

fn text_color(tokens: &[Token], units: &Units) -> Option<super::color::Rgba> {
    match parse_color(tokens, units)? {
        CssColor::Fixed(color) => Some(color),
        CssColor::Current => None,
    }
}

fn font_family(tokens: &[Token], _: &Units) -> Option<Arc<[FontFamily]>> {
    split_commas(tokens)
        .into_iter()
        .map(|part| {
            let name = family_name(part)?;
            let is_quoted = matches!(part, [Token::String(_)]);
            Some(match name.to_ascii_lowercase().as_str() {
                "serif" | "ui-serif" | "math" if !is_quoted => FontFamily::Serif,
                "sans-serif" | "system-ui" | "ui-sans-serif" | "ui-rounded" | "cursive"
                | "fantasy"
                    if !is_quoted =>
                {
                    FontFamily::SansSerif
                }
                "monospace" | "ui-monospace" if !is_quoted => FontFamily::Monospace,
                _ => FontFamily::Named(name.into()),
            })
        })
        .collect()
}

/// Reads a font size. The units must be those of the parent, and its root size is `medium`.
fn font_size(tokens: &[Token], units: &Units) -> Option<f32> {
    if let [Token::Ident(word)] = tokens {
        let factor = match word.to_ascii_lowercase().as_str() {
            "xx-small" => 0.6,
            "x-small" => 0.75,
            "small" => 8.0 / 9.0,
            "medium" => 1.0,
            "large" => 1.2,
            "x-large" => 1.5,
            "xx-large" => 2.0,
            "xxx-large" => 3.0,
            "smaller" => return Some(units.font_size / 1.2),
            "larger" => return Some(units.font_size * 1.2),
            _ => return None,
        };
        // Keywords refer to the size the reader chose, which the cascade puts here.
        return Some(factor * units.line_height);
    }
    positive_length(tokens, units).map(|length| length.resolve(units.font_size))
}

/// Reads a font weight. `bolder` and `lighter` are marked by negative values, for the cascade.
fn font_weight(tokens: &[Token], units: &Units) -> Option<f32> {
    if let [Token::Ident(word)] = tokens {
        return match word.to_ascii_lowercase().as_str() {
            "normal" => Some(400.0),
            "bold" => Some(700.0),
            "bolder" => Some(BOLDER),
            "lighter" => Some(LIGHTER),
            _ => None,
        };
    }
    number(tokens, units).filter(|weight| (1.0..=1000.0).contains(weight))
}

/// Stand for the relative font weights until the weight of the parent is known.
pub(crate) const BOLDER: f32 = -1.0;
pub(crate) const LIGHTER: f32 = -2.0;

/// Maps a CSS `font-stretch` keyword to its percentage width (`100.0` is `normal`).
pub(crate) fn font_stretch_keyword(word: &str) -> Option<f32> {
    Some(match word.to_ascii_lowercase().as_str() {
        "ultra-condensed" => 50.0,
        "extra-condensed" => 62.5,
        "condensed" => 75.0,
        "semi-condensed" => 87.5,
        "normal" => 100.0,
        "semi-expanded" => 112.5,
        "expanded" => 125.0,
        "extra-expanded" => 150.0,
        "ultra-expanded" => 200.0,
        _ => return None,
    })
}

fn font_stretch(tokens: &[Token], units: &Units) -> Option<f32> {
    match tokens {
        [Token::Ident(word)] => font_stretch_keyword(word),
        [Token::Percent(pct)] => (*pct >= 0.0).then(|| pct.clamp(0.0, 1000.0)),
        _ => {
            if tokens.iter().any(|tok| matches!(tok, Token::Number(_)))
                && !tokens.iter().any(|tok| matches!(tok, Token::Function(_)))
            {
                return None;
            }
            number_or_percent(tokens, units)
                .filter(|&v| v >= 0.0)
                .map(|v| (v * 100.0).clamp(0.0, 1000.0))
        }
    }
}

fn mupdf_leading(tokens: &[Token], units: &Units) -> Option<Leading> {
    if let [Token::Ident(word)] = tokens {
        match word.to_ascii_lowercase().as_str() {
            "auto" => return Some(Leading::Auto),
            "exact" | "none" | "font" => return Some(Leading::Exact),
            _ => {}
        }
    }
    line_height(tokens, units).map(Leading::Height)
}

fn font_style(tokens: &[Token], units: &Units) -> Option<FontStyle> {
    match split_spaces(tokens).as_slice() {
        [word, slant] if angle(slant, units).is_some() => FontStyle::parse(word, units),
        [word] => FontStyle::parse(word, units),
        _ => None,
    }
}

/// Words that switch font features on or off.
type FeatureWords = [(&'static str, &'static [Feature])];

static LIGATURES: &FeatureWords = &[
    (
        "none",
        &[
            (*b"liga", 0),
            (*b"clig", 0),
            (*b"dlig", 0),
            (*b"hlig", 0),
            (*b"calt", 0),
        ],
    ),
    ("common-ligatures", &[(*b"liga", 1), (*b"clig", 1)]),
    ("no-common-ligatures", &[(*b"liga", 0), (*b"clig", 0)]),
    ("discretionary-ligatures", &[(*b"dlig", 1)]),
    ("no-discretionary-ligatures", &[(*b"dlig", 0)]),
    ("historical-ligatures", &[(*b"hlig", 1)]),
    ("no-historical-ligatures", &[(*b"hlig", 0)]),
    ("contextual", &[(*b"calt", 1)]),
    ("no-contextual", &[(*b"calt", 0)]),
];

static NUMERIC: &FeatureWords = &[
    ("lining-nums", &[(*b"lnum", 1)]),
    ("oldstyle-nums", &[(*b"onum", 1)]),
    ("proportional-nums", &[(*b"pnum", 1)]),
    ("tabular-nums", &[(*b"tnum", 1)]),
    ("diagonal-fractions", &[(*b"frac", 1)]),
    ("stacked-fractions", &[(*b"afrc", 1)]),
    ("ordinal", &[(*b"ordn", 1)]),
    ("slashed-zero", &[(*b"zero", 1)]),
];

static POSITIONS: &FeatureWords = &[("sub", &[(*b"subs", 1)]), ("super", &[(*b"sups", 1)])];

static KERNING: &FeatureWords = &[("auto", &[]), ("none", &[(*b"kern", 0)])];

fn feature_words(tokens: &[Token], known: &FeatureWords) -> Option<Arc<[Feature]>> {
    let mut all = Vec::new();
    for part in split_spaces(tokens) {
        let [Token::Ident(word)] = part else {
            return None;
        };
        if !word.eq_ignore_ascii_case("normal") {
            let (_, features) = known
                .iter()
                .find(|(name, _)| word.eq_ignore_ascii_case(name))?;
            all.extend_from_slice(features);
        }
    }
    Some(all.into())
}

fn font_ligatures(tokens: &[Token], _: &Units) -> Option<Arc<[Feature]>> {
    feature_words(tokens, LIGATURES)
}

fn font_numeric(tokens: &[Token], _: &Units) -> Option<Arc<[Feature]>> {
    feature_words(tokens, NUMERIC)
}

fn font_position(tokens: &[Token], _: &Units) -> Option<Arc<[Feature]>> {
    feature_words(tokens, POSITIONS)
}

fn font_kerning(tokens: &[Token], _: &Units) -> Option<Arc<[Feature]>> {
    feature_words(tokens, KERNING)
}

fn font_features(tokens: &[Token], units: &Units) -> Option<Arc<[Feature]>> {
    if matches!(tokens, [token] if token.is_ident("normal")) {
        return Some(Arc::default());
    }
    list(tokens, units, |part, units| {
        let parts = split_spaces(part);
        let (&[Token::String(tag)], value) = parts.split_first()? else {
            return None;
        };
        let tag: [u8; 4] = tag.as_bytes().try_into().ok()?;
        let value = match value {
            [] => 1,
            [[token]] if token.is_ident("on") => 1,
            [[token]] if token.is_ident("off") => 0,
            [value] => u32::try_from(integer(value, units)?).ok()?,
            _ => return None,
        };
        Some((tag, value))
    })
}

fn line_height(tokens: &[Token], units: &Units) -> Option<LineHeight> {
    if matches!(tokens, [token] if token.is_ident("normal")) {
        return Some(LineHeight::Normal);
    }
    if let Some(factor) = number(tokens, units) {
        return (factor >= 0.0).then_some(LineHeight::Factor(factor));
    }
    positive_length(tokens, units).map(|length| LineHeight::Points(length.resolve(units.font_size)))
}

fn spacing(tokens: &[Token], units: &Units) -> Option<f32> {
    if matches!(tokens, [token] if token.is_ident("normal")) {
        return Some(0.0);
    }
    length(tokens, units).map(|length| length.resolve(units.font_size))
}

fn text_indent(tokens: &[Token], units: &Units) -> Option<TextIndent> {
    let mut indent = TextIndent::default();
    let mut has_length = false;
    for part in split_spaces(tokens) {
        match part {
            [token] if token.is_ident("hanging") => indent.is_hanging = true,
            [token] if token.is_ident("each-line") => indent.is_each_line = true,
            _ => {
                indent.length = length(part, units)?;
                has_length = true;
            }
        }
    }
    has_length.then_some(indent)
}

fn auto_or_points(tokens: &[Token], units: &Units) -> Option<Option<f32>> {
    if matches!(tokens, [token] if token.is_ident("auto") || token.is_ident("from-font")) {
        return Some(None);
    }
    length(tokens, units).map(|length| Some(length.resolve(units.font_size)))
}

fn tab_size(tokens: &[Token], units: &Units) -> Option<TabSize> {
    match number(tokens, units) {
        Some(spaces) => (spaces >= 0.0).then_some(TabSize::Spaces(spaces)),
        None => positive_points(tokens, units).map(TabSize::Points),
    }
}

fn hyphen_text(tokens: &[Token], _: &Units) -> Option<Option<Arc<str>>> {
    match tokens {
        [Token::String(text)] => Some(Some(Arc::from(&**text))),
        [token] if token.is_ident("auto") => Some(None),
        _ => None,
    }
}

fn hyphen_limits(tokens: &[Token], units: &Units) -> Option<[u8; 3]> {
    let defaults = Style::initial().hyphen_limits;
    let parts = split_spaces(tokens);
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut limits = defaults;
    for (index, part) in parts.iter().enumerate() {
        if !matches!(part, [token] if token.is_ident("auto")) {
            limits[index] = u8::try_from(integer(part, units)?.clamp(0, 100)).ok()?;
        }
    }
    if parts.len() == 2 {
        limits[2] = limits[1];
    }
    Some(limits)
}

fn list_style(tokens: &[Token], _: &Units) -> Option<ListStyle> {
    match tokens {
        [Token::String(text)] => Some(ListStyle::Text(Arc::from(&**text))),
        [token] if token.is_ident("none") => Some(ListStyle::None),
        [Token::Ident(name)] => CounterStyle::from_name(name).map(ListStyle::Counter),
        _ => None,
    }
}

fn quotes(tokens: &[Token], _: &Units) -> Option<Quotes> {
    match tokens {
        [token] if token.is_ident("none") => return Some(Quotes::None),
        [token] if token.is_ident("auto") => return Some(Quotes::Auto),
        _ => {}
    }
    let texts: Vec<Arc<str>> = split_spaces(tokens)
        .into_iter()
        .map(|part| match part {
            [Token::String(text)] => Some(Arc::from(&**text)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    if texts.is_empty() || texts.len() % 2 != 0 {
        return None;
    }
    Some(Quotes::Pairs(
        texts
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[open, close]| (Arc::clone(open), Arc::clone(close)))
            .collect(),
    ))
}

fn border_spacing(tokens: &[Token], units: &Units) -> Option<(f32, f32)> {
    match split_spaces(tokens).as_slice() {
        [both] => positive_points(both, units).map(|both| (both, both)),
        [x, y] => Some((positive_points(x, units)?, positive_points(y, units)?)),
        _ => None,
    }
}

fn line_count(tokens: &[Token], units: &Units) -> Option<u32> {
    u32::try_from(integer(tokens, units)?)
        .ok()
        .filter(|&count| count > 0)
}

fn page_name(tokens: &[Token], _: &Units) -> Option<Arc<str>> {
    match tokens {
        [token] if token.is_ident("auto") => Some(Arc::from("")),
        [Token::Ident(name)] => Some(Arc::from(&**name)),
        _ => None,
    }
}

/// Reads `display`, also in the form with two keywords.
fn display(tokens: &[Token], units: &Units) -> Option<Display> {
    if let Some(display) = Display::parse(tokens, units) {
        return Some(display);
    }
    let mut words = Vec::new();
    for part in split_spaces(tokens) {
        let [Token::Ident(word)] = part else {
            return None;
        };
        words.push(word.to_ascii_lowercase());
    }
    let has = |word: &str| words.iter().any(|own| own == word);
    let is_inline = has("inline");
    let inside = |inline, block| if is_inline { inline } else { block };
    Some(match () {
        () if words.len() < 2 => return None,
        () if has("list-item") => Display::ListItem,
        () if has("flow-root") => inside(Display::InlineBlock, Display::FlowRoot),
        () if has("flex") => inside(Display::InlineFlex, Display::Flex),
        () if has("grid") => inside(Display::InlineGrid, Display::Grid),
        () if has("table") => inside(Display::InlineTable, Display::Table),
        () if has("ruby") => Display::Ruby,
        () if has("flow") => inside(Display::Inline, Display::Block),
        () => return None,
    })
}

fn auto_or_length(tokens: &[Token], units: &Units) -> Option<Option<Length>> {
    if matches!(tokens, [token] if token.is_ident("auto")) {
        return Some(None);
    }
    length(tokens, units).map(Some)
}

fn z_index(tokens: &[Token], units: &Units) -> Option<Option<i32>> {
    if matches!(tokens, [token] if token.is_ident("auto")) {
        return Some(None);
    }
    integer(tokens, units).map(Some)
}

fn aspect_ratio(tokens: &[Token], units: &Units) -> Option<Option<f32>> {
    let parts: Vec<&[Token]> = split_spaces(tokens)
        .into_iter()
        .filter(|part| !matches!(part, [token] if token.is_ident("auto")))
        .collect();
    if parts.is_empty() {
        return Some(None);
    }
    let joined = parts.join(&Token::Whitespace);
    let halves = split_slashes(&joined);
    if halves.len() > 2 {
        return None;
    }
    let over = number(halves.first()?, units)?;
    let under = match halves.get(1) {
        Some(under) => number(under, units)?,
        None => 1.0,
    };
    (over > 0.0 && under > 0.0).then_some(Some(over / under))
}

fn border_width(tokens: &[Token], units: &Units) -> Option<f32> {
    if let [Token::Ident(word)] = tokens {
        return match word.to_ascii_lowercase().as_str() {
            "thin" => Some(PIXEL),
            "medium" => Some(MEDIUM_BORDER),
            "thick" => Some(5.0 * PIXEL),
            _ => None,
        };
    }
    positive_points(tokens, units)
}

fn corner(tokens: &[Token], units: &Units) -> Option<(Length, Length)> {
    match split_spaces(tokens).as_slice() {
        [both] => positive_length(both, units).map(|both| (both.clone(), both)),
        [x, y] => Some((positive_length(x, units)?, positive_length(y, units)?)),
        _ => None,
    }
}

fn image(tokens: &[Token], units: &Units) -> Option<CssImage> {
    match tokens {
        [token] if token.is_ident("none") => return Some(CssImage::None),
        [Token::Url(address)] => return Some(CssImage::Address(Arc::from(&**address))),
        _ => {}
    }
    let (name, inner) = as_function(tokens)?;
    let name = name
        .trim_start_matches("-webkit-")
        .trim_start_matches("-moz-");
    if name == "image-set" {
        // The first candidate is as good as any other here.
        let first = split_commas(inner).into_iter().next()?;
        let source = *split_spaces(first).first()?;
        return match source {
            [Token::String(address)] => Some(CssImage::Address(Arc::from(&**address))),
            [Token::Url(address)] => Some(CssImage::Address(Arc::from(&**address))),
            _ => None,
        };
    }
    gradient(name, inner, units).map(|gradient| CssImage::Gradient(Arc::new(gradient)))
}

fn gradient(name: &str, inner: &[Token], units: &Units) -> Option<CssGradient> {
    let is_repeating = name.starts_with("repeating-");
    let kind = name.trim_start_matches("repeating-");
    let mut parts = split_commas(inner);
    let first = *parts.first()?;
    let shape = match kind {
        "linear-gradient" => gradient_line(first, units),
        "radial-gradient" => gradient_circle(first, units),
        "conic-gradient" => conic_start(first, units),
        _ => return None,
    };
    let shape = match shape {
        Some(shape) => {
            parts.remove(0);
            shape
        }
        None => match kind {
            "linear-gradient" => GradientShape::Linear(180.0),
            "radial-gradient" => GradientShape::Radial {
                is_circle: false,
                extent: GradientExtent::FarthestCorner,
                center: (Length::fraction(0.5), Length::fraction(0.5)),
            },
            _ => GradientShape::Conic {
                from: 0.0,
                center: (Length::fraction(0.5), Length::fraction(0.5)),
            },
        },
    };
    if parts.len() > MAX_LAYERS * 4 {
        return None;
    }
    let place = |part: &[Token]| {
        if matches!(shape, GradientShape::Conic { .. })
            && let Some(degrees) = angle(part, units)
        {
            return Some(Length::fraction(degrees / 360.0));
        }
        length(part, units)
    };
    let mut stops: Vec<(CssColor, Option<Length>)> = Vec::new();
    for part in parts {
        let words = split_spaces(part);
        let color = words.iter().find_map(|word| parse_color(word, units));
        let mut places = Vec::new();
        for word in &words {
            if parse_color(word, units).is_none() {
                places.push(place(word)?);
            }
        }
        // A place without a color only moves the middle between two colors, which is left out.
        let Some(color) = color else { continue };
        match places.as_slice() {
            [] => stops.push((color, None)),
            [one] => stops.push((color, Some(one.clone()))),
            [from, to] => {
                stops.push((color, Some(from.clone())));
                stops.push((color, Some(to.clone())));
            }
            _ => return None,
        }
    }
    (!stops.is_empty()).then_some(CssGradient {
        shape,
        is_repeating,
        stops,
    })
}

fn gradient_line(tokens: &[Token], units: &Units) -> Option<GradientShape> {
    if let Some(degrees) = angle(tokens, units) {
        return Some(GradientShape::Linear(degrees));
    }
    let words = split_spaces(tokens);
    let (first, sides) = words.split_first()?;
    if sides.is_empty() || !matches!(first, [token] if token.is_ident("to")) {
        return None;
    }
    let (mut x, mut y) = (0.0, 0.0);
    for side in sides {
        let [Token::Ident(word)] = side else {
            return None;
        };
        match word.to_ascii_lowercase().as_str() {
            "left" => x = -1.0,
            "right" => x = 1.0,
            "top" => y = -1.0,
            "bottom" => y = 1.0,
            _ => return None,
        }
    }
    Some(match (x, y) {
        (0.0, y) => GradientShape::Linear(if y < 0.0 { 0.0 } else { 180.0 }),
        (x, 0.0) => GradientShape::Linear(if x > 0.0 { 90.0 } else { 270.0 }),
        (x, y) => GradientShape::ToCorner(x, y),
    })
}

/// Splits `<shape> at <position>`.
fn shape_and_center<'t>(
    tokens: &'t [Token],
    units: &Units,
) -> Option<(&'t [Token], (Length, Length))> {
    match tokens.iter().position(|token| token.is_ident("at")) {
        Some(at) => Some((
            trim(&tokens[..at]),
            position(trim(&tokens[at + 1..]), units)?,
        )),
        None => Some((tokens, (Length::fraction(0.5), Length::fraction(0.5)))),
    }
}

fn gradient_circle(tokens: &[Token], units: &Units) -> Option<GradientShape> {
    let (shape, center) = shape_and_center(tokens, units)?;
    let mut is_circle = false;
    let mut extent = GradientExtent::FarthestCorner;
    let mut radii = Vec::new();
    for word in split_spaces(shape) {
        if let Some(radius) = positive_length(word, units) {
            radii.push(radius);
            continue;
        }
        let [Token::Ident(word)] = word else {
            return None;
        };
        match word.to_ascii_lowercase().as_str() {
            "circle" => is_circle = true,
            "ellipse" => {}
            "closest-side" => extent = GradientExtent::ClosestSide,
            "farthest-side" => extent = GradientExtent::FarthestSide,
            "closest-corner" => extent = GradientExtent::ClosestCorner,
            "farthest-corner" => extent = GradientExtent::FarthestCorner,
            _ => return None,
        }
    }
    match radii.as_slice() {
        [] => {}
        [radius] => {
            is_circle = true;
            extent = GradientExtent::Radii(radius.clone(), radius.clone());
        }
        [x, y] => extent = GradientExtent::Radii(x.clone(), y.clone()),
        _ => return None,
    }
    Some(GradientShape::Radial {
        is_circle,
        extent,
        center,
    })
}

fn conic_start(tokens: &[Token], units: &Units) -> Option<GradientShape> {
    let (shape, center) = shape_and_center(tokens, units)?;
    let from = match split_spaces(shape).as_slice() {
        [] => 0.0,
        [[word], degrees] if word.is_ident("from") => angle(degrees, units)?,
        _ => return None,
    };
    Some(GradientShape::Conic { from, center })
}

fn images(tokens: &[Token], units: &Units) -> Option<Arc<[CssImage]>> {
    list(tokens, units, image)
}

fn positions_x(tokens: &[Token], units: &Units) -> Option<Arc<[Length]>> {
    list(tokens, units, |part, units| {
        let is_other_axis = matches!(part.first(), Some(token)
            if token.is_ident("top") || token.is_ident("bottom"));
        if is_other_axis {
            None
        } else {
            axis_position(part, units)
        }
    })
}

fn positions_y(tokens: &[Token], units: &Units) -> Option<Arc<[Length]>> {
    list(tokens, units, |part, units| {
        let is_other_axis = matches!(part.first(), Some(token)
            if token.is_ident("left") || token.is_ident("right"));
        if is_other_axis {
            None
        } else {
            axis_position(part, units)
        }
    })
}

fn background_sizes(tokens: &[Token], units: &Units) -> Option<Arc<[BackgroundSize]>> {
    list(tokens, units, |part, units| {
        match part {
            [token] if token.is_ident("contain") => return Some(BackgroundSize::Contain),
            [token] if token.is_ident("cover") => return Some(BackgroundSize::Cover),
            _ => {}
        }
        let side = |part: &[Token]| {
            if matches!(part, [token] if token.is_ident("auto")) {
                return Some(None);
            }
            positive_length(part, units).map(Some)
        };
        match split_spaces(part).as_slice() {
            [width] => Some(BackgroundSize::Size(side(width)?, None)),
            [width, height] => Some(BackgroundSize::Size(side(width)?, side(height)?)),
            _ => None,
        }
    })
}

fn background_repeats(tokens: &[Token], units: &Units) -> Option<Arc<[(Repeat, Repeat)]>> {
    list(tokens, units, |part, _| {
        let words = split_spaces(part)
            .into_iter()
            .map(|word| match word {
                [Token::Ident(word)] => Some(word.to_ascii_lowercase()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let one = |word: &str| {
            Some(match word {
                "repeat" => Repeat::Tile,
                "no-repeat" => Repeat::Once,
                "space" => Repeat::Space,
                "round" => Repeat::Round,
                _ => return None,
            })
        };
        match words.as_slice() {
            [word] if word == "repeat-x" => Some((Repeat::Tile, Repeat::Once)),
            [word] if word == "repeat-y" => Some((Repeat::Once, Repeat::Tile)),
            [word] => one(word).map(|both| (both, both)),
            [x, y] => Some((one(x)?, one(y)?)),
            _ => None,
        }
    })
}

fn background_boxes(tokens: &[Token], units: &Units) -> Option<Arc<[BackgroundBox]>> {
    list(tokens, units, BackgroundBox::parse)
}

fn shadows(tokens: &[Token], units: &Units) -> Option<Arc<[Shadow]>> {
    if matches!(tokens, [token] if token.is_ident("none")) {
        return Some(Arc::default());
    }
    list(tokens, units, |part, units| {
        let mut lengths = Vec::new();
        let mut color = CssColor::Current;
        let mut is_inset = false;
        for word in split_spaces(part) {
            if let Some(length) = points(word, units) {
                lengths.push(length);
            } else if matches!(word, [token] if token.is_ident("inset")) {
                is_inset = true;
            } else {
                color = parse_color(word, units)?;
            }
        }
        if !(2..=4).contains(&lengths.len()) {
            return None;
        }
        Some(Shadow {
            offset: (lengths[0], lengths[1]),
            blur: lengths.get(2).copied().unwrap_or(0.0).max(0.0),
            spread: lengths.get(3).copied().unwrap_or(0.0),
            color,
            is_inset,
        })
    })
}

fn opacity(tokens: &[Token], units: &Units) -> Option<f32> {
    number_or_percent(tokens, units).map(|value| value.clamp(0.0, 1.0))
}

fn positive_number(tokens: &[Token], units: &Units) -> Option<f32> {
    number(tokens, units).filter(|&value| value >= 0.0)
}

fn blend_mode(tokens: &[Token], _: &Units) -> Option<BlendMode> {
    let [Token::Ident(word)] = tokens else {
        return None;
    };
    Some(match word.to_ascii_lowercase().as_str() {
        "normal" => BlendMode::Normal,
        "multiply" => BlendMode::Multiply,
        "screen" => BlendMode::Screen,
        "overlay" => BlendMode::Overlay,
        "darken" => BlendMode::Darken,
        "lighten" => BlendMode::Lighten,
        "color-dodge" => BlendMode::ColorDodge,
        "color-burn" => BlendMode::ColorBurn,
        "hard-light" => BlendMode::HardLight,
        "soft-light" => BlendMode::SoftLight,
        "difference" => BlendMode::Difference,
        "exclusion" => BlendMode::Exclusion,
        "hue" => BlendMode::Hue,
        "saturation" => BlendMode::Saturation,
        "color" => BlendMode::Color,
        "luminosity" => BlendMode::Luminosity,
        _ => return None,
    })
}

fn transform(tokens: &[Token], units: &Units) -> Option<Arc<[TransformStep]>> {
    if matches!(tokens, [token] if token.is_ident("none")) {
        return Some(Arc::default());
    }
    let mut steps = Vec::new();
    let mut rest = trim(tokens);
    while !rest.is_empty() {
        let end = (matching_close(rest, 0) + 1).min(rest.len());
        let (name, inner) = as_function(&rest[..end])?;
        rest = trim(&rest[end..]);
        let parts = split_commas(inner);
        let all = |read: fn(&[Token], &Units) -> Option<f32>| {
            parts
                .iter()
                .map(|part| read(part, units))
                .collect::<Option<Vec<f32>>>()
        };
        let first = *parts.first()?;
        steps.push(match name.as_str() {
            "translate" => {
                let y = match parts.get(1) {
                    Some(y) => length(y, units)?,
                    None => Length::ZERO,
                };
                TransformStep::Translate(length(first, units)?, y)
            }
            "translate3d" => {
                TransformStep::Translate(length(first, units)?, length(parts.get(1)?, units)?)
            }
            "translatex" => TransformStep::Translate(length(first, units)?, Length::ZERO),
            "translatey" => TransformStep::Translate(Length::ZERO, length(first, units)?),
            "scale" | "scale3d" => {
                let factors = all(number_or_percent)?;
                let x = factors[0];
                TransformStep::Linear([x, 0.0, 0.0, factors.get(1).copied().unwrap_or(x)])
            }
            "scalex" => TransformStep::Linear([number_or_percent(first, units)?, 0.0, 0.0, 1.0]),
            "scaley" => TransformStep::Linear([1.0, 0.0, 0.0, number_or_percent(first, units)?]),
            "rotate" | "rotatez" => {
                let (sin, cos) = angle(first, units)?.to_radians().sin_cos();
                TransformStep::Linear([cos, sin, -sin, cos])
            }
            "skew" => {
                let angles = all(angle)?;
                let tan = |index: usize| angles.get(index).map_or(0.0, |v| v.to_radians().tan());
                TransformStep::Linear([1.0, tan(1), tan(0), 1.0])
            }
            "skewx" => {
                TransformStep::Linear([1.0, 0.0, angle(first, units)?.to_radians().tan(), 1.0])
            }
            "skewy" => {
                TransformStep::Linear([1.0, angle(first, units)?.to_radians().tan(), 0.0, 1.0])
            }
            "matrix" => {
                let [a, b, c, d, e, f] = *all(number)?.as_slice() else {
                    return None;
                };
                TransformStep::Matrix([a, b, c, d, e * PIXEL, f * PIXEL])
            }
            "matrix3d" => {
                // The part that acts within the page.
                let m = all(number)?;
                if m.len() != 16 {
                    return None;
                }
                TransformStep::Matrix([m[0], m[1], m[4], m[5], m[12] * PIXEL, m[13] * PIXEL])
            }
            // These act on the depth only, seen from straight above.
            "translatez" | "scalez" | "perspective" => TransformStep::Linear([1.0, 0.0, 0.0, 1.0]),
            "rotatex" => {
                TransformStep::Linear([1.0, 0.0, 0.0, angle(first, units)?.to_radians().cos()])
            }
            "rotatey" => {
                TransformStep::Linear([angle(first, units)?.to_radians().cos(), 0.0, 0.0, 1.0])
            }
            _ => return None,
        });
    }
    Some(steps.into())
}

/// Reads `overflow`, where two values are for the two axes.
fn overflow(tokens: &[Token], units: &Units) -> Option<Overflow> {
    let values = split_spaces(tokens)
        .into_iter()
        .map(|word| Overflow::parse(word, units))
        .collect::<Option<Vec<_>>>()?;
    // A box clips both axes or none here, so showing the content wins.
    values
        .iter()
        .copied()
        .find(|value| *value != Overflow::Hidden)
        .or_else(|| values.first().copied())
}

fn vertical_align(tokens: &[Token], units: &Units) -> Option<VerticalAlign> {
    if let [Token::Ident(word)] = tokens {
        return Some(match word.to_ascii_lowercase().as_str() {
            "baseline" => VerticalAlign::Baseline,
            "sub" => VerticalAlign::Sub,
            "super" => VerticalAlign::Super,
            "text-top" => VerticalAlign::TextTop,
            "text-bottom" => VerticalAlign::TextBottom,
            "middle" => VerticalAlign::Middle,
            "top" => VerticalAlign::Top,
            "bottom" => VerticalAlign::Bottom,
            _ => return None,
        });
    }
    length(tokens, units).map(VerticalAlign::Raise)
}

fn decoration_line(tokens: &[Token], _: &Units) -> Option<DecorationLines> {
    let mut lines = DecorationLines::default();
    for part in split_spaces(tokens) {
        let [Token::Ident(word)] = part else {
            return None;
        };
        match word.to_ascii_lowercase().as_str() {
            "none" | "blink" => {}
            "underline" => lines.underline = true,
            "overline" => lines.overline = true,
            "line-through" => lines.line_through = true,
            _ => return None,
        }
    }
    Some(lines)
}

fn content(tokens: &[Token], units: &Units) -> Option<Content> {
    match tokens {
        [token] if token.is_ident("none") => return Some(Content::None),
        [token] if token.is_ident("normal") => return Some(Content::Normal),
        _ => {}
    }
    // What follows a slash is spoken text for the image before it.
    let shown = *split_slashes(tokens).first()?;
    let mut items = Vec::new();
    let mut rest = shown;
    while let Some(token) = rest.first() {
        let end = if matches!(token, Token::Function(_)) {
            (matching_close(rest, 0) + 1).min(rest.len())
        } else {
            1
        };
        let part = &rest[..end];
        rest = trim(&rest[end..]);
        items.push(match part {
            [Token::String(text)] => ContentItem::Text(Arc::from(&**text)),
            [Token::Ident(word)] => match word.to_ascii_lowercase().as_str() {
                "open-quote" => ContentItem::OpenQuote,
                "close-quote" => ContentItem::CloseQuote,
                "no-open-quote" => ContentItem::NoOpenQuote,
                "no-close-quote" => ContentItem::NoCloseQuote,
                _ => return None,
            },
            _ => match as_function(part) {
                Some((name, inner)) if matches!(&*name, "attr" | "counter" | "counters") => {
                    generated(&name, inner)?
                }
                _ => match image(part, units)? {
                    CssImage::None => return None,
                    image => ContentItem::Image(image),
                },
            },
        });
    }
    (!items.is_empty()).then(|| Content::Items(items.into()))
}

fn generated(name: &str, inner: &[Token]) -> Option<ContentItem> {
    let parts = split_commas(inner);
    let word = |index: usize| match parts.get(index).copied() {
        Some([Token::Ident(word)]) => Some(Arc::from(&**word)),
        _ => None,
    };
    let style = |index: usize| match parts.get(index) {
        Some([Token::Ident(word)]) => CounterStyle::from_name(word),
        Some(_) => None,
        None => Some(CounterStyle::Decimal),
    };
    let first: Arc<str> = word(0)?;
    Some(match name {
        "attr" => ContentItem::Attribute(first),
        "counter" => ContentItem::Counter(first, style(1)?),
        _ => {
            let Some([Token::String(separator)]) = parts.get(1).copied() else {
                return None;
            };
            ContentItem::Counters(first, Arc::from(&**separator), style(2)?)
        }
    })
}

type Counters = Arc<[(Arc<str>, i32)]>;

fn counters(tokens: &[Token], units: &Units, default: i32) -> Option<Counters> {
    if matches!(tokens, [token] if token.is_ident("none")) {
        return Some(Arc::default());
    }
    let mut counters: Vec<(Arc<str>, i32)> = Vec::new();
    for part in split_spaces(tokens) {
        match part {
            [Token::Ident(name)] => counters.push((Arc::from(&**name), default)),
            _ => counters.last_mut()?.1 = integer(part, units)?,
        }
    }
    Some(counters.into())
}

fn counters_from_0(tokens: &[Token], units: &Units) -> Option<Counters> {
    counters(tokens, units, 0)
}

fn counters_from_1(tokens: &[Token], units: &Units) -> Option<Counters> {
    counters(tokens, units, 1)
}

fn column_count(tokens: &[Token], units: &Units) -> Option<Option<u16>> {
    if matches!(tokens, [token] if token.is_ident("auto")) {
        return Some(None);
    }
    let count = integer(tokens, units).filter(|&count| count > 0)?;
    u16::try_from(count.min(100)).ok().map(Some)
}

fn column_width(tokens: &[Token], units: &Units) -> Option<Option<f32>> {
    if matches!(tokens, [token] if token.is_ident("auto")) {
        return Some(None);
    }
    positive_points(tokens, units).map(Some)
}

fn gap(tokens: &[Token], units: &Units) -> Option<Option<Length>> {
    if matches!(tokens, [token] if token.is_ident("normal")) {
        return Some(None);
    }
    positive_length(tokens, units).map(Some)
}

fn flex_basis(tokens: &[Token], units: &Units) -> Option<Option<Size>> {
    if matches!(tokens, [token] if token.is_ident("content")) {
        return Some(None);
    }
    size(tokens, units).map(Some)
}

fn alignment(tokens: &[Token], units: &Units) -> Option<Alignment> {
    let parts = split_spaces(tokens);
    // `safe`, `unsafe`, `first`, `last`, and `legacy` only refine the word after them.
    let last = parts.last()?;
    let refined = parts[..parts.len() - 1].iter().all(|word| {
        ["safe", "unsafe", "first", "last", "legacy"]
            .iter()
            .any(|known| matches!(word, [token] if token.is_ident(known)))
    });
    if !refined {
        return None;
    }
    Alignment::parse(last, units)
}

fn track_size(tokens: &[Token], units: &Units) -> Option<TrackSize> {
    match tokens {
        [Token::Dimension(value, unit)] if &**unit == "fr" => {
            return (*value >= 0.0).then_some(TrackSize::Fraction(*value));
        }
        [Token::Ident(word)] => {
            return Some(match word.to_ascii_lowercase().as_str() {
                "auto" => TrackSize::Auto,
                "min-content" => TrackSize::MinContent,
                "max-content" => TrackSize::MaxContent,
                _ => return None,
            });
        }
        _ => {}
    }
    if let Some((name, inner)) = as_function(tokens)
        && name == "fit-content"
    {
        return positive_length(inner, units).map(TrackSize::FitContent);
    }
    positive_length(tokens, units).map(TrackSize::Length)
}

fn tracks(tokens: &[Token], units: &Units) -> Option<Arc<[GridTrack]>> {
    if matches!(tokens, [token] if token.is_ident("none")) {
        return Some(Arc::default());
    }
    track_list(tokens, units, true).map(Arc::from)
}

fn track_list(tokens: &[Token], units: &Units, may_repeat: bool) -> Option<Vec<GridTrack>> {
    let mut tracks = Vec::new();
    let limit = usize::try_from(MAX_TRACKS).unwrap_or(0);
    for part in split_spaces(tokens).into_iter().take(limit) {
        if let [Token::Open('['), names @ .., Token::Close(']')] = part {
            let names = names.iter().filter_map(|token| match token {
                Token::Ident(name) => Some(Arc::from(&**name)),
                _ => None,
            });
            tracks.push(GridTrack::Names(names.collect()));
            continue;
        }
        match as_function(part) {
            Some((name, inner)) if name == "repeat" && may_repeat => {
                let comma = inner.iter().position(|token| *token == Token::Comma)?;
                let count = match trim(&inner[..comma]) {
                    [token] if token.is_ident("auto-fill") => GridRepeat::AutoFill,
                    [token] if token.is_ident("auto-fit") => GridRepeat::AutoFit,
                    count => {
                        let count = integer(count, units)?.clamp(1, MAX_TRACKS);
                        GridRepeat::Count(u16::try_from(count).ok()?)
                    }
                };
                let list = track_list(trim(&inner[comma + 1..]), units, false)?;
                tracks.push(GridTrack::Repeat(count, list));
            }
            Some((name, inner)) if name == "minmax" => {
                let &[least, most] = split_commas(inner).as_slice() else {
                    return None;
                };
                tracks.push(GridTrack::MinMax(
                    track_size(least, units)?,
                    track_size(most, units)?,
                ));
            }
            _ => {
                let size = track_size(part, units)?;
                let least = match &size {
                    TrackSize::Fraction(_) | TrackSize::FitContent(_) => TrackSize::Auto,
                    size => size.clone(),
                };
                tracks.push(GridTrack::MinMax(least, size));
            }
        }
    }
    (!tracks.is_empty()).then_some(tracks)
}

fn grid_flow(tokens: &[Token], _: &Units) -> Option<GridFlow> {
    let mut flow = GridFlow::default();
    for part in split_spaces(tokens) {
        match part {
            [token] if token.is_ident("row") => {}
            [token] if token.is_ident("column") => flow.by_column = true,
            [token] if token.is_ident("dense") => flow.is_dense = true,
            _ => return None,
        }
    }
    Some(flow)
}

fn grid_areas(tokens: &[Token], _: &Units) -> Option<Arc<[Vec<Arc<str>>]>> {
    if matches!(tokens, [token] if token.is_ident("none")) {
        return Some(Arc::default());
    }
    let limit = usize::try_from(MAX_TRACKS).unwrap_or(0);
    let rows: Vec<Vec<Arc<str>>> = split_spaces(tokens)
        .into_iter()
        .map(|part| match part {
            [Token::String(row)] => Some(row.split_whitespace().map(Arc::from).collect()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let width = rows.first()?.len();
    let is_even = rows.iter().all(|row| row.len() == width);
    (is_even && width > 0 && width <= limit && rows.len() <= limit).then(|| rows.into())
}

fn grid_line(tokens: &[Token], units: &Units) -> Option<GridLine> {
    let mut is_span = false;
    let mut count: Option<i16> = None;
    let mut name: Option<Arc<str>> = None;
    for part in split_spaces(tokens) {
        match part {
            [token] if token.is_ident("auto") => return Some(GridLine::Auto),
            [token] if token.is_ident("span") => is_span = true,
            [Token::Ident(word)] => name = Some(Arc::from(&**word)),
            _ => {
                let number = integer(part, units)?.clamp(-MAX_TRACKS, MAX_TRACKS);
                count = i16::try_from(number).ok();
            }
        }
    }
    if count == Some(0) {
        return None;
    }
    let span = u16::try_from(count.unwrap_or(1));
    Some(match (is_span, name, count) {
        (true, None, _) => GridLine::Span(span.ok()?),
        (true, Some(name), _) => GridLine::NamedSpan(name, span.ok()?),
        (false, Some(name), count) => GridLine::Named(name, count.unwrap_or(0)),
        (false, None, Some(count)) => GridLine::Number(count),
        (false, None, None) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::token::tokenize;
    use super::*;

    const FLOW: (WritingMode, Direction) = (WritingMode::Horizontal, Direction::LeftToRight);

    /// Applies declarations to the initial style.
    fn styled(declarations: &[(&str, &str)], flow: (WritingMode, Direction)) -> Style {
        let mut style = Style::clone(Style::initial());
        let sources = Sources {
            parent: Style::initial(),
            units: &SAMPLE_UNITS,
        };
        for (name, value) in declarations {
            let tokens = tokenize(value);
            match expand(name, &tokens, flow, &SAMPLE_UNITS) {
                Some(longhands) => {
                    for (name, value) in longhands {
                        apply(name, &value, &mut style, &sources);
                    }
                }
                None => apply(name, &tokens, &mut style, &sources),
            }
        }
        style
    }

    #[test]
    fn every_shorthand_leads_to_longhands() {
        for name in [
            "margin",
            "border",
            "border-radius",
            "outline",
            "column-rule",
            "columns",
            "gap",
            "text-decoration",
            "text-stroke",
            "list-style",
            "flex-flow",
            "flex",
            "place-items",
            "grid-row",
            "grid-area",
            "grid-template",
            "grid",
            "font-variant",
            "font",
            "background",
        ] {
            for longhand in shorthand(name).unwrap_or_default() {
                assert!(is_longhand(longhand), "{longhand}");
            }
        }
    }

    #[test]
    fn sides_and_borders() {
        let style = styled(
            &[
                ("margin", "1pt auto 3pt"),
                ("border", "dashed 2pt red"),
                ("padding", "1pt nope"),
            ],
            FLOW,
        );
        assert_eq!(style.margin.top, Some(Length::points(1.0)));
        assert_eq!(style.margin.left, None);
        assert_eq!(style.margin.bottom, Some(Length::points(3.0)));
        assert_eq!(style.border_style.left, BorderStyle::Dashed);
        assert_eq!(style.border_width.right, 2.0);
        assert_eq!(style.padding, Sides::default());
    }

    #[test]
    fn fonts_and_backgrounds() {
        let style = styled(
            &[
                ("font", "italic bold 14pt/1.5 'My Font', serif"),
                ("background", "url(a.png) no-repeat right 10% / cover, #fff"),
            ],
            FLOW,
        );
        assert_eq!(style.font_size, 14.0);
        assert_eq!(style.font_weight, 700.0);
        assert_eq!(style.line_height, LineHeight::Factor(1.5));
        assert_eq!(
            &*style.font_family,
            [FontFamily::Named("My Font".into()), FontFamily::Serif]
        );
        assert_eq!(style.background_image.len(), 2);
        assert_eq!(style.background_size[0], BackgroundSize::Cover);
        assert_eq!(style.background_position_x[0], Length::fraction(1.0));
        assert_eq!(style.background_position_y[0], Length::fraction(0.1));
        assert_ne!(style.background_color, Style::initial().background_color);
    }

    #[test]
    fn flow_relative_sides_follow_the_writing_mode() {
        let declarations = [("margin-inline-start", "1pt"), ("padding-block", "2pt 3pt")];
        let style = styled(
            &declarations,
            (WritingMode::Horizontal, Direction::RightToLeft),
        );
        assert_eq!(style.margin.right, Some(Length::points(1.0)));
        assert_eq!(style.padding.bottom, Length::points(3.0));
        let style = styled(
            &declarations,
            (WritingMode::VerticalRl, Direction::LeftToRight),
        );
        assert_eq!(style.margin.top, Some(Length::points(1.0)));
        assert_eq!(style.padding.right, Length::points(2.0));
        assert_eq!(style.padding.left, Length::points(3.0));
    }

    #[test]
    fn flex_and_grid() {
        let style = styled(
            &[
                ("flex", "2"),
                ("grid-area", "main"),
                (
                    "grid-template-columns",
                    "[a] 1fr repeat(2, minmax(10pt, auto))",
                ),
                ("grid-template-areas", "'a b' 'c c'"),
            ],
            FLOW,
        );
        assert_eq!((style.flex_grow, style.flex_shrink), (2.0, 1.0));
        assert_eq!(style.flex_basis, Some(Size::Length(Length::ZERO)));
        assert_eq!(style.grid_column_end, GridLine::Named("main".into(), 0));
        assert_eq!(style.grid_columns.len(), 3);
        assert_eq!(style.grid_areas.len(), 2);
        let style = styled(&[("grid-area", "1 / 2 / span 2")], FLOW);
        assert_eq!(style.grid_row_start, GridLine::Number(1));
        assert_eq!(style.grid_column_start, GridLine::Number(2));
        assert_eq!(style.grid_row_end, GridLine::Span(2));
        assert_eq!(style.grid_column_end, GridLine::Auto);
    }

    #[test]
    fn content_and_transforms() {
        let style = styled(
            &[
                (
                    "content",
                    "'(' counter(item, upper-roman) attr(title) open-quote",
                ),
                ("transform", "rotate(90deg) translate(1pt, 50%)"),
                ("counter-increment", "a 2 b"),
            ],
            FLOW,
        );
        assert!(matches!(&style.content, Content::Items(items) if items.len() == 4));
        assert_eq!(style.transform.len(), 2);
        assert_eq!(style.counter_increment[0].1, 2);
        assert_eq!(style.counter_increment[1].1, 1);
    }

    #[test]
    fn old_names_are_known() {
        assert_eq!(canonical_name("-webkit-column-break-after"), "break-after");
        assert_eq!(canonical_name("-epub-hyphens"), "hyphens");
        assert_eq!(canonical_name("-webkit-nothing"), "-webkit-nothing");
        assert!(is_known("border-inline-end-width"));
        assert!(!is_known("border-inline-end-height"));
    }

    #[test]
    fn font_calc_slash_and_invalid_values_are_handled() {
        let style = styled(
            &[
                ("font", "calc(24pt / 2) serif"),
                ("aspect-ratio", "16 / 9"),
                ("aspect-ratio", "-1"),
                ("border-radius", "1pt / 2pt / 3pt"),
                ("background-image", "linear-gradient(to, red, blue)"),
            ],
            FLOW,
        );
        assert_eq!(style.font_size, 12.0);
        assert_eq!(style.aspect_ratio, Some(16.0 / 9.0));
        assert_eq!(style.border_radius, Sides::default());
        assert_eq!(&*style.background_image, [CssImage::None]);
    }
}
