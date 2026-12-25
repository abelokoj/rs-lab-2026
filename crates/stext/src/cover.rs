//! Parts of an axis that are covered by content, and the gaps between them.

/// A covered part of the axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Span {
    pub(crate) start: f32,
    pub(crate) end: f32,
    /// Number of lines of text in this part.
    pub(crate) lines: usize,
    /// Sum of the widths of those lines, in em.
    pub(crate) width: f32,
}

impl Span {
    pub(crate) fn new(start: f32, end: f32) -> Self {
        Self {
            start,
            end,
            lines: 1,
            width: 0.0,
        }
    }

    /// Returns the average width of the lines, in em.
    pub(crate) fn line_width(&self) -> f32 {
        self.width / self.lines.max(1) as f32
    }

    fn merged(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
            lines: self.lines + other.lines,
            width: self.width + other.width,
        }
    }
}

/// Covered parts in ascending order, at least a given gap apart.
#[derive(Debug, Clone, Default)]
pub(crate) struct Cover {
    spans: Vec<Span>,
}

impl Cover {
    pub(crate) fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// Covers `span`, joining it with every part closer than `min_gap`.
    pub(crate) fn add(&mut self, span: Span, min_gap: f32) {
        let first = self
            .spans
            .partition_point(|known| known.end + min_gap <= span.start);
        let last = self
            .spans
            .partition_point(|known| known.start < span.end + min_gap)
            .max(first);
        let joined = self
            .spans
            .drain(first..last)
            .fold(span, |all, known| all.merged(known));
        self.spans.insert(first, joined);
    }

    /// Returns what both cover together.
    pub(crate) fn union(&self, other: &Self, min_gap: f32) -> Self {
        let mut all = self.clone();
        for span in &other.spans {
            all.add(*span, min_gap);
        }
        all
    }

    /// Joins each part that fails `is_column` with its nearest neighbor.
    pub(crate) fn columns(&self, is_column: impl Fn(&Span) -> bool) -> Vec<Span> {
        let mut columns: Vec<Span> = Vec::with_capacity(self.spans.len());
        // Parts that failed, waiting for the column after them.
        let mut waiting: Option<Span> = None;
        for (index, span) in self.spans.iter().enumerate() {
            let next = self.spans.get(index + 1).map(|next| next.start - span.end);
            if !is_column(span) {
                let to_last = columns.last().map(|last| span.start - last.end);
                match (columns.last_mut(), to_last, next) {
                    (Some(last), Some(before), after)
                        if waiting.is_none() && after.is_none_or(|after| before <= after) =>
                    {
                        *last = last.merged(*span);
                    }
                    _ => waiting = Some(waiting.map_or(*span, |known| known.merged(*span))),
                }
                continue;
            }
            columns.push(waiting.take().map_or(*span, |known| known.merged(*span)));
        }
        if let Some(rest) = waiting {
            match columns.last_mut() {
                Some(last) => *last = last.merged(rest),
                None => columns.push(rest),
            }
        }
        columns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cover(parts: &[(f32, f32)]) -> Cover {
        let mut cover = Cover::default();
        for (start, end) in parts {
            let span = Span {
                width: end - start,
                ..Span::new(*start, *end)
            };
            cover.add(span, 2.0);
        }
        cover
    }

    fn ends(spans: &[Span]) -> Vec<(f32, f32)> {
        spans.iter().map(|span| (span.start, span.end)).collect()
    }

    #[test]
    fn close_parts_join() {
        let cover = cover(&[(20.0, 30.0), (0.0, 10.0), (11.0, 15.0), (40.0, 50.0)]);
        assert_eq!(
            ends(cover.spans()),
            [(0.0, 15.0), (20.0, 30.0), (40.0, 50.0)]
        );
        let joined = cover.union(&self::cover(&[(14.0, 41.0)]), 2.0);
        assert_eq!(ends(joined.spans()), [(0.0, 50.0)]);
    }

    #[test]
    fn narrow_parts_join_their_nearest_neighbor() {
        let cover = cover(&[(0.0, 2.0), (5.0, 50.0), (60.0, 62.0), (70.0, 99.0)]);
        let columns = cover.columns(|span| span.line_width() > 10.0);
        assert_eq!(ends(&columns), [(0.0, 50.0), (60.0, 99.0)]);
        let columns = cover.columns(|_| false);
        assert_eq!(ends(&columns), [(0.0, 99.0)]);
    }
}
