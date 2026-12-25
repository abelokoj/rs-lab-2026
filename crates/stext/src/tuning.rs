//! Every threshold used to rebuild text.

/// Thresholds for grouping, ordering, and table finding.
///
/// Distances are in em of the text they apply to unless their description says otherwise.
///
/// shortcut: the values are set by judgment, not measured; tune them on documents whose true text
/// is known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    /// Greatest number of characters kept per page; the rest is dropped with a warning.
    pub max_characters: usize,
    /// Greatest number of straight lines, and of boxes, kept per page.
    pub max_rules: usize,

    /// Characters are parallel when the sine of the angle between them is at most this.
    pub direction_sine: f32,
    /// The same character painted again within this distance is one character.
    pub duplicate_distance: f32,
    /// A repeated character within this distance makes bold text; farther away it is a shadow.
    pub fake_bold_distance: f32,

    /// Greatest gap between characters painted one after another that form one run.
    pub run_gap: f32,
    /// Greatest change of baseline inside a run.
    pub run_baseline_shift: f32,
    /// Share of the lower run's height that must overlap for two runs to be on one line.
    pub row_overlap: f32,
    /// Share of a run that may lie on top of the line it continues.
    pub run_overlap: f32,
    /// Widest gap inside a line.
    pub line_gap: f32,
    /// Widest gap inside a line when the gap holds a space character.
    pub line_gap_with_space: f32,
    /// Smallest gap that counts as a space.
    pub space_gap: f32,
    /// Smallest gap that counts as a space between two ideographs.
    pub ideograph_space_gap: f32,
    /// A space character in a gap smaller than this is dropped.
    pub spurious_space_gap: f32,
    /// Gaps a line needs before its letter spacing is measured.
    pub tracking_samples: usize,
    /// Greatest letter spacing that is recognized.
    pub max_tracking: f32,

    /// Superscripts and subscripts are at most this large compared with their line.
    pub script_size: f32,
    /// Height above the baseline from which small text is a superscript.
    pub superscript_rise: f32,
    /// Depth below the baseline from which small text is a subscript.
    pub subscript_drop: f32,
    /// Text this many times larger than its neighbor is not on the same line; it may be a drop cap.
    pub drop_cap_size: f32,
    /// Greatest distance between a drop cap and the text beside it.
    pub drop_cap_gap: f32,

    /// Lines of one block are parallel when the sine of their angle is at most this.
    pub block_direction_sine: f32,
    /// Distance between baselines assumed when a page has too few lines to measure.
    pub default_leading: f32,
    /// A block ends where the distance between baselines grows by this factor.
    pub leading_slack: f32,
    /// Greatest distance between baselines inside a block.
    pub max_leading: f32,
    /// Greatest ratio between the font sizes of neighboring lines of a block.
    pub block_size_ratio: f32,
    /// Share of the narrower line that must overlap the line above it.
    pub block_overlap: f32,
    /// Widest gap closed when a line of a block was split at a wide word space.
    pub same_row_gap: f32,
    /// Indentation that starts a paragraph.
    pub paragraph_indent: f32,
    /// Share of the block's width that the last line of a paragraph leaves free.
    pub paragraph_short_line: f32,

    /// Smallest gap between two columns.
    pub column_gap: f32,
    /// Columns whose lines are narrower on average are parts of a table or list.
    pub column_min_width: f32,
    /// Smallest number of lines in a column.
    pub column_min_lines: usize,
    /// Vertical overlap ignored between blocks that follow each other.
    pub band_overlap: f32,
    /// Share of the page height at the top and bottom where headers and footers are.
    pub margin_band: f32,
    /// Smallest gap between a header or footer and the page's content.
    pub margin_gap: f32,
    /// Greatest number of lines in a header or footer block.
    pub margin_lines: usize,
    /// Footnotes are at most this large compared with the body text.
    pub footnote_size: f32,
    /// Greatest distance between a footnote and the line above it.
    pub footnote_rule_distance: f32,
    /// A sidebar is at most this wide compared with the widest column beside it.
    pub sidebar_width: f32,
    /// Share of the characters that must be tagged for tags to decide the reading order.
    pub tagged_share: f32,
    /// Images covering more than this share of the page are backgrounds.
    pub background_area: f32,
    /// Headings are at least this large compared with the body text.
    pub heading_size: f32,
    /// Greatest number of lines in a heading.
    pub heading_lines: usize,

    /// Greatest height above the baseline of an underline's center.
    pub underline_above: f32,
    /// Greatest depth below the baseline of an underline's center.
    pub underline_below: f32,
    /// Lowest height above the baseline of a strikeout's center.
    pub strikeout_low: f32,
    /// Greatest height above the baseline of a strikeout's center.
    pub strikeout_high: f32,
    /// Greatest thickness of an underline or strikeout.
    pub decoration_thickness: f32,
    /// How far an underline may extend past the text; longer lines separate content.
    pub decoration_overhang: f32,
    /// Greatest height of a highlight behind one line.
    pub highlight_height: f32,

    /// Greatest thickness of a drawn line, in points; anything thicker is a box.
    pub rule_thickness: f32,
    /// Lines within this distance, in points, are at one position.
    pub rule_snap: f32,
    /// Greatest gap closed between two pieces of one line, in points.
    pub rule_join: f32,
    /// Length, in points, below which lines are ignored by table finding.
    pub min_rule_length: f32,
    /// Share of a cell's side that must be drawn for it to count as a border.
    pub border_share: f32,
    /// Smallest share of the cells of a ruled table that hold text.
    pub table_filled_share: f32,
    /// Smallest number of rows in a table without lines.
    pub table_min_rows: usize,
    /// Greatest distance between rows of a table without lines, from baseline to baseline.
    pub table_row_gap: f32,
    /// Tables without lines have a column whose lines are narrower on average than this.
    pub table_prose_width: f32,
    /// Greatest number of merged lines used to find ruled tables.
    pub max_table_rules: usize,
    /// Greatest number of cells in one table.
    pub max_table_cells: usize,
    /// How far column edges may differ, in points, for a table to continue on the next page.
    pub table_edge_tolerance: f32,
}

impl Tuning {
    /// The values used unless the caller changes them.
    pub const DEFAULT: Self = Self {
        max_characters: 4_000_000,
        max_rules: 100_000,

        direction_sine: 0.005,
        duplicate_distance: 0.1,
        fake_bold_distance: 0.06,

        run_gap: 1.5,
        run_baseline_shift: 0.1,
        row_overlap: 0.5,
        run_overlap: 0.5,
        line_gap: 1.0,
        line_gap_with_space: 2.0,
        space_gap: 0.16,
        ideograph_space_gap: 0.8,
        spurious_space_gap: 0.02,
        tracking_samples: 6,
        max_tracking: 0.5,

        script_size: 0.85,
        superscript_rise: 0.12,
        subscript_drop: 0.06,
        drop_cap_size: 2.2,
        drop_cap_gap: 1.0,

        block_direction_sine: 0.05,
        default_leading: 1.2,
        leading_slack: 1.35,
        max_leading: 3.0,
        block_size_ratio: 1.25,
        block_overlap: 0.3,
        same_row_gap: 3.0,
        paragraph_indent: 0.8,
        paragraph_short_line: 0.15,

        column_gap: 1.0,
        column_min_width: 8.0,
        column_min_lines: 2,
        band_overlap: 0.3,
        margin_band: 0.1,
        margin_gap: 1.0,
        margin_lines: 2,
        footnote_size: 0.93,
        footnote_rule_distance: 2.5,
        sidebar_width: 0.6,
        tagged_share: 0.5,
        background_area: 0.5,
        heading_size: 1.15,
        heading_lines: 3,

        underline_above: 0.02,
        underline_below: 0.35,
        strikeout_low: 0.15,
        strikeout_high: 0.45,
        decoration_thickness: 0.15,
        decoration_overhang: 1.0,
        highlight_height: 2.5,

        rule_thickness: 3.0,
        rule_snap: 2.0,
        rule_join: 3.0,
        min_rule_length: 5.0,
        border_share: 0.6,
        table_filled_share: 0.25,
        table_min_rows: 3,
        table_row_gap: 2.5,
        table_prose_width: 14.0,
        max_table_rules: 4096,
        max_table_cells: 65_536,
        table_edge_tolerance: 4.0,
    };
}

impl Default for Tuning {
    fn default() -> Self {
        Self::DEFAULT
    }
}
