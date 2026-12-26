//! Axial, radial, and function shadings, and the way colors of all shadings reach a layer.
//!
//! Every pixel is computed at its center from exact geometry. Colors that depend on one number come
//! from a table with at least one entry for each half pixel of the gradient.

use rupdf_color::{ColorSpace, ColorSpaceKind};
use rupdf_core::{IntRect, Rect};
use rupdf_display::{ColorFunction, DeviceError, Shading, ShadingKind};

use crate::geom::{Affine, Vec2, clamped};
use crate::inks::Link;
use crate::layer::{RowBuffer, RowSource};
use crate::mesh::MeshRaster;
use crate::options::{Dithering, RenderOptions};
use crate::sample::{Sample, Samples};

/// Fewest entries of a color table, so that short gradients still show every color.
const MIN_TABLE: f64 = 256.0;
/// Most entries of a color table; more than any screen or page can show.
const MAX_TABLE: f64 = 4096.0;
/// Subpixel samples per axis (`4 x 4 = 16` samples) for smoothing non-extended radial boundaries.
const SUBPIXELS: usize = 4;
/// Full pixel coverage count on the `4 x 4` subpixel grid.
const FULL_COVERAGE: u8 = (SUBPIXELS * SUBPIXELS) as u8;
/// Order in which the pixels of an 8 by 8 square are rounded up, from 0 to 63.
const BAYER: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// Two circles whose in-between circles carry the colors of a radial gradient.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Circles {
    pub(crate) start: Vec2,
    pub(crate) start_radius: f64,
    pub(crate) end: Vec2,
    pub(crate) end_radius: f64,
}

impl Circles {
    /// The position of the topmost circle through `p` for which `valid` returns `true`.
    pub(crate) fn position(&self, p: Vec2, valid: impl Fn(f64) -> bool) -> Option<f64> {
        let (across, from) = (self.end - self.start, p - self.start);
        let grow = self.end_radius - self.start_radius;
        // The circle at s passes through p when a s^2 - 2 b s + c = 0.
        let a = across.dot(across) - grow * grow;
        let b = from.dot(across) + self.start_radius * grow;
        let c = from.dot(from) - self.start_radius * self.start_radius;
        let root = (b * b - a * c).sqrt();
        // Dividing by the larger of the two numbers keeps both roots exact, even when `a` is 0.
        let sum = if b < 0.0 { b - root } else { b + root };
        let (first, second) = (sum / a, c / sum);
        let (high, low) = if first >= second {
            (first, second)
        } else {
            (second, first)
        };
        [high, low]
            .into_iter()
            .find(|s| s.is_finite() && self.start_radius + s * grow >= 0.0 && valid(*s))
    }
}

/// Where on a gradient a pixel lies.
#[derive(Debug, Clone, Copy)]
enum Geometry {
    Axial { start: Vec2, across: Vec2 },
    Radial(Circles),
}

#[derive(Debug, Clone, Copy)]
struct Extends {
    start: bool,
    end: bool,
}

impl Geometry {
    /// The position from 0 to 1, or `None` where nothing is painted.
    fn position(&self, p: Vec2, extends: Extends) -> Option<f64> {
        let valid = |s: f64| (s >= 0.0 || extends.start) && (s <= 1.0 || extends.end);
        let position = match self {
            Self::Axial { start, across } => {
                let s = (p - *start).dot(*across) / across.dot(*across);
                (s.is_finite() && valid(s)).then_some(s)?
            }
            Self::Radial(circles) => circles.position(p, valid)?,
        };
        Some(position.clamp(0.0, 1.0))
    }

    /// Roughly how many pixels the colors spread over.
    fn length(&self, matrix: &Affine) -> f64 {
        let size = |v: Vec2| matrix.apply_vector(v).length();
        match self {
            Self::Axial { across, .. } => size(*across),
            Self::Radial(circles) => {
                let grow = circles.end_radius - circles.start_radius;
                size(circles.end - circles.start)
                    + size(Vec2::new(grow, 0.0)).max(size(Vec2::new(0.0, grow)))
            }
        }
    }
}

/// Colors in the space of a shading, on their way to the colorants of a layer.
pub(crate) struct ColorPipe<'a> {
    pub(crate) space: &'a ColorSpace,
    pub(crate) link: &'a Link,
    pub(crate) colorants: usize,
}

impl ColorPipe<'_> {
    /// Stores one component as a share of its range.
    pub(crate) fn encode(&self, component: usize, value: f32) -> u16 {
        if self.space.kind() == ColorSpaceKind::Indexed {
            // Float casts saturate.
            return value.round() as u16;
        }
        let (low, high) = self.space.component_range(component);
        u16::from_unit((value - low) / (high - low))
    }

    /// Converts a row of encoded colors.
    pub(crate) fn convert(&self, colors: &[u16]) -> Vec<u16> {
        let pixels = colors.len() / self.space.components();
        let mut out = vec![0; pixels * self.colorants];
        self.link
            .convert_samples(self.space, colors, &mut out, self.colorants, false);
        out
    }

    /// Computes the colors of a gradient at equal distances.
    pub(crate) fn table(
        &self,
        color: &dyn ColorFunction,
        domain: [f32; 2],
        length: f64,
    ) -> ColorTable {
        let count = clamped(length * 2.0, MIN_TABLE, MAX_TABLE) as u16;
        let components = self.space.components();
        let mut value = vec![0.0; components];
        let mut encoded = Vec::with_capacity(usize::from(count) * components);
        for index in 0..count {
            let position = f32::from(index) / f32::from(count - 1);
            color.eval(
                &[domain[0] + (domain[1] - domain[0]) * position],
                &mut value,
            );
            let values = value.iter().enumerate();
            encoded.extend(values.map(|(component, value)| self.encode(component, *value)));
        }
        ColorTable {
            colors: self.convert(&encoded),
            colorants: self.colorants,
            last: usize::from(count - 1),
        }
    }
}

/// The colors of a gradient.
pub(crate) struct ColorTable {
    colors: Vec<u16>,
    colorants: usize,
    last: usize,
}

impl ColorTable {
    /// Writes the color at a position from 0 to 1.
    pub(crate) fn color(&self, position: f64, out: &mut [u16]) {
        let place = position * self.last as f64;
        let index = (place as usize).min(self.last.saturating_sub(1));
        let part = ((place - index as f64) * 65_536.0) as i64;
        let entry = |index: usize| {
            self.colors
                .get(index * self.colorants..(index + 1) * self.colorants)
                .unwrap_or(&[])
        };
        for ((o, a), b) in out.iter_mut().zip(entry(index)).zip(entry(index + 1)) {
            let (a, b) = (i64::from(*a), i64::from(*b));
            *o = (a + (((b - a) * part + 32_768) >> 16)) as u16;
        }
    }
}

enum Kind<'a> {
    Gradient {
        geometry: Geometry,
        extends: Extends,
        table: ColorTable,
        pixel_length: f64,
    },
    Function {
        color: &'a dyn ColorFunction,
        /// Maps pixels to the inputs of `color`.
        inputs: Affine,
        domain: Rect,
    },
    Mesh(MeshRaster),
    /// Only the background shows.
    Nothing,
}

/// Paints a shading.
pub(crate) struct ShadingRows<'a> {
    kind: Kind<'a>,
    /// Maps pixels to shading space.
    inverse: Affine,
    pipe: ColorPipe<'a>,
    /// Converted background color.
    background: Option<Vec<u16>>,
    alpha: f32,
    dithering: Dithering,
}

impl<'a> ShadingRows<'a> {
    /// Prepares a shading for the pixels in `window`. `matrix` maps shading space to pixels.
    ///
    /// Returns `None` when nothing can be painted.
    pub(crate) fn new(
        shading: &'a Shading,
        matrix: &Affine,
        pipe: ColorPipe<'a>,
        alpha: f32,
        window: IntRect,
        options: &RenderOptions,
    ) -> Result<Option<Self>, DeviceError> {
        let background = shading.background.as_ref().map(|color| {
            let encoded: Vec<u16> = (0..pipe.space.components())
                .map(|c| pipe.encode(c, color.get(c).copied().unwrap_or(0.0)))
                .collect();
            pipe.convert(&encoded)
        });
        let inverse = matrix.invert();
        let kind = match (&shading.kind, inverse) {
            // A mesh without area on the page paints nothing either.
            (_, None) => Kind::Nothing,
            (
                ShadingKind::Axial {
                    start,
                    end,
                    domain,
                    extend_start,
                    extend_end,
                    color,
                },
                _,
            ) => {
                let start = Vec2::from(*start);
                let geometry = Geometry::Axial {
                    start,
                    across: Vec2::from(*end) - start,
                };
                let pixel_length = geometry.length(matrix);
                Kind::Gradient {
                    geometry,
                    extends: Extends {
                        start: *extend_start,
                        end: *extend_end,
                    },
                    table: pipe.table(&**color, *domain, pixel_length),
                    pixel_length,
                }
            }
            (
                ShadingKind::Radial {
                    start,
                    start_radius,
                    end,
                    end_radius,
                    domain,
                    extend_start,
                    extend_end,
                    color,
                },
                _,
            ) => {
                let geometry = Geometry::Radial(Circles {
                    start: Vec2::from(*start),
                    start_radius: f64::from(*start_radius),
                    end: Vec2::from(*end),
                    end_radius: f64::from(*end_radius),
                });
                let pixel_length = geometry.length(matrix);
                Kind::Gradient {
                    geometry,
                    extends: Extends {
                        start: *extend_start,
                        end: *extend_end,
                    },
                    table: pipe.table(&**color, *domain, pixel_length),
                    pixel_length,
                }
            }
            (
                ShadingKind::Function {
                    domain,
                    matrix: own,
                    color,
                },
                _,
            ) => match Affine::from(*own).then(matrix).invert() {
                Some(inputs) => Kind::Function {
                    color: &**color,
                    inputs,
                    domain: *domain,
                },
                None => Kind::Nothing,
            },
            (ShadingKind::Mesh(mesh), _) => {
                Kind::Mesh(MeshRaster::new(mesh, matrix, &pipe, window, options)?)
            }
        };
        if matches!(kind, Kind::Nothing) && background.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            kind,
            inverse: inverse.unwrap_or(Affine::IDENTITY),
            pipe,
            background,
            alpha,
            dithering: options.dithering,
        }))
    }

    /// Writes the colors of a row, and each pixel's subpixel coverage from `0` to [`FULL_COVERAGE`].
    fn colors(&self, y: i32, x0: i32, x1: i32, out: &mut Vec<u16>, coverage: &mut Vec<u8>) {
        let colorants = self.pipe.colorants;
        let count = x1.abs_diff(x0) as usize;
        let centers = (x0..x1).map(|x| Vec2::new(f64::from(x) + 0.5, f64::from(y) + 0.5));
        coverage.clear();
        out.clear();
        match &self.kind {
            Kind::Nothing => {
                coverage.resize(count, 0);
                out.resize(count * colorants, 0);
            }
            Kind::Gradient {
                geometry,
                extends,
                table,
                pixel_length,
            } => {
                out.resize(count * colorants, 0);
                let smooth_radial =
                    matches!(geometry, Geometry::Radial(_)) && (!extends.start || !extends.end);
                if smooth_radial && count > 0 {
                    self.radial_smoothed_row(
                        y,
                        x0,
                        x1,
                        (geometry, *extends, table, *pixel_length),
                        out,
                        coverage,
                    );
                } else {
                    for (center, color) in centers.zip(out.chunks_exact_mut(colorants)) {
                        let position = geometry.position(self.inverse.apply(center), *extends);
                        coverage.push(if position.is_some() { FULL_COVERAGE } else { 0 });
                        if let Some(position) = position {
                            table.color(position, color);
                        }
                    }
                }
            }
            Kind::Function {
                color,
                inputs,
                domain,
            } => {
                let components = self.pipe.space.components();
                let mut value = vec![0.0; components];
                let mut encoded = vec![0_u16; count * components];
                for (center, pixel) in centers.zip(encoded.chunks_exact_mut(components)) {
                    let input = inputs.apply(center);
                    let (x, y) = (input.x as f32, input.y as f32);
                    let is_inside =
                        x >= domain.x0 && x <= domain.x1 && y >= domain.y0 && y <= domain.y1;
                    // Without a background, the edge is cut smoothly by the caller.
                    let covered = is_inside || self.background.is_none();
                    coverage.push(if covered { FULL_COVERAGE } else { 0 });
                    let input = [
                        x.max(domain.x0).min(domain.x1),
                        y.max(domain.y0).min(domain.y1),
                    ];
                    color.eval(&input, &mut value);
                    for (component, (sample, value)) in pixel.iter_mut().zip(&value).enumerate() {
                        *sample = self.pipe.encode(component, *value);
                    }
                }
                *out = self.pipe.convert(&encoded);
            }
            Kind::Mesh(mesh) => {
                let mut present = Vec::with_capacity(count);
                mesh.colors(y, x0, x1, &self.pipe, out, &mut present);
                coverage.extend(
                    present
                        .into_iter()
                        .map(|is_present| if is_present { FULL_COVERAGE } else { 0 }),
                );
            }
        }
    }

    fn radial_smoothed_row(
        &self,
        y: i32,
        x0: i32,
        x1: i32,
        (geometry, extends, table, pixel_length): (&Geometry, Extends, &ColorTable, f64),
        out: &mut [u16],
        coverage: &mut Vec<u8>,
    ) {
        let colorants = self.pipe.colorants;
        let y_top = f64::from(y);
        let y_bot = y_top + 1.0;
        let hits_at = |px: f64, py: f64| {
            geometry
                .position(self.inverse.apply(Vec2::new(px, py)), extends)
                .is_some()
        };

        let mut left_top = hits_at(f64::from(x0), y_top);
        let mut left_bot = hits_at(f64::from(x0), y_bot);
        let mut sample_buf = vec![0_u16; colorants];
        let mut sum_buf = vec![0_u32; colorants];
        let small_feature = pixel_length <= 4.0;

        for (x, color) in (x0..x1).zip(out.chunks_exact_mut(colorants)) {
            let x_left = f64::from(x);
            let x_right = x_left + 1.0;
            let right_top = hits_at(x_right, y_top);
            let right_bot = hits_at(x_right, y_bot);
            let center_pos = geometry.position(
                self.inverse.apply(Vec2::new(x_left + 0.5, y_top + 0.5)),
                extends,
            );
            let center_hit = center_pos.is_some();

            let all_inside = left_top && left_bot && right_top && right_bot && center_hit;
            let all_outside = !left_top && !left_bot && !right_top && !right_bot && !center_hit;
            left_top = right_top;
            left_bot = right_bot;

            if !small_feature && all_inside {
                if let Some(pos) = center_pos {
                    table.color(pos, color);
                }
                coverage.push(FULL_COVERAGE);
                continue;
            }
            if !small_feature && all_outside {
                coverage.push(0);
                continue;
            }

            sum_buf.fill(0);
            let mut hits = 0_u32;
            let inv_sub = 1.0 / SUBPIXELS as f64;
            for sy in 0..SUBPIXELS {
                let py = y_top + (sy as f64 + 0.5) * inv_sub;
                for sx in 0..SUBPIXELS {
                    let px = x_left + (sx as f64 + 0.5) * inv_sub;
                    if let Some(pos) =
                        geometry.position(self.inverse.apply(Vec2::new(px, py)), extends)
                    {
                        table.color(pos, &mut sample_buf);
                        for (acc, &s) in sum_buf.iter_mut().zip(&sample_buf) {
                            *acc += u32::from(s);
                        }
                        hits += 1;
                    }
                }
            }

            if hits == 0 {
                coverage.push(0);
            } else if hits < u32::from(FULL_COVERAGE)
                && let Some(bg) = &self.background
            {
                let misses = u32::from(FULL_COVERAGE) - hits;
                let total = u32::from(FULL_COVERAGE);
                for ((dst, &acc), &bg_c) in color.iter_mut().zip(&sum_buf).zip(bg) {
                    *dst = ((acc + u32::from(bg_c) * misses + total / 2) / total) as u16;
                }
                coverage.push(FULL_COVERAGE);
            } else {
                let round = hits / 2;
                for (dst, &acc) in color.iter_mut().zip(&sum_buf) {
                    *dst = ((acc + round) / hits) as u16;
                }
                coverage.push(hits as u8);
            }
        }
    }

    fn write<S: Sample>(
        &self,
        (y, x0): (i32, i32),
        colors: &[u16],
        coverage: &[u8],
        out: &mut [S],
    ) {
        let colorants = self.pipe.colorants;
        let full_alpha = S::from_unit(self.alpha);
        let is_dithered = self.dithering == Dithering::On && S::SCALE < 256.0;
        let row = BAYER[y.rem_euclid(8) as usize];
        let pixels = out.chunks_exact_mut(colorants + 1);
        for (((x, pixel), color), &cov) in (x0..)
            .zip(pixels)
            .zip(colors.chunks_exact(colorants))
            .zip(coverage)
        {
            let (color, unit_alpha, pixel_alpha) = match (cov, &self.background) {
                (FULL_COVERAGE, _) => (color, self.alpha, full_alpha),
                (0, Some(background)) => (background.as_slice(), self.alpha, full_alpha),
                (0, None) => continue,
                (partial, _) => {
                    let ua = self.alpha * (f32::from(partial) / f32::from(FULL_COVERAGE));
                    (color, ua, S::from_unit(ua))
                }
            };
            let step = (f32::from(row[x.rem_euclid(8) as usize]) + 0.5) / 64.0 - 0.5;
            for (sample, value) in pixel.iter_mut().zip(color) {
                *sample = if is_dithered {
                    let value = value.to_unit() * unit_alpha + step / S::SCALE;
                    let value = S::from_unit(value);
                    // Colors may not exceed alpha.
                    if value.to_u16() > pixel_alpha.to_u16() {
                        pixel_alpha
                    } else {
                        value
                    }
                } else {
                    S::from_u16(*value).mul(pixel_alpha)
                };
            }
            if let Some(last) = pixel.last_mut() {
                *last = pixel_alpha;
            }
        }
    }
}

impl RowSource for ShadingRows<'_> {
    fn fill(&mut self, y: i32, x0: i32, x1: i32, out: &mut RowBuffer) {
        let (mut colors, mut coverage) = (Vec::new(), Vec::new());
        self.colors(y, x0, x1, &mut colors, &mut coverage);
        if coverage.iter().any(|&c| c > 0 && c < FULL_COVERAGE) {
            out.shape.clear();
            let full = u32::from(FULL_COVERAGE);
            out.shape.extend(
                coverage
                    .iter()
                    .map(|&c| ((u32::from(c) * u32::from(u16::MAX) + full / 2) / full) as u16),
            );
        }
        match &mut out.samples {
            Samples::Eight(samples) => self.write((y, x0), &colors, &coverage, samples),
            Samples::Sixteen(samples) => self.write((y, x0), &colors, &coverage, samples),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_color::{ColorParams, Separations};
    use rupdf_core::{Matrix, Point};

    use super::*;
    use crate::Depth;
    use crate::inks::Inks;

    struct Ramp;

    impl ColorFunction for Ramp {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            output.fill(input[0]);
        }
    }

    /// Draws ten pixels of the first row in gray.
    fn row(shading: &Shading, matrix: Matrix) -> Vec<(u8, u8)> {
        let space = ColorSpace::device_gray();
        let inks = Inks::new(&space, Separations::new()).expect("gray");
        let link = inks.link(&space, ColorParams::default()).expect("gray");
        let pipe = ColorPipe {
            space: &space,
            link: &link,
            colorants: 1,
        };
        let mut rows = ShadingRows::new(
            shading,
            &Affine::from(matrix),
            pipe,
            1.0,
            IntRect::new(0, 0, 10, 1),
            &RenderOptions::default(),
        )
        .expect("no limits")
        .expect("visible");
        let mut buffer = RowBuffer::new(Depth::Eight);
        buffer.samples.reset(20);
        rows.fill(0, 0, 10, &mut buffer);
        u8::of(&buffer.samples)
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pixel| (pixel[0], pixel[1]))
            .collect()
    }

    fn shading(kind: ShadingKind) -> Shading {
        Shading {
            space: ColorSpace::device_gray(),
            background: None,
            bbox: None,
            matrix: Matrix::IDENTITY,
            kind,
        }
    }

    fn axial(extend_end: bool) -> Shading {
        shading(ShadingKind::Axial {
            start: Point::new(2.0, 0.0),
            end: Point::new(7.0, 0.0),
            domain: [0.0, 1.0],
            extend_start: false,
            extend_end,
            color: Arc::new(Ramp),
        })
    }

    #[test]
    fn axial_shadings_follow_their_line() {
        let got = row(&axial(true), Matrix::IDENTITY);
        let want = [0, 0, 26, 77, 128, 179, 230, 255, 255, 255];
        for (index, ((value, alpha), want)) in got.into_iter().zip(want).enumerate() {
            assert!(value.abs_diff(want) <= 1, "pixel {index}: {value}");
            assert_eq!(alpha, if index < 2 { 0 } else { 255 }, "pixel {index}");
        }
        assert_eq!(row(&axial(false), Matrix::IDENTITY)[7], (0, 0));
    }

    #[test]
    fn backgrounds_fill_the_gaps() {
        let mut shading = axial(false);
        shading.background = Some(Arc::new([0.2]));
        assert_eq!(row(&shading, Matrix::IDENTITY)[0], (51, 255));
        assert_eq!(row(&shading, Matrix::IDENTITY)[9], (51, 255));
        // Without any area, only the background is left.
        assert_eq!(row(&shading, Matrix::scale(0.0, 0.0))[5], (51, 255));
    }

    #[test]
    fn radial_shadings_use_the_topmost_circle() {
        let circles = |start: f64, start_radius, end: f64, end_radius| Circles {
            start: Vec2::new(start, 0.0),
            start_radius,
            end: Vec2::new(end, 0.0),
            end_radius,
        };
        let inside = |s: f64| (0.0..=1.0).contains(&s);
        let point = Vec2::new(3.0, 0.0);
        let growing = circles(0.0, 0.0, 0.0, 6.0);
        assert_eq!(growing.position(point, inside), Some(0.5));
        // Circles of equal size: the later of the two that touch the point wins.
        let moving = circles(0.0, 1.0, 8.0, 1.0);
        assert_eq!(moving.position(point, inside), Some(0.5));
        // A cone seen from the side, where the quadratic part vanishes.
        let cone = circles(0.0, 0.0, 4.0, 4.0);
        assert_eq!(cone.position(Vec2::new(4.0, 0.0), inside), Some(0.5));
        assert_eq!(cone.position(Vec2::new(-1.0, 0.0), |_| true), None);
        let point = circles(1.0, 0.0, 1.0, 0.0);
        assert_eq!(point.position(Vec2::new(1.0, 0.0), |_| true), None);
    }

    #[test]
    fn functions_get_their_own_coordinates() {
        let shading = shading(ShadingKind::Function {
            domain: Rect::new(0.0, 0.0, 1.0, 1.0),
            matrix: Matrix::scale(10.0, 10.0),
            color: Arc::new(Ramp),
        });
        let got = row(&shading, Matrix::IDENTITY);
        assert_eq!((got[0].0, got[9].0), (13, 242));
    }

    #[test]
    fn dithering_keeps_the_average() {
        let mut order: Vec<u8> = BAYER.concat();
        order.sort_unstable();
        assert!(order.into_iter().eq(0..64));
    }

    #[test]
    fn non_extended_radial_outer_boundary_has_smooth_4x_subpixel_coverage() {
        // Circle centered at (0.0, 0.5) with radius 5.5 crosses pixel x = 5 (`[5.0, 6.0]`) at
        // x ~ 5.5, covering subpixel columns 5.125 and 5.375 across all 4 subpixel rows
        // (sqrt(5.375^2 + 0.375^2) = 5.388 < 5.5 < 5.625, so 8 of 16 samples = 50%).
        let radial = shading(ShadingKind::Radial {
            start: Point::new(0.0, 0.5),
            start_radius: 0.0,
            end: Point::new(0.0, 0.5),
            end_radius: 5.5,
            domain: [0.0, 1.0],
            extend_start: false,
            extend_end: false,
            color: Arc::new(Ramp),
        });
        let pixels = row(&radial, Matrix::IDENTITY);
        assert_eq!(pixels[4].1, 255, "interior pixel x=4 is fully opaque");
        assert!(
            (110..=145).contains(&pixels[5].1),
            "boundary pixel x=5 should have ~50% subpixel coverage, got {:?}",
            pixels[5]
        );
        assert_eq!(pixels[6], (0, 0), "exterior pixel x=6 is transparent");

        let mut with_bg = radial;
        with_bg.background = Some(Arc::new([0.0]));
        let bg_pixels = row(&with_bg, Matrix::IDENTITY);
        assert_eq!(bg_pixels[5].1, 255);
        assert!(
            (110..=145).contains(&bg_pixels[5].0),
            "boundary pixel blends smoothly against background: {:?}",
            bg_pixels[5]
        );
    }
}
