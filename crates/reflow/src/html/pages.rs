//! Cutting an endless strip into pages or columns.
//!
//! The strip consists of units that should not be cut, such as lines and images, and has places
//! where a page may end. A page shows the units that end between the cut before it and its own.
//! What a cut would go through, because it stands beside the place that was chosen, moves to the
//! next page as a whole. Only units that are taller than a page are cut.

use super::css::{Break, Float, Overflow};
use super::layout::{Fragment, FragmentKind, Gap, SLACK, avoids_breaks};

use std::sync::Arc;

/// How bad it is to end a page at a place.
type Penalty = u8;

/// Between lines that should stay together so that no line is left alone.
const LONELY: Penalty = 1;

/// Where the style asks for no break.
const AVOIDED: Penalty = 2;

/// Inside a low table row, or beside other content.
const BESIDE: Penalty = 3;

/// Space between main page content and the footnote separator rule, in points.
const FOOTNOTE_GAP_ABOVE: f32 = 6.0;

/// Thickness of the thin footnote separator rule, in points.
pub(super) const FOOTNOTE_RULE_HEIGHT: f32 = 0.5;

/// Space between the footnote separator rule and the first footnote, in points.
pub(super) const FOOTNOTE_GAP_BELOW: f32 = 4.0;

/// Vertical gap between consecutive footnotes on the same page, in points.
pub(super) const FOOTNOTE_ITEM_GAP: f32 = 2.0;

/// A footnote anchored to the strip position of its citation.
#[derive(Debug, Clone, Copy)]
pub(super) struct FootnoteEntry {
    /// Index into `Strip::footnotes`.
    pub(super) index: usize,
    /// Bottom edge of the citing line or unit in strip coordinates.
    pub(super) cite_bottom: f32,
    /// Earliest citing DOM node index (preserves logical citation order on the same line).
    pub(super) cite_order: usize,
    /// Rendered block height of the footnote fragment.
    pub(super) height: f32,
}

/// Something that belongs on one page.
#[derive(Debug, Clone, Copy)]
struct Unit {
    top: f32,
    bottom: f32,
}

/// A place where a page may end.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    /// Bottom of what is above it.
    end: f32,
    penalty: Penalty,
    /// The side of the next page and where it starts, if the page has to end here.
    forced: Option<(Break, f32)>,
}

/// Rows that are repeated at the top of each page on which a table goes on.
#[derive(Debug, Clone, Copy)]
struct Header {
    top: f32,
    bottom: f32,
    /// Bottom of the table.
    end: f32,
}

/// The place in a strip where the next page starts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Cursor {
    start: f32,
    /// Units that end above this were shown before.
    shown: f32,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            start: 0.0,
            shown: f32::NEG_INFINITY,
        }
    }
}

/// A part of a strip and where it goes on the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Window {
    pub(super) top: f32,
    pub(super) bottom: f32,
    /// Where `top` is on the page.
    pub(super) offset: f32,
    pub(super) shown: f32,
    /// Units taller than this are cut.
    room: f32,
}

impl Window {
    /// Returns a window that shows everything.
    pub(super) const fn whole() -> Self {
        Self {
            top: f32::NEG_INFINITY,
            bottom: f32::INFINITY,
            offset: 0.0,
            shown: f32::NEG_INFINITY,
            room: f32::INFINITY,
        }
    }

    /// Whether a unit is shown, at least in part.
    pub(super) fn shows(&self, top: f32, bottom: f32) -> bool {
        if self.cuts(top, bottom) {
            top < self.bottom && bottom > self.top && bottom > self.shown + SLACK
        } else {
            bottom > self.shown + SLACK && bottom <= self.bottom + SLACK
        }
    }

    /// Whether a unit is too tall to be shown whole.
    pub(super) fn cuts(&self, top: f32, bottom: f32) -> bool {
        bottom - top > self.room + SLACK
    }

    /// Whether a box reaches out of the window.
    pub(super) fn is_cut(&self, top: f32, bottom: f32) -> bool {
        top < self.top - SLACK || bottom > self.bottom + SLACK
    }

    /// Returns the window for a strip whose start is at the given place instead of 0.
    pub(super) fn moved(&self, by: f32) -> Self {
        Self {
            top: self.top + by,
            bottom: self.bottom + by,
            shown: self.shown + by,
            ..*self
        }
    }

    /// Whether any of a box between these edges is in the window.
    pub(super) fn touches(&self, top: f32, bottom: f32) -> bool {
        top < self.bottom - SLACK && bottom > self.top + SLACK
    }
}

/// What one page or column shows of a strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Slice {
    pub(super) main: Window,
    /// Header of a table that started on an earlier page.
    pub(super) header: Option<Window>,
    /// Whether a unit goes on in the next slice.
    pub(super) cuts_content: bool,
    /// The side on which the next page has to be.
    pub(super) next_side: Option<Break>,
}

impl Slice {
    pub(super) fn height(&self) -> f32 {
        self.main.offset + (self.main.bottom - self.main.top).max(0.0)
    }

    /// Whether something at this place is shown here or before. Places without a height belong to
    /// the page that starts there.
    pub(super) fn reaches(&self, top: f32, bottom: f32) -> bool {
        if bottom - top <= SLACK {
            return self.main.bottom > top + SLACK;
        }
        self.main.bottom + SLACK >= bottom || self.main.cuts(top, bottom) && self.main.bottom > top
    }

    /// Returns where a position in the strip is on this page.
    pub(super) fn place(&self, y: f32) -> f32 {
        self.main.offset + (y - self.main.top).max(0.0)
    }
}

/// Finds the pages of a strip.
#[derive(Debug, Default)]
pub(super) struct Slicer {
    /// By their bottom.
    units: Vec<Unit>,
    /// For each unit the least top of it and all after it.
    tops: Vec<f32>,
    /// By their end.
    candidates: Vec<Candidate>,
    headers: Vec<Header>,
    /// Names of the pages from each height on.
    names: Vec<(f32, Arc<str>)>,
    /// Cited footnotes sorted by `cite_bottom`.
    footnotes: Vec<FootnoteEntry>,
}

/// What is known about the boxes around a fragment.
#[derive(Clone, Copy)]
struct Around {
    penalty: Penalty,
    /// Content below this is not shown.
    clip: f32,
    /// Whether other content is beside it.
    is_beside: bool,
    /// Usual height of a page.
    limit: f32,
    in_table: bool,
}

impl Slicer {
    /// Collects the units of a strip. `limit` is the usual height of a page.
    pub(super) fn new(strip: &Fragment, limit: f32) -> Self {
        let mut slicer = Self::default();
        slicer.collect(
            strip,
            0.0,
            Around {
                penalty: 0,
                clip: f32::INFINITY,
                is_beside: false,
                limit,
                in_table: false,
            },
        );
        slicer.units.sort_by(|a, b| a.bottom.total_cmp(&b.bottom));
        slicer.candidates.sort_by(|a, b| a.end.total_cmp(&b.end));
        slicer.headers.sort_by(|a, b| a.top.total_cmp(&b.top));
        slicer.names.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut least = f32::INFINITY;
        slicer.tops = slicer
            .units
            .iter()
            .rev()
            .map(|unit| {
                least = least.min(unit.top);
                least
            })
            .collect();
        slicer.tops.reverse();
        slicer
    }

    /// Attaches cited footnotes so page breaking reserves bottom-of-page height on citing pages.
    pub(super) fn with_footnotes(mut self, mut footnotes: Vec<FootnoteEntry>) -> Self {
        footnotes.sort_by(|a, b| {
            a.cite_bottom
                .total_cmp(&b.cite_bottom)
                .then_with(|| a.cite_order.cmp(&b.cite_order))
                .then_with(|| a.index.cmp(&b.index))
        });
        self.footnotes = footnotes;
        self
    }

    /// Total vertical space reserved at the bottom of a slice spanning `(shown, cut]`.
    pub(super) fn footnote_height(&self, shown: f32, cut: f32) -> f32 {
        if self.footnotes.is_empty() || cut <= shown + SLACK {
            return 0.0;
        }
        let start = self
            .footnotes
            .partition_point(|entry| entry.cite_bottom <= shown + SLACK);
        let end = self
            .footnotes
            .partition_point(|entry| entry.cite_bottom <= cut + SLACK);
        let active = self.footnotes.get(start..end).unwrap_or_default();
        if active.is_empty() {
            return 0.0;
        }
        let sum: f32 = active.iter().map(|entry| entry.height.max(0.0)).sum();
        let gaps = (active.len().saturating_sub(1) as f32) * FOOTNOTE_ITEM_GAP;
        FOOTNOTE_GAP_ABOVE + FOOTNOTE_RULE_HEIGHT + FOOTNOTE_GAP_BELOW + sum + gaps
    }

    /// Returns the footnote indices cited within `slice`, in citation order.
    pub(super) fn footnotes_in(&self, slice: &Slice) -> Vec<usize> {
        if self.footnotes.is_empty() {
            return Vec::new();
        }
        let (shown, cut) = (slice.main.shown, slice.main.bottom);
        if cut <= shown + SLACK {
            return Vec::new();
        }
        let start = self
            .footnotes
            .partition_point(|entry| entry.cite_bottom <= shown + SLACK);
        let end = self
            .footnotes
            .partition_point(|entry| entry.cite_bottom <= cut + SLACK);
        self.footnotes
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .map(|entry| entry.index)
            .collect()
    }

    /// Returns the name of the page that starts at a place.
    pub(super) fn name(&self, cursor: Cursor) -> &str {
        let after = self
            .names
            .partition_point(|(from, _)| *from <= cursor.start + SLACK);
        after
            .checked_sub(1)
            .and_then(|index| self.names.get(index))
            .map_or("", |(_, name)| &**name)
    }

    fn unit(&mut self, top: f32, bottom: f32, around: Around) {
        let bottom = bottom.min(around.clip);
        if bottom > top + SLACK && top.is_finite() && bottom.is_finite() {
            self.units.push(Unit { top, bottom });
        }
    }

    /// Collects what is in a fragment. The depth is that of the boxes, which has a limit.
    fn collect(&mut self, fragment: &Fragment, top: f32, around: Around) {
        let bottom = top + fragment.height;
        let mut inner = around;
        if avoids_breaks(&fragment.style) && fragment.height <= around.limit {
            inner.penalty = inner.penalty.max(AVOIDED);
        }
        if fragment.style.overflow == Overflow::Hidden {
            inner.clip = inner.clip.min(bottom);
        }
        match &fragment.kind {
            FragmentKind::Line(_) => {
                let is_tall = fragment.height > around.limit && !fragment.children.is_empty();
                if !is_tall {
                    return self.unit(top, bottom, around);
                }
                // A line with a box taller than a page is cut where the box can be.
                return self.beside(fragment, top, inner);
            }
            FragmentKind::Replaced { .. }
            | FragmentKind::Math(_)
            | FragmentKind::Columns(_)
            | FragmentKind::Turned(_) => return self.unit(top, bottom, around),
            FragmentKind::Flow | FragmentKind::Items | FragmentKind::Table(_) => {}
        }
        let edges = fragment.border.plus(&fragment.padding);
        self.unit(top, top + edges.top, around);
        let end = match &fragment.kind {
            FragmentKind::Items => {
                self.beside(fragment, top, inner);
                None
            }
            FragmentKind::Table(parts) => {
                for row in parts.rows.iter().filter(|row| row.gap != Gap::None) {
                    let penalty = match row.gap {
                        Gap::Avoid => inner.penalty.max(AVOIDED),
                        _ => inner.penalty,
                    };
                    let forced = match row.gap {
                        Gap::Forced { side, next } => Some((side, top + next)),
                        _ => None,
                    };
                    self.candidates.push(Candidate {
                        end: top + row.top,
                        penalty,
                        forced,
                    });
                }
                let first = parts.rows.first().map_or(0.0, |row| row.top);
                if let Some(header) = parts.header
                    && !around.in_table
                    && header - first < around.limit / 3.0
                {
                    self.headers.push(Header {
                        top: top + first,
                        bottom: top + header,
                        end: bottom,
                    });
                }
                inner.in_table = true;
                self.beside(fragment, top, inner);
                None
            }
            _ => self.flow(fragment, top, inner),
        };
        let low = match end {
            // What is left below the content, such as in a box with a height of its own.
            Some(end) if !around.is_beside => (top + end).min(bottom - edges.bottom),
            None if fragment.children.is_empty() && !around.is_beside => top + edges.top,
            _ => bottom - edges.bottom,
        };
        self.blank(low, bottom, around);
    }

    /// Adds empty space, which may be cut if there is much of it.
    fn blank(&mut self, top: f32, bottom: f32, around: Around) {
        let height = bottom.min(around.clip) - top;
        if height < around.limit / 4.0 || !height.is_finite() {
            return self.unit(top, bottom, around);
        }
        let step = (around.limit / 40.0).max(height / 1000.0);
        let mut from = top;
        while from + step * 1.5 < top + height {
            self.unit(from, from + step, around);
            from += step;
            self.candidates.push(Candidate {
                end: from,
                penalty: around.penalty,
                forced: None,
            });
        }
        self.unit(from, bottom, around);
    }

    /// Collects boxes below each other. Returns the bottom of the last one.
    fn flow(&mut self, fragment: &Fragment, top: f32, around: Around) -> Option<f32> {
        let style = &fragment.style;
        let is_line =
            |child: &&super::layout::Placed| matches!(child.fragment.kind, FragmentKind::Line(_));
        let lines = fragment.children.iter().filter(is_line).count();
        let (orphans, widows) = (style.orphans as usize, style.widows as usize);
        let mut before = 0;
        let mut end: Option<f32> = None;
        for child in &fragment.children {
            let own = &child.fragment.style;
            let is_in_flow = own.float == Float::None && !own.position.is_out_of_flow();
            let child_top = top + child.y;
            let mut inner = around;
            if is_in_flow || is_line(&child) {
                let penalty = match child.gap {
                    Gap::None => None,
                    Gap::Allowed | Gap::Forced { .. } => Some(around.penalty),
                    Gap::Avoid => Some(around.penalty.max(AVOIDED)),
                };
                let is_lonely =
                    is_line(&child) && before > 0 && (before < orphans || lines - before < widows);
                if let (Some(penalty), Some(end)) = (penalty, end) {
                    let forced = match child.gap {
                        Gap::Forced { side, next } => Some((side, top + next)),
                        _ => None,
                    };
                    self.candidates.push(Candidate {
                        end: top + end,
                        penalty: if is_lonely {
                            penalty.max(LONELY)
                        } else {
                            penalty
                        },
                        forced,
                    });
                }
                before += usize::from(is_line(&child));
                end = Some(child.y + child.fragment.height);
                let is_new = self.names.last().map_or("", |(_, name)| &**name) != &*own.page;
                if is_new && !around.is_beside {
                    let from = match child.gap {
                        Gap::Forced { next, .. } => top + next,
                        _ => child_top,
                    };
                    // The first page has the name of what it starts with.
                    let from = if self.names.is_empty() && self.units.is_empty() {
                        0.0
                    } else {
                        from
                    };
                    self.names.push((from, Arc::clone(&own.page)));
                }
            } else {
                inner.is_beside = true;
            }
            self.collect(&child.fragment, child_top, inner);
        }
        end
    }

    /// Collects boxes that stand beside each other.
    fn beside(&mut self, fragment: &Fragment, top: f32, around: Around) {
        let mut spans: Vec<(f32, f32)> = Vec::with_capacity(fragment.children.len());
        for child in &fragment.children {
            let own_top = top + child.y;
            spans.push((own_top, own_top + child.fragment.height));
            let mut inner = Around {
                is_beside: true,
                ..around
            };
            if child.fragment.height < around.limit / 4.0 {
                inner.penalty = inner.penalty.max(BESIDE);
            }
            if let FragmentKind::Table(parts) = &fragment.kind
                && child.fragment.height <= around.limit
            {
                let after = parts.rows.partition_point(|row| row.top <= child.y + SLACK);
                let row = after.checked_sub(1).and_then(|index| parts.rows.get(index));
                if row.is_some_and(|row| row.avoids_breaks) {
                    inner.penalty = inner.penalty.max(AVOIDED);
                }
            }
            self.collect(&child.fragment, own_top, inner);
        }
        if matches!(fragment.kind, FragmentKind::Items) {
            // A page may end wherever nothing stands beside the gap.
            spans.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut end = f32::NEG_INFINITY;
            for (from, to) in spans {
                if from + SLACK >= end && end.is_finite() {
                    self.candidates.push(Candidate {
                        end,
                        penalty: around.penalty,
                        forced: None,
                    });
                }
                end = end.max(to);
            }
        }
    }

    /// Returns the part of the strip that a page of this height shows from a place on, and where
    /// the next page starts, if there is more.
    pub(super) fn slice(&self, mut from: Cursor, height: f32) -> (Slice, Option<Cursor>) {
        let header = self
            .headers
            .iter()
            .take_while(|header| header.bottom <= from.start + SLACK)
            .filter(|header| header.end > from.start + SLACK)
            .find(|header| header.bottom - header.top < height / 2.0)
            .copied();
        let offset = header.map_or(0.0, |header| header.bottom - header.top);
        let room = height - offset;
        if from.start + room <= from.shown + SLACK {
            // A repeated header takes the space that a unit needs, so the unit is cut.
            from.start = from.shown;
        }
        let limit = from.start + room;
        let least = from.start.max(from.shown) + SLACK;
        let content_end = self.units.last().map_or(from.start, |unit| unit.bottom);
        let total_at_end = content_end + self.footnote_height(from.shown, content_end);

        // Look for the best place among those that fit (including any footnotes cited up to that
        // candidate), up to the first that is forced.
        let first = self
            .candidates
            .partition_point(|candidate| candidate.end <= least);
        let mut best: Option<Candidate> = None;
        let mut first_after_least: Option<Candidate> = None;
        for candidate in self.candidates.get(first..).unwrap_or_default() {
            if first_after_least.is_none() {
                first_after_least = Some(*candidate);
            }
            let needed = candidate.end + self.footnote_height(from.shown, candidate.end);
            if needed > limit + SLACK {
                break;
            }
            if candidate.forced.is_some() {
                best = Some(*candidate);
                break;
            }
            if total_at_end > limit + SLACK
                && best.is_none_or(|best| candidate.penalty <= best.penalty)
            {
                best = Some(*candidate);
            }
        }
        let forced = best.and_then(|best| best.forced);
        let is_last = forced.is_none() && total_at_end <= limit + SLACK;
        let cut = if is_last {
            content_end.max(from.start)
        } else if let Some(best) = best {
            best.end
        } else if self.footnote_height(from.shown, limit) > 0.0 {
            first_after_least.map_or(limit, |candidate| candidate.end.min(limit))
        } else {
            limit
        };
        let rest = self
            .units
            .partition_point(|unit| unit.bottom <= cut + SLACK);
        let next = if is_last || rest >= self.units.len() {
            None
        } else {
            let start = match forced {
                Some((_, next)) => next,
                None => self.next_start(rest, cut, room),
            };
            Some(Cursor {
                start: start.max(from.start),
                shown: cut,
            })
        };
        let tall = self
            .units
            .partition_point(|unit| unit.bottom <= cut + room + SLACK);
        let cuts_content = next.is_some()
            && (self.tops.get(tall).is_some_and(|top| *top < cut - SLACK)
                || self
                    .units
                    .get(rest..tall)
                    .unwrap_or_default()
                    .iter()
                    .any(|unit| unit.top < cut - SLACK && unit.bottom - unit.top > room + SLACK));
        let slice = Slice {
            main: Window {
                top: from.start,
                bottom: cut,
                offset,
                shown: from.shown,
                room,
            },
            header: header.map(|header| Window {
                top: header.top,
                bottom: header.bottom,
                offset: 0.0,
                shown: header.top,
                room: f32::INFINITY,
            }),
            cuts_content,
            next_side: forced.map(|(side, _)| side),
        };
        (slice, next)
    }

    /// Returns the top of the first unit that is still to be shown after a cut, or the cut itself
    /// if it goes through something tall. `rest` is the index of the first unit below the cut.
    fn next_start(&self, rest: usize, cut: f32, room: f32) -> f32 {
        let least = self.tops.get(rest).copied().unwrap_or(cut);
        if least >= cut {
            return least;
        }
        self.units
            .get(rest..)
            .unwrap_or_default()
            .iter()
            .take_while(|unit| unit.bottom <= cut + room + SLACK)
            .filter(|unit| unit.top < cut && unit.bottom - unit.top <= room + SLACK)
            .map(|unit| unit.top)
            .fold(cut, f32::min)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slicer(units: &[(f32, f32)], candidates: &[(f32, Penalty)]) -> Slicer {
        let mut slicer = Slicer {
            units: units
                .iter()
                .map(|&(top, bottom)| Unit { top, bottom })
                .collect(),
            candidates: candidates
                .iter()
                .map(|&(end, penalty)| Candidate {
                    end,
                    penalty,
                    forced: None,
                })
                .collect(),
            ..Slicer::default()
        };
        slicer.tops = (0..units.len())
            .map(|index| {
                units[index..]
                    .iter()
                    .map(|unit| unit.0)
                    .fold(f32::INFINITY, f32::min)
            })
            .collect();
        slicer
    }

    fn cuts(slicer: &Slicer, height: f32) -> Vec<(f32, f32)> {
        let mut cursor = Some(Cursor::default());
        let mut cuts = Vec::new();
        while let Some(from) = cursor {
            let (slice, next) = slicer.slice(from, height);
            cuts.push((slice.main.top, slice.main.bottom));
            cursor = next;
            assert!(cuts.len() < 100, "no end after {cuts:?}");
        }
        cuts
    }

    #[test]
    fn pages_end_between_units() {
        let units = [(0.0, 10.0), (10.0, 20.0), (25.0, 35.0), (35.0, 45.0)];
        let slicer = slicer(&units, &[(10.0, 0), (20.0, 0), (35.0, 1)]);
        // The space above the third unit is left out.
        assert_eq!(cuts(&slicer, 30.0), [(0.0, 20.0), (25.0, 45.0)]);
        // A worse place is only taken if there is no better one.
        assert_eq!(cuts(&slicer, 36.0), [(0.0, 20.0), (25.0, 45.0)]);
        assert_eq!(cuts(&slicer, f32::INFINITY), [(0.0, 45.0)]);
    }

    #[test]
    fn units_beside_a_cut_move_to_the_next_page() {
        let slicer = slicer(&[(0.0, 10.0), (5.0, 15.0), (10.0, 20.0)], &[(10.0, 0)]);
        assert_eq!(cuts(&slicer, 15.0), [(0.0, 10.0), (5.0, 20.0)]);
        let (first, _) = slicer.slice(Cursor::default(), 15.0);
        assert!(first.main.shows(0.0, 10.0));
        assert!(!first.main.shows(5.0, 15.0));
    }

    #[test]
    fn tall_units_are_cut() {
        let slicer = slicer(&[(0.0, 25.0), (25.0, 30.0)], &[(25.0, 0)]);
        assert_eq!(
            cuts(&slicer, 10.0),
            [(0.0, 10.0), (10.0, 20.0), (20.0, 30.0)]
        );
        assert!(slicer.slice(Cursor::default(), 10.0).0.cuts_content);
    }

    #[test]
    fn footnotes_reserve_bottom_space_and_move_late_citations() {
        // Ten 10pt lines (0..100). Line 2 (10..20) cites a 15pt footnote -> total overhead =
        // 6.0 + 0.5 + 4.0 + 15.0 = 25.5pt, so Page 0 at height 100pt can fit 70pt of main lines
        // (70 + 25.5 = 95.5 <= 100) rather than 100pt.
        let units: Vec<(f32, f32)> = (0..10)
            .map(|i| (i as f32 * 10.0, (i + 1) as f32 * 10.0))
            .collect();
        let candidates: Vec<(f32, Penalty)> = (1..10).map(|i| (i as f32 * 10.0, 0)).collect();
        let early = slicer(&units, &candidates).with_footnotes(vec![FootnoteEntry {
            index: 0,
            cite_bottom: 20.0,
            cite_order: 0,
            height: 15.0,
        }]);
        assert_eq!(cuts(&early, 100.0), [(0.0, 70.0), (70.0, 100.0)]);
        let (first_slice, second_cursor) = early.slice(Cursor::default(), 100.0);
        assert_eq!(early.footnotes_in(&first_slice), vec![0]);
        let (second_slice, _) = early.slice(second_cursor.expect("second page"), 100.0);
        assert!(early.footnotes_in(&second_slice).is_empty());

        // Line 9 (80..90) cites a 15pt footnote (90 + 25.5 = 115.5 > 100): Page 0 breaks at 80
        // (no footnote on Page 0) and Page 1 carries 80..100 alongside the cited footnote.
        let late = slicer(&units, &candidates).with_footnotes(vec![FootnoteEntry {
            index: 0,
            cite_bottom: 90.0,
            cite_order: 0,
            height: 15.0,
        }]);
        assert_eq!(cuts(&late, 100.0), [(0.0, 80.0), (80.0, 100.0)]);
        let (p0, c1) = late.slice(Cursor::default(), 100.0);
        assert!(late.footnotes_in(&p0).is_empty());
        let (p1, _) = late.slice(c1.expect("second page"), 100.0);
        assert_eq!(late.footnotes_in(&p1), vec![0]);
    }
}
