//! Laying out HTML into areas that the caller chooses one by one.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use rupdf_core::{CancelToken, Cancelled, Matrix, Point, Rect};
use rupdf_display::{Device, DeviceError, DisplayList, Layout, ReplayOptions};

use super::HtmlSource;
use super::boxes::{CellResume, Resume};
use super::chapter::{Column, Document, ReaderCss};
use super::css::WritingMode;
use super::dom::{Dom, NodeId};
use super::layout::{Fragment, FragmentKind, SLACK};
use super::marks::{Mark, Marks, visit_shown};
use super::pages::{Cursor, Slice};
use super::paint::{Painter, View};
use super::parse;
use super::resource::Resources;
use crate::OpenOptions;

/// Areas in a row that may stay empty before [`Story::write`] gives up.
const MAX_EMPTY: usize = 100;

/// Longest side of an area in points.
const MAX_SIDE: f32 = 1_000_000.0;

/// How often a size is tried while content is fitted. Each step halves the possible error.
const FIT_STEPS: usize = 16;

/// How the rest of a story is made to fit into one area.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum Fit {
    /// Shows everything smaller or larger; the area stays as it is.
    Scale {
        /// Smallest scale, where 1 is the usual size.
        least: f32,
        /// Largest scale.
        most: f32,
    },
    /// Moves the right edge of the area.
    Width {
        /// Smallest width in points.
        least: f32,
        /// Largest width in points.
        most: f32,
    },
    /// Moves the bottom edge of the area.
    Height {
        /// Largest height in points.
        most: f32,
    },
}

/// What was put into an area.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Placement {
    /// The area, which differs from the one asked for if its size was fitted.
    pub area: Rect,
    /// The part of the area that has content. Empty if there is none.
    pub filled: Rect,
    /// How large the content is shown; 1 unless [`Fit::Scale`] was used.
    pub scale: f32,
    /// Whether some content did not fit and waits for the next area.
    pub more: bool,
}

/// Where an element was put.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct ElementPosition {
    /// The element. Its name, attributes, and text are in [`Story::dom`].
    pub node: NodeId,
    /// The part of the area that the element covers.
    pub area: Rect,
    /// Whether the element starts here, not in an area before.
    pub starts: bool,
    /// Whether the element ends here, not in an area after.
    pub ends: bool,
}

/// The error of a [`Story`].
#[derive(Debug)]
#[non_exhaustive]
pub enum StoryError {
    /// The area has no size, or one that is not a number, or a limit of [`Fit`] is not positive.
    InvalidArea,
    /// Many areas in a row were too small for any content.
    NoProgress,
    /// The work was stopped through [`Story::cancel_token`].
    Cancelled,
    /// The device did not accept the drawing.
    Device(DeviceError),
}

impl fmt::Display for StoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArea => f.write_str("invalid area"),
            Self::NoProgress => f.write_str("areas too small for the content"),
            Self::Cancelled => Cancelled.fmt(f),
            Self::Device(_) => f.write_str("drawing failed"),
        }
    }
}

impl Error for StoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Device(error) => Some(error),
            _ => None,
        }
    }
}

impl From<Cancelled> for StoryError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl From<DeviceError> for StoryError {
    fn from(error: DeviceError) -> Self {
        Self::Device(error)
    }
}

/// The tree as it was laid out, with its nodes numbered in document order.
struct Numbered {
    document: Document,
    /// The nodes of the tree that the caller sees.
    ids: Vec<NodeId>,
}

/// The rest of the story, laid out for one length of the lines.
struct Flowed {
    column: Column,
    /// Length of the lines.
    length: f32,
    /// Where it starts.
    from: Option<Resume>,
}

/// The content of the last area.
struct Placed {
    flowed: Arc<Flowed>,
    placement: Placement,
    /// `None` if the area is too small.
    slice: Option<Slice>,
    next: Option<Cursor>,
}

/// HTML that is laid out into one area after the other.
///
/// [`place`](Self::place) puts as much content as fits into an area, [`draw`](Self::draw) shows
/// it, and [`advance`](Self::advance) goes on with the rest. An area can be tried several times
/// before going on. [`write`](Self::write) does all this in a loop.
///
/// Areas may have any size. While they have the same width, the text is laid out only once.
/// `@page` rules do not count here.
///
/// # Examples
///
/// ```
/// use rupdf_core::{Matrix, Rect};
/// use rupdf_display::Device;
/// use rupdf_reflow::OpenOptions;
/// use rupdf_reflow::html::{HtmlSource, Story, StoryError};
///
/// # fn report(device: &mut dyn Device) -> Result<(), StoryError> {
/// let mut story = Story::new(HtmlSource::new("<h1>Report</h1>", ""), &OpenOptions::default());
/// let dom = story.dom_mut();
/// let body = dom.body();
/// for line in ["First.", "Second."] {
///     let paragraph = dom.create_element("p");
///     // These nodes were just made, so nothing can fail.
///     let _ = dom.append_text(paragraph, line);
///     let _ = dom.append(body, paragraph);
/// }
/// let area = Rect::new(36.0, 36.0, 559.0, 806.0);
/// while !story.is_finished() {
///     story.place(area)?;
///     story.draw(device, Matrix::IDENTITY)?;
///     story.advance();
/// }
/// # Ok(())
/// # }
/// ```
pub struct Story {
    dom: Dom,
    /// Everything but the markup.
    source: HtmlSource,
    layout: Layout,
    reader: ReaderCss,
    resources: Arc<Resources>,
    cancel: CancelToken,
    numbered: Option<Numbered>,
    flowed: Option<Arc<Flowed>>,
    cursor: Cursor,
    /// What was shown last of the current layout.
    last: Option<Slice>,
    placed: Option<Placed>,
    is_finished: bool,
}

impl fmt::Debug for Story {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Story")
            .field("nodes", &self.dom.len())
            .field("is_finished", &self.is_finished)
            .finish_non_exhaustive()
    }
}

impl Story {
    /// Creates a story from HTML.
    ///
    /// The font size, the style sheet of the user, and whether styles of the document count come
    /// from [`OpenOptions::layout`]; its page size is not used. Images and fonts come from
    /// [`OpenOptions::resources`].
    #[must_use]
    pub fn new(mut source: HtmlSource, options: &OpenOptions) -> Self {
        let resources = Resources::new(None, options);
        let parsed = parse::parse(&source);
        for warning in parsed.warnings {
            resources.diagnostics.warn(warning);
        }
        source.html = String::new();
        Self {
            dom: parsed.dom,
            source,
            reader: ReaderCss::new(&options.layout.user_css, &resources),
            layout: options.layout.clone(),
            resources: Arc::new(resources),
            cancel: CancelToken::new(),
            numbered: None,
            flowed: None,
            cursor: Cursor::default(),
            last: None,
            placed: None,
            is_finished: false,
        }
    }

    /// Returns the content as a tree.
    #[must_use]
    pub const fn dom(&self) -> &Dom {
        &self.dom
    }

    /// Returns the content for editing. The story starts again from the beginning.
    pub fn dom_mut(&mut self) -> &mut Dom {
        self.numbered = None;
        self.restart();
        &mut self.dom
    }

    /// Goes back to the beginning.
    pub fn restart(&mut self) {
        self.flowed = None;
        self.cursor = Cursor::default();
        self.last = None;
        self.placed = None;
        self.is_finished = false;
    }

    /// Returns a token that stops the work of this story, also from another thread.
    #[must_use]
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Whether all content has been placed and [`advance`](Self::advance) was called after it.
    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.is_finished
    }

    /// Puts as much of the remaining content as fits into an area.
    ///
    /// Calling this again before [`advance`](Self::advance) places the same content anew. A line
    /// or image that is taller than the whole area is cut and goes on in the next one. Nothing is
    /// placed if the area is not even as high as the font size.
    ///
    /// # Errors
    ///
    /// Fails if the area is empty or the work was stopped.
    pub fn place(&mut self, area: Rect) -> Result<Placement, StoryError> {
        self.place_scaled(area, 1.0)
    }

    /// Changes the scale or the area so that all of the remaining content fits, and places it.
    ///
    /// The size is as close as possible to the smallest that fits, or for [`Fit::Scale`] to the
    /// largest. If not even the limit of `fit` is enough, that limit is used and
    /// [`Placement::more`] is set.
    ///
    /// # Errors
    ///
    /// Fails if the area is empty, a limit is not positive, or the work was stopped.
    pub fn place_fitted(&mut self, area: Rect, fit: Fit) -> Result<Placement, StoryError> {
        let is_good = |least: f32, most: f32| least > 0.0 && least <= most && most.is_finite();
        match fit {
            Fit::Scale { least, most } => {
                if !is_good(least, most) {
                    return Err(StoryError::InvalidArea);
                }
                // A smaller scale is better, so search along its inverse.
                self.search(1.0 / most, 1.0 / least, |inverse| (area, 1.0 / inverse))
            }
            Fit::Width { least, most } => {
                if !is_good(least, most) {
                    return Err(StoryError::InvalidArea);
                }
                let resized = |width: f32| {
                    let Rect { x0, y0, y1, .. } = area;
                    (Rect::new(x0, y0, x0 + width, y1), 1.0)
                };
                self.search(least, most, resized)
            }
            Fit::Height { most } => {
                let least = self.layout.font_size.min(most);
                if !is_good(least, most) {
                    return Err(StoryError::InvalidArea);
                }
                let resized = |height: f32| {
                    let Rect { x0, y0, x1, .. } = area;
                    (Rect::new(x0, y0, x1, y0 + height), 1.0)
                };
                let placement = self.place(resized(most).0)?;
                let Some((slice, mode)) = self.placed.as_ref().and_then(|placed| {
                    let mode = placed.flowed.column.mode;
                    placed.slice.map(|slice| (slice, mode))
                }) else {
                    return Ok(placement);
                };
                if placement.more {
                    return Ok(placement);
                }
                if mode.is_vertical() {
                    return self.search(least, most, resized);
                }
                // The lines stay the same, so the height of the content is known.
                self.place(resized(slice.height().clamp(least, most)).0)
            }
        }
    }

    /// Finds the least size between two limits at which nothing is left.
    fn search(
        &mut self,
        least: f32,
        most: f32,
        sized: impl Fn(f32) -> (Rect, f32),
    ) -> Result<Placement, StoryError> {
        let mut place = |size: f32| {
            let (area, scale) = sized(size);
            self.place_scaled(area, scale)
        };
        let placement = place(least)?;
        if !placement.more {
            return Ok(placement);
        }
        let placement = place(most)?;
        if placement.more {
            return Ok(placement);
        }
        let (mut low, mut high) = (least, most);
        for _ in 0..FIT_STEPS {
            let middle = f32::midpoint(low, high);
            if place(middle)?.more {
                low = middle;
            } else {
                high = middle;
            }
        }
        place(high)
    }

    fn place_scaled(&mut self, area: Rect, scale: f32) -> Result<Placement, StoryError> {
        let size = (area.width() / scale, area.height() / scale);
        let is_good = |side: f32| side > 0.0 && side <= MAX_SIDE;
        if !area.is_valid() || !is_good(size.0) || !is_good(size.1) {
            return Err(StoryError::InvalidArea);
        }
        let mut placement = Placement {
            area,
            filled: Rect::new(area.x0, area.y0, area.x0, area.y0),
            scale,
            more: false,
        };
        if self.is_finished {
            self.placed = None;
            return Ok(placement);
        }
        let Some((flowed, cursor)) = self.flow(size)? else {
            // Only blank space was left. `advance` then ends the story.
            self.placed = self.flowed.clone().map(|flowed| Placed {
                flowed,
                placement,
                slice: None,
                next: None,
            });
            return Ok(placement);
        };
        let column = &flowed.column;
        let is_vertical = column.mode.is_vertical();
        let height = if is_vertical { size.0 } else { size.1 };
        if height + SLACK < self.layout.font_size {
            placement.more = true;
            self.placed = Some(Placed {
                flowed,
                placement,
                slice: None,
                next: Some(cursor),
            });
            return Ok(placement);
        }
        let (slice, next) = column.slicer.slice(cursor, height);
        placement.more = next.is_some();
        let mut filled: Option<Rect> = None;
        visit_shown(&column.strip.root, &slice, &mut |shown| {
            if shown.has_ink {
                filled = Some(filled.map_or(shown.area, |filled| union(filled, shown.area)));
            }
        });
        if let Some(filled) = filled {
            placement.filled = on_page(filled, column.mode, &placement);
        }
        self.placed = Some(Placed {
            flowed,
            placement,
            slice: Some(slice),
            next,
        });
        Ok(placement)
    }

    /// Returns the rest of the story laid out for areas of the given size, with the place to go on
    /// from. `None` if nothing is left.
    fn flow(&mut self, size: (f32, f32)) -> Result<Option<(Arc<Flowed>, Cursor)>, StoryError> {
        let length = |mode: WritingMode| if mode.is_vertical() { size.1 } else { size.0 };
        if let Some(known) = &self.flowed
            && (known.length - length(known.column.mode)).abs() <= SLACK
        {
            return Ok(Some((Arc::clone(known), self.cursor)));
        }
        let numbered = self.numbered.get_or_insert_with(|| {
            let root = self.dom.root();
            let ids = std::iter::once(root).chain(self.dom.descendants(root));
            Numbered {
                ids: ids.collect(),
                document: Document::with_dom(
                    self.dom.clone().compacted(),
                    &self.source,
                    &self.resources,
                ),
            }
        });
        let mut from = None;
        if let Some(known) = &self.flowed {
            from.clone_from(&known.from);
            if let Some(last) = self.last {
                let mark = known
                    .column
                    .marks
                    .iter()
                    .find(|mark| !last.reaches(mark.unit.0, mark.unit.1));
                let Some(mark) = mark else {
                    return Ok(None);
                };
                let mut cells = known
                    .from
                    .as_ref()
                    .map_or_else(HashMap::new, |prev| prev.cells.clone());
                collect_table_resumes(
                    &known.column.strip.root,
                    0.0,
                    &last,
                    &numbered.document.dom,
                    &known.column.marks,
                    &mut cells,
                );
                from = Some(Resume {
                    main: (mark.node, mark.offset),
                    cells,
                });
            }
        }
        let layout = Layout {
            width: size.0,
            height: size.1,
            ..self.layout.clone()
        };
        let column = Column::new(
            &numbered.document,
            &self.reader,
            &layout,
            from.as_ref(),
            &self.resources,
            &self.cancel,
        )?;
        let flowed = Arc::new(Flowed {
            length: length(column.mode),
            column,
            from,
        });
        if self.last.is_none() {
            // Nothing was shown yet, so this can take the place of the layout before.
            self.flowed = Some(Arc::clone(&flowed));
        }
        Ok(Some((flowed, Cursor::default())))
    }

    /// Goes on with the content after the last placement. Does nothing if there is none.
    pub fn advance(&mut self) {
        let Some(placed) = self.placed.take() else {
            return;
        };
        self.is_finished = placed.next.is_none();
        let Some(slice) = placed.slice else {
            return;
        };
        self.last = Some(slice);
        self.cursor = placed.next.unwrap_or_default();
        self.flowed = Some(placed.flowed);
    }

    /// Draws the content of the last placement. `transform` maps the coordinates of the area to
    /// those of the device.
    ///
    /// Nothing is drawn before the first call of [`place`](Self::place), or after
    /// [`advance`](Self::advance).
    ///
    /// # Errors
    ///
    /// Fails if the device does, or if the work was stopped.
    pub fn draw(&self, device: &mut dyn Device, transform: Matrix) -> Result<(), StoryError> {
        let (Some(placed), Some(numbered)) = (&self.placed, &self.numbered) else {
            return Ok(());
        };
        let Some(slice) = &placed.slice else {
            return Ok(());
        };
        let Placement { area, scale, .. } = placed.placement;
        let column = &placed.flowed.column;
        let bounds = Rect::new(0.0, 0.0, area.width() / scale, area.height() / scale);
        let dom = &numbered.document.dom;
        let mut painter = Painter::new(bounds, dom, &self.resources, &self.cancel);
        let view = View::new(column.mode, bounds, Matrix::IDENTITY);
        painter.slice(&column.strip.root, slice, 0.0, 0.0, view);
        for fixed in &column.strip.fixed {
            painter.fixed(&fixed.fragment, fixed.x, fixed.y, view, self.last.is_some());
        }
        let list: DisplayList = painter.finish().list;
        self.cancel.check()?;
        let options = ReplayOptions {
            transform: Matrix::scale(scale, scale)
                .concat(Matrix::translate(area.x0, area.y0))
                .concat(transform),
            area: None,
            cancel: self.cancel.clone(),
        };
        list.replay(device, &options)?;
        Ok(())
    }

    /// Reports where the elements of the last placement are, in document order.
    ///
    /// Use it to collect headings for a table of contents, the targets of links, or the areas of
    /// `a` elements.
    pub fn for_each_element(&self, mut visit: impl FnMut(ElementPosition)) {
        let (Some(placed), Some(numbered)) = (&self.placed, &self.numbered) else {
            return;
        };
        let Some(slice) = &placed.slice else {
            return;
        };
        let column = &placed.flowed.column;
        let mut shown = Vec::new();
        visit_shown(&column.strip.root, slice, &mut |own| {
            shown.extend(own.node.map(|node| (node, own.area)));
        });
        shown.sort_by_key(|(node, _)| *node);
        // Text of an element can be in several lines.
        let same = |a: &(NodeId, Rect), b: &(NodeId, Rect)| a.0 == b.0;
        // The slice before only counts if it is of the same layout.
        let last = self.last.filter(|_| {
            let known = self.flowed.as_ref();
            known.is_some_and(|known| Arc::ptr_eq(known, &placed.flowed))
        });
        let dom = &numbered.document.dom;
        for group in shown.chunk_by(same) {
            let Some(&(node, first)) = group.first() else {
                continue;
            };
            let area = group.iter().fold(first, |all, (_, area)| union(all, *area));
            let end = dom.following_outside(node, NodeId::DOCUMENT);
            let marks = column.marks.within(node, end);
            let reaches = |slice: &Slice, mark: &Mark| slice.reaches(mark.unit.0, mark.unit.1);
            let was_shown = last.is_some_and(|last| marks.iter().any(|mark| reaches(&last, mark)));
            let is_rest = placed.flowed.from.as_ref().is_some_and(|resume| {
                let first = dom.descendants(node).find(|&inner| {
                    dom.own_text(inner)
                        .is_some_and(|text| !text.trim().is_empty())
                });
                if let Some(cell_resume) = resume.cells.get(&node) {
                    return match cell_resume {
                        CellResume::Done => true,
                        CellResume::At { target, cut_top } => {
                            *cut_top || first.is_some_and(|first| (first, 0) < *target)
                        }
                    };
                }
                let target = std::iter::successors(dom.parent(node), |&parent| dom.parent(parent))
                    .find_map(|ancestor| match resume.cells.get(&ancestor) {
                        Some(CellResume::At { target, .. }) => Some(*target),
                        _ => None,
                    })
                    .unwrap_or(resume.main);
                node < target.0 && first.is_some_and(|first| (first, 0) < target)
            });
            let Some(&id) = numbered.ids.get(node.index()) else {
                continue;
            };
            visit(ElementPosition {
                node: id,
                area: on_page(area, column.mode, &placed.placement),
                starts: !was_shown && !is_rest,
                ends: marks.iter().all(|mark| reaches(slice, mark)),
            });
        }
    }

    /// Places and draws the rest of the story, area by area.
    ///
    /// `next_area` gets the number of the area, from 0 on, and returns the area, or `None` to
    /// stop. `draw` is called when the area is filled; it can call [`draw`](Self::draw) and
    /// [`for_each_element`](Self::for_each_element). Returns the number of areas used. Unless
    /// `next_area` stopped earlier, [`is_finished`](Self::is_finished) is then `true`.
    ///
    /// # Errors
    ///
    /// Fails with the errors of `draw`, if an area is invalid, or if many areas in a row are too
    /// small for the content.
    ///
    /// # Examples
    ///
    /// ```
    /// use rupdf_core::{Matrix, Rect};
    /// use rupdf_display::Device;
    /// use rupdf_reflow::html::{Story, StoryError};
    ///
    /// /// Fills two columns on each page.
    /// fn write(story: &mut Story, pages: &mut dyn Device) -> Result<usize, StoryError> {
    ///     let column = |index: usize| {
    ///         let left = if index % 2 == 0 { 36.0 } else { 306.0 };
    ///         Some(Rect::new(left, 36.0, left + 252.0, 756.0))
    ///     };
    ///     story.write(column, |_, story| story.draw(pages, Matrix::IDENTITY))
    /// }
    /// ```
    pub fn write<E: From<StoryError>>(
        &mut self,
        mut next_area: impl FnMut(usize) -> Option<Rect>,
        mut draw: impl FnMut(usize, &Self) -> Result<(), E>,
    ) -> Result<usize, E> {
        let mut index = 0;
        let mut empty = 0;
        while !self.is_finished {
            let Some(area) = next_area(index) else {
                break;
            };
            self.place(area)?;
            let has_content = self.placed.as_ref().is_some_and(|own| own.slice.is_some());
            empty = if has_content { 0 } else { empty + 1 };
            if empty > MAX_EMPTY {
                return Err(StoryError::NoProgress.into());
            }
            draw(index, self)?;
            self.advance();
            index += 1;
        }
        Ok(index)
    }

    /// Takes the warnings about missing files and damaged content.
    #[must_use]
    pub fn take_warnings(&self) -> Vec<String> {
        self.resources.diagnostics.take()
    }
}

/// Records per-cell progress for table rows that started at or above the end of `last`.
fn collect_table_resumes(
    fragment: &Fragment,
    y: f32,
    last: &Slice,
    dom: &Dom,
    marks: &Marks,
    cells: &mut HashMap<NodeId, CellResume>,
) {
    match &fragment.kind {
        FragmentKind::Table(parts) => {
            let header_end = parts.header.unwrap_or(0.0);
            for child in &fragment.children {
                if parts.header.is_some() && child.y + child.fragment.height <= header_end + SLACK {
                    continue;
                }
                let cell_top = y + child.y;
                collect_table_resumes(&child.fragment, cell_top, last, dom, marks, cells);
                let started = cell_top < last.main.bottom - SLACK
                    || child
                        .fragment
                        .node
                        .is_some_and(|node| cells.contains_key(&node));
                if !started {
                    continue;
                }
                let Some(cell_node) = child.fragment.node else {
                    continue;
                };
                let end = dom.following_outside(cell_node, NodeId::DOCUMENT);
                let next_mark = marks
                    .within(cell_node, end)
                    .iter()
                    .find(|mark| !last.reaches(mark.unit.0, mark.unit.1));
                let state = match next_mark {
                    Some(mark) => {
                        let cut_top = cell_top < last.main.bottom - SLACK
                            || matches!(
                                cells.get(&cell_node),
                                Some(CellResume::At { cut_top: true, .. })
                            );
                        CellResume::At {
                            target: (mark.node, mark.offset),
                            cut_top,
                        }
                    }
                    None => CellResume::Done,
                };
                cells.insert(cell_node, state);
            }
        }
        FragmentKind::Flow | FragmentKind::Items => {
            for child in &fragment.children {
                if !matches!(child.fragment.kind, FragmentKind::Line(_)) {
                    collect_table_resumes(&child.fragment, y + child.y, last, dom, marks, cells);
                }
            }
        }
        _ => {}
    }
}

/// Like [`Rect::union`], but keeps areas without a width.
fn union(a: Rect, b: Rect) -> Rect {
    Rect::new(
        a.x0.min(b.x0),
        a.y0.min(b.y0),
        a.x1.max(b.x1),
        a.y1.max(b.y1),
    )
}

/// Turns a part of a slice into an area on the page.
fn on_page(part: Rect, mode: WritingMode, placement: &Placement) -> Rect {
    let Placement { area, scale, .. } = *placement;
    let corner = |along: f32, across: f32| match mode {
        WritingMode::Horizontal => Point::new(area.x0 + along * scale, area.y0 + across * scale),
        WritingMode::VerticalRl => Point::new(area.x1 - across * scale, area.y0 + along * scale),
        WritingMode::VerticalLr => Point::new(area.x0 + across * scale, area.y0 + along * scale),
    };
    let (a, b) = (corner(part.x0, part.y0), corner(part.x1, part.y1));
    Rect::new(a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{options, text_of};
    use super::*;

    /// Collects the events of each drawing.
    struct Recorder(rupdf_display::DisplayListBuilder);

    impl Device for Recorder {
        fn event(&mut self, event: &rupdf_display::Event) -> Result<(), DeviceError> {
            self.0.push(event.clone());
            Ok(())
        }
    }

    fn story(html: &str) -> Story {
        Story::new(HtmlSource::new(html, ""), &options(100.0, 100.0))
    }

    fn drawn(story: &Story) -> Vec<(String, i32, i32)> {
        let mut recorder = Recorder(DisplayList::builder(Rect::INFINITE));
        story
            .draw(&mut recorder, Matrix::IDENTITY)
            .expect("the device accepts everything");
        text_of(&recorder.0.finish())
    }

    fn at(text: &str, x: i32, y: i32) -> (String, i32, i32) {
        (text.to_owned(), x, y)
    }

    #[test]
    fn content_goes_on_in_areas_of_other_widths() {
        let mut story = story("<div>aaaa bbbb cccc dddd</div>");
        let placement = story
            .place(Rect::new(10.0, 20.0, 40.0, 40.0))
            .expect("a good area");
        assert!(placement.more);
        assert_eq!(placement.filled, Rect::new(10.0, 20.0, 30.0, 40.0));
        assert_eq!(drawn(&story), [at("aaaa", 10, 28), at("bbbb", 10, 38)]);
        story.advance();
        let placement = story
            .place(Rect::new(0.0, 0.0, 100.0, 20.0))
            .expect("a good area");
        assert!(!placement.more);
        assert_eq!(drawn(&story), [at("cccc dddd", 0, 8)]);
        story.advance();
        assert!(story.is_finished());
    }

    #[test]
    fn edits_are_laid_out() {
        let mut story = story("");
        let dom = story.dom_mut();
        let body = dom.body();
        for text in ["a", "b"] {
            let block = dom.create_element("div");
            dom.append_text(block, text).expect("an element");
            dom.append(body, block).expect("the body exists");
        }
        story
            .place(Rect::new(0.0, 0.0, 100.0, 100.0))
            .expect("a good area");
        assert_eq!(drawn(&story), [at("a", 0, 8), at("b", 0, 18)]);
    }

    #[test]
    fn content_is_fitted() {
        let area = Rect::new(0.0, 0.0, 50.0, 10.0);
        let mut story = story("<div>aaaa bbbb cccc dddd</div>");
        let height = Fit::Height { most: 500.0 };
        let placement = story.place_fitted(area, height).expect("a good area");
        assert_eq!((placement.area.y1, placement.more), (20.0, false));
        let width = Fit::Width {
            least: 20.0,
            most: 500.0,
        };
        let placement = story.place_fitted(area, width).expect("a good area");
        assert!((placement.area.x1 - 95.0).abs() < 0.1, "{placement:?}");
        let scale = Fit::Scale {
            least: 0.1,
            most: 1.0,
        };
        let placement = story.place_fitted(area, scale).expect("a good area");
        assert!(!placement.more);
        // All four words then fit into one line.
        assert!(
            (placement.scale - 50.0 / 95.0).abs() < 0.01,
            "{placement:?}"
        );
    }

    #[test]
    fn elements_are_reported_with_their_ends() {
        let mut story = story("<div id=x>aaaa bbbb</div>");
        let node = story.dom().find(story.dom().root(), "div", None);
        let node = node.expect("it was parsed");
        let mut found = Vec::new();
        let used = story
            .write(
                |index| (index < 5).then(|| Rect::new(0.0, 0.0, 30.0, 10.0)),
                |_, story| {
                    story.for_each_element(|own| {
                        if own.node == node {
                            found.push((own.starts, own.ends, own.area));
                        }
                    });
                    Ok::<(), StoryError>(())
                },
            )
            .expect("good areas");
        let area = Rect::new(0.0, 0.0, 30.0, 10.0);
        assert_eq!(used, 2);
        assert_eq!(found, [(true, false, area), (false, true, area)]);
    }

    #[test]
    fn small_areas_do_not_loop_forever() {
        let mut story = story("<div>a</div>");
        let result = story.write(
            |_| Some(Rect::new(0.0, 0.0, 30.0, 1.0)),
            |_, _| Ok::<(), StoryError>(()),
        );
        assert!(matches!(result, Err(StoryError::NoProgress)));
        assert!(matches!(
            story.place(Rect::new(0.0, 0.0, 0.0, 0.0)),
            Err(StoryError::InvalidArea)
        ));
    }

    #[test]
    fn table_row_splits_across_varying_widths_without_loss_or_duplication() {
        let html = "<table><tr>\
            <td>c1w1 c1w2 c1w3 c1w4 c1w5 c1w6</td>\
            <td>c2w1</td>\
            <td>c3w1 c3w2 c3w3 c3w4 c3w5 c3w6 c3w7 c3w8</td>\
            </tr></table>";
        let mut story = story(html);
        let areas = [
            Rect::new(0.0, 0.0, 90.0, 22.0),
            Rect::new(0.0, 0.0, 150.0, 22.0),
            Rect::new(0.0, 0.0, 240.0, 120.0),
            Rect::new(0.0, 0.0, 260.0, 120.0),
        ];
        let mut words = Vec::new();
        for area in areas {
            if story.is_finished() {
                break;
            }
            story.place(area).expect("valid area");
            for (span, _, _) in drawn(&story) {
                for word in span.split_whitespace() {
                    words.push(word.to_owned());
                }
            }
            story.advance();
        }
        assert!(story.is_finished(), "story should finish: {words:?}");
        let expected = [
            "c1w1", "c1w2", "c1w3", "c1w4", "c1w5", "c1w6", "c2w1", "c3w1", "c3w2", "c3w3", "c3w4",
            "c3w5", "c3w6", "c3w7", "c3w8",
        ];
        for token in expected {
            let count = words.iter().filter(|word| word.as_str() == token).count();
            assert_eq!(
                count, 1,
                "token {token} appeared {count} times in {words:?}"
            );
        }
        assert_eq!(
            words.len(),
            expected.len(),
            "unexpected tokens in {words:?}"
        );
    }
}
