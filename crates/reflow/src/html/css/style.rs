//! Computed styles.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use super::color::{CssColor, Rgba};
use super::token::Token;
use super::values::{Length, Size, Units};
use crate::html::counters::CounterStyle;

/// Defines an enum whose values are CSS keywords. The first one is the default.
macro_rules! keywords {
    ($(#[$doc:meta])* $name:ident {
        $first:ident = $($first_word:literal)|+,
        $($variant:ident = $($word:literal)|+,)*
    }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        pub(crate) enum $name {
            #[default]
            $first,
            $($variant,)*
        }

        impl $name {
            pub(crate) fn parse(tokens: &[Token], _: &Units) -> Option<Self> {
                let [Token::Ident(word)] = tokens else {
                    return None;
                };
                match word.to_ascii_lowercase().as_str() {
                    $($first_word)|+ => Some(Self::$first),
                    $($($word)|+ => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

/// Something for each side of a box. In vertical text the sides are those of the text turned
/// upright: `top` is where lines start to pile up, and `left` is where they begin.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Sides<T> {
    pub(crate) top: T,
    pub(crate) right: T,
    pub(crate) bottom: T,
    pub(crate) left: T,
}

impl<T> Sides<T> {
    pub(crate) fn map<U>(&self, mut f: impl FnMut(&T) -> U) -> Sides<U> {
        Sides {
            top: f(&self.top),
            right: f(&self.right),
            bottom: f(&self.bottom),
            left: f(&self.left),
        }
    }
}

impl<T: Default> Sides<T> {
    /// Returns the sides of the page for sides that follow a writing mode.
    pub(crate) fn turned_back(mut self, mode: WritingMode) -> Self {
        match mode {
            WritingMode::Horizontal => {}
            WritingMode::VerticalRl => turn_sides(&mut self, Turn::FromRightToLeft),
            WritingMode::VerticalLr => turn_sides(&mut self, Turn::LeftToRight),
        }
        self
    }
}

impl Sides<f32> {
    pub(crate) fn width(&self) -> f32 {
        self.left + self.right
    }

    pub(crate) fn height(&self) -> f32 {
        self.top + self.bottom
    }

    pub(crate) fn plus(&self, other: &Self) -> Self {
        Self {
            top: self.top + other.top,
            right: self.right + other.right,
            bottom: self.bottom + other.bottom,
            left: self.left + other.left,
        }
    }
}

keywords!(Display {
    Inline = "inline",
    Block = "block",
    None = "none",
    Contents = "contents",
    FlowRoot = "flow-root",
    InlineBlock = "inline-block",
    ListItem = "list-item",
    Flex = "flex" | "-webkit-flex" | "-webkit-box",
    InlineFlex = "inline-flex" | "-webkit-inline-flex",
    Grid = "grid",
    InlineGrid = "inline-grid",
    Table = "table",
    InlineTable = "inline-table",
    TableRowGroup = "table-row-group",
    TableHeaderGroup = "table-header-group",
    TableFooterGroup = "table-footer-group",
    TableRow = "table-row",
    TableCell = "table-cell",
    TableColumn = "table-column",
    TableColumnGroup = "table-column-group",
    TableCaption = "table-caption",
    Ruby = "ruby",
    RubyText = "ruby-text",
    RubyBase = "ruby-base",
});

impl Display {
    /// Returns the value that floats, positioned boxes, and flex items get instead.
    pub(crate) const fn blockified(self) -> Self {
        match self {
            Self::InlineFlex => Self::Flex,
            Self::InlineGrid => Self::Grid,
            Self::InlineTable => Self::Table,
            Self::None
            | Self::Contents
            | Self::Block
            | Self::FlowRoot
            | Self::ListItem
            | Self::Flex
            | Self::Grid
            | Self::Table => self,
            _ => Self::Block,
        }
    }

    pub(crate) const fn is_inline(self) -> bool {
        matches!(
            self,
            Self::Inline
                | Self::InlineBlock
                | Self::InlineFlex
                | Self::InlineGrid
                | Self::InlineTable
                | Self::Ruby
                | Self::RubyText
                | Self::RubyBase
        )
    }
}

keywords!(Position {
    Static = "static",
    Relative = "relative" | "sticky" | "-webkit-sticky",
    Absolute = "absolute",
    Fixed = "fixed",
});

impl Position {
    pub(crate) const fn is_out_of_flow(self) -> bool {
        matches!(self, Self::Absolute | Self::Fixed)
    }
}

keywords!(Float {
    None = "none",
    Left = "left",
    Right = "right",
});

keywords!(Clear {
    None = "none",
    Left = "left",
    Right = "right",
    Both = "both" | "all",
});

keywords!(BoxSizing {
    Content = "content-box",
    Border = "border-box",
});

keywords!(
    /// How content that is too large is shown. Pages cannot scroll, so `Scroll` shows everything.
    Overflow {
        Visible = "visible",
        Scroll = "scroll" | "auto" | "overlay",
        Hidden = "hidden" | "clip",
    }
);

keywords!(Visibility {
    Visible = "visible",
    Hidden = "hidden",
    Collapse = "collapse",
});

keywords!(BorderStyle {
    None = "none",
    Hidden = "hidden",
    Dotted = "dotted",
    Dashed = "dashed",
    Solid = "solid" | "auto",
    Double = "double",
    Groove = "groove",
    Ridge = "ridge",
    Inset = "inset",
    Outset = "outset",
});

impl BorderStyle {
    pub(crate) const fn is_visible(self) -> bool {
        !matches!(self, Self::None | Self::Hidden)
    }
}

keywords!(Direction {
    LeftToRight = "ltr",
    RightToLeft = "rtl",
});

keywords!(WritingMode {
    Horizontal = "horizontal-tb" | "lr" | "lr-tb" | "rl",
    VerticalRl = "vertical-rl" | "tb" | "tb-rl" | "sideways-rl",
    VerticalLr = "vertical-lr" | "tb-lr" | "sideways-lr",
});

impl WritingMode {
    pub(crate) const fn is_vertical(self) -> bool {
        !matches!(self, Self::Horizontal)
    }
}

keywords!(TextOrientation {
    Mixed = "mixed" | "vertical-right",
    Upright = "upright",
    Sideways = "sideways" | "sideways-right",
});

keywords!(UnicodeBidi {
    Normal = "normal",
    Embed = "embed",
    Isolate = "isolate",
    Override = "bidi-override",
    IsolateOverride = "isolate-override",
    Plaintext = "plaintext",
});

keywords!(TextAlign {
    Start = "start",
    End = "end",
    Left = "left",
    Right = "right",
    Center = "center" | "-webkit-center" | "-moz-center" | "-webkit-match-parent",
    Justify = "justify" | "justify-all",
});

keywords!(TextAlignLast {
    Auto = "auto",
    Start = "start",
    End = "end",
    Left = "left",
    Right = "right",
    Center = "center",
    Justify = "justify",
});

keywords!(TextTransform {
    None = "none",
    Uppercase = "uppercase",
    Lowercase = "lowercase",
    Capitalize = "capitalize",
    FullWidth = "full-width",
});

keywords!(WhiteSpace {
    Normal = "normal",
    Nowrap = "nowrap",
    Pre = "pre",
    PreWrap = "pre-wrap" | "break-spaces",
    PreLine = "pre-line",
});

impl WhiteSpace {
    pub(crate) const fn collapses(self) -> bool {
        matches!(self, Self::Normal | Self::Nowrap | Self::PreLine)
    }

    pub(crate) const fn keeps_line_feeds(self) -> bool {
        matches!(self, Self::Pre | Self::PreWrap | Self::PreLine)
    }

    pub(crate) const fn wraps(self) -> bool {
        !matches!(self, Self::Nowrap | Self::Pre)
    }
}

keywords!(WordBreak {
    Normal = "normal",
    BreakAll = "break-all",
    KeepAll = "keep-all",
    BreakWord = "break-word",
});

keywords!(OverflowWrap {
    Normal = "normal",
    BreakWord = "break-word",
    Anywhere = "anywhere",
});

keywords!(Hyphens {
    Manual = "manual",
    None = "none",
    Auto = "auto",
});

keywords!(FontStyle {
    Normal = "normal",
    Italic = "italic" | "oblique",
});

keywords!(FontCaps {
    Normal = "normal",
    Small = "small-caps" | "all-small-caps" | "petite-caps" | "all-petite-caps" | "unicase",
});

keywords!(ListPosition {
    Outside = "outside",
    Inside = "inside",
});

keywords!(CaptionSide {
    Top = "top",
    Bottom = "bottom",
});

keywords!(BorderCollapse {
    Separate = "separate",
    Collapse = "collapse",
});

keywords!(EmptyCells {
    Show = "show",
    Hide = "hide",
});

keywords!(TableLayout {
    Auto = "auto",
    Fixed = "fixed",
});

keywords!(RubyPosition {
    Over = "over" | "alternate",
    Under = "under",
});

keywords!(Break {
    Auto = "auto",
    Avoid = "avoid" | "avoid-page",
    AvoidColumn = "avoid-column",
    Page = "page" | "always" | "all",
    Column = "column",
    Left = "left" | "verso",
    Right = "right" | "recto",
});

impl Break {
    /// Whether it starts a new page.
    pub(crate) const fn is_page(self) -> bool {
        matches!(self, Self::Page | Self::Left | Self::Right)
    }
}

keywords!(BreakInside {
    Auto = "auto",
    Avoid = "avoid" | "avoid-page" | "avoid-column",
});

keywords!(ColumnFill {
    Balance = "balance" | "balance-all",
    Auto = "auto",
});

keywords!(ColumnSpan {
    None = "none",
    All = "all",
});

keywords!(FlexDirection {
    Row = "row",
    RowReverse = "row-reverse",
    Column = "column",
    ColumnReverse = "column-reverse",
});

keywords!(FlexWrap {
    Nowrap = "nowrap",
    Wrap = "wrap",
    WrapReverse = "wrap-reverse",
});

keywords!(ObjectFit {
    Fill = "fill",
    Contain = "contain",
    Cover = "cover",
    None = "none",
    ScaleDown = "scale-down",
});

keywords!(ImageRendering {
    Auto = "auto" | "optimizequality",
    Smooth = "smooth" | "high-quality",
    Pixelated = "pixelated" | "crisp-edges" | "optimizespeed" | "-webkit-optimize-contrast",
});

keywords!(BackgroundBox {
    Border = "border-box",
    Padding = "padding-box",
    Content = "content-box",
    Text = "text" | "-webkit-text",
});

keywords!(DecorationStyle {
    Solid = "solid",
    Double = "double",
    Dotted = "dotted",
    Dashed = "dashed",
    Wavy = "wavy",
});

keywords!(
    /// How boxes are placed in the space of a flex or grid container.
    Alignment {
        Normal = "normal" | "auto",
        Start = "start" | "self-start" | "left",
        End = "end" | "self-end" | "right",
        FlexStart = "flex-start",
        FlexEnd = "flex-end",
        Center = "center",
        Baseline = "baseline",
        Stretch = "stretch",
        SpaceBetween = "space-between",
        SpaceAround = "space-around",
        SpaceEvenly = "space-evenly",
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum FontFamily {
    Named(Arc<str>),
    Serif,
    SansSerif,
    Monospace,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum LineHeight {
    Normal,
    /// A multiple of the font size.
    Factor(f32),
    Points(f32),
}

/// Line leading override from `-mupdf-leading`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) enum Leading {
    /// Standard CSS `line-height` half-leading.
    #[default]
    Auto,
    /// Exact font ascent + descent with zero extra leading (`-mupdf-leading: exact`).
    Exact,
    /// Explicit line height from `-mupdf-leading`.
    Height(LineHeight),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct TextIndent {
    pub(crate) length: Length,
    /// Indents all lines but the first.
    pub(crate) is_hanging: bool,
    /// Also indents lines after a forced break.
    pub(crate) is_each_line: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TabSize {
    /// A multiple of the width of a space.
    Spaces(f32),
    Points(f32),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum VerticalAlign {
    Baseline,
    Sub,
    Super,
    TextTop,
    TextBottom,
    Middle,
    Top,
    Bottom,
    /// Raises the box; percentages refer to the line height.
    Raise(Length),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ListStyle {
    None,
    Counter(CounterStyle),
    Text(Arc<str>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Quotes {
    /// Those of the language.
    Auto,
    None,
    Pairs(Arc<[(Arc<str>, Arc<str>)]>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ContentItem {
    Text(Arc<str>),
    Attribute(Arc<str>),
    Counter(Arc<str>, CounterStyle),
    /// All counters of a name, joined with the text.
    Counters(Arc<str>, Arc<str>, CounterStyle),
    OpenQuote,
    CloseQuote,
    NoOpenQuote,
    NoCloseQuote,
    Image(CssImage),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Content {
    Normal,
    None,
    Items(Arc<[ContentItem]>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Shadow {
    /// Shifts to the right and down, in points.
    pub(crate) offset: (f32, f32),
    pub(crate) blur: f32,
    pub(crate) spread: f32,
    pub(crate) color: CssColor,
    pub(crate) is_inset: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TransformStep {
    Translate(Length, Length),
    /// The first four numbers of a matrix; it has no shift.
    Linear([f32; 4]),
    /// A matrix with its shift in points.
    Matrix([f32; 6]),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum CssImage {
    #[default]
    None,
    Address(Arc<str>),
    Gradient(Arc<CssGradient>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CssGradient {
    pub(crate) shape: GradientShape,
    pub(crate) is_repeating: bool,
    /// Colors with their places, which are turns for conic gradients.
    pub(crate) stops: Vec<(CssColor, Option<Length>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GradientShape {
    /// Clockwise from the top, in degrees.
    Linear(f32),
    /// Toward a corner: -1 or 1 to the right and down.
    ToCorner(f32, f32),
    Radial {
        is_circle: bool,
        extent: GradientExtent,
        center: (Length, Length),
    },
    Conic {
        from: f32,
        center: (Length, Length),
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GradientExtent {
    ClosestSide,
    FarthestSide,
    ClosestCorner,
    FarthestCorner,
    Radii(Length, Length),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BackgroundSize {
    Contain,
    Cover,
    /// `None` stands for `auto`.
    Size(Option<Length>, Option<Length>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repeat {
    Tile,
    Once,
    Space,
    Round,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GridTrack {
    /// Smallest and largest size.
    MinMax(TrackSize, TrackSize),
    Repeat(GridRepeat, Vec<Self>),
    /// The names of the line at this place.
    Names(Vec<Arc<str>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GridRepeat {
    Count(u16),
    AutoFill,
    AutoFit,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TrackSize {
    Auto,
    MinContent,
    MaxContent,
    Length(Length),
    Fraction(f32),
    FitContent(Length),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum GridLine {
    #[default]
    Auto,
    Number(i16),
    Named(Arc<str>, i16),
    Span(u16),
    NamedSpan(Arc<str>, u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct GridFlow {
    pub(crate) by_column: bool,
    pub(crate) is_dense: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct DecorationLines {
    pub(crate) underline: bool,
    pub(crate) overline: bool,
    pub(crate) line_through: bool,
}

/// Lines that an element draws along its text and that of the elements inside it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Decoration {
    pub(crate) lines: DecorationLines,
    pub(crate) style: DecorationStyle,
    pub(crate) color: Rgba,
    /// `None` for the thickness that the font asks for.
    pub(crate) thickness: Option<f32>,
    /// Distance of an underline from the baseline, if it is not left to the font.
    pub(crate) offset: Option<f32>,
    pub(crate) font_size: f32,
}

/// An OpenType feature with its value.
pub(crate) type Feature = ([u8; 4], u32);

/// The computed value of every property of an element.
///
/// Sizes and sides follow the writing mode, as described at [`Sides`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Style {
    // Inherited.
    pub(crate) color: Rgba,
    pub(crate) text_fill_color: CssColor,
    pub(crate) text_stroke_width: f32,
    pub(crate) text_stroke_color: CssColor,
    pub(crate) font_family: Arc<[FontFamily]>,
    pub(crate) font_size: f32,
    pub(crate) font_weight: f32,
    pub(crate) font_stretch: f32,
    pub(crate) font_style: FontStyle,
    pub(crate) font_caps: FontCaps,
    pub(crate) font_features: Arc<[Feature]>,
    pub(crate) font_ligatures: Arc<[Feature]>,
    pub(crate) font_numeric: Arc<[Feature]>,
    pub(crate) font_position: Arc<[Feature]>,
    pub(crate) font_kerning: Arc<[Feature]>,
    pub(crate) language: Option<Arc<str>>,
    pub(crate) line_height: LineHeight,
    pub(crate) leading: Leading,
    pub(crate) letter_spacing: f32,
    pub(crate) word_spacing: f32,
    pub(crate) text_align: TextAlign,
    pub(crate) text_align_last: TextAlignLast,
    pub(crate) text_indent: TextIndent,
    pub(crate) text_transform: TextTransform,
    pub(crate) text_shadow: Arc<[Shadow]>,
    pub(crate) underline_offset: Option<f32>,
    pub(crate) white_space: WhiteSpace,
    pub(crate) tab_size: TabSize,
    pub(crate) word_break: WordBreak,
    pub(crate) overflow_wrap: OverflowWrap,
    pub(crate) hyphens: Hyphens,
    pub(crate) hyphen_text: Option<Arc<str>>,
    /// Fewest letters in a word that is hyphenated, before the hyphen, and after it.
    pub(crate) hyphen_limits: [u8; 3],
    pub(crate) direction: Direction,
    pub(crate) writing_mode: WritingMode,
    pub(crate) text_orientation: TextOrientation,
    pub(crate) visibility: Visibility,
    pub(crate) list_style: ListStyle,
    pub(crate) list_position: ListPosition,
    pub(crate) list_image: CssImage,
    pub(crate) quotes: Quotes,
    pub(crate) caption_side: CaptionSide,
    pub(crate) border_collapse: BorderCollapse,
    pub(crate) border_spacing: (f32, f32),
    pub(crate) empty_cells: EmptyCells,
    pub(crate) orphans: u32,
    pub(crate) widows: u32,
    pub(crate) ruby_position: RubyPosition,
    pub(crate) image_rendering: ImageRendering,
    /// Name of the page this content asks for; empty for any.
    pub(crate) page: Arc<str>,
    // Not inherited.
    pub(crate) display: Display,
    pub(crate) position: Position,
    pub(crate) float: Float,
    pub(crate) clear: Clear,
    /// `None` stands for `auto`, as in the margins.
    pub(crate) inset: Sides<Option<Length>>,
    pub(crate) z_index: Option<i32>,
    pub(crate) width: Size,
    pub(crate) height: Size,
    pub(crate) min_width: Size,
    pub(crate) min_height: Size,
    pub(crate) max_width: Size,
    pub(crate) max_height: Size,
    pub(crate) box_sizing: BoxSizing,
    pub(crate) aspect_ratio: Option<f32>,
    pub(crate) margin: Sides<Option<Length>>,
    pub(crate) padding: Sides<Length>,
    pub(crate) border_style: Sides<BorderStyle>,
    /// Widths as given; those of invisible borders become 0 once the style is complete.
    pub(crate) border_width: Sides<f32>,
    pub(crate) border_color: Sides<CssColor>,
    /// Horizontal and vertical radii, clockwise from the top left corner.
    pub(crate) border_radius: Sides<(Length, Length)>,
    pub(crate) outline_style: BorderStyle,
    pub(crate) outline_width: f32,
    pub(crate) outline_color: CssColor,
    pub(crate) outline_offset: f32,
    pub(crate) background_color: CssColor,
    pub(crate) background_image: Arc<[CssImage]>,
    pub(crate) background_position_x: Arc<[Length]>,
    pub(crate) background_position_y: Arc<[Length]>,
    pub(crate) background_size: Arc<[BackgroundSize]>,
    pub(crate) background_repeat: Arc<[(Repeat, Repeat)]>,
    pub(crate) background_origin: Arc<[BackgroundBox]>,
    pub(crate) background_clip: Arc<[BackgroundBox]>,
    pub(crate) box_shadow: Arc<[Shadow]>,
    pub(crate) opacity: f32,
    pub(crate) blend_mode: rupdf_display::BlendMode,
    pub(crate) transform: Arc<[TransformStep]>,
    pub(crate) transform_origin: (Length, Length),
    pub(crate) overflow: Overflow,
    pub(crate) vertical_align: VerticalAlign,
    pub(crate) unicode_bidi: UnicodeBidi,
    pub(crate) decoration_line: DecorationLines,
    pub(crate) decoration_style: DecorationStyle,
    pub(crate) decoration_color: CssColor,
    pub(crate) decoration_thickness: Option<f32>,
    pub(crate) content: Content,
    pub(crate) counter_reset: Arc<[(Arc<str>, i32)]>,
    pub(crate) counter_increment: Arc<[(Arc<str>, i32)]>,
    pub(crate) counter_set: Arc<[(Arc<str>, i32)]>,
    pub(crate) break_before: Break,
    pub(crate) break_after: Break,
    pub(crate) break_inside: BreakInside,
    pub(crate) column_count: Option<u16>,
    pub(crate) column_width: Option<f32>,
    /// `None` stands for `normal`.
    pub(crate) column_gap: Option<Length>,
    pub(crate) row_gap: Option<Length>,
    pub(crate) column_rule_style: BorderStyle,
    pub(crate) column_rule_width: f32,
    pub(crate) column_rule_color: CssColor,
    pub(crate) column_fill: ColumnFill,
    pub(crate) column_span: ColumnSpan,
    pub(crate) flex_direction: FlexDirection,
    pub(crate) flex_wrap: FlexWrap,
    pub(crate) flex_grow: f32,
    pub(crate) flex_shrink: f32,
    /// `None` stands for `content`.
    pub(crate) flex_basis: Option<Size>,
    pub(crate) order: i32,
    pub(crate) align_items: Alignment,
    pub(crate) align_self: Alignment,
    pub(crate) align_content: Alignment,
    pub(crate) justify_items: Alignment,
    pub(crate) justify_self: Alignment,
    pub(crate) justify_content: Alignment,
    pub(crate) grid_columns: Arc<[GridTrack]>,
    pub(crate) grid_rows: Arc<[GridTrack]>,
    pub(crate) grid_auto_columns: Arc<[GridTrack]>,
    pub(crate) grid_auto_rows: Arc<[GridTrack]>,
    pub(crate) grid_flow: GridFlow,
    /// Names of the cells, row by row.
    pub(crate) grid_areas: Arc<[Vec<Arc<str>>]>,
    pub(crate) grid_row_start: GridLine,
    pub(crate) grid_row_end: GridLine,
    pub(crate) grid_column_start: GridLine,
    pub(crate) grid_column_end: GridLine,
    pub(crate) table_layout: TableLayout,
    pub(crate) object_fit: ObjectFit,
    pub(crate) object_position: (Length, Length),
    // Derived.
    /// All decorations that apply to the text of the element.
    pub(crate) decorations: Arc<[Decoration]>,
    /// Custom properties by name, which are inherited. Their values contain no `var()`.
    pub(crate) custom: Arc<CustomProperties>,
}

/// Values of custom properties such as `--accent`.
pub(crate) type CustomProperties = HashMap<Box<str>, Arc<[Token]>>;

static INITIAL: LazyLock<Arc<Style>> = LazyLock::new(|| Arc::new(Style::initial_values()));

impl Style {
    /// The style of an element about which nothing is said.
    pub(crate) fn initial() -> &'static Arc<Self> {
        &INITIAL
    }

    fn initial_values() -> Self {
        Self {
            color: Rgba::BLACK,
            text_fill_color: CssColor::Current,
            text_stroke_width: 0.0,
            text_stroke_color: CssColor::Current,
            font_family: Arc::from([FontFamily::Serif]),
            font_size: 12.0,
            font_weight: 400.0,
            font_stretch: 100.0,
            font_style: FontStyle::Normal,
            font_caps: FontCaps::Normal,
            font_features: Arc::default(),
            font_ligatures: Arc::default(),
            font_numeric: Arc::default(),
            font_position: Arc::default(),
            font_kerning: Arc::default(),
            language: None,
            line_height: LineHeight::Normal,
            leading: Leading::Auto,
            letter_spacing: 0.0,
            word_spacing: 0.0,
            text_align: TextAlign::Start,
            text_align_last: TextAlignLast::Auto,
            text_indent: TextIndent::default(),
            text_transform: TextTransform::None,
            text_shadow: Arc::default(),
            underline_offset: None,
            white_space: WhiteSpace::Normal,
            tab_size: TabSize::Spaces(8.0),
            word_break: WordBreak::Normal,
            overflow_wrap: OverflowWrap::Normal,
            hyphens: Hyphens::Manual,
            hyphen_text: None,
            hyphen_limits: [5, 2, 2],
            direction: Direction::LeftToRight,
            writing_mode: WritingMode::Horizontal,
            text_orientation: TextOrientation::Mixed,
            visibility: Visibility::Visible,
            list_style: ListStyle::Counter(CounterStyle::Disc),
            list_position: ListPosition::Outside,
            list_image: CssImage::None,
            quotes: Quotes::Auto,
            caption_side: CaptionSide::Top,
            border_collapse: BorderCollapse::Separate,
            border_spacing: (0.0, 0.0),
            empty_cells: EmptyCells::Show,
            orphans: 2,
            widows: 2,
            ruby_position: RubyPosition::Over,
            image_rendering: ImageRendering::Auto,
            page: Arc::from(""),
            display: Display::Inline,
            position: Position::Static,
            float: Float::None,
            clear: Clear::None,
            inset: Sides::default(),
            z_index: None,
            width: Size::Auto,
            height: Size::Auto,
            min_width: Size::Auto,
            min_height: Size::Auto,
            max_width: Size::Auto,
            max_height: Size::Auto,
            box_sizing: BoxSizing::Content,
            aspect_ratio: None,
            margin: Sides {
                top: Some(Length::ZERO),
                right: Some(Length::ZERO),
                bottom: Some(Length::ZERO),
                left: Some(Length::ZERO),
            },
            padding: Sides::default(),
            border_style: Sides::default(),
            border_width: Sides {
                top: MEDIUM_BORDER,
                right: MEDIUM_BORDER,
                bottom: MEDIUM_BORDER,
                left: MEDIUM_BORDER,
            },
            border_color: Sides {
                top: CssColor::Current,
                right: CssColor::Current,
                bottom: CssColor::Current,
                left: CssColor::Current,
            },
            border_radius: Sides::default(),
            outline_style: BorderStyle::None,
            outline_width: MEDIUM_BORDER,
            outline_color: CssColor::Current,
            outline_offset: 0.0,
            background_color: CssColor::Fixed(Rgba::TRANSPARENT),
            background_image: Arc::from([CssImage::None]),
            background_position_x: Arc::from([Length::ZERO]),
            background_position_y: Arc::from([Length::ZERO]),
            background_size: Arc::from([BackgroundSize::Size(None, None)]),
            background_repeat: Arc::from([(Repeat::Tile, Repeat::Tile)]),
            background_origin: Arc::from([BackgroundBox::Padding]),
            background_clip: Arc::from([BackgroundBox::Border]),
            box_shadow: Arc::default(),
            opacity: 1.0,
            blend_mode: rupdf_display::BlendMode::Normal,
            transform: Arc::default(),
            transform_origin: (Length::fraction(0.5), Length::fraction(0.5)),
            overflow: Overflow::Visible,
            vertical_align: VerticalAlign::Baseline,
            unicode_bidi: UnicodeBidi::Normal,
            decoration_line: DecorationLines::default(),
            decoration_style: DecorationStyle::Solid,
            decoration_color: CssColor::Current,
            decoration_thickness: None,
            content: Content::Normal,
            counter_reset: Arc::default(),
            counter_increment: Arc::default(),
            counter_set: Arc::default(),
            break_before: Break::Auto,
            break_after: Break::Auto,
            break_inside: BreakInside::Auto,
            column_count: None,
            column_width: None,
            column_gap: None,
            row_gap: None,
            column_rule_style: BorderStyle::None,
            column_rule_width: MEDIUM_BORDER,
            column_rule_color: CssColor::Current,
            column_fill: ColumnFill::Balance,
            column_span: ColumnSpan::None,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Nowrap,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: Some(Size::Auto),
            order: 0,
            align_items: Alignment::Normal,
            align_self: Alignment::Normal,
            align_content: Alignment::Normal,
            justify_items: Alignment::Normal,
            justify_self: Alignment::Normal,
            justify_content: Alignment::Normal,
            grid_columns: Arc::default(),
            grid_rows: Arc::default(),
            grid_auto_columns: Arc::default(),
            grid_auto_rows: Arc::default(),
            grid_flow: GridFlow::default(),
            grid_areas: Arc::default(),
            grid_row_start: GridLine::Auto,
            grid_row_end: GridLine::Auto,
            grid_column_start: GridLine::Auto,
            grid_column_end: GridLine::Auto,
            table_layout: TableLayout::Auto,
            object_fit: ObjectFit::Fill,
            object_position: (Length::fraction(0.5), Length::fraction(0.5)),
            decorations: Arc::default(),
            custom: Arc::default(),
        }
    }

    /// Creates the style of a box that no element stands for, inside a box with this style.
    pub(crate) fn anonymous(&self, display: Display) -> Arc<Self> {
        let mut style = Self::child_of(self);
        style.display = display;
        style.border_width = Sides::default();
        style.outline_width = 0.0;
        style.column_rule_width = 0.0;
        style.decorations = Arc::clone(&self.decorations);
        Arc::new(style)
    }

    pub(crate) const fn is_right_to_left(&self) -> bool {
        matches!(self.direction, Direction::RightToLeft)
    }

    /// Returns the line height in points for a font with the given natural height per em.
    pub(crate) fn line_height_with(&self, natural: f32) -> f32 {
        let effective = match self.leading {
            Leading::Auto | Leading::Exact => self.line_height,
            Leading::Height(height) => height,
        };
        match effective {
            LineHeight::Normal => natural * self.font_size,
            LineHeight::Factor(factor) => factor * self.font_size,
            LineHeight::Points(points) => points,
        }
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visibility == Visibility::Visible
    }

    pub(crate) fn has_background(&self) -> bool {
        self.background_color.or_current(self.color).alpha > 0.0
            || self
                .background_image
                .iter()
                .any(|image| *image != CssImage::None)
    }

    /// Whether the background only shows through the letters.
    pub(crate) fn clips_background_to_text(&self) -> bool {
        self.background_clip.contains(&BackgroundBox::Text)
    }

    /// Whether the element is painted as a unit, with its positioned descendants inside.
    pub(crate) fn is_stacking_context(&self) -> bool {
        self.opacity < 1.0
            || !self.transform.is_empty()
            || self.blend_mode != rupdf_display::BlendMode::Normal
            || self.position == Position::Fixed
            || (self.position != Position::Static && self.z_index.is_some())
    }

    /// Returns a style of vertical text with the sizes and sides of the page.
    pub(crate) fn turned_back(&self) -> Self {
        let mut style = self.clone();
        match self.writing_mode {
            WritingMode::Horizontal => {}
            WritingMode::VerticalRl => style.turn(Turn::FromRightToLeft),
            WritingMode::VerticalLr => style.turn(Turn::LeftToRight),
        }
        style
    }

    /// Returns the style as it is in text that runs in another direction.
    pub(crate) fn with_writing_mode(&self, mode: WritingMode) -> Self {
        let mut style = self.turned_back();
        style.writing_mode = mode;
        match mode {
            WritingMode::Horizontal => {}
            WritingMode::VerticalRl => style.turn(Turn::ToRightToLeft),
            WritingMode::VerticalLr => style.turn(Turn::LeftToRight),
        }
        style
    }

    /// Turns sizes and sides from those of the page to those of the text, or back.
    pub(crate) fn turn(&mut self, turn: Turn) {
        turn_sides(&mut self.margin, turn);
        turn_sides(&mut self.padding, turn);
        turn_sides(&mut self.inset, turn);
        turn_sides(&mut self.border_style, turn);
        turn_sides(&mut self.border_width, turn);
        turn_sides(&mut self.border_color, turn);
        std::mem::swap(&mut self.width, &mut self.height);
        std::mem::swap(&mut self.min_width, &mut self.min_height);
        std::mem::swap(&mut self.max_width, &mut self.max_height);
        self.aspect_ratio = self.aspect_ratio.map(|ratio| 1.0 / ratio);
        // Corners: `top` holds the top left one, and so on, clockwise.
        let corners = std::mem::take(&mut self.border_radius);
        let Sides {
            top: a,
            right: b,
            bottom: c,
            left: d,
        } = corners;
        let (a, b, c, d) = match turn {
            Turn::ToRightToLeft => (b, c, d, a),
            Turn::FromRightToLeft => (d, a, b, c),
            Turn::LeftToRight => (a, d, c, b),
        };
        let swap = |(x, y)| (y, x);
        self.border_radius = Sides {
            top: swap(a),
            right: swap(b),
            bottom: swap(c),
            left: swap(d),
        };
    }
}

/// How a style changes between the sides of the page and those of vertical text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Turn {
    /// To text whose lines run down and pile up to the left.
    ToRightToLeft,
    /// Back from [`Turn::ToRightToLeft`].
    FromRightToLeft,
    /// To or from text whose lines pile up to the right.
    LeftToRight,
}

fn turn_sides<T: Default>(sides: &mut Sides<T>, turn: Turn) {
    let Sides {
        top,
        right,
        bottom,
        left,
    } = std::mem::take(sides);
    *sides = match turn {
        Turn::ToRightToLeft => Sides {
            top: right,
            right: bottom,
            bottom: left,
            left: top,
        },
        Turn::FromRightToLeft => Sides {
            top: left,
            right: top,
            bottom: right,
            left: bottom,
        },
        Turn::LeftToRight => Sides {
            top: left,
            right: bottom,
            bottom: right,
            left: top,
        },
    };
}

/// Width of `medium` borders: 3 CSS pixels.
pub(crate) const MEDIUM_BORDER: f32 = 2.25;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turning_back_restores_a_style() {
        let mut style = Style::initial_values();
        style.padding = Sides {
            top: Length::points(1.0),
            right: Length::points(2.0),
            bottom: Length::points(3.0),
            left: Length::points(4.0),
        };
        style.border_radius.top = (Length::points(5.0), Length::points(6.0));
        let before = style.clone();
        style.turn(Turn::ToRightToLeft);
        // The right side of the page is where vertical lines start to pile up.
        assert_eq!(style.padding.top, Length::points(2.0));
        assert_eq!(style.padding.left, Length::points(1.0));
        style.turn(Turn::FromRightToLeft);
        assert_eq!(style, before);
        style.turn(Turn::LeftToRight);
        assert_eq!(style.padding.top, Length::points(4.0));
        style.turn(Turn::LeftToRight);
        assert_eq!(style, before);
    }
}
