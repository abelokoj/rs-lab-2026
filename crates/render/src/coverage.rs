//! Sparse coverage masks: how much of each pixel a shape covers.

use rupdf_core::IntRect;

/// Equal neighbors that are stored as one value instead of one byte each.
const MIN_UNIFORM: usize = 8;

/// The coverage of a horizontal stretch of pixels, from 0 to 255.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Cover<'a> {
    Uniform(u8),
    Values(&'a [u8]),
}

impl<'a> Cover<'a> {
    pub(crate) const FULL: Self = Self::Uniform(255);

    pub(crate) fn at(&self, index: usize) -> u8 {
        match self {
            Self::Uniform(value) => *value,
            Self::Values(values) => values.get(index).copied().unwrap_or(0),
        }
    }

    pub(crate) fn slice(self, from: usize, to: usize) -> Self {
        match self {
            Self::Uniform(_) => self,
            Self::Values(values) => Self::Values(values.get(from..to).unwrap_or(&[])),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fill {
    Uniform(u8),
    /// Index of the first byte in `values`.
    Values(usize),
}

/// Neighboring pixels of one row, `x0..x1`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Span {
    pub(crate) x0: i32,
    pub(crate) x1: i32,
    fill: Fill,
}

/// The covered pixels of a shape, row by row. Pixels in no span have coverage 0.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Coverage {
    area: IntRect,
    /// For each row the index of its first span, plus the total at the end.
    rows: Vec<usize>,
    spans: Vec<Span>,
    values: Vec<u8>,
}

impl Coverage {
    /// Bounds of the covered pixels.
    pub(crate) const fn area(&self) -> IntRect {
        self.area
    }

    /// Rough memory use in bytes.
    pub(crate) fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.rows.len() * size_of::<usize>()
            + self.spans.len() * size_of::<Span>()
            + self.values.len()
    }

    pub(crate) fn row(&self, y: i32) -> &[Span] {
        if y < self.area.y0 || y >= self.area.y1 {
            return &[];
        }
        let index = y.abs_diff(self.area.y0) as usize;
        match (self.rows.get(index), self.rows.get(index + 1)) {
            (Some(&start), Some(&end)) => self.spans.get(start..end).unwrap_or(&[]),
            _ => &[],
        }
    }

    pub(crate) fn cover(&self, span: &Span) -> Cover<'_> {
        match span.fill {
            Fill::Uniform(value) => Cover::Uniform(value),
            Fill::Values(start) => {
                let len = span.x1.abs_diff(span.x0) as usize;
                Cover::Values(self.values.get(start..start + len).unwrap_or(&[]))
            }
        }
    }

    /// Calls `each` for every part of a span that lies in `x0..x1`.
    pub(crate) fn spans_within(
        &self,
        y: i32,
        (x0, x1): (i32, i32),
        mut each: impl FnMut(i32, i32, Cover<'_>),
    ) {
        for span in self.row(y) {
            let (from, to) = (span.x0.max(x0), span.x1.min(x1));
            if from < to {
                let cover = self.cover(span).slice(
                    from.abs_diff(span.x0) as usize,
                    to.abs_diff(span.x0) as usize,
                );
                each(from, to, cover);
            }
        }
    }

    /// Writes the coverage of the pixels from `x0` on.
    pub(crate) fn write_row(&self, y: i32, x0: i32, out: &mut [u8]) {
        out.fill(0);
        let end = x0.saturating_add(i32::try_from(out.len()).unwrap_or(i32::MAX));
        self.spans_within(y, (x0, end), |from, to, cover| {
            let part = &mut out[from.abs_diff(x0) as usize..to.abs_diff(x0) as usize];
            match cover {
                Cover::Uniform(value) => part.fill(value),
                Cover::Values(values) => part.copy_from_slice(values),
            }
        });
    }

    /// Multiplies the coverage of the pixels from `x0` on into `out`.
    pub(crate) fn multiply_row(&self, y: i32, x0: i32, out: &mut [u8]) {
        let end = x0.saturating_add(i32::try_from(out.len()).unwrap_or(i32::MAX));
        let mut done = 0;
        self.spans_within(y, (x0, end), |from, to, cover| {
            let (from, to) = (from.abs_diff(x0) as usize, to.abs_diff(x0) as usize);
            out[done..from].fill(0);
            match cover {
                Cover::Uniform(255) => {}
                Cover::Uniform(value) => {
                    for o in &mut out[from..to] {
                        *o = scale(*o, value);
                    }
                }
                Cover::Values(values) => {
                    for (o, value) in out[from..to].iter_mut().zip(values) {
                        *o = scale(*o, *value);
                    }
                }
            }
            done = to;
        });
        out[done..].fill(0);
    }

    /// The part inside both masks.
    pub(crate) fn intersect(&self, other: &Self) -> Self {
        self.combine(other, self.area.intersect(other.area), |a, row, y, x0| {
            a.multiply_row(y, x0, row);
        })
    }

    /// The part inside either mask.
    pub(crate) fn union(&self, other: &Self) -> Self {
        let mut second = Vec::new();
        self.combine(other, self.area.union(other.area), |other, row, y, x0| {
            second.resize(row.len(), 0);
            other.write_row(y, x0, &mut second);
            for (a, b) in row.iter_mut().zip(&second) {
                *a = 255 - scale(255 - *a, 255 - *b);
            }
        })
    }

    fn combine(
        &self,
        other: &Self,
        area: IntRect,
        mut merge: impl FnMut(&Self, &mut [u8], i32, i32),
    ) -> Self {
        let mut builder = CoverageBuilder::new(area.y0);
        let mut row = vec![0; area.width() as usize];
        for y in area.y0..area.y1 {
            self.write_row(y, area.x0, &mut row);
            merge(other, &mut row, y, area.x0);
            builder.dense(area.x0, &row);
            builder.end_row();
        }
        builder.finish()
    }
}

/// The rounded product of two coverages.
pub(crate) fn scale(a: u8, b: u8) -> u8 {
    let product = u32::from(a) * u32::from(b) + 128;
    ((product + (product >> 8)) >> 8) as u8
}

/// Collects a [`Coverage`] from left to right and top to bottom.
#[derive(Debug)]
pub(crate) struct CoverageBuilder {
    out: Coverage,
    y: i32,
    row_start: usize,
}

impl CoverageBuilder {
    /// Starts at row `y`.
    pub(crate) fn new(y: i32) -> Self {
        Self {
            out: Coverage {
                area: IntRect {
                    x0: i32::MAX,
                    y0: y,
                    x1: i32::MIN,
                    y1: y,
                },
                rows: vec![0],
                spans: Vec::new(),
                values: Vec::new(),
            },
            y,
            row_start: 0,
        }
    }

    /// Adds pixels with the same coverage.
    pub(crate) fn uniform(&mut self, x0: i32, x1: i32, value: u8) {
        if value == 0 || x1 <= x0 {
            return;
        }
        if let Some(last) = self.out.spans[self.row_start..].last_mut()
            && last.x1 == x0
            && last.fill == Fill::Uniform(value)
        {
            last.x1 = x1;
            return;
        }
        self.out.spans.push(Span {
            x0,
            x1,
            fill: Fill::Uniform(value),
        });
    }

    /// Adds one pixel.
    pub(crate) fn value(&mut self, x: i32, value: u8) {
        if value == 0 {
            return;
        }
        if let Some(last) = self.out.spans[self.row_start..].last_mut()
            && last.x1 == x
        {
            match last.fill {
                Fill::Uniform(same) if same == value => {
                    last.x1 = x + 1;
                    return;
                }
                Fill::Values(_) => {
                    last.x1 = x + 1;
                    self.out.values.push(value);
                    return;
                }
                Fill::Uniform(_) => {}
            }
        }
        self.out.spans.push(Span {
            x0: x,
            x1: x + 1,
            fill: Fill::Values(self.out.values.len()),
        });
        self.out.values.push(value);
    }

    /// Adds pixels from `x0` on.
    pub(crate) fn dense(&mut self, x0: i32, values: &[u8]) {
        let mut x = x0;
        for run in values.chunk_by(|a, b| a == b) {
            let Ok(len) = i32::try_from(run.len()) else {
                return;
            };
            if run.len() >= MIN_UNIFORM {
                self.uniform(x, x + len, run[0]);
            } else if run[0] != 0 {
                for offset in 0..len {
                    self.value(x + offset, run[0]);
                }
            }
            x += len;
        }
    }

    pub(crate) fn end_row(&mut self) {
        let row = &self.out.spans[self.row_start..];
        if let (Some(first), Some(last)) = (row.first(), row.last()) {
            self.out.area.x0 = self.out.area.x0.min(first.x0);
            self.out.area.x1 = self.out.area.x1.max(last.x1);
        }
        self.row_start = self.out.spans.len();
        self.out.rows.push(self.row_start);
        self.y += 1;
    }

    pub(crate) fn finish(mut self) -> Coverage {
        if self.out.spans.is_empty() {
            return Coverage::default();
        }
        self.out.area.y1 = self.y;
        self.out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// All pixels of `area`, row by row.
    pub(crate) fn pixels(coverage: &Coverage, area: IntRect) -> Vec<u8> {
        let width = area.width() as usize;
        let mut out = vec![0; width * area.height() as usize];
        for (y, row) in (area.y0..area.y1).zip(out.chunks_exact_mut(width)) {
            coverage.write_row(y, area.x0, row);
        }
        out
    }

    fn build(rows: &[&[u8]]) -> Coverage {
        let mut builder = CoverageBuilder::new(0);
        for row in rows {
            builder.dense(0, row);
            builder.end_row();
        }
        builder.finish()
    }

    #[test]
    fn rows_round_trip_through_spans() {
        let rows: [&[u8]; 3] = [&[0, 9, 9, 9, 9, 9, 9, 9, 9, 7, 0, 3], &[0; 12], &[255; 12]];
        let coverage = build(&rows);
        assert_eq!(coverage.area(), IntRect::new(0, 0, 12, 3));
        assert_eq!(pixels(&coverage, coverage.area()), rows.concat());
        assert_eq!(coverage.row(2).len(), 1);
    }

    #[test]
    fn intersection_multiplies_and_union_adds() {
        let a = build(&[&[255, 128, 0, 255]]);
        let b = build(&[&[0, 128, 255, 255]]);
        let area = IntRect::new(0, 0, 4, 1);
        assert_eq!(pixels(&a.intersect(&b), area), [0, 64, 0, 255]);
        assert_eq!(pixels(&a.union(&b), area), [255, 192, 255, 255]);
    }

    #[test]
    fn empty_masks_have_no_area() {
        assert!(build(&[&[0, 0], &[0, 0]]).area().is_empty());
    }
}
