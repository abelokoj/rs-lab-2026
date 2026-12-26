//! Turning elements and their styles into the boxes that are laid out.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rupdf_core::archive::normalize_name;
use rupdf_core::text::Script;
use rupdf_core::{CancelToken, Cancelled};

use super::counters::{Counters, LIST_ITEM, ListNumbering};
use super::css::{
    Break, Clear, Content, ContentItem, CssColor, CssImage, Display, Float, Length, ListPosition,
    ListStyle, Position, PseudoKind, Rgba, Sides, Size, Style, Styler, TextIndent, TextTransform,
    UnicodeBidi,
};
use super::dom::{Dom, Namespace, NodeId};
use super::math::{self, MathNode};
use super::resource::{Graphic, NaturalSize, Resources, resolve_reference};
use crate::fixed::uri;

/// Boxes nested deeper than this lose their own box: their content goes to the box around them.
/// Layout recurses once for each level.
const MAX_DEPTH: usize = 64;

/// Inline elements nested deeper than this get the style of the last one that is not.
const MAX_SPANS: usize = 128;

/// Most names of pages in one document.
const MAX_PAGE_NAMES: usize = 100;

/// Most bytes of text that `content` and markers may add to one document.
const MAX_GENERATED: usize = 64 << 20;

/// Stands for a box in the text of a paragraph.
pub(super) const OBJECT: char = '\u{fffc}';

/// Index of a box in its [`BoxTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct BoxId(u32);

/// A box with its style, before it has a size.
#[derive(Debug)]
pub(super) struct LayoutBox {
    pub(super) style: Arc<Style>,
    /// The element it stands for; `None` for boxes that only hold others.
    pub(super) node: Option<NodeId>,
    pub(super) kind: BoxKind,
    /// Style of the first line, if it differs.
    pub(super) first_line: Option<Arc<Style>>,
    /// The marker of a list item, which hangs beside the first line.
    pub(super) marker: Option<BoxId>,
}

#[derive(Debug)]
pub(super) enum BoxKind {
    /// Boxes below each other, with floats and positioned boxes among them.
    Blocks(Vec<BoxId>),
    /// Lines of text.
    Lines(Paragraph),
    Replaced(Replaced),
    Table(Table),
    Flex(Vec<BoxId>),
    Grid(Vec<BoxId>),
    Math(MathNode),
    /// Small text next to a base.
    Ruby {
        base: BoxId,
        text: BoxId,
    },
    /// A box whose text runs across that of the box around it.
    Turned(BoxId),
}

/// An image, or the place of one that is missing.
#[derive(Debug, Clone)]
pub(super) struct Replaced {
    pub(super) graphic: Option<Arc<Graphic>>,
    pub(super) natural: NaturalSize,
    pub(super) alternate: Option<Arc<str>>,
}

#[derive(Debug, Default)]
pub(super) struct Table {
    pub(super) captions: Vec<BoxId>,
    pub(super) columns: Vec<TableColumn>,
    pub(super) groups: Vec<RowGroup>,
}

impl Table {
    /// Drops everything before the current row except header and footer groups.
    fn drop_content(&mut self) {
        self.captions.clear();
        self.groups
            .retain(|group| matches!(group.kind, GroupKind::Head | GroupKind::Foot));
    }
}

/// Where a story continues after an area of a different width.
#[derive(Debug, Clone)]
pub(super) struct Resume {
    /// First unreached node and collapsed-text byte offset in document order.
    pub(super) main: (NodeId, usize),
    /// Per-cell progress for table rows that were split in a previous layout.
    pub(super) cells: HashMap<NodeId, CellResume>,
}

/// How a table cell continues when its row is re-laid out at a new width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CellResume {
    /// Cell still has content starting at `target`.
    At {
        target: (NodeId, usize),
        cut_top: bool,
    },
    /// Cell was already completely shown in an earlier placement.
    Done,
}

#[derive(Debug)]
pub(super) struct TableColumn {
    pub(super) style: Arc<Style>,
    pub(super) span: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GroupKind {
    Head,
    Body,
    Foot,
}

#[derive(Debug)]
pub(super) struct RowGroup {
    pub(super) kind: GroupKind,
    pub(super) style: Arc<Style>,
    pub(super) rows: Vec<Row>,
}

#[derive(Debug)]
pub(super) struct Row {
    pub(super) style: Arc<Style>,
    pub(super) cells: Vec<Cell>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Cell {
    pub(super) content: BoxId,
    pub(super) column_span: usize,
    /// 0 for a cell that reaches to the end of its group.
    pub(super) row_span: usize,
}

/// The inline content of a box.
#[derive(Debug, Default)]
pub(super) struct Paragraph {
    /// All text, with spaces collapsed. Boxes are marked by [`OBJECT`].
    pub(super) text: String,
    pub(super) items: Vec<InlineItem>,
    /// Inline elements. The first is the paragraph itself.
    pub(super) spans: Vec<Span>,
    /// Whether there is anything that needs a line.
    pub(super) has_lines: bool,
}

#[derive(Debug)]
pub(super) struct Span {
    pub(super) style: Arc<Style>,
    pub(super) node: Option<NodeId>,
    pub(super) parent: Option<usize>,
    /// Whether the element starts here, and is not the rest of one that a block interrupted.
    pub(super) is_start: bool,
    pub(super) is_end: bool,
}

/// Content of a paragraph at a byte offset of its text.
#[derive(Debug, Clone)]
pub(super) enum InlineItem {
    Text {
        start: usize,
        end: usize,
        span: usize,
        /// The text node, and how many bytes of its collapsed text come before.
        source: Option<(NodeId, usize)>,
    },
    Object {
        at: usize,
        span: usize,
        child: BoxId,
    },
    Float {
        at: usize,
        child: BoxId,
    },
    Absolute {
        at: usize,
        child: BoxId,
    },
    Open {
        at: usize,
        span: usize,
    },
    Close {
        at: usize,
        span: usize,
    },
    /// A forced end of the line, marked by a line feed in the text.
    Break {
        at: usize,
        span: usize,
        clear: Clear,
    },
}

impl InlineItem {
    pub(super) const fn at(&self) -> usize {
        match self {
            Self::Text { start: at, .. }
            | Self::Object { at, .. }
            | Self::Float { at, .. }
            | Self::Absolute { at, .. }
            | Self::Open { at, .. }
            | Self::Close { at, .. }
            | Self::Break { at, .. } => *at,
        }
    }
}

/// A cited footnote definition built out of normal flow for bottom-of-page placement.
#[derive(Debug, Clone)]
pub(super) struct FootnoteBox {
    pub(super) def_node: NodeId,
    /// First node outside `def_node`'s subtree, bounding `NodeId`s belonging to this footnote.
    pub(super) end_node: Option<NodeId>,
    pub(super) citations: Vec<NodeId>,
    pub(super) box_id: BoxId,
}

#[derive(Debug, Default)]
pub(super) struct BoxTree {
    boxes: Vec<LayoutBox>,
    pub(super) root: Option<BoxId>,
    pub(super) footnotes: Vec<FootnoteBox>,
}

impl BoxTree {
    pub(super) fn get(&self, id: BoxId) -> &LayoutBox {
        // IDs are only made by `push`, and boxes are never removed.
        &self.boxes[id.0 as usize]
    }

    /// Creates the box of a piece of generated text, such as a page number.
    pub(super) fn of_text(style: &Arc<Style>, text: &str) -> Self {
        let mut tree = Self::default();
        let mut paragraph = ParagraphBuilder::new(&style.anonymous(Display::Block), None);
        paragraph.push_text(text, style, None);
        let new = |style: Arc<Style>, kind: BoxKind| LayoutBox {
            style,
            node: None,
            kind,
            first_line: None,
            marker: None,
        };
        let lines = BoxKind::Lines(paragraph.finish());
        let lines = tree.push(new(style.anonymous(Display::Block), lines));
        tree.root = Some(tree.push(new(Arc::clone(style), BoxKind::Blocks(vec![lines]))));
        tree
    }

    /// Returns the style of the root element.
    pub(super) fn root_style(&self) -> &Arc<Style> {
        self.root
            .map_or(Style::initial(), |root| &self.get(root).style)
    }

    /// Returns the names of the pages that boxes ask for.
    pub(super) fn page_names(&self) -> Vec<Arc<str>> {
        let mut names: Vec<Arc<str>> = Vec::new();
        for item in &self.boxes {
            let name = &item.style.page;
            if !name.is_empty() && names.len() < MAX_PAGE_NAMES && !names.contains(name) {
                names.push(Arc::clone(name));
            }
        }
        names
    }

    fn push(&mut self, new: LayoutBox) -> BoxId {
        let id = u32::try_from(self.boxes.len()).expect("fewer boxes than 2^32");
        self.boxes.push(new);
        BoxId(id)
    }
}

/// Builds the boxes of a document, or of what is left of it from a place on: a node with an offset
/// in its text, plus any per-cell table split state.
pub(super) fn build(
    dom: &Dom,
    styler: Styler<'_>,
    resources: &Resources,
    base: &str,
    resume: Option<&Resume>,
    cancel: &CancelToken,
) -> Result<BoxTree, Cancelled> {
    let (from, cell_resumes) = match resume {
        Some(resume) => (Some(resume.main), resume.cells.clone()),
        None => (None, HashMap::new()),
    };
    let (cited_footnotes, skip_nodes) = if resume.is_none() {
        scan_footnotes(dom, base)
    } else {
        (Vec::new(), HashSet::new())
    };
    let mut builder = Builder {
        dom,
        styler,
        resources,
        base,
        cancel,
        tree: BoxTree::default(),
        counters: Counters::default(),
        level: 0,
        generated: 0,
        steps: 0,
        from,
        cell_resumes,
        skip_nodes,
        in_table_head: false,
        is_cut: false,
    };
    let Some(root) = dom.child_elements(dom.root()).next() else {
        return Ok(builder.tree);
    };
    let base_style = builder.styler.base_style();
    let mut style = builder.styler.style(root, &base_style);
    // The body decides how the lines of the page run.
    if !style.writing_mode.is_vertical() {
        let body = dom
            .child_elements(root)
            .find(|&child| dom.is_html(child, "body"));
        if let Some(body) = body {
            let body = builder.styler.style(body, &style);
            if body.writing_mode.is_vertical() {
                style = Arc::new(style.with_writing_mode(body.writing_mode));
            }
        }
    }
    if style.display != Display::None {
        let mut own = Style::clone(&style);
        own.display = own.display.blockified();
        builder.tree.root = Some(builder.element_box(root, &Arc::new(own), 0)?);
    }
    if builder.from.is_some() {
        // The place is not shown, so nothing is left after it.
        builder.tree.root = None;
    } else if !cited_footnotes.is_empty() {
        builder.build_footnotes(&base_style, cited_footnotes)?;
    }
    Ok(builder.tree)
}

fn has_token(attr: Option<&str>, needle: &str) -> bool {
    attr.is_some_and(|val| val.split_ascii_whitespace().any(|tok| tok == needle))
}

fn has_token_ci(attr: Option<&str>, needle: &str) -> bool {
    attr.is_some_and(|val| {
        val.split_ascii_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case(needle))
    })
}

fn is_footnote_definition(dom: &Dom, node: NodeId) -> bool {
    let Some(element) = dom.element(node) else {
        return false;
    };
    if has_token(dom.attribute(node, "class"), "rupdf-footnote-body") {
        return true;
    }
    let role = dom.attribute(node, "role");
    if has_token_ci(role, "doc-endnote") {
        return false;
    }
    if has_token_ci(role, "doc-footnote") {
        return true;
    }
    element.attributes.iter().any(|(key, val)| {
        (key.eq_ignore_ascii_case("epub:type") || key.ends_with(":type"))
            && val.split_ascii_whitespace().any(|tok| tok == "footnote")
    })
}

fn is_ancestor_or_self(dom: &Dom, ancestor: NodeId, node: NodeId) -> bool {
    std::iter::successors(Some(node), |&cur| dom.parent(cur)).any(|cur| cur == ancestor)
}

/// Finds footnote definitions in `dom` that are cited by same-chapter `#id` links.
///
/// Uncited footnote definitions and endnotes are excluded from the returned sets so they stay in
/// normal document flow.
fn scan_footnotes(dom: &Dom, base: &str) -> (Vec<(NodeId, Vec<NodeId>)>, HashSet<NodeId>) {
    let mut candidates: Vec<NodeId> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for node in dom.descendants(dom.root()) {
        if !is_footnote_definition(dom, node) {
            continue;
        }
        let Some(id) = dom
            .attribute(node, "id")
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let index = candidates.len();
        candidates.push(node);
        by_id.entry(id.to_owned()).or_insert(index);
        let decoded = uri::percent_decode(id);
        if decoded != id {
            by_id.entry(decoded).or_insert(index);
        }
    }
    if candidates.is_empty() {
        return (Vec::new(), HashSet::new());
    }

    let normalized_base = normalize_name(base);
    let mut citations: Vec<Vec<NodeId>> = vec![Vec::new(); candidates.len()];
    for node in dom.descendants(dom.root()) {
        let Some(href) = dom.attribute(node, "href") else {
            continue;
        };
        let (file_part, Some(frag)) = uri::split_fragment(href) else {
            continue;
        };
        let frag = frag.trim();
        if frag.is_empty() {
            continue;
        }
        let file_trimmed = file_part.trim();
        let same_chapter = file_trimmed.is_empty()
            || uri::resolve(base, file_trimmed).as_deref() == Some(normalized_base.as_str());
        if !same_chapter {
            continue;
        }
        let found = by_id.get(frag).copied().or_else(|| {
            let decoded = uri::percent_decode(frag);
            by_id.get(&decoded).copied()
        });
        let Some(def_idx) = found else {
            continue;
        };
        let def_node = candidates[def_idx];
        if !is_ancestor_or_self(dom, def_node, node) {
            citations[def_idx].push(node);
        }
    }

    let mut cited = Vec::new();
    let mut skip_nodes = HashSet::new();
    for (def_node, cites) in candidates.iter().copied().zip(citations) {
        if !cites.is_empty() {
            skip_nodes.insert(def_node);
            cited.push((def_node, cites));
        }
    }
    if skip_nodes.is_empty() {
        return (Vec::new(), HashSet::new());
    }

    // Hide dedicated footnote wrapper containers (`class~="rupdf-footnote-container"`) only when
    // every footnote definition inside them was cited, so uncited notes inside a container remain
    // visible in normal flow.
    for node in dom.descendants(dom.root()) {
        if !has_token(dom.attribute(node, "class"), "rupdf-footnote-container") {
            continue;
        }
        let mut has_cited = false;
        let mut has_uncited = false;
        for inner in dom.descendants(node) {
            if is_footnote_definition(dom, inner) {
                if skip_nodes.contains(&inner) {
                    has_cited = true;
                } else {
                    has_uncited = true;
                }
            }
        }
        if has_cited && !has_uncited {
            skip_nodes.insert(node);
        }
    }

    (cited, skip_nodes)
}

/// Some of the children of a node.
#[derive(Clone, Copy)]
struct Siblings {
    parent: NodeId,
    first: Option<NodeId>,
    /// The child after the last one.
    end: Option<NodeId>,
}

struct Builder<'b> {
    dom: &'b Dom,
    styler: Styler<'b>,
    resources: &'b Resources,
    base: &'b str,
    cancel: &'b CancelToken,
    tree: BoxTree,
    counters: Counters,
    /// How many elements are open.
    level: usize,
    generated: usize,
    steps: usize,
    /// Where the content starts, until it is found. What comes before is built, so that counters
    /// are right, and then dropped.
    from: Option<(NodeId, usize)>,
    /// Per-cell resume targets for multi-column table rows split across areas of differing widths.
    cell_resumes: HashMap<NodeId, CellResume>,
    /// Cited footnote nodes (and exhausted footnote containers) omitted from main flow.
    skip_nodes: HashSet<NodeId>,
    /// Whether the builder is currently inside a repeating `<thead>` group.
    in_table_head: bool,
    /// Whether something was dropped.
    is_cut: bool,
}

/// Content that is being collected for one box.
struct Flow {
    style: Arc<Style>,
    blocks: Vec<BoxId>,
    paragraph: ParagraphBuilder,
    /// Style of the first letter, until it is found.
    first_letter: Option<Arc<Style>>,
}

/// An element whose content is being read.
struct Open {
    node: NodeId,
    style: Arc<Style>,
    is_span: bool,
}

impl Builder<'_> {
    fn check(&mut self) -> Result<(), Cancelled> {
        self.steps += 1;
        if self.steps.is_multiple_of(256) {
            self.cancel.check()?;
        }
        Ok(())
    }

    fn new_box(&mut self, style: &Arc<Style>, node: Option<NodeId>, kind: BoxKind) -> BoxId {
        self.tree.push(LayoutBox {
            style: Arc::clone(style),
            node,
            kind,
            first_line: None,
            marker: None,
        })
    }

    /// Applies the counters of an element and goes one level down.
    fn enter(&mut self, node: NodeId, style: &Style) {
        let mut numbering = numbering(self.dom, node);
        if style.display == Display::ListItem && numbering.step.is_none() {
            numbering.step = Some(1);
        }
        self.counters.enter(style, numbering, self.level);
        self.level += 1;
    }

    fn leave(&mut self) {
        self.level -= 1;
        self.counters.leave(self.level);
    }

    /// Notes that the content starts at a node, if so.
    fn arrive(&mut self, node: NodeId) -> bool {
        self.from.take_if(|(from, _)| *from == node).is_some()
    }

    /// Drops the content of a flow up to a byte of its text.
    fn drop_before(&mut self, flow: &mut Flow, at: usize, source: Option<(NodeId, usize)>) {
        let next = flow.paragraph.continuation();
        let done = std::mem::replace(&mut flow.paragraph, next);
        self.is_cut |= !flow.blocks.is_empty() || done.has_content && at > 0;
        flow.blocks.clear();
        let rest = done.paragraph.text.get(at..).unwrap_or_default();
        if !rest.is_empty() {
            flow.paragraph.push_raw(rest, source);
            flow.paragraph.skips_space = done.skips_space;
            flow.paragraph.has_content = true;
            flow.paragraph.in_word = done.in_word;
        }
    }

    /// Builds the box of an element that is not inline.
    fn element_box(
        &mut self,
        node: NodeId,
        style: &Arc<Style>,
        depth: usize,
    ) -> Result<BoxId, Cancelled> {
        self.arrive(node);
        let was_waiting = self.from.is_some();
        self.enter(node, style);
        let result = self.element_content(node, style, depth);
        self.leave();
        let id = result?;
        if was_waiting && self.from.is_none() && self.is_cut {
            // This is the rest of a box that started before.
            self.strip_top(id);
        }
        Ok(id)
    }

    fn strip_top(&mut self, id: BoxId) {
        let own = &mut self.tree.boxes[id.0 as usize];
        let mut style = Style::clone(&own.style);
        style.margin.top = Some(Length::ZERO);
        style.border_width.top = 0.0;
        style.padding.top = Length::ZERO;
        style.text_indent = TextIndent::default();
        own.style = Arc::new(style);
        own.marker = None;
        own.first_line = None;
        if let BoxKind::Lines(paragraph) = &mut own.kind
            && let Some(root) = paragraph.spans.first_mut()
        {
            root.style = Arc::clone(&own.style);
        }
    }

    fn build_footnotes(
        &mut self,
        base_style: &Arc<Style>,
        cited_footnotes: Vec<(NodeId, Vec<NodeId>)>,
    ) -> Result<(), Cancelled> {
        for (def_node, citations) in cited_footnotes {
            self.check()?;
            let mut ancestors = Vec::new();
            let mut cur = self.dom.parent_element(def_node);
            while let Some(parent) = cur {
                ancestors.push(parent);
                cur = self.dom.parent_element(parent);
            }
            ancestors.reverse();
            let mut parent_style = Arc::clone(base_style);
            for ancestor in ancestors {
                parent_style = self.styler.style(ancestor, &parent_style);
            }
            let cascaded = self.styler.style(def_node, &parent_style);
            let mut own = Style::clone(&cascaded);
            own.display = Display::Block;
            own.float = Float::None;
            own.position = Position::Static;
            own.inset = Sides::default();
            own.margin.top = Some(Length::ZERO);
            own.margin.bottom = Some(Length::ZERO);
            own.break_before = Break::Auto;
            own.break_after = Break::Auto;
            let has_default_fn_rule =
                has_token(self.dom.attribute(def_node, "class"), "rupdf-footnote-body")
                    || has_token_ci(self.dom.attribute(def_node, "role"), "doc-footnote");
            if !has_default_fn_rule && (own.font_size - parent_style.font_size).abs() < 0.01 {
                own.font_size = (parent_style.font_size * 0.85).max(6.0);
            }

            let was_skipped = self.skip_nodes.remove(&def_node);
            let box_id = self.element_box(def_node, &Arc::new(own), 0)?;
            if was_skipped {
                self.skip_nodes.insert(def_node);
            }
            self.trim_footnote_margins(box_id);
            let end_node = self.dom.following_outside(def_node, self.dom.root());
            self.tree.footnotes.push(FootnoteBox {
                def_node,
                end_node,
                citations,
                box_id,
            });
        }
        Ok(())
    }

    fn trim_footnote_margins(&mut self, id: BoxId) {
        let children = match &self.tree.get(id).kind {
            BoxKind::Blocks(children) if !children.is_empty() => {
                Some((children[0], *children.last().expect("non-empty")))
            }
            _ => None,
        };
        let Some((first, last)) = children else {
            return;
        };
        let first_box = &mut self.tree.boxes[first.0 as usize];
        if first_box.style.border_width.top == 0.0 {
            let mut s = Style::clone(&first_box.style);
            s.margin.top = Some(Length::ZERO);
            first_box.style = Arc::new(s);
        }
        let last_box = &mut self.tree.boxes[last.0 as usize];
        if last_box.style.border_width.bottom == 0.0 {
            let mut s = Style::clone(&last_box.style);
            s.margin.bottom = Some(Length::ZERO);
            last_box.style = Arc::new(s);
        }
    }

    fn element_content(
        &mut self,
        node: NodeId,
        style: &Arc<Style>,
        depth: usize,
    ) -> Result<BoxId, Cancelled> {
        if let Some(kind) = self.special_content(node, style) {
            return Ok(self.new_box(style, Some(node), kind));
        }
        let children = Siblings {
            parent: node,
            first: self.dom.first_child(node),
            end: None,
        };
        if matches!(style.display, Display::Table | Display::InlineTable) {
            let table = self.table(children, style, depth)?;
            return Ok(self.new_box(style, Some(node), BoxKind::Table(table)));
        }
        let mut flow = Flow::new(style, Some(node));
        flow.first_letter = self.styler.pseudo(node, PseudoKind::FirstLetter, style);
        let mut marker = None;
        if style.display == Display::ListItem {
            let own = self.marker_style(node, style);
            if style.list_position == ListPosition::Inside {
                self.push_marker(&mut flow, &own, node);
            } else {
                let mut inside = Flow::new(&own, None);
                self.push_marker(&mut inside, &own, node);
                if !inside.paragraph.paragraph.items.is_empty() {
                    marker = Some(self.finish_flow(inside, &own, None));
                }
            }
        }
        self.pseudo_content(node, PseudoKind::Before, style, &mut flow, depth)?;
        self.fill_control(node, style, &mut flow);
        self.fill(&mut flow, children, depth)?;
        self.pseudo_content(node, PseudoKind::After, style, &mut flow, depth)?;
        let id = self.finish_flow(flow, style, Some(node));
        let first_line = self.styler.pseudo(node, PseudoKind::FirstLine, style);
        if let Some(first_line) = first_line {
            // The first line may be in a box that only holds the text before a block.
            let target = match &self.tree.get(id).kind {
                BoxKind::Blocks(children) => children
                    .first()
                    .copied()
                    .filter(|&child| self.tree.get(child).node.is_none()),
                _ => Some(id),
            };
            if let Some(target) = target {
                self.tree.boxes[target.0 as usize].first_line = Some(first_line);
            }
        }
        self.tree.boxes[id.0 as usize].marker = marker;
        Ok(id)
    }

    /// Turns collected content into a box.
    fn finish_flow(&mut self, mut flow: Flow, style: &Arc<Style>, node: Option<NodeId>) -> BoxId {
        let is_flex = matches!(style.display, Display::Flex | Display::InlineFlex);
        let is_grid = matches!(style.display, Display::Grid | Display::InlineGrid);
        if flow.blocks.is_empty() && !is_flex && !is_grid {
            let paragraph = flow.paragraph.finish();
            return self.new_box(style, node, BoxKind::Lines(paragraph));
        }
        self.end_paragraph(&mut flow);
        let kind = if is_flex {
            BoxKind::Flex(flow.blocks)
        } else if is_grid {
            BoxKind::Grid(flow.blocks)
        } else {
            BoxKind::Blocks(flow.blocks)
        };
        self.new_box(style, node, kind)
    }

    /// Puts the text collected so far into a box of its own, because a block follows.
    fn end_paragraph(&mut self, flow: &mut Flow) {
        let next = flow.paragraph.continuation();
        let done = std::mem::replace(&mut flow.paragraph, next);
        if done.has_content {
            let style = flow.style.anonymous(Display::Block);
            let id = self.new_box(&style, None, BoxKind::Lines(done.finish()));
            flow.blocks.push(id);
        } else {
            // Floats and positioned boxes need no line.
            for item in done.paragraph.items {
                if let InlineItem::Float { child, .. } | InlineItem::Absolute { child, .. } = item {
                    flow.blocks.push(child);
                }
            }
        }
    }

    /// Adds the content of some siblings to a flow.
    fn fill(&mut self, flow: &mut Flow, nodes: Siblings, depth: usize) -> Result<(), Cancelled> {
        let mut open: Vec<Open> = Vec::new();
        let mut next = nodes.first;
        while let Some(node) = next.filter(|&node| Some(node) != nodes.end) {
            self.check()?;
            if self.skip_nodes.contains(&node) {
                next = self.dom.following_outside(node, nodes.parent);
                continue;
            }
            while let Some(last) = open
                .last()
                .filter(|last| self.dom.parent(node) != Some(last.node))
            {
                let (last_node, style, is_span) =
                    (last.node, Arc::clone(&last.style), last.is_span);
                self.close(last_node, &style, is_span, flow, depth)?;
                open.pop();
            }
            let parent = open
                .last()
                .map_or_else(|| Arc::clone(&flow.style), |o| Arc::clone(&o.style));
            let before = flow.paragraph.paragraph.text.len();
            if let Some(text) = self.dom.own_text(node) {
                let offset = self.from.map_or(0, |(_, offset)| offset);
                let is_start = self.arrive(node);
                if is_start && offset == 0 {
                    self.drop_before(flow, before, None);
                } else if is_start {
                    flow.first_letter = None;
                }
                self.push_text(flow, text, Some(node));
                if is_start && offset > 0 {
                    self.drop_before(flow, before + offset, Some((node, offset)));
                }
                next = self.dom.following(node, nodes.parent);
                continue;
            }
            if self.arrive(node) {
                self.drop_before(flow, before, None);
            }
            let was_waiting = self.from.is_some();
            let style = self.styler.style(node, &parent);
            if style.display == Display::None {
                next = self.dom.following_outside(node, nodes.parent);
                continue;
            }
            let is_special = self.is_special(node);
            let is_plain_inline = style.display == Display::Inline
                || matches!(style.display, Display::RubyText | Display::RubyBase);
            let is_table_part = matches!(
                style.display,
                Display::TableRowGroup
                    | Display::TableHeaderGroup
                    | Display::TableFooterGroup
                    | Display::TableRow
                    | Display::TableCell
                    | Display::TableCaption
                    | Display::TableColumn
                    | Display::TableColumnGroup
            );
            let is_too_deep = depth >= MAX_DEPTH && !is_special;
            if style.display == Display::Contents || is_plain_inline && !is_special || is_too_deep {
                self.enter(node, &style);
                let is_span = is_plain_inline;
                if is_span {
                    flow.paragraph.open(&style, Some(node));
                }
                if self.dom.is_html(node, "br") {
                    flow.paragraph.line_break(style.clear);
                } else if self.dom.is_html(node, "wbr") {
                    flow.paragraph.push_raw("\u{200b}", None);
                }
                self.pseudo_content(node, PseudoKind::Before, &style, flow, depth)?;
                open.push(Open {
                    node,
                    style,
                    is_span,
                });
                next = self.dom.following(node, nodes.parent);
                if self.dom.first_child(node).is_none() {
                    // Close it now, because the next node may be its sibling.
                    if let Some(last) = open.pop() {
                        self.close(last.node, &last.style, last.is_span, flow, depth)?;
                    }
                }
                continue;
            }
            if is_table_part {
                let (table, after) = self.anonymous_table(node, &parent, nodes, depth)?;
                if was_waiting && self.from.is_none() {
                    self.drop_before(flow, before, None);
                }
                self.end_paragraph(flow);
                flow.blocks.push(table);
                next = after.or_else(|| {
                    // Nothing is left in the parent; go on after it.
                    let parent = self.dom.parent(node)?;
                    if parent == nodes.parent {
                        return None;
                    }
                    self.dom.following_outside(parent, nodes.parent)
                });
                continue;
            }
            next = self.dom.following_outside(node, nodes.parent);
            if style.display == Display::Ruby {
                // Pairs of base and text stay together.
                let starts_inside = self.from.is_some_and(|(from, _)| {
                    std::iter::successors(Some(from), |&node| self.dom.parent(node))
                        .any(|around| around == node)
                });
                if starts_inside {
                    self.drop_before(flow, before, None);
                }
                self.enter(node, &style);
                self.ruby(node, &style, flow, depth)?;
                self.leave();
                continue;
            }
            if is_special && self.is_unavailable(node) {
                // Show the text that describes the image instead.
                if let Some(text) = self
                    .dom
                    .attribute(node, "alt")
                    .filter(|text| !text.is_empty())
                {
                    self.enter(node, &style);
                    flow.paragraph.open(&style, Some(node));
                    flow.paragraph.push_text(text, &style, None);
                    flow.paragraph.close();
                    self.leave();
                }
                continue;
            }
            let id = self.placed_box(node, &style, flow.style.as_ref(), depth)?;
            if was_waiting && self.from.is_none() {
                self.drop_before(flow, before, None);
            }
            let style = Arc::clone(&self.tree.get(id).style);
            self.place(flow, id, &style);
        }
        while let Some(last) = open.pop() {
            self.close(last.node, &last.style, last.is_span, flow, depth)?;
        }
        Ok(())
    }

    /// Adds a finished box to a flow.
    fn place(&mut self, flow: &mut Flow, id: BoxId, style: &Style) {
        if style.position.is_out_of_flow() {
            flow.paragraph.absolute(id);
        } else if style.float != Float::None {
            flow.paragraph.float(id);
        } else if style.display.is_inline() {
            flow.paragraph.object(id);
        } else {
            self.end_paragraph(flow);
            flow.blocks.push(id);
        }
    }

    /// Builds the box of an element, turned if its text runs in another direction than that of the
    /// box around it.
    fn placed_box(
        &mut self,
        node: NodeId,
        style: &Arc<Style>,
        around: &Style,
        depth: usize,
    ) -> Result<BoxId, Cancelled> {
        if style.writing_mode.is_vertical() == around.writing_mode.is_vertical() {
            return self.element_box(node, style, depth + 1);
        }
        let mut inner = Style::clone(style);
        inner.float = Float::None;
        // It contains the positioned boxes inside.
        inner.position = Position::Relative;
        inner.inset = Sides::default();
        inner.z_index = None;
        inner.display = inner.display.blockified();
        let mut outer = Style::child_of(around);
        outer.display = if style.display.is_inline() {
            Display::InlineBlock
        } else {
            Display::Block
        };
        outer.float = style.float;
        outer.clear = style.clear;
        outer.position = style.position;
        outer.inset = style.with_writing_mode(around.writing_mode).inset;
        outer.z_index = style.z_index;
        outer.break_before = style.break_before;
        outer.break_after = style.break_after;
        outer.break_inside = super::css::BreakInside::Avoid;
        let child = self.element_box(node, &Arc::new(inner), depth + 1)?;
        Ok(self.new_box(&Arc::new(outer), None, BoxKind::Turned(child)))
    }

    /// Ends an element that was opened by [`fill`](Self::fill).
    fn close(
        &mut self,
        node: NodeId,
        style: &Arc<Style>,
        is_span: bool,
        flow: &mut Flow,
        depth: usize,
    ) -> Result<(), Cancelled> {
        self.pseudo_content(node, PseudoKind::After, style, flow, depth)?;
        if is_span {
            flow.paragraph.close();
        }
        self.leave();
        Ok(())
    }

    /// Adds text to a flow, with the first letter in its own style.
    fn push_text(&mut self, flow: &mut Flow, text: &str, node: Option<NodeId>) {
        let style = flow.paragraph.style();
        let start = text.len() - text.trim_start().len();
        let letter = flow
            .first_letter
            .as_ref()
            .filter(|_| start < text.len())
            .map(|own| (Arc::clone(own), start + first_letter_length(&text[start..])));
        let Some((own, end)) = letter else {
            flow.paragraph
                .push_text(text, &style, node.map(|node| (node, 0)));
            return;
        };
        flow.first_letter = None;
        // The letter also has the inherited style of the elements around it.
        let own = Arc::new(own.with_changes(&flow.style, &style));
        let first = &text[..end];
        let source = node.map(|node| (node, 0));
        if own.float == Float::None {
            flow.paragraph.open(&own, None);
            let length = flow.paragraph.push_text(first, &own, source);
            flow.paragraph.close();
            flow.paragraph
                .push_text(&text[end..], &style, node.map(|node| (node, length)));
        } else {
            let mut inside = Flow::new(&own, None);
            let length = inside.paragraph.push_text(first, &own, source);
            let id = self.finish_flow(inside, &own, None);
            flow.paragraph.float(id);
            flow.paragraph
                .push_text(&text[end..], &style, node.map(|node| (node, length)));
        }
    }

    /// Adds the content of `::before` or `::after`.
    fn pseudo_content(
        &mut self,
        node: NodeId,
        kind: PseudoKind,
        style: &Arc<Style>,
        flow: &mut Flow,
        depth: usize,
    ) -> Result<(), Cancelled> {
        let Some(own) = self.styler.pseudo(node, kind, style) else {
            return Ok(());
        };
        let Content::Items(items) = &own.content else {
            return Ok(());
        };
        if own.display == Display::None {
            return Ok(());
        }
        self.check()?;
        self.counters
            .enter(&own, ListNumbering::default(), self.level);
        if matches!(own.display, Display::Inline | Display::Contents) {
            flow.paragraph.open(&own, None);
            self.push_items(flow, items, node, &own);
            flow.paragraph.close();
        } else if depth < MAX_DEPTH {
            let mut inside = Flow::new(&own, None);
            self.push_items(&mut inside, items, node, &own);
            let id = self.finish_flow(inside, &own, None);
            self.place(flow, id, &own);
        }
        Ok(())
    }

    /// Adds generated content to a flow.
    fn push_items(
        &mut self,
        flow: &mut Flow,
        items: &[ContentItem],
        node: NodeId,
        style: &Arc<Style>,
    ) {
        for item in items {
            let text: Arc<str> = match item {
                ContentItem::Text(text) => Arc::clone(text),
                ContentItem::Attribute(name) => {
                    self.dom.attribute(node, name).unwrap_or_default().into()
                }
                ContentItem::Counter(name, style) => style.format(self.counters.value(name)).into(),
                ContentItem::Counters(name, separator, style) => {
                    self.counters.joined(name, separator, *style).into()
                }
                ContentItem::OpenQuote => self.counters.open_quote(style),
                ContentItem::CloseQuote => self.counters.close_quote(style),
                ContentItem::NoOpenQuote => {
                    self.counters.open_quote(style);
                    continue;
                }
                ContentItem::NoCloseQuote => {
                    self.counters.close_quote(style);
                    continue;
                }
                ContentItem::Image(image) => {
                    if let Some(id) = self.image_box(image, style) {
                        flow.paragraph.object(id);
                    }
                    continue;
                }
            };
            self.generated = self.generated.saturating_add(text.len());
            if self.generated <= MAX_GENERATED {
                flow.paragraph.push_text(&text, style, None);
            }
        }
    }

    /// Returns a box for an image that is not an element.
    fn image_box(&mut self, image: &CssImage, style: &Style) -> Option<BoxId> {
        let CssImage::Address(address) = image else {
            return None;
        };
        let graphic = self.resources.image(address)?;
        let natural = graphic.natural_size();
        let replaced = Replaced {
            graphic: Some(graphic),
            natural,
            alternate: None,
        };
        let style = style.anonymous(Display::InlineBlock);
        Some(self.new_box(&style, None, BoxKind::Replaced(replaced)))
    }

    fn marker_style(&mut self, node: NodeId, style: &Arc<Style>) -> Arc<Style> {
        let own = self.styler.pseudo(node, PseudoKind::Marker, style);
        let mut own = own.map_or_else(|| Style::child_of(style), |own| Style::clone(&own));
        own.display = Display::InlineBlock;
        own.text_transform = TextTransform::None;
        own.text_indent = TextIndent::default();
        own.white_space = super::css::WhiteSpace::Pre;
        Arc::new(own)
    }

    fn push_marker(&mut self, flow: &mut Flow, style: &Arc<Style>, node: NodeId) {
        flow.paragraph.open(style, None);
        if let Content::Items(items) = &style.content {
            let items = Arc::clone(items);
            self.push_items(flow, &items, node, style);
        } else if let Some(id) = self.image_box(&style.list_image, style) {
            flow.paragraph.object(id);
            flow.paragraph.push_raw("\u{a0}", None);
        } else {
            let text = match &style.list_style {
                ListStyle::None => String::new(),
                ListStyle::Counter(kind) => kind.marker(self.counters.value(LIST_ITEM)),
                ListStyle::Text(text) => text.to_string(),
            };
            if !text.is_empty() && style.content != Content::None {
                flow.paragraph.push_text(&text, style, None);
            }
        }
        flow.paragraph.close();
        if flow.paragraph.paragraph.text.is_empty() {
            // No marker, so no trace of it either.
            flow.paragraph.paragraph.items.clear();
        }
    }

    /// Pairs the bases inside a `ruby` element with their annotations.
    fn ruby(
        &mut self,
        node: NodeId,
        style: &Arc<Style>,
        flow: &mut Flow,
        depth: usize,
    ) -> Result<(), Cancelled> {
        flow.paragraph.open(style, Some(node));
        let mut first = self.dom.first_child(node);
        let mut next = first;
        while let Some(child) = next {
            next = self.dom.next_sibling(child);
            if self.dom.element(child).is_none() {
                continue;
            }
            let own = self.styler.style(child, style);
            if own.display != Display::RubyText {
                continue;
            }
            let before = Siblings {
                parent: node,
                first,
                end: Some(child),
            };
            let inner = style.anonymous(Display::InlineBlock);
            let mut base = Flow::new(&inner, Some(node));
            if first != Some(child) {
                self.fill(&mut base, before, depth + 1)?;
            }
            let base = self.finish_flow(base, &inner, None);
            let mut block = Style::clone(&own);
            block.display = Display::InlineBlock;
            let text = self.element_box(child, &Arc::new(block), depth + 1)?;
            let pair = self.new_box(&inner, None, BoxKind::Ruby { base, text });
            flow.paragraph.object(pair);
            first = next;
        }
        if first.is_some() {
            let rest = Siblings {
                parent: node,
                first,
                end: None,
            };
            self.fill(flow, rest, depth)?;
        }
        flow.paragraph.close();
        Ok(())
    }

    /// Builds a table around rows or cells that have none. Returns it with the first sibling that
    /// is not part of it.
    fn anonymous_table(
        &mut self,
        first: NodeId,
        parent: &Arc<Style>,
        nodes: Siblings,
        depth: usize,
    ) -> Result<(BoxId, Option<NodeId>), Cancelled> {
        let mut end = self.dom.next_sibling(first);
        while let Some(node) = end.filter(|&node| Some(node) != nodes.end) {
            let belongs = match self.dom.own_text(node) {
                Some(text) => text.trim().is_empty(),
                None => is_table_part(self.styler.style(node, parent).display),
            };
            if !belongs {
                break;
            }
            end = self.dom.next_sibling(node);
        }
        let style = parent.anonymous(Display::Table);
        let siblings = Siblings {
            parent: self.dom.parent(first).unwrap_or(nodes.parent),
            first: Some(first),
            end,
        };
        let table = self.table(siblings, &style, depth + 1)?;
        Ok((self.new_box(&style, None, BoxKind::Table(table)), end))
    }

    /// Collects the parts of a table, and adds the rows and cells that are missing.
    fn table(
        &mut self,
        children: Siblings,
        style: &Arc<Style>,
        depth: usize,
    ) -> Result<Table, Cancelled> {
        let mut table = Table::default();
        let mut next = children.first;
        while let Some(node) = next.filter(|&node| Some(node) != children.end) {
            self.check()?;
            next = self.dom.next_sibling(node);
            if self.skip_nodes.contains(&node) {
                continue;
            }
            if self
                .dom
                .own_text(node)
                .is_some_and(|text| text.trim().is_empty())
            {
                continue;
            }
            let own = self.style_or_parent(node, style);
            let kind = match own.display {
                Display::None => continue,
                Display::TableCaption => {
                    let id = self.element_box(node, &own, depth + 1)?;
                    table.captions.push(id);
                    continue;
                }
                Display::TableColumn => {
                    self.column(node, own, &mut table);
                    continue;
                }
                Display::TableColumnGroup => {
                    let before = table.columns.len();
                    let columns: Vec<NodeId> = self.dom.child_elements(node).collect();
                    for column in columns {
                        let style = self.styler.style(column, &own);
                        if style.display == Display::TableColumn {
                            self.column(column, style, &mut table);
                        }
                    }
                    if table.columns.len() == before {
                        self.column(node, own, &mut table);
                    }
                    continue;
                }
                Display::TableHeaderGroup => GroupKind::Head,
                Display::TableFooterGroup => GroupKind::Foot,
                Display::TableRowGroup => GroupKind::Body,
                _ => {
                    // A row or cell without a group, or other content.
                    let mut end = next;
                    while let Some(sibling) = end.filter(|&sibling| Some(sibling) != children.end) {
                        if is_table_group(self.style_or_parent(sibling, style).display) {
                            break;
                        }
                        end = self.dom.next_sibling(sibling);
                    }
                    let group = style.anonymous(Display::TableRowGroup);
                    let rows = Siblings {
                        parent: children.parent,
                        first: Some(node),
                        end: end.or(children.end),
                    };
                    let was_waiting = self.from.is_some();
                    let rows = self.rows(rows, &group, depth)?;
                    if was_waiting && self.from.is_none() {
                        self.is_cut |= !table.groups.is_empty();
                        table.drop_content();
                    }
                    table.groups.push(RowGroup {
                        kind: GroupKind::Body,
                        style: group,
                        rows,
                    });
                    next = end;
                    continue;
                }
            };
            self.enter(node, &own);
            let rows = Siblings {
                parent: node,
                first: self.dom.first_child(node),
                end: None,
            };
            let prev_head = std::mem::replace(&mut self.in_table_head, kind == GroupKind::Head);
            let was_waiting = self.from.is_some();
            let rows = self.rows(rows, &own, depth)?;
            self.in_table_head = prev_head;
            if was_waiting && self.from.is_none() {
                self.is_cut |= !table.groups.is_empty();
                table.drop_content();
            }
            self.leave();
            table.groups.push(RowGroup {
                kind,
                style: own,
                rows,
            });
        }
        Ok(table)
    }

    /// Returns the style of an element, or for text that of its parent.
    fn style_or_parent(&mut self, node: NodeId, parent: &Arc<Style>) -> Arc<Style> {
        if self.dom.element(node).is_some() {
            self.styler.style(node, parent)
        } else {
            parent.anonymous(Display::Inline)
        }
    }

    fn column(&self, node: NodeId, style: Arc<Style>, table: &mut Table) {
        let span = span_attribute(self.dom, node, "span").clamp(1, 1000);
        if table.columns.len() < 1000 {
            table.columns.push(TableColumn { style, span });
        }
    }

    fn rows(
        &mut self,
        children: Siblings,
        style: &Arc<Style>,
        depth: usize,
    ) -> Result<Vec<Row>, Cancelled> {
        let mut rows = Vec::new();
        let mut next = children.first;
        while let Some(node) = next.filter(|&node| Some(node) != children.end) {
            self.check()?;
            next = self.dom.next_sibling(node);
            if self.skip_nodes.contains(&node) {
                continue;
            }
            if self
                .dom
                .own_text(node)
                .is_some_and(|text| text.trim().is_empty())
            {
                continue;
            }
            let own = self.style_or_parent(node, style);
            if own.display == Display::None {
                continue;
            }
            if own.display == Display::TableRow {
                self.enter(node, &own);
                let cells = Siblings {
                    parent: node,
                    first: self.dom.first_child(node),
                    end: None,
                };
                let was_waiting = self.from.is_some();
                let cells = self.cells(cells, &own, depth)?;
                self.leave();
                if was_waiting && self.from.is_none() {
                    self.is_cut |= !rows.is_empty();
                    rows.clear();
                }
                rows.push(Row { style: own, cells });
                continue;
            }
            // Cells or other content without a row.
            let mut end = next;
            while let Some(sibling) = end.filter(|&sibling| Some(sibling) != children.end) {
                if self.style_or_parent(sibling, style).display == Display::TableRow {
                    break;
                }
                end = self.dom.next_sibling(sibling);
            }
            let row = style.anonymous(Display::TableRow);
            let cells = Siblings {
                parent: children.parent,
                first: Some(node),
                end: end.or(children.end),
            };
            let was_waiting = self.from.is_some();
            let cells = self.cells(cells, &row, depth)?;
            if was_waiting && self.from.is_none() {
                self.is_cut |= !rows.is_empty();
                rows.clear();
            }
            rows.push(Row { style: row, cells });
            next = end;
        }
        Ok(rows)
    }

    fn cells(
        &mut self,
        children: Siblings,
        style: &Arc<Style>,
        depth: usize,
    ) -> Result<Vec<Cell>, Cancelled> {
        let mut cells: Vec<Cell> = Vec::new();
        let mut next = children.first;
        while let Some(node) = next.filter(|&node| Some(node) != children.end) {
            self.check()?;
            next = self.dom.next_sibling(node);
            if self.skip_nodes.contains(&node) {
                continue;
            }
            if self
                .dom
                .own_text(node)
                .is_some_and(|text| text.trim().is_empty())
            {
                continue;
            }
            let own = self.style_or_parent(node, style);
            if own.display == Display::None {
                continue;
            }
            let was_waiting = self.from.is_some();
            if own.display == Display::TableCell && depth < MAX_DEPTH {
                let cell_resume = (!self.in_table_head)
                    .then(|| self.cell_resumes.remove(&node))
                    .flatten();
                let content = match cell_resume {
                    Some(CellResume::Done) => {
                        let saved_from = self.from.take();
                        let saved_cut = std::mem::replace(&mut self.is_cut, false);
                        let id = self.element_box(node, &own, depth + 1)?;
                        self.from = saved_from;
                        self.is_cut = saved_cut;
                        let box_ref = &mut self.tree.boxes[id.0 as usize];
                        box_ref.kind = BoxKind::Blocks(Vec::new());
                        box_ref.marker = None;
                        self.strip_top(id);
                        id
                    }
                    Some(CellResume::At { target, cut_top }) => {
                        let saved_cut = std::mem::replace(&mut self.is_cut, false);
                        self.from = Some(target);
                        let id = self.element_box(node, &own, depth + 1)?;
                        if was_waiting {
                            if self.from.is_none() {
                                self.empty(&cells);
                            }
                        } else {
                            self.from = None;
                        }
                        let cell_cut = self.is_cut || cut_top;
                        self.is_cut = saved_cut || cell_cut;
                        if cell_cut {
                            self.strip_top(id);
                        }
                        id
                    }
                    None => {
                        let id = self.element_box(node, &own, depth + 1)?;
                        if was_waiting && self.from.is_none() {
                            self.empty(&cells);
                        }
                        id
                    }
                };
                cells.push(Cell {
                    content,
                    column_span: span_attribute(self.dom, node, "colspan").clamp(1, 1000),
                    row_span: span_attribute(self.dom, node, "rowspan").min(65_534),
                });
                continue;
            }
            let mut end = next;
            while let Some(sibling) = end.filter(|&sibling| Some(sibling) != children.end) {
                if self.style_or_parent(sibling, style).display == Display::TableCell {
                    break;
                }
                end = self.dom.next_sibling(sibling);
            }
            let cell = style.anonymous(Display::TableCell);
            let mut flow = Flow::new(&cell, None);
            // Cells that are nested too deep are read like other content.
            let content = Siblings {
                parent: children.parent,
                first: Some(node),
                end: end.or(children.end),
            };
            self.fill(&mut flow, content, depth + 1)?;
            if was_waiting && self.from.is_none() {
                self.empty(&cells);
            }
            let content = self.finish_flow(flow, &cell, None);
            cells.push(Cell {
                content,
                column_span: 1,
                row_span: 1,
            });
            next = end;
        }
        Ok(cells)
    }

    /// Drops the content of cells, which keep their place.
    fn empty(&mut self, cells: &[Cell]) {
        for cell in cells {
            let content = &mut self.tree.boxes[cell.content.0 as usize];
            content.kind = BoxKind::Blocks(Vec::new());
            content.marker = None;
            self.strip_top(cell.content);
            self.is_cut = true;
        }
    }

    /// Whether an element is drawn as a unit instead of through its children.
    fn is_special(&self, node: NodeId) -> bool {
        let Some(element) = self.dom.element(node) else {
            return false;
        };
        match (element.namespace, &*element.name) {
            (Namespace::Svg, "svg") | (Namespace::MathMl, "math") => true,
            (Namespace::Html, "img" | "image" | "video" | "iframe" | "embed") => true,
            (Namespace::Html, "object") => self.object_image(node).is_some(),
            (Namespace::Html, "input") => {
                let kind = self.dom.attribute(node, "type").unwrap_or_default();
                kind.eq_ignore_ascii_case("image")
            }
            _ => false,
        }
    }

    /// Whether an image cannot be shown and has no size that would keep its place.
    fn is_unavailable(&self, node: NodeId) -> bool {
        let is_image = ["img", "image", "input", "video", "iframe", "embed"]
            .iter()
            .any(|name| self.dom.is_html(node, name));
        is_image && self.element_image(node).is_none()
    }

    fn object_image(&self, node: NodeId) -> Option<Arc<Graphic>> {
        let kind = self.dom.attribute(node, "type").unwrap_or("image/");
        if !kind.starts_with("image/") {
            return None;
        }
        self.load(self.dom.attribute(node, "data")?)
    }

    fn load(&self, reference: &str) -> Option<Arc<Graphic>> {
        self.resources
            .image(&resolve_reference(self.base, reference))
    }

    fn element_image(&self, node: NodeId) -> Option<Arc<Graphic>> {
        let attribute = |name| {
            self.dom
                .attribute(node, name)
                .filter(|value| !value.is_empty())
        };
        if self.dom.is_html(node, "object") {
            return self.object_image(node);
        }
        if self.dom.is_html(node, "video") {
            return self.load(attribute("poster")?);
        }
        // Some e-books name only the larger versions of an image.
        let address = attribute("src")
            .or_else(|| attribute("xlink:href"))
            .or_else(|| {
                let candidates = attribute("srcset")?;
                candidates.split([',', ' ']).find(|part| !part.is_empty())
            })?;
        self.load(address)
    }

    /// Returns the content of an element that is drawn as a unit.
    fn special_content(&mut self, node: NodeId, style: &Arc<Style>) -> Option<BoxKind> {
        if !self.is_special(node) {
            return None;
        }
        let element = self.dom.element(node)?;
        let alternate = self.dom.attribute(node, "alt").map(Arc::from);
        match element.namespace {
            Namespace::MathMl => Some(BoxKind::Math(math::build(
                self.dom,
                node,
                &mut self.styler,
                style,
            ))),
            Namespace::Svg => {
                let color = style.color.rgb;
                let graphic = self
                    .resources
                    .inline_drawing(self.dom, node, self.base, color);
                Some(BoxKind::Replaced(Replaced {
                    natural: graphic.natural_size(),
                    graphic: Some(Arc::new(graphic)),
                    alternate: svg_title(self.dom, node),
                }))
            }
            _ => {
                let graphic = self.element_image(node);
                Some(BoxKind::Replaced(Replaced {
                    natural: graphic
                        .as_ref()
                        .map(|graphic| graphic.natural_size())
                        .unwrap_or_default(),
                    graphic,
                    alternate,
                }))
            }
        }
    }

    /// Adds what form controls show, which is not in their content.
    fn fill_control(&mut self, node: NodeId, style: &Arc<Style>, flow: &mut Flow) {
        let attribute = |name| self.dom.attribute(node, name);
        let text = if self.dom.is_html(node, "input") {
            let kind = attribute("type").unwrap_or("text").to_ascii_lowercase();
            let is_checked = attribute("checked").is_some();
            match kind.as_str() {
                "checkbox" => if is_checked { "☑" } else { "☐" }.to_owned(),
                "radio" => if is_checked { "◉" } else { "○" }.to_owned(),
                "password" => "•".repeat(
                    attribute("value")
                        .unwrap_or_default()
                        .chars()
                        .count()
                        .min(64),
                ),
                "submit" => attribute("value").unwrap_or("Submit").to_owned(),
                "reset" => attribute("value").unwrap_or("Reset").to_owned(),
                _ => {
                    let shown = attribute("value").filter(|value| !value.is_empty());
                    shown
                        .or_else(|| attribute("placeholder"))
                        .unwrap_or("\u{a0}")
                        .to_owned()
                }
            }
        } else if self.dom.is_html(node, "meter") || self.dom.is_html(node, "progress") {
            let number = |name| attribute(name).and_then(|value| value.trim().parse::<f32>().ok());
            let (least, most) = (number("min").unwrap_or(0.0), number("max").unwrap_or(1.0));
            let share = (number("value").unwrap_or(least) - least) / (most - least);
            let mut bar = Style::child_of(style);
            bar.display = Display::Block;
            bar.width = Size::Length(Length::fraction(if share.is_finite() {
                share.clamp(0.0, 1.0)
            } else {
                0.0
            }));
            bar.height = Size::Length(Length::points(style.font_size));
            bar.background_color = CssColor::Fixed(Rgba::opaque([0.2, 0.5, 0.85]));
            let bar = Arc::new(bar);
            let id = self.new_box(&bar, None, BoxKind::Blocks(Vec::new()));
            flow.blocks.push(id);
            return;
        } else {
            return;
        };
        flow.paragraph.push_text(&text, style, None);
    }
}

const fn is_table_part(display: Display) -> bool {
    is_table_group(display) || matches!(display, Display::TableRow | Display::TableCell)
}

const fn is_table_group(display: Display) -> bool {
    matches!(
        display,
        Display::TableRowGroup
            | Display::TableHeaderGroup
            | Display::TableFooterGroup
            | Display::TableCaption
            | Display::TableColumn
            | Display::TableColumnGroup
    )
}

/// Reads an attribute with a number of rows or columns; 1 if it is missing.
fn span_attribute(dom: &Dom, node: NodeId, name: &str) -> usize {
    let value = dom
        .attribute(node, name)
        .and_then(|value| value.trim().parse().ok());
    value.unwrap_or(1)
}

fn svg_title(dom: &Dom, node: NodeId) -> Option<Arc<str>> {
    let title = dom
        .child_elements(node)
        .find(|&child| dom.name(child) == Some("title"))?;
    Some(Arc::from(dom.text(title).trim())).filter(|title: &Arc<str>| !title.is_empty())
}

/// Returns how lists and their items count.
fn numbering(dom: &Dom, node: NodeId) -> ListNumbering {
    let number = |name| {
        let value = dom.attribute(node, name)?;
        value.trim().parse::<i32>().ok()
    };
    if ["ul", "menu", "dir"]
        .iter()
        .any(|name| dom.is_html(node, name))
    {
        return ListNumbering {
            reset: Some(0),
            ..ListNumbering::default()
        };
    }
    if dom.is_html(node, "ol") {
        let is_reversed = dom.attribute(node, "reversed").is_some();
        let start = number("start");
        let reset = if is_reversed {
            let items = || {
                dom.child_elements(node)
                    .filter(|&item| dom.is_html(item, "li"))
                    .count()
            };
            let start = start.unwrap_or_else(|| i32::try_from(items()).unwrap_or(i32::MAX));
            start.saturating_add(1)
        } else {
            start.unwrap_or(1).saturating_sub(1)
        };
        return ListNumbering {
            reset: Some(reset),
            ..ListNumbering::default()
        };
    }
    if dom.is_html(node, "li") {
        let is_reversed = dom
            .parent(node)
            .is_some_and(|list| dom.attribute(list, "reversed").is_some());
        return ListNumbering {
            step: Some(if is_reversed { -1 } else { 1 }),
            value: number("value"),
            ..ListNumbering::default()
        };
    }
    ListNumbering::default()
}

/// Returns the length of the first letter with the punctuation around it.
fn first_letter_length(text: &str) -> usize {
    let is_punctuation =
        |c: char| !c.is_alphanumeric() && !c.is_whitespace() && !matches!(c, '\u{300}'..='\u{36f}');
    let mut end = 0;
    let mut has_letter = false;
    for (index, c) in text.char_indices() {
        let belongs = if has_letter {
            is_punctuation(c) || matches!(c, '\u{300}'..='\u{36f}')
        } else if is_punctuation(c) {
            true
        } else {
            has_letter = true;
            !c.is_whitespace()
        };
        if !belongs {
            break;
        }
        end = index + c.len_utf8();
    }
    end
}

impl Flow {
    fn new(style: &Arc<Style>, node: Option<NodeId>) -> Self {
        Self {
            style: Arc::clone(style),
            blocks: Vec::new(),
            paragraph: ParagraphBuilder::new(style, node),
            first_letter: None,
        }
    }
}

/// Collects the inline content of a paragraph and collapses its spaces.
struct ParagraphBuilder {
    paragraph: Paragraph,
    /// Spans that are open, from the outside in. The first is always open.
    /// The number counts elements inside that are nested too deep to be spans of their own.
    open: Vec<(usize, usize)>,
    /// Whether a space here would follow another one or start a line.
    skips_space: bool,
    /// Whether there is anything that needs a line.
    has_content: bool,
    /// Whether the last letter was inside a word, for `text-transform: capitalize`.
    in_word: bool,
}

impl ParagraphBuilder {
    fn new(style: &Arc<Style>, node: Option<NodeId>) -> Self {
        Self {
            paragraph: Paragraph {
                spans: vec![Span {
                    style: Arc::clone(style),
                    node,
                    parent: None,
                    is_start: true,
                    is_end: true,
                }],
                ..Paragraph::default()
            },
            open: vec![(0, 0)],
            skips_space: true,
            has_content: false,
            in_word: false,
        }
    }

    /// Creates the builder for the text after a block, with the same spans open.
    fn continuation(&self) -> Self {
        let spans = &self.paragraph.spans;
        let mut next = Self::new(&spans[0].style, spans[0].node);
        for &(index, inside) in self.open.iter().skip(1) {
            next.open(&spans[index].style, spans[index].node);
            if let Some(span) = next.paragraph.spans.last_mut() {
                span.is_start = false;
            }
            if let Some((_, count)) = next.open.last_mut() {
                *count = inside;
            }
        }
        next
    }

    fn finish(mut self) -> Paragraph {
        while let Some(&(span, _)) = self.open.last().filter(|(span, _)| *span > 0) {
            self.paragraph.spans[span].is_end = false;
            self.end_span();
        }
        self.paragraph.has_lines = self.has_content;
        self.paragraph
    }

    /// Returns the style of the innermost open span.
    fn style(&self) -> Arc<Style> {
        Arc::clone(&self.paragraph.spans[self.current()].style)
    }

    fn current(&self) -> usize {
        self.open.last().map_or(0, |(span, _)| *span)
    }

    fn open(&mut self, style: &Arc<Style>, node: Option<NodeId>) {
        if self.open.len() >= MAX_SPANS
            && let Some((_, count)) = self.open.last_mut()
        {
            *count += 1;
            return;
        }
        let span = self.paragraph.spans.len();
        self.paragraph.spans.push(Span {
            style: Arc::clone(style),
            node,
            parent: Some(self.current()),
            is_start: true,
            is_end: true,
        });
        let at = self.paragraph.text.len();
        self.paragraph.items.push(InlineItem::Open { at, span });
        self.open.push((span, 0));
        // Borders and padding are visible even around nothing.
        let side = |border: f32, padding: &Length| border > 0.0 || *padding != Length::ZERO;
        self.has_content |= side(style.border_width.left, &style.padding.left)
            || side(style.border_width.right, &style.padding.right);
        self.paragraph
            .text
            .push_str(match (style.unicode_bidi, style.is_right_to_left()) {
                (UnicodeBidi::Normal, _) => "",
                (UnicodeBidi::Embed | UnicodeBidi::Isolate, false) => "\u{2066}",
                (UnicodeBidi::Embed | UnicodeBidi::Isolate, true) => "\u{2067}",
                (UnicodeBidi::Override | UnicodeBidi::IsolateOverride, false) => "\u{2066}\u{202d}",
                (UnicodeBidi::Override | UnicodeBidi::IsolateOverride, true) => "\u{2067}\u{202e}",
                (UnicodeBidi::Plaintext, _) => "\u{2068}",
            });
    }

    fn close(&mut self) {
        match self.open.last_mut() {
            Some((_, count)) if *count > 0 => *count -= 1,
            _ => self.end_span(),
        }
    }

    fn end_span(&mut self) {
        if self.open.len() < 2 {
            return;
        }
        let Some((span, _)) = self.open.pop() else {
            return;
        };
        if self.paragraph.spans[span].style.unicode_bidi != UnicodeBidi::Normal {
            // This also ends an override inside the isolate.
            self.paragraph.text.push('\u{2069}');
        }
        let at = self.paragraph.text.len();
        self.paragraph.items.push(InlineItem::Close { at, span });
    }

    fn object(&mut self, child: BoxId) {
        let at = self.paragraph.text.len();
        self.paragraph.text.push(OBJECT);
        let span = self.current();
        self.paragraph
            .items
            .push(InlineItem::Object { at, span, child });
        self.skips_space = false;
        self.has_content = true;
        self.in_word = false;
    }

    fn float(&mut self, child: BoxId) {
        let at = self.paragraph.text.len();
        self.paragraph.items.push(InlineItem::Float { at, child });
    }

    fn absolute(&mut self, child: BoxId) {
        let at = self.paragraph.text.len();
        self.paragraph
            .items
            .push(InlineItem::Absolute { at, child });
    }

    fn line_break(&mut self, clear: Clear) {
        let at = self.paragraph.text.len();
        let span = self.current();
        self.paragraph.text.push('\n');
        self.paragraph
            .items
            .push(InlineItem::Break { at, span, clear });
        self.skips_space = true;
        self.has_content = true;
        self.in_word = false;
    }

    /// Adds text as it is.
    fn push_raw(&mut self, text: &str, source: Option<(NodeId, usize)>) {
        let start = self.paragraph.text.len();
        self.paragraph.text.push_str(text);
        self.add_text(start, source);
    }

    fn add_text(&mut self, start: usize, source: Option<(NodeId, usize)>) {
        let end = self.paragraph.text.len();
        if end > start {
            let span = self.current();
            self.paragraph.items.push(InlineItem::Text {
                start,
                end,
                span,
                source,
            });
        }
    }

    /// Adds text with its spaces collapsed and its case changed as the style says. Returns how
    /// many bytes were added.
    fn push_text(&mut self, text: &str, style: &Style, source: Option<(NodeId, usize)>) -> usize {
        let start = self.paragraph.text.len();
        let space = style.white_space;
        let mut chars = text.char_indices().peekable();
        while let Some((index, c)) = chars.next() {
            match c {
                '\r' if text[index + 1..].starts_with('\n') => {}
                '\n' | '\r' if space.keeps_line_feeds() => {
                    self.paragraph.text.push('\n');
                    self.skips_space = true;
                    self.has_content = true;
                    self.in_word = false;
                }
                ' ' | '\t' | '\n' | '\r' | '\u{c}' if space.collapses() => {
                    let mut has_line_feed = c == '\n';
                    let is_space = |c: char| {
                        matches!(c, ' ' | '\t' | '\r' | '\u{c}')
                            || c == '\n' && !space.keeps_line_feeds()
                    };
                    while let Some((_, c)) = chars.next_if(|(_, c)| is_space(*c)) {
                        has_line_feed |= c == '\n';
                    }
                    self.in_word = false;
                    let next = chars.peek().map(|(_, c)| *c);
                    let last = self.paragraph.text.chars().next_back();
                    // Chinese and Japanese lines are joined without a space.
                    let is_joined = has_line_feed
                        && last.is_some_and(is_ideographic)
                        && next.is_some_and(is_ideographic);
                    if !self.skips_space && !is_joined {
                        self.paragraph.text.push(' ');
                        self.skips_space = true;
                    }
                }
                _ => {
                    self.push_transformed(c, style);
                    self.skips_space = false;
                    self.has_content = true;
                }
            }
        }
        self.add_text(start, source);
        self.paragraph.text.len() - start
    }

    fn push_transformed(&mut self, c: char, style: &Style) {
        let is_turkic = || {
            let language = style.language.as_deref().unwrap_or_default();
            language.starts_with("tr") || language.starts_with("az")
        };
        let text = &mut self.paragraph.text;
        let starts_word = !self.in_word && c.is_alphanumeric();
        self.in_word = c.is_alphanumeric() || self.in_word && matches!(c, '\'' | '’' | '\u{ad}');
        match style.text_transform {
            TextTransform::Uppercase | TextTransform::Capitalize
                if style.text_transform == TextTransform::Uppercase || starts_word =>
            {
                if c == 'i' && is_turkic() {
                    text.push('İ');
                } else {
                    text.extend(c.to_uppercase());
                }
            }
            TextTransform::Lowercase => {
                if c == 'I' && is_turkic() {
                    text.push('ı');
                } else {
                    text.extend(c.to_lowercase());
                }
            }
            TextTransform::FullWidth => text.push(match c {
                ' ' => '\u{3000}',
                '!'..='~' => char::from_u32(c as u32 + 0xfee0).unwrap_or(c),
                c => c,
            }),
            _ => text.push(c),
        }
    }
}

/// Whether a character belongs to a script that is written without spaces between words.
pub(super) fn is_ideographic(c: char) -> bool {
    matches!(Script::of(c).iso15924(), "Hani" | "Hira" | "Kana")
        || matches!(c, '\u{3000}'..='\u{303f}' | '\u{ff00}'..='\u{ffef}' | '\u{3105}'..='\u{312f}')
}
