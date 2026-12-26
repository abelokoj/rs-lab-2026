//! `OpenDocument` Text (`ODT`, OASIS ODF 1.2 / 1.3).

use std::collections::{HashMap, HashSet};
use std::f32::consts::TAU;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::archive::normalize_name;
use rupdf_core::xml::{Node, NodeKind, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{
    self, Css, Pt, address, font_family, identifier, length, number, push_text, squeeze,
};
use super::super::package::Package;
use super::{
    MAX_COLS, MAX_DEPTH, MAX_REPEATS, MAX_ROWS, alpha_label, attr_local, check_manifest_encryption,
    odf_metadata, roman,
};
use crate::fixed::geometry::numbers;
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OfficeOptions, OpenOptions, ReflowError, TrackedChanges};

/// Most whitespace characters expanded by a single `<text:s text:c="..."/>`.
const MAX_SPACES: usize = 256;
/// Most inheritance hops when resolving `style:parent-style-name`.
const MAX_STYLE_CHAIN: usize = 32;
/// Maximum heading outline levels tracked.
const MAX_OUTLINE_LEVEL: usize = 10;

/// Base style sheet for `ODT` chapters.
const BASE_CSS: &str = "body { font-family: serif; font-size: 11pt; line-height: 1.25; margin: 0; }
p { margin: 0 0 6pt 0; }
h1, h2, h3, h4, h5, h6 { break-after: avoid; }
table { border-collapse: collapse; margin: 6pt 0; width: 100%; }
td, th { border: 0.5pt solid #aaa; padding: 3pt 5pt; vertical-align: top; }
img { max-width: 100%; }
div.textbox { border: 0.75pt solid #888; padding: 4pt 6pt; margin: 4pt 0; }
div.odf-shape { position: relative; box-sizing: border-box; margin: 4pt 0; }
div.notes-section { border-top: 0.75pt solid #888; margin-top: 12pt; padding-top: 6pt; font-size: 9.5pt; }
a.note-ref { text-decoration: none; }
ins.odf-ins { text-decoration: underline; }
del.odf-del { text-decoration: line-through; }";

/// Opens an `OpenDocument` text (`.odt`) file.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if `META-INF/manifest.xml` marks the package as encrypted,
/// or [`ReflowError::Corrupt`] if `content.xml` or its `office:text` body is missing.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let package = Package::open(data, options)?;
    check_manifest_encryption(&package)?;

    let content_doc = package
        .xml("content.xml")
        .ok_or(ReflowError::Corrupt("missing content.xml"))?;
    let content_root = content_doc
        .root()
        .ok_or(ReflowError::Corrupt("empty content.xml"))?;
    let styles_doc = package.xml("styles.xml");

    let mut styles = OdfStyles::default();
    if let Some(sroot) = styles_doc.as_ref().and_then(|d| d.root()) {
        styles.load_root(sroot);
    }
    styles.load_root(content_root);

    let text_body = content_root
        .child("body")
        .and_then(|b| b.child("text"))
        .ok_or(ReflowError::Corrupt("missing office:text in content.xml"))?;

    let change_regions = collect_change_regions(text_body);

    let metadata = odf_metadata(&package);
    let title = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Title)
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let language = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Language)
        .map(|(_, v)| v.as_str());

    let page_css = build_page_css(styles_doc.as_ref().and_then(|d| d.root()), &styles);
    let mut toc = Vec::new();
    let mut notes = Vec::new();
    let mut comments = Vec::new();
    let mut heading_id = 0_usize;

    let mut renderer = OdtRenderer {
        package: &package,
        styles: &styles,
        office: options.office,
        change_regions: &change_regions,
        active_changes: Vec::new(),
        toc: &mut toc,
        notes: &mut notes,
        comments: &mut comments,
        heading_id: &mut heading_id,
        used_ids: HashSet::new(),
        list_counters: HashMap::new(),
        outline_counts: [0; MAX_OUTLINE_LEVEL],
        outline_started: [false; MAX_OUTLINE_LEVEL],
    };

    let mut body_html = String::new();
    for child in text_body.elements() {
        renderer.render_block(child, &mut body_html, 0);
    }

    if !notes.is_empty() {
        body_html.push_str("<div class=\"notes-section\"><h3>Notes</h3>");
        for note in &notes {
            let _ = write!(
                body_html,
                "<div id=\"{}\"><strong>[{}]</strong> {}</div>",
                escape_attribute(&note.id),
                escape_attribute(&note.label),
                note.body_html
            );
        }
        body_html.push_str("</div>");
    }

    if !comments.is_empty() {
        body_html.push_str("<div class=\"notes-section comments-section\"><h3>Comments</h3>");
        for comment in &comments {
            let _ = write!(
                body_html,
                "<div id=\"{}\"><strong>[{}]{}</strong> {}</div>",
                escape_attribute(&comment.id),
                escape_attribute(&comment.label),
                escape_header_meta(&comment.meta),
                comment.body_html
            );
        }
        body_html.push_str("</div>");
    }

    let mut source = HtmlSource::xhtml(
        markup::document(title, language, "", &body_html),
        "text/content.xhtml",
    );
    source.css.push(BASE_CSS.to_owned());
    if !page_css.is_empty() {
        source.css.push(page_css);
    }
    source.page = PageSizing::Document;

    let mut builder = Book::builder(DocumentFormat::Odt)
        .chapter(Chapter::new(source))
        .resources(Arc::clone(&package.archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

fn escape_header_meta(meta: &str) -> String {
    if meta.is_empty() {
        String::new()
    } else {
        let mut out = String::from(" ");
        push_text(&mut out, meta);
        out.push(':');
        out
    }
}

// ---------------------------------------------------------------------------
// ODF Styles, Data Styles, List/Outline Styles & Page Layout
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum TextPos {
    Normal,
    Super(f32),
    Sub(f32),
}

#[derive(Debug, Clone, Default)]
pub(super) struct GraphicPaint {
    pub(super) fill: Option<Option<String>>,
    pub(super) stroke: Option<Option<String>>,
    pub(super) stroke_width: Option<f32>,
    pub(super) stroke_dash: Option<bool>,
}

#[derive(Debug, Clone)]
pub(super) struct ResolvedGraphicPaint {
    pub(super) fill: Option<String>,
    pub(super) stroke: Option<String>,
    pub(super) stroke_width: f32,
    pub(super) stroke_dash: bool,
}

impl Default for ResolvedGraphicPaint {
    fn default() -> Self {
        Self {
            fill: None,
            stroke: Some("#000000".to_owned()),
            stroke_width: 0.75,
            stroke_dash: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct OdfStyle {
    pub(super) parent: Option<String>,
    pub(super) list_style_name: Option<String>,
    pub(super) data_style_name: Option<String>,
    pub(super) text_css: Vec<(String, String)>,
    pub(super) text_pos: Option<TextPos>,
    pub(super) para_css: Vec<(String, String)>,
    pub(super) cell_css: Vec<(String, String)>,
    pub(super) col_width: Option<f32>,
    pub(super) row_height: Option<f32>,
    pub(super) table_hidden: Option<bool>,
    pub(super) graphic_css: Vec<(String, String)>,
    pub(super) graphic_paint: GraphicPaint,
}

#[derive(Debug, Clone)]
pub(super) struct OdfPageLayout {
    pub(super) width: f32,
    pub(super) height: f32,
    pub(super) margin_top: f32,
    pub(super) margin_right: f32,
    pub(super) margin_bottom: f32,
    pub(super) margin_left: f32,
}

impl Default for OdfPageLayout {
    fn default() -> Self {
        Self {
            width: 595.28,
            height: 841.89,
            margin_top: 56.69,
            margin_right: 56.69,
            margin_bottom: 56.69,
            margin_left: 56.69,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ListLevelStyle {
    pub(super) is_ordered: bool,
    pub(super) num_format: Option<String>,
    pub(super) num_prefix: String,
    pub(super) num_suffix: String,
    pub(super) start_value: usize,
    pub(super) display_levels: usize,
    pub(super) bullet_char: Option<String>,
}

impl ListLevelStyle {
    pub(super) fn css_list_type(&self) -> &'static str {
        if !self.is_ordered {
            return "disc";
        }
        match self.num_format.as_deref().unwrap_or("1") {
            "a" => "lower-alpha",
            "A" => "upper-alpha",
            "i" => "lower-roman",
            "I" => "upper-roman",
            "" => "none",
            _ => "decimal",
        }
    }

    pub(super) fn has_custom_affix(&self) -> bool {
        if !self.is_ordered {
            return self
                .bullet_char
                .as_deref()
                .is_some_and(|b| !b.is_empty() && b != "\u{2022}");
        }
        !self.num_prefix.is_empty()
            || (!self.num_suffix.is_empty() && self.num_suffix != ".")
            || self.display_levels > 1
    }

    pub(super) fn format_label(&self, counts: &[usize], level: usize) -> String {
        if !self.is_ordered {
            let bullet = self.bullet_char.as_deref().unwrap_or("\u{2022}");
            return format!("{bullet} ");
        }
        let fmt = self.num_format.as_deref().unwrap_or("1");
        if fmt.is_empty() {
            return String::new();
        }
        let lvl = level.max(1);
        let show = self.display_levels.clamp(1, lvl);
        let start_lvl = lvl + 1 - show;
        let mut core = String::new();
        for l in start_lvl..=lvl {
            if !core.is_empty() {
                core.push('.');
            }
            let val = counts.get(l.saturating_sub(1)).copied().unwrap_or(1).max(1);
            core.push_str(&format_odf_num(val, fmt));
        }
        format!("{}{core}{} ", self.num_prefix, self.num_suffix)
    }
}

pub(super) fn format_odf_num(n: usize, fmt: &str) -> String {
    match fmt {
        "a" => alpha_label(n, false),
        "A" => alpha_label(n, true),
        "i" => roman(n, false),
        "I" => roman(n, true),
        "" => String::new(),
        _ => n.to_string(),
    }
}

#[derive(Debug, Clone)]
enum DataPart {
    Text(String),
    Number {
        decimals: usize,
        min_int: usize,
        grouping: bool,
    },
    CurrencySymbol(Option<String>),
    Year {
        short: bool,
    },
    Month {
        short: bool,
        textual: bool,
    },
    Day {
        short: bool,
    },
    Hours {
        short: bool,
    },
    Minutes {
        short: bool,
    },
    Seconds {
        decimals: usize,
    },
    AmPm,
}

#[derive(Debug, Clone)]
enum DataKind {
    Number,
    Currency,
    Percentage,
    Date,
    Time,
}

#[derive(Debug, Clone)]
struct OdfDataStyle {
    kind: DataKind,
    parts: Vec<DataPart>,
    positive_style: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct OdfStyles {
    pub(super) by_name: HashMap<String, OdfStyle>,
    pub(super) defaults: HashMap<String, OdfStyle>,
    pub(super) page_layouts: HashMap<String, OdfPageLayout>,
    list_styles: HashMap<String, HashMap<usize, ListLevelStyle>>,
    outline_levels: HashMap<usize, ListLevelStyle>,
    data_styles: HashMap<String, OdfDataStyle>,
}

impl OdfStyles {
    pub(super) fn load_root(&mut self, root: Node<'_>) {
        for container_name in ["styles", "automatic-styles"] {
            let Some(container) = root.child(container_name) else {
                continue;
            };
            for node in container.elements() {
                match node.local_name() {
                    "default-style" => {
                        if let Some(family) = attr_local(node, "family") {
                            self.defaults
                                .insert(family.to_owned(), parse_odf_style(node));
                        }
                    }
                    "style" => {
                        if let Some(name) = attr_local(node, "name") {
                            self.by_name.insert(name.to_owned(), parse_odf_style(node));
                        }
                    }
                    "page-layout" => {
                        if let Some(name) = attr_local(node, "name") {
                            self.page_layouts
                                .insert(name.to_owned(), parse_page_layout(node));
                        }
                    }
                    "list-style" => {
                        if let Some(name) = attr_local(node, "name") {
                            let mut levels = HashMap::new();
                            for lvl in node.elements() {
                                if let Some((n, parsed)) = parse_list_level(lvl) {
                                    levels.insert(n, parsed);
                                }
                            }
                            self.list_styles.insert(name.to_owned(), levels);
                        }
                    }
                    "outline-style" => {
                        for lvl in node.elements() {
                            if lvl.matches("outline-level-style")
                                && let Some((n, parsed)) = parse_list_level(lvl)
                            {
                                self.outline_levels.insert(n, parsed);
                            }
                        }
                    }
                    "number-style" => {
                        self.insert_data_style(node, DataKind::Number);
                    }
                    "currency-style" => {
                        self.insert_data_style(node, DataKind::Currency);
                    }
                    "percentage-style" => {
                        self.insert_data_style(node, DataKind::Percentage);
                    }
                    "date-style" => {
                        self.insert_data_style(node, DataKind::Date);
                    }
                    "time-style" => {
                        self.insert_data_style(node, DataKind::Time);
                    }
                    _ => {}
                }
            }
        }
    }

    fn insert_data_style(&mut self, node: Node<'_>, kind: DataKind) {
        if let Some(name) = attr_local(node, "name") {
            self.data_styles
                .insert(name.to_owned(), parse_data_style(node, kind));
        }
    }

    fn style_chain<'a>(&'a self, start: Option<&'a str>) -> Vec<&'a OdfStyle> {
        let Some(start) = start else {
            return Vec::new();
        };
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor = Some(start);
        for _ in 0..MAX_STYLE_CHAIN {
            let Some(id) = cursor else {
                break;
            };
            if !seen.insert(id) {
                break;
            }
            let Some(style) = self.by_name.get(id) else {
                break;
            };
            chain.push(style);
            cursor = style.parent.as_deref();
        }
        chain.reverse();
        chain
    }

    pub(super) fn resolve_css(&self, family: &str, name: Option<&str>, kind: StylePart) -> Css {
        let mut css = Css::default();
        self.apply_resolved_into(family, name, kind, &mut css);
        css
    }

    pub(super) fn apply_resolved_into(
        &self,
        family: &str,
        name: Option<&str>,
        kind: StylePart,
        css: &mut Css,
    ) {
        if let Some(def) = self.defaults.get(family) {
            apply_part(def, kind, css);
        }
        self.apply_chain_into(name, kind, css);
    }

    pub(super) fn apply_chain_into(&self, name: Option<&str>, kind: StylePart, css: &mut Css) {
        for style in self.style_chain(name) {
            apply_part(style, kind, css);
        }
    }

    pub(super) fn resolve_text_span(&self, name: Option<&str>) -> (Css, TextPos) {
        let mut css = Css::default();
        let mut pos = TextPos::Normal;
        if let Some(def) = self.defaults.get("text") {
            apply_part(def, StylePart::Text, &mut css);
            if let Some(p) = def.text_pos {
                pos = p;
            }
        }
        for style in self.style_chain(name) {
            apply_part(style, StylePart::Text, &mut css);
            if let Some(p) = style.text_pos {
                pos = p;
            }
        }
        (css, pos)
    }

    pub(super) fn resolve_graphic_paint(
        &self,
        pres_style: Option<&str>,
        draw_style: Option<&str>,
    ) -> ResolvedGraphicPaint {
        let mut out = ResolvedGraphicPaint::default();
        let mut apply = |gp: &GraphicPaint| {
            if let Some(fill) = &gp.fill {
                out.fill.clone_from(fill);
            }
            if let Some(stroke) = &gp.stroke {
                out.stroke.clone_from(stroke);
            }
            if let Some(w) = gp.stroke_width {
                out.stroke_width = w;
            }
            if let Some(d) = gp.stroke_dash {
                out.stroke_dash = d;
            }
        };
        if let Some(def) = self.defaults.get("presentation") {
            apply(&def.graphic_paint);
        }
        for st in self.style_chain(pres_style) {
            apply(&st.graphic_paint);
        }
        if let Some(def) = self.defaults.get("graphic") {
            apply(&def.graphic_paint);
        }
        for st in self.style_chain(draw_style) {
            apply(&st.graphic_paint);
        }
        out
    }

    pub(super) fn column_width(&self, name: &str) -> Option<f32> {
        self.by_name.get(name)?.col_width
    }

    pub(super) fn row_height(&self, name: &str) -> Option<f32> {
        self.by_name.get(name)?.row_height
    }

    pub(super) fn is_table_hidden(&self, style_name: Option<&str>) -> bool {
        self.style_chain(style_name)
            .into_iter()
            .filter_map(|s| s.table_hidden)
            .next_back()
            .unwrap_or(false)
    }

    pub(super) fn list_level(&self, name: Option<&str>, level: usize) -> Option<&ListLevelStyle> {
        let name = name?;
        let map = self.list_styles.get(name)?;
        map.get(&level).or_else(|| map.get(&1))
    }

    pub(super) fn is_ordered_list(&self, name: Option<&str>, level: usize) -> bool {
        self.list_level(name, level)
            .is_some_and(|lvl| lvl.is_ordered)
    }

    fn resolved_list_style_name<'a>(&'a self, style_name: Option<&'a str>) -> Option<&'a str> {
        self.style_chain(style_name)
            .into_iter()
            .filter_map(|s| s.list_style_name.as_deref())
            .next_back()
    }

    pub(super) fn resolved_data_style_name<'a>(
        &'a self,
        style_name: Option<&'a str>,
    ) -> Option<&'a str> {
        self.style_chain(style_name)
            .into_iter()
            .filter_map(|s| s.data_style_name.as_deref())
            .next_back()
    }

    pub(super) fn format_data_value(
        &self,
        cell_style_name: Option<&str>,
        val_type: &str,
        cell: Node<'_>,
    ) -> Option<String> {
        let ds_name = self.resolved_data_style_name(cell_style_name)?;
        let mut ds = self.data_styles.get(ds_name)?;
        match (val_type, &ds.kind) {
            ("float" | "currency" | "percentage", _) => {
                let mut val: f64 = attr_local(cell, "value")?.parse().ok()?;
                if val >= 0.0
                    && let Some(pos_name) = &ds.positive_style
                    && let Some(pos_ds) = self.data_styles.get(pos_name)
                {
                    ds = pos_ds;
                }
                if matches!(ds.kind, DataKind::Percentage) || val_type == "percentage" {
                    val *= 100.0;
                }
                let is_neg = val < 0.0;
                let has_explicit_minus = ds
                    .parts
                    .iter()
                    .any(|p| matches!(p, DataPart::Text(t) if t.contains('-')));
                let abs_val = val.abs();
                let mut out = String::new();
                if is_neg && !has_explicit_minus {
                    out.push('-');
                }
                let cell_cur = attr_local(cell, "currency");
                for part in &ds.parts {
                    match part {
                        DataPart::Text(t) => out.push_str(t),
                        DataPart::Number {
                            decimals,
                            min_int,
                            grouping,
                        } => {
                            out.push_str(&format_decimal(abs_val, *decimals, *min_int, *grouping));
                        }
                        DataPart::CurrencySymbol(sym) => {
                            let s = sym
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .or_else(|| cell_cur.map(currency_symbol))
                                .unwrap_or("");
                            out.push_str(s);
                        }
                        _ => {}
                    }
                }
                (!out.is_empty()).then_some(out)
            }
            ("date", DataKind::Date) => {
                let raw = attr_local(cell, "date-value")?;
                format_iso_date_with_style(raw, &ds.parts)
            }
            ("time", DataKind::Time) => {
                let raw = attr_local(cell, "time-value")?;
                format_iso_time_with_style(raw, &ds.parts)
            }
            _ => None,
        }
    }
}

fn parse_list_level(lvl: Node<'_>) -> Option<(usize, ListLevelStyle)> {
    let n = attr_local(lvl, "level")?.parse::<usize>().ok()?;
    let is_ordered = lvl.matches("list-level-style-number") || lvl.matches("outline-level-style");
    let num_format = attr_local(lvl, "num-format").map(str::to_owned);
    let num_prefix = attr_local(lvl, "num-prefix").unwrap_or("").to_owned();
    let num_suffix = attr_local(lvl, "num-suffix")
        .unwrap_or(if lvl.matches("list-level-style-number") {
            "."
        } else {
            ""
        })
        .to_owned();
    let start_value = attr_local(lvl, "start-value")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1);
    let display_levels = attr_local(lvl, "display-levels")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1);
    let bullet_char = attr_local(lvl, "bullet-char").map(str::to_owned);
    Some((
        n,
        ListLevelStyle {
            is_ordered,
            num_format,
            num_prefix,
            num_suffix,
            start_value,
            display_levels,
            bullet_char,
        },
    ))
}

fn parse_data_style(node: Node<'_>, kind: DataKind) -> OdfDataStyle {
    let mut parts = Vec::new();
    let mut positive_style = None;
    for child in node.elements() {
        match child.local_name() {
            "text" => parts.push(DataPart::Text(child.text())),
            "number" => {
                let decimals = attr_local(child, "decimal-places")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(12);
                let min_int = attr_local(child, "min-integer-digits")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .min(20);
                let grouping = attr_local(child, "grouping") == Some("true");
                parts.push(DataPart::Number {
                    decimals,
                    min_int,
                    grouping,
                });
            }
            "currency-symbol" => {
                let sym = child.text();
                let sym = (!sym.trim().is_empty()).then(|| sym.trim().to_owned());
                parts.push(DataPart::CurrencySymbol(sym));
            }
            "year" => {
                let short = attr_local(child, "style") != Some("long");
                parts.push(DataPart::Year { short });
            }
            "month" => {
                let short = attr_local(child, "style") != Some("long");
                let textual = attr_local(child, "textual") == Some("true");
                parts.push(DataPart::Month { short, textual });
            }
            "day" => {
                let short = attr_local(child, "style") != Some("long");
                parts.push(DataPart::Day { short });
            }
            "hours" => {
                let short = attr_local(child, "style") != Some("long");
                parts.push(DataPart::Hours { short });
            }
            "minutes" => {
                let short = attr_local(child, "style") != Some("long");
                parts.push(DataPart::Minutes { short });
            }
            "seconds" => {
                let decimals = attr_local(child, "decimal-places")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(6);
                parts.push(DataPart::Seconds { decimals });
            }
            "am-pm" => parts.push(DataPart::AmPm),
            "map" => {
                let cond = attr_local(child, "condition").unwrap_or("");
                if (cond.contains(">=0") || cond.contains(">0"))
                    && let Some(target) = attr_local(child, "apply-style-name")
                {
                    positive_style = Some(target.to_owned());
                }
            }
            _ => {}
        }
    }
    OdfDataStyle {
        kind,
        parts,
        positive_style,
    }
}

pub(super) fn currency_symbol(code: &str) -> &'static str {
    match code {
        "USD" => "$",
        "EUR" => "\u{20ac}",
        "GBP" => "\u{00a3}",
        "JPY" | "CNY" => "\u{00a5}",
        "KRW" => "\u{20a9}",
        _ => "",
    }
}

pub(super) fn format_decimal(
    abs_val: f64,
    decimals: usize,
    min_int: usize,
    grouping: bool,
) -> String {
    let formatted = format!("{abs_val:.decimals$}");
    let (int_part, frac_part) = formatted
        .split_once('.')
        .map_or((formatted.as_str(), None), |(i, f)| (i, Some(f)));
    let padded_int = if int_part.len() < min_int {
        format!("{}{int_part}", "0".repeat(min_int - int_part.len()))
    } else if min_int == 0 && int_part == "0" {
        String::new()
    } else {
        int_part.to_owned()
    };
    let grouped = if grouping && padded_int.len() > 3 {
        let mut g = String::with_capacity(padded_int.len() + padded_int.len() / 3);
        for (idx, ch) in padded_int.chars().enumerate() {
            if idx > 0 && (padded_int.len() - idx).is_multiple_of(3) {
                g.push(',');
            }
            g.push(ch);
        }
        g
    } else {
        padded_int
    };
    match frac_part {
        Some(f) if !f.is_empty() => format!("{grouped}.{f}"),
        _ => grouped,
    }
}

fn format_iso_date_with_style(raw: &str, parts: &[DataPart]) -> Option<String> {
    let (date_str, time_str) = raw.split_once('T').unwrap_or((raw, ""));
    let mut date_it = date_str.split('-');
    let year: i32 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;
    let (mut hour, mut min, mut sec) = (0_u32, 0_u32, 0.0_f64);
    if !time_str.is_empty() {
        let mut t_it = time_str.trim_end_matches('Z').split(':');
        hour = t_it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        min = t_it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        sec = t_it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    }
    let has_ampm = parts.iter().any(|p| matches!(p, DataPart::AmPm));
    let disp_hour = if has_ampm {
        match hour % 12 {
            0 => 12,
            h => h,
        }
    } else {
        hour
    };
    const MONTHS_SHORT: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const MONTHS_LONG: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let mut out = String::new();
    for part in parts {
        match part {
            DataPart::Text(t) => out.push_str(t),
            DataPart::Year { short } => {
                if *short {
                    let _ = write!(out, "{:02}", year.rem_euclid(100));
                } else {
                    let _ = write!(out, "{year:04}");
                }
            }
            DataPart::Month { short, textual } => {
                let idx = (month.saturating_sub(1) as usize).min(11);
                if *textual {
                    out.push_str(if *short {
                        MONTHS_SHORT[idx]
                    } else {
                        MONTHS_LONG[idx]
                    });
                } else if *short {
                    let _ = write!(out, "{month}");
                } else {
                    let _ = write!(out, "{month:02}");
                }
            }
            DataPart::Day { short } => {
                if *short {
                    let _ = write!(out, "{day}");
                } else {
                    let _ = write!(out, "{day:02}");
                }
            }
            DataPart::Hours { short } => {
                if *short {
                    let _ = write!(out, "{disp_hour}");
                } else {
                    let _ = write!(out, "{disp_hour:02}");
                }
            }
            DataPart::Minutes { short } => {
                if *short {
                    let _ = write!(out, "{min}");
                } else {
                    let _ = write!(out, "{min:02}");
                }
            }
            DataPart::Seconds { decimals } => {
                if *decimals == 0 {
                    let _ = write!(out, "{:02}", sec.round() as u32);
                } else {
                    let _ = write!(out, "{sec:0width$.decimals$}", width = decimals + 3);
                }
            }
            DataPart::AmPm => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            _ => {}
        }
    }
    (!out.is_empty()).then_some(out)
}

fn format_iso_time_with_style(raw: &str, parts: &[DataPart]) -> Option<String> {
    let (hour, min, sec) = parse_odf_duration(raw)?;
    let has_ampm = parts.iter().any(|p| matches!(p, DataPart::AmPm));
    let disp_hour = if has_ampm {
        match hour % 12 {
            0 => 12,
            h => h,
        }
    } else {
        hour
    };
    let mut out = String::new();
    for part in parts {
        match part {
            DataPart::Text(t) => out.push_str(t),
            DataPart::Hours { short } => {
                if *short {
                    let _ = write!(out, "{disp_hour}");
                } else {
                    let _ = write!(out, "{disp_hour:02}");
                }
            }
            DataPart::Minutes { short } => {
                if *short {
                    let _ = write!(out, "{min}");
                } else {
                    let _ = write!(out, "{min:02}");
                }
            }
            DataPart::Seconds { decimals } => {
                if *decimals == 0 {
                    let _ = write!(out, "{:02}", sec.round() as u32);
                } else {
                    let _ = write!(out, "{sec:0width$.decimals$}", width = decimals + 3);
                }
            }
            DataPart::AmPm => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            _ => {}
        }
    }
    (!out.is_empty()).then_some(out)
}

pub(super) fn parse_odf_duration(raw: &str) -> Option<(u32, u32, f64)> {
    if let Some(rest) = raw.strip_prefix("PT") {
        let (mut h, mut m, mut s) = (0_u32, 0_u32, 0.0_f64);
        let mut buf = String::new();
        for ch in rest.chars() {
            match ch {
                'H' => {
                    h = buf.parse().ok()?;
                    buf.clear();
                }
                'M' => {
                    m = buf.parse().ok()?;
                    buf.clear();
                }
                'S' => {
                    s = buf.parse().ok()?;
                    buf.clear();
                }
                _ => buf.push(ch),
            }
        }
        return Some((h, m, s));
    }
    let mut it = raw.split(':');
    let h: u32 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let s: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    Some((h, m, s))
}

#[derive(Debug, Clone, Copy)]
pub(super) enum StylePart {
    Text,
    Paragraph,
    Cell,
    Graphic,
    GraphicAndText,
}

fn apply_part(style: &OdfStyle, part: StylePart, css: &mut Css) {
    let entries = match part {
        StylePart::Text => &style.text_css,
        StylePart::Paragraph => {
            for (k, v) in &style.para_css {
                css.set(k, v);
            }
            &style.text_css
        }
        StylePart::Cell => {
            for (k, v) in &style.cell_css {
                css.set(k, v);
            }
            &style.text_css
        }
        StylePart::Graphic => &style.graphic_css,
        StylePart::GraphicAndText => {
            for (k, v) in &style.graphic_css {
                css.set(k, v);
            }
            for (k, v) in &style.para_css {
                css.set(k, v);
            }
            &style.text_css
        }
    };
    for (k, v) in entries {
        css.set(k, v);
    }
}

fn parse_text_position(raw: &str) -> Option<TextPos> {
    let mut parts = raw.split_whitespace();
    let first = parts.next()?;
    let scale = parts
        .next()
        .and_then(|s| s.strip_suffix('%'))
        .and_then(|v| v.parse::<f32>().ok())
        .map(|p| (p / 100.0).clamp(0.1, 2.0))
        .unwrap_or(0.75);
    if first.eq_ignore_ascii_case("super") || first.starts_with("super") {
        return Some(TextPos::Super(scale));
    }
    if first.eq_ignore_ascii_case("sub") || first.starts_with("sub") {
        return Some(TextPos::Sub(scale));
    }
    let pct: f32 = first.strip_suffix('%')?.parse().ok()?;
    if pct > 0.5 {
        Some(TextPos::Super(scale))
    } else if pct < -0.5 {
        Some(TextPos::Sub(scale))
    } else {
        Some(TextPos::Normal)
    }
}

fn parse_odf_style(node: Node<'_>) -> OdfStyle {
    let mut style = OdfStyle {
        parent: attr_local(node, "parent-style-name").map(str::to_owned),
        list_style_name: attr_local(node, "list-style-name").map(str::to_owned),
        data_style_name: attr_local(node, "data-style-name").map(str::to_owned),
        ..OdfStyle::default()
    };

    if let Some(tp) = node.child("text-properties") {
        if let Some(f) = attr_local(tp, "font-family").or_else(|| attr_local(tp, "font-name")) {
            style
                .text_css
                .push(("font-family".to_owned(), font_family(f)));
        }
        if let Some(sz) = attr_local(tp, "font-size").and_then(length) {
            style
                .text_css
                .push(("font-size".to_owned(), Pt(sz).to_string()));
        }
        if let Some(w) = attr_local(tp, "font-weight") {
            style
                .text_css
                .push(("font-weight".to_owned(), w.to_owned()));
        }
        if let Some(s) = attr_local(tp, "font-style") {
            style.text_css.push(("font-style".to_owned(), s.to_owned()));
        }
        if let Some(c) = attr_local(tp, "color") {
            style.text_css.push(("color".to_owned(), c.to_owned()));
        }
        if let Some(bg) = attr_local(tp, "background-color").filter(|v| *v != "transparent") {
            style
                .text_css
                .push(("background-color".to_owned(), bg.to_owned()));
        }
        let underline = attr_local(tp, "text-underline-style").is_some_and(|v| v != "none");
        let strike = attr_local(tp, "text-line-through-style").is_some_and(|v| v != "none");
        match (underline, strike) {
            (true, true) => style.text_css.push((
                "text-decoration-line".to_owned(),
                "underline line-through".to_owned(),
            )),
            (true, false) => style
                .text_css
                .push(("text-decoration-line".to_owned(), "underline".to_owned())),
            (false, true) => style
                .text_css
                .push(("text-decoration-line".to_owned(), "line-through".to_owned())),
            (false, false) => {}
        }
        if let Some(pos) = attr_local(tp, "text-position").and_then(parse_text_position) {
            style.text_pos = Some(pos);
        }
    }

    if let Some(pp) = node.child("paragraph-properties") {
        if let Some(align) = attr_local(pp, "text-align") {
            let mapped = match align {
                "start" => "left",
                "end" => "right",
                other => other,
            };
            style
                .para_css
                .push(("text-align".to_owned(), mapped.to_owned()));
        }
        for (odf, css_prop) in [
            ("margin-top", "margin-top"),
            ("margin-bottom", "margin-bottom"),
            ("margin-left", "margin-left"),
            ("margin-right", "margin-right"),
            ("text-indent", "text-indent"),
        ] {
            if let Some(pt) = attr_local(pp, odf).and_then(length) {
                style
                    .para_css
                    .push((css_prop.to_owned(), Pt(pt).to_string()));
            }
        }
        if let Some(bg) = attr_local(pp, "background-color").filter(|v| *v != "transparent") {
            style
                .para_css
                .push(("background-color".to_owned(), bg.to_owned()));
        }
        if attr_local(pp, "break-before") == Some("page") {
            style
                .para_css
                .push(("break-before".to_owned(), "page".to_owned()));
        }
        if attr_local(pp, "keep-with-next") == Some("always") {
            style
                .para_css
                .push(("break-after".to_owned(), "avoid".to_owned()));
        }
        if attr_local(pp, "writing-mode").is_some_and(|m| m.starts_with("rl")) {
            style
                .para_css
                .push(("direction".to_owned(), "rtl".to_owned()));
        }
    }

    if let Some(cp) = node.child("table-cell-properties") {
        if let Some(bg) = attr_local(cp, "background-color").filter(|v| *v != "transparent") {
            style
                .cell_css
                .push(("background-color".to_owned(), bg.to_owned()));
        }
        for side in [
            "border",
            "border-top",
            "border-bottom",
            "border-left",
            "border-right",
        ] {
            if let Some(b) = attr_local(cp, side) {
                style.cell_css.push((side.to_owned(), b.to_owned()));
            }
        }
        if let Some(va) = attr_local(cp, "vertical-align") {
            let mapped = match va {
                "middle" => "middle",
                "bottom" => "bottom",
                _ => "top",
            };
            style
                .cell_css
                .push(("vertical-align".to_owned(), mapped.to_owned()));
        }
        if attr_local(cp, "wrap-option") == Some("wrap") {
            style
                .cell_css
                .push(("white-space".to_owned(), "pre-wrap".to_owned()));
        }
    }

    if let Some(colp) = node.child("table-column-properties") {
        style.col_width = attr_local(colp, "column-width").and_then(length);
    }
    if let Some(rowp) = node.child("table-row-properties") {
        style.row_height = attr_local(rowp, "row-height")
            .or_else(|| attr_local(rowp, "min-row-height"))
            .and_then(length);
    }
    if let Some(tblp) = node.child("table-properties")
        && let Some(disp) = attr_local(tblp, "display")
    {
        style.table_hidden = Some(disp == "false");
    }

    if let Some(gp) = node.child("graphic-properties") {
        match attr_local(gp, "fill") {
            Some("none") => {
                style.graphic_paint.fill = Some(None);
                style
                    .graphic_css
                    .push(("background-color".to_owned(), "transparent".to_owned()));
            }
            _ => {
                if let Some(c) = attr_local(gp, "fill-color") {
                    style.graphic_paint.fill = Some(Some(c.to_owned()));
                    style
                        .graphic_css
                        .push(("background-color".to_owned(), c.to_owned()));
                }
            }
        }
        let stroke_mode = attr_local(gp, "stroke");
        if stroke_mode == Some("none") {
            style.graphic_paint.stroke = Some(None);
            style
                .graphic_css
                .push(("border".to_owned(), "none".to_owned()));
        } else {
            let stroke_color = attr_local(gp, "stroke-color");
            if let Some(w) = attr_local(gp, "stroke-width").and_then(length) {
                style.graphic_paint.stroke_width = Some(w.clamp(0.5, 12.0));
            }
            if let Some(sm) = stroke_mode {
                style.graphic_paint.stroke_dash = Some(sm == "dash");
            }
            if stroke_color.is_some() || matches!(stroke_mode, Some("solid" | "dash")) {
                let c = stroke_color.unwrap_or("#000000");
                style.graphic_paint.stroke = Some(Some(c.to_owned()));
                let w = style.graphic_paint.stroke_width.unwrap_or(0.75);
                let line_kind = if stroke_mode == Some("dash") {
                    "dashed"
                } else {
                    "solid"
                };
                style
                    .graphic_css
                    .push(("border".to_owned(), format!("{} {line_kind} {c}", Pt(w))));
            }
        }
        if let Some(ha) = attr_local(gp, "textarea-horizontal-align") {
            let mapped = match ha {
                "center" => Some("center"),
                "right" | "end" => Some("right"),
                "justify" => Some("justify"),
                "left" | "start" => Some("left"),
                _ => None,
            };
            if let Some(m) = mapped {
                style.para_css.push(("text-align".to_owned(), m.to_owned()));
            }
        }
        for (odf, css_prop) in [
            ("padding", "padding"),
            ("padding-top", "padding-top"),
            ("padding-bottom", "padding-bottom"),
            ("padding-left", "padding-left"),
            ("padding-right", "padding-right"),
        ] {
            if let Some(pt) = attr_local(gp, odf).and_then(length) {
                style
                    .graphic_css
                    .push((css_prop.to_owned(), Pt(pt).to_string()));
            }
        }
    }

    style
}

fn parse_page_layout(node: Node<'_>) -> OdfPageLayout {
    let mut layout = OdfPageLayout::default();
    let Some(pr) = node.child("page-layout-properties") else {
        return layout;
    };
    if let Some(w) = attr_local(pr, "page-width").and_then(length) {
        layout.width = w.clamp(72.0, 14_400.0);
    }
    if let Some(h) = attr_local(pr, "page-height").and_then(length) {
        layout.height = h.clamp(72.0, 14_400.0);
    }
    if let Some(m) = attr_local(pr, "margin").and_then(length) {
        layout.margin_top = m;
        layout.margin_right = m;
        layout.margin_bottom = m;
        layout.margin_left = m;
    }
    if let Some(v) = attr_local(pr, "margin-top").and_then(length) {
        layout.margin_top = v;
    }
    if let Some(v) = attr_local(pr, "margin-right").and_then(length) {
        layout.margin_right = v;
    }
    if let Some(v) = attr_local(pr, "margin-bottom").and_then(length) {
        layout.margin_bottom = v;
    }
    if let Some(v) = attr_local(pr, "margin-left").and_then(length) {
        layout.margin_left = v;
    }
    layout
}

fn build_page_css(styles_root: Option<Node<'_>>, styles: &OdfStyles) -> String {
    let master = styles_root
        .and_then(|r| r.child("master-styles"))
        .and_then(|m| m.child("master-page"));
    let layout = master
        .and_then(|m| attr_local(m, "page-layout-name"))
        .and_then(|name| styles.page_layouts.get(name))
        .or_else(|| styles.page_layouts.values().next())
        .cloned()
        .unwrap_or_default();

    let mut css = format!(
        "@page {{ size: {} {}; margin: {} {} {} {};",
        Pt(layout.width),
        Pt(layout.height),
        Pt(layout.margin_top),
        Pt(layout.margin_right),
        Pt(layout.margin_bottom),
        Pt(layout.margin_left)
    );
    let mut extra_rules = String::new();
    if let Some(mp) = master {
        write_running_box(&mut css, "@top-center", mp.child("header"));
        write_running_box(&mut css, "@bottom-center", mp.child("footer"));

        let hdr_left = mp.child("header-left");
        let ftr_left = mp.child("footer-left");
        if hdr_left.is_some() || ftr_left.is_some() {
            let mut left_boxes = String::new();
            write_running_box(&mut left_boxes, "@top-center", hdr_left);
            write_running_box(&mut left_boxes, "@bottom-center", ftr_left);
            if !left_boxes.is_empty() {
                let _ = write!(extra_rules, " @page :left {{{left_boxes} }}");
            }
        }

        let hdr_first = mp.child("header-first");
        let ftr_first = mp.child("footer-first");
        if hdr_first.is_some() || ftr_first.is_some() {
            let mut first_boxes = String::new();
            write_running_box(&mut first_boxes, "@top-center", hdr_first);
            write_running_box(&mut first_boxes, "@bottom-center", ftr_first);
            if !first_boxes.is_empty() {
                let _ = write!(extra_rules, " @page :first {{{first_boxes} }}");
            }
        }
    }
    css.push_str(" }");
    css.push_str(&extra_rules);
    css
}

fn write_running_box(out: &mut String, margin_box: &str, node: Option<Node<'_>>) {
    let Some(node) = node else {
        return;
    };
    if attr_local(node, "display") == Some("false") {
        let _ = write!(out, " {margin_box} {{ content: none; }}");
        return;
    }
    if let Some(expr) = odf_running_content(node) {
        let _ = write!(out, " {margin_box} {{ content: {expr}; font-size: 9pt; }}");
    }
}

/// Converts an ODF running header/footer node into a CSS `content` value, turning
/// `<text:page-number>` and `<text:page-count>` into live `counter(page)` / `counter(pages)`.
fn odf_running_content(node: Node<'_>) -> Option<String> {
    #[derive(Debug)]
    enum Piece {
        Literal(String),
        Counter(&'static str, Option<&'static str>),
    }

    fn collect(cur: Node<'_>, pieces: &mut Vec<Piece>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in cur.children() {
            match child.kind() {
                NodeKind::Text | NodeKind::CData => {
                    push_literal(pieces, child.value().unwrap_or_default());
                }
                NodeKind::Element => match child.local_name() {
                    "page-number" => {
                        pieces.push(Piece::Counter("page", counter_style_attr(child)));
                    }
                    "page-count" => {
                        pieces.push(Piece::Counter("pages", counter_style_attr(child)));
                    }
                    "annotation" | "tracked-changes" => {}
                    "tab" => push_literal(pieces, "   "),
                    "s" => push_literal(pieces, " "),
                    "line-break" => push_literal(pieces, " "),
                    "p" | "h" => {
                        if !pieces.is_empty() {
                            push_literal(pieces, " ");
                        }
                        collect(child, pieces, depth + 1);
                    }
                    _ => collect(child, pieces, depth + 1),
                },
                _ => {}
            }
        }
    }

    fn push_literal(pieces: &mut Vec<Piece>, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(Piece::Literal(buf)) = pieces.last_mut() {
            buf.push_str(text);
        } else {
            pieces.push(Piece::Literal(text.to_owned()));
        }
    }

    fn counter_style_attr(node: Node<'_>) -> Option<&'static str> {
        match attr_local(node, "num-format")? {
            "i" => Some("lower-roman"),
            "I" => Some("upper-roman"),
            "a" => Some("lower-alpha"),
            "A" => Some("upper-alpha"),
            _ => None,
        }
    }

    let mut pieces = Vec::new();
    collect(node, &mut pieces, 0);

    let mut parts = Vec::new();
    let total = pieces.len();
    for (idx, piece) in pieces.into_iter().enumerate() {
        match piece {
            Piece::Literal(raw) => {
                let mut clean = squeeze(&raw);
                if clean.is_empty() {
                    if idx > 0 && idx + 1 < total && raw.chars().any(char::is_whitespace) {
                        parts.push("\" \"".to_owned());
                    }
                    continue;
                }
                if idx > 0 && raw.starts_with(char::is_whitespace) {
                    clean.insert(0, ' ');
                }
                if idx + 1 < total && raw.ends_with(char::is_whitespace) {
                    clean.push(' ');
                }
                let esc = clean.replace('\\', "\\\\").replace('"', "\\\"");
                parts.push(format!("\"{esc}\""));
            }
            Piece::Counter(name, Some(style)) => {
                parts.push(format!("counter({name}, {style})"));
            }
            Piece::Counter(name, None) => {
                parts.push(format!("counter({name})"));
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

// ---------------------------------------------------------------------------
// Tracked Changes (`<text:tracked-changes>`)
// ---------------------------------------------------------------------------

enum ChangeKind<'doc> {
    Insertion,
    Deletion(Vec<Node<'doc>>),
    Format,
}

fn collect_change_regions(text_body: Node<'_>) -> HashMap<String, ChangeKind<'_>> {
    let mut map = HashMap::new();
    let Some(tc) = text_body.child("tracked-changes") else {
        return map;
    };
    for region in tc.elements().filter(|n| n.matches("changed-region")) {
        let Some(id) = attr_local(region, "id") else {
            continue;
        };
        if let Some(del) = region.child("deletion") {
            let deleted_blocks: Vec<Node<'_>> = del
                .elements()
                .filter(|n| !n.matches("change-info"))
                .collect();
            map.insert(id.to_owned(), ChangeKind::Deletion(deleted_blocks));
        } else if region.child("insertion").is_some() {
            map.insert(id.to_owned(), ChangeKind::Insertion);
        } else if region.child("format-change").is_some() {
            map.insert(id.to_owned(), ChangeKind::Format);
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Shared ODF Drawing / Enhanced-Geometry SVG Helpers (used by ODT & ODP)
// ---------------------------------------------------------------------------

/// Extracts `(presentation_style, draw_style, text_style)` attributes from an ODF shape/frame.
pub(super) fn odf_shape_style_names<'a>(
    node: Node<'a>,
) -> (Option<&'a str>, Option<&'a str>, Option<&'a str>) {
    let mut pres = None;
    let mut draw = None;
    for attr in node.attributes() {
        if attr.local_name() == "style-name" {
            if attr.name().starts_with("presentation:") {
                pres = Some(attr.value());
            } else {
                draw = Some(attr.value());
            }
        }
    }
    let text = attr_local(node, "text-style-name");
    (pres, draw, text)
}

/// Generates an `<svg>` vector representation for an ODF shape (`path`, `polygon`, `polyline`,
/// `connector`, `regular-polygon`, or `custom-shape` with `enhanced-geometry`).
pub(super) fn render_odf_vector_svg(shape: Node<'_>, styles: &OdfStyles) -> Option<String> {
    let (pres_style, draw_style, _) = odf_shape_style_names(shape);
    let paint = styles.resolve_graphic_paint(pres_style, draw_style);
    let fill_attr = paint.fill.as_deref().unwrap_or("none");
    let stroke_attr = paint.stroke.as_deref().unwrap_or("none");
    let sw = paint.stroke_width;
    let dash_attr = if paint.stroke_dash {
        " stroke-dasharray=\"4 3\""
    } else {
        ""
    };
    let box_w = attr_local(shape, "width")
        .and_then(length)
        .unwrap_or(72.0)
        .max(1.0);
    let box_h = attr_local(shape, "height")
        .and_then(length)
        .unwrap_or(72.0)
        .max(1.0);

    match shape.local_name() {
        "path" => {
            let d = attr_local(shape, "d")?.trim();
            if d.is_empty() {
                return None;
            }
            let vb = parse_viewbox(attr_local(shape, "viewBox"), box_w, box_h);
            Some(format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{vb}\" width=\"100%\" height=\"100%\" preserveAspectRatio=\"none\"><path d=\"{}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"{sw:.2}\" vector-effect=\"non-scaling-stroke\"{dash_attr}/></svg>",
                escape_attribute(d),
                escape_attribute(fill_attr),
                escape_attribute(stroke_attr),
            ))
        }
        "polygon" | "polyline" => {
            let pts = attr_local(shape, "points")?.trim();
            if pts.is_empty() {
                return None;
            }
            let vb = parse_viewbox(attr_local(shape, "viewBox"), box_w, box_h);
            let tag = shape.local_name();
            let eff_fill = if tag == "polyline" { "none" } else { fill_attr };
            Some(format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{vb}\" width=\"100%\" height=\"100%\" preserveAspectRatio=\"none\"><{tag} points=\"{}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"{sw:.2}\" vector-effect=\"non-scaling-stroke\"{dash_attr}/></svg>",
                escape_attribute(pts),
                escape_attribute(eff_fill),
                escape_attribute(stroke_attr),
            ))
        }
        "connector" => {
            if let Some(d) = attr_local(shape, "d")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let vb = parse_viewbox(attr_local(shape, "viewBox"), box_w, box_h);
                let stroke = if stroke_attr == "none" {
                    "#000000"
                } else {
                    stroke_attr
                };
                return Some(format!(
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{vb}\" width=\"100%\" height=\"100%\" preserveAspectRatio=\"none\"><path d=\"{}\" fill=\"none\" stroke=\"{}\" stroke-width=\"{sw:.2}\" vector-effect=\"non-scaling-stroke\"{dash_attr}/></svg>",
                    escape_attribute(d),
                    escape_attribute(stroke),
                ));
            }
            let x1 = attr_local(shape, "x1").and_then(length)?;
            let y1 = attr_local(shape, "y1").and_then(length)?;
            let x2 = attr_local(shape, "x2").and_then(length)?;
            let y2 = attr_local(shape, "y2").and_then(length)?;
            let min_x = x1.min(x2);
            let min_y = y1.min(y2);
            let w = (x1 - x2).abs().max(1.0);
            let h = (y1 - y2).abs().max(1.0);
            let stroke = if stroke_attr == "none" {
                "#000000"
            } else {
                stroke_attr
            };
            Some(format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w:.1} {h:.1}\" width=\"100%\" height=\"100%\" preserveAspectRatio=\"none\"><line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"{sw:.2}\"{dash_attr}/></svg>",
                x1 - min_x,
                y1 - min_y,
                x2 - min_x,
                y2 - min_y,
                escape_attribute(stroke),
            ))
        }
        "regular-polygon" => {
            let corners = attr_local(shape, "corners")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(5)
                .clamp(3, 128);
            let concave = attr_local(shape, "concave") == Some("true");
            let sharpness = attr_local(shape, "sharpness")
                .and_then(number)
                .map_or(0.4, |p| (1.0 - p / 100.0).clamp(0.1, 0.95));
            let total = if concave { corners * 2 } else { corners };
            let (cx, cy, rx, ry) = (box_w * 0.5, box_h * 0.5, box_w * 0.5, box_h * 0.5);
            let mut pts = String::new();
            for i in 0..total {
                let angle = -std::f32::consts::FRAC_PI_2 + (i as f32 / total as f32) * TAU;
                let r_scale = if concave && i % 2 == 1 {
                    sharpness
                } else {
                    1.0
                };
                let px = cx + rx * r_scale * angle.cos();
                let py = cy + ry * r_scale * angle.sin();
                if !pts.is_empty() {
                    pts.push(' ');
                }
                let _ = write!(pts, "{px:.2},{py:.2}");
            }
            Some(format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {box_w:.1} {box_h:.1}\" width=\"100%\" height=\"100%\" preserveAspectRatio=\"none\"><polygon points=\"{pts}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"{sw:.2}\" vector-effect=\"non-scaling-stroke\"{dash_attr}/></svg>",
                escape_attribute(fill_attr),
                escape_attribute(stroke_attr),
            ))
        }
        "custom-shape" => {
            let geom = shape.child("enhanced-geometry")?;
            let (vb, paths) = enhanced_geometry_paths(geom, box_w, box_h)?;
            let mut svg = format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{vb}\" width=\"100%\" height=\"100%\" preserveAspectRatio=\"none\">"
            );
            for (d, allow_fill, allow_stroke) in paths {
                let f = if allow_fill { fill_attr } else { "none" };
                let s = if allow_stroke { stroke_attr } else { "none" };
                let _ = write!(
                    svg,
                    "<path d=\"{}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"{sw:.2}\" vector-effect=\"non-scaling-stroke\"{dash_attr}/>",
                    escape_attribute(&d),
                    escape_attribute(f),
                    escape_attribute(s),
                );
            }
            svg.push_str("</svg>");
            Some(svg)
        }
        _ => None,
    }
}

fn parse_viewbox(attr: Option<&str>, fallback_w: f32, fallback_h: f32) -> String {
    if let Some(raw) = attr {
        let nums = numbers(raw);
        if let [x, y, w, h, ..] = *nums.as_slice()
            && w > 0.0
            && h > 0.0
        {
            return format!("{x} {y} {w} {h}");
        }
    }
    format!("0 0 {fallback_w:.1} {fallback_h:.1}")
}

type SubPath = (String, bool, bool);

fn enhanced_geometry_paths(
    geom: Node<'_>,
    box_w: f32,
    box_h: f32,
) -> Option<(String, Vec<SubPath>)> {
    let vb_nums = attr_local(geom, "viewBox").map(numbers).unwrap_or_default();
    let (vx, vy, vw, vh) = match *vb_nums.as_slice() {
        [x, y, w, h, ..] if w > 0.0 && h > 0.0 => (x, y, w, h),
        _ => (0.0, 0.0, 21_600.0, 21_600.0),
    };
    let vb = format!("{vx} {vy} {vw} {vh}");

    let modifiers: Vec<f64> = attr_local(geom, "modifiers")
        .map(|m| numbers(m).into_iter().map(f64::from).collect())
        .unwrap_or_default();
    let mut equations: HashMap<String, String> = HashMap::new();
    for eq in geom.elements().filter(|n| n.matches("equation")) {
        if let (Some(name), Some(formula)) = (attr_local(eq, "name"), attr_local(eq, "formula")) {
            equations.insert(name.trim().to_owned(), formula.trim().to_owned());
        }
    }
    let env = FormulaEnv {
        modifiers: &modifiers,
        equations: &equations,
        left: f64::from(vx),
        top: f64::from(vy),
        right: f64::from(vx + vw),
        bottom: f64::from(vy + vh),
        width: f64::from(vw),
        height: f64::from(vh),
        logwidth: f64::from(box_w) * 35.277,
        logheight: f64::from(box_h) * 35.277,
    };

    if let Some(ep) = attr_local(geom, "enhanced-path")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let subpaths = translate_enhanced_path(ep, &env);
        if !subpaths.is_empty() {
            return Some((vb, subpaths));
        }
    }

    let preset = attr_local(geom, "type").unwrap_or("rectangle");
    let d = match preset {
        "ellipse" | "circle" => {
            let (cx, cy, rx, ry) = (vx + vw * 0.5, vy + vh * 0.5, vw * 0.5, vh * 0.5);
            format!(
                "M {} {cy} A {rx} {ry} 0 1 0 {} {cy} A {rx} {ry} 0 1 0 {} {cy} Z",
                cx - rx,
                cx + rx,
                cx - rx
            )
        }
        "round-rectangle" => {
            let r = vw.min(vh) * 0.15;
            let (x0, y0, x1, y1) = (vx, vy, vx + vw, vy + vh);
            format!(
                "M {} {y0} L {} {y0} Q {x1} {y0} {x1} {} L {x1} {} Q {x1} {y1} {} {y1} L {} {y1} Q {x0} {y1} {x0} {} L {x0} {} Q {x0} {y0} {} {y0} Z",
                x0 + r,
                x1 - r,
                y0 + r,
                y1 - r,
                x1 - r,
                x0 + r,
                y1 - r,
                y0 + r,
                x0 + r
            )
        }
        "diamond" => {
            let (mx, my) = (vx + vw * 0.5, vy + vh * 0.5);
            format!(
                "M {mx} {vy} L {} {my} L {mx} {} L {vx} {my} Z",
                vx + vw,
                vy + vh
            )
        }
        "isosceles-triangle" | "triangle" => {
            format!(
                "M {} {vy} L {} {} L {vx} {} Z",
                vx + vw * 0.5,
                vx + vw,
                vy + vh,
                vy + vh
            )
        }
        "right-triangle" => {
            format!("M {vx} {vy} L {} {} L {vx} {} Z", vx + vw, vy + vh, vy + vh)
        }
        "parallelogram" => {
            let off = vw * 0.2;
            format!(
                "M {} {vy} L {} {vy} L {} {} L {vx} {} Z",
                vx + off,
                vx + vw,
                vx + vw - off,
                vy + vh,
                vy + vh
            )
        }
        "trapezoid" => {
            let off = vw * 0.2;
            format!(
                "M {} {vy} L {} {vy} L {} {} L {vx} {} Z",
                vx + off,
                vx + vw - off,
                vx + vw,
                vy + vh,
                vy + vh
            )
        }
        "hexagon" => {
            let off = vw * 0.25;
            let my = vy + vh * 0.5;
            format!(
                "M {} {vy} L {} {vy} L {} {my} L {} {} L {} {} L {vx} {my} Z",
                vx + off,
                vx + vw - off,
                vx + vw,
                vx + vw - off,
                vy + vh,
                vx + off,
                vy + vh
            )
        }
        "right-arrow" => {
            let (y1, y2, x_shaft) = (vy + vh * 0.25, vy + vh * 0.75, vx + vw * 0.65);
            format!(
                "M {vx} {y1} L {x_shaft} {y1} L {x_shaft} {vy} L {} {} L {x_shaft} {} L {x_shaft} {y2} L {vx} {y2} Z",
                vx + vw,
                vy + vh * 0.5,
                vy + vh
            )
        }
        "left-arrow" => {
            let (y1, y2, x_shaft) = (vy + vh * 0.25, vy + vh * 0.75, vx + vw * 0.35);
            format!(
                "M {} {y1} L {x_shaft} {y1} L {x_shaft} {vy} L {vx} {} L {x_shaft} {} L {x_shaft} {y2} L {} {y2} Z",
                vx + vw,
                vy + vh * 0.5,
                vy + vh,
                vx + vw
            )
        }
        "non-primitive" => return None,
        _ => format!(
            "M {vx} {vy} L {} {vy} L {} {} L {vx} {} Z",
            vx + vw,
            vx + vw,
            vy + vh,
            vy + vh
        ),
    };
    Some((vb, vec![(d, true, true)]))
}

struct FormulaEnv<'a> {
    modifiers: &'a [f64],
    equations: &'a HashMap<String, String>,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    width: f64,
    height: f64,
    logwidth: f64,
    logheight: f64,
}

impl FormulaEnv<'_> {
    fn resolve_param(&self, token: &str) -> Option<f64> {
        let mut cache = HashMap::new();
        self.eval_token(token, &mut cache, 0)
    }

    fn eval_token(
        &self,
        token: &str,
        cache: &mut HashMap<String, f64>,
        depth: usize,
    ) -> Option<f64> {
        if depth > 24 {
            return Some(0.0);
        }
        if let Some(rest) = token.strip_prefix('$') {
            let idx: usize = rest.parse().ok()?;
            return Some(self.modifiers.get(idx).copied().unwrap_or(0.0));
        }
        if let Some(name) = token.strip_prefix('?') {
            if let Some(&v) = cache.get(name) {
                return Some(v);
            }
            let formula = self.equations.get(name)?;
            let val = eval_odf_expr(formula, self, cache, depth + 1).unwrap_or(0.0);
            cache.insert(name.to_owned(), val);
            return Some(val);
        }
        token.parse::<f64>().ok().filter(|v| v.is_finite())
    }
}

fn eval_odf_expr(
    expr: &str,
    env: &FormulaEnv<'_>,
    cache: &mut HashMap<String, f64>,
    depth: usize,
) -> Option<f64> {
    struct ExprParser<'s, 'e> {
        src: &'s [u8],
        pos: usize,
        env: &'e FormulaEnv<'e>,
        cache: &'e mut HashMap<String, f64>,
        depth: usize,
    }

    impl ExprParser<'_, '_> {
        fn skip_ws(&mut self) {
            while self.src.get(self.pos).is_some_and(u8::is_ascii_whitespace) {
                self.pos += 1;
            }
        }

        fn parse_sum(&mut self) -> Option<f64> {
            let mut v = self.parse_term()?;
            loop {
                self.skip_ws();
                match self.src.get(self.pos) {
                    Some(b'+') => {
                        self.pos += 1;
                        v += self.parse_term()?;
                    }
                    Some(b'-') => {
                        self.pos += 1;
                        v -= self.parse_term()?;
                    }
                    _ => break,
                }
            }
            Some(v)
        }

        fn parse_term(&mut self) -> Option<f64> {
            let mut v = self.parse_unary()?;
            loop {
                self.skip_ws();
                match self.src.get(self.pos) {
                    Some(b'*') => {
                        self.pos += 1;
                        v *= self.parse_unary()?;
                    }
                    Some(b'/') => {
                        self.pos += 1;
                        let d = self.parse_unary()?;
                        v = if d.abs() > 1e-12 { v / d } else { 0.0 };
                    }
                    _ => break,
                }
            }
            Some(v)
        }

        fn parse_unary(&mut self) -> Option<f64> {
            self.skip_ws();
            match self.src.get(self.pos) {
                Some(b'-') => {
                    self.pos += 1;
                    self.parse_unary().map(|v| -v)
                }
                Some(b'+') => {
                    self.pos += 1;
                    self.parse_unary()
                }
                _ => self.parse_atom(),
            }
        }

        fn parse_atom(&mut self) -> Option<f64> {
            self.skip_ws();
            let b = *self.src.get(self.pos)?;
            if b == b'(' {
                self.pos += 1;
                let v = self.parse_sum()?;
                self.skip_ws();
                if self.src.get(self.pos) == Some(&b')') {
                    self.pos += 1;
                }
                return Some(v);
            }
            if b == b'$' || b == b'?' {
                let start = self.pos;
                self.pos += 1;
                while self
                    .src
                    .get(self.pos)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                {
                    self.pos += 1;
                }
                let tok = std::str::from_utf8(&self.src[start..self.pos]).ok()?;
                return self.env.eval_token(tok, self.cache, self.depth);
            }
            if b.is_ascii_digit() || b == b'.' {
                let start = self.pos;
                while self
                    .src
                    .get(self.pos)
                    .is_some_and(|c| c.is_ascii_digit() || matches!(*c, b'.' | b'e' | b'E'))
                {
                    let is_exp = matches!(self.src[self.pos], b'e' | b'E');
                    self.pos += 1;
                    if is_exp && matches!(self.src.get(self.pos), Some(b'+' | b'-')) {
                        self.pos += 1;
                    }
                }
                return std::str::from_utf8(&self.src[start..self.pos])
                    .ok()?
                    .parse()
                    .ok();
            }
            if b.is_ascii_alphabetic() {
                let start = self.pos;
                while self
                    .src
                    .get(self.pos)
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                {
                    self.pos += 1;
                }
                let ident = std::str::from_utf8(&self.src[start..self.pos])
                    .ok()?
                    .to_ascii_lowercase();
                self.skip_ws();
                if self.src.get(self.pos) == Some(&b'(') {
                    self.pos += 1;
                    let mut args = Vec::new();
                    loop {
                        self.skip_ws();
                        if self.src.get(self.pos) == Some(&b')') || self.pos >= self.src.len() {
                            self.pos = (self.pos + 1).min(self.src.len());
                            break;
                        }
                        args.push(self.parse_sum()?);
                        self.skip_ws();
                        if self.src.get(self.pos) == Some(&b',') {
                            self.pos += 1;
                        }
                    }
                    let a0 = args.first().copied().unwrap_or(0.0);
                    let a1 = args.get(1).copied().unwrap_or(0.0);
                    let a2 = args.get(2).copied().unwrap_or(0.0);
                    return Some(match ident.as_str() {
                        "abs" => a0.abs(),
                        "sqrt" => a0.max(0.0).sqrt(),
                        "sin" => a0.sin(),
                        "cos" => a0.cos(),
                        "tan" => a0.tan(),
                        "atan" => a0.atan(),
                        "atan2" => a0.atan2(a1),
                        "min" => a0.min(a1),
                        "max" => a0.max(a1),
                        "if" => {
                            if a0 > 0.0 {
                                a1
                            } else {
                                a2
                            }
                        }
                        _ => 0.0,
                    });
                }
                return Some(match ident.as_str() {
                    "pi" => std::f64::consts::PI,
                    "left" => self.env.left,
                    "top" => self.env.top,
                    "right" => self.env.right,
                    "bottom" => self.env.bottom,
                    "width" | "xstretch" => self.env.width,
                    "height" | "ystretch" => self.env.height,
                    "logwidth" => self.env.logwidth,
                    "logheight" => self.env.logheight,
                    "hasstroke" | "hasfill" => 1.0,
                    _ => 0.0,
                });
            }
            None
        }
    }

    let mut p = ExprParser {
        src: expr.as_bytes(),
        pos: 0,
        env,
        cache,
        depth,
    };
    p.parse_sum().filter(|v| v.is_finite())
}

/// Tokenizes and converts an ODF `draw:enhanced-path` into SVG `<path d="..."/>` subpaths.
fn translate_enhanced_path(path_str: &str, env: &FormulaEnv<'_>) -> Vec<SubPath> {
    let mut tokens: Vec<String> = Vec::new();
    let bytes = path_str.as_bytes();
    let mut i = 0;
    while i < bytes.len() && tokens.len() < 16_384 {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b',' {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() {
            tokens.push((b as char).to_string());
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b','
            && !(bytes[i].is_ascii_alphabetic()
                && !matches!(bytes[start], b'$' | b'?')
                && !matches!(bytes[i], b'e' | b'E'))
        {
            if matches!(bytes[i], b'+' | b'-') && !matches!(bytes[i - 1], b'e' | b'E') {
                break;
            }
            i += 1;
        }
        if let Ok(s) = std::str::from_utf8(&bytes[start..i]) {
            tokens.push(s.to_owned());
        }
    }

    let mut subpaths = Vec::new();
    let mut cur = String::new();
    let mut allow_fill = true;
    let mut allow_stroke = true;
    let mut cur_pt = (0.0_f64, 0.0_f64);
    let mut quad_dir_x = true;
    let mut idx = 0;
    let mut cmd = 'M';

    let flush = |subpaths: &mut Vec<SubPath>,
                 cur: &mut String,
                 allow_fill: &mut bool,
                 allow_stroke: &mut bool| {
        if !cur.trim().is_empty() && (*allow_fill || *allow_stroke) {
            subpaths.push((std::mem::take(cur), *allow_fill, *allow_stroke));
        } else {
            cur.clear();
        }
        *allow_fill = true;
        *allow_stroke = true;
    };

    let read_num = |tokens: &[String], at: &mut usize| -> Option<f64> {
        let tok = tokens.get(*at)?;
        if tok.len() == 1 && tok.as_bytes()[0].is_ascii_alphabetic() {
            return None;
        }
        let val = env.resolve_param(tok)?;
        *at += 1;
        Some(val)
    };

    while idx < tokens.len() {
        let tok = &tokens[idx];
        if tok.len() == 1 && tok.as_bytes()[0].is_ascii_alphabetic() {
            cmd = tok.as_bytes()[0].to_ascii_uppercase() as char;
            idx += 1;
            match cmd {
                'Z' => {
                    cur.push_str("Z ");
                    continue;
                }
                'N' => {
                    flush(&mut subpaths, &mut cur, &mut allow_fill, &mut allow_stroke);
                    continue;
                }
                'F' => {
                    allow_fill = false;
                    continue;
                }
                'S' => {
                    allow_stroke = false;
                    continue;
                }
                _ => {}
            }
        }

        let before = idx;
        match cmd {
            'M' => {
                if let (Some(x), Some(y)) =
                    (read_num(&tokens, &mut idx), read_num(&tokens, &mut idx))
                {
                    let _ = write!(cur, "M {x:.2} {y:.2} ");
                    cur_pt = (x, y);
                    cmd = 'L';
                }
            }
            'L' => {
                if let (Some(x), Some(y)) =
                    (read_num(&tokens, &mut idx), read_num(&tokens, &mut idx))
                {
                    let _ = write!(cur, "L {x:.2} {y:.2} ");
                    cur_pt = (x, y);
                }
            }
            'C' => {
                if let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                ) {
                    let _ = write!(cur, "C {x1:.2} {y1:.2} {x2:.2} {y2:.2} {x:.2} {y:.2} ");
                    cur_pt = (x, y);
                }
            }
            'Q' => {
                if let (Some(x1), Some(y1), Some(x), Some(y)) = (
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                ) {
                    let _ = write!(cur, "Q {x1:.2} {y1:.2} {x:.2} {y:.2} ");
                    cur_pt = (x, y);
                }
            }
            'X' | 'Y' => {
                if cmd == 'X' {
                    quad_dir_x = true;
                } else {
                    quad_dir_x = false;
                }
                while let (Some(x), Some(y)) =
                    (read_num(&tokens, &mut idx), read_num(&tokens, &mut idx))
                {
                    let rx = (x - cur_pt.0).abs();
                    let ry = (y - cur_pt.1).abs();
                    if rx < 1e-6 || ry < 1e-6 {
                        let _ = write!(cur, "L {x:.2} {y:.2} ");
                    } else {
                        let dx = x - cur_pt.0;
                        let dy = y - cur_pt.1;
                        let sweep = usize::from((dx * dy > 0.0) == quad_dir_x);
                        let _ = write!(cur, "A {rx:.2} {ry:.2} 0 0 {sweep} {x:.2} {y:.2} ");
                    }
                    cur_pt = (x, y);
                    quad_dir_x = !quad_dir_x;
                }
            }
            'T' | 'U' => {
                if let (Some(l), Some(t), Some(r), Some(b), Some(a0), Some(a1)) = (
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                ) {
                    let (cx, cy) = ((l + r) * 0.5, (t + b) * 0.5);
                    let (rx, ry) = ((r - l).abs() * 0.5, (b - t).abs() * 0.5);
                    let r0 = a0.to_radians();
                    let r1 = a1.to_radians();
                    let (sx, sy) = (cx + rx * r0.cos(), cy + ry * r0.sin());
                    let (ex, ey) = (cx + rx * r1.cos(), cy + ry * r1.sin());
                    if cmd == 'U' || cur.is_empty() {
                        let _ = write!(cur, "M {sx:.2} {sy:.2} ");
                    } else {
                        let _ = write!(cur, "L {sx:.2} {sy:.2} ");
                    }
                    let delta = a1 - a0;
                    if delta.abs() >= 360.0 - 1e-3 {
                        let (mx, my) = (cx - rx * r0.cos(), cy - ry * r0.sin());
                        let _ = write!(
                            cur,
                            "A {rx:.2} {ry:.2} 0 1 1 {mx:.2} {my:.2} A {rx:.2} {ry:.2} 0 1 1 {sx:.2} {sy:.2} "
                        );
                        cur_pt = (sx, sy);
                    } else if rx > 1e-6 && ry > 1e-6 {
                        let large = usize::from(delta.abs() > 180.0);
                        let sweep = usize::from(delta >= 0.0);
                        let _ = write!(cur, "A {rx:.2} {ry:.2} 0 {large} {sweep} {ex:.2} {ey:.2} ");
                        cur_pt = (ex, ey);
                    }
                }
            }
            'A' | 'B' | 'V' | 'W' => {
                if let (
                    Some(l),
                    Some(t),
                    Some(r),
                    Some(b),
                    Some(x1),
                    Some(y1),
                    Some(x2),
                    Some(y2),
                ) = (
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                    read_num(&tokens, &mut idx),
                ) {
                    let (cx, cy) = ((l + r) * 0.5, (t + b) * 0.5);
                    let (rx, ry) = ((r - l).abs() * 0.5, (b - t).abs() * 0.5);
                    if rx > 1e-6 && ry > 1e-6 {
                        let a0 = ((y1 - cy) / ry).atan2((x1 - cx) / rx);
                        let a1 = ((y2 - cy) / ry).atan2((x2 - cx) / rx);
                        let (sx, sy) = (cx + rx * a0.cos(), cy + ry * a0.sin());
                        let (ex, ey) = (cx + rx * a1.cos(), cy + ry * a1.sin());
                        if matches!(cmd, 'B' | 'V') || cur.is_empty() {
                            let _ = write!(cur, "M {sx:.2} {sy:.2} ");
                        } else {
                            let _ = write!(cur, "L {sx:.2} {sy:.2} ");
                        }
                        let cw = matches!(cmd, 'V' | 'W');
                        let mut sweep_ang = if cw { a1 - a0 } else { a0 - a1 };
                        if sweep_ang < 0.0 {
                            sweep_ang += std::f64::consts::TAU;
                        }
                        let large = usize::from(sweep_ang > std::f64::consts::PI);
                        let sweep = usize::from(cw);
                        let _ = write!(cur, "A {rx:.2} {ry:.2} 0 {large} {sweep} {ex:.2} {ey:.2} ");
                        cur_pt = (ex, ey);
                    }
                }
            }
            _ => {
                idx += 1;
            }
        }
        if idx == before {
            idx += 1;
        }
    }

    flush(&mut subpaths, &mut cur, &mut allow_fill, &mut allow_stroke);
    subpaths
}

// ---------------------------------------------------------------------------
// Body Rendering
// ---------------------------------------------------------------------------

struct OdtNote {
    id: String,
    label: String,
    body_html: String,
}

struct OdtComment {
    id: String,
    label: String,
    meta: String,
    body_html: String,
}

struct OdtRenderer<'a, 'doc> {
    package: &'a Package,
    styles: &'a OdfStyles,
    office: OfficeOptions,
    change_regions: &'a HashMap<String, ChangeKind<'doc>>,
    active_changes: Vec<String>,
    toc: &'a mut Vec<TocEntry>,
    notes: &'a mut Vec<OdtNote>,
    comments: &'a mut Vec<OdtComment>,
    heading_id: &'a mut usize,
    used_ids: HashSet<String>,
    list_counters: HashMap<(String, usize), usize>,
    outline_counts: [usize; MAX_OUTLINE_LEVEL],
    outline_started: [bool; MAX_OUTLINE_LEVEL],
}

impl OdtRenderer<'_, '_> {
    fn is_in_rejected_insertion(&self) -> bool {
        self.office.tracked_changes == TrackedChanges::Reject
            && self.active_changes.iter().any(|id| {
                matches!(
                    self.change_regions.get(id.as_str()),
                    Some(ChangeKind::Insertion)
                )
            })
    }

    fn is_in_markup_insertion(&self) -> bool {
        self.office.tracked_changes == TrackedChanges::ShowMarkup
            && self.active_changes.iter().any(|id| {
                matches!(
                    self.change_regions.get(id.as_str()),
                    Some(ChangeKind::Insertion)
                )
            })
    }

    fn enter_change(&mut self, node: Node<'_>, out: &mut String, inline: bool) {
        let Some(id) = attr_local(node, "change-id") else {
            return;
        };
        let was_ins = self.is_in_markup_insertion();
        self.active_changes.push(id.to_owned());
        if inline && !was_ins && self.is_in_markup_insertion() {
            out.push_str("<ins class=\"odf-ins\">");
        }
    }

    fn leave_change(&mut self, node: Node<'_>, out: &mut String, inline: bool) {
        let Some(id) = attr_local(node, "change-id") else {
            return;
        };
        let was_ins = self.is_in_markup_insertion();
        if let Some(pos) = self.active_changes.iter().rposition(|c| c == id) {
            self.active_changes.remove(pos);
        }
        if inline && was_ins && !self.is_in_markup_insertion() {
            out.push_str("</ins>");
        }
    }

    fn emit_deletion_point(
        &mut self,
        node: Node<'_>,
        out: &mut String,
        depth: usize,
        inline: bool,
    ) {
        if self.office.tracked_changes == TrackedChanges::Accept {
            return;
        }
        let Some(id) = attr_local(node, "change-id") else {
            return;
        };
        let Some(ChangeKind::Deletion(blocks)) = self.change_regions.get(id) else {
            return;
        };
        let wrap_del = self.office.tracked_changes == TrackedChanges::ShowMarkup;
        if inline {
            if wrap_del {
                out.push_str("<del class=\"odf-del\">");
            }
            for (i, blk) in blocks.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                self.render_inlines(*blk, out, depth + 1);
            }
            if wrap_del {
                out.push_str("</del>");
            }
        } else {
            if wrap_del {
                out.push_str("<del class=\"odf-del\">");
            }
            for blk in blocks {
                self.render_block(*blk, out, depth + 1);
            }
            if wrap_del {
                out.push_str("</del>");
            }
        }
    }

    fn unique_id(&mut self, candidate: String) -> String {
        if self.used_ids.insert(candidate.clone()) {
            return candidate;
        }
        let mut n = 2_usize;
        loop {
            let next = format!("{candidate}-{n}");
            if self.used_ids.insert(next.clone()) {
                return next;
            }
            n += 1;
        }
    }

    fn render_block(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        match node.local_name() {
            "change-start" => {
                self.enter_change(node, out, false);
                return;
            }
            "change-end" => {
                self.leave_change(node, out, false);
                return;
            }
            "change" => {
                self.emit_deletion_point(node, out, depth, false);
                return;
            }
            _ => {}
        }
        if self.is_in_rejected_insertion() {
            return;
        }
        match node.local_name() {
            "h" => self.render_heading(node, out, depth),
            "p" => self.render_paragraph(node, out, depth),
            "list" => self.render_list(node, out, depth, 1, None),
            "table" => self.render_table(node, out, depth),
            "section" => {
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
            }
            "table-of-content" | "alphabetical-index" | "illustration-index" | "user-index"
            | "object-index" | "bibliography" => {
                if let Some(body) = node.child("index-body") {
                    for child in body.elements() {
                        self.render_block(child, out, depth + 1);
                    }
                }
            }
            "frame" => self.render_frame(node, out, depth + 1),
            "g" => {
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
            }
            "line" => self.render_line(node, out),
            "custom-shape" | "rect" | "ellipse" | "circle" | "path" | "polygon" | "polyline"
            | "connector" | "regular-polygon" => self.render_shape(node, out, depth + 1),
            "annotation" => {
                if self.office.include_comments {
                    self.collect_annotation(node, out, depth + 1);
                }
            }
            "tracked-changes"
            | "sequence-decls"
            | "user-field-decls"
            | "variable-decls"
            | "dde-connection-decls"
            | "alphabetical-index-auto-mark-file" => {}
            _ => {}
        }
    }

    fn next_outline_prefix(&mut self, raw_level: usize, node: Node<'_>) -> Option<String> {
        if attr_local(node, "is-list-header") == Some("true") {
            return None;
        }
        let style_name = attr_local(node, "style-name");
        if self.styles.resolved_list_style_name(style_name) == Some("") {
            return None;
        }
        let lvl_idx = raw_level.clamp(1, MAX_OUTLINE_LEVEL) - 1;
        let outline_lvl = self.styles.outline_levels.get(&(lvl_idx + 1));
        if !self.outline_started[lvl_idx] {
            let start = outline_lvl.map_or(1, |o| o.start_value);
            self.outline_counts[lvl_idx] = start;
            self.outline_started[lvl_idx] = true;
        } else {
            self.outline_counts[lvl_idx] += 1;
        }
        for deeper in (lvl_idx + 1)..MAX_OUTLINE_LEVEL {
            self.outline_counts[deeper] = 0;
            self.outline_started[deeper] = false;
        }
        let spec = outline_lvl?;
        let fmt = spec.num_format.as_deref()?;
        if fmt.is_empty() {
            return None;
        }
        let label = spec.format_label(&self.outline_counts, lvl_idx + 1);
        (!label.trim().is_empty()).then_some(label)
    }

    fn render_heading(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        let raw_level = attr_local(node, "outline-level")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1);
        let level = raw_level.clamp(1, 6);
        let style_name = attr_local(node, "style-name");
        let css = self
            .styles
            .resolve_css("paragraph", style_name, StylePart::Paragraph);

        let outline_prefix = self.next_outline_prefix(raw_level, node);
        *self.heading_id += 1;
        let raw_title = squeeze(&node.text_without_annotations());
        let full_title = match &outline_prefix {
            Some(prefix) if !raw_title.is_empty() => format!("{prefix}{raw_title}"),
            Some(prefix) => prefix.trim().to_owned(),
            None => raw_title.clone(),
        };

        let primary_id = if !raw_title.is_empty() {
            self.unique_id(identifier("bm-", &raw_title))
        } else {
            self.unique_id(format!("bm-hdg-{}", *self.heading_id))
        };

        if !full_title.is_empty() && depth == 0 {
            self.toc.push(TocEntry::new(
                full_title.clone(),
                format!("/text/content.xhtml#{primary_id}"),
            ));
        }
        let _ = write!(out, "<h{level} id=\"{primary_id}\"{}>", css.attribute());
        if !raw_title.is_empty() {
            let outline_alias = identifier("bm-", &format!("{raw_title}|outline"));
            if self.used_ids.insert(outline_alias.clone()) {
                let _ = write!(out, "<a id=\"{outline_alias}\"></a>");
            }
            if let Some(prefix) = &outline_prefix {
                let numbered_outline =
                    identifier("bm-", &format!("{}{raw_title}|outline", prefix.trim_end()));
                if self.used_ids.insert(numbered_outline.clone()) {
                    let _ = write!(out, "<a id=\"{numbered_outline}\"></a>");
                }
                let numbered_space = identifier("bm-", &format!("{prefix}{raw_title}|outline"));
                if self.used_ids.insert(numbered_space.clone()) {
                    let _ = write!(out, "<a id=\"{numbered_space}\"></a>");
                }
            }
        }
        if let Some(prefix) = &outline_prefix {
            push_text(out, prefix);
        }
        if self.is_in_markup_insertion() {
            out.push_str("<ins class=\"odf-ins\">");
        }
        self.render_inlines(node, out, depth + 1);
        if self.is_in_markup_insertion() {
            out.push_str("</ins>");
        }
        let _ = write!(out, "</h{level}>");
    }

    fn render_paragraph(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        let css = self.styles.resolve_css(
            "paragraph",
            attr_local(node, "style-name"),
            StylePart::Paragraph,
        );
        let _ = write!(out, "<p{}>", css.attribute());
        let before = out.len();
        if self.is_in_markup_insertion() {
            out.push_str("<ins class=\"odf-ins\">");
        }
        self.render_inlines(node, out, depth + 1);
        if self.is_in_markup_insertion() {
            out.push_str("</ins>");
        }
        if out.len() == before {
            out.push_str("&#160;");
        }
        out.push_str("</p>");
    }

    fn render_list(
        &mut self,
        node: Node<'_>,
        out: &mut String,
        depth: usize,
        level: usize,
        inherited_style: Option<&str>,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let style_name = attr_local(node, "style-name").or(inherited_style);
        let lvl_spec = self.styles.list_level(style_name, level).cloned();
        let is_ordered = lvl_spec.as_ref().is_some_and(|s| s.is_ordered);
        let tag = if is_ordered { "ol" } else { "ul" };

        let style_key = style_name.unwrap_or("_default").to_owned();
        let continue_num = attr_local(node, "continue-numbering") == Some("true")
            || attr_local(node, "continue-list").is_some();
        let default_start = lvl_spec.as_ref().map_or(1, |s| s.start_value);
        let mut current = if continue_num {
            self.list_counters
                .get(&(style_key.clone(), level))
                .copied()
                .unwrap_or(default_start)
        } else {
            default_start
        };

        let mut list_css = Css::default();
        if let Some(spec) = &lvl_spec
            && !spec.has_custom_affix()
        {
            list_css.set("list-style-type", spec.css_list_type());
        }

        let _ = write!(out, "<{tag}");
        if is_ordered && current != 1 {
            let _ = write!(out, " start=\"{current}\"");
        }
        out.push_str(&list_css.attribute());
        out.push('>');

        let mut had_unnumbered = false;
        for item in node
            .elements()
            .filter(|n| n.matches("list-item") || n.matches("list-header"))
        {
            let is_header = item.matches("list-header");
            if is_header {
                had_unnumbered = true;
                out.push_str("<li style=\"list-style-type:none;\">");
            } else {
                if let Some(override_val) =
                    attr_local(item, "start-value").and_then(|v| v.parse::<usize>().ok())
                {
                    current = override_val.max(1);
                    had_unnumbered = true;
                }
                let mut li_css = Css::default();
                if let Some(spec) = &lvl_spec
                    && spec.has_custom_affix()
                {
                    let mut counts = vec![1; level.max(1)];
                    for (idx, slot) in counts.iter_mut().enumerate().take(level.saturating_sub(1)) {
                        *slot = self
                            .list_counters
                            .get(&(style_key.clone(), idx + 1))
                            .copied()
                            .unwrap_or(2)
                            .saturating_sub(1)
                            .max(1);
                    }
                    counts[level - 1] = current;
                    let label = spec
                        .format_label(&counts, level)
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"");
                    li_css.set("list-style-type", format!("\"{label}\""));
                }
                out.push_str("<li");
                if is_ordered && had_unnumbered {
                    let _ = write!(out, " value=\"{current}\"");
                }
                out.push_str(&li_css.attribute());
                out.push('>');

                current += 1;
                self.list_counters
                    .insert((style_key.clone(), level), current);
                self.list_counters
                    .retain(|(k, lvl), _| k != &style_key || *lvl <= level);
            }

            for child in item.elements() {
                if child.matches("list") {
                    self.render_list(child, out, depth + 1, level + 1, style_name);
                } else {
                    self.render_block(child, out, depth + 1);
                }
            }
            out.push_str("</li>");
        }
        let _ = write!(out, "</{tag}>");
    }

    fn collect_table_columns(&self, parent: Node<'_>, col_widths: &mut Vec<Option<f32>>) {
        for child in parent.elements() {
            if col_widths.len() >= MAX_COLS {
                break;
            }
            if child.matches("table-column") {
                let repeat = attr_local(child, "number-columns-repeated")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .min(MAX_COLS.saturating_sub(col_widths.len()));
                let width =
                    attr_local(child, "style-name").and_then(|n| self.styles.column_width(n));
                for _ in 0..repeat {
                    col_widths.push(width);
                }
            } else if child.matches("table-column-group") || child.matches("table-header-columns") {
                self.collect_table_columns(child, col_widths);
            }
        }
    }

    fn render_table(&mut self, table: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let mut col_widths: Vec<Option<f32>> = Vec::new();
        self.collect_table_columns(table, &mut col_widths);

        out.push_str("<table>");
        if col_widths.iter().any(Option::is_some) {
            out.push_str("<colgroup>");
            for w in &col_widths {
                match w {
                    Some(pt) => {
                        let _ = write!(out, "<col style=\"width:{};\"/>", Pt(*pt));
                    }
                    None => out.push_str("<col/>"),
                }
            }
            out.push_str("</colgroup>");
        }

        let mut rows_done = 0_usize;
        self.render_table_children(table, false, out, depth + 1, &mut rows_done);
        out.push_str("</table>");
    }

    fn render_table_children(
        &mut self,
        container: Node<'_>,
        in_tbody: bool,
        out: &mut String,
        depth: usize,
        rows_done: &mut usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in container.elements() {
            if *rows_done >= MAX_ROWS {
                break;
            }
            match child.local_name() {
                "table-header-rows" => {
                    if !in_tbody {
                        out.push_str("<thead>");
                    }
                    for sub in child.elements() {
                        if sub.matches("table-row") {
                            self.render_table_row(sub, true, out, depth + 1, rows_done);
                        } else if sub.matches("table-row-group") {
                            self.render_table_children(sub, true, out, depth + 1, rows_done);
                        }
                    }
                    if !in_tbody {
                        out.push_str("</thead>");
                    }
                }
                "table-row" => {
                    self.render_table_row(child, false, out, depth + 1, rows_done);
                }
                "table-rows" | "table-row-group" => {
                    if !in_tbody {
                        out.push_str("<tbody>");
                    }
                    self.render_table_children(child, true, out, depth + 1, rows_done);
                    if !in_tbody {
                        out.push_str("</tbody>");
                    }
                }
                _ => {}
            }
        }
    }

    fn render_table_row(
        &mut self,
        row: Node<'_>,
        is_header: bool,
        out: &mut String,
        depth: usize,
        rows_done: &mut usize,
    ) {
        if *rows_done >= MAX_ROWS {
            return;
        }
        let repeat = attr_local(row, "number-rows-repeated")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .min(MAX_REPEATS)
            .min(MAX_ROWS - *rows_done);
        let cell_tag = if is_header { "th" } else { "td" };
        let row_h = attr_local(row, "style-name").and_then(|n| self.styles.row_height(n));

        for _ in 0..repeat {
            *rows_done += 1;
            if let Some(h) = row_h {
                let _ = write!(out, "<tr style=\"height:{};\">", Pt(h));
            } else {
                out.push_str("<tr>");
            }
            let mut cols_done = 0_usize;
            for cell in row.elements() {
                if cols_done >= MAX_COLS {
                    break;
                }
                if cell.matches("covered-table-cell") {
                    cols_done += 1;
                    continue;
                }
                if !cell.matches("table-cell") {
                    continue;
                }
                let cell_rep = attr_local(cell, "number-columns-repeated")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .min(MAX_COLS - cols_done);
                let colspan = attr_local(cell, "number-columns-spanned")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, MAX_COLS);
                let rowspan = attr_local(cell, "number-rows-spanned")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, MAX_ROWS);
                let css = self.styles.resolve_css(
                    "table-cell",
                    attr_local(cell, "style-name"),
                    StylePart::Cell,
                );
                let mut cell_inner = String::new();
                for sub in cell.elements() {
                    self.render_block(sub, &mut cell_inner, depth + 1);
                }
                for _ in 0..cell_rep {
                    cols_done += colspan;
                    let _ = write!(out, "<{cell_tag}");
                    if colspan > 1 {
                        let _ = write!(out, " colspan=\"{colspan}\"");
                    }
                    if rowspan > 1 {
                        let _ = write!(out, " rowspan=\"{rowspan}\"");
                    }
                    out.push_str(&css.attribute());
                    out.push('>');
                    out.push_str(&cell_inner);
                    let _ = write!(out, "</{cell_tag}>");
                }
            }
            out.push_str("</tr>");
        }
    }

    fn render_inlines(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            push_text(out, &node.text_without_annotations());
            return;
        }
        for child in node.children() {
            match child.kind() {
                NodeKind::Text | NodeKind::CData => {
                    if !self.is_in_rejected_insertion() {
                        push_text(out, child.value().unwrap_or_default());
                    }
                }
                NodeKind::Element => self.render_inline(child, out, depth + 1),
                _ => {}
            }
        }
    }

    fn render_inline(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        match node.local_name() {
            "change-start" => {
                self.enter_change(node, out, true);
                return;
            }
            "change-end" => {
                self.leave_change(node, out, true);
                return;
            }
            "change" => {
                self.emit_deletion_point(node, out, depth, true);
                return;
            }
            _ => {}
        }
        if self.is_in_rejected_insertion() {
            return;
        }
        match node.local_name() {
            "span" => {
                let (mut css, pos) = self
                    .styles
                    .resolve_text_span(attr_local(node, "style-name"));
                match pos {
                    TextPos::Super(scale) => {
                        if (scale - 0.75).abs() > 0.01 || !css.as_str().contains("font-size:") {
                            css.set("font-size", format!("{scale:.2}em"));
                        }
                        let _ = write!(out, "<sup{}>", css.attribute());
                        self.render_inlines(node, out, depth);
                        out.push_str("</sup>");
                    }
                    TextPos::Sub(scale) => {
                        if (scale - 0.75).abs() > 0.01 || !css.as_str().contains("font-size:") {
                            css.set("font-size", format!("{scale:.2}em"));
                        }
                        let _ = write!(out, "<sub{}>", css.attribute());
                        self.render_inlines(node, out, depth);
                        out.push_str("</sub>");
                    }
                    TextPos::Normal => {
                        if css.is_empty() {
                            self.render_inlines(node, out, depth);
                        } else {
                            let _ = write!(out, "<span{}>", css.attribute());
                            self.render_inlines(node, out, depth);
                            out.push_str("</span>");
                        }
                    }
                }
            }
            "a" => {
                let raw_href = attr_local(node, "href").unwrap_or("");
                let rewritten;
                let href = if let Some(fragment) = raw_href.strip_prefix('#') {
                    rewritten = format!("#{}", identifier("bm-", fragment));
                    rewritten.as_str()
                } else {
                    raw_href
                };
                let _ = write!(out, "<a href=\"{}\">", escape_attribute(href));
                self.render_inlines(node, out, depth);
                out.push_str("</a>");
            }
            "s" => {
                let count = attr_local(node, "c")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .min(MAX_SPACES);
                for _ in 0..count {
                    out.push_str("&#160;");
                }
            }
            "tab" => out.push_str("&#160;&#160;&#160;&#160;"),
            "line-break" => out.push_str("<br/>"),
            "bookmark" | "bookmark-start" => {
                if let Some(name) = attr_local(node, "name") {
                    let id = self.unique_id(identifier("bm-", name));
                    let _ = write!(out, "<a id=\"{}\"></a>", escape_attribute(&id));
                }
            }
            "bookmark-end" | "annotation-end" | "tracked-changes" => {}
            "annotation" => {
                if self.office.include_comments {
                    self.collect_annotation(node, out, depth + 1);
                }
            }
            "note" => {
                let num = self.notes.len() + 1;
                let label = node
                    .child("note-citation")
                    .map(|n| squeeze(&n.text()))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| num.to_string());
                let id = format!("odt-note-{num}");
                let mut note_html = String::new();
                if let Some(body) = node.child("note-body") {
                    for child in body.elements() {
                        self.render_block(child, &mut note_html, depth + 1);
                    }
                }
                let _ = write!(
                    out,
                    "<sup><a class=\"note-ref\" href=\"#{id}\">{}</a></sup>",
                    escape_attribute(&label)
                );
                self.notes.push(OdtNote {
                    id,
                    label,
                    body_html: note_html,
                });
            }
            "frame" => self.render_frame(node, out, depth + 1),
            "g" => {
                for child in node.elements() {
                    self.render_inline(child, out, depth + 1);
                }
            }
            "line" => self.render_line(node, out),
            "custom-shape" | "rect" | "ellipse" | "circle" | "path" | "polygon" | "polyline"
            | "connector" | "regular-polygon" => self.render_shape(node, out, depth + 1),
            _ => self.render_inlines(node, out, depth),
        }
    }

    fn collect_annotation(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        let num = self.comments.len() + 1;
        let id = format!("odt-comment-{num}");
        let label = num.to_string();
        let creator = node
            .child("creator")
            .map(|n| squeeze(&n.text()))
            .filter(|s| !s.is_empty());
        let date = node
            .child("date")
            .map(|n| squeeze(&n.text()))
            .filter(|s| !s.is_empty());
        let meta = match (creator, date) {
            (Some(c), Some(d)) => format!("{c} ({d})"),
            (Some(c), None) => c,
            (None, Some(d)) => d,
            (None, None) => String::new(),
        };
        let mut body_html = String::new();
        for child in node.elements() {
            if !matches!(
                child.local_name(),
                "creator" | "date" | "date-string" | "initials"
            ) {
                self.render_block(child, &mut body_html, depth + 1);
            }
        }
        let _ = write!(
            out,
            "<sup><a class=\"note-ref\" href=\"#{id}\">[{label}]</a></sup>"
        );
        self.comments.push(OdtComment {
            id,
            label,
            meta,
            body_html,
        });
    }

    fn render_frame(&mut self, frame: Node<'_>, out: &mut String, depth: usize) {
        let (_, draw_style, text_style) = odf_shape_style_names(frame);
        let mut css = self
            .styles
            .resolve_css("graphic", draw_style, StylePart::GraphicAndText);
        if let Some(ts) = text_style {
            self.styles
                .apply_resolved_into("paragraph", Some(ts), StylePart::Paragraph, &mut css);
        }
        if let Some(w) = attr_local(frame, "width").and_then(length) {
            css.set("width", Pt(w));
        }
        if let Some(h) = attr_local(frame, "height").and_then(length) {
            css.set("height", Pt(h));
        }

        if let Some(img) = frame.child("image")
            && let Some(href) = attr_local(img, "href")
        {
            let path = normalize_name(href);
            if self.package.archive.contains(&path) {
                let mut img_css = Css::default();
                if let Some(w) = attr_local(frame, "width").and_then(length) {
                    img_css.set("width", Pt(w));
                }
                if let Some(h) = attr_local(frame, "height").and_then(length) {
                    img_css.set("height", Pt(h));
                }
                let _ = write!(
                    out,
                    "<img src=\"{}\" alt=\"\"{}/>",
                    escape_attribute(&address(&path)),
                    img_css.attribute()
                );
                return;
            }
        }
        if let Some(obj) = frame.child("object")
            && let Some(href) = attr_local(obj, "href")
        {
            let math_path = normalize_name(&format!("{}/content.xml", href.trim_end_matches('/')));
            if let Some(math_doc) = self.package.xml(&math_path)
                && let Some(root) = math_doc.root()
                && root.matches("math")
            {
                out.push_str(&root.to_xml());
                return;
            }
        }
        if let Some(tbl) = frame.child("table") {
            let _ = write!(out, "<div class=\"textbox\"{}>", css.attribute());
            self.render_table(tbl, out, depth + 1);
            out.push_str("</div>");
            return;
        }
        if let Some(tb) = frame.child("text-box") {
            let _ = write!(out, "<div class=\"textbox\"{}>", css.attribute());
            for child in tb.elements() {
                self.render_block(child, out, depth + 1);
            }
            out.push_str("</div>");
        }
    }

    fn render_line(&self, line: Node<'_>, out: &mut String) {
        let x1 = attr_local(line, "x1").and_then(length).unwrap_or(0.0);
        let y1 = attr_local(line, "y1").and_then(length).unwrap_or(0.0);
        let x2 = attr_local(line, "x2").and_then(length).unwrap_or(72.0);
        let y2 = attr_local(line, "y2").and_then(length).unwrap_or(0.0);
        let min_x = x1.min(x2);
        let min_y = y1.min(y2);
        let w = (x1 - x2).abs().max(1.0);
        let h = (y1 - y2).abs().max(1.0);
        let (pres, draw, _) = odf_shape_style_names(line);
        let paint = self.styles.resolve_graphic_paint(pres, draw);
        let stroke = paint.stroke.as_deref().unwrap_or("#000000");
        let sw = paint.stroke_width;
        let _ = write!(
            out,
            "<div class=\"odf-shape\" style=\"width:{};height:{};\"><svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w:.1} {h:.1}\" width=\"100%\" height=\"100%\"><line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"{sw:.2}\"/></svg></div>",
            Pt(w),
            Pt(h),
            x1 - min_x,
            y1 - min_y,
            x2 - min_x,
            y2 - min_y,
            escape_attribute(stroke)
        );
    }

    fn render_shape(&mut self, shape: Node<'_>, out: &mut String, depth: usize) {
        let (_, draw_style, text_style) = odf_shape_style_names(shape);
        let mut css = self
            .styles
            .resolve_css("graphic", draw_style, StylePart::GraphicAndText);
        if let Some(ts) = text_style {
            self.styles
                .apply_resolved_into("paragraph", Some(ts), StylePart::Paragraph, &mut css);
        }
        if let Some(w) = attr_local(shape, "width").and_then(length) {
            css.set("width", Pt(w));
        }
        if let Some(h) = attr_local(shape, "height").and_then(length) {
            css.set("height", Pt(h));
        }
        if shape.matches("ellipse") || shape.matches("circle") {
            css.set("border-radius", "50%");
        } else if shape.matches("rect")
            && let Some(r) = attr_local(shape, "corner-radius").and_then(length)
        {
            css.set("border-radius", Pt(r));
        }

        let vector_svg = render_odf_vector_svg(shape, self.styles);
        if vector_svg.is_some() {
            css.set("background-color", "transparent");
            css.set("border", "none");
        }

        let mut text_html = String::new();
        for child in shape.elements() {
            if matches!(child.local_name(), "p" | "h" | "list") {
                self.render_block(child, &mut text_html, depth + 1);
            }
        }
        if vector_svg.is_none() && text_html.is_empty() && css.is_empty() {
            return;
        }
        let cls = if vector_svg.is_some() {
            "odf-shape"
        } else {
            "textbox"
        };
        let _ = write!(out, "<div class=\"{cls}\"{}>", css.attribute());
        if let Some(svg) = vector_svg {
            if text_html.is_empty() {
                out.push_str(&svg);
            } else {
                let _ = write!(
                    out,
                    "<div style=\"position:absolute;inset:0;\">{svg}</div><div style=\"position:relative;padding:4pt 6pt;\">{text_html}</div>"
                );
            }
        } else {
            out.push_str(&text_html);
        }
        out.push_str("</div>");
    }
}

trait NodeTextExt {
    fn text_without_annotations(self) -> String;
}

impl NodeTextExt for Node<'_> {
    fn text_without_annotations(self) -> String {
        fn walk(n: Node<'_>, buf: &mut String, depth: usize) {
            if depth > MAX_DEPTH {
                return;
            }
            for child in n.children() {
                match child.kind() {
                    NodeKind::Text | NodeKind::CData => {
                        buf.push_str(child.value().unwrap_or_default());
                    }
                    NodeKind::Element => {
                        if !matches!(
                            child.local_name(),
                            "annotation" | "note" | "tracked-changes"
                        ) {
                            walk(child, buf, depth + 1);
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut out = String::new();
        walk(self, &mut out, 0);
        out
    }
}

#[cfg(test)]
mod tests {
    use rupdf_display::{Event, LinkTarget, PageOptions};

    use super::super::super::package::testing::zip;
    use super::*;

    fn test_options() -> OpenOptions {
        OpenOptions {
            fonts: Arc::new(rupdf_font::FontLibrary::bundled()),
            ..OpenOptions::default()
        }
    }

    fn page_strings(doc: &Arc<dyn PagedDocument>, page: usize) -> String {
        let list = doc
            .display_list(page, &PageOptions::default())
            .expect("display list");
        let mut out = String::new();
        for event in list.events() {
            if let Event::FillText { text, .. } = event {
                for span in &text.spans {
                    out.push_str(span.text());
                    out.push(' ');
                }
            }
        }
        out
    }

    #[test]
    fn odt_opens_headings_lists_tables_and_notes() {
        let meta = br#"<office:document-meta xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
            <office:meta><dc:title>Memo</dc:title><dc:creator>Lin</dc:creator></office:meta>
        </office:document-meta>"#;
        let styles = br#"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:styles><style:style style:name="Emph" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style></office:styles>
        </office:document-styles>"#;
        let content = br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
            xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
            <office:body><office:text>
              <text:h text:outline-level="1">Overview</text:h>
              <text:p>Hello <text:span text:style-name="Emph">world</text:span><text:note><text:note-citation>1</text:note-citation><text:note-body><text:p>Footnote</text:p></text:note-body></text:note></text:p>
              <table:table><table:table-row><table:table-cell table:number-columns-spanned="2"><text:p>Span</text:p></table:table-cell><table:covered-table-cell/></table:table-row></table:table>
            </office:text></office:body>
        </office:document-content>"#;
        let file = zip(&[
            ("mimetype", b"application/vnd.oasis.opendocument.text"),
            ("meta.xml", meta),
            ("styles.xml", styles),
            ("content.xml", content),
        ]);
        let doc = open(file, &OpenOptions::default()).expect("opens ODT");
        assert_eq!(doc.format(), DocumentFormat::Odt);
        assert_eq!(doc.metadata(MetadataKey::Title).as_deref(), Some("Memo"));
        assert_eq!(doc.outline()[0].title, "Overview");
    }

    #[test]
    fn encrypted_odt_is_refused() {
        let manifest = br#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
            <manifest:file-entry manifest:full-path="content.xml"><manifest:encryption-data/></manifest:file-entry>
        </manifest:manifest>"#;
        let file = zip(&[("META-INF/manifest.xml", manifest), ("content.xml", b"enc")]);
        assert!(matches!(
            open(file, &OpenOptions::default()),
            Err(ReflowError::Encrypted)
        ));
    }

    #[test]
    fn odt_excludes_or_collects_annotations_and_handles_tracked_changes() {
        let content = br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:dc="http://purl.org/dc/elements/1.1/"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
            <office:body><office:text>
              <text:tracked-changes>
                <text:changed-region text:id="c1"><text:insertion><office:change-info><dc:creator>Reviewer</dc:creator></office:change-info></text:insertion></text:changed-region>
                <text:changed-region text:id="c2"><text:deletion><office:change-info><dc:creator>Editor</dc:creator></office:change-info><text:p>oldword</text:p></text:deletion></text:changed-region>
              </text:tracked-changes>
              <text:p>Alpha<office:annotation><dc:creator>Bob</dc:creator><dc:date>2026-01-01</dc:date><text:p>SecretReviewNote</text:p></office:annotation>Omega <text:change text:change-id="c2"/><text:change-start text:change-id="c1"/>newword<text:change-end text:change-id="c1"/></text:p>
            </office:text></office:body>
        </office:document-content>"#;
        let file = zip(&[
            ("mimetype", b"application/vnd.oasis.opendocument.text"),
            ("content.xml", content),
        ]);

        // Default: comments omitted, tracked changes accepted.
        let opts = test_options();
        let doc = open(Arc::clone(&file), &opts).expect("opens ODT");
        let text = page_strings(&doc, 0);
        assert!(text.contains("AlphaOmega"), "got: {text}");
        assert!(!text.contains("SecretReviewNote"), "got: {text}");
        assert!(!text.contains("Reviewer"), "got: {text}");
        assert!(text.contains("newword"), "got: {text}");
        assert!(!text.contains("oldword"), "got: {text}");

        // With include_comments=true and TrackedChanges::Reject.
        let mut reject_opts = test_options();
        reject_opts.office.include_comments = true;
        reject_opts.office.tracked_changes = TrackedChanges::Reject;
        let doc_comments = open(file, &reject_opts).expect("opens ODT with comments");
        let text_comments = page_strings(&doc_comments, 0);
        assert!(text_comments.contains("[1]"), "got: {text_comments}");
        assert!(
            text_comments.contains("SecretReviewNote"),
            "got: {text_comments}"
        );
        assert!(text_comments.contains("oldword"), "got: {text_comments}");
        assert!(!text_comments.contains("newword"), "got: {text_comments}");
    }

    #[test]
    fn odt_dynamic_page_counters_bookmark_links_and_percentage_text_position() {
        let styles = br#"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:styles>
              <text:outline-style>
                <text:outline-level-style text:level="1" style:num-format="1" style:num-suffix="."/>
              </text:outline-style>
            </office:styles>
            <office:automatic-styles>
              <style:page-layout style:name="pm1">
                <style:page-layout-properties fo:page-width="300pt" fo:page-height="200pt" fo:margin="36pt"/>
              </style:page-layout>
            </office:automatic-styles>
            <office:master-styles>
              <style:master-page style:name="Standard" style:page-layout-name="pm1">
                <style:footer><text:p>Pg <text:page-number>1</text:page-number>/<text:page-count>1</text:page-count></text:p></style:footer>
              </style:master-page>
            </office:master-styles>
        </office:document-styles>"#;
        let content = br##"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
            xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
            xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
            xmlns:xlink="http://www.w3.org/1999/xlink"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:automatic-styles>
              <style:style style:name="PBreak" style:family="paragraph">
                <style:paragraph-properties fo:break-before="page"/>
              </style:style>
              <style:style style:name="SubPct" style:family="text">
                <style:text-properties style:text-position="-33% 58%"/>
              </style:style>
              <style:style style:name="SupPct" style:family="text">
                <style:text-properties style:text-position="33% 58%"/>
              </style:style>
              <style:style style:name="BasePct" style:family="text" style:parent-style-name="SupPct">
                <style:text-properties style:text-position="0% 100%"/>
              </style:style>
            </office:automatic-styles>
            <office:body><office:text>
              <text:h text:outline-level="1">First</text:h>
              <text:p><text:a xlink:href="#TargetMark">Jump</text:a> H<text:span text:style-name="SubPct">2</text:span>O x<text:span text:style-name="SupPct">3</text:span><text:span text:style-name="BasePct">y</text:span></text:p>
              <draw:custom-shape><text:p>CalloutBox</text:p><draw:enhanced-geometry draw:type="diamond"/></draw:custom-shape>
              <table:table><table:table-row-group><table:table-row><table:table-cell><text:p>GroupedCell</text:p></table:table-cell></table:table-row></table:table-row-group></table:table>
              <text:p text:style-name="PBreak"><text:bookmark text:name="TargetMark"/>DestinationPage</text:p>
            </office:text></office:body>
        </office:document-content>"##;
        let file = zip(&[
            ("mimetype", b"application/vnd.oasis.opendocument.text"),
            ("styles.xml", styles),
            ("content.xml", content),
        ]);

        assert_eq!(parse_text_position("-33% 58%"), Some(TextPos::Sub(0.58)));
        assert_eq!(parse_text_position("33% 58%"), Some(TextPos::Super(0.58)));
        assert_eq!(parse_text_position("0% 100%"), Some(TextPos::Normal));

        let doc = open(file, &test_options()).expect("opens ODT");
        assert_eq!(doc.outline()[0].title, "1. First");
        let p0 = page_strings(&doc, 0);
        let p1 = page_strings(&doc, 1);
        assert!(p0.contains("Pg 1/2"), "page 1 footer: {p0}");
        assert!(p0.contains("CalloutBox"), "shape text: {p0}");
        assert!(p0.contains("GroupedCell"), "row-group cell: {p0}");
        assert!(p1.contains("Pg 2/2"), "page 2 footer: {p1}");

        let links = doc.links(0).expect("page 0 links");
        assert_eq!(links.len(), 1);
        assert!(
            matches!(links[0].target, LinkTarget::Internal(dest) if dest.page == 1),
            "expected internal link to page 1, got {:?}",
            links[0].target
        );
    }
}
