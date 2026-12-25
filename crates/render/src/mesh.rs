//! Triangle meshes and curved patches.
//!
//! Colors are blended in the space of the shading and converted pixel by pixel, so meshes with a
//! function show every step of it. A pixel belongs to the triangle that contains its center.

use rupdf_core::IntRect;
use rupdf_display::{DeviceError, Mesh, MeshPart};

use crate::geom::{Affine, Vec2, clamped, curve_point, curve_steps};
use crate::options::RenderOptions;
use crate::shading::{ColorPipe, ColorTable};

/// Most steps along one side of a patch.
const MAX_STEPS: f64 = 256.0;
/// Steps that make the bend of colors between four corners invisible.
const COLOR_STEPS: f64 = 16.0;
/// Patches are drawn this many pixels larger, which hides cracks between neighbors that were cut
/// into different numbers of pieces.
const FRINGE: f64 = 0.125;

/// The pixels of a mesh, with colors still in the space of the shading.
pub(crate) struct MeshRaster {
    area: IntRect,
    /// Values per pixel.
    size: usize,
    values: Vec<u16>,
    present: Vec<bool>,
    /// Turns single values into colors.
    table: Option<ColorTable>,
}

/// A corner with its values, from 0 to 65535.
struct Corner {
    point: Vec2,
    values: Vec<f32>,
}

impl MeshRaster {
    pub(crate) fn new(
        mesh: &Mesh,
        matrix: &Affine,
        pipe: &ColorPipe<'_>,
        window: IntRect,
        options: &RenderOptions,
    ) -> Result<Self, DeviceError> {
        let size = if mesh.color.is_some() {
            1
        } else {
            pipe.space.components()
        };
        let pixels = window.width() as usize * window.height() as usize;
        let bytes = pixels.saturating_mul(size * size_of::<u16>() + size_of::<bool>());
        if bytes > options.limits.max_bitmap {
            return Err(DeviceError::LimitExceeded("mesh bitmap"));
        }
        let mut raster = Self {
            area: window,
            size,
            values: vec![0; pixels * size],
            present: vec![false; pixels],
            table: None,
        };
        let domain = value_range(mesh);
        let encode = |color: &[f32]| -> Vec<f32> {
            (0..size)
                .map(|component| {
                    let value = color.get(component).copied().unwrap_or(0.0);
                    if mesh.color.is_some() {
                        let share = f64::from((value - domain[0]) / (domain[1] - domain[0]));
                        // A mesh of one color gives NaN here.
                        clamped(share, 0.0, 1.0) as f32 * 65_535.0
                    } else {
                        f32::from(pipe.encode(component, value))
                    }
                })
                .collect()
        };
        for part in mesh.parts.iter() {
            options.cancel.check()?;
            match part {
                MeshPart::Triangle(corners) => {
                    let corners = corners.each_ref().map(|corner| Corner {
                        point: matrix.apply_point(corner.point),
                        values: encode(&corner.color),
                    });
                    raster.triangle(corners.each_ref(), 0.0);
                }
                MeshPart::Patch { points, colors } => {
                    let points = points.map(|point| matrix.apply_point(point));
                    let colors = colors.each_ref().map(|color| encode(color));
                    raster.patch(&points, &colors, options.tolerance());
                }
            }
        }
        if let Some(color) = &mesh.color {
            // Meshes change color quickly, so the table gets its full size.
            raster.table = Some(pipe.table(&**color, domain, f64::INFINITY));
        }
        Ok(raster)
    }

    fn patch(&mut self, points: &[Vec2; 16], colors: &[Vec<f32>; 4], tolerance: f64) {
        if self.misses(points) {
            return;
        }
        let row = |r: usize| [0, 1, 2, 3].map(|c| points[r * 4 + c]);
        let column = |c: usize| [0, 1, 2, 3].map(|r| points[r * 4 + c]);
        let steps = |line: &dyn Fn(usize) -> [Vec2; 4]| {
            let most = (0..4).fold(1.0_f64, |most, index| {
                let p = line(index);
                let length: f64 = p.windows(2).map(|pair| (pair[1] - pair[0]).length()).sum();
                most.max(curve_steps(&p, tolerance))
                    .max((length / 2.0).min(COLOR_STEPS))
            });
            most.min(MAX_STEPS).ceil() as u32
        };
        let (across, down) = (steps(&row), steps(&column));
        let size = self.size;
        let grid_row = |v: u32| -> Vec<Corner> {
            let v = f64::from(v) / f64::from(down);
            // The curve at this height, from the four columns.
            let curve = [0, 1, 2, 3].map(|c| curve_point(&column(c), v));
            (0..=across)
                .map(|u| {
                    let u = f64::from(u) / f64::from(across);
                    let weights = [(1.0 - u) * (1.0 - v), u * (1.0 - v), u * v, (1.0 - u) * v];
                    let values = (0..size)
                        .map(|component| {
                            let corners = colors.iter().zip(weights);
                            corners
                                .map(|(color, weight)| color[component] * weight as f32)
                                .sum()
                        })
                        .collect();
                    Corner {
                        point: curve_point(&curve, u),
                        values,
                    }
                })
                .collect()
        };
        // Where a patch folds over itself, the part with the larger v, then the larger u, is on top.
        let mut upper = grid_row(0);
        for lower in (1..=down).map(grid_row) {
            for (top, bottom) in upper.windows(2).zip(lower.windows(2)) {
                self.triangle([&top[0], &top[1], &bottom[1]], FRINGE);
                self.triangle([&top[0], &bottom[1], &bottom[0]], FRINGE);
            }
            upper = lower;
        }
    }

    /// Whether no point can touch a pixel, or a coordinate is not finite.
    fn misses(&self, points: &[Vec2]) -> bool {
        let area = self.area;
        let all = |test: &dyn Fn(&Vec2) -> bool| points.iter().all(test);
        !all(&|p| p.x.is_finite() && p.y.is_finite())
            || all(&|p| p.x + 1.0 < f64::from(area.x0))
            || all(&|p| p.x - 1.0 > f64::from(area.x1))
            || all(&|p| p.y + 1.0 < f64::from(area.y0))
            || all(&|p| p.y - 1.0 > f64::from(area.y1))
    }

    /// Paints a triangle, and `fringe` pixels around it where nothing was painted yet.
    fn triangle(&mut self, corners: [&Corner; 3], fringe: f64) {
        let points = corners.map(|corner| corner.point);
        if self.misses(&points) {
            return;
        }
        let [a, b, c] = points;
        let (ab, ac) = (b - a, c - a);
        let area = ab.cross(ac);
        // Each value is a plane over the page.
        let slopes: Vec<(f32, Vec2, f32, f32)> = (0..self.size)
            .map(|index| {
                let v = corners.map(|corner| corner.values[index]);
                let (low, high) = (v[0].min(v[1]).min(v[2]), v[0].max(v[1]).max(v[2]));
                let (ub, uc) = (f64::from(v[1] - v[0]), f64::from(v[2] - v[0]));
                let slope = Vec2::new(
                    (ub * ac.y - uc * ab.y) / area,
                    (uc * ab.x - ub * ac.x) / area,
                );
                if slope.x.is_finite() && slope.y.is_finite() {
                    (v[0], slope, low, high)
                } else {
                    (v[0], Vec2::default(), low, high)
                }
            })
            .collect();
        let top = a.y.min(b.y).min(c.y);
        let bottom = a.y.max(b.y).max(c.y);
        let limits = |v: f64, low: i32, high: i32| v.clamp(f64::from(low), f64::from(high)) as i32;
        let first = limits((top - fringe - 0.5).ceil(), self.area.y0, self.area.y1);
        let end = limits((bottom + fringe - 0.5).ceil(), self.area.y0, self.area.y1);
        for y in first..end {
            let center = f64::from(y) + 0.5;
            let Some((left, right)) = crossing(&points, center.clamp(top, bottom)) else {
                continue;
            };
            let is_inside = center >= top && center < bottom;
            let column = |x: f64| limits((x - 0.5).ceil(), self.area.x0, self.area.x1);
            let (x0, x1) = (column(left), column(right));
            let row = y.abs_diff(self.area.y0) as usize * self.area.width() as usize;
            for x in column(left - fringe)..column(right + fringe) {
                let index = row + x.abs_diff(self.area.x0) as usize;
                let is_own = is_inside && x >= x0 && x < x1;
                if !is_own && self.present[index] {
                    continue;
                }
                self.present[index] = true;
                let from = Vec2::new(f64::from(x) + 0.5, center) - a;
                let pixel = &mut self.values[index * self.size..(index + 1) * self.size];
                for (value, (start, slope, low, high)) in pixel.iter_mut().zip(&slopes) {
                    let exact = f64::from(*start) + from.dot(*slope);
                    *value = ((exact as f32).max(*low).min(*high) + 0.5) as u16;
                }
            }
        }
    }

    /// Writes the colors of a row, and whether each pixel has one.
    pub(crate) fn colors(
        &self,
        y: i32,
        x0: i32,
        x1: i32,
        pipe: &ColorPipe<'_>,
        out: &mut Vec<u16>,
        present: &mut Vec<bool>,
    ) {
        let row = y.abs_diff(self.area.y0) as usize * self.area.width() as usize;
        let from = row + x0.abs_diff(self.area.x0) as usize;
        let to = row + x1.abs_diff(self.area.x0) as usize;
        present.extend_from_slice(self.present.get(from..to).unwrap_or(&[]));
        let values = self
            .values
            .get(from * self.size..to * self.size)
            .unwrap_or(&[]);
        match &self.table {
            Some(table) => {
                out.resize(values.len() * pipe.colorants, 0);
                for (color, value) in out.chunks_exact_mut(pipe.colorants).zip(values) {
                    table.color(f64::from(*value) / 65_535.0, color);
                }
            }
            None => *out = pipe.convert(values),
        }
    }
}

/// The smallest and largest function input of a mesh.
fn value_range(mesh: &Mesh) -> [f32; 2] {
    let mut range = [f32::INFINITY, f32::NEG_INFINITY];
    let mut add = |color: &[f32]| {
        if let Some(value) = color.first().filter(|value| value.is_finite()) {
            range = [range[0].min(*value), range[1].max(*value)];
        }
    };
    for part in mesh.parts.iter() {
        match part {
            MeshPart::Triangle(corners) => corners.iter().for_each(|corner| add(&corner.color)),
            MeshPart::Patch { colors, .. } => colors.iter().for_each(|color| add(color)),
        }
    }
    if range[0] <= range[1] {
        range
    } else {
        [0.0, 1.0]
    }
}

/// Where a horizontal line enters and leaves a triangle.
fn crossing(points: &[Vec2; 3], y: f64) -> Option<(f64, f64)> {
    let mut range = (f64::INFINITY, f64::NEG_INFINITY);
    for (from, to) in [(0, 1), (1, 2), (2, 0)] {
        let (from, to) = (points[from], points[to]);
        // Neighbors must get the same number for a shared edge, whatever its direction.
        let (top, bottom) = if (from.y, from.x) <= (to.y, to.x) {
            (from, to)
        } else {
            (to, from)
        };
        if y < top.y || y > bottom.y {
            continue;
        }
        let (first, last) = if top.y == bottom.y {
            (top.x, bottom.x)
        } else {
            let share = (y - top.y) / (bottom.y - top.y);
            let x = top.x + (bottom.x - top.x) * share;
            (x, x)
        };
        range = (range.0.min(first), range.1.max(last));
    }
    (range.0 <= range.1).then_some(range)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_color::{ColorParams, ColorSpace, Separations};
    use rupdf_core::Point;
    use rupdf_display::{ColorFunction, MeshVertex};

    use super::*;
    use crate::inks::Inks;

    /// Draws a mesh in gray; empty pixels are `None`.
    fn draw(mesh: &Mesh, window: IntRect) -> Vec<Option<u8>> {
        let space = ColorSpace::device_gray();
        let inks = Inks::new(&space, Separations::new()).expect("gray");
        let link = inks.link(&space, ColorParams::default()).expect("gray");
        let pipe = ColorPipe {
            space: &space,
            link: &link,
            colorants: 1,
        };
        let options = RenderOptions::default();
        let raster = MeshRaster::new(mesh, &Affine::IDENTITY, &pipe, window, &options)
            .expect("small window");
        let mut pixels = Vec::new();
        for y in window.y0..window.y1 {
            let (mut colors, mut present) = (Vec::new(), Vec::new());
            raster.colors(y, window.x0, window.x1, &pipe, &mut colors, &mut present);
            let row = colors.iter().zip(&present);
            pixels.extend(row.map(|(color, is_present)| {
                is_present.then(|| (f32::from(*color) / 257.0).round() as u8)
            }));
        }
        pixels
    }

    fn vertex(x: f32, y: f32, value: f32) -> MeshVertex {
        MeshVertex {
            point: Point::new(x, y),
            color: Arc::new([value]),
        }
    }

    fn mesh(parts: Vec<MeshPart>, color: Option<Arc<dyn ColorFunction>>) -> Mesh {
        Mesh {
            parts: parts.into(),
            color,
        }
    }

    /// A flat square patch with colors rising from left to right.
    fn square(left: f32, side: f32) -> MeshPart {
        let points = std::array::from_fn(|index| {
            Point::new(
                left + side * (index % 4) as f32 / 3.0,
                side * (index / 4) as f32 / 3.0,
            )
        });
        let color = |value: f32| -> Arc<[f32]> { Arc::new([value]) };
        MeshPart::Patch {
            points: Box::new(points),
            colors: Box::new([color(0.0), color(1.0), color(1.0), color(0.0)]),
        }
    }

    #[test]
    fn neighboring_triangles_share_no_pixel_and_leave_no_gap() {
        let (a, b) = (vertex(0.0, 0.0, 0.0), vertex(4.0, 0.0, 1.0));
        let (c, d) = (vertex(4.0, 4.0, 1.0), vertex(0.0, 4.0, 0.0));
        let parts = vec![
            MeshPart::Triangle([a.clone(), b, c.clone()]),
            MeshPart::Triangle([a, c, d]),
        ];
        let row = [Some(32), Some(96), Some(159), Some(223)];
        let got = draw(&mesh(parts, None), IntRect::new(0, 0, 4, 4));
        assert_eq!(got, row.repeat(4));
    }

    #[test]
    fn pixels_outside_stay_empty() {
        let parts = vec![MeshPart::Triangle([
            vertex(0.0, 0.0, 1.0),
            vertex(2.0, 0.0, 1.0),
            vertex(0.0, 2.0, 1.0),
        ])];
        let got = draw(&mesh(parts, None), IntRect::new(0, 0, 3, 2));
        assert_eq!(got, [Some(255), None, None, None, None, None]);
    }

    #[test]
    fn patches_blend_their_corners() {
        let got = draw(
            &mesh(vec![square(0.0, 4.0)], None),
            IntRect::new(0, 0, 4, 4),
        );
        for (index, value) in got.into_iter().enumerate() {
            let want = [32, 96, 159, 223][index % 4];
            assert!(value.is_some_and(|v| v.abs_diff(want) <= 1), "{value:?}");
        }
    }

    #[test]
    fn windows_do_not_change_pixels() {
        let mesh = mesh(vec![square(0.3, 9.1), square(4.7, 6.3)], None);
        let whole = draw(&mesh, IntRect::new(0, 0, 12, 12));
        let part = draw(&mesh, IntRect::new(5, 3, 9, 7));
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(part[y * 4 + x], whole[(y + 3) * 12 + x + 5]);
            }
        }
    }

    #[test]
    fn functions_apply_to_every_pixel() {
        struct Step;
        impl ColorFunction for Step {
            fn eval(&self, input: &[f32], output: &mut [f32]) {
                output.fill(if input[0] < 7.0 { 0.0 } else { 1.0 });
            }
        }
        let parts = vec![MeshPart::Triangle([
            vertex(0.0, 0.0, 5.0),
            vertex(0.0, 9.0, 5.0),
            vertex(8.0, 0.0, 9.0),
        ])];
        let got = draw(&mesh(parts, Some(Arc::new(Step))), IntRect::new(0, 0, 6, 1));
        assert_eq!(
            got,
            [Some(0), Some(0), Some(0), Some(0), Some(255), Some(255)]
        );
    }
}
