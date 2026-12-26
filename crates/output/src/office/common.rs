//! Shared extraction, run grouping, list detection, image deduplication, table collection,
//! and number detection for office and e-book writers.

use std::collections::HashMap;
use std::io::Write;

use rupdf_codec::crypto::sha256;
use rupdf_core::options::Options;
use rupdf_core::text::Script;
use rupdf_core::{ColorRgba8, Point, Rect};
use rupdf_display::{DisplayList, Link, LinkTarget};
use rupdf_stext::{
    Block, BlockContent, FontInfo, ImageBlock, Line, StextOptions, Style, Table, TextChar,
    TextPage, TextRole,
};

use crate::pages::{Context, DocumentInfo, remap_page};
use crate::params::take_choice;
use crate::picture;
use crate::{OutputError, ZipMethod, ZipWriter};

/// Fixed modification date used when [`DocumentInfo::modified`] is not set.
pub(super) const DEFAULT_TIMESTAMP: &str = "1980-01-01T00:00:00Z";

/// Layout strategy for DOCX and ODT documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LayoutMode {
    /// Reflowable paragraphs, headings, lists, tables, and inline images.
    Flow,
    /// Exact-position frames placed at their original page coordinates.
    Frames,
}

/// Reads `mode=flow|frames` from options.
pub(super) fn take_layout_mode(options: &mut Options) -> Result<LayoutMode, OutputError> {
    let choices = [("flow", LayoutMode::Flow), ("frames", LayoutMode::Frames)];
    Ok(take_choice(options, "mode", &choices, "flow or frames")?.unwrap_or(LayoutMode::Flow))
}

/// Reads extraction options with semantic defaults suited to office and e-book formats.
pub(super) fn take_semantic_stext(
    options: &mut Options,
    tables_only: bool,
) -> Result<StextOptions, OutputError> {
    let has = |options: &Options, name: &str| options.get(name).is_some();
    let explicit_images = has(options, "preserve-images");
    let explicit_para = has(options, "paragraph-break");
    let explicit_dehyphen = has(options, "dehyphenate");
    let explicit_styles = has(options, "collect-styles");
    let explicit_clip = has(options, "clip");
    let explicit_tables = has(options, "table-hunt");

    let mut stext = StextOptions::take(options)?;
    if !explicit_images && !tables_only {
        stext.preserve_images = true;
    }
    if !explicit_para && !tables_only {
        stext.paragraph_break = true;
    }
    if !explicit_dehyphen {
        stext.dehyphenate = true;
    }
    if !explicit_styles && !tables_only {
        stext.collect_styles = true;
    }
    if !explicit_clip {
        stext.clip = true;
    }
    if !explicit_tables {
        stext.table_hunt = true;
    }
    Ok(stext)
}

/// Extracts structured text from a display list and forwards warnings to diagnostics.
pub(super) fn extract_page(
    page: &DisplayList,
    stext: &StextOptions,
    context: &Context,
) -> Result<TextPage, OutputError> {
    let extracted = TextPage::from_display_list(page, stext, &context.cancel)?;
    for warning in extracted.warnings() {
        context.diagnostics.warn(warning);
    }
    Ok(extracted)
}

/// Returns the deterministic modification timestamp.
pub(super) fn modified_timestamp(info: &DocumentInfo) -> &str {
    info.modified
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_TIMESTAMP)
}

/// Returns the document title, falling back to `default`.
pub(super) fn doc_title<'a>(info: &'a DocumentInfo, default: &'a str) -> &'a str {
    info.title
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
}

/// Returns the BCP 47 language tag, falling back to `"en"`.
pub(super) fn doc_language(info: &DocumentInfo) -> &str {
    info.language
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or("en")
}

/// A resolved hyperlink destination attached to a text run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ResolvedLink {
    External(String),
    /// 1-based target page number inside the same document.
    InternalPage(usize),
}

/// Contiguous text sharing font, size, color, style, direction, and hyperlink target.
#[derive(Debug, Clone)]
pub(super) struct Run {
    pub(super) text: String,
    pub(super) font: String,
    pub(super) size_pt: f32,
    pub(super) color: ColorRgba8,
    pub(super) style: Style,
    pub(super) rtl: bool,
    pub(super) link: Option<ResolvedLink>,
}

/// Formatting bits that distinguish styled runs in office/e-book output.
const RUN_STYLE_MASK: u16 = Style::BOLD.bits()
    | Style::ITALIC.bits()
    | Style::MONOSPACE.bits()
    | Style::UNDERLINE.bits()
    | Style::STRIKEOUT.bits()
    | Style::HIGHLIGHT.bits()
    | Style::SUPERSCRIPT.bits()
    | Style::SUBSCRIPT.bits();

/// Joins lines of a text block into running characters, handling hyphens and spacing.
pub(super) fn running_chars(page: &TextPage, lines: &[Line]) -> Vec<TextChar> {
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let chars = page.line_chars(line);
        out.extend_from_slice(chars);
        let Some(next) = lines.get(index + 1) else {
            continue;
        };
        let Some(last) = chars.last() else {
            continue;
        };
        let Some(first) = page.line_chars(next).first() else {
            continue;
        };
        if last.style.contains(Style::LINE_HYPHEN) {
            out.pop();
        } else if !next.is_joined
            && !(is_ideographic(last.c) && is_ideographic(first.c))
            && !last.c.is_whitespace()
            && !first.c.is_whitespace()
        {
            let mut space = *last;
            space.c = ' ';
            out.push(space);
        }
    }
    out
}

/// Groups characters into styled runs with matched hyperlinks.
pub(super) fn build_runs(
    page: &TextPage,
    chars: &[TextChar],
    links: &[Link],
    page_map: Option<&[usize]>,
) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for ch in chars {
        let font = clean_font_name(page.font(ch.font));
        let size_pt = ch.size.clamp(1.0, 1000.0);
        let size_tenths = (size_pt * 10.0).round() as i32;
        let style = relevant_style(ch.style);
        let rtl = ch.bidi_level % 2 == 1 || is_rtl_char(ch.c);
        let link = find_link(ch, links, page_map);

        let same_as_last = runs.last().is_some_and(|prev| {
            prev.font == font
                && (prev.size_pt * 10.0).round() as i32 == size_tenths
                && prev.color == ch.color
                && prev.style == style
                && prev.rtl == rtl
                && prev.link == link
        });
        if same_as_last && let Some(last) = runs.last_mut() {
            last.text.push(ch.c);
        } else {
            runs.push(Run {
                text: ch.c.to_string(),
                font,
                size_pt,
                color: ch.color,
                style,
                rtl,
                link,
            });
        }
    }
    runs
}

fn relevant_style(style: Style) -> Style {
    let mut out = Style::default();
    for flag in [
        Style::BOLD,
        Style::ITALIC,
        Style::MONOSPACE,
        Style::UNDERLINE,
        Style::STRIKEOUT,
        Style::HIGHLIGHT,
        Style::SUPERSCRIPT,
        Style::SUBSCRIPT,
    ] {
        if style.bits() & RUN_STYLE_MASK & flag.bits() != 0 {
            out |= flag;
        }
    }
    out
}

fn find_link(ch: &TextChar, links: &[Link], page_map: Option<&[usize]>) -> Option<ResolvedLink> {
    if links.is_empty() {
        return None;
    }
    let bounds = ch.quad.bounds();
    if !bounds.is_valid() {
        return None;
    }
    let center = Point::new(
        f32::midpoint(bounds.x0, bounds.x1),
        f32::midpoint(bounds.y0, bounds.y1),
    );
    for link in links {
        if link.areas.iter().any(|quad| quad.contains(center)) {
            return resolve_link(&link.target, page_map);
        }
    }
    None
}

fn resolve_link(target: &LinkTarget, page_map: Option<&[usize]>) -> Option<ResolvedLink> {
    match target {
        LinkTarget::Uri(uri) if !uri.is_empty() => Some(ResolvedLink::External(uri.clone())),
        LinkTarget::Internal(dest) => {
            remap_page(page_map, dest.page).map(|out_page| ResolvedLink::InternalPage(out_page + 1))
        }
        _ => None,
    }
}

/// Returns `true` if a slice of characters reads predominantly right-to-left.
pub(super) fn is_rtl_chars(chars: &[TextChar]) -> bool {
    let mut rtl = 0_usize;
    let mut ltr = 0_usize;
    for ch in chars {
        if ch.bidi_level % 2 == 1 || is_rtl_char(ch.c) {
            rtl += 1;
        } else if ch.c.is_alphabetic() {
            ltr += 1;
        }
    }
    rtl > 0 && rtl >= ltr
}

pub(super) fn is_rtl_char(c: char) -> bool {
    matches!(
        c,
        '\u{0590}'..='\u{08FF}'
            | '\u{FB1D}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFE}'
            | '\u{10800}'..='\u{10FFF}'
            | '\u{1E800}'..='\u{1EFFF}'
    ) && !matches!(c, '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}')
}

fn is_ideographic(c: char) -> bool {
    if c.is_ascii() {
        return false;
    }
    matches!(c, '\u{3001}'..='\u{3003}' | '\u{3008}'..='\u{301F}' | '\u{FF01}'..='\u{FF60}')
        || [Script::HAN, Script::HIRAGANA, Script::KATAKANA].contains(&Script::of(c))
}

/// Strips subset prefixes (`ABCDEF+`) and falls back to a standard family name.
pub(super) fn clean_font_name(font: Option<&FontInfo>) -> String {
    let raw = font.map_or("", |info| info.name.as_str());
    let stripped = match raw.split_once('+') {
        Some((tag, rest)) if tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_uppercase()) => rest,
        _ => raw,
    };
    let stripped = stripped.split(['-', ',']).next().unwrap_or(stripped).trim();
    if !stripped.is_empty() {
        return stripped.to_owned();
    }
    let style = font.map_or(Style::default(), |info| info.style);
    if style.contains(Style::MONOSPACE) {
        "Courier New".to_owned()
    } else if style.contains(Style::SERIF) {
        "Times New Roman".to_owned()
    } else {
        "Calibri".to_owned()
    }
}

/// Kind of list marker detected at the start of a list item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ListMarker {
    Bullet,
    Number(u32),
    Letter,
}

/// Finds a list marker at the start of a character sequence and returns its character count.
pub(super) fn detect_list_marker(chars: &[TextChar]) -> Option<(ListMarker, usize)> {
    const LONGEST: usize = 16;
    let start: Vec<char> = chars.iter().take(LONGEST).map(|ch| ch.c).collect();
    let spaces = |from: usize| {
        let count = start[from..]
            .iter()
            .take_while(|c| c.is_whitespace())
            .count();
        (count > 0 && from + count < start.len()).then_some(from + count)
    };
    let first = *start.first()?;
    if matches!(
        first,
        '\u{2022}'
            | '\u{2023}'
            | '\u{2043}'
            | '\u{204C}'
            | '\u{204D}'
            | '\u{2219}'
            | '\u{25A0}'
            | '\u{25A1}'
            | '\u{25AA}'
            | '\u{25AB}'
            | '\u{25B6}'
            | '\u{25B8}'
            | '\u{25BA}'
            | '\u{25C6}'
            | '\u{25C7}'
            | '\u{25CB}'
            | '\u{25CF}'
            | '\u{25E6}'
            | '\u{27A2}'
            | '\u{2794}'
            | '\u{B7}'
            | '\u{F0B7}'
            | '\u{F0A7}'
            | '\u{F0D8}'
    ) {
        return Some((ListMarker::Bullet, spaces(1).unwrap_or(1)));
    }
    if matches!(first, '-' | '*' | '\u{2013}' | '\u{2014}') {
        return Some((ListMarker::Bullet, spaces(1)?));
    }
    let open = usize::from(first == '(');
    let label: String = start[open..]
        .iter()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    let end = open + label.len();
    let closed = match start.get(end)? {
        ')' => true,
        '.' => open == 0,
        _ => false,
    };
    if !closed {
        return None;
    }
    let next = spaces(end + 1)?;
    if label.len() <= 3
        && let Ok(number) = label.parse::<u32>()
    {
        return Some((ListMarker::Number(number), next));
    }
    let is_letter = label.len() == 1 && label.chars().all(|c| c.is_ascii_alphabetic());
    let is_roman = (1..=5).contains(&label.len()) && label.chars().all(|c| "ivx".contains(c));
    let is_plausible = start.get(end) == Some(&')') || label.chars().all(|c| c.is_lowercase());
    ((is_letter || is_roman) && is_plausible).then_some((ListMarker::Letter, next))
}

/// An image stored inside a ZIP-based office or e-book container.
#[derive(Debug, Clone)]
pub(super) struct StoredImage {
    /// 1-based sequential identifier.
    pub(super) index: usize,
    /// Relative filename inside the folder (e.g. `image1.png`).
    pub(super) filename: String,
    /// Full ZIP entry path (e.g. `word/media/image1.png`).
    pub(super) zip_path: String,
    pub(super) width_pt: f32,
    pub(super) height_pt: f32,
}

/// Deduplicates images by SHA-256 and streams each unique image directly into the ZIP archive.
pub(super) struct ImageStore {
    folder: &'static str,
    seen: HashMap<[u8; 32], usize>,
    entries: Vec<(String, String, &'static str)>,
}

impl ImageStore {
    pub(super) fn new(folder: &'static str) -> Self {
        Self {
            folder,
            seen: HashMap::new(),
            entries: Vec::new(),
        }
    }

    /// Encodes (or passes through) `block.image`, writes it to `zip` if new, and returns its metadata.
    pub(super) fn add_block(
        &mut self,
        block: &ImageBlock,
        context: &Context,
        zip: &mut ZipWriter<Box<dyn Write + Send>>,
    ) -> Result<StoredImage, OutputError> {
        let picture = picture::from_image(&block.image, None, context)?;
        let width_pt = block.transform.a.hypot(block.transform.b).max(1.0);
        let height_pt = block.transform.c.hypot(block.transform.d).max(1.0);
        self.add_picture(&picture, width_pt, height_pt, zip)
    }

    /// Stores a raw [`Picture`] directly into `zip`, deduplicating identical bytes.
    pub(super) fn add_picture(
        &mut self,
        picture: &picture::Picture,
        width_pt: f32,
        height_pt: f32,
        zip: &mut ZipWriter<Box<dyn Write + Send>>,
    ) -> Result<StoredImage, OutputError> {
        let digest = sha256(&picture.data);
        if let Some(&index) = self.seen.get(&digest) {
            let (filename, zip_path, _) = &self.entries[index - 1];
            return Ok(StoredImage {
                index,
                filename: filename.clone(),
                zip_path: zip_path.clone(),
                width_pt,
                height_pt,
            });
        }
        let index = self.entries.len() + 1;
        let filename = format!("image{index}.{}", picture.extension);
        let zip_path = format!("{}/{filename}", self.folder);
        let media_type = picture.media_type();
        zip.add(&zip_path, &picture.data, ZipMethod::Stored)?;
        self.seen.insert(digest, index);
        self.entries
            .push((filename.clone(), zip_path.clone(), media_type));
        Ok(StoredImage {
            index,
            filename,
            zip_path,
            width_pt,
            height_pt,
        })
    }

    /// Lists every stored image in deterministic insertion order: `(filename, zip_path, media_type)`.
    pub(super) fn entries(&self) -> &[(String, String, &'static str)] {
        &self.entries
    }
}

/// Returns the bounding rectangle of an image in page space.
pub(super) fn image_bounds(block: &ImageBlock) -> Rect {
    block
        .transform
        .transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0))
}

/// Number display format detected in a spreadsheet cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NumberFormat {
    Plain,
    Percent,
    Currency(Option<&'static str>),
}

/// Typed value parsed from a spreadsheet cell string.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum CellValue {
    Empty,
    Number(f64, NumberFormat),
    Bool(bool),
    Text(String),
}

/// Detects numbers, percentages, currencies, and booleans in cell text.
pub(super) fn parse_cell_value(raw: &str, detect_numbers: bool) -> CellValue {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return CellValue::Empty;
    }
    if !detect_numbers {
        return CellValue::Text(trimmed.to_owned());
    }
    if trimmed.eq_ignore_ascii_case("true") {
        return CellValue::Bool(true);
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return CellValue::Bool(false);
    }
    if let Some((value, format)) = parse_numeric(trimmed) {
        return CellValue::Number(value, format);
    }
    CellValue::Text(trimmed.to_owned())
}

fn parse_numeric(text: &str) -> Option<(f64, NumberFormat)> {
    let mut s = text;
    let mut has_parens = false;
    let mut negative = false;
    // Accounting parentheses, e.g. `(1,234.56)` or `($500)`. Plain parenthesized integers like
    // `(1)` without a currency symbol or decimal point are footnote/list references, not negatives.
    if let Some(inner) = s.strip_prefix('(').and_then(|v| v.strip_suffix(')')) {
        has_parens = true;
        negative = true;
        s = inner.trim();
    }
    if let Some(rest) = s.strip_prefix('-') {
        negative = !negative;
        s = rest.trim_start();
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest.trim_start();
    }

    let mut format = NumberFormat::Plain;
    // Leading currency symbol.
    if let Some((code, rest)) = strip_currency(s) {
        format = NumberFormat::Currency(Some(code));
        s = rest.trim_start();
        if let Some(after_sign) = s.strip_prefix('-') {
            negative = !negative;
            s = after_sign.trim_start();
        }
    }
    // Trailing percentage or currency symbol.
    if format == NumberFormat::Plain
        && let Some(rest) = s.strip_suffix('%')
    {
        format = NumberFormat::Percent;
        s = rest.trim_end();
    } else if format == NumberFormat::Plain
        && let Some((code, rest)) = strip_trailing_currency(s)
    {
        format = NumberFormat::Currency(Some(code));
        s = rest.trim_end();
    }

    if has_parens && !matches!(format, NumberFormat::Currency(_)) && !s.contains('.') {
        return None;
    }

    let clean = strip_thousands(s)?;
    let mut value = clean.parse::<f64>().ok()?;
    if !value.is_finite() {
        return None;
    }
    if negative && value != 0.0 {
        value = -value;
    }
    if format == NumberFormat::Percent {
        value /= 100.0;
    }
    Some((value, format))
}

fn strip_currency(s: &str) -> Option<(&'static str, &str)> {
    for (symbol, code) in [
        ("$", "USD"),
        ("US$", "USD"),
        ("\u{20AC}", "EUR"),
        ("\u{00A3}", "GBP"),
        ("\u{00A5}", "JPY"),
    ] {
        if let Some(rest) = s.strip_prefix(symbol) {
            return Some((code, rest));
        }
    }
    None
}

fn strip_trailing_currency(s: &str) -> Option<(&'static str, &str)> {
    for (symbol, code) in [
        ("\u{20AC}", "EUR"),
        ("$", "USD"),
        ("\u{00A3}", "GBP"),
        ("\u{00A5}", "JPY"),
    ] {
        if let Some(rest) = s.strip_suffix(symbol) {
            return Some((code, rest));
        }
    }
    None
}

/// Validates and strips grouping commas while rejecting leading-zero codes such as `01234`.
fn strip_thousands(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    // Split optional exponent.
    let (mantissa, exponent) = match s.find(['e', 'E']) {
        Some(pos) => (&s[..pos], &s[pos..]),
        None => (s, ""),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    if int_part.is_empty() && frac_part.is_none_or(str::is_empty) {
        return None;
    }
    let digits = if int_part.contains(',') {
        let mut groups = int_part.split(',');
        let first = groups.next()?;
        if first.is_empty()
            || first.len() > 3
            || !first.bytes().all(|b| b.is_ascii_digit())
            || (first.len() > 1 && first.starts_with('0'))
        {
            return None;
        }
        let mut joined = String::from(first);
        for group in groups {
            if group.len() != 3 || !group.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            joined.push_str(group);
        }
        joined
    } else {
        if !int_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // Keep leading-zero IDs/ZIP codes (like "007" or "02138") as text.
        if int_part.len() > 1 && int_part.starts_with('0') && frac_part.is_none() {
            return None;
        }
        int_part.to_owned()
    };
    if let Some(frac) = frac_part
        && !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if !exponent.is_empty() {
        let exp = &exponent[1..];
        let exp = exp.strip_prefix(['+', '-']).unwrap_or(exp);
        if exp.is_empty() || !exp.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let mut out = digits;
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(frac);
    }
    out.push_str(exponent);
    Some(out)
}

/// One cell of a collected spreadsheet table.
#[derive(Debug, Clone)]
pub(super) struct SheetCell {
    pub(super) row: usize,
    pub(super) col: usize,
    pub(super) row_span: usize,
    pub(super) col_span: usize,
    pub(super) text: String,
}

/// Lightweight table extracted from one or more consecutive pages.
#[derive(Debug, Clone)]
pub(super) struct SheetTable {
    pub(super) col_widths_pt: Vec<f32>,
    pub(super) header_rows: usize,
    pub(super) row_count: usize,
    pub(super) cells: Vec<SheetCell>,
}

/// Collects tables across pages without retaining whole [`TextPage`]s, joining continued tables.
pub(super) struct TableCollector {
    join: bool,
    tolerance: f32,
    tables: Vec<SheetTable>,
    open: Option<OpenSheetTable>,
}

struct OpenSheetTable {
    edges: Vec<f32>,
    header: Vec<Vec<String>>,
}

impl TableCollector {
    pub(super) const fn new(join: bool, tolerance: f32) -> Self {
        Self {
            join,
            tolerance,
            tables: Vec::new(),
            open: None,
        }
    }

    pub(super) fn push_page(&mut self, page: &TextPage) {
        let content = content_blocks(page);
        let first_table = match content.first().map(|b| &b.content) {
            Some(BlockContent::Grid(table)) => Some(table),
            _ => None,
        };
        let last_table = match content.last().map(|b| &b.content) {
            Some(BlockContent::Grid(table)) => Some(table),
            _ => None,
        };
        let continued = if self.join {
            self.open.take().filter(|open| {
                first_table.is_some_and(|table| same_columns(&open.edges, table, self.tolerance))
            })
        } else {
            self.open = None;
            None
        };
        let mut continued_for_first = continued.as_ref();
        for table in page.tables() {
            let skip_rows = continued_for_first
                .take()
                .map(|open| repeated_header_count(page, table, &open.header));
            if let (Some(skipped), Some(target)) = (skip_rows, self.tables.last_mut()) {
                append_table_rows(target, page, table, skipped);
            } else {
                self.tables.push(build_sheet_table(page, table));
            }
        }
        if self.join {
            self.open = match continued {
                Some(open) if content.len() == 1 => Some(open),
                _ => last_table.map(|table| OpenSheetTable {
                    edges: relative_edges(table),
                    header: header_signature(page, table),
                }),
            };
        }
    }

    pub(super) fn into_tables(self) -> Vec<SheetTable> {
        self.tables
    }
}

fn content_blocks(page: &TextPage) -> Vec<&Block> {
    fn collect<'a>(blocks: &'a [Block], out: &mut Vec<&'a Block>) {
        for block in blocks {
            match &block.content {
                BlockContent::Structure(structure) => collect(&structure.children, out),
                BlockContent::Text(text)
                    if matches!(
                        text.role,
                        TextRole::Header | TextRole::Footer | TextRole::Footnote
                    ) => {}
                BlockContent::Text(_) | BlockContent::Image(_) | BlockContent::Grid(_) => {
                    out.push(block);
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    collect(page.blocks(), &mut out);
    out
}

fn relative_edges(table: &Table) -> Vec<f32> {
    let left = table.column_edges.first().copied().unwrap_or(0.0);
    table.column_edges.iter().map(|edge| edge - left).collect()
}

fn same_columns(edges: &[f32], table: &Table, tolerance: f32) -> bool {
    let other = relative_edges(table);
    edges.len() == other.len()
        && edges
            .iter()
            .zip(&other)
            .all(|(a, b)| (a - b).abs() <= tolerance)
}

fn row_strings(page: &TextPage, table: &Table, row: usize) -> Vec<String> {
    let cols = table.columns();
    let mut values = vec![String::new(); cols];
    for cell in &table.cells {
        if cell.row as usize == row && (cell.column as usize) < cols {
            values[cell.column as usize] = page.cell_text(cell);
        }
    }
    values
}

fn header_signature(page: &TextPage, table: &Table) -> Vec<Vec<String>> {
    let count = (table.header_rows as usize).max(1).min(table.rows());
    (0..count).map(|r| row_strings(page, table, r)).collect()
}

fn repeated_header_count(page: &TextPage, table: &Table, header: &[Vec<String>]) -> usize {
    if table.rows() < header.len() {
        return 0;
    }
    let matches = header
        .iter()
        .enumerate()
        .all(|(row, expected)| *expected == row_strings(page, table, row));
    if matches { header.len() } else { 0 }
}

fn build_sheet_table(page: &TextPage, table: &Table) -> SheetTable {
    let col_widths_pt = table
        .column_edges
        .windows(2)
        .map(|w| (w[1] - w[0]).max(20.0))
        .collect();
    let mut sheet = SheetTable {
        col_widths_pt,
        header_rows: table.header_rows as usize,
        row_count: 0,
        cells: Vec::new(),
    };
    append_table_rows(&mut sheet, page, table, 0);
    sheet
}

fn append_table_rows(sheet: &mut SheetTable, page: &TextPage, table: &Table, skip_rows: usize) {
    let rows = table.rows();
    if rows <= skip_rows {
        return;
    }
    let base_row = sheet.row_count;
    for cell in &table.cells {
        let r = cell.row as usize;
        if r < skip_rows {
            continue;
        }
        sheet.cells.push(SheetCell {
            row: base_row + (r - skip_rows),
            col: cell.column as usize,
            row_span: (cell.row_span as usize).max(1),
            col_span: (cell.column_span as usize).max(1),
            text: page.cell_text(cell),
        });
    }
    sheet.row_count += rows - skip_rows;
}

/// Converts a 0-based column index to Excel column letters (`0 -> "A"`, `26 -> "AA"`).
pub(super) fn col_letters(mut index: usize) -> String {
    let mut letters = Vec::new();
    loop {
        letters.push(b'A' + (index % 26) as u8);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    letters.reverse();
    String::from_utf8(letters).unwrap_or_default()
}

pub(super) fn pt_to_twips(pt: f32) -> u32 {
    (pt.max(0.0) * 20.0).round().min(31_680.0) as u32
}

pub(super) fn pt_to_twips_i32(pt: f32) -> i32 {
    (pt * 20.0).round().clamp(-31_680.0, 31_680.0) as i32
}

pub(super) fn pt_to_emu(pt: f32) -> i64 {
    (f64::from(pt) * 12_700.0).round() as i64
}

pub(super) fn pt_to_half_pt(pt: f32) -> u32 {
    (pt.clamp(1.0, 1638.0) * 2.0).round() as u32
}

pub(super) fn pt_to_centi_pt(pt: f32) -> u32 {
    (pt.clamp(1.0, 4000.0) * 100.0).round() as u32
}

pub(super) fn hex_6(color: ColorRgba8) -> String {
    format!("{:02X}{:02X}{:02X}", color.r, color.g, color.b)
}

pub(super) fn hex_hash(color: ColorRgba8) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_letters_cover_multi_letter_columns() {
        assert_eq!(col_letters(0), "A");
        assert_eq!(col_letters(25), "Z");
        assert_eq!(col_letters(26), "AA");
        assert_eq!(col_letters(701), "ZZ");
        assert_eq!(col_letters(702), "AAA");
    }

    #[test]
    fn cell_number_detection_handles_formats_and_avoids_false_positives() {
        assert_eq!(
            parse_cell_value("1,234.50", true),
            CellValue::Number(1234.5, NumberFormat::Plain)
        );
        assert_eq!(
            parse_cell_value("($500.25)", true),
            CellValue::Number(-500.25, NumberFormat::Currency(Some("USD")))
        );
        assert_eq!(
            parse_cell_value("12.5%", true),
            CellValue::Number(0.125, NumberFormat::Percent)
        );
        assert_eq!(
            parse_cell_value("\u{20AC}99.95", true),
            CellValue::Number(99.95, NumberFormat::Currency(Some("EUR")))
        );
        assert_eq!(parse_cell_value("TRUE", true), CellValue::Bool(true));
        // ZIP codes, phone numbers, and leading-zero IDs stay text.
        assert_eq!(
            parse_cell_value("02138", true),
            CellValue::Text("02138".to_owned())
        );
        assert_eq!(
            parse_cell_value("555-1234", true),
            CellValue::Text("555-1234".to_owned())
        );
        assert_eq!(
            parse_cell_value("1,23", true),
            CellValue::Text("1,23".to_owned())
        );
        assert_eq!(
            parse_cell_value("42", false),
            CellValue::Text("42".to_owned())
        );
        // Plain parenthesized integers stay text unless currency or decimal point is present.
        assert_eq!(
            parse_cell_value("(1)", true),
            CellValue::Text("(1)".to_owned())
        );
        assert_eq!(
            parse_cell_value("(1,234)", true),
            CellValue::Text("(1,234)".to_owned())
        );
        assert_eq!(
            parse_cell_value("($500)", true),
            CellValue::Number(-500.0, NumberFormat::Currency(Some("USD")))
        );
        assert_eq!(
            parse_cell_value("(12.50)", true),
            CellValue::Number(-12.5, NumberFormat::Plain)
        );
    }
}
