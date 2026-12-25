//! The forward wavelet transforms (T.800, Annex F).

use std::ops::Range;

/// Applies `levels` levels of the reversible 5/3 transform to a plane of `width` columns.
///
/// Each level leaves its low-pass part at the top left of the part it worked on.
pub(super) fn reversible(plane: &mut [i32], width: usize, levels: u32) {
    transform(plane, width, levels, |line| {
        lift(line, 1, |x, left, right| x - ((left + right) >> 1));
        lift(line, 0, |x, left, right| x + ((left + right + 2) >> 2));
    });
}

/// Applies `levels` levels of the irreversible 9/7 transform, like [`reversible`].
pub(super) fn irreversible(plane: &mut [f32], width: usize, levels: u32) {
    const STEPS: [f32; 4] = [-1.586_134_3, -0.052_980_12, 0.882_911_1, 0.443_506_85];
    const SCALE: f32 = 1.230_174_1;

    transform(plane, width, levels, |line| {
        for (i, factor) in STEPS.into_iter().enumerate() {
            lift(line, 1 - i % 2, |x, left, right| {
                x + factor * (left + right)
            });
        }
        for pair in line.chunks_mut(2) {
            pair[0] /= SCALE;
            if let Some(high) = pair.get_mut(1) {
                *high *= SCALE;
            }
        }
    });
}

/// Changes every second sample by its two neighbors. The line is mirrored at its ends.
fn lift<T: Copy>(line: &mut [T], start: usize, change: impl Fn(T, T, T) -> T) {
    let last = line.len() - 1;
    for i in (start..line.len()).step_by(2) {
        // Lines have at least two samples, so there is always a neighbor on one side.
        let left = line[if i > 0 { i - 1 } else { 1 }];
        let right = line[if i < last { i + 1 } else { i - 1 }];
        line[i] = change(line[i], left, right);
    }
}

/// Runs `filter` over all columns and rows of ever smaller parts of the plane, and separates
/// the even samples, which are the low-pass ones, from the odd ones.
// shortcut: reads whole columns one by one, filter several at once when speed matters
fn transform<T: Copy + Default>(
    plane: &mut [T],
    width: usize,
    levels: u32,
    filter: impl Fn(&mut [T]),
) {
    let height = plane.len() / width;
    let mut line = vec![T::default(); width.max(height)];
    for level in 0..levels {
        let (columns, rows) = (low_part(width, level), low_part(height, level));
        // A single sample stays as it is.
        if rows > 1 {
            let line = &mut line[..rows];
            for x in 0..columns {
                for (y, sample) in line.iter_mut().enumerate() {
                    *sample = plane[y * width + x];
                }
                filter(line);
                for (y, &sample) in separated(line).enumerate() {
                    plane[y * width + x] = sample;
                }
            }
        }
        if columns > 1 {
            let line = &mut line[..columns];
            for row in plane.chunks_exact_mut(width).take(rows) {
                let row = &mut row[..columns];
                line.copy_from_slice(row);
                filter(line);
                for (to, &sample) in row.iter_mut().zip(separated(line)) {
                    *to = sample;
                }
            }
        }
    }
}

fn separated<T>(line: &[T]) -> impl Iterator<Item = &T> {
    line.iter().step_by(2).chain(line.iter().skip(1).step_by(2))
}

/// Samples along a side after `levels` levels.
fn low_part(side: usize, levels: u32) -> usize {
    side.div_ceil(1 << levels)
}

/// Which filters made a subband: horizontal first, then vertical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    LowLow,
    HighLow,
    LowHigh,
    HighHigh,
}

impl Kind {
    /// How many times the filters double the range of the samples.
    pub(super) fn gain(self) -> u32 {
        match self {
            Self::LowLow => 0,
            Self::HighLow | Self::LowHigh => 1,
            Self::HighHigh => 2,
        }
    }
}

/// A subband and its place in the transformed plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Band {
    pub(super) kind: Kind,
    /// Levels of the transform that made it.
    pub(super) level: u32,
    pub(super) columns: Range<usize>,
    pub(super) rows: Range<usize>,
}

impl Band {
    /// How far an error of 1 in this subband of the 9/7 transform spreads in the picture: the
    /// length of one of its basis functions, as a vector.
    pub(super) fn weight(&self) -> f32 {
        // By level from 0. Each is about twice the one before.
        const LOW: [f32; 6] = [1.0, 1.402, 2.044, 2.899, 4.111, 5.817];
        const HIGH: [f32; 6] = [0.0, 0.721, 0.983, 1.441, 2.072, 2.946];
        let level = (self.level as usize).min(LOW.len() - 1);
        let (low, high) = (LOW[level], HIGH[level]);
        match self.kind {
            Kind::LowLow => low * low,
            Kind::HighLow | Kind::LowHigh => low * high,
            Kind::HighHigh => high * high,
        }
    }
}

/// The subbands of a plane by resolution, smallest first.
pub(super) fn bands(width: usize, height: usize, levels: u32) -> Vec<Vec<Band>> {
    let part = |level| (low_part(width, level), low_part(height, level));
    let (x, y) = part(levels);
    let mut resolutions = vec![vec![Band {
        kind: Kind::LowLow,
        level: levels,
        columns: 0..x,
        rows: 0..y,
    }]];
    for level in (1..=levels).rev() {
        let ((x, y), (right, bottom)) = (part(level), part(level - 1));
        let band = |kind, columns, rows| Band {
            kind,
            level,
            columns,
            rows,
        };
        resolutions.push(vec![
            band(Kind::HighLow, x..right, 0..y),
            band(Kind::LowHigh, 0..x, y..bottom),
            band(Kind::HighHigh, x..right, y..bottom),
        ]);
    }
    resolutions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_planes_leave_only_the_low_part() {
        let mut plane = vec![100; 15];
        reversible(&mut plane, 5, 2);
        for (i, value) in plane.into_iter().enumerate() {
            let is_low = i % 5 < 2 && i / 5 < 1;
            assert_eq!(value, if is_low { 100 } else { 0 });
        }
        let mut plane = vec![100.0; 15];
        irreversible(&mut plane, 5, 2);
        for (i, value) in plane.into_iter().enumerate() {
            let is_low = i % 5 < 2 && i / 5 < 1;
            assert!((value - if is_low { 100.0 } else { 0.0 }).abs() < 0.01);
        }
    }

    #[test]
    fn known_differences() {
        let mut line = [1, 5, 3, 8];
        reversible(&mut line, 4, 1);
        // High: 5 - 2, 8 - 3. Low: 1 + (3 + 3 + 2) / 4, 3 + (3 + 5 + 2) / 4.
        assert_eq!(line, [3, 5, 3, 5]);
    }

    #[test]
    fn bands_cover_the_plane_once() {
        let mut seen = [0; 7 * 5];
        for band in bands(7, 5, 2).into_iter().flatten() {
            for y in band.rows {
                for x in band.columns.clone() {
                    seen[y * 7 + x] += 1;
                }
            }
        }
        assert!(seen.iter().all(|&count| count == 1));
    }
}
