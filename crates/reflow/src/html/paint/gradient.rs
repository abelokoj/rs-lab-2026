//! CSS gradients.

use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::{ColorFunction, DisplayListBuilder, Event, Shading, ShadingKind};

use crate::fixed::gradient::{Gradient, Line, Mixing, Spread, Stop};
use crate::html::css::{CssColor, CssGradient, GradientExtent, GradientShape, Length, Rgba};

/// Fills `area` with a gradient. The caller clips to it.
pub(super) fn draw(
    gradient: &CssGradient,
    current: Rgba,
    area: Rect,
    page: Matrix,
    out: &mut DisplayListBuilder,
) {
    let (width, height) = (area.width(), area.height());
    let center = |at: &(Length, Length)| {
        Point::new(
            area.x0 + at.0.resolve(width),
            area.y0 + at.1.resolve(height),
        )
    };
    let direction = match &gradient.shape {
        GradientShape::Linear(degrees) => {
            let (sin, cos) = degrees.to_radians().sin_cos();
            (sin, -cos)
        }
        GradientShape::ToCorner(x, y) => {
            // The colors in the middle run through the two other corners.
            let (x, y) = (x * height, y * width);
            let length = x.hypot(y).max(f32::MIN_POSITIVE);
            (x / length, y / length)
        }
        GradientShape::Radial {
            is_circle,
            extent,
            center: at,
        } => {
            let center = center(at);
            let (x, y) = extents(extent, *is_circle, area, center);
            let stops = places(&gradient.stops, x, current);
            let (low, high, spread, stops) = span(stops, gradient.is_repeating, true);
            let origin = Point::new(0.0, 0.0);
            let line = Line::Radial {
                start: origin,
                start_radius: low,
                end: origin,
                end_radius: high,
            };
            let place = Matrix::scale(x.max(0.001), y.max(0.001))
                .concat(Matrix::translate(center.x, center.y))
                .concat(page);
            let covered = page.transform_rect(area);
            Gradient::new(line, spread, Mixing::Srgb, stops).paint(out, place, covered, 1.0);
            return;
        }
        GradientShape::Conic { from, center: at } => {
            conic(gradient, *from, center(at), current, area, page, out);
            return;
        }
    };
    let length = (width * direction.0).abs() + (height * direction.1).abs();
    let stops = places(&gradient.stops, length, current);
    let (low, high, spread, stops) = span(stops, gradient.is_repeating, false);
    let middle = Point::new(area.x0 + width / 2.0, area.y0 + height / 2.0);
    let at = |place: f32| {
        let distance = (place - 0.5) * length;
        Point::new(
            middle.x + direction.0 * distance,
            middle.y + direction.1 * distance,
        )
    };
    let line = Line::Linear {
        start: at(low),
        end: at(high),
    };
    let covered = page.transform_rect(area);
    Gradient::new(line, spread, Mixing::Srgb, stops).paint(out, page, covered, 1.0);
}

/// Returns the radii at which a radial gradient ends.
fn extents(extent: &GradientExtent, is_circle: bool, area: Rect, center: Point) -> (f32, f32) {
    let left = (center.x - area.x0).abs();
    let right = (area.x1 - center.x).abs();
    let (up, down) = ((center.y - area.y0).abs(), (area.y1 - center.y).abs());
    let near = (left.min(right), up.min(down));
    let far = (left.max(right), up.max(down));
    let root = std::f32::consts::SQRT_2;
    match (extent, is_circle) {
        (GradientExtent::Radii(x, y), _) => (x.resolve(area.width()), y.resolve(area.height())),
        (GradientExtent::ClosestSide, true) => (near.0.min(near.1), near.0.min(near.1)),
        (GradientExtent::FarthestSide, true) => (far.0.max(far.1), far.0.max(far.1)),
        (GradientExtent::ClosestCorner, true) => (near.0.hypot(near.1), near.0.hypot(near.1)),
        (GradientExtent::FarthestCorner, true) => (far.0.hypot(far.1), far.0.hypot(far.1)),
        (GradientExtent::ClosestSide, false) => near,
        (GradientExtent::FarthestSide, false) => far,
        (GradientExtent::ClosestCorner, false) => (near.0 * root, near.1 * root),
        (GradientExtent::FarthestCorner, false) => (far.0 * root, far.1 * root),
    }
}

/// Gives each stop its place, where 0 to 1 is the length of the gradient. Those without one are
/// spread evenly between their neighbors.
fn places(stops: &[(CssColor, Option<Length>)], length: f32, current: Rgba) -> Vec<Stop> {
    let last = stops.len().saturating_sub(1);
    let mut known: Vec<Option<f32>> = stops
        .iter()
        .enumerate()
        .map(|(index, (_, place))| match place {
            Some(place) => Some(place.resolve(length) / length.max(f32::MIN_POSITIVE)),
            None if index == 0 => Some(0.0),
            None if index == last => Some(1.0),
            None => None,
        })
        .collect();
    let mut least = f32::NEG_INFINITY;
    for place in known.iter_mut().flatten() {
        *place = place.max(least);
        least = *place;
    }
    let mut result: Vec<Stop> = Vec::with_capacity(stops.len());
    for (index, (color, _)) in stops.iter().enumerate() {
        let offset = known.get(index).copied().flatten().unwrap_or_else(|| {
            let before = result.last().map_or(0.0, |stop| stop.offset);
            let next = known
                .iter()
                .enumerate()
                .skip(index)
                .find_map(|(at, place)| place.map(|place| (at, place)));
            next.map_or(before, |(at, place)| {
                before + (place - before) / (at - index + 1) as f32
            })
        });
        let color = color.or_current(current);
        result.push(Stop {
            offset,
            color: color.rgb,
            alpha: color.alpha,
        });
    }
    // Transparent stops take the color beside them, so that no gray shows in between.
    for index in 0..result.len() {
        if result[index].alpha == 0.0 {
            let before = index.checked_sub(1).and_then(|index| result.get(index));
            let beside = before
                .filter(|stop| stop.alpha > 0.0)
                .or_else(|| result.get(index + 1).filter(|stop| stop.alpha > 0.0));
            if let Some(color) = beside.map(|stop| stop.color) {
                result[index].color = color;
            }
        }
    }
    result
}

/// Finds the part of the gradient line that the stops are on, and moves them to 0 to 1 on it.
fn span(
    mut stops: Vec<Stop>,
    is_repeating: bool,
    is_radial: bool,
) -> (f32, f32, Spread, Vec<Stop>) {
    let first = stops.first().map_or(0.0, |stop| stop.offset);
    let last = stops.last().map_or(1.0, |stop| stop.offset);
    let repeats = is_repeating && last - first > 1e-4;
    let (mut low, high) = if repeats {
        (first, last)
    } else {
        (first.min(0.0), last.max(1.0))
    };
    if is_radial {
        // shortcut: colors in front of the center are lost. Shift the repetition instead if that
        // is ever seen.
        low = low.max(0.0);
    }
    let length = (high - low).max(1e-4);
    for stop in &mut stops {
        stop.offset = (stop.offset - low) / length;
    }
    let spread = if repeats { Spread::Repeat } else { Spread::Pad };
    (low, low + length, spread, stops)
}

fn conic(
    gradient: &CssGradient,
    from: f32,
    center: Point,
    current: Rgba,
    area: Rect,
    page: Matrix,
    out: &mut DisplayListBuilder,
) {
    let stops = places(&gradient.stops, 1.0, current);
    if stops.is_empty() {
        return;
    }
    // shortcut: the whole gradient has the mean opacity of its colors. Add a mask, as other
    // gradients have, if translucent conic gradients turn up.
    let alpha = stops.iter().map(|stop| stop.alpha).sum::<f32>() / stops.len() as f32;
    let (low, high, spread, stops) = span(stops, gradient.is_repeating, false);
    out.push(Event::FillShading {
        shading: Arc::new(Shading {
            space: ColorSpace::device_rgb(),
            background: None,
            bbox: None,
            matrix: Matrix::IDENTITY,
            kind: ShadingKind::Function {
                domain: area,
                matrix: Matrix::IDENTITY,
                color: Arc::new(Conic {
                    center,
                    from: from / 360.0,
                    low,
                    length: high - low,
                    repeats: spread == Spread::Repeat,
                    stops,
                }),
            },
        }),
        transform: page,
        alpha,
        params: ColorParams::default(),
    });
}

/// Colors by the direction from a point, clockwise from the top. Angles are in turns.
struct Conic {
    center: Point,
    from: f32,
    low: f32,
    length: f32,
    repeats: bool,
    stops: Vec<Stop>,
}

impl ColorFunction for Conic {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let x = input.first().copied().unwrap_or(0.0) - self.center.x;
        let y = input.get(1).copied().unwrap_or(0.0) - self.center.y;
        let turn = x.atan2(-y) / std::f32::consts::TAU;
        let place = ((turn - self.from).rem_euclid(1.0) - self.low) / self.length;
        let place = if self.repeats {
            place.rem_euclid(1.0)
        } else {
            place
        };
        let next = self.stops.partition_point(|stop| stop.offset <= place);
        let (Some(after), Some(before)) = (
            self.stops.get(next).or(self.stops.last()),
            self.stops.get(next.saturating_sub(1)),
        ) else {
            output.fill(0.0);
            return;
        };
        let distance = after.offset - before.offset;
        let part = if distance > 0.0 {
            ((place - before.offset) / distance).clamp(0.0, 1.0)
        } else {
            0.0
        };
        for (out, (a, b)) in output.iter_mut().zip(before.color.iter().zip(after.color)) {
            *out = a + (b - a) * part;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_without_a_place_are_spread_evenly() {
        let color = CssColor::Fixed(Rgba::BLACK);
        let stops = [
            (color, None),
            (color, None),
            (color, None),
            (color, Some(Length::points(60.0))),
            (color, None),
        ];
        let offsets: Vec<f32> = places(&stops, 100.0, Rgba::BLACK)
            .iter()
            .map(|stop| (stop.offset * 100.0).round())
            .collect();
        assert_eq!(offsets, [0.0, 20.0, 40.0, 60.0, 100.0]);
    }

    #[test]
    fn directions_turn_clockwise_from_the_top() {
        let red = Stop {
            offset: 0.0,
            color: [1.0, 0.0, 0.0],
            alpha: 1.0,
        };
        let blue = Stop {
            offset: 1.0,
            color: [0.0, 0.0, 1.0],
            alpha: 1.0,
        };
        let conic = Conic {
            center: Point::new(0.0, 0.0),
            from: 0.0,
            low: 0.0,
            length: 1.0,
            repeats: false,
            stops: vec![red, blue],
        };
        let mut color = [0.0; 3];
        conic.eval(&[1.0, 0.0], &mut color);
        assert!((color[2] - 0.25).abs() < 1e-5, "{color:?}");
        conic.eval(&[-1.0, 0.0], &mut color);
        assert!((color[2] - 0.75).abs() < 1e-5, "{color:?}");
    }
}
