//! Turning boxes into fragments with sizes and positions.
//!
//! A chapter is laid out as one endless strip. The `pages` module cuts the strip into pages, and
//! the `paint` module draws the pieces. All positions are in points and follow the writing mode:
//! `x` runs along the lines and `y` across them.

mod flex;
mod floats;
mod inline;
mod table;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use rupdf_core::{CancelToken, Cancelled};

use super::boxes::{BoxId, BoxKind, BoxTree, LayoutBox, Replaced};
use super::css::{
    BoxSizing, Break, BreakInside, Clear, Display, Float, Length, Overflow, PIXEL, Position,
    RubyPosition, Sides, Size, Style,
};
use super::dom::NodeId;
use super::math::MathLayout;
use super::pages::{Cursor, Slice, Slicer};
use super::resource::{Fonts, Graphic};
use floats::Floats;
use inline::Shaped;
pub(super) use inline::{InlineBox, LineContent, RunGlyph, TextRun};
pub(super) use table::TableParts;

/// Most boxes that one chapter may lay out, counting those that are measured more than once.
const MAX_LAYOUTS: usize = 20_000_000;

/// Size of images that have none, as in browsers.
const MISSING_SIZE: (f32, f32) = (300.0 * PIXEL, 150.0 * PIXEL);

/// Tolerance when lengths are compared.
pub(super) const SLACK: f32 = 0.01;

/// A box with its size and content.
#[derive(Debug)]
pub(super) struct Fragment {
    pub(super) style: Arc<Style>,
    pub(super) node: Option<NodeId>,
    /// Size of the border box.
    pub(super) width: f32,
    pub(super) height: f32,
    pub(super) border: Sides<f32>,
    pub(super) padding: Sides<f32>,
    /// Distance of the first and the last baseline from the top.
    pub(super) first_baseline: Option<f32>,
    pub(super) last_baseline: Option<f32>,
    pub(super) kind: FragmentKind,
    pub(super) children: Vec<Placed>,
    /// Positioned boxes inside whose containing block is outside.
    pending: Vec<Pending>,
    extent: OnceLock<(f32, f32)>,
}

impl Fragment {
    /// Returns how far the fragment and everything inside reach above and below its top.
    pub(super) fn extent(&self) -> (f32, f32) {
        // The depth is that of the boxes, which has a limit.
        *self.extent.get_or_init(|| {
            let own = (0.0_f32, self.height);
            self.children.iter().fold(own, |(top, bottom), child| {
                let inner = child.fragment.extent();
                (top.min(child.y + inner.0), bottom.max(child.y + inner.1))
            })
        })
    }
}

/// A fragment with the position of its corner in the box around it.
#[derive(Debug, Clone)]
pub(super) struct Placed {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) fragment: Arc<Fragment>,
    /// What a page break just before it means.
    pub(super) gap: Gap,
}

/// The space above a fragment, where a page may end.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) enum Gap {
    /// Something else is beside it, or nothing is above it.
    #[default]
    None,
    Allowed,
    Avoid,
    /// The page ends here. The next one starts at `next`, in the coordinates of the parent.
    Forced {
        side: Break,
        next: f32,
    },
}

#[derive(Debug, Default)]
pub(super) enum FragmentKind {
    /// Boxes in a flow, one below the other except for those without a [`Gap`].
    #[default]
    Flow,
    /// Boxes beside each other, such as the items of a grid.
    Items,
    Line(LineContent),
    Replaced {
        graphic: Option<Arc<Graphic>>,
        alternate: Option<Arc<str>>,
    },
    Table(TableParts),
    Math(MathLayout),
    /// A row of columns, each showing a slice of the same strip.
    Columns(Columns),
    /// A box whose lines run in another direction, given by its style.
    Turned(Arc<Fragment>),
}

#[derive(Debug)]
pub(super) struct Columns {
    pub(super) strip: Arc<Fragment>,
    /// Left edge of each column with the slice it shows.
    pub(super) slices: Vec<(f32, Slice)>,
    pub(super) gap: f32,
}

/// A positioned box that waits until the size of its containing block is known.
#[derive(Debug, Clone, Copy)]
struct Pending {
    child: BoxId,
    /// Where it would be without `position`.
    x: f32,
    y: f32,
}

/// Margins that touch. The larger positive and the larger negative one count.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct Margin {
    positive: f32,
    negative: f32,
}

impl Margin {
    fn of(value: f32) -> Self {
        Self {
            positive: value.max(0.0),
            negative: value.min(0.0),
        }
    }

    fn join(self, other: Self) -> Self {
        Self {
            positive: self.positive.max(other.positive),
            negative: self.negative.min(other.negative),
        }
    }

    fn value(self) -> f32 {
        self.positive + self.negative
    }
}

/// The containing block of a box.
#[derive(Debug, Clone, Copy)]
struct Space {
    width: f32,
    /// `None` if it depends on the content.
    height: Option<f32>,
    /// Distance from the start of the strip. It is only exact before the first page break.
    offset: f32,
}

/// The block formatting context around a box, with the position of the box in it.
struct Around<'f> {
    floats: &'f mut Floats,
    x: f32,
    y: f32,
}

/// The content of a box, in the coordinates of the content box.
#[derive(Debug, Default)]
struct Flow {
    children: Vec<Placed>,
    pending: Vec<Pending>,
    height: f32,
    /// Margin below the content, which is not part of the height.
    margin: Margin,
    first_baseline: Option<f32>,
    last_baseline: Option<f32>,
    kind: FragmentKind,
}

impl Flow {
    /// Adds a child and notes its baselines.
    fn push(&mut self, child: Placed) {
        if let Some(first) = child.fragment.first_baseline {
            self.first_baseline.get_or_insert(child.y + first);
        }
        if let Some(last) = child.fragment.last_baseline {
            self.last_baseline = Some(child.y + last);
        }
        self.children.push(child);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sizing {
    /// As wide as possible.
    Fill,
    /// As wide as the content.
    Shrink,
}

/// Size of the content area of the pages, along and across the lines.
#[derive(Debug, Clone, Default)]
pub(super) struct Room {
    pub(super) width: f32,
    /// `None` for pages without an end.
    pub(super) height: Option<f32>,
    /// Sizes of the pages that have a name.
    pub(super) named: Vec<(Arc<str>, f32, Option<f32>)>,
}

impl Room {
    fn size(&self, name: &str) -> (f32, Option<f32>) {
        self.named
            .iter()
            .find(|(known, ..)| &**known == name)
            .map_or((self.width, self.height), |(_, width, height)| {
                (*width, *height)
            })
    }
}

/// A cited footnote laid out as an independent block fragment.
#[derive(Debug, Clone)]
pub(super) struct LaidOutFootnote {
    pub(super) def_node: NodeId,
    pub(super) end_node: Option<NodeId>,
    pub(super) citations: Vec<NodeId>,
    pub(super) fragment: Arc<Fragment>,
}

/// A laid out chapter before it is cut into pages.
#[derive(Debug)]
pub(super) struct Strip {
    pub(super) root: Arc<Fragment>,
    /// Boxes that appear on every page, relative to its content area.
    pub(super) fixed: Vec<Placed>,
    /// Cited footnotes laid out at the page content width.
    pub(super) footnotes: Vec<LaidOutFootnote>,
    /// Whether content is missing because there was too much of it.
    pub(super) is_cut: bool,
}

/// Lays out a tree of boxes as one strip.
pub(super) fn lay_out(
    tree: &BoxTree,
    fonts: &Fonts,
    room: &Room,
    cancel: &CancelToken,
) -> Result<Strip, Cancelled> {
    let mut layouter = Layouter {
        tree,
        fonts,
        room,
        cancel,
        layouts: 0,
        is_cancelled: false,
        in_columns: false,
        shaped: HashMap::new(),
        intrinsic: HashMap::new(),
        known: HashMap::new(),
        cell_borders: HashMap::new(),
    };
    let strip = layouter.strip();
    if layouter.is_cancelled {
        return Err(Cancelled);
    }
    Ok(strip)
}

type SizeKey = (BoxId, [u32; 4]);

struct Layouter<'l> {
    tree: &'l BoxTree,
    fonts: &'l Fonts,
    room: &'l Room,
    cancel: &'l CancelToken,
    layouts: usize,
    is_cancelled: bool,
    in_columns: bool,
    /// Shaped paragraphs that were measured but not laid out yet.
    shaped: HashMap<BoxId, Arc<Shaped>>,
    /// Smallest and largest useful width of boxes.
    intrinsic: HashMap<BoxId, (f32, f32)>,
    known: HashMap<SizeKey, Arc<Fragment>>,
    /// Borders of table cells that share them with their neighbors.
    cell_borders: HashMap<BoxId, Sides<f32>>,
}

impl<'l> Layouter<'l> {
    /// Counts one more box. Returns `true` if layout has to end now.
    fn is_stopped(&mut self) -> bool {
        self.layouts += 1;
        if self.layouts.is_multiple_of(64) && self.cancel.is_cancelled() {
            self.is_cancelled = true;
        }
        self.is_cancelled || self.layouts > MAX_LAYOUTS
    }

    fn strip(&mut self) -> Strip {
        let style = Style::initial();
        let space = Space {
            width: self.room.width,
            height: self.room.height,
            offset: 0.0,
        };
        let mut floats = Floats::default();
        let mut around = Around {
            floats: &mut floats,
            x: 0.0,
            y: 0.0,
        };
        let children: Vec<BoxId> = self.tree.root.into_iter().collect();
        let mut flow = self.blocks(&children, style, space, &mut around, false);
        flow.height = (flow.height + flow.margin.value()).max(floats.bottom());
        adopt(&mut flow);
        let height = self
            .room
            .height
            .map_or(flow.height, |page| page.max(flow.height));
        let mut fixed = Vec::new();
        for pending in std::mem::take(&mut flow.pending) {
            let is_fixed = self.tree.get(pending.child).style.position == Position::Fixed;
            let height = if is_fixed {
                self.room.height.unwrap_or(height)
            } else {
                height
            };
            let placed = self.absolute(pending, (0.0, 0.0), (space.width, height));
            if is_fixed && self.room.height.is_some() {
                fixed.push(placed);
            } else {
                flow.children.push(placed);
            }
        }
        let footnotes = self
            .tree
            .footnotes
            .iter()
            .map(|item| {
                let fn_space = Space {
                    width: space.width,
                    height: None,
                    offset: 0.0,
                };
                let width = self.border_width(item.box_id, fn_space, space.width, Sizing::Fill);
                let fragment = self.independent(item.box_id, width, None, fn_space);
                LaidOutFootnote {
                    def_node: item.def_node,
                    end_node: item.end_node,
                    citations: item.citations.clone(),
                    fragment,
                }
            })
            .collect();
        let root = Fragment {
            style: Arc::clone(style),
            node: None,
            width: space.width,
            height: flow.height,
            border: Sides::default(),
            padding: Sides::default(),
            first_baseline: flow.first_baseline,
            last_baseline: flow.last_baseline,
            kind: flow.kind,
            children: flow.children,
            pending: Vec::new(),
            extent: OnceLock::new(),
        };
        Strip {
            root: Arc::new(root),
            fixed,
            footnotes,
            is_cut: self.layouts > MAX_LAYOUTS,
        }
    }

    /// Lays out a box that nothing outside can reach into, and remembers the result.
    fn independent(
        &mut self,
        id: BoxId,
        width: f32,
        height: Option<f32>,
        space: Space,
    ) -> Arc<Fragment> {
        let bits = |value: Option<f32>| value.map_or(u32::MAX, f32::to_bits);
        let key = (
            id,
            [
                width.to_bits(),
                bits(height),
                space.width.to_bits(),
                bits(space.height),
            ],
        );
        if let Some(known) = self.known.get(&key) {
            return Arc::clone(known);
        }
        let fragment = Arc::new(self.layout(id, width, height, space, None).0);
        self.known.insert(key, Arc::clone(&fragment));
        fragment
    }

    /// Lays out a box whose border box has the given width, and the given height if there is one.
    ///
    /// `around` is `None` for boxes that start a block formatting context. Returns the fragment
    /// with the margin below it.
    fn layout(
        &mut self,
        id: BoxId,
        width: f32,
        forced_height: Option<f32>,
        space: Space,
        around: Option<Around<'_>>,
    ) -> (Fragment, Margin) {
        let item: &'l LayoutBox = self.tree.get(id);
        let style = &item.style;
        let own_margin = Margin::of(margin(&style.margin.bottom, space.width).unwrap_or(0.0));
        if let BoxKind::Table(table) = &item.kind {
            let fragment = self.table(item, table, width, forced_height, space);
            return (fragment, own_margin);
        }
        let padding = padding(style, space.width);
        let border = self.borders(id);
        let edges = border.plus(&padding);
        let inner_width = (width - edges.width()).max(0.0);
        let is_replaced = matches!(item.kind, BoxKind::Replaced(_));
        let styled = definite_height(style, &edges, space.height).filter(|_| !is_replaced);
        // Cells grow with their content.
        let is_cell = style.display == Display::TableCell;
        let definite = forced_height.or(styled.filter(|_| !is_cell));
        let inner_height = definite.map(|height| (height - edges.height()).max(0.0));
        let inner = Space {
            width: inner_width,
            height: inner_height,
            offset: space.offset + edges.top,
        };
        let is_context = around.is_none();
        let mut own_floats = Floats::default();
        let mut inside = match around {
            Some(around) => Around {
                floats: around.floats,
                x: around.x + edges.left,
                y: around.y + edges.top,
            },
            None => Around {
                floats: &mut own_floats,
                x: 0.0,
                y: 0.0,
            },
        };
        let joins_top = !is_context && edges.top == 0.0;
        let mut flow = if self.is_stopped() {
            Flow::default()
        } else {
            self.content(
                id,
                item,
                inner,
                forced_height.is_some(),
                &mut inside,
                joins_top,
            )
        };
        if is_context {
            flow.height += flow.margin.value();
            flow.margin = Margin::default();
            flow.height = flow.height.max(own_floats.bottom());
        }
        adopt(&mut flow);
        let mut margin_below = own_margin;
        let joins_bottom = edges.bottom == 0.0
            && definite.is_none()
            && style.min_height.resolve(space.height).unwrap_or(0.0) <= 0.0;
        if joins_bottom {
            margin_below = margin_below.join(flow.margin);
        } else {
            flow.height += flow.margin.value();
        }
        let mut natural = flow.height.max(0.0) + edges.height();
        if let Some(ratio) = style.aspect_ratio.filter(|_| !is_replaced) {
            natural = natural.max(inner_width / ratio + edges.height());
        }
        let mut height = definite.unwrap_or_else(|| {
            if is_replaced {
                natural
            } else if let Some(least) = styled {
                natural.max(least)
            } else {
                clamp_height(natural, style, &edges, space.height)
            }
        });
        for child in &mut flow.children {
            child.x += edges.left;
            child.y += edges.top;
            if let Gap::Forced { next, .. } = &mut child.gap {
                *next += edges.top;
            }
        }
        for pending in &mut flow.pending {
            pending.x += edges.left;
            pending.y += edges.top;
        }
        let first_baseline = flow.first_baseline.map(|baseline| baseline + edges.top);
        if let Some(marker) = item.marker {
            let (_, marker_width) = self.intrinsic(marker);
            let marker = self.independent(marker, marker_width, None, inner);
            let above = marker.first_baseline.unwrap_or(0.0);
            let y = first_baseline.map_or(edges.top, |baseline| baseline - above);
            let x = if style.is_right_to_left() {
                width
            } else {
                -marker_width
            };
            if definite.is_none() {
                height = height.max(y + marker.height);
            }
            // The marker comes first, so that it is read first.
            flow.children.insert(
                0,
                Placed {
                    x,
                    y,
                    fragment: marker,
                    gap: Gap::None,
                },
            );
        }
        if style.position != Position::Static || !style.transform.is_empty() {
            let corner = (border.left, border.top);
            let size = (
                (width - border.width()).max(0.0),
                (height - border.height()).max(0.0),
            );
            for pending in std::mem::take(&mut flow.pending) {
                let is_fixed = self.tree.get(pending.child).style.position == Position::Fixed;
                if is_fixed && style.transform.is_empty() {
                    flow.pending.push(pending);
                } else {
                    flow.children.push(self.absolute(pending, corner, size));
                }
            }
        }
        let fragment = Fragment {
            style: Arc::clone(style),
            node: item.node,
            width,
            height,
            border,
            padding,
            first_baseline,
            last_baseline: flow.last_baseline.map(|baseline| baseline + edges.top),
            kind: flow.kind,
            children: flow.children,
            pending: flow.pending,
            extent: OnceLock::new(),
        };
        (fragment, margin_below)
    }

    /// Returns the widths of the borders of a box.
    fn borders(&self, id: BoxId) -> Sides<f32> {
        let own = self.cell_borders.get(&id).copied();
        own.unwrap_or_else(|| self.tree.get(id).style.border_width)
    }

    /// Lays out what is inside a box.
    fn content(
        &mut self,
        id: BoxId,
        item: &'l LayoutBox,
        space: Space,
        has_forced_height: bool,
        around: &mut Around<'_>,
        joins_top: bool,
    ) -> Flow {
        let style = &item.style;
        match &item.kind {
            BoxKind::Blocks(_) | BoxKind::Lines(_) if has_columns(item) => {
                self.columns(id, item, space)
            }
            BoxKind::Blocks(children) => self.blocks(children, style, space, around, joins_top),
            BoxKind::Lines(_) => self.lines(id, space, around),
            BoxKind::Replaced(replaced) => {
                let forced = space.height.filter(|_| has_forced_height);
                let height = forced.unwrap_or_else(|| {
                    let (width, height, ratio) =
                        self.replaced_size(replaced, style, space, space.width);
                    match ratio {
                        Some(ratio) if (width - space.width).abs() > SLACK => space.width / ratio,
                        _ => height,
                    }
                });
                Flow {
                    height,
                    kind: FragmentKind::Replaced {
                        graphic: replaced.graphic.clone(),
                        alternate: replaced.alternate.clone(),
                    },
                    ..Flow::default()
                }
            }
            BoxKind::Flex(children) | BoxKind::Grid(children) => {
                self.flexible(children, item, space)
            }
            BoxKind::Math(math) => {
                let math = super::math::lay_out(math, self.fonts);
                let height = math.ascent + math.descent;
                Flow {
                    height,
                    first_baseline: Some(math.ascent),
                    last_baseline: Some(math.ascent),
                    kind: FragmentKind::Math(math),
                    ..Flow::default()
                }
            }
            BoxKind::Ruby { base, text } => self.ruby(*base, *text, space),
            BoxKind::Turned(child) => {
                let fragment = self.turned(*child, space.height);
                Flow {
                    height: fragment.width,
                    kind: FragmentKind::Turned(fragment),
                    ..Flow::default()
                }
            }
            // Tables take care of their own edges.
            BoxKind::Table(_) => Flow::default(),
        }
    }

    /// Lays out boxes below each other.
    fn blocks(
        &mut self,
        children: &[BoxId],
        parent: &Style,
        space: Space,
        around: &mut Around<'_>,
        joins_top: bool,
    ) -> Flow {
        let mut flow = Flow::default();
        let mut y = 0.0_f32;
        let mut margin = Margin::default();
        // Whether the margin of the next box was already counted above the parent.
        let mut at_top = joins_top;
        let mut previous: Option<BoxId> = None;
        for &id in children {
            if self.is_stopped() {
                break;
            }
            let item: &'l LayoutBox = self.tree.get(id);
            let style = &item.style;
            let here = if at_top { y } else { y + margin.value() };
            if style.position.is_out_of_flow() {
                flow.pending.push(Pending {
                    child: id,
                    x: 0.0,
                    y: here,
                });
                continue;
            }
            if style.float != Float::None {
                let placed = self.float(id, space, around, here);
                flow.children.push(placed);
                continue;
            }
            let mut gap = previous.map_or(Gap::None, |previous| self.gap(previous, id));
            if let Gap::Forced { next, .. } = &mut gap {
                y = (y + margin.value()).max(around.floats.bottom() - around.y);
                margin = Margin::default();
                at_top = false;
                *next = y;
            }
            let mut room = space.width;
            if style.page != parent.page {
                room += self.room.size(&style.page).0 - self.room.size(&parent.page).0;
            }
            let space = Space {
                width: room.max(0.0),
                ..space
            };
            let own_top = self.top_margin(id, space.width);
            let mut top = if at_top {
                y
            } else {
                y + margin.join(own_top).value()
            };
            if style.clear != Clear::None {
                top = top.max(around.floats.clear(style.clear) - around.y);
            }
            let is_context = is_context(item);
            let (mut left, mut right) = (0.0, space.width);
            if is_context && !around.floats.is_empty() {
                // It may not touch floats, so it goes beside or below them.
                let edge = (around.x, around.x + space.width);
                loop {
                    let from = around.y + top;
                    let band = around.floats.band(from, from, edge.0, edge.1);
                    (left, right) = (band.0 - around.x, band.1 - around.x);
                    let needed = self.least_width(id, space);
                    if needed <= right - left + SLACK {
                        break;
                    }
                    match around.floats.next_edge(from) {
                        Some(next) => top = next - around.y,
                        None => {
                            (left, right) = (0.0, space.width);
                            break;
                        }
                    }
                }
            }
            let (x, width) = self.place_block(id, parent, space, left, right);
            let child_space = Space {
                offset: space.offset + top,
                ..space
            };
            let inner_around = if is_context {
                None
            } else {
                Some(Around {
                    floats: &mut *around.floats,
                    x: around.x + x,
                    y: around.y + top,
                })
            };
            let (fragment, below) = self.layout(id, width, None, child_space, inner_around);
            if self.collapses_through(id) {
                margin = margin.join(own_top).join(below);
            } else {
                y = top + fragment.height;
                margin = below;
                at_top = false;
            }
            let shift = relative_shift(style, space);
            flow.push(Placed {
                x: x + shift.0,
                y: top + shift.1,
                fragment: Arc::new(fragment),
                gap,
            });
            previous = Some(id);
        }
        flow.height = y;
        if !at_top {
            flow.margin = margin;
        }
        flow
    }

    /// Lays out a float at the height `y` of its parent or below.
    fn float(&mut self, id: BoxId, space: Space, around: &mut Around<'_>, y: f32) -> Placed {
        let style = &self.tree.get(id).style;
        let margin = style
            .margin
            .map(|side| margin(side, space.width).unwrap_or(0.0));
        let available = space.width - margin.width();
        let width = self.border_width(id, space, available, Sizing::Shrink);
        let fragment = self.independent(id, width, None, space);
        let top = (around.y + y).max(around.floats.clear(style.clear));
        let (left, top) = around.floats.place(
            (width + margin.width(), fragment.height + margin.height()),
            top,
            style.float == Float::Left,
            (around.x, around.x + space.width),
        );
        let shift = relative_shift(style, space);
        Placed {
            x: left - around.x + margin.left + shift.0,
            y: top - around.y + margin.top + shift.1,
            fragment,
            gap: Gap::None,
        }
    }

    /// Lays out a positioned box in its containing block.
    fn absolute(&mut self, pending: Pending, corner: (f32, f32), size: (f32, f32)) -> Placed {
        let item: &'l LayoutBox = self.tree.get(pending.child);
        let style = &item.style;
        let space = Space {
            width: size.0,
            height: Some(size.1),
            offset: 0.0,
        };
        let is_sized = matches!(item.kind, BoxKind::Replaced(_) | BoxKind::Table(_));
        let resolve =
            |side: &Option<Length>, whole: f32| side.as_ref().map(|side| side.resolve(whole));
        let inset = Sides {
            top: resolve(&style.inset.top, size.1),
            right: resolve(&style.inset.right, size.0),
            bottom: resolve(&style.inset.bottom, size.1),
            left: resolve(&style.inset.left, size.0),
        };
        let own = style.margin.map(|side| margin(side, size.0));
        let margin = own.map(|side| side.unwrap_or(0.0));
        let available =
            size.0 - inset.left.unwrap_or(0.0) - inset.right.unwrap_or(0.0) - margin.width();
        let is_filled = inset.left.is_some() && inset.right.is_some() && !is_sized;
        let sizing = if is_filled {
            Sizing::Fill
        } else {
            Sizing::Shrink
        };
        let width = self.border_width(pending.child, space, available, sizing);
        let height = match (inset.top, inset.bottom) {
            (Some(top), Some(bottom)) if style.height == Size::Auto && !is_sized => {
                let edges = style.border_width.plus(&padding(style, size.0));
                let height = size.1 - top - bottom - margin.height();
                Some(clamp_height(height.max(0.0), style, &edges, Some(size.1)))
            }
            _ => None,
        };
        let fragment = self.independent(pending.child, width, height, space);
        let place = |start: Option<f32>,
                     end: Option<f32>,
                     whole: f32,
                     length: f32,
                     still: f32,
                     sides: [Option<f32>; 2]| {
            let [before, after] = sides.map(|side| side.unwrap_or(0.0));
            match (start, end) {
                (Some(start), Some(end)) => {
                    let rest = whole - start - end - length - before - after;
                    match sides {
                        [None, None] => start + (rest / 2.0).max(0.0),
                        [None, _] => start + rest,
                        _ => start + before,
                    }
                }
                (Some(start), None) => start + before,
                (None, Some(end)) => whole - end - after - length,
                (None, None) => still + before,
            }
        };
        let x = place(
            inset.left,
            inset.right,
            size.0,
            width,
            pending.x - corner.0,
            [own.left, own.right],
        );
        let y = place(
            inset.top,
            inset.bottom,
            size.1,
            fragment.height,
            pending.y - corner.1,
            [own.top, own.bottom],
        );
        Placed {
            x: corner.0 + x,
            y: corner.1 + y,
            fragment,
            gap: Gap::None,
        }
    }

    /// Lays out the content of a box in columns.
    fn columns(&mut self, id: BoxId, item: &'l LayoutBox, space: Space) -> Flow {
        let style = &item.style;
        let gap = style
            .column_gap
            .as_ref()
            .map_or(style.font_size, |gap| gap.resolve(space.width).max(0.0));
        let fitting = style.column_width.map(|width| {
            let count = (space.width + gap) / (width.max(1.0) + gap);
            (count + SLACK).clamp(1.0, 100.0) as u16
        });
        let count = match (fitting, style.column_count) {
            (Some(fitting), Some(count)) => fitting.min(count),
            (Some(count), None) | (None, Some(count)) => count,
            (None, None) => 1,
        }
        .clamp(1, 100);
        let gaps = gap * f32::from(count - 1);
        let width = ((space.width - gaps) / f32::from(count)).max(1.0);
        let mut flow = Flow::default();
        let was_in_columns = std::mem::replace(&mut self.in_columns, true);
        // Boxes that span all columns separate the content into parts.
        let whole = [id];
        let parts: Vec<(bool, &[BoxId])> = match &item.kind {
            BoxKind::Blocks(children) => {
                let is_wide = |id: &BoxId| {
                    self.tree.get(*id).style.column_span == super::css::ColumnSpan::All
                };
                children
                    .chunk_by(|a, b| is_wide(a) == is_wide(b))
                    .map(|part| (part.first().is_some_and(is_wide), part))
                    .collect()
            }
            _ => vec![(false, &whole[..])],
        };
        for (is_wide, part) in parts {
            let part_space = Space {
                width: if is_wide { space.width } else { width },
                height: None,
                offset: space.offset + flow.height,
            };
            let mut floats = Floats::default();
            let mut around = Around {
                floats: &mut floats,
                x: 0.0,
                y: 0.0,
            };
            let mut strip = match &item.kind {
                BoxKind::Lines(_) => self.lines(id, part_space, &mut around),
                _ => self.blocks(part, style, part_space, &mut around, false),
            };
            strip.height = (strip.height + strip.margin.value()).max(floats.bottom());
            if is_wide {
                for mut child in strip.children {
                    child.y += flow.height;
                    if let Gap::Forced { next, .. } = &mut child.gap {
                        *next += flow.height;
                    }
                    flow.push(child);
                }
                flow.pending
                    .extend(strip.pending.into_iter().map(|pending| Pending {
                        y: pending.y + flow.height,
                        ..pending
                    }));
                flow.height += strip.height;
                continue;
            }
            adopt(&mut strip);
            for pending in std::mem::take(&mut strip.pending) {
                let placed = self.absolute(pending, (0.0, 0.0), (width, strip.height));
                strip.children.push(placed);
            }
            let strip = Arc::new(Fragment {
                style: style.anonymous(Display::Block),
                node: None,
                width,
                height: strip.height,
                border: Sides::default(),
                padding: Sides::default(),
                first_baseline: strip.first_baseline,
                last_baseline: strip.last_baseline,
                kind: strip.kind,
                children: strip.children,
                pending: Vec::new(),
                extent: OnceLock::new(),
            });
            self.column_rows(&strip, style, space, (count, width, gap), &mut flow);
        }
        self.in_columns = was_in_columns;
        flow
    }

    /// Cuts a strip into columns and adds them to the flow, in rows no higher than a page.
    fn column_rows(
        &mut self,
        strip: &Arc<Fragment>,
        style: &Style,
        space: Space,
        (count, width, gap): (u16, f32, f32),
        flow: &mut Flow,
    ) {
        let page = self.room.height;
        let limit = space.height.or(page).unwrap_or(f32::INFINITY);
        // shortcut: only the rows before the first page break know how much of the page is left;
        // later ones start on a new page if they do not fit. Exact once pages are cut during
        // layout instead of after it.
        let used = page.map_or(0.0, |page| {
            let start = space.offset + flow.height;
            if start < page { start } else { 0.0 }
        });
        let first_limit = if limit - used > limit / 4.0 {
            limit - used
        } else {
            limit
        };
        let slicer = Slicer::new(strip, limit);
        let mut row_style = Style::clone(&style.anonymous(Display::Block));
        row_style.column_rule_style = style.column_rule_style;
        row_style.column_rule_width = style.column_rule_width;
        row_style.column_rule_color = style.column_rule_color;
        let row_style = Arc::new(row_style);
        let mut cursor = Some(Cursor::default());
        let mut is_first = flow.children.is_empty();
        while let Some(start) = cursor {
            if self.is_stopped() {
                break;
            }
            let most = if is_first { first_limit } else { limit };
            is_first = false;
            let fill = |height: f32| {
                let mut slices = Vec::new();
                let mut cursor = Some(start);
                while let Some(from) = cursor.filter(|_| slices.len() < usize::from(count)) {
                    let (slice, next) = slicer.slice(from, height);
                    slices.push(slice);
                    cursor = next;
                }
                (slices, cursor)
            };
            let (mut slices, mut rest) = fill(most);
            let is_balanced =
                style.column_fill == super::css::ColumnFill::Balance || most == f32::INFINITY;
            if rest.is_none() && is_balanced && count > 1 {
                // Search for the least height at which everything still fits.
                let total: f32 = slices.iter().map(Slice::height).sum();
                let mut low = total / f32::from(count) * 0.9;
                let mut high = slices.iter().map(Slice::height).fold(0.0, f32::max);
                for _ in 0..14 {
                    if high - low < 0.25 {
                        break;
                    }
                    let middle = f32::midpoint(low, high);
                    let (tried, left) = fill(middle);
                    let is_whole = !tried.iter().any(|slice| slice.cuts_content);
                    if left.is_none() && is_whole {
                        slices = tried;
                        high = middle;
                    } else {
                        low = middle;
                    }
                }
                rest = None;
            }
            let height = if space.height.is_some() || rest.is_some() && most.is_finite() {
                most
            } else {
                slices.iter().map(Slice::height).fold(0.0, f32::max)
            };
            let step = width + gap;
            let is_mirrored = style.is_right_to_left();
            let slices = slices
                .into_iter()
                .zip(0..count)
                .map(|(slice, index)| {
                    let index = if is_mirrored {
                        count - 1 - index
                    } else {
                        index
                    };
                    (f32::from(index) * step, slice)
                })
                .collect();
            let row = Fragment {
                style: Arc::clone(&row_style),
                node: None,
                width: space.width,
                height,
                border: Sides::default(),
                padding: Sides::default(),
                first_baseline: strip.first_baseline.filter(|_| flow.children.is_empty()),
                last_baseline: None,
                kind: FragmentKind::Columns(Columns {
                    strip: Arc::clone(strip),
                    slices,
                    gap,
                }),
                children: Vec::new(),
                pending: Vec::new(),
                extent: OnceLock::new(),
            };
            let gap = if flow.children.is_empty() {
                Gap::None
            } else {
                Gap::Allowed
            };
            flow.push(Placed {
                x: 0.0,
                y: flow.height,
                fragment: Arc::new(row),
                gap,
            });
            flow.height += height;
            cursor = rest;
        }
    }

    /// Puts small text above or below its base.
    fn ruby(&mut self, base: BoxId, text: BoxId, space: Space) -> Flow {
        let is_under = self.tree.get(text).style.ruby_position == RubyPosition::Under;
        let mut lay_out = |id: BoxId| {
            let (_, width) = self.intrinsic(id);
            self.independent(id, width, None, space)
        };
        let (base, text) = (lay_out(base), lay_out(text));
        let (base_y, text_y) = if is_under {
            (0.0, base.height)
        } else {
            (text.height, 0.0)
        };
        let height = base.height + text.height;
        let baseline = base.first_baseline.unwrap_or(base.height) + base_y;
        let center = |fragment: Arc<Fragment>, y: f32| Placed {
            x: (space.width - fragment.width) / 2.0,
            y,
            fragment,
            gap: Gap::None,
        };
        Flow {
            children: vec![center(base, base_y), center(text, text_y)],
            height,
            first_baseline: Some(baseline),
            last_baseline: Some(baseline),
            ..Flow::default()
        }
    }

    /// Lays out a box whose lines run across those around it. `length` is the space along its
    /// lines, if it is known.
    fn turned(&mut self, id: BoxId, length: Option<f32>) -> Arc<Fragment> {
        let limit = length.or(self.room.height).unwrap_or(self.room.width);
        let space = Space {
            width: limit,
            height: None,
            offset: 0.0,
        };
        let width = self.border_width(id, space, limit, Sizing::Shrink);
        self.independent(id, width, None, space)
    }

    /// Returns the left edge and the width of a block between two edges.
    fn place_block(
        &mut self,
        id: BoxId,
        parent: &Style,
        space: Space,
        left: f32,
        right: f32,
    ) -> (f32, f32) {
        let item = self.tree.get(id);
        let style = &item.style;
        let (before, after) = (
            margin(&style.margin.left, space.width),
            margin(&style.margin.right, space.width),
        );
        let fixed = before.unwrap_or(0.0) + after.unwrap_or(0.0);
        // Floats may lie in the margin of a box.
        let (left, right) = if left > 0.0 || right < space.width {
            let start = before.unwrap_or(0.0).max(left) - before.unwrap_or(0.0);
            let end = (space.width - after.unwrap_or(0.0)).min(right) + after.unwrap_or(0.0);
            (start, end)
        } else {
            (left, right)
        };
        let sizing = match item.kind {
            BoxKind::Replaced(_) | BoxKind::Table(_) | BoxKind::Turned(_) => Sizing::Shrink,
            _ => Sizing::Fill,
        };
        let width = self.border_width(id, space, right - left - fixed, sizing);
        let rest = right - left - fixed - width;
        let x = match (before, after) {
            (None, None) => left + (rest / 2.0).max(0.0),
            (None, Some(_)) => left + rest,
            (Some(before), Some(_)) if parent.is_right_to_left() => left + before + rest,
            (Some(before), _) => left + before,
        };
        (x, width)
    }

    /// Returns the width of a border box. `available` is the space inside its margins.
    fn border_width(&mut self, id: BoxId, space: Space, available: f32, sizing: Sizing) -> f32 {
        let item: &'l LayoutBox = self.tree.get(id);
        let style = &item.style;
        let edges = self.borders(id).plus(&padding(style, space.width));
        if let BoxKind::Replaced(replaced) = &item.kind {
            let inner = (available - edges.width()).max(0.0);
            return self.replaced_size(replaced, style, space, inner).0 + edges.width();
        }
        let to_border = |width: f32| match style.box_sizing {
            BoxSizing::Content => width.max(0.0) + edges.width(),
            BoxSizing::Border => width.max(edges.width()),
        };
        let is_table = matches!(item.kind, BoxKind::Table(_));
        let keyword = |layouter: &mut Self, size: &Size| match size {
            Size::MinContent => Some(layouter.intrinsic(id).0),
            Size::MaxContent => Some(layouter.intrinsic(id).1),
            Size::FitContent => {
                let (least, most) = layouter.intrinsic(id);
                Some(most.min(available.max(least)))
            }
            size => size.resolve(Some(space.width)).map(to_border),
        };
        let mut width = match keyword(self, &style.width) {
            Some(width) => width,
            None if sizing == Sizing::Fill => available.max(edges.width()),
            None => {
                let ratio = style.aspect_ratio.zip(style.height.resolve(space.height));
                match ratio {
                    Some((ratio, height)) => to_border(height * ratio),
                    None => {
                        let (least, most) = self.intrinsic(id);
                        most.min(available.max(least))
                    }
                }
            }
        };
        if let Some(most) = keyword(self, &style.max_width) {
            width = width.min(most);
        }
        if let Some(least) = keyword(self, &style.min_width) {
            width = width.max(least);
        }
        if is_table {
            width = width.max(self.intrinsic(id).0);
        }
        width
    }

    /// Returns the least width a box needs beside floats, with its margins.
    fn least_width(&mut self, id: BoxId, space: Space) -> f32 {
        let item = self.tree.get(id);
        let margin = item
            .style
            .margin
            .map(|side| margin(side, space.width).unwrap_or(0.0));
        let is_sized = matches!(item.kind, BoxKind::Replaced(_) | BoxKind::Table(_))
            || item.style.width != Size::Auto;
        let width = if is_sized {
            self.border_width(id, space, space.width - margin.width(), Sizing::Shrink)
        } else {
            self.intrinsic(id).0
        };
        width + margin.width()
    }

    /// Returns the size of the content box of an image with its ratio of width to height.
    fn replaced_size(
        &self,
        replaced: &Replaced,
        style: &Style,
        space: Space,
        available: f32,
    ) -> (f32, f32, Option<f32>) {
        let edges = style.border_width.plus(&padding(style, space.width));
        let inner = |size: &Size, whole: Option<f32>, edges: f32| {
            size.resolve(whole).map(|size| match style.box_sizing {
                BoxSizing::Content => size,
                BoxSizing::Border => (size - edges).max(0.0),
            })
        };
        let own_width = inner(&style.width, Some(space.width), edges.width());
        let own_height = inner(&style.height, space.height, edges.height());
        let natural = replaced.natural;
        let ratio = style
            .aspect_ratio
            .or(natural.ratio)
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
        let (mut width, mut height) = match (own_width, own_height) {
            (Some(width), Some(height)) => (width, height),
            (Some(width), None) => {
                let height = ratio.map(|ratio| width / ratio).or(natural.height);
                (width, height.unwrap_or(MISSING_SIZE.1))
            }
            (None, Some(height)) => {
                let width = ratio.map(|ratio| height * ratio).or(natural.width);
                (width.unwrap_or(MISSING_SIZE.0), height)
            }
            (None, None) => match (natural.width, natural.height, ratio) {
                (Some(width), Some(height), _) => (width, height),
                (Some(width), None, Some(ratio)) => (width, width / ratio),
                (None, Some(height), Some(ratio)) => (height * ratio, height),
                (None, None, Some(ratio)) => (available, available / ratio),
                (width, height, None) => (
                    width.unwrap_or(MISSING_SIZE.0),
                    height.unwrap_or(MISSING_SIZE.1),
                ),
            },
        };
        let mut limit = |most_width: Option<f32>, most_height: Option<f32>, keeps_ratio: bool| {
            if let Some(most) = most_width.filter(|most| width > *most) {
                if let Some(ratio) = ratio.filter(|_| own_height.is_none() || keeps_ratio) {
                    height = most / ratio;
                }
                width = most;
            }
            if let Some(most) = most_height.filter(|most| height > *most) {
                if let Some(ratio) = ratio.filter(|_| own_width.is_none() || keeps_ratio) {
                    width = most * ratio;
                }
                height = most;
            }
        };
        limit(
            inner(&style.max_width, Some(space.width), edges.width()),
            inner(&style.max_height, space.height, edges.height()),
            false,
        );
        // Pages cannot scroll, so images without a size of their own must fit.
        let page = self
            .room
            .height
            .map(|page| (page - edges.height()).max(1.0));
        limit(own_width.is_none().then_some(available), page, true);
        if let Some(least) = inner(&style.min_width, Some(space.width), edges.width())
            && width < least
        {
            if let Some(ratio) = ratio.filter(|_| own_height.is_none()) {
                height = least / ratio;
            }
            width = least;
        }
        if let Some(least) = inner(&style.min_height, space.height, edges.height())
            && height < least
        {
            if let Some(ratio) = ratio.filter(|_| own_width.is_none()) {
                width = least * ratio;
            }
            height = least;
        }
        (width, height, ratio)
    }

    /// Returns the smallest and the largest useful width of a border box.
    fn intrinsic(&mut self, id: BoxId) -> (f32, f32) {
        if let Some(known) = self.intrinsic.get(&id) {
            return *known;
        }
        if self.is_stopped() {
            return (0.0, 0.0);
        }
        let item: &'l LayoutBox = self.tree.get(id);
        let style = &item.style;
        let edges = style.border_width.plus(&padding(style, 0.0));
        let endless = Space {
            width: 0.0,
            height: None,
            offset: 0.0,
        };
        let to_border = |size: f32| match style.box_sizing {
            BoxSizing::Content => size + edges.width(),
            BoxSizing::Border => size.max(edges.width()),
        };
        let fixed = |size: &Size| match size {
            Size::Length(length) if !length.has_percent() => Some(to_border(length.resolve(0.0))),
            _ => None,
        };
        let mut widths = match (&item.kind, fixed(&style.width)) {
            (BoxKind::Replaced(replaced), _) => {
                let available = Space {
                    width: self.room.width,
                    ..endless
                };
                let (width, ..) = self.replaced_size(replaced, style, available, self.room.width);
                let is_relative = matches!(&style.width, Size::Length(length) if length.has_percent())
                    || matches!(&style.max_width, Size::Length(length) if length.has_percent());
                let least = if is_relative { 0.0 } else { width };
                (least + edges.width(), width + edges.width())
            }
            (BoxKind::Table(table), width) => {
                let (least, most) = self.table_widths(item, table);
                width.map_or((least, most), |width| (width.max(least), width.max(least)))
            }
            (_, Some(width)) => (width, width),
            (_, None) => self.content_widths(id, item),
        };
        if let Some(most) = fixed(&style.max_width) {
            widths = (widths.0.min(most), widths.1.min(most));
        }
        if let Some(least) = fixed(&style.min_width) {
            widths = (widths.0.max(least), widths.1.max(least));
        }
        widths.1 = widths.1.max(widths.0);
        self.intrinsic.insert(id, widths);
        widths
    }

    /// Returns the intrinsic widths of a border box as if no width was given.
    fn content_widths(&mut self, id: BoxId, item: &'l LayoutBox) -> (f32, f32) {
        let style = &item.style;
        let edges = self.borders(id).plus(&padding(style, 0.0)).width();
        let (mut least, mut most) = match &item.kind {
            BoxKind::Blocks(children) => self.stacked_widths(children),
            BoxKind::Lines(_) => self.line_widths(id),
            BoxKind::Flex(children) | BoxKind::Grid(children) => {
                self.flexible_widths(children, item)
            }
            BoxKind::Math(math) => {
                let width = super::math::lay_out(math, self.fonts).width;
                (width, width)
            }
            BoxKind::Ruby { base, text } => {
                let (base, text) = (self.intrinsic(*base).1, self.intrinsic(*text).1);
                (base.max(text), base.max(text))
            }
            BoxKind::Turned(child) => {
                let width = self.turned(*child, None).height;
                (width, width)
            }
            // They have widths of their own.
            BoxKind::Replaced(_) | BoxKind::Table(_) => return self.intrinsic(id),
        };
        if has_columns(item) {
            let count = f32::from(style.column_count.unwrap_or(1).clamp(1, 100));
            let gap = style
                .column_gap
                .as_ref()
                .map_or(style.font_size, |gap| gap.resolve(0.0));
            most = most.max(style.column_width.unwrap_or(0.0));
            let gaps = gap * (count - 1.0);
            (least, most) = (least * count + gaps, most * count + gaps);
        }
        (least + edges, most + edges)
    }

    /// Returns the intrinsic widths of a box with its margins.
    fn outer_intrinsic(&mut self, id: BoxId) -> (f32, f32) {
        let own = &self.tree.get(id).style.margin;
        let margins =
            margin(&own.left, 0.0).unwrap_or(0.0) + margin(&own.right, 0.0).unwrap_or(0.0);
        let (least, most) = self.intrinsic(id);
        (least + margins, most + margins)
    }

    fn stacked_widths(&mut self, children: &[BoxId]) -> (f32, f32) {
        let (mut least, mut most) = (0.0_f32, 0.0_f32);
        // Floats go beside each other.
        let mut floating = 0.0_f32;
        for &child in children {
            let style = &self.tree.get(child).style;
            if style.position.is_out_of_flow() {
                continue;
            }
            let widths = self.outer_intrinsic(child);
            least = least.max(widths.0);
            if style.float == Float::None {
                if style.clear != Clear::None {
                    floating = 0.0;
                }
                most = most.max(widths.1 + floating);
            } else {
                floating += widths.1;
                most = most.max(floating);
            }
        }
        (least, most)
    }

    /// Returns the margin above a box, joined with those of the boxes at its top.
    fn top_margin(&self, id: BoxId, width: f32) -> Margin {
        let item = self.tree.get(id);
        let style = &item.style;
        let mut total = Margin::of(margin(&style.margin.top, width).unwrap_or(0.0));
        let BoxKind::Blocks(children) = &item.kind else {
            return total;
        };
        let has_edge = style.border_width.top > 0.0 || padding(style, width).top > 0.0;
        if is_context(item) || has_edge {
            return total;
        }
        for &child in children {
            let style = &self.tree.get(child).style;
            if style.position.is_out_of_flow() || style.float != Float::None {
                continue;
            }
            total = total.join(self.top_margin(child, width));
            if !self.collapses_through(child) {
                break;
            }
            total = total.join(Margin::of(
                margin(&style.margin.bottom, width).unwrap_or(0.0),
            ));
        }
        total
    }

    /// Whether a box has no height, so that the margins above and below it touch.
    fn collapses_through(&self, id: BoxId) -> bool {
        let item = self.tree.get(id);
        let style = &item.style;
        let is_zero = |size: &Size| size.resolve(None).is_none_or(|size| size <= 0.0);
        let has_edges = style.border_width.height() > 0.0
            || style.padding.top != Length::ZERO
            || style.padding.bottom != Length::ZERO;
        if is_context(item)
            || has_edges
            || item.marker.is_some()
            || style.aspect_ratio.is_some()
            || !is_zero(&style.height)
            || !is_zero(&style.min_height)
        {
            return false;
        }
        match &item.kind {
            BoxKind::Lines(paragraph) => !paragraph.has_lines,
            BoxKind::Blocks(children) => children.iter().all(|&child| {
                let style = &self.tree.get(child).style;
                style.position.is_out_of_flow()
                    || style.float != Float::None
                    || self.collapses_through(child)
            }),
            _ => false,
        }
    }

    /// Says what a page break between two boxes means.
    fn gap(&self, before: BoxId, after: BoxId) -> Gap {
        let edges = [self.edge_break(before, true), self.edge_break(after, false)];
        let is_forced =
            |value: &Break| value.is_page() || self.in_columns && *value == Break::Column;
        let names = [before, after].map(|id| &self.tree.get(id).style.page);
        if let Some(side) = edges.iter().rev().copied().find(is_forced) {
            // `left` and `right` say more than `page`.
            let named = edges
                .iter()
                .copied()
                .find(|side| matches!(side, Break::Left | Break::Right));
            return Gap::Forced {
                side: named.unwrap_or(side),
                next: 0.0,
            };
        }
        if names[0] != names[1] && !self.in_columns {
            return Gap::Forced {
                side: Break::Page,
                next: 0.0,
            };
        }
        if edges
            .iter()
            .any(|edge| matches!(edge, Break::Avoid | Break::AvoidColumn))
        {
            return Gap::Avoid;
        }
        Gap::Allowed
    }

    /// Returns the break that a box, or the first or last box in it, asks for at its edge.
    fn edge_break(&self, id: BoxId, is_end: bool) -> Break {
        let mut current = id;
        loop {
            let item = self.tree.get(current);
            let own = if is_end {
                item.style.break_after
            } else {
                item.style.break_before
            };
            if own != Break::Auto {
                return own;
            }
            let BoxKind::Blocks(children) = &item.kind else {
                return own;
            };
            let in_flow = |id: &&BoxId| {
                let style = &self.tree.get(**id).style;
                !style.position.is_out_of_flow() && style.float == Float::None
            };
            let next = if is_end {
                children.iter().rev().find(in_flow)
            } else {
                children.iter().find(in_flow)
            };
            match next {
                Some(&next) => current = next,
                None => return own,
            }
        }
    }
}

/// Moves the positioned boxes that wait inside the children to their parent.
fn adopt(flow: &mut Flow) {
    for child in &flow.children {
        flow.pending
            .extend(child.fragment.pending.iter().map(|pending| Pending {
                child: pending.child,
                x: pending.x + child.x,
                y: pending.y + child.y,
            }));
    }
}

/// Whether floats outside do not reach into a box, nor its floats out of it.
fn is_context(item: &LayoutBox) -> bool {
    let style = &item.style;
    !matches!(item.kind, BoxKind::Blocks(_) | BoxKind::Lines(_))
        || style.overflow != Overflow::Visible
        || style.float != Float::None
        || style.position.is_out_of_flow()
        || matches!(
            style.display,
            Display::FlowRoot
                | Display::InlineBlock
                | Display::TableCell
                | Display::TableCaption
                | Display::Flex
                | Display::Grid
        )
        || has_columns(item)
}

fn has_columns(item: &LayoutBox) -> bool {
    matches!(item.kind, BoxKind::Blocks(_) | BoxKind::Lines(_))
        && (item.style.column_width.is_some() || item.style.column_count.is_some_and(|n| n > 1))
}

/// Whether a box should stay on one page.
pub(super) fn avoids_breaks(style: &Style) -> bool {
    style.break_inside == BreakInside::Avoid
}

/// Returns a margin in points; `None` for `auto`.
fn margin(side: &Option<Length>, width: f32) -> Option<f32> {
    side.as_ref().map(|side| side.resolve(width))
}

fn padding(style: &Style, width: f32) -> Sides<f32> {
    style.padding.map(|side| side.resolve(width).max(0.0))
}

/// Returns the height of the border box, if the style gives one that does not depend on content.
fn definite_height(style: &Style, edges: &Sides<f32>, whole: Option<f32>) -> Option<f32> {
    let height = to_border_height(style.height.resolve(whole)?, style, edges);
    Some(clamp_height(height, style, edges, whole))
}

fn to_border_height(height: f32, style: &Style, edges: &Sides<f32>) -> f32 {
    match style.box_sizing {
        BoxSizing::Content => height.max(0.0) + edges.height(),
        BoxSizing::Border => height.max(edges.height()),
    }
}

fn clamp_height(height: f32, style: &Style, edges: &Sides<f32>, whole: Option<f32>) -> f32 {
    let limit = |size: &Size| {
        size.resolve(whole)
            .map(|size| to_border_height(size, style, edges))
    };
    let height = limit(&style.max_height).map_or(height, |most| height.min(most));
    limit(&style.min_height).map_or(height, |least| height.max(least))
}

/// Returns how far `position: relative` moves a box.
fn relative_shift(style: &Style, space: Space) -> (f32, f32) {
    if style.position != Position::Relative {
        return (0.0, 0.0);
    }
    let shift = |start: &Option<Length>, end: &Option<Length>, whole: f32| match (start, end) {
        (Some(start), _) => start.resolve(whole),
        (None, Some(end)) => -end.resolve(whole),
        (None, None) => 0.0,
    };
    (
        shift(&style.inset.left, &style.inset.right, space.width),
        shift(
            &style.inset.top,
            &style.inset.bottom,
            space.height.unwrap_or(0.0),
        ),
    )
}
