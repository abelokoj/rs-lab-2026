//! Multi-touch gesture recognition and stylus pen-pressure stroke shaping (`E-79`).
//!
//! Recognizes two-finger pinch-zoom with focal anchor, two-finger pan, horizontal single-finger
//! swipe page turns, and converts stylus [`PenSample`] sequences into smooth variable-width ink
//! stroke radii.

use std::collections::BTreeMap;

use rupdf_core::Point;

/// Default horizontal displacement in pixels required to trigger a page-turn swipe.
pub const DEFAULT_SWIPE_THRESHOLD_PX: f32 = 72.0;

/// Lifecycle phase of an individual touch contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TouchPhase {
    /// Finger touched the display surface.
    Started,
    /// Finger moved along the display surface.
    Moved,
    /// Finger lifted cleanly off the display surface.
    Ended,
    /// Touch sequence was interrupted by the operating system.
    Cancelled,
}

/// One touch contact identifier and window/canvas coordinate in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchPoint {
    /// Stable platform contact identifier for this finger while touching.
    pub id: u64,
    /// Horizontal coordinate in pixels.
    pub x: f32,
    /// Vertical coordinate in pixels.
    pub y: f32,
}

impl TouchPoint {
    /// Creates a new touch point.
    #[must_use]
    pub const fn new(id: u64, x: f32, y: f32) -> Self {
        Self { id, x, y }
    }

    /// Converts this contact position into a [`Point`].
    #[must_use]
    pub const fn as_point(self) -> Point {
        Point::new(self.x, self.y)
    }
}

/// One stylus/pen sample carrying position, normalized pressure, and tilt angles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PenSample {
    /// Horizontal position in page or canvas space.
    pub x: f32,
    /// Vertical position in page or canvas space.
    pub y: f32,
    /// Normalized pen pressure in `0.0..=1.0`.
    pub pressure: f32,
    /// Horizontal pen tilt in degrees (`-90.0..=90.0`).
    pub tilt_x: f32,
    /// Vertical pen tilt in degrees (`-90.0..=90.0`).
    pub tilt_y: f32,
}

impl PenSample {
    /// Creates a stylus sample with pressure clamped into `0.0..=1.0`.
    #[must_use]
    pub fn new(x: f32, y: f32, pressure: f32, tilt_x: f32, tilt_y: f32) -> Self {
        let p = if pressure.is_finite() {
            pressure.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let tx = if tilt_x.is_finite() {
            tilt_x.clamp(-90.0, 90.0)
        } else {
            0.0
        };
        let ty = if tilt_y.is_finite() {
            tilt_y.clamp(-90.0, 90.0)
        } else {
            0.0
        };
        Self {
            x,
            y,
            pressure: p,
            tilt_x: tx,
            tilt_y: ty,
        }
    }
}

/// Direction of a single-finger horizontal page-turn swipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SwipeDirection {
    /// Swiped leftward (advances to next page).
    Left,
    /// Swiped rightward (returns to previous page).
    Right,
}

/// High-level semantic gesture emitted by [`GestureRecognizer`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum GestureEvent {
    /// Two-finger pinch magnification anchored at `focal` (`scale_factor > 1.0` zooms in).
    PinchZoom {
        /// Multiplicative zoom delta since the previous touch sample.
        scale_factor: f32,
        /// Midpoint between the two fingers in pixels.
        focal: Point,
    },
    /// Two-finger viewport pan displacement in pixels.
    Pan {
        /// Horizontal finger-midpoint movement in pixels.
        dx: f32,
        /// Vertical finger-midpoint movement in pixels.
        dy: f32,
    },
    /// Single-finger horizontal swipe page turn.
    SwipePage {
        /// Direction of the completed swipe.
        direction: SwipeDirection,
    },
}

/// One vertex along a variable-width pressure-smoothed stylus ink stroke.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StrokeVertex {
    /// Vertex position.
    pub point: Point,
    /// Computed stroke half-width (radius) in points or pixels.
    pub radius: f32,
}

/// Stateful multi-touch gesture recognizer and variable-width stylus stroke shaper (`E-79`).
#[derive(Debug, Clone)]
pub struct GestureRecognizer {
    active_touches: BTreeMap<u64, TouchPoint>,
    swipe_origin: Option<(u64, Point)>,
    had_multitouch: bool,
    prev_two_finger: Option<(Point, f32)>,
    swipe_threshold_px: f32,
    pressure_smoothing: f32,
}

impl Default for GestureRecognizer {
    fn default() -> Self {
        Self {
            active_touches: BTreeMap::new(),
            swipe_origin: None,
            had_multitouch: false,
            prev_two_finger: None,
            swipe_threshold_px: DEFAULT_SWIPE_THRESHOLD_PX,
            pressure_smoothing: 0.35,
        }
    }
}

impl GestureRecognizer {
    /// Creates a new gesture recognizer with standard thresholds.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the horizontal displacement threshold (in pixels) required for swipe page turns.
    #[must_use]
    pub fn with_swipe_threshold(mut self, px: f32) -> Self {
        if px.is_finite() && px >= 12.0 {
            self.swipe_threshold_px = px;
        }
        self
    }

    /// Returns the number of currently active touch contacts.
    #[must_use]
    pub fn active_touch_count(&self) -> usize {
        self.active_touches.len()
    }

    /// Clears all in-flight touch tracking state.
    pub fn reset(&mut self) {
        self.active_touches.clear();
        self.swipe_origin = None;
        self.had_multitouch = false;
        self.prev_two_finger = None;
    }

    /// Feeds one touch event into the recognizer and returns any resulting [`GestureEvent`]s.
    pub fn on_touch(&mut self, phase: TouchPhase, point: TouchPoint) -> Vec<GestureEvent> {
        let mut events = Vec::new();
        match phase {
            TouchPhase::Started => {
                self.active_touches.insert(point.id, point);
                if self.active_touches.len() == 1 && !self.had_multitouch {
                    self.swipe_origin = Some((point.id, point.as_point()));
                } else if self.active_touches.len() >= 2 {
                    self.had_multitouch = true;
                    self.swipe_origin = None;
                    self.prev_two_finger = self.current_two_finger_metrics();
                }
            }
            TouchPhase::Moved => {
                self.active_touches.insert(point.id, point);
                if self.active_touches.len() == 2
                    && let Some((mid, dist)) = self.current_two_finger_metrics()
                {
                    if let Some((prev_mid, prev_dist)) = self.prev_two_finger {
                        if prev_dist > 1.0 && dist > 1.0 {
                            let ratio = dist / prev_dist;
                            if (ratio - 1.0).abs() > 1e-3 {
                                events.push(GestureEvent::PinchZoom {
                                    scale_factor: ratio.clamp(0.25, 4.0),
                                    focal: mid,
                                });
                            }
                        }
                        let dx = mid.x - prev_mid.x;
                        let dy = mid.y - prev_mid.y;
                        if dx.hypot(dy) > 0.25 {
                            events.push(GestureEvent::Pan { dx, dy });
                        }
                    }
                    self.prev_two_finger = Some((mid, dist));
                }
            }
            TouchPhase::Ended => {
                self.active_touches.remove(&point.id);
                if !self.had_multitouch
                    && let Some((origin_id, origin_pt)) = self.swipe_origin.take()
                    && origin_id == point.id
                {
                    let dx = point.x - origin_pt.x;
                    let dy = point.y - origin_pt.y;
                    if dx.abs() >= self.swipe_threshold_px && dx.abs() > dy.abs() * 1.5 {
                        let direction = if dx < 0.0 {
                            SwipeDirection::Left
                        } else {
                            SwipeDirection::Right
                        };
                        events.push(GestureEvent::SwipePage { direction });
                    }
                }
                if self.active_touches.len() < 2 {
                    self.prev_two_finger = None;
                }
                if self.active_touches.is_empty() {
                    self.had_multitouch = false;
                    self.swipe_origin = None;
                }
            }
            TouchPhase::Cancelled => {
                self.active_touches.remove(&point.id);
                self.swipe_origin = None;
                if self.active_touches.len() < 2 {
                    self.prev_two_finger = None;
                }
                if self.active_touches.is_empty() {
                    self.had_multitouch = false;
                }
            }
        }
        events
    }

    /// Maps a normalized stylus `pressure` (`0.0..=1.0`) to a smooth stroke radius relative to
    /// `base_radius` (spanning `0.25 * base_radius` at zero pressure to `2.0 * base_radius` at
    /// maximum pressure).
    #[must_use]
    pub fn pen_pressure_to_radius(&self, pressure: f32, base_radius: f32) -> f32 {
        let base = if base_radius.is_finite() && base_radius > 0.0 {
            base_radius
        } else {
            1.0
        };
        let p = if pressure.is_finite() {
            pressure.clamp(0.0, 1.0)
        } else {
            0.5
        };
        // Smooth Hermite curve (`3p^2 - 2p^3`) blended with linear response for natural taper.
        let smooth = p * p * (3.0 - 2.0 * p);
        let shaped = 0.5 * p + 0.5 * smooth;
        base * (0.25 + 1.75 * shaped)
    }

    /// Converts a sequence of stylus [`PenSample`] values into smoothed variable-width
    /// [`StrokeVertex`] radii, incorporating gentle tilt broadening and exponential pressure
    /// filtering.
    #[must_use]
    pub fn pen_stroke_to_vertices(
        &self,
        samples: &[PenSample],
        base_radius: f32,
    ) -> Vec<StrokeVertex> {
        let mut out = Vec::with_capacity(samples.len());
        let alpha = self.pressure_smoothing.clamp(0.05, 1.0);
        let mut smoothed_pressure: Option<f32> = None;

        for sample in samples {
            let clamped_p = if sample.pressure.is_finite() {
                sample.pressure.clamp(0.0, 1.0)
            } else {
                0.5
            };
            let current_p = match smoothed_pressure {
                None => clamped_p,
                Some(prev) => prev + alpha * (clamped_p - prev),
            };
            smoothed_pressure = Some(current_p);

            let tilt_mag = sample.tilt_x.hypot(sample.tilt_y).clamp(0.0, 90.0);
            // Tilted nibs widen slightly up to +25% at extreme angles.
            let tilt_scale = 1.0 + 0.25 * (tilt_mag / 90.0);
            let radius = self.pen_pressure_to_radius(current_p, base_radius) * tilt_scale;
            out.push(StrokeVertex {
                point: Point::new(sample.x, sample.y),
                radius,
            });
        }
        out
    }

    fn current_two_finger_metrics(&self) -> Option<(Point, f32)> {
        let mut iter = self.active_touches.values();
        let a = iter.next()?;
        let b = iter.next()?;
        let mid = Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
        let dist = (b.x - a.x).hypot(b.y - a.y);
        Some((mid, dist))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_pinch_zoom_pan_and_horizontal_swipe() {
        let mut rec = GestureRecognizer::new();

        // Start two touches 100 px apart centered at (200, 300).
        assert!(
            rec.on_touch(TouchPhase::Started, TouchPoint::new(1, 150.0, 300.0))
                .is_empty()
        );
        assert!(
            rec.on_touch(TouchPhase::Started, TouchPoint::new(2, 250.0, 300.0))
                .is_empty()
        );
        assert_eq!(rec.active_touch_count(), 2);

        // Spread fingers to 150 px apart while shifting midpoint right by +10 px.
        let _ = rec.on_touch(TouchPhase::Moved, TouchPoint::new(1, 135.0, 300.0));
        let events = rec.on_touch(TouchPhase::Moved, TouchPoint::new(2, 285.0, 300.0));
        let pinch = events.iter().find_map(|ev| match *ev {
            GestureEvent::PinchZoom {
                scale_factor,
                focal,
            } => Some((scale_factor, focal)),
            _ => None,
        });
        assert!(pinch.is_some());
        let (scale, focal) = pinch.expect("pinch event");
        assert!(scale > 1.0);
        assert!((focal.x - 210.0).abs() < 1e-3);

        // Release both fingers -> no spurious swipe after multitouch.
        assert!(
            rec.on_touch(TouchPhase::Ended, TouchPoint::new(1, 135.0, 300.0))
                .is_empty()
        );
        assert!(
            rec.on_touch(TouchPhase::Ended, TouchPoint::new(2, 285.0, 300.0))
                .is_empty()
        );

        // Single-finger left swipe -> SwipePage::Left.
        assert!(
            rec.on_touch(TouchPhase::Started, TouchPoint::new(3, 300.0, 200.0))
                .is_empty()
        );
        let swipe = rec.on_touch(TouchPhase::Ended, TouchPoint::new(3, 180.0, 205.0));
        assert_eq!(
            swipe,
            vec![GestureEvent::SwipePage {
                direction: SwipeDirection::Left
            }]
        );
    }

    #[test]
    fn converts_pen_pressure_into_monotonic_variable_width_radii() {
        let rec = GestureRecognizer::new();
        let samples = [
            PenSample::new(0.0, 0.0, 0.0, 0.0, 0.0),
            PenSample::new(10.0, 0.0, 0.5, 0.0, 0.0),
            PenSample::new(20.0, 0.0, 1.0, 0.0, 0.0),
        ];
        let verts = rec.pen_stroke_to_vertices(&samples, 2.0);
        assert_eq!(verts.len(), 3);
        assert!(verts[0].radius < verts[1].radius);
        assert!(verts[1].radius < verts[2].radius);
        assert!(verts[0].radius >= 0.49);
        assert!(verts[2].radius <= 4.01);
    }
}
