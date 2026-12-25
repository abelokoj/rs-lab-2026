//! Flex and grid containers. The `taffy` crate places the items; their content is ours.

use std::collections::HashMap;
use std::sync::Arc;

use taffy::{
    AlignContent, AlignItems, AvailableSpace, Baselines, Dimension, GridPlacement,
    GridTemplateArea, GridTemplateAreas, GridTemplateComponent, GridTemplateRepetition,
    LengthPercentage, LengthPercentageAuto, Line, MaxTrackSizingFunction, MinMax,
    MinTrackSizingFunction, Point, Rect, RepetitionCount, TaffyTree, TrackSizingFunction,
};

use super::{Flow, FragmentKind, Gap, Layouter, Pending, Placed, Space, padding, relative_shift};
use crate::html::boxes::{BoxId, BoxKind, LayoutBox};
use crate::html::css::{
    Alignment, BoxSizing, Display, FlexDirection, FlexWrap, GridLine, GridRepeat, GridTrack,
    Length, Overflow, Size, Style, TrackSize,
};

type Names = Vec<Vec<String>>;

impl<'l> Layouter<'l> {
    /// Lays out the items of a flex or grid container.
    pub(super) fn flexible(&mut self, children: &[BoxId], item: &LayoutBox, space: Space) -> Flow {
        let mut flow = Flow {
            kind: FragmentKind::Items,
            ..Flow::default()
        };
        for &child in children {
            if self.tree.get(child).style.position.is_out_of_flow() {
                flow.pending.push(Pending {
                    child,
                    x: 0.0,
                    y: 0.0,
                });
            }
        }
        let width = AvailableSpace::Definite(space.width);
        let Some((height, items)) = self.solve(children, item, Some(space), width) else {
            return flow;
        };
        flow.height = height;
        for (child, place, size) in items.placed {
            if self.is_stopped() {
                break;
            }
            let own = Space {
                width: space.width,
                height: space.height,
                offset: space.offset + place.1,
            };
            let fragment = self.independent(child, size.0, Some(size.1), own);
            let shift = relative_shift(&self.tree.get(child).style, own);
            flow.push(Placed {
                x: place.0 + shift.0,
                y: place.1 + shift.1,
                fragment,
                gap: Gap::None,
            });
        }
        // Baselines come from the first item, wherever the others are.
        if let Some(first) = flow.children.first() {
            flow.first_baseline = first.fragment.first_baseline.map(|own| own + first.y);
        }
        flow
    }

    /// Returns the smallest and the largest useful width of the content of a container.
    pub(super) fn flexible_widths(&mut self, children: &[BoxId], item: &LayoutBox) -> (f32, f32) {
        let mut width = |available: AvailableSpace| {
            let solved = self.solve(children, item, None, available);
            solved.map_or(0.0, |(_, items)| items.width)
        };
        (
            width(AvailableSpace::MinContent),
            width(AvailableSpace::MaxContent),
        )
    }

    /// Computes the places of the items. `space` is the content box of the container, if known.
    fn solve(
        &mut self,
        children: &[BoxId],
        item: &LayoutBox,
        space: Option<Space>,
        available: AvailableSpace,
    ) -> Option<(f32, Items)> {
        let mut ordered: Vec<BoxId> = children
            .iter()
            .copied()
            .filter(|&child| !self.tree.get(child).style.position.is_out_of_flow())
            .collect();
        ordered.sort_by_key(|&child| self.tree.get(child).style.order);
        let style = &item.style;
        let whole = space.map(|space| space.width);
        let mut tree: TaffyTree<BoxId> = TaffyTree::new();
        tree.disable_rounding();
        let mut nodes = Vec::with_capacity(ordered.len());
        let mut has_baselines = style.align_items == Alignment::Baseline;
        for &child in &ordered {
            let own = self.tree.get(child);
            has_baselines |= own.style.align_self == Alignment::Baseline;
            nodes.push(
                tree.new_leaf_with_context(item_style(own, whole), child)
                    .ok()?,
            );
        }
        let root = tree
            .new_with_children(container_style(style, space), &nodes)
            .ok()?;
        let percent_height = space.and_then(|space| space.height);
        let measure = |inputs: taffy::LayoutInput,
                       _: taffy::NodeId,
                       context: Option<&mut BoxId>,
                       own: &taffy::Style| {
            let mut baseline = None;
            let mut output = taffy::compute_leaf_layout(
                inputs,
                own,
                |_, _| 0.0,
                |_, room: taffy::Size<AvailableSpace>| {
                    let Some(&mut child) = context else {
                        return taffy::Size::ZERO;
                    };
                    let known = inputs.known_dimensions;
                    let content = Room {
                        width: (known.width.is_some() || !own.size.width.is_auto())
                            .then_some(room.width)
                            .and_then(AvailableSpace::into_option),
                        height: (known.height.is_some() || !own.size.height.is_auto())
                            .then_some(room.height)
                            .and_then(AvailableSpace::into_option),
                        limit: room.width,
                    };
                    let whole = inputs.parent_size.width.or(whole).unwrap_or(0.0);
                    let (size, found) = self.measure(child, content, whole, percent_height);
                    baseline = found;
                    size
                },
            );
            if has_baselines {
                output.baselines = Baselines::from_first(baseline);
            }
            output
        };
        let room = taffy::Size {
            width: available,
            height: space
                .and_then(|space| space.height)
                .map_or(AvailableSpace::MaxContent, AvailableSpace::Definite),
        };
        tree.compute_layout_with_measure(root, room, measure).ok()?;
        let mut placed = Vec::with_capacity(ordered.len());
        for (&child, &node) in ordered.iter().zip(&nodes) {
            let layout = tree.layout(node).ok()?;
            placed.push((
                child,
                (layout.location.x, layout.location.y),
                (layout.size.width, layout.size.height),
            ));
        }
        let size = tree.layout(root).ok()?.size;
        Some((
            size.height,
            Items {
                placed,
                width: size.width,
            },
        ))
    }

    /// Returns the size of the content box of an item, and its baseline in the border box.
    fn measure(
        &mut self,
        id: BoxId,
        content: Room,
        whole: f32,
        percent_height: Option<f32>,
    ) -> (taffy::Size<f32>, Option<f32>) {
        let item: &'l LayoutBox = self.tree.get(id);
        let edges = item.style.border_width.plus(&padding(&item.style, whole));
        let ratio = match &item.kind {
            BoxKind::Replaced(replaced) => replaced.natural.ratio,
            _ => None,
        };
        let width = match (content.width, content.height.zip(ratio)) {
            (Some(width), _) => width + edges.width(),
            (None, Some((height, ratio))) => height * ratio + edges.width(),
            (None, None) => {
                let (least, most) = self.intrinsic(id);
                match content.limit {
                    AvailableSpace::Definite(limit) => most.min((limit + edges.width()).max(least)),
                    AvailableSpace::MinContent => least,
                    AvailableSpace::MaxContent => most,
                }
            }
        };
        let space = Space {
            width: whole,
            height: percent_height,
            offset: 0.0,
        };
        let height = content.height.map(|height| height + edges.height());
        let fragment = self.independent(id, width, height, space);
        let size = taffy::Size {
            width: (width - edges.width()).max(0.0),
            height: (fragment.height - edges.height()).max(0.0),
        };
        (size, fragment.first_baseline)
    }
}

/// The space for the content of an item: what is known of it, and the limit of its width.
struct Room {
    width: Option<f32>,
    height: Option<f32>,
    limit: AvailableSpace,
}

type PlacedItem = (BoxId, (f32, f32), (f32, f32));

struct Items {
    /// Boxes with their corner and size.
    placed: Vec<PlacedItem>,
    /// Width of the container.
    width: f32,
}

/// Splits a length into points or a fraction. Mixed ones need the width of the container.
enum Simple {
    Points(f32),
    Fraction(f32),
}

fn simple(length: &Length, whole: Option<f32>) -> Simple {
    if let Length::Linear { points, fraction } = length
        && *points == 0.0
        && *fraction != 0.0
    {
        return Simple::Fraction(*fraction);
    }
    Simple::Points(length.resolve(whole.unwrap_or(0.0)))
}

fn side(length: &Length, whole: Option<f32>) -> LengthPercentage {
    match simple(length, whole) {
        Simple::Points(points) => LengthPercentage::length(points),
        Simple::Fraction(fraction) => LengthPercentage::percent(fraction),
    }
}

fn margin_side(length: &Option<Length>, whole: Option<f32>) -> LengthPercentageAuto {
    match length.as_ref().map(|length| simple(length, whole)) {
        Some(Simple::Points(points)) => LengthPercentageAuto::length(points),
        Some(Simple::Fraction(fraction)) => LengthPercentageAuto::percent(fraction),
        None => LengthPercentageAuto::auto(),
    }
}

fn dimension(size: &Size, whole: Option<f32>) -> Dimension {
    match size {
        Size::Length(length) => match simple(length, whole) {
            Simple::Points(points) => Dimension::length(points),
            Simple::Fraction(fraction) => Dimension::percent(fraction),
        },
        Size::MinContent => Dimension::min_content(),
        Size::MaxContent => Dimension::max_content(),
        Size::FitContent => Dimension::fit_content(),
        Size::Auto => Dimension::auto(),
    }
}

/// Limits have no keywords here: the content sizes that they stand for apply anyway.
fn limit(size: &Size, whole: Option<f32>) -> LengthPercentageAuto {
    match size {
        Size::Length(length) => margin_side(&Some(length.clone()), whole),
        _ => LengthPercentageAuto::auto(),
    }
}

fn item_style(item: &LayoutBox, whole: Option<f32>) -> taffy::Style {
    let style = &item.style;
    let overflow = match style.overflow {
        Overflow::Visible | Overflow::Scroll => taffy::Overflow::Visible,
        Overflow::Hidden => taffy::Overflow::Hidden,
    };
    let align = |alignment: Alignment| (alignment != Alignment::Normal).then(|| items(alignment));
    taffy::Style {
        item_is_table: matches!(item.kind, BoxKind::Table(_)),
        item_is_replaced: matches!(item.kind, BoxKind::Replaced(_)),
        box_sizing: match style.box_sizing {
            BoxSizing::Content => taffy::BoxSizing::ContentBox,
            BoxSizing::Border => taffy::BoxSizing::BorderBox,
        },
        overflow: Point {
            x: overflow,
            y: overflow,
        },
        size: taffy::Size {
            width: dimension(&style.width, whole),
            height: dimension(&style.height, None),
        },
        min_size: taffy::Size {
            width: limit(&style.min_width, whole),
            height: limit(&style.min_height, None),
        },
        max_size: taffy::Size {
            width: limit(&style.max_width, whole),
            height: limit(&style.max_height, None),
        },
        aspect_ratio: style.aspect_ratio.or(match &item.kind {
            BoxKind::Replaced(replaced) => replaced.natural.ratio,
            _ => None,
        }),
        margin: Rect {
            left: margin_side(&style.margin.left, whole),
            right: margin_side(&style.margin.right, whole),
            top: margin_side(&style.margin.top, whole),
            bottom: margin_side(&style.margin.bottom, whole),
        },
        padding: Rect {
            left: side(&style.padding.left, whole),
            right: side(&style.padding.right, whole),
            top: side(&style.padding.top, whole),
            bottom: side(&style.padding.bottom, whole),
        },
        border: Rect {
            left: LengthPercentage::length(style.border_width.left),
            right: LengthPercentage::length(style.border_width.right),
            top: LengthPercentage::length(style.border_width.top),
            bottom: LengthPercentage::length(style.border_width.bottom),
        },
        align_self: align(style.align_self),
        justify_self: align(style.justify_self),
        flex_grow: style.flex_grow,
        flex_shrink: style.flex_shrink,
        flex_basis: match &style.flex_basis {
            Some(basis) => dimension(basis, whole),
            None => Dimension::content(),
        },
        grid_row: Line {
            start: placement(&style.grid_row_start),
            end: placement(&style.grid_row_end),
        },
        grid_column: Line {
            start: placement(&style.grid_column_start),
            end: placement(&style.grid_column_end),
        },
        ..taffy::Style::DEFAULT
    }
}

/// Returns the style of the content box of a container. Its edges are added outside.
fn container_style(style: &Style, space: Option<Space>) -> taffy::Style {
    let whole = space.map(|space| space.width);
    let height = space.and_then(|space| space.height);
    let gap = |gap: &Option<Length>| {
        gap.as_ref()
            .map_or(LengthPercentage::length(0.0), |gap| side(gap, whole))
    };
    let (column_tracks, column_names) = tracks(&style.grid_columns, whole);
    let (row_tracks, row_names) = tracks(&style.grid_rows, height);
    let least = style.min_height.resolve(None).map(|least| {
        // A border box includes the edges.
        let edges = style
            .border_width
            .plus(&padding(style, whole.unwrap_or(0.0)));
        match style.box_sizing {
            BoxSizing::Content => least,
            BoxSizing::Border => (least - edges.height()).max(0.0),
        }
    });
    taffy::Style {
        display: if matches!(style.display, Display::Grid | Display::InlineGrid) {
            taffy::Display::Grid
        } else {
            taffy::Display::Flex
        },
        direction: if style.is_right_to_left() {
            taffy::Direction::Rtl
        } else {
            taffy::Direction::Ltr
        },
        size: taffy::Size {
            width: whole.map_or(Dimension::auto(), Dimension::length),
            height: height.map_or(Dimension::auto(), Dimension::length),
        },
        min_size: taffy::Size {
            width: LengthPercentageAuto::auto(),
            height: least.map_or(LengthPercentageAuto::auto(), LengthPercentageAuto::length),
        },
        align_items: items(style.align_items),
        justify_items: items(style.justify_items),
        align_content: content(style.align_content),
        justify_content: content(style.justify_content),
        gap: taffy::Size {
            width: gap(&style.column_gap),
            height: gap(&style.row_gap),
        },
        flex_direction: match style.flex_direction {
            FlexDirection::Row => taffy::FlexDirection::Row,
            FlexDirection::RowReverse => taffy::FlexDirection::RowReverse,
            FlexDirection::Column => taffy::FlexDirection::Column,
            FlexDirection::ColumnReverse => taffy::FlexDirection::ColumnReverse,
        },
        flex_wrap: match style.flex_wrap {
            FlexWrap::Nowrap => taffy::FlexWrap::NoWrap,
            FlexWrap::Wrap => taffy::FlexWrap::Wrap,
            FlexWrap::WrapReverse => taffy::FlexWrap::WrapReverse,
        },
        grid_template_columns: column_tracks,
        grid_template_rows: row_tracks,
        grid_template_column_names: column_names,
        grid_template_row_names: row_names,
        grid_auto_columns: auto_tracks(&style.grid_auto_columns, whole),
        grid_auto_rows: auto_tracks(&style.grid_auto_rows, height),
        grid_auto_flow: match (style.grid_flow.by_column, style.grid_flow.is_dense) {
            (false, false) => taffy::GridAutoFlow::Row,
            (true, false) => taffy::GridAutoFlow::Column,
            (false, true) => taffy::GridAutoFlow::RowDense,
            (true, true) => taffy::GridAutoFlow::ColumnDense,
        },
        grid_template_areas: areas(&style.grid_areas),
        ..taffy::Style::DEFAULT
    }
}

const fn items(alignment: Alignment) -> AlignItems {
    match alignment {
        Alignment::Start => AlignItems::START,
        Alignment::End => AlignItems::END,
        Alignment::FlexStart => AlignItems::FLEX_START,
        Alignment::FlexEnd => AlignItems::FLEX_END,
        Alignment::Center => AlignItems::CENTER,
        Alignment::Baseline => AlignItems::BASELINE,
        Alignment::Stretch => AlignItems::STRETCH,
        _ => AlignItems::NORMAL,
    }
}

const fn content(alignment: Alignment) -> AlignContent {
    match alignment {
        Alignment::Start => AlignContent::START,
        Alignment::End => AlignContent::END,
        Alignment::FlexStart => AlignContent::FLEX_START,
        Alignment::FlexEnd => AlignContent::FLEX_END,
        Alignment::Center => AlignContent::CENTER,
        Alignment::Stretch => AlignContent::STRETCH,
        Alignment::SpaceBetween => AlignContent::SPACE_BETWEEN,
        Alignment::SpaceAround => AlignContent::SPACE_AROUND,
        Alignment::SpaceEvenly => AlignContent::SPACE_EVENLY,
        Alignment::Normal | Alignment::Baseline => AlignContent::NORMAL,
    }
}

fn placement(line: &GridLine) -> GridPlacement<String> {
    match line {
        GridLine::Auto => GridPlacement::Auto,
        GridLine::Number(number) => taffy::style_helpers::line(*number),
        GridLine::Named(name, number) => GridPlacement::NamedLine(name.to_string(), *number),
        GridLine::Span(count) => GridPlacement::Span(*count),
        GridLine::NamedSpan(name, count) => GridPlacement::NamedSpan(name.to_string(), *count),
    }
}

/// Translates a track list. There is one set of names for each line between the tracks.
fn tracks(list: &[GridTrack], whole: Option<f32>) -> (Vec<GridTemplateComponent<String>>, Names) {
    if list.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut found = Vec::new();
    let mut names: Names = vec![Vec::new()];
    for track in list {
        match track {
            GridTrack::MinMax(least, most) => {
                found.push(GridTemplateComponent::Single(track_size(
                    least, most, whole,
                )));
                names.push(Vec::new());
            }
            GridTrack::Repeat(count, inner) => {
                let mut own = Vec::new();
                let mut own_names: Names = vec![Vec::new()];
                for track in inner {
                    match track {
                        GridTrack::MinMax(least, most) => {
                            own.push(track_size(least, most, whole));
                            own_names.push(Vec::new());
                        }
                        GridTrack::Names(list) => add_names(&mut own_names, list),
                        // Repetitions do not nest.
                        GridTrack::Repeat(..) => {}
                    }
                }
                if own.is_empty() {
                    continue;
                }
                found.push(GridTemplateComponent::Repeat(GridTemplateRepetition {
                    count: match count {
                        GridRepeat::Count(count) => RepetitionCount::Count(*count),
                        GridRepeat::AutoFill => RepetitionCount::AutoFill,
                        GridRepeat::AutoFit => RepetitionCount::AutoFit,
                    },
                    tracks: own,
                    line_names: own_names,
                }));
                names.push(Vec::new());
            }
            GridTrack::Names(list) => add_names(&mut names, list),
        }
    }
    (found, names)
}

fn add_names(names: &mut Names, list: &[Arc<str>]) {
    if let Some(last) = names.last_mut() {
        last.extend(list.iter().map(|name| name.to_string()));
    }
}

fn auto_tracks(list: &[GridTrack], whole: Option<f32>) -> Vec<TrackSizingFunction> {
    list.iter()
        .filter_map(|track| match track {
            GridTrack::MinMax(least, most) => Some(track_size(least, most, whole)),
            _ => None,
        })
        .collect()
}

fn track_size(least: &TrackSize, most: &TrackSize, whole: Option<f32>) -> TrackSizingFunction {
    let min = match least {
        TrackSize::Length(length) => match simple(length, whole) {
            Simple::Points(points) => MinTrackSizingFunction::length(points),
            Simple::Fraction(fraction) => MinTrackSizingFunction::percent(fraction),
        },
        TrackSize::MinContent => MinTrackSizingFunction::min_content(),
        TrackSize::MaxContent => MinTrackSizingFunction::max_content(),
        TrackSize::Auto | TrackSize::Fraction(_) | TrackSize::FitContent(_) => {
            MinTrackSizingFunction::auto()
        }
    };
    let max = match most {
        TrackSize::Length(length) => match simple(length, whole) {
            Simple::Points(points) => MaxTrackSizingFunction::length(points),
            Simple::Fraction(fraction) => MaxTrackSizingFunction::percent(fraction),
        },
        TrackSize::MinContent => MaxTrackSizingFunction::min_content(),
        TrackSize::MaxContent => MaxTrackSizingFunction::max_content(),
        TrackSize::Auto => MaxTrackSizingFunction::auto(),
        TrackSize::Fraction(fraction) => MaxTrackSizingFunction::fr(*fraction),
        TrackSize::FitContent(length) => match simple(length, whole) {
            Simple::Points(points) => MaxTrackSizingFunction::fit_content_px(points),
            Simple::Fraction(fraction) => MaxTrackSizingFunction::fit_content_percent(fraction),
        },
    };
    MinMax { min, max }
}

/// Finds the rectangles that the names in `grid-template-areas` cover.
fn areas(rows: &[Vec<Arc<str>>]) -> Option<GridTemplateAreas<String>> {
    if rows.is_empty() {
        return None;
    }
    let mut found: HashMap<&str, GridTemplateArea<String>> = HashMap::new();
    let mut names: Vec<&str> = Vec::new();
    for (row, cells) in (1_u16..).zip(rows) {
        for (column, name) in (1_u16..).zip(cells) {
            if name.chars().all(|c| c == '.') {
                continue;
            }
            let area = found.entry(name).or_insert_with(|| {
                names.push(name);
                GridTemplateArea {
                    name: name.to_string(),
                    row_start: row,
                    row_end: row + 1,
                    column_start: column,
                    column_end: column + 1,
                }
            });
            area.row_end = area.row_end.max(row + 1);
            area.column_start = area.column_start.min(column);
            area.column_end = area.column_end.max(column + 1);
        }
    }
    let count = |count: usize| u16::try_from(count).unwrap_or(u16::MAX);
    Some(GridTemplateAreas {
        areas: names.iter().filter_map(|name| found.remove(name)).collect(),
        row_count: count(rows.len()),
        column_count: count(rows.first().map_or(0, Vec::len)),
    })
}
