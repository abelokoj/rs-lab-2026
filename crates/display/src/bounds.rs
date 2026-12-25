//! The area each event can touch.

use rupdf_core::Rect;

use crate::{Device, DeviceError, Event, StrokeStyle};

/// Returns the common part of two areas, keeping lines and points; invalid if they are apart.
pub(crate) fn overlap(a: Rect, b: Rect) -> Rect {
    let common = Rect {
        x0: a.x0.max(b.x0),
        y0: a.y0.max(b.y0),
        x1: a.x1.min(b.x1),
        y1: a.y1.min(b.y1),
    };
    if common.is_valid() {
        common
    } else {
        Rect::INVALID
    }
}

fn grown(area: Rect, style: &StrokeStyle) -> Rect {
    let reach = style.reach();
    area.inset(-reach, -reach)
}

impl Event {
    /// Returns the area this event alone can touch, in page space, ignoring clips.
    ///
    /// Events that draw nothing themselves return [`Rect::INVALID`].
    #[must_use]
    pub fn bounds(&self) -> Rect {
        let unit = Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 1.0,
            y1: 1.0,
        };
        match self {
            Self::FillPath {
                path, transform, ..
            }
            | Self::ClipPath {
                path, transform, ..
            } => transform.transform_rect(path.bounds()),
            Self::StrokePath {
                path,
                style,
                transform,
                ..
            }
            | Self::ClipStrokePath {
                path,
                style,
                transform,
            } => transform.transform_rect(grown(path.bounds(), style)),
            Self::FillText {
                text, transform, ..
            }
            | Self::ClipText { text, transform }
            | Self::IgnoreText { text, transform } => transform.transform_rect(text.bounds()),
            Self::StrokeText {
                text,
                style,
                transform,
                ..
            }
            | Self::ClipStrokeText {
                text,
                style,
                transform,
            } => transform.transform_rect(grown(text.bounds(), style)),
            Self::FillShading {
                shading, transform, ..
            } => transform.transform_rect(shading.bounds()),
            Self::FillImage { transform, .. }
            | Self::FillStencil { transform, .. }
            | Self::ClipStencil { transform, .. } => transform.transform_rect(unit),
            Self::BeginMask(mask) => mask.transform.transform_rect(mask.area),
            Self::BeginGroup(group) => group.transform.transform_rect(group.area),
            Self::BeginTile(tile) => tile.transform.transform_rect(tile.area),
            _ => Rect::INVALID,
        }
    }
}

/// What an open painting scope restores when it ends.
#[derive(Debug, Clone, Copy)]
struct Scope {
    clip: Rect,
    /// Inside a mask or pattern cell, which are not painted directly.
    hidden: bool,
    /// Inside a pattern cell, whose copies appear elsewhere.
    repeated: bool,
}

/// Follows clips through a balanced series of events.
#[derive(Debug, Clone)]
pub(crate) struct ClipTracker {
    scopes: Vec<Scope>,
    current: Scope,
}

/// The visible extent of one event.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Extent {
    /// Area the event can touch, after clipping.
    pub(crate) area: Rect,
    /// Whether the event paints on the page itself, not on a mask or pattern cell.
    pub(crate) paints: bool,
}

impl ClipTracker {
    pub(crate) const fn new() -> Self {
        Self {
            scopes: Vec::new(),
            current: Scope {
                clip: Rect::INFINITE,
                hidden: false,
                repeated: false,
            },
        }
    }

    /// Takes the next event and returns its visible extent.
    pub(crate) fn accept(&mut self, event: &Event) -> Extent {
        let area = if self.current.repeated {
            Rect::INFINITE
        } else {
            overlap(event.bounds(), self.current.clip)
        };
        let mut paints = false;
        match event {
            Event::FillPath { .. }
            | Event::StrokePath { .. }
            | Event::FillText { .. }
            | Event::StrokeText { .. }
            | Event::FillShading { .. }
            | Event::FillImage { .. }
            | Event::FillStencil { .. } => paints = !self.current.hidden,
            Event::ClipPath { .. }
            | Event::ClipStrokePath { .. }
            | Event::ClipText { .. }
            | Event::ClipStrokeText { .. }
            | Event::ClipStencil { .. }
            | Event::BeginGroup(_) => {
                self.scopes.push(self.current);
                self.current.clip = area;
            }
            Event::BeginMask(_) => {
                self.scopes.push(self.current);
                self.current = Scope {
                    clip: area,
                    hidden: true,
                    repeated: self.current.repeated,
                };
            }
            // The mask becomes a clip with the same area.
            Event::EndMask => {
                self.current.hidden = self.scopes.last().is_some_and(|outer| outer.hidden);
            }
            Event::BeginTile(_) => {
                paints = !self.current.hidden;
                self.scopes.push(self.current);
                self.current = Scope {
                    clip: Rect::INFINITE,
                    hidden: true,
                    repeated: true,
                };
            }
            Event::PopClip | Event::EndGroup | Event::EndTile => {
                if let Some(outer) = self.scopes.pop() {
                    self.current = outer;
                }
            }
            _ => {}
        }
        Extent { area, paints }
    }
}

/// Measures the area that a page paints.
#[derive(Debug, Clone)]
pub struct BoundsDevice {
    tracker: ClipTracker,
    area: Rect,
}

impl Default for BoundsDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl BoundsDevice {
    /// Creates a device that has seen no events.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tracker: ClipTracker::new(),
            area: Rect::INVALID,
        }
    }

    /// Returns the painted area in page space, or [`Rect::INVALID`] if nothing was painted.
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.area
    }
}

impl Device for BoundsDevice {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        let extent = self.tracker.accept(event);
        if extent.paints {
            self.area = self.area.enclose(extent.area);
        }
        Ok(())
    }
}

/// Returns whether two areas touch, allowing a margin on every side.
pub(crate) fn touches(a: Rect, b: Rect, margin: f32) -> bool {
    overlap(a, b.inset(-margin, -margin)).is_valid()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::{Matrix, Path};

    use super::*;
    use crate::{FillRule, Paint, Tile};

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect { x0, y0, x1, y1 }
    }

    fn path(area: Rect) -> Arc<Path> {
        let mut path = Path::new();
        path.rect(area);
        Arc::new(path)
    }

    fn fill(area: Rect) -> Event {
        Event::FillPath {
            path: path(area),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        }
    }

    fn clip(area: Rect) -> Event {
        Event::ClipPath {
            path: path(area),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
        }
    }

    fn measure(events: &[Event]) -> Rect {
        let mut device = BoundsDevice::new();
        for event in events {
            device.event(event).expect("measuring cannot fail");
        }
        device.area()
    }

    #[test]
    fn clips_limit_the_painted_area_until_popped() {
        let page = rect(0.0, 0.0, 100.0, 100.0);
        let small = rect(10.0, 10.0, 20.0, 20.0);
        assert_eq!(measure(&[clip(small), fill(page), Event::PopClip]), small);
        assert_eq!(measure(&[clip(small), Event::PopClip, fill(page)]), page);
        assert_eq!(measure(&[clip(small), Event::PopClip]), Rect::INVALID);
    }

    #[test]
    fn a_pattern_covers_its_area_not_its_cell() {
        let area = rect(0.0, 0.0, 50.0, 50.0);
        let tile = Tile {
            area,
            cell: rect(0.0, 0.0, 5.0, 5.0),
            x_step: 5.0,
            y_step: 5.0,
            transform: Matrix::IDENTITY,
            id: 0,
        };
        let events = [
            Event::BeginTile(Arc::new(tile)),
            fill(rect(-500.0, 0.0, 500.0, 5.0)),
            Event::EndTile,
        ];
        assert_eq!(measure(&events), area);
    }

    #[test]
    fn lines_without_area_still_touch() {
        let line = rect(0.0, 5.0, 10.0, 5.0);
        assert!(touches(line, rect(2.0, 0.0, 4.0, 10.0), 0.0));
        assert!(!touches(line, rect(20.0, 0.0, 24.0, 10.0), 1.0));
    }
}
