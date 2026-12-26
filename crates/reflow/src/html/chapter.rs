//! One HTML file: its style sheets, its pages, and what is on them.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use rupdf_core::{CancelToken, Cancelled, Matrix, Rect};
use rupdf_display::{DisplayList, Layout};

use super::boxes::{self, BoxTree, Resume};
use super::counters::CounterStyle;
use super::css::cascade::Origin;
use super::css::page::PageSize;
use super::css::{
    Break, Cascade, Content, ContentItem, MarginBox, MediaContext, PIXEL, PageQuery, PageStyle,
    Rgba, Sides, Style, Styler, Stylesheet, VerticalAlign, WritingMode,
};
use super::dom::{Dom, NodeId};
use super::layout::{self, Fragment, Room, Strip};
use super::marks::{Mark, Marks};
use super::pages::{
    Cursor, FOOTNOTE_GAP_BELOW, FOOTNOTE_ITEM_GAP, FOOTNOTE_RULE_HEIGHT, FootnoteEntry, Slice,
    Slicer,
};
use super::paint::{Painter, View};
use super::parse::{self, Parsed};
use super::resource::{Fonts, Resources, resolve_reference};
use super::{HtmlSource, PageSizing};
use crate::fixed::uri;

/// Most style sheets of one chapter.
const MAX_SHEETS: usize = 1000;

/// Deepest nesting of `@import`.
const MAX_IMPORTS: usize = 16;

/// Most pages of one chapter.
const MAX_PAGES: usize = 100_000;

/// Smallest and largest side of a page in points.
const SIDES: (f32, f32) = (20.0, 100_000.0);

/// Least width and height that the margins leave for the content.
const LEAST_CONTENT: f32 = 10.0;

/// The rules for elements that no style sheet mentions.
static DEFAULT_SHEET: LazyLock<Stylesheet> =
    LazyLock::new(|| Stylesheet::parse(include_str!("css/default.css"), ""));

/// The same without margins, for pages with a size of their own.
static FIXED_SHEET: LazyLock<Stylesheet> = LazyLock::new(|| {
    let mut sheet = Stylesheet::parse(include_str!("css/default.css"), "");
    sheet.pages.clear();
    sheet
});

/// A style sheet, with the `@import` rules that led to it.
#[derive(Debug)]
struct LoadedSheet {
    sheet: Arc<Stylesheet>,
    /// Sheets around it with the index of the import in each.
    path: Vec<(Arc<Stylesheet>, usize)>,
}

impl LoadedSheet {
    fn applies(&self, context: &MediaContext) -> bool {
        self.path.iter().all(|(sheet, index)| {
            let import = sheet.imports.get(*index);
            sheet.applies(context) && import.is_some_and(|import| import.applies(context))
        })
    }
}

/// A heading of the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Heading {
    pub(super) node: NodeId,
    /// 1 for the highest.
    pub(super) level: u8,
    pub(super) title: String,
}

/// A parsed file with its style sheets, shared by all layouts.
#[derive(Debug)]
pub(super) struct Document {
    pub(super) dom: Dom,
    pub(super) base: String,
    page: PageSizing,
    viewport: (Option<f32>, Option<f32>),
    sheets: Vec<LoadedSheet>,
}

impl Document {
    pub(super) fn new(source: &HtmlSource, resources: &Resources) -> Self {
        let Parsed { dom, warnings } = parse::parse(source);
        for warning in warnings {
            resources.diagnostics.warn(warning);
        }
        Self::with_dom(dom, source, resources)
    }

    /// Creates a document from a tree. The markup of the source is not read.
    pub(super) fn with_dom(dom: Dom, source: &HtmlSource, resources: &Resources) -> Self {
        let mut loader = SheetLoader {
            resources,
            sheets: Vec::new(),
        };
        for css in &source.css {
            let sheet = Stylesheet::parse(css, &source.base);
            loader.add(sheet, &mut Vec::new(), &mut Vec::new());
        }
        for node in dom.descendants(dom.root()) {
            let media = dom.attribute(node, "media").unwrap_or_default();
            if dom.is_html(node, "style") || dom.name(node) == Some("style") {
                let sheet = Stylesheet::parse(&dom.text(node), &source.base).with_media(media);
                loader.add(sheet, &mut Vec::new(), &mut Vec::new());
            } else if dom.is_html(node, "link") && is_stylesheet(&dom, node) {
                let Some(href) = dom.attribute(node, "href") else {
                    continue;
                };
                let address = resolve_reference(&source.base, href);
                if let Some(sheet) = loader.read(&address) {
                    let sheet = sheet.with_media(media);
                    loader.add(sheet, &mut Vec::new(), &mut vec![address]);
                }
            }
        }
        let viewport = parse_viewport(&dom);
        Self {
            sheets: loader.sheets,
            dom,
            base: source.base.clone(),
            page: source.page,
            viewport,
        }
    }

    fn effective_viewport(&self, uses_document: bool) -> (Option<f32>, Option<f32>) {
        if self.page == PageSizing::Document && uses_document {
            self.viewport
        } else {
            (None, None)
        }
    }

    /// Returns the sheets for a layout, those of the reader last.
    fn sheets<'s>(
        &'s self,
        reader: &'s [LoadedSheet],
        uses_document: bool,
        context: MediaContext,
    ) -> impl Iterator<Item = (Origin, &'s Stylesheet)> {
        let (vw, vh) = self.effective_viewport(uses_document);
        let default =
            if matches!(self.page, PageSizing::Fixed { .. }) || (vw.is_some() && vh.is_some()) {
                &*FIXED_SHEET
            } else {
                &*DEFAULT_SHEET
            };
        let own = self.sheets.iter().filter(move |_| uses_document);
        let own = own.map(|sheet| (Origin::Document, sheet));
        let reader = reader.iter().map(|sheet| (Origin::Reader, sheet));
        let loaded = own
            .chain(reader)
            .filter(move |(_, sheet)| sheet.applies(&context))
            .map(|(origin, sheet)| (origin, &*sheet.sheet));
        std::iter::once((Origin::Default, default)).chain(loaded)
    }

    /// Finds the element with an `id`, or the anchor with a `name`.
    pub(super) fn find_id(&self, id: &str) -> Option<NodeId> {
        let find = |id: &str| {
            let mut named = None;
            for node in self.dom.descendants(self.dom.root()) {
                if self.dom.attribute(node, "id") == Some(id) {
                    return Some(node);
                }
                if named.is_none()
                    && self.dom.is_html(node, "a")
                    && self.dom.attribute(node, "name") == Some(id)
                {
                    named = Some(node);
                }
            }
            named
        };
        find(id).or_else(|| {
            let decoded = uri::percent_decode(id);
            (decoded != id).then(|| find(&decoded)).flatten()
        })
    }

    /// Returns the headings in document order.
    pub(super) fn headings(&self) -> Vec<Heading> {
        let dom = &self.dom;
        dom.descendants(dom.root())
            .filter_map(|node| {
                let level = match dom.name(node)?.as_bytes() {
                    [b'h', digit @ b'1'..=b'6'] => digit - b'0',
                    _ => return None,
                };
                let title: Vec<String> = dom
                    .text(node)
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect();
                let title = title.join(" ");
                (!title.is_empty()).then_some(Heading { node, level, title })
            })
            .collect()
    }

    /// Returns the text of the `title` element.
    pub(super) fn title(&self) -> Option<String> {
        let title = self.dom.find(self.dom.root(), "title", None)?;
        let words: Vec<String> = self
            .dom
            .text(title)
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        Some(words.join(" ")).filter(|title| !title.is_empty())
    }

    /// Returns the content of a `meta` element.
    pub(super) fn meta(&self, name: &str) -> Option<String> {
        let dom = &self.dom;
        let node = dom.descendants(dom.root()).find(|&node| {
            (dom.is_html(node, "meta") || dom.name(node) == Some("meta"))
                && dom
                    .attribute(node, "name")
                    .is_some_and(|own| own.eq_ignore_ascii_case(name))
        })?;
        let content = dom.attribute(node, "content")?.trim();
        (!content.is_empty()).then(|| content.to_owned())
    }

    /// Returns the language of the document.
    pub(super) fn language(&self) -> Option<String> {
        let root = self.dom.child_elements(self.dom.root()).next()?;
        ["lang", "xml:lang"]
            .into_iter()
            .find_map(|name| self.dom.attribute(root, name))
            .filter(|language| !language.trim().is_empty())
            .map(|language| language.trim().to_owned())
    }
}

fn is_stylesheet(dom: &Dom, node: NodeId) -> bool {
    let relation = dom.attribute(node, "rel").unwrap_or_default();
    let has = |word: &str| {
        relation
            .split_ascii_whitespace()
            .any(|own| own.eq_ignore_ascii_case(word))
    };
    has("stylesheet") && !has("alternate")
}

/// Parses explicit `<meta name="viewport" content="width=..., height=...">` dimensions in points.
fn parse_viewport(dom: &Dom) -> (Option<f32>, Option<f32>) {
    let node = dom.descendants(dom.root()).find(|&node| {
        (dom.is_html(node, "meta") || dom.name(node) == Some("meta"))
            && dom
                .attribute(node, "name")
                .is_some_and(|own| own.eq_ignore_ascii_case("viewport"))
    });
    let Some(content) = node.and_then(|node| dom.attribute(node, "content")) else {
        return (None, None);
    };
    let mut width = None;
    let mut height = None;
    for chunk in content.split([',', ';']) {
        let chunk = chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        let eq_count = chunk.bytes().filter(|&b| b == b'=').count();
        if eq_count > 1 {
            for part in chunk.split_ascii_whitespace() {
                if let Some((key, value)) = part.split_once('=') {
                    assign_viewport_side(key, value, &mut width, &mut height);
                }
            }
        } else if let Some((key, value)) = chunk.split_once('=') {
            assign_viewport_side(key, value, &mut width, &mut height);
        }
    }
    (width, height)
}

fn assign_viewport_side(key: &str, value: &str, width: &mut Option<f32>, height: &mut Option<f32>) {
    let key = key.trim();
    if key.eq_ignore_ascii_case("width") {
        if let Some(points) = parse_viewport_length(value) {
            *width = Some(points);
        }
    } else if key.eq_ignore_ascii_case("height")
        && let Some(points) = parse_viewport_length(value)
    {
        *height = Some(points);
    }
}

fn parse_viewport_length(raw: &str) -> Option<f32> {
    let token = raw.split_ascii_whitespace().next()?.trim();
    if token.is_empty() || token.ends_with('%') {
        return None;
    }
    let lower = token.to_ascii_lowercase();
    if matches!(lower.as_str(), "device-width" | "device-height" | "auto") {
        return None;
    }
    let split_at = lower
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '+' | '-')))
        .unwrap_or(lower.len());
    let number: f32 = lower[..split_at]
        .parse()
        .ok()
        .filter(|value: &f32| value.is_finite() && *value > 0.0)?;
    let factor = match lower[split_at..].trim() {
        "" | "px" => PIXEL,
        "pt" => 1.0,
        "in" => 72.0,
        "cm" => 72.0 / 2.54,
        "mm" => 72.0 / 25.4,
        "q" => 72.0 / 101.6,
        "pc" => 12.0,
        _ => return None,
    };
    Some(number * factor)
}

struct SheetLoader<'r> {
    resources: &'r Resources,
    sheets: Vec<LoadedSheet>,
}

impl SheetLoader<'_> {
    fn read(&self, address: &str) -> Option<Stylesheet> {
        let text = super::decode_html(&self.resources.read(address)?);
        let base = uri::resolve("", address).unwrap_or_default();
        Some(Stylesheet::parse(&text, &base))
    }

    /// Adds the imports of a sheet and then the sheet. `open` holds the addresses of the sheets
    /// around it.
    fn add(
        &mut self,
        sheet: Stylesheet,
        path: &mut Vec<(Arc<Stylesheet>, usize)>,
        open: &mut Vec<String>,
    ) {
        let sheet = Arc::new(sheet);
        for (index, import) in sheet.imports.iter().enumerate() {
            let address = &import.address;
            if path.len() >= MAX_IMPORTS
                || self.sheets.len() >= MAX_SHEETS
                || open.contains(address)
            {
                continue;
            }
            if let Some(inner) = self.read(address) {
                path.push((Arc::clone(&sheet), index));
                open.push(address.clone());
                self.add(inner, path, open);
                open.pop();
                path.pop();
            }
        }
        if self.sheets.len() < MAX_SHEETS {
            self.sheets.push(LoadedSheet {
                sheet,
                path: path.clone(),
            });
        }
    }
}

/// The style rules of a document for one layout.
struct Rules<'d> {
    document: &'d Document,
    cascade: Cascade<'d>,
    fonts: Vec<super::css::FontFace>,
    uses_document: bool,
}

impl<'d> Rules<'d> {
    /// `reader` holds the sheets of the reader; `content` is the size of the usual page.
    fn new(document: &'d Document, reader: &'d [LoadedSheet], layout: &Layout) -> Self {
        let size = |value: f32, fallback: f32| if value.is_finite() { value } else { fallback };
        let uses_document = layout.document_css;
        let (vw, vh) = document.effective_viewport(uses_document);
        let (width, height) = match document.page {
            PageSizing::Fixed { width, height } => (width, height),
            _ => (vw.unwrap_or(layout.width), vh.unwrap_or(layout.height)),
        };
        let context = MediaContext {
            width: size(width, 420.0).max(1.0),
            height: size(height, 0.0).max(0.0),
            font_size: size(layout.font_size, 12.0).clamp(1.0, 1000.0),
        };
        let sheets = || document.sheets(reader, uses_document, context);
        let fonts = sheets()
            .filter(|(_, sheet)| sheet.applies(&context))
            .flat_map(|(_, sheet)| sheet.fonts.iter().cloned())
            .collect();
        Self {
            document,
            cascade: Cascade::new(sheets(), context),
            fonts,
            uses_document,
        }
    }

    fn boxes(
        &self,
        resources: &Resources,
        from: Option<&Resume>,
        cancel: &CancelToken,
    ) -> Result<BoxTree, Cancelled> {
        let Document { dom, base, .. } = self.document;
        let styler = Styler::new(&self.cascade, dom, base, self.uses_document);
        boxes::build(dom, styler, resources, base, from, cancel)
    }
}

/// The style sheets of the reader, which are the same for all chapters.
#[derive(Debug, Default)]
pub(super) struct ReaderCss(Vec<LoadedSheet>);

impl ReaderCss {
    pub(super) fn new(css: &str, resources: &Resources) -> Self {
        let mut loader = SheetLoader {
            resources,
            sheets: Vec::new(),
        };
        if !css.trim().is_empty() {
            loader.add(Stylesheet::parse(css, ""), &mut Vec::new(), &mut Vec::new());
        }
        Self(loader.sheets)
    }
}

/// A document laid out as one strip, for a [`Story`](super::Story).
#[derive(Debug)]
pub(super) struct Column {
    pub(super) strip: Strip,
    pub(super) mode: WritingMode,
    pub(super) marks: Marks,
    pub(super) slicer: Slicer,
}

impl Column {
    /// Lays out what follows `from`, a node with an offset in its text, for an area of the size of
    /// `layout`.
    pub(super) fn new(
        document: &Document,
        reader: &ReaderCss,
        layout: &Layout,
        from: Option<&Resume>,
        resources: &Arc<Resources>,
        cancel: &CancelToken,
    ) -> Result<Self, Cancelled> {
        let rules = Rules::new(document, &reader.0, layout);
        let tree = rules.boxes(resources, from, cancel)?;
        let mode = tree.root_style().writing_mode;
        let (width, height) = if mode.is_vertical() {
            (layout.height, layout.width)
        } else {
            (layout.width, layout.height)
        };
        let room = Room {
            width,
            height: Some(height).filter(|height| height.is_finite() && *height > 0.0),
            named: Vec::new(),
        };
        let fonts = Fonts::new(rules.fonts, Arc::clone(resources));
        let strip = layout::lay_out(&tree, &fonts, &room, cancel)?;
        Ok(Self {
            marks: Marks::collect(&strip.root),
            slicer: Slicer::new(&strip.root, room.height.unwrap_or(f32::INFINITY)),
            strip,
            mode,
        })
    }
}

/// The size, margins, and margin boxes of a kind of page.
#[derive(Debug)]
struct PageSetup {
    size: (f32, f32),
    is_endless: bool,
    margin: Sides<f32>,
    border: Sides<f32>,
    padding: Sides<f32>,
    style: PageStyle,
}

impl PageSetup {
    fn new(
        style: PageStyle,
        sizing: PageSizing,
        viewport: (Option<f32>, Option<f32>),
        layout: &Layout,
    ) -> Self {
        let clamp = |side: f32, fallback: f32| {
            if side.is_finite() {
                side.clamp(SIDES.0, SIDES.1)
            } else {
                fallback
            }
        };
        let mut is_endless = layout.height.is_nan() || layout.height <= 0.0;
        let mut size = (clamp(layout.width, 420.0), clamp(layout.height, 595.0));
        if sizing == PageSizing::Document {
            if let Some(vw) = viewport.0 {
                size.0 = clamp(vw, size.0);
            }
            if let Some(vh) = viewport.1 {
                size.1 = clamp(vh, size.1);
                is_endless = false;
            }
        }
        match (sizing, style.size) {
            (PageSizing::Fixed { width, height }, _) => {
                size = (clamp(width, size.0), clamp(height, size.1));
                is_endless = false;
            }
            (PageSizing::Document, Some(PageSize::Fixed(width, height))) => {
                size = (clamp(width, size.0), clamp(height, size.1));
                is_endless = false;
            }
            (PageSizing::Document, Some(PageSize::Portrait)) if !is_endless => {
                size = (size.0.min(size.1), size.0.max(size.1));
            }
            (PageSizing::Document, Some(PageSize::Landscape)) if !is_endless => {
                size = (size.0.max(size.1), size.0.min(size.1));
            }
            _ => {}
        }
        let own = &style.style;
        let across = |side: &Option<super::css::Length>, whole: f32| {
            side.as_ref().map_or(0.0, |side| side.resolve(whole))
        };
        let mut margin = Sides {
            top: across(&own.margin.top, size.1),
            right: across(&own.margin.right, size.0),
            bottom: across(&own.margin.bottom, size.1),
            left: across(&own.margin.left, size.0),
        };
        let border = own.border_width;
        let mut padding = own.padding.map(|side| side.resolve(size.0).max(0.0));
        // Small pages keep some room for the text.
        let mut fit = |length: f32, start: fn(&mut Sides<f32>) -> [&mut f32; 2], edge: f32| {
            let used: f32 = [&mut margin, &mut padding]
                .into_iter()
                .flat_map(start)
                .map(|side| *side)
                .sum();
            let most = (length - edge - LEAST_CONTENT).max(0.0);
            if used > most {
                for side in [&mut margin, &mut padding].into_iter().flat_map(start) {
                    *side *= most / used;
                }
            }
        };
        fn horizontal(sides: &mut Sides<f32>) -> [&mut f32; 2] {
            [&mut sides.left, &mut sides.right]
        }
        fn vertical(sides: &mut Sides<f32>) -> [&mut f32; 2] {
            [&mut sides.top, &mut sides.bottom]
        }
        fit(size.0, horizontal, border.width());
        if !is_endless {
            fit(size.1, vertical, border.height());
        }
        Self {
            size,
            is_endless,
            margin,
            border,
            padding,
            style,
        }
    }

    fn shows_page_count(&self) -> bool {
        let is_count = |item: &ContentItem| {
            matches!(item, ContentItem::Counter(name, _) | ContentItem::Counters(name, ..)
                if &**name == "pages")
        };
        self.style.boxes.iter().any(|(_, style)| {
            matches!(&style.content, Content::Items(items) if items.iter().any(is_count))
        })
    }

    fn edges(&self) -> Sides<f32> {
        self.margin.plus(&self.border).plus(&self.padding)
    }

    /// Returns the area for the content on a page of the given size.
    fn area(&self, (width, height): (f32, f32)) -> Rect {
        let edges = self.edges();
        Rect::new(
            edges.left,
            edges.top,
            (width - edges.right).max(edges.left + 1.0),
            (height - edges.bottom).max(edges.top + 1.0),
        )
    }

    /// Returns the length of the lines, and the space across them unless it is endless.
    fn room(&self, mode: WritingMode) -> (f32, Option<f32>) {
        let area = self.area(self.size);
        match (mode.is_vertical(), self.is_endless) {
            (false, true) => (area.width(), None),
            (false, false) => (area.width(), Some(area.height())),
            // Endless pages with vertical lines grow to the side.
            (true, true) => (area.width(), None),
            (true, false) => (area.height(), Some(area.width())),
        }
    }
}

#[derive(Debug)]
struct Page {
    setup: Arc<PageSetup>,
    size: (f32, f32),
    /// `None` for a page left empty so that the next one is on the right side.
    slice: Option<Slice>,
    /// Indices into `Strip::footnotes` cited on this page, in citation order.
    footnotes: Vec<usize>,
}

/// Numbers that the margin boxes of a page show.
#[derive(Debug, Clone, Copy)]
pub(super) struct PageNumbers {
    pub(super) page: usize,
    pub(super) pages: usize,
}

/// A place on a page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Place {
    pub(super) page: usize,
    pub(super) x: f32,
    pub(super) y: f32,
}

/// A link on a page: its address, its title, and where it is.
#[derive(Debug, Clone)]
pub(super) struct PageLink {
    pub(super) address: String,
    pub(super) title: Option<String>,
    pub(super) areas: Vec<rupdf_core::Quad>,
}

/// A page with its links.
#[derive(Debug)]
pub(super) struct PageContent {
    pub(super) list: Arc<DisplayList>,
    pub(super) links: Vec<PageLink>,
}

/// A chapter cut into pages.
#[derive(Debug)]
pub(super) struct ChapterLayout {
    document: Arc<Document>,
    resources: Arc<Resources>,
    fonts: Fonts,
    strip: Strip,
    mode: WritingMode,
    pages: Vec<Page>,
    /// Indexes of the pages that are not left empty.
    filled: Vec<usize>,
    marks: Marks,
    footnote_marks: Vec<Marks>,
    shows_page_count: bool,
}

impl ChapterLayout {
    pub(super) fn new(
        document: Arc<Document>,
        reader: &ReaderCss,
        layout: &Layout,
        resources: Arc<Resources>,
        cancel: &CancelToken,
    ) -> Result<Self, Cancelled> {
        let rules = Rules::new(&document, &reader.0, layout);
        let tree = rules.boxes(&resources, None, cancel)?;
        let root = Arc::clone(tree.root_style());
        let mode = root.writing_mode;
        let mut setups = Setups {
            cascade: &rules.cascade,
            root: &root,
            sizing: document.page,
            viewport: document.effective_viewport(layout.document_css),
            layout,
            known: Vec::new(),
        };
        // Lines are as long as on an inner page.
        let usual = |name: &str, setups: &mut Setups<'_>| {
            setups
                .get(PageQuery {
                    name,
                    is_first: false,
                    is_left: false,
                    is_blank: false,
                })
                .room(mode)
        };
        let (width, height) = usual("", &mut setups);
        let names = tree.page_names();
        let named = names
            .into_iter()
            .map(|name| {
                let (width, height) = usual(&name, &mut setups);
                (name, width, height)
            })
            .collect();
        let room = Room {
            width,
            height,
            named,
        };
        let fonts = Fonts::new(rules.fonts.clone(), Arc::clone(&resources));
        let strip = layout::lay_out(&tree, &fonts, &room, cancel)?;
        if strip.is_cut {
            let base = &document.base;
            resources
                .diagnostics
                .warn(format!("the end of a chapter is missing: {base}"));
        }
        let marks = Marks::collect(&strip.root);
        let footnote_entries = collect_footnote_entries(&strip, &marks, &document.dom);
        let footnote_marks = strip
            .footnotes
            .iter()
            .map(|item| Marks::collect(&item.fragment))
            .collect();
        let pages = cut(
            &strip.root,
            &footnote_entries,
            &room,
            mode,
            &mut setups,
            cancel,
        )?;
        if pages.len() >= MAX_PAGES {
            resources.diagnostics.warn("a chapter has too many pages");
        }
        let filled = pages
            .iter()
            .enumerate()
            .filter(|(_, page)| page.slice.is_some())
            .map(|(index, _)| index)
            .collect();
        let shows_page_count = setups
            .known
            .iter()
            .any(|(.., setup)| setup.shows_page_count());
        drop(setups);
        drop(rules);
        Ok(Self {
            document,
            resources,
            fonts,
            strip,
            mode,
            pages,
            filled,
            marks,
            footnote_marks,
            shows_page_count,
        })
    }

    /// Returns the number of pages, at least 1.
    pub(super) const fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub(super) fn page_size(&self, page: usize) -> Option<(f32, f32)> {
        self.pages.get(page).map(|page| page.size)
    }

    /// Whether some page shows how many pages there are.
    pub(super) const fn shows_page_count(&self) -> bool {
        self.shows_page_count
    }

    /// Returns where a node is shown, or the text at an offset in it.
    pub(super) fn place(&self, node: NodeId, offset: usize) -> Option<Place> {
        if let Some(place) = self.footnote_place(node, offset) {
            return Some(place);
        }
        let mark = self.marks.find(node, offset)?;
        let page = self.page_of(mark);
        let own = self.pages.get(page)?;
        let slice = own.slice.as_ref()?;
        let area = own.setup.area(own.size);
        let across = slice.place(mark.y);
        let (x, y) = match self.mode {
            WritingMode::Horizontal => (area.x0 + mark.x, area.y0 + across),
            WritingMode::VerticalRl => (area.x1 - across, area.y0 + mark.x),
            WritingMode::VerticalLr => (area.x0 + across, area.y0 + mark.x),
        };
        Some(Place { page, x, y })
    }

    fn footnote_place(&self, node: NodeId, offset: usize) -> Option<Place> {
        if self.strip.footnotes.is_empty() {
            return None;
        }
        for (page_idx, own) in self.pages.iter().enumerate() {
            if own.footnotes.is_empty() {
                continue;
            }
            let area = own.setup.area(own.size);
            let Some((_, placements)) = self.footnote_positions(own, area) else {
                continue;
            };
            for (fn_idx, fn_y) in placements {
                let item = self.strip.footnotes.get(fn_idx)?;
                let in_subtree =
                    node >= item.def_node && item.end_node.is_none_or(|end| node < end);
                if !in_subtree {
                    continue;
                }
                let (local_x, local_y) = self
                    .footnote_marks
                    .get(fn_idx)
                    .and_then(|marks| marks.find(node, offset))
                    .map_or((0.0, 0.0), |mark| (mark.x, mark.y));
                let across = fn_y + local_y;
                let (x, y) = match self.mode {
                    WritingMode::Horizontal => (area.x0 + local_x, area.y0 + across),
                    WritingMode::VerticalRl => (area.x1 - across, area.y0 + local_x),
                    WritingMode::VerticalLr => (area.x0 + across, area.y0 + local_x),
                };
                return Some(Place {
                    page: page_idx,
                    x,
                    y,
                });
            }
        }
        None
    }

    fn footnote_positions(&self, own: &Page, area: Rect) -> Option<(f32, Vec<(usize, f32)>)> {
        if own.footnotes.is_empty() {
            return None;
        }
        let slice = own.slice.as_ref()?;
        let items_height: f32 = own
            .footnotes
            .iter()
            .filter_map(|&idx| self.strip.footnotes.get(idx))
            .map(|item| item.fragment.height.max(0.0))
            .sum::<f32>()
            + (own.footnotes.len().saturating_sub(1) as f32) * FOOTNOTE_ITEM_GAP;
        let block_height = FOOTNOTE_RULE_HEIGHT + FOOTNOTE_GAP_BELOW + items_height;
        let across_room = if self.mode.is_vertical() {
            area.width()
        } else {
            area.height()
        };
        let min_top = (slice.height() + 2.0).min(across_room);
        let rule_y = (across_room - block_height).max(min_top);
        let mut cursor_y = rule_y + FOOTNOTE_RULE_HEIGHT + FOOTNOTE_GAP_BELOW;
        let mut placements = Vec::with_capacity(own.footnotes.len());
        for &idx in &own.footnotes {
            if let Some(item) = self.strip.footnotes.get(idx) {
                placements.push((idx, cursor_y));
                cursor_y += item.fragment.height.max(0.0) + FOOTNOTE_ITEM_GAP;
            }
        }
        Some((rule_y, placements))
    }

    fn page_of(&self, mark: &Mark) -> usize {
        let at = self.filled.partition_point(|&page| {
            let slice = self.pages.get(page).and_then(|page| page.slice.as_ref());
            slice.is_some_and(|slice| !slice.reaches(mark.unit.0, mark.unit.1))
        });
        let last = self.filled.last();
        self.filled.get(at).or(last).copied().unwrap_or(0)
    }

    /// Returns the first piece of text or image on a page.
    pub(super) fn first_on(&self, page: usize) -> Option<(NodeId, usize)> {
        // Empty pages show nothing; the next one counts.
        let page = self.filled.iter().copied().find(|&own| own >= page)?;
        self.marks
            .iter()
            .find(|mark| self.page_of(mark) == page)
            .map(|mark| (mark.node, mark.offset))
    }

    /// Draws a page.
    pub(super) fn paint(
        &self,
        page: usize,
        numbers: PageNumbers,
        cancel: &CancelToken,
    ) -> Result<Option<PageContent>, Cancelled> {
        let Some(own) = self.pages.get(page) else {
            return Ok(None);
        };
        let setup = &own.setup;
        let bounds = Rect::new(0.0, 0.0, own.size.0, own.size.1);
        let dom = &self.document.dom;
        let mut painter = Painter::new(bounds, dom, &self.resources, cancel);
        let page_style = &setup.style.style;
        if page_style.has_background() {
            painter.canvas(page_style, None);
        }
        if let Some(root) = canvas_of(&self.strip.root, dom) {
            painter.canvas(&root.style, root.node);
        }
        let area = setup.area(own.size);
        if setup.border.width() + setup.border.height() > 0.0 {
            let (border, padding) = (&setup.border, &setup.padding);
            let edges = border.plus(padding);
            let outside = Rect::new(
                area.x0 - edges.left,
                area.y0 - edges.top,
                area.x1 + edges.right,
                area.y1 + edges.bottom,
            );
            painter.page_box(page_style, outside, border, padding);
        }
        for (kind, style) in &setup.style.boxes {
            self.margin_box(&mut painter, *kind, style, own, numbers, cancel)?;
        }
        let view = View::new(self.mode, area, Matrix::IDENTITY);
        if let Some(slice) = &own.slice {
            painter.slice(&self.strip.root, slice, 0.0, 0.0, view);
            for placed in &self.strip.fixed {
                let is_first = self.filled.first() == Some(&page);
                painter.fixed(&placed.fragment, placed.x, placed.y, view, !is_first);
            }
            if let Some((rule_y, placements)) = self.footnote_positions(own, area) {
                let along_room = if self.mode.is_vertical() {
                    area.height()
                } else {
                    area.width()
                };
                let rule_width = (along_room * 0.35).clamp(12.0, 144.0).min(along_room);
                let is_rtl = self
                    .strip
                    .footnotes
                    .first()
                    .is_some_and(|item| item.fragment.style.is_right_to_left());
                let rule_x = if is_rtl {
                    (along_room - rule_width).max(0.0)
                } else {
                    0.0
                };
                let base_color = self
                    .strip
                    .footnotes
                    .first()
                    .map_or(self.strip.root.style.color, |item| {
                        item.fragment.style.color
                    });
                let rule_color = Rgba {
                    rgb: base_color.rgb,
                    alpha: (base_color.alpha * 0.45).clamp(0.15, 1.0),
                };
                painter.footnote_rule(
                    rule_x,
                    rule_y,
                    rule_width,
                    FOOTNOTE_RULE_HEIGHT,
                    rule_color,
                    view,
                );
                for (fn_idx, fn_y) in placements {
                    if let Some(item) = self.strip.footnotes.get(fn_idx) {
                        painter.fixed(&item.fragment, 0.0, fn_y, view, false);
                    }
                }
            }
        }
        cancel.check()?;
        let painted = painter.finish();
        let links = painted
            .links
            .into_iter()
            .filter_map(|(node, areas)| {
                let href = dom.attribute(node, "href")?;
                Some(PageLink {
                    address: resolve_reference(&self.document.base, href),
                    title: dom.attribute(node, "title").map(str::to_owned),
                    areas,
                })
            })
            .collect();
        Ok(Some(PageContent {
            list: Arc::new(painted.list),
            links,
        }))
    }

    /// Draws a box in the margin of a page.
    fn margin_box(
        &self,
        painter: &mut Painter<'_>,
        kind: MarginBox,
        style: &Arc<Style>,
        page: &Page,
        numbers: PageNumbers,
        cancel: &CancelToken,
    ) -> Result<(), Cancelled> {
        let Some(text) = margin_text(style, numbers) else {
            return Ok(());
        };
        let margin = &page.setup.margin;
        let (width, height) = page.size;
        let (left, right) = (margin.left, width - margin.right);
        let (top, bottom) = (margin.top, height - margin.bottom);
        // shortcut: boxes on one side of the page all have its whole length and overlap if their
        // texts are long. Share the length as CSS Paged Media 5.3 says if that turns up.
        let area = match kind {
            MarginBox::TopLeftCorner => Rect::new(0.0, 0.0, left, top),
            MarginBox::TopLeft | MarginBox::TopCenter | MarginBox::TopRight => {
                Rect::new(left, 0.0, right, top)
            }
            MarginBox::TopRightCorner => Rect::new(right, 0.0, width, top),
            MarginBox::RightTop | MarginBox::RightMiddle | MarginBox::RightBottom => {
                Rect::new(right, top, width, bottom)
            }
            MarginBox::BottomRightCorner => Rect::new(right, bottom, width, height),
            MarginBox::BottomLeft | MarginBox::BottomCenter | MarginBox::BottomRight => {
                Rect::new(left, bottom, right, height)
            }
            MarginBox::BottomLeftCorner => Rect::new(0.0, bottom, left, height),
            MarginBox::LeftTop | MarginBox::LeftMiddle | MarginBox::LeftBottom => {
                Rect::new(0.0, top, left, bottom)
            }
        };
        if area.width() < 1.0 || area.height() < 1.0 {
            return Ok(());
        }
        let tree = BoxTree::of_text(style, &text);
        let room = Room {
            width: area.width(),
            height: None,
            named: Vec::new(),
        };
        let strip = layout::lay_out(&tree, &self.fonts, &room, cancel)?;
        let free = area.height() - strip.root.height;
        let shift = match style.vertical_align {
            VerticalAlign::Top => 0.0,
            VerticalAlign::Bottom => free,
            _ => free / 2.0,
        };
        let view = View::new(WritingMode::Horizontal, area, Matrix::IDENTITY);
        painter.fixed(&strip.root, 0.0, shift, view, true);
        Ok(())
    }
}

/// Finds the page styles for a chapter, and remembers them.
struct Setups<'s> {
    cascade: &'s Cascade<'s>,
    root: &'s Arc<Style>,
    sizing: PageSizing,
    viewport: (Option<f32>, Option<f32>),
    layout: &'s Layout,
    known: Vec<(String, [bool; 3], Arc<PageSetup>)>,
}

impl Setups<'_> {
    fn get(&mut self, query: PageQuery<'_>) -> Arc<PageSetup> {
        let flags = [query.is_first, query.is_left, query.is_blank];
        let known = self
            .known
            .iter()
            .find(|(name, own, _)| name == query.name && *own == flags);
        if let Some((.., setup)) = known {
            return Arc::clone(setup);
        }
        let style = self.cascade.page_style(&query, self.root);
        let setup = Arc::new(PageSetup::new(
            style,
            self.sizing,
            self.viewport,
            self.layout,
        ));
        self.known
            .push((query.name.to_owned(), flags, Arc::clone(&setup)));
        setup
    }
}

fn collect_footnote_entries(strip: &Strip, marks: &Marks, dom: &Dom) -> Vec<FootnoteEntry> {
    let mut entries = Vec::with_capacity(strip.footnotes.len());
    for (index, item) in strip.footnotes.iter().enumerate() {
        let mut earliest: Option<(f32, usize)> = None;
        for &cite_node in &item.citations {
            let after = dom.following_outside(cite_node, dom.root());
            if let Some(mark) = marks.within(cite_node, after).first() {
                let bottom = mark.unit.1;
                let order = cite_node.index();
                earliest = Some(match earliest {
                    None => (bottom, order),
                    Some((prev_b, prev_o)) => {
                        if bottom.total_cmp(&prev_b).then_with(|| order.cmp(&prev_o))
                            == std::cmp::Ordering::Less
                        {
                            (bottom, order)
                        } else {
                            (prev_b, prev_o)
                        }
                    }
                });
            }
        }
        if let Some((cite_bottom, cite_order)) = earliest {
            entries.push(FootnoteEntry {
                index,
                cite_bottom,
                cite_order,
                height: item.fragment.height,
            });
        }
    }
    entries
}

/// Cuts a strip into pages.
fn cut(
    strip: &Fragment,
    footnotes: &[FootnoteEntry],
    room: &Room,
    mode: WritingMode,
    setups: &mut Setups<'_>,
    cancel: &CancelToken,
) -> Result<Vec<Page>, Cancelled> {
    let slicer =
        Slicer::new(strip, room.height.unwrap_or(f32::INFINITY)).with_footnotes(footnotes.to_vec());
    let is_single = matches!(setups.sizing, PageSizing::Fixed { .. });
    let mut pages: Vec<Page> = Vec::new();
    let mut cursor = Some(Cursor::default());
    while let Some(from) = cursor.filter(|_| pages.len() < MAX_PAGES) {
        cancel.check()?;
        // The first page of a chapter is on the right.
        let is_left = pages.len() % 2 == 1;
        let setup = setups.get(PageQuery {
            name: slicer.name(from),
            is_first: pages.is_empty(),
            is_left,
            is_blank: false,
        });
        let height = setup.room(mode).1.filter(|_| !is_single);
        let (slice, next) = slicer.slice(from, height.unwrap_or(f32::INFINITY));
        let page_footnotes = slicer.footnotes_in(&slice);
        let mut size = setup.size;
        if setup.is_endless {
            let edges = setup.edges();
            let fn_extra = slicer.footnote_height(slice.main.shown, slice.main.bottom);
            if mode.is_vertical() {
                // The lines have the length that a page is wide.
                size = (
                    slice.height() + fn_extra + edges.width(),
                    room.width + edges.height(),
                );
            } else {
                size.1 = slice.height() + fn_extra + edges.height();
            }
            size = (size.0.max(SIDES.0), size.1.max(SIDES.0));
        }
        pages.push(Page {
            setup,
            size,
            slice: Some(slice),
            footnotes: page_footnotes,
        });
        cursor = next.filter(|_| !is_single);
        let is_next_left = pages.len() % 2 == 1;
        let is_wrong = match slice.next_side {
            Some(Break::Left) => !is_next_left,
            Some(Break::Right) => is_next_left,
            _ => false,
        };
        if is_wrong && cursor.is_some() {
            let setup = setups.get(PageQuery {
                name: "",
                is_first: false,
                is_left: is_next_left,
                is_blank: true,
            });
            pages.push(Page {
                size: setup.size,
                setup,
                slice: None,
                footnotes: Vec::new(),
            });
        }
    }
    Ok(pages)
}

/// Finds the element whose background covers the page: the root, or else the body.
fn canvas_of<'f>(strip: &'f Fragment, dom: &Dom) -> Option<&'f Fragment> {
    let root = &strip.children.first()?.fragment;
    if root.style.has_background() {
        return Some(root);
    }
    root.children
        .iter()
        .map(|child| &*child.fragment)
        .find(|child| child.node.is_some_and(|node| dom.is_html(node, "body")))
        .filter(|body| body.style.has_background())
}

/// Returns the text of a margin box, or `None` if there is no box.
fn margin_text(style: &Style, numbers: PageNumbers) -> Option<String> {
    let Content::Items(items) = &style.content else {
        return None;
    };
    let number = |name: &str, kind: &CounterStyle| {
        let value = match name {
            "page" => numbers.page,
            "pages" => numbers.pages,
            _ => 0,
        };
        kind.format(i32::try_from(value).unwrap_or(i32::MAX))
    };
    let mut text = String::new();
    for item in items.iter() {
        let part: Cow<'_, str> = match item {
            ContentItem::Text(text) => Cow::Borrowed(text),
            ContentItem::Counter(name, kind) | ContentItem::Counters(name, _, kind) => {
                number(name, kind).into()
            }
            ContentItem::OpenQuote => "\u{201c}".into(),
            ContentItem::CloseQuote => "\u{201d}".into(),
            ContentItem::NoOpenQuote
            | ContentItem::NoCloseQuote
            | ContentItem::Attribute(_)
            | ContentItem::Image(_) => continue,
        };
        text.push_str(&part);
    }
    Some(text)
}
