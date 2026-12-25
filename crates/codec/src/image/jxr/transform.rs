//! Inverse transforms and overlap filters of JPEG XR (T.832 clause 9.9).

use std::num::Wrapping;
use std::ops::Range;

use super::plane::{Component, Grid, Int, Plane};

/// Short form for constants.
const fn w(value: i32) -> Int {
    Wrapping(value)
}

/// Part of a grid that the overlap filters treat as a whole image: a hard tile, or everything.
#[derive(Debug, Clone)]
pub(super) struct Region {
    /// In macroblocks.
    pub(super) x: Range<usize>,
    pub(super) y: Range<usize>,
}

/// Turns the coefficients of a plane into samples, left in the `high` grids.
pub(super) fn reconstruct(plane: &mut Plane, overlap: u8, regions: &[Region]) {
    let scaled = plane.is_scaled();
    for (i, component) in plane.components.iter_mut().enumerate() {
        first_transform(component, scaled && i > 0);
        if overlap == 2 {
            for region in regions {
                let (across, down) = component.blocks;
                let x = region.x.start * across..region.x.end * across;
                let y = region.y.start * down..region.y.end * down;
                if component.blocks == (4, 4) {
                    overlap_blocks_of_4(&mut component.low, x, y);
                } else {
                    overlap_blocks_of_2(&mut component.low, x, y);
                }
            }
        }
        combine(component);
        second_transform(&mut component.high);
        if overlap != 0 {
            for region in regions {
                let (across, down) = (component.blocks.0 * 4, component.blocks.1 * 4);
                let x = region.x.start * across..region.x.end * across;
                let y = region.y.start * down..region.y.end * down;
                overlap_blocks_of_4(&mut component.high, x, y);
            }
        }
    }
}

/// `FirstLevelInverseTransform`: works on the DC and lowpass values of each macroblock.
fn first_transform(component: &mut Component, double: bool) {
    let blocks = component.blocks;
    let low = &mut component.low;
    for y in (0..low.height).step_by(blocks.1) {
        for x in (0..low.width).step_by(blocks.0) {
            let at = y * low.width + x;
            match blocks {
                (4, 4) => {
                    let mut c = load(low, at);
                    transform_4x4(&mut c);
                    store(low, at, &c);
                }
                (_, down) => {
                    let at: [usize; 8] = std::array::from_fn(|i| {
                        // The second half is used by 4:2:2 only.
                        at + i.min(down * 2 - 1) / 2 * low.width + i % 2
                    });
                    let data = &mut low.data;
                    if down == 4 {
                        // T2pt
                        let half = (data[at[4]] + w(1)) >> 1;
                        data[at[0]] -= half;
                        let first = data[at[0]];
                        data[at[4]] += first;
                    }
                    on(data, [at[0], at[1], at[2], at[3]], |c| t2x2h(c, 0));
                    data.swap(at[1], at[2]);
                    if down == 4 {
                        on(data, [at[4], at[6], at[5], at[7]], |c| t2x2h(c, 0));
                        data.swap(at[5], at[6]);
                    }
                }
            }
        }
    }
    if double {
        for value in &mut low.data {
            *value <<= 1;
        }
    }
}

/// `SecondLevelCoefficientCombination`: moves each value of `low` into its block.
fn combine(component: &mut Component) {
    let (low, high) = (&component.low, &mut component.high);
    for (y, row) in low.data.chunks_exact(low.width).enumerate() {
        for (x, &value) in row.iter().enumerate() {
            high.data[(y * high.width + x) * 4] = value;
        }
    }
}

/// `SecondLevelInverseTransform`.
fn second_transform(grid: &mut Grid) {
    for y in (0..grid.height).step_by(4) {
        for x in (0..grid.width).step_by(4) {
            let at = y * grid.width + x;
            let mut c = load(grid, at);
            transform_4x4(&mut c);
            store(grid, at, &c);
        }
    }
}

/// Copies the 4 x 4 values whose first is at `at`.
fn load(grid: &Grid, at: usize) -> [Int; 16] {
    let mut c = [w(0); 16];
    for (row, values) in c.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        values.copy_from_slice(&grid.data[at + row * grid.width..][..4]);
    }
    c
}

fn store(grid: &mut Grid, at: usize, c: &[Int; 16]) {
    for (row, values) in c.as_chunks::<4>().0.iter().enumerate() {
        grid.data[at + row * grid.width..][..4].copy_from_slice(values);
    }
}

/// Runs `f` on the values at the given places.
#[inline]
fn on<const N: usize>(data: &mut [Int], at: [usize; N], f: impl FnOnce(&mut [Int; N])) {
    let mut values = at.map(|i| data[i]);
    f(&mut values);
    for (i, value) in at.into_iter().zip(values) {
        data[i] = value;
    }
}

/// Overlap filters for blocks of 4 x 4. The sides of the region are multiples of 4.
fn overlap_blocks_of_4(grid: &mut Grid, x: Range<usize>, y: Range<usize>) {
    let width = grid.width;
    let (x0, x1) = (x.start, x.end);
    let (y0, y1) = (y.start, y.end);
    // Where blocks meet, two samples before the border.
    let across = || (x0 + 2..x1 - 2).step_by(4);
    let down = || (y0 + 2..y1 - 2).step_by(4);
    for y in down() {
        for x in across() {
            let at = y * width + x;
            let mut c = load(grid, at);
            overlap_4x4(&mut c);
            store(grid, at, &c);
        }
        for x in [x0, x0 + 1, x1 - 2, x1 - 1] {
            let at = y * width + x;
            let places = [at, at + width, at + 2 * width, at + 3 * width];
            on(&mut grid.data, places, overlap_4);
        }
    }
    for y in [y0, y0 + 1, y1 - 2, y1 - 1] {
        for x in across() {
            let at = y * width + x;
            on(&mut grid.data, [at, at + 1, at + 2, at + 3], overlap_4);
        }
    }
    for y in [y0, y1 - 2] {
        for x in [x0, x1 - 2] {
            let at = y * width + x;
            let places = [at, at + 1, at + width, at + width + 1];
            on(&mut grid.data, places, overlap_4);
        }
    }
}

/// Overlap filters for the 2 x 2 blocks of subsampled chroma. The sides of the region are even.
fn overlap_blocks_of_2(grid: &mut Grid, x: Range<usize>, y: Range<usize>) {
    let width = grid.width;
    let data = &mut grid.data;
    let (x0, x1) = (x.start, x.end);
    let (y0, y1) = (y.start, y.end);
    // The corner samples and their neighbors in the same row.
    let corners = [
        (y0 * width + x0, y0 * width + x0 + 1),
        (y0 * width + x1 - 1, y0 * width + x1 - 2),
        ((y1 - 1) * width + x0, (y1 - 1) * width + x0 + 1),
        ((y1 - 1) * width + x1 - 1, (y1 - 1) * width + x1 - 2),
    ];
    for (corner, neighbor) in corners {
        let value = data[neighbor];
        data[corner] -= value;
    }
    let across = || (x0 + 1..x1 - 1).step_by(2);
    for y in (y0 + 1..y1 - 1).step_by(2) {
        for x in across() {
            let at = y * width + x;
            on(data, [at, at + 1, at + width, at + width + 1], overlap_2x2);
        }
        for x in [x0, x1 - 1] {
            let at = y * width + x;
            on(data, [at, at + width], overlap_2);
        }
    }
    for y in [y0, y1 - 1] {
        for x in across() {
            let at = y * width + x;
            on(data, [at, at + 1], overlap_2);
        }
    }
    for (corner, neighbor) in corners {
        let value = data[neighbor];
        data[corner] += value;
    }
}

/// `ICT4x4`.
fn transform_4x4(c: &mut [Int; 16]) {
    /// `InvPermArr`.
    const PLACE: [usize; 16] = [0, 8, 4, 13, 2, 15, 3, 14, 1, 12, 5, 9, 7, 11, 6, 10];
    let input = *c;
    for (place, value) in PLACE.into_iter().zip(input) {
        c[place] = value;
    }
    on(c, [0, 1, 4, 5], |c| t2x2h(c, 1));
    on(c, [2, 3, 6, 7], t_odd);
    on(c, [8, 12, 9, 13], t_odd);
    on(c, [10, 11, 14, 15], t_odd_odd);
    for at in [[0, 3, 12, 15], [5, 6, 9, 10], [1, 2, 13, 14], [4, 7, 8, 11]] {
        on(c, at, |c| t2x2h(c, 0));
    }
}

/// `T2x2h`.
fn t2x2h(c: &mut [Int; 4], round: i32) {
    c[0] += c[3];
    c[1] -= c[2];
    let half = (c[0] - c[1] + w(round)) >> 1;
    let old = c[2];
    c[2] = half - c[3];
    c[3] = half - old;
    c[0] -= c[3];
    c[1] += c[2];
}

/// `InvTodd`.
fn t_odd(c: &mut [Int; 4]) {
    c[1] += c[3];
    c[0] -= c[2];
    c[3] -= c[1] >> 1;
    c[2] += (c[0] + w(1)) >> 1;
    c[0] -= (w(3) * c[1] + w(4)) >> 3;
    c[1] += (w(3) * c[0] + w(4)) >> 3;
    c[2] -= (w(3) * c[3] + w(4)) >> 3;
    c[3] += (w(3) * c[2] + w(4)) >> 3;
    c[2] -= (c[1] + w(1)) >> 1;
    c[3] = ((c[0] + w(1)) >> 1) - c[3];
    c[1] += c[2];
    c[0] -= c[3];
}

/// `InvToddodd`.
fn t_odd_odd(c: &mut [Int; 4]) {
    c[3] += c[0];
    c[2] -= c[1];
    let half3 = c[3] >> 1;
    let half2 = c[2] >> 1;
    c[0] -= half3;
    c[1] += half2;
    c[0] -= (c[1] * w(3) + w(3)) >> 3;
    c[1] += (c[0] * w(3) + w(3)) >> 2;
    c[0] -= (c[1] * w(3) + w(4)) >> 3;
    c[1] -= half2;
    c[0] += half3;
    c[2] += c[1];
    c[3] -= c[0];
    c[1] = -c[1];
    c[2] = -c[2];
}

/// `InvToddoddPOST`.
fn t_odd_odd_post(c: &mut [Int; 4]) {
    c[3] += c[0];
    c[2] -= c[1];
    let half3 = c[3] >> 1;
    let half2 = c[2] >> 1;
    c[0] -= half3;
    c[1] += half2;
    c[0] -= (c[1] * w(3) + w(6)) >> 3;
    c[1] += (c[0] * w(3) + w(2)) >> 2;
    c[0] -= (c[1] * w(3) + w(4)) >> 3;
    c[1] -= half2;
    c[0] += half3;
    c[2] += c[1];
    c[3] -= c[0];
}

/// `T2x2hPOST`.
fn t2x2h_post(c: &mut [Int; 4]) {
    c[1] -= c[2];
    c[0] += (c[3] * w(3) + w(4)) >> 3;
    c[3] -= c[1] >> 1;
    c[2] = ((c[0] - c[1]) >> 1) - c[2];
    c.swap(2, 3);
    c[0] -= c[3];
    c[1] += c[2];
}

/// `InvRotate`.
fn rotate(c: &mut [Int; 2]) {
    c[0] -= (c[1] + w(1)) >> 1;
    c[1] += (c[0] + w(1)) >> 1;
}

/// `InvScale`.
fn scale(c: &mut [Int; 2]) {
    c[0] += c[1];
    c[1] = (c[0] >> 1) - c[1];
    c[0] += (c[1] * w(3)) >> 3;
    c[1] += (c[0] * w(3)) >> 4;
    c[1] += c[0] >> 7;
    c[1] -= c[0] >> 10;
}

/// `OverlapPostFilter4x4`.
fn overlap_4x4(c: &mut [Int; 16]) {
    const GROUPS: [[usize; 4]; 4] = [[0, 3, 12, 15], [1, 2, 13, 14], [4, 7, 8, 11], [5, 6, 9, 10]];
    for at in GROUPS {
        on(c, at, |c| t2x2h(c, 0));
    }
    for at in [[13, 12], [9, 8], [7, 3], [6, 2]] {
        on(c, at, rotate);
    }
    on(c, [10, 11, 14, 15], t_odd_odd_post);
    for at in [[0, 15], [1, 14], [4, 11], [5, 10]] {
        on(c, at, scale);
    }
    for at in GROUPS {
        on(c, at, t2x2h_post);
    }
}

/// `OverlapPostFilter4`.
fn overlap_4(c: &mut [Int; 4]) {
    c[0] += c[3];
    c[1] += c[2];
    c[3] -= (c[0] + w(1)) >> 1;
    c[2] -= (c[1] + w(1)) >> 1;
    on(c, [0, 3], scale);
    on(c, [1, 2], scale);
    c[0] += (c[3] * w(3) + w(4)) >> 3;
    c[1] += (c[2] * w(3) + w(4)) >> 3;
    c[3] -= c[0] >> 1;
    c[2] -= c[1] >> 1;
    c[0] += c[3];
    c[1] += c[2];
    c[3] = -c[3];
    c[2] = -c[2];
    on(c, [2, 3], rotate);
    c[3] += (c[0] + w(1)) >> 1;
    c[2] += (c[1] + w(1)) >> 1;
    c[0] -= c[3];
    c[1] -= c[2];
}

/// `OverlapPostFilter2x2`.
fn overlap_2x2(c: &mut [Int; 4]) {
    c[0] += c[3];
    c[1] += c[2];
    c[3] -= (c[0] + w(1)) >> 1;
    c[2] -= (c[1] + w(1)) >> 1;
    on(c, [0, 1], overlap_2);
    c[3] += (c[0] + w(1)) >> 1;
    c[2] += (c[1] + w(1)) >> 1;
    c[0] -= c[3];
    c[1] -= c[2];
}

/// `OverlapPostFilter2`.
fn overlap_2(c: &mut [Int; 2]) {
    c[1] += (c[0] + w(2)) >> 2;
    c[0] += (c[1] + w(1)) >> 1;
    c[0] += c[1] >> 5;
    c[0] += c[1] >> 9;
    c[0] += c[1] >> 13;
    c[1] += (c[0] + w(2)) >> 2;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lone_dc_value_gives_a_flat_block() {
        let mut c = [w(0); 16];
        c[0] = w(400);
        transform_4x4(&mut c);
        assert_eq!(c, [w(100); 16]);
    }

    #[test]
    fn the_first_transform_spreads_chroma_dc_evenly() {
        for blocks in [(2, 2), (2, 4)] {
            let mut component = Component {
                blocks,
                low: Grid::new(blocks.0, blocks.1),
                high: Grid::new(blocks.0 * 4, blocks.1 * 4),
            };
            component.low.data[0] = w(800);
            first_transform(&mut component, false);
            let first = component.low.data[0];
            assert!(first.0 > 0);
            assert!(component.low.data.iter().all(|&value| value == first));
        }
    }

    #[test]
    fn zeros_stay_zero_and_large_values_do_not_panic() {
        for value in [0, i32::MIN, i32::MAX] {
            let mut grid = Grid::new(16, 32);
            grid.data.fill(w(value));
            overlap_blocks_of_4(&mut grid, 0..16, 0..32);
            overlap_blocks_of_2(&mut grid, 0..2, 0..32);
            second_transform(&mut grid);
            if value == 0 {
                assert!(grid.data.iter().all(|&v| v == w(0)));
            }
        }
    }
}
