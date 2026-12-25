//! Linear and radial gradients with spread methods and transparent stops.

use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::{
    Backdrop, ColorFunction, DisplayListBuilder, Event, Mask, MaskKind, Paint, Shading, ShadingKind,
};

/// Most repetitions of a gradient; more would be finer than any output shows.
const MAX_REPEATS: f32 = 4096.0;

/// A color at a position along a gradient. Components are sRGB from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Stop {
    pub(crate) offset: f32,
    pub(crate) color: [f32; 3],
    pub(crate) alpha: f32,
}

/// What lies outside the ends of a gradient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Spread {
    /// The color at the end goes on.
    #[default]
    Pad,
    /// The gradient starts over.
    Repeat,
    /// The gradient runs back and forth.
    Reflect,
}

/// How colors between two stops are mixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Mixing {
    /// The stored sRGB values.
    #[default]
    Srgb,
    /// Amounts of light.
    Linear,
}

/// Where a gradient runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Line {
    Linear {
        start: Point,
        end: Point,
    },
    Radial {
        start: Point,
        start_radius: f32,
        end: Point,
        end_radius: f32,
    },
}

/// A gradient in its own coordinates.
#[derive(Debug, Clone)]
pub(crate) struct Gradient {
    pub(crate) line: Line,
    pub(crate) spread: Spread,
    pub(crate) mixing: Mixing,
    /// Sorted by offset.
    stops: Arc<[Stop]>,
}

impl Gradient {
    /// Creates a gradient. Offsets are clamped, and none may lie before the one ahead of it.
    pub(crate) fn new(
        line: Line,
        spread: Spread,
        mixing: Mixing,
        stops: impl IntoIterator<Item = Stop>,
    ) -> Self {
        let mut last = 0.0_f32;
        let stops = stops
            .into_iter()
            .map(|mut stop| {
                last = stop.offset.clamp(0.0, 1.0).max(last);
                stop.offset = last;
                stop
            })
            .collect();
        Self {
            line,
            spread,
            mixing,
            stops,
        }
    }

    /// Returns the color of a gradient without extent, or `None` if there are no stops at all.
    fn single_color(&self) -> Option<Stop> {
        let last = *self.stops.last()?;
        let is_flat = match self.line {
            Line::Linear { start, end } => start == end,
            Line::Radial {
                start,
                start_radius,
                end,
                end_radius,
            } => end_radius <= 0.0 || (start == end && start_radius == end_radius),
        };
        (is_flat || self.stops.iter().all(|stop| same_color(stop, &last))).then_some(last)
    }

    /// Fills the current clip.
    ///
    /// `transform` maps the gradient to page space, and `area` is the part of the page to cover.
    pub(crate) fn paint(
        &self,
        out: &mut DisplayListBuilder,
        transform: Matrix,
        area: Rect,
        alpha: f32,
    ) {
        if self.stops.is_empty() || !area.is_valid() {
            return;
        }
        if let Some(stop) = self.single_color() {
            let [red, green, blue] = stop.color;
            out.push(Event::FillPath {
                path: Arc::new(super::geometry::rect_path(area)),
                rule: rupdf_display::FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(red, green, blue).with_alpha(stop.alpha * alpha),
            });
            return;
        }
        let Some(inverse) = transform.invert() else {
            return;
        };
        let range = self.range(inverse, area);
        let first = self.stops.first().map_or(1.0, |stop| stop.alpha);
        let shading = |space: ColorSpace, channel| {
            Arc::new(Shading {
                space,
                background: None,
                bbox: None,
                matrix: Matrix::IDENTITY,
                kind: self.kind(range, channel),
            })
        };
        let fill = |shading, alpha| Event::FillShading {
            shading,
            transform,
            alpha,
            params: ColorParams::default(),
        };
        let colors = shading(ColorSpace::device_rgb(), Channel::Color);
        if self.stops.iter().all(|stop| stop.alpha == first) {
            out.push(fill(colors, alpha * first));
            return;
        }
        let gray = ColorSpace::device_gray();
        out.push(Event::BeginMask(Arc::new(Mask {
            area,
            transform: Matrix::IDENTITY,
            kind: MaskKind::Luminosity(Some(Backdrop {
                space: gray.clone(),
                components: Arc::new([0.0]),
            })),
            transfer: None,
        })));
        out.push(fill(shading(gray, Channel::Alpha), 1.0));
        out.push(Event::EndMask);
        out.push(fill(colors, alpha));
        out.push(Event::PopClip);
    }

    /// Finds how far the gradient must run to cover `area`, where 0 to 1 is one pass.
    fn range(&self, to_gradient: Matrix, area: Rect) -> [f32; 2] {
        if self.spread == Spread::Pad {
            return [0.0, 1.0];
        }
        let Rect { x0, y0, x1, y1 } = area;
        let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
            .map(|(x, y)| to_gradient.transform_point(Point::new(x, y)));
        match self.line {
            Line::Linear { start, end } => {
                let (dx, dy) = (end.x - start.x, end.y - start.y);
                let length = dx * dx + dy * dy;
                let (low, high) = corners
                    .iter()
                    .map(|p| ((p.x - start.x) * dx + (p.y - start.y) * dy) / length)
                    .fold((0.0_f32, 1.0_f32), |(low, high), t| {
                        (low.min(t), high.max(t))
                    });
                [low.floor().max(-MAX_REPEATS), high.ceil().min(MAX_REPEATS)]
            }
            Line::Radial {
                start,
                start_radius,
                end,
                end_radius,
            } => {
                let growth = end_radius - start_radius;
                let (dx, dy) = (end.x - start.x, end.y - start.y);
                // Inside the first circle, the gradient runs back until the radius is zero.
                let low = if growth > 0.0 {
                    -start_radius / growth
                } else {
                    0.0
                };
                let a = dx * dx + dy * dy - growth * growth;
                if growth <= 0.0 || a >= 0.0 {
                    // The circles never cover the whole area, however far they grow.
                    return [low, 64.0];
                }
                // Finds the circle that reaches each corner: |p - start - d t| = r0 + growth t.
                let high = corners
                    .iter()
                    .map(|p| {
                        let (qx, qy) = (p.x - start.x, p.y - start.y);
                        let half_b = dx * qx + dy * qy + start_radius * growth;
                        let c = qx * qx + qy * qy - start_radius * start_radius;
                        (half_b - (half_b * half_b - a * c).max(0.0).sqrt()) / a
                    })
                    .fold(1.0_f32, f32::max);
                [low.max(-MAX_REPEATS), high.ceil().min(MAX_REPEATS)]
            }
        }
    }

    fn kind(&self, [low, high]: [f32; 2], channel: Channel) -> ShadingKind {
        let color = Arc::new(Ramp {
            stops: Arc::clone(&self.stops),
            spread: self.spread,
            mixing: self.mixing,
            channel,
        });
        let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let between = |a: Point, b: Point, t: f32| Point::new(mix(a.x, b.x, t), mix(a.y, b.y, t));
        match self.line {
            Line::Linear { start, end } => ShadingKind::Axial {
                start: between(start, end, low),
                end: between(start, end, high),
                domain: [low, high],
                extend_start: true,
                extend_end: true,
                color,
            },
            Line::Radial {
                start,
                start_radius,
                end,
                end_radius,
            } => ShadingKind::Radial {
                start: between(start, end, low),
                start_radius: mix(start_radius, end_radius, low).max(0.0),
                end: between(start, end, high),
                end_radius: mix(start_radius, end_radius, high).max(0.0),
                domain: [low, high],
                extend_start: true,
                extend_end: true,
                color,
            },
        }
    }
}

fn same_color(a: &Stop, b: &Stop) -> bool {
    a.color == b.color && a.alpha == b.alpha
}

/// Which part of a stop a [`Ramp`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    Color,
    Alpha,
}

/// The colors of a gradient by position.
struct Ramp {
    stops: Arc<[Stop]>,
    spread: Spread,
    mixing: Mixing,
    channel: Channel,
}

impl Ramp {
    /// Returns the stops around a position and how far it is from the first to the second.
    fn locate(&self, position: f32) -> Option<(Stop, Stop, f32)> {
        let t = match self.spread {
            Spread::Pad => position,
            // The end of a pass belongs to it, so that the last circle or line is not lost.
            Spread::Repeat if position == 1.0 => 1.0,
            Spread::Repeat => position.rem_euclid(1.0),
            Spread::Reflect => 1.0 - (position.rem_euclid(2.0) - 1.0).abs(),
        };
        let next = self.stops.partition_point(|stop| stop.offset <= t);
        let after = self.stops.get(next).or(self.stops.last())?;
        let before = self.stops.get(next.saturating_sub(1))?;
        let distance = after.offset - before.offset;
        let part = if distance > 0.0 {
            ((t - before.offset) / distance).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Some((*before, *after, part))
    }
}

impl ColorFunction for Ramp {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let position = input.first().copied().unwrap_or(0.0);
        let Some((before, after, part)) = self.locate(position) else {
            output.fill(0.0);
            return;
        };
        let mix = |a: f32, b: f32| a + (b - a) * part;
        match self.channel {
            Channel::Alpha => output.fill(mix(before.alpha, after.alpha)),
            Channel::Color => {
                for (out, (a, b)) in output.iter_mut().zip(before.color.iter().zip(after.color)) {
                    *out = match self.mixing {
                        Mixing::Srgb => mix(*a, b),
                        Mixing::Linear => to_srgb(mix(to_linear(*a), to_linear(b))),
                    };
                }
            }
        }
    }
}

/// Turns an sRGB value into an amount of light.
pub(crate) fn to_linear(value: f32) -> f32 {
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// Turns an amount of light into an sRGB value.
pub(crate) fn to_srgb(light: f32) -> f32 {
    if light <= 0.0 {
        0.0
    } else if light >= 1.0 {
        1.0
    } else if light <= 0.003_130_8 {
        light * 12.92
    } else {
        1.055 * light.powf(1.0 / 2.4) - 0.055
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Ramp>();
};

#[cfg(test)]
mod tests {
    use rupdf_display::DisplayList;

    use super::*;

    fn stop(offset: f32, level: f32, alpha: f32) -> Stop {
        Stop {
            offset,
            color: [level; 3],
            alpha,
        }
    }

    fn linear(spread: Spread, stops: &[Stop]) -> Gradient {
        let line = Line::Linear {
            start: Point::new(0.0, 0.0),
            end: Point::new(10.0, 0.0),
        };
        Gradient::new(line, spread, Mixing::Srgb, stops.iter().copied())
    }

    fn painted(gradient: &Gradient) -> DisplayList {
        let area = Rect::new(-15.0, 0.0, 35.0, 10.0);
        let mut out = DisplayList::builder(area);
        gradient.paint(&mut out, Matrix::IDENTITY, area, 0.5);
        out.finish()
    }

    #[test]
    fn a_repeated_gradient_covers_the_area() {
        let list = painted(&linear(
            Spread::Reflect,
            &[stop(0.0, 0.0, 1.0), stop(1.0, 1.0, 1.0)],
        ));
        let events: Vec<&Event> = list.events().collect();
        let [Event::FillShading { shading, alpha, .. }] = events.as_slice() else {
            panic!("expected one shading, got {events:?}");
        };
        assert_eq!(*alpha, 0.5);
        let ShadingKind::Axial {
            start,
            end,
            domain,
            color,
            ..
        } = &shading.kind
        else {
            panic!("expected an axial shading");
        };
        assert_eq!((start.x, end.x, *domain), (-20.0, 40.0, [-2.0, 4.0]));
        let mut out = [0.0; 3];
        for (position, level) in [(-0.25, 0.25), (0.25, 0.25), (1.25, 0.75), (3.0, 1.0)] {
            color.eval(&[position], &mut out);
            assert!((out[0] - level).abs() < 1e-5, "{position}: {out:?}");
        }
    }

    #[test]
    fn transparent_stops_make_a_mask() {
        let list = painted(&linear(
            Spread::Pad,
            &[stop(0.0, 0.0, 0.0), stop(1.0, 1.0, 1.0)],
        ));
        assert!(matches!(
            list.events().collect::<Vec<_>>().as_slice(),
            [
                Event::BeginMask(_),
                Event::FillShading { .. },
                Event::EndMask,
                Event::FillShading { .. },
                Event::PopClip
            ]
        ));
    }

    #[test]
    fn equal_stops_are_one_color() {
        let list = painted(&linear(Spread::Pad, &[stop(0.3, 0.2, 1.0)]));
        assert!(matches!(
            list.events().next(),
            Some(Event::FillPath { paint, .. }) if paint.alpha == 0.5
        ));
        assert!(painted(&linear(Spread::Pad, &[])).is_empty());
    }

    #[test]
    fn repeated_circles_reach_every_corner() {
        let line = Line::Radial {
            start: Point::new(1.0, 0.0),
            start_radius: 0.0,
            end: Point::new(0.0, 0.0),
            end_radius: 5.0,
        };
        let stops = [stop(0.0, 0.0, 1.0), stop(1.0, 1.0, 1.0)];
        let gradient = Gradient::new(line, Spread::Repeat, Mixing::Srgb, stops);
        let [low, high] = gradient.range(Matrix::IDENTITY, Rect::new(-20.0, -20.0, 20.0, 20.0));
        assert_eq!(low, 0.0);
        let center = 1.0 - high;
        let farthest = (20.0 - center)
            .hypot(20.0)
            .max((-20.0 - center).hypot(20.0));
        assert!(5.0 * high >= farthest - 1e-3 && high < 12.0, "{high}");
    }

    #[test]
    fn light_is_mixed_linearly_on_request() {
        for value in [0.0, 0.02, 0.5, 1.0] {
            assert!((to_srgb(to_linear(value)) - value).abs() < 1e-5);
        }
    }
}
