//! Where nodes ended up in a strip, for links, bookmarks, and tables of contents.

use rupdf_core::Rect;

use super::dom::NodeId;
use super::layout::{Fragment, FragmentKind};
use super::pages::{Slice, Window};

/// The place of a piece of text, an image, or the start of an inline element.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Mark {
    pub(super) node: NodeId,
    /// Bytes of the text of the node, with spaces collapsed, that come before.
    pub(super) offset: usize,
    pub(super) x: f32,
    pub(super) y: f32,
    /// Edges of the line or box that stays together on a page.
    pub(super) unit: (f32, f32),
}

/// The places of a strip, in document order.
#[derive(Debug, Default)]
pub(super) struct Marks(Vec<Mark>);

impl Marks {
    pub(super) fn collect(strip: &Fragment) -> Self {
        let mut marks = Vec::new();
        walk(strip, (0.0, 0.0), Window::whole(), None, &mut marks);
        marks.sort_by_key(|mark| (mark.node, mark.offset));
        Self(marks)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Mark> {
        self.0.iter()
    }

    /// Returns the marks of the nodes from `first` up to, but not including, `end`.
    pub(super) fn within(&self, first: NodeId, end: Option<NodeId>) -> &[Mark] {
        let start = self.0.partition_point(|mark| mark.node < first);
        let end = end.map_or(self.0.len(), |end| {
            self.0.partition_point(|mark| mark.node < end)
        });
        self.0.get(start..end).unwrap_or_default()
    }

    /// Finds a place in the text of a node. For nodes that show nothing, this is the place of what
    /// comes after them.
    pub(super) fn find(&self, node: NodeId, offset: usize) -> Option<&Mark> {
        let after = self
            .0
            .partition_point(|mark| (mark.node, mark.offset) <= (node, offset));
        after
            .checked_sub(1)
            .and_then(|index| self.0.get(index))
            .filter(|mark| mark.node == node)
            .or_else(|| self.0.get(after))
            .or_else(|| self.0.last())
    }
}

/// `unit` holds the edges of the line or box around, if there is one.
fn walk(
    fragment: &Fragment,
    (x, y): (f32, f32),
    window: Window,
    unit: Option<(f32, f32)>,
    marks: &mut Vec<Mark>,
) {
    let (top, bottom) = fragment.extent();
    if y + top > window.bottom || y + bottom < window.top {
        return;
    }
    let own = (y, y + fragment.height);
    let mut mark = |node: Option<NodeId>, offset: usize, x: f32| {
        if let Some(node) = node {
            marks.push(Mark {
                node,
                offset,
                x,
                y,
                unit: unit.unwrap_or(own),
            });
        }
    };
    match &fragment.kind {
        FragmentKind::Flow | FragmentKind::Items | FragmentKind::Table(_) => {
            for child in &fragment.children {
                let place = (x + child.x, y + child.y);
                walk(&child.fragment, place, window, unit, marks);
            }
        }
        FragmentKind::Line(line) => {
            if !window.shows(own.0, own.1) {
                return;
            }
            for (node, start) in &line.starts {
                mark(Some(*node), 0, x + start);
            }
            for run in &line.runs {
                if let Some((node, offset)) = run.source {
                    mark(Some(node), offset, x + run.x);
                }
            }
            for child in &fragment.children {
                let place = (x + child.x, y + child.y);
                let unit = Some(unit.unwrap_or(own));
                walk(&child.fragment, place, Window::whole(), unit, marks);
            }
        }
        FragmentKind::Replaced { .. } | FragmentKind::Math(_) => {
            if window.shows(own.0, own.1) {
                mark(fragment.node, 0, x);
            }
        }
        FragmentKind::Columns(columns) => {
            if !window.shows(own.0, own.1) {
                return;
            }
            let edges = fragment.border.plus(&fragment.padding);
            for (left, slice) in &columns.slices {
                let place = (
                    x + edges.left + left,
                    y + edges.top + slice.main.offset - slice.main.top,
                );
                let window = slice.main.moved(place.1);
                let unit = Some(unit.unwrap_or(own));
                walk(&columns.strip, place, window, unit, marks);
            }
        }
        FragmentKind::Turned(inner) => {
            if window.shows(own.0, own.1) {
                // Everything inside counts as being at the corner of the box.
                let first = marks.len();
                let unit = Some(unit.unwrap_or(own));
                walk(inner, (0.0, 0.0), Window::whole(), unit, marks);
                for mark in marks.iter_mut().skip(first) {
                    (mark.x, mark.y) = (x, y);
                }
            }
        }
    }
}

/// Something that a slice shows, along the lines and across them, from the corner of the slice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Shown {
    pub(super) node: Option<NodeId>,
    pub(super) area: Rect,
    /// Whether there is something to see, and not only a box around other things.
    pub(super) has_ink: bool,
}

/// Reports the boxes and pieces of text that a slice shows.
pub(super) fn visit_shown(strip: &Fragment, slice: &Slice, visit: &mut impl FnMut(Shown)) {
    let top = slice.main.offset - slice.main.top;
    shown(strip, (0.0, top), slice.main.moved(top), visit);
}

fn shown(fragment: &Fragment, (x, y): (f32, f32), window: Window, visit: &mut impl FnMut(Shown)) {
    let (top, bottom) = fragment.extent();
    if y + top > window.bottom || y + bottom < window.top {
        return;
    }
    let bottom = y + fragment.height;
    let area = Rect::new(
        x,
        y.max(window.top),
        x + fragment.width,
        bottom.min(window.bottom),
    );
    let walks_into = |kind: &FragmentKind| {
        matches!(
            kind,
            FragmentKind::Flow | FragmentKind::Items | FragmentKind::Table(_)
        )
    };
    if walks_into(&fragment.kind) {
        if window.touches(y, bottom) || fragment.height <= 0.0 && window.shows(y, bottom) {
            let border = fragment.border.width() + fragment.border.height();
            visit(Shown {
                node: fragment.node,
                area,
                has_ink: border > 0.0 || fragment.style.has_background(),
            });
        }
        for child in &fragment.children {
            shown(&child.fragment, (x + child.x, y + child.y), window, visit);
        }
        return;
    }
    if !window.shows(y, bottom) {
        return;
    }
    let FragmentKind::Line(line) = &fragment.kind else {
        visit(Shown {
            node: fragment.node,
            area,
            has_ink: true,
        });
        return;
    };
    for (node, start) in &line.starts {
        visit(Shown {
            node: Some(*node),
            area: Rect::new(x + start, area.y0, x + start, area.y1),
            has_ink: false,
        });
    }
    for run in &line.runs {
        visit(Shown {
            node: run.node,
            area: Rect::new(x + run.x, area.y0, x + run.x + run.width, area.y1),
            has_ink: true,
        });
    }
    for child in &fragment.children {
        shown(
            &child.fragment,
            (x + child.x, y + child.y),
            Window::whole(),
            visit,
        );
    }
}
