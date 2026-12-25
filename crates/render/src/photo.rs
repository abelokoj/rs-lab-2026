//! Tools for scans and photos of pages: straightening, and finding the page in a picture.

use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::{IntRect, Point, Quad};

use crate::geom::Vec2;
use crate::pixmap::MAX_COLORANTS;
use crate::sample::Sample;
use crate::{Background, Depth, Pixmap, PixmapError};

/// Longest side of the small copy in which angles are measured.
const SKEW_SIDE: u32 = 1200;
/// Longest side of the small copy in which pages are found.
const PAGE_SIDE: u32 = 600;
/// Largest angle that is looked for, in degrees.
const MAX_SKEW: f64 = 15.0;
/// Smaller angles are not worth the slight blur of turning a page.
const MIN_SKEW: f32 = 0.05;
/// Smallest share of a photo that a page can take.
const MIN_PAGE: f64 = 0.1;
/// Smallest share of its four-sided outline that a page must fill.
const MIN_FILL: f64 = 0.85;
/// Most samples per direction for one pixel when a picture is shrunk.
const MAX_SAMPLES: f64 = 4.0;

/// A small gray copy of a picture.
struct Gray {
    width: usize,
    height: usize,
    values: Vec<u8>,
    /// Pixels of the original for each pixel here.
    scale: f64,
}

impl Gray {
    fn new(pixmap: &Pixmap, side: u32) -> Result<Self, PixmapError> {
        let longest = pixmap.width().max(pixmap.height());
        let shift = (0..31_u8)
            .find(|shift| (longest >> shift) <= side)
            .unwrap_or(31);
        let mut small = pixmap.subsample(shift)?;
        if small.has_alpha() {
            small = small.to_opaque()?;
        }
        let gray = small
            .convert(&ColorSpace::device_gray(), ColorParams::default())?
            .to_depth(Depth::Eight)?;
        let area = gray.area();
        // Spot colors, if any, follow the gray sample.
        let channels = gray.channels();
        let values = (area.y0..area.y1)
            .filter_map(|y| gray.row_8(y))
            .flat_map(|row| row.iter().step_by(channels).copied())
            .collect();
        Ok(Self {
            width: gray.width() as usize,
            height: gray.height() as usize,
            values,
            scale: f64::from(1_u32 << shift),
        })
    }

    /// The level that best separates dark from light pixels (Otsu's method).
    ///
    /// Returns `None` when all pixels are equal.
    fn threshold(&self) -> Option<u8> {
        let mut histogram = [0_u64; 256];
        for value in &self.values {
            histogram[usize::from(*value)] += 1;
        }
        let weighted = |(level, count): (usize, &u64)| level as f64 * *count as f64;
        let total = self.values.len() as f64;
        let sum: f64 = histogram.iter().enumerate().map(weighted).sum();
        let (mut dark, mut dark_sum) = (0.0, 0.0);
        let mut best = (0.0, None);
        for (level, count) in histogram.iter().enumerate() {
            dark += *count as f64;
            dark_sum += weighted((level, count));
            let light = total - dark;
            if dark > 0.0 && light > 0.0 {
                let distance = dark_sum / dark - (sum - dark_sum) / light;
                let score = dark * light * distance * distance;
                if score > best.0 {
                    best = (score, u8::try_from(level).ok());
                }
            }
        }
        best.1
    }
}

/// Returns how far the text lines of a scan are turned clockwise, in degrees.
///
/// Angles up to 15 degrees are found. A page without lines gives 0.
///
/// # Errors
///
/// Fails if the pixmap cannot be converted to gray.
pub fn detect_skew(pixmap: &Pixmap) -> Result<f32, PixmapError> {
    let gray = Gray::new(pixmap, SKEW_SIDE)?;
    let Some(threshold) = gray.threshold() else {
        return Ok(0.0);
    };
    let mut points = Vec::new();
    for (y, row) in gray.values.chunks_exact(gray.width).enumerate() {
        for (x, value) in row.iter().enumerate() {
            if *value <= threshold {
                points.push((x as f64, y as f64));
            }
        }
    }
    // At the right angle, rows of ink and gaps between lines alternate most sharply.
    let margin = gray.width as f64;
    let mut bins = vec![0.0_f64; gray.height + 2 * gray.width + 4];
    let mut score = |degrees: f64| {
        let (sin, cos) = degrees.to_radians().sin_cos();
        bins.fill(0.0);
        for (x, y) in &points {
            let place = y * cos - x * sin + margin;
            let index = place as usize;
            let part = place - index as f64;
            if let Some([first, second]) = bins.get_mut(index..index + 2) {
                *first += 1.0 - part;
                *second += part;
            }
        }
        bins.windows(2)
            .map(|pair| (pair[1] - pair[0]).powi(2))
            .sum::<f64>()
    };
    let mut best = (score(0.0), 0.0);
    for (step, reach) in [(0.5, MAX_SKEW), (0.1, 0.5), (0.02, 0.1)] {
        let center = best.1;
        let count = f64::round(reach / step) as i32;
        for index in -count..=count {
            let angle = center + f64::from(index) * step;
            let found = score(angle);
            if found > best.0 {
                best = (found, angle);
            }
        }
    }
    Ok(best.1 as f32)
}

/// Returns a scan turned so that its text lines are level. The size stays the same.
///
/// # Errors
///
/// Fails if the pixmap cannot be converted to gray, or on its memory limit.
pub fn deskew(pixmap: &Pixmap) -> Result<Pixmap, PixmapError> {
    let angle = detect_skew(pixmap)?;
    if angle.abs() < MIN_SKEW {
        return Ok(pixmap.clone());
    }
    let turn = f64::from(angle).to_radians().sin_cos();
    let center = Vec2::new(
        f64::from(pixmap.width()) / 2.0,
        f64::from(pixmap.height()) / 2.0,
    );
    let out = Pixmap::new(pixmap.area(), pixmap.format().clone(), pixmap.limit())?;
    Ok(resample(pixmap, out, 1, |p| {
        center + (p - center).rotated(turn)
    }))
}

/// Finds a light page on a darker background, and returns its corners in the photo.
///
/// Returns `None` when there is no light area with four sides that takes a tenth of the photo.
///
/// # Errors
///
/// Fails if the pixmap cannot be converted to gray.
pub fn detect_document(pixmap: &Pixmap) -> Result<Option<Quad>, PixmapError> {
    let gray = Gray::new(pixmap, PAGE_SIDE)?;
    let Some(threshold) = gray.threshold() else {
        return Ok(None);
    };
    let (outline, count) = largest_light_area(&gray, threshold);
    let total = gray.values.len() as f64;
    if (count as f64) < MIN_PAGE * total {
        return Ok(None);
    }
    let Some(corners) = largest_quad(&convex_hull(outline)) else {
        return Ok(None);
    };
    let filled = count as f64 / polygon_area(&corners);
    if filled < MIN_FILL {
        return Ok(None);
    }
    // The corners run clockwise; start with the one nearest to the top left.
    let first = (0..4)
        .min_by(|a, b| {
            let key = |i: &usize| corners[*i].x + corners[*i].y;
            key(a).total_cmp(&key(b))
        })
        .unwrap_or(0);
    let (left, top) = (f64::from(pixmap.area().x0), f64::from(pixmap.area().y0));
    // Partial pixels at the right and bottom of the small copy reach past the photo.
    let (width, height) = (f64::from(pixmap.width()), f64::from(pixmap.height()));
    let corner = |offset: usize| {
        let p = corners[(first + offset) % 4] * gray.scale;
        Point::new(
            (left + p.x.min(width)) as f32,
            (top + p.y.min(height)) as f32,
        )
    };
    Ok(Some(Quad {
        ul: corner(0),
        ur: corner(1),
        ll: corner(3),
        lr: corner(2),
    }))
}

/// Returns the part of a photo inside `quad`, stretched to a rectangle of the given size.
///
/// # Errors
///
/// Fails if the corners do not form a convex outline, or on the memory limit.
pub fn warp(pixmap: &Pixmap, quad: &Quad, width: u32, height: u32) -> Result<Pixmap, PixmapError> {
    let origin = Vec2::new(f64::from(pixmap.area().x0), f64::from(pixmap.area().y0));
    let corners = [quad.ul, quad.ur, quad.lr, quad.ll].map(|p| Vec2::from(p) - origin);
    let view = Perspective::new(&corners).ok_or(PixmapError::InvalidArea)?;
    let (Ok(right), Ok(bottom)) = (i32::try_from(width), i32::try_from(height)) else {
        return Err(PixmapError::LimitExceeded);
    };
    let area = IntRect::new(0, 0, right, bottom);
    let out = Pixmap::new(area, pixmap.format().clone(), pixmap.limit())?;
    let size = Vec2::new(f64::from(width), f64::from(height));
    let shrink = (polygon_area(&corners) / (size.x * size.y)).sqrt();
    // Rounding noise must not blur a copy of the same size.
    let samples = (shrink - 0.01).ceil().clamp(1.0, MAX_SAMPLES) as u32;
    Ok(resample(pixmap, out, samples, |p| {
        view.apply(Vec2::new(p.x / size.x, p.y / size.y))
    }))
}

/// Finds a page in a photo and returns it as a rectangle, or `None` if there is no page.
///
/// # Errors
///
/// Fails if the pixmap cannot be converted to gray, or on its memory limit.
pub fn autowarp(pixmap: &Pixmap) -> Result<Option<Pixmap>, PixmapError> {
    let Some(quad) = detect_document(pixmap)? else {
        return Ok(None);
    };
    let side = |a: Point, b: Point| (Vec2::from(a) - Vec2::from(b)).length();
    let mean = |a: f64, b: f64| ((a + b) / 2.0).round().max(1.0) as u32;
    let width = mean(side(quad.ul, quad.ur), side(quad.ll, quad.lr));
    let height = mean(side(quad.ul, quad.ll), side(quad.ur, quad.lr));
    warp(pixmap, &quad, width, height).map(Some)
}

/// Fills `out` from the places that `place` gives for its pixels, both without their origins.
///
/// Each pixel is the mean of `samples` by `samples` places. Outside of `source` lies paper.
fn resample(source: &Pixmap, out: Pixmap, samples: u32, place: impl Fn(Vec2) -> Vec2) -> Pixmap {
    match source.format().depth {
        Depth::Eight => resample_in::<u8>(source, out, samples, place),
        Depth::Sixteen => resample_in::<u16>(source, out, samples, place),
    }
}

fn resample_in<S: Sample>(
    source: &Pixmap,
    mut out: Pixmap,
    samples: u32,
    place: impl Fn(Vec2) -> Vec2,
) -> Pixmap {
    out.set_resolution(source.resolution());
    let channels = source.channels();
    // The value of every channel outside of the source.
    out.clear(Background::Paper);
    let paper = out.pixel(out.area().x0, out.area().y0).unwrap_or_default();
    let from = source.area();
    let (width, height) = (f64::from(from.width()), f64::from(from.height()));
    let pixel = |x: f64, y: f64| -> Option<&[S]> {
        if x < 0.0 || y < 0.0 || x >= width || y >= height {
            return None;
        }
        // Inside the source, so the sums fit.
        let (x, y) = (from.x0 + x as i32, from.y0 + y as i32);
        source.part(y, x, x + 1)
    };
    let area = out.area();
    let share = f64::from(samples).recip();
    let weight = (share * share) as f32;
    for (index, y) in (area.y0..area.y1).enumerate() {
        let Some(row) = out.row_mut::<S>(y) else {
            continue;
        };
        for (column, target) in row.chunks_exact_mut(channels).enumerate() {
            let mut sums = [0.0_f32; MAX_COLORANTS + 1];
            for step in 0..samples * samples {
                let (across, down) = (step % samples, step / samples);
                let at = place(Vec2::new(
                    column as f64 + (f64::from(across) + 0.5) * share,
                    index as f64 + (f64::from(down) + 0.5) * share,
                )) - Vec2::new(0.5, 0.5);
                let (left, top) = (at.x.floor(), at.y.floor());
                let (u, v) = ((at.x - left) as f32, (at.y - top) as f32);
                for (x, y, factor) in [
                    (left, top, (1.0 - u) * (1.0 - v)),
                    (left + 1.0, top, u * (1.0 - v)),
                    (left, top + 1.0, (1.0 - u) * v),
                    (left + 1.0, top + 1.0, u * v),
                ] {
                    let found = pixel(x, y);
                    for (channel, (sum, paper)) in sums.iter_mut().zip(&paper).enumerate() {
                        let value = found
                            .and_then(|pixel| pixel.get(channel))
                            .map_or(*paper, |sample| sample.to_unit());
                        *sum += value * factor * weight;
                    }
                }
            }
            for (sample, sum) in target.iter_mut().zip(sums) {
                *sample = S::from_unit(sum);
            }
        }
    }
    out
}

/// Returns the corners of the border pixels of the largest connected light area, and its size.
fn largest_light_area(gray: &Gray, threshold: u8) -> (Vec<Vec2>, usize) {
    let (width, height) = (gray.width, gray.height);
    let mut is_open: Vec<bool> = gray.values.iter().map(|v| *v > threshold).collect();
    let mut best = Vec::new();
    let mut stack = Vec::new();
    for start in 0..is_open.len() {
        if !is_open[start] {
            continue;
        }
        is_open[start] = false;
        stack.push(start);
        let mut found = Vec::new();
        while let Some(index) = stack.pop() {
            found.push(index);
            let (x, y) = (index % width, index / width);
            let neighbors = [
                (x > 0).then(|| index - 1),
                (x + 1 < width).then(|| index + 1),
                (y > 0).then(|| index - width),
                (y + 1 < height).then(|| index + width),
            ];
            for next in neighbors.into_iter().flatten() {
                if is_open[next] {
                    is_open[next] = false;
                    stack.push(next);
                }
            }
        }
        if found.len() > best.len() {
            best = found;
        }
    }
    // Only the ends of each row can lie on the convex outline.
    let mut rows = vec![(usize::MAX, 0); height];
    for index in &best {
        let (x, row) = (index % width, &mut rows[index / width]);
        *row = (row.0.min(x), row.1.max(x));
    }
    let mut outline = Vec::new();
    for (y, (first, last)) in rows.into_iter().enumerate() {
        if first <= last {
            for y in [y as f64, y as f64 + 1.0] {
                outline.push(Vec2::new(first as f64, y));
                outline.push(Vec2::new(last as f64 + 1.0, y));
            }
        }
    }
    (outline, best.len())
}

/// The convex outline of some points, clockwise as seen with y down.
fn convex_hull(mut points: Vec<Vec2>) -> Vec<Vec2> {
    points.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    points.dedup();
    let half = |points: &mut dyn Iterator<Item = Vec2>| {
        let mut chain: Vec<Vec2> = Vec::new();
        for p in points {
            while let [.., a, b] = chain[..] {
                if (b - a).cross(p - b) > 0.0 {
                    break;
                }
                chain.pop();
            }
            chain.push(p);
        }
        // The last point starts the other half.
        chain.pop();
        chain
    };
    let mut hull = half(&mut points.iter().copied());
    hull.extend(half(&mut points.iter().rev().copied()));
    hull
}

/// The largest four-sided shape with corners on a convex outline.
fn largest_quad(hull: &[Vec2]) -> Option<[Vec2; 4]> {
    let count = hull.len();
    if count < 4 {
        return None;
    }
    let area = |a: Vec2, b: Vec2, c: Vec2| (b - a).cross(c - a).abs();
    let mut best = (0.0, None);
    for i in 0..count {
        // As the far end of the diagonal moves on, so do the best corners on both sides.
        let (mut near, mut far) = (i + 1, i + 3);
        for j in i + 2..i + count - 1 {
            let at = |index: usize| hull[index % count];
            let side = |k: usize| area(at(i), at(j), at(k));
            while near + 1 < j && side(near + 1) >= side(near) {
                near += 1;
            }
            far = far.max(j + 1);
            while far + 1 < i + count && side(far + 1) >= side(far) {
                far += 1;
            }
            let size = side(near) + side(far);
            if size > best.0 {
                best = (size, Some([at(i), at(near), at(j), at(far)]));
            }
        }
    }
    best.1
}

fn polygon_area(corners: &[Vec2; 4]) -> f64 {
    ((corners[2] - corners[0]).cross(corners[3] - corners[1]) / 2.0).abs()
}

/// Maps the unit square to a four-sided shape as a camera would see it.
struct Perspective {
    x: [f64; 3],
    y: [f64; 3],
    w: [f64; 2],
}

impl Perspective {
    /// `corners` belong to (0, 0), (1, 0), (1, 1), and (0, 1).
    fn new(corners: &[Vec2; 4]) -> Option<Self> {
        let [a, b, c, d] = *corners;
        let (across, down) = (b - c, d - c);
        let bend = a - b + c - d;
        let area = across.cross(down);
        let g = bend.cross(down) / area;
        let h = across.cross(bend) / area;
        // The weights at the corners; other signs mean a shape that is not convex.
        let is_convex = [1.0 + g, 1.0 + h, 1.0 + g + h]
            .iter()
            .all(|w| w.is_finite() && *w > 1e-6);
        is_convex.then_some(Self {
            x: [b.x - a.x + g * b.x, d.x - a.x + h * d.x, a.x],
            y: [b.y - a.y + g * b.y, d.y - a.y + h * d.y, a.y],
            w: [g, h],
        })
    }

    fn apply(&self, p: Vec2) -> Vec2 {
        let map = |row: &[f64; 3]| row[0] * p.x + row[1] * p.y + row[2];
        let w = self.w[0] * p.x + self.w[1] * p.y + 1.0;
        Vec2::new(map(&self.x) / w, map(&self.y) / w)
    }
}

#[cfg(test)]
mod tests {
    use rupdf_core::Rect;

    use super::*;
    use crate::{PixelFormat, Samples};

    /// A gray picture whose pixels come from a function of their centers.
    fn picture(width: i32, height: i32, value: impl Fn(Vec2) -> u8) -> Pixmap {
        let samples = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| value(Vec2::new(f64::from(x) + 0.5, f64::from(y) + 0.5)))
            .collect();
        Pixmap::from_samples(
            IntRect::new(0, 0, width, height),
            PixelFormat::new(ColorSpace::device_gray()),
            width as usize,
            Samples::Eight(samples),
        )
        .expect("sizes match")
    }

    /// Lines of text, turned clockwise.
    fn lines(degrees: f64) -> Pixmap {
        let (sin, cos) = degrees.to_radians().sin_cos();
        picture(400, 300, |p| {
            let y = p.y * cos - p.x * sin;
            let is_ink = y.rem_euclid(20.0) < 8.0 && (40.0..360.0).contains(&p.x);
            if is_ink { 0 } else { 255 }
        })
    }

    #[test]
    fn angles_of_text_lines_are_found() {
        for degrees in [0.0, 3.0, -7.4] {
            let found = detect_skew(&lines(degrees)).expect("gray");
            assert!((f64::from(found) - degrees).abs() < 0.15, "{found}");
        }
        assert_eq!(detect_skew(&picture(50, 50, |_| 255)), Ok(0.0));
    }

    #[test]
    fn straightened_pages_are_level() {
        let level = deskew(&lines(4.0)).expect("gray");
        let left = detect_skew(&level).expect("gray");
        assert!(left.abs() < 0.15, "{left}");
    }

    const CORNERS: [(f64, f64); 4] = [(40.0, 30.0), (250.0, 50.0), (270.0, 210.0), (20.0, 190.0)];

    /// A light page with the corners above on a dark table.
    fn photo() -> Pixmap {
        let corners = CORNERS.map(|(x, y)| Vec2::new(x, y));
        picture(300, 240, move |p| {
            let is_page = (0..4).all(|i| {
                let (a, b) = (corners[i], corners[(i + 1) % 4]);
                (b - a).cross(p - a) >= 0.0
            });
            if is_page { 230 } else { 40 }
        })
    }

    #[test]
    fn pages_in_photos_are_found() {
        let quad = detect_document(&photo()).expect("gray").expect("a page");
        for (found, want) in [quad.ul, quad.ur, quad.lr, quad.ll].iter().zip(CORNERS) {
            let distance = (Vec2::from(*found) - Vec2::new(want.0, want.1)).length();
            assert!(distance < 3.0, "{found:?}");
        }
        assert_eq!(detect_document(&picture(90, 90, |_| 7)), Ok(None));
    }

    #[test]
    fn found_pages_are_cut_out() {
        let page = autowarp(&photo()).expect("gray").expect("a page");
        assert!(page.width().abs_diff(231) <= 4, "{}", page.width());
        let middle = page.row_8(80).expect("inside");
        assert!(middle[5..middle.len() - 5].iter().all(|v| *v == 230));
    }

    #[test]
    fn warping_the_whole_picture_changes_nothing() {
        let source = picture(6, 4, |p| (p.x * 10.0 + p.y * 40.0) as u8);
        let quad = Quad::from_rect(Rect::new(0.0, 0.0, 6.0, 4.0));
        let got = warp(&source, &quad, 6, 4).expect("convex");
        for y in 0..4 {
            let rows = got.row_8(y).zip(source.row_8(y)).expect("both have rows");
            assert!(rows.0.iter().zip(rows.1).all(|(a, b)| a.abs_diff(*b) <= 1));
        }
        let flat = Quad::from_rect(Rect::new(0.0, 0.0, 6.0, 0.0));
        assert!(warp(&source, &flat, 6, 4).is_err());
    }
}
