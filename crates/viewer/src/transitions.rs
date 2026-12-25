//! All 11 ISO 32000-2 Table 162 PDF presentation page transitions plus `Replace`.
//!
//! Supported styles: `Split`, `Blinds`, `Box`, `Wipe`, `Dissolve`, `Glitter`, `Fly`, `Push`,
//! `Cover`, `Uncover`, `Fade`, and `Replace`, honoring duration (`/D`), dimension (`/Dm`),
//! motion (`/M`), direction (`/Di`), scale (`/SS`), opaque flag (`/B`), and auto-advance (`/Dur`).

use std::sync::Arc;

use rupdf_pdf::content::{
    Presentation, Transition as PdfTransition, TransitionAxis, TransitionMotion, TransitionStyle,
};

/// Default number of strips for `Blinds` transitions.
const BLINDS_STRIP_COUNT: u32 = 8;

/// Tightly packed RGBA8 image frame used for transition compositing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row-major RGBA8 bytes (`width * height * 4`).
    pub pixels: Arc<[u8]>,
}

impl RgbaFrame {
    /// Creates an RGBA8 frame, returning `None` if `pixels.len()` does not match `width * height * 4`.
    #[must_use]
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Option<Self> {
        let expected = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if pixels.len() != expected {
            return None;
        }
        Some(Self {
            width,
            height,
            pixels: Arc::from(pixels),
        })
    }

    /// Creates a solid-color RGBA8 frame.
    #[must_use]
    pub fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Self {
        let count = (width as usize).saturating_mul(height as usize);
        let mut pixels = Vec::with_capacity(count.saturating_mul(4));
        for _ in 0..count {
            pixels.extend_from_slice(&rgba);
        }
        Self {
            width,
            height,
            pixels: Arc::from(pixels),
        }
    }

    /// Samples pixel `(x, y)` clamped safely within bounds.
    #[inline]
    fn sample(&self, x: i32, y: i32) -> [u8; 4] {
        if self.width == 0 || self.height == 0 {
            return [0, 0, 0, 255];
        }
        let cx = x.clamp(0, self.width as i32 - 1) as usize;
        let cy = y.clamp(0, self.height as i32 - 1) as usize;
        let idx = (cy * self.width as usize + cx) * 4;
        [
            self.pixels[idx],
            self.pixels[idx + 1],
            self.pixels[idx + 2],
            self.pixels[idx + 3],
        ]
    }
}

/// Parameters controlling one PDF page transition animation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransitionSpec {
    /// Transition style (`Split`, `Blinds`, `Box`, `Wipe`, `Dissolve`, `Glitter`, `Replace`,
    /// `Fly`, `Push`, `Cover`, `Uncover`, `Fade`).
    pub style: TransitionStyle,
    /// Duration in seconds (`<= 0.0` switches instantly).
    pub duration: f32,
    /// Line orientation for `Split` and `Blinds` (`/Dm`).
    pub axis: TransitionAxis,
    /// Motion direction for `Split`, `Box`, and `Fly` (`/M`).
    pub motion: TransitionMotion,
    /// Angle in degrees (`0`, `90`, `180`, `270`, `315`), or `None` for center-scaling `Fly`.
    pub direction: Option<f32>,
    /// Starting or ending scale factor for `Fly` (`/SS`).
    pub scale: f32,
    /// Whether `Fly` treats the moving area as opaque (`/B`).
    pub is_opaque: bool,
    /// Number of strips for `Blinds`.
    pub strips: u32,
}

impl Default for TransitionSpec {
    fn default() -> Self {
        Self {
            style: TransitionStyle::Replace,
            duration: 1.0,
            axis: TransitionAxis::Horizontal,
            motion: TransitionMotion::Inward,
            direction: Some(0.0),
            scale: 1.0,
            is_opaque: false,
            strips: BLINDS_STRIP_COUNT,
        }
    }
}

impl From<PdfTransition> for TransitionSpec {
    fn from(value: PdfTransition) -> Self {
        Self {
            style: value.style,
            duration: value.duration.max(0.0),
            axis: value.axis,
            motion: value.motion,
            direction: value.direction,
            scale: value.scale.clamp(0.05, 4.0),
            is_opaque: value.is_opaque,
            strips: BLINDS_STRIP_COUNT,
        }
    }
}

/// Live presentation transition & auto-advance timer state.
#[derive(Debug, Clone)]
pub struct TransitionState {
    from: Option<RgbaFrame>,
    to: Option<RgbaFrame>,
    spec: TransitionSpec,
    elapsed: f32,
    active: bool,
    /// Remaining seconds before auto-advancing to the next slide (`/Dur`), if configured.
    auto_advance_remaining: Option<f32>,
}

impl Default for TransitionState {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            spec: TransitionSpec::default(),
            elapsed: 0.0,
            active: false,
            auto_advance_remaining: None,
        }
    }
}

impl TransitionState {
    /// Creates an idle transition state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a transition from `from` to `to` using `presentation`.
    pub fn start(&mut self, from: RgbaFrame, to: RgbaFrame, presentation: Presentation) {
        let spec = presentation
            .transition
            .map(TransitionSpec::from)
            .unwrap_or_default();
        self.auto_advance_remaining = presentation.display_time;
        if spec.style == TransitionStyle::Replace || spec.duration <= 0.0 {
            self.from = None;
            self.to = Some(to);
            self.spec = spec;
            self.elapsed = spec.duration;
            self.active = false;
            return;
        }
        self.from = Some(from);
        self.to = Some(to);
        self.spec = spec;
        self.elapsed = 0.0;
        self.active = true;
    }

    /// Returns whether a transition animation is currently running.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Returns the normalized animation progress in `0.0..=1.0`.
    #[must_use]
    pub fn progress(&self) -> f32 {
        if !self.active || self.spec.duration <= 0.0 {
            return 1.0;
        }
        (self.elapsed / self.spec.duration).clamp(0.0, 1.0)
    }

    /// Advances the transition clock and presentation auto-advance timer by `dt_secs`.
    ///
    /// Returns `true` when the page's `/Dur` auto-advance timer has expired and the viewer should
    /// advance to the next slide.
    pub fn tick(&mut self, dt_secs: f32) -> bool {
        let dt = dt_secs.max(0.0);
        if self.active {
            self.elapsed += dt;
            if self.elapsed >= self.spec.duration {
                self.elapsed = self.spec.duration;
                self.active = false;
            }
            return false;
        }
        if let Some(remaining) = &mut self.auto_advance_remaining {
            *remaining -= dt;
            if *remaining <= 0.0 {
                self.auto_advance_remaining = None;
                return true;
            }
        }
        false
    }

    /// Composites the current transition frame into an RGBA8 buffer, or returns `None` when no
    /// transition frames are loaded.
    #[must_use]
    pub fn current_frame(&self) -> Option<RgbaFrame> {
        let to = self.to.as_ref()?;
        if !self.active {
            return Some(to.clone());
        }
        let from = self.from.as_ref()?;
        Some(composite_transition(from, to, self.spec, self.progress()))
    }

    /// Cancels any active animation and auto-advance timer.
    pub fn reset(&mut self) {
        self.from = None;
        self.to = None;
        self.active = false;
        self.elapsed = 0.0;
        self.auto_advance_remaining = None;
    }
}

/// Composites `from` and `to` at normalized progress `t` (`0.0..=1.0`) for all 11 ISO 32000-2
/// Table 162 transition styles plus `Replace`.
#[must_use]
pub fn composite_transition(
    from: &RgbaFrame,
    to: &RgbaFrame,
    spec: TransitionSpec,
    progress: f32,
) -> RgbaFrame {
    let t = if progress.is_nan() {
        0.0
    } else {
        progress.clamp(0.0, 1.0)
    };
    let width = to.width;
    let height = to.height;
    if width == 0 || height == 0 {
        return to.clone();
    }
    if t <= 0.0 && from.width == width && from.height == height {
        return from.clone();
    }
    if t >= 1.0 || spec.style == TransitionStyle::Replace {
        return to.clone();
    }

    let w = width as i32;
    let h = height as i32;
    let wf = width as f32;
    let hf = height as f32;
    let mut out = vec![0_u8; (width as usize) * (height as usize) * 4];

    let sample_from = |x: i32, y: i32| -> [u8; 4] {
        if from.width == width && from.height == height {
            from.sample(x, y)
        } else {
            let sx = ((x as f32 / wf) * from.width as f32) as i32;
            let sy = ((y as f32 / hf) * from.height as f32) as i32;
            from.sample(sx, sy)
        }
    };

    let angle = normalize_angle(spec.direction.unwrap_or(0.0));

    for y in 0..h {
        let yn = (y as f32 + 0.5) / hf;
        for x in 0..w {
            let xn = (x as f32 + 0.5) / wf;
            let pixel = match spec.style {
                TransitionStyle::Replace => to.sample(x, y),
                TransitionStyle::Fade => blend_rgba(sample_from(x, y), to.sample(x, y), t),
                TransitionStyle::Split => {
                    let coord = match spec.axis {
                        TransitionAxis::Horizontal => yn,
                        TransitionAxis::Vertical => xn,
                    };
                    let dist_from_center = (coord - 0.5).abs() * 2.0; // 0 at center, 1 at edges
                    let show_new = match spec.motion {
                        TransitionMotion::Outward => dist_from_center <= t,
                        TransitionMotion::Inward => dist_from_center >= 1.0 - t,
                    };
                    if show_new {
                        to.sample(x, y)
                    } else {
                        sample_from(x, y)
                    }
                }
                TransitionStyle::Blinds => {
                    let strips = spec.strips.max(1) as f32;
                    let coord = match spec.axis {
                        TransitionAxis::Horizontal => yn,
                        TransitionAxis::Vertical => xn,
                    };
                    let frac = (coord * strips).fract();
                    if frac <= t {
                        to.sample(x, y)
                    } else {
                        sample_from(x, y)
                    }
                }
                TransitionStyle::Box => {
                    let dist = ((xn - 0.5).abs() * 2.0).max((yn - 0.5).abs() * 2.0);
                    let show_new = match spec.motion {
                        TransitionMotion::Outward => dist <= t,
                        TransitionMotion::Inward => dist >= 1.0 - t,
                    };
                    if show_new {
                        to.sample(x, y)
                    } else {
                        sample_from(x, y)
                    }
                }
                TransitionStyle::Wipe => {
                    let sweep = directional_progress(xn, yn, angle);
                    if sweep <= t {
                        to.sample(x, y)
                    } else {
                        sample_from(x, y)
                    }
                }
                TransitionStyle::Dissolve => {
                    let threshold = pixel_hash_unit(x as u32, y as u32);
                    // Blend smoothly over a narrow 15% transition band for crisp anti-aliased dissolve.
                    let local = ((t * 1.15 - threshold) / 0.15).clamp(0.0, 1.0);
                    blend_rgba(sample_from(x, y), to.sample(x, y), local)
                }
                TransitionStyle::Glitter => {
                    let sweep = directional_progress(xn, yn, angle);
                    let jitter = pixel_hash_unit((x as u32) / 4, (y as u32) / 4);
                    let band = 0.2;
                    let frontier = t * (1.0 + band);
                    if sweep + jitter * band <= frontier {
                        to.sample(x, y)
                    } else {
                        sample_from(x, y)
                    }
                }
                TransitionStyle::Push => {
                    let (dx, dy) = slide_vector(angle, wf, hf);
                    let ox = (dx * t).round() as i32;
                    let oy = (dy * t).round() as i32;
                    let new_src_x = x - ox + dx.round() as i32;
                    let new_src_y = y - oy + dy.round() as i32;
                    if (0..w).contains(&new_src_x) && (0..h).contains(&new_src_y) {
                        to.sample(new_src_x, new_src_y)
                    } else {
                        sample_from(x - ox, y - oy)
                    }
                }
                TransitionStyle::Cover => {
                    let (dx, dy) = slide_vector(angle, wf, hf);
                    let sx = x + ((1.0 - t) * dx).round() as i32;
                    let sy = y + ((1.0 - t) * dy).round() as i32;
                    if (0..w).contains(&sx) && (0..h).contains(&sy) {
                        to.sample(sx, sy)
                    } else {
                        sample_from(x, y)
                    }
                }
                TransitionStyle::Uncover => {
                    let (dx, dy) = slide_vector(angle, wf, hf);
                    let sx = x - (t * dx).round() as i32;
                    let sy = y - (t * dy).round() as i32;
                    if (0..w).contains(&sx) && (0..h).contains(&sy) {
                        sample_from(sx, sy)
                    } else {
                        to.sample(x, y)
                    }
                }
                TransitionStyle::Fly => {
                    composite_fly_pixel(x, y, w, h, t, spec, angle, &sample_from, to)
                }
            };
            let idx = (y as usize * width as usize + x as usize) * 4;
            out[idx..idx + 4].copy_from_slice(&pixel);
        }
    }

    RgbaFrame {
        width,
        height,
        pixels: Arc::from(out),
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_fly_pixel(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    t: f32,
    spec: TransitionSpec,
    angle: i32,
    sample_from: &impl Fn(i32, i32) -> [u8; 4],
    to: &RgbaFrame,
) -> [u8; 4] {
    let wf = w as f32;
    let hf = h as f32;
    let start_scale = spec.scale.clamp(0.05, 4.0);
    let current_scale = match spec.motion {
        TransitionMotion::Inward => start_scale + (1.0 - start_scale) * t,
        TransitionMotion::Outward => 1.0 + (start_scale - 1.0) * t,
    };
    let (offset_x, offset_y) = if spec.direction.is_none() {
        (0.0, 0.0)
    } else {
        let (dx, dy) = slide_vector(angle, wf, hf);
        match spec.motion {
            TransitionMotion::Inward => ((1.0 - t) * dx, (1.0 - t) * dy),
            TransitionMotion::Outward => (-t * dx, -t * dy),
        }
    };
    let cx = wf * 0.5;
    let cy = hf * 0.5;
    let src_x = ((x as f32 + offset_x - cx) / current_scale + cx).round() as i32;
    let src_y = ((y as f32 + offset_y - cy) / current_scale + cy).round() as i32;
    let in_bounds = (0..w).contains(&src_x) && (0..h).contains(&src_y);

    match spec.motion {
        TransitionMotion::Inward => {
            if in_bounds {
                let fg = to.sample(src_x, src_y);
                if spec.is_opaque {
                    fg
                } else {
                    blend_rgba(sample_from(x, y), fg, t)
                }
            } else {
                sample_from(x, y)
            }
        }
        TransitionMotion::Outward => {
            if in_bounds {
                let fg = sample_from(src_x, src_y);
                if spec.is_opaque {
                    fg
                } else {
                    blend_rgba(to.sample(x, y), fg, 1.0 - t)
                }
            } else {
                to.sample(x, y)
            }
        }
    }
}

/// Normalizes a PDF `/Di` angle to the nearest canonical angle (`0`, `90`, `180`, `270`, `315`).
fn normalize_angle(degrees: f32) -> i32 {
    let wrapped = degrees.rem_euclid(360.0);
    if (wrapped - 315.0).abs() <= 22.5 {
        315
    } else if (wrapped - 270.0).abs() <= 45.0 {
        270
    } else if (wrapped - 180.0).abs() <= 45.0 {
        180
    } else if (wrapped - 90.0).abs() <= 45.0 {
        90
    } else {
        0
    }
}

/// Maps `(xn, yn)` in `[0, 1]^2` to a monotonic sweep coordinate in `[0, 1]` along `angle`.
///
/// ISO 32000-2 Table 162 angles: `0°` = left to right, `90°` = bottom to top, `180°` = right to
/// left, `270°` = top to bottom, `315°` = top-left to bottom-right.
fn directional_progress(xn: f32, yn: f32, angle: i32) -> f32 {
    match angle {
        90 => 1.0 - yn,
        180 => 1.0 - xn,
        270 => yn,
        315 => (xn + yn) * 0.5,
        _ => xn,
    }
}

/// Displacement vector `(dx, dy)` in screen pixels (y down) for a full slide along `angle`.
fn slide_vector(angle: i32, width: f32, height: f32) -> (f32, f32) {
    match angle {
        90 => (0.0, -height),
        180 => (-width, 0.0),
        270 => (0.0, height),
        315 => (width, height),
        _ => (width, 0.0),
    }
}

/// Linearly blends two RGBA8 pixels with factor `t` in `0.0..=1.0`.
#[inline]
fn blend_rgba(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let inv = 1.0 - t;
    [
        (f32::from(a[0]) * inv + f32::from(b[0]) * t + 0.5) as u8,
        (f32::from(a[1]) * inv + f32::from(b[1]) * t + 0.5) as u8,
        (f32::from(a[2]) * inv + f32::from(b[2]) * t + 0.5) as u8,
        (f32::from(a[3]) * inv + f32::from(b[3]) * t + 0.5) as u8,
    ]
}

/// Deterministic spatial hash in `[0.0, 1.0)` for `Dissolve` and `Glitter`.
#[inline]
fn pixel_hash_unit(x: u32, y: u32) -> f32 {
    let mut n = x
        .wrapping_mul(374_761_393)
        .wrapping_add(y.wrapping_mul(668_265_263));
    n = (n ^ (n >> 13)).wrapping_mul(1_274_126_177);
    n ^= n >> 16;
    (n & 0xFFFF) as f32 / 65_536.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_STYLES: [TransitionStyle; 12] = [
        TransitionStyle::Split,
        TransitionStyle::Blinds,
        TransitionStyle::Box,
        TransitionStyle::Wipe,
        TransitionStyle::Dissolve,
        TransitionStyle::Glitter,
        TransitionStyle::Replace,
        TransitionStyle::Fly,
        TransitionStyle::Push,
        TransitionStyle::Cover,
        TransitionStyle::Uncover,
        TransitionStyle::Fade,
    ];

    #[test]
    fn all_11_transitions_plus_replace_have_exact_endpoints_and_mixed_midpoints() {
        let from = RgbaFrame::solid(32, 32, [20, 40, 200, 255]);
        let to = RgbaFrame::solid(32, 32, [220, 180, 30, 255]);

        for style in ALL_STYLES {
            let spec = TransitionSpec {
                style,
                duration: 1.0,
                axis: TransitionAxis::Horizontal,
                motion: TransitionMotion::Outward,
                direction: Some(0.0),
                scale: 0.5,
                is_opaque: true,
                strips: 4,
            };

            let start = composite_transition(&from, &to, spec, 0.0);
            assert_eq!(start, from, "start frame mismatch for {style:?}");

            let end = composite_transition(&from, &to, spec, 1.0);
            assert_eq!(end, to, "end frame mismatch for {style:?}");

            let mid = composite_transition(&from, &to, spec, 0.5);
            if style == TransitionStyle::Replace {
                assert_eq!(mid, to);
            } else {
                assert_ne!(mid, from, "midpoint stayed at from for {style:?}");
                assert_ne!(mid, to, "midpoint jumped to end for {style:?}");
            }
        }
    }

    #[test]
    fn transition_state_advances_and_triggers_auto_advance_timer() {
        let from = RgbaFrame::solid(8, 8, [0, 0, 0, 255]);
        let to = RgbaFrame::solid(8, 8, [255, 255, 255, 255]);
        let mut pres = Presentation::default();
        pres.display_time = Some(2.0);
        let tr = TransitionSpec {
            style: TransitionStyle::Fade,
            duration: 0.5,
            ..TransitionSpec::default()
        };
        let mut state = TransitionState::new();
        state.from = Some(from);
        state.to = Some(to.clone());
        state.spec = tr;
        state.active = true;
        state.auto_advance_remaining = pres.display_time;

        assert!(!state.tick(0.25));
        assert!(state.is_active());
        assert!((state.progress() - 0.5).abs() < 1e-4);

        assert!(!state.tick(0.30));
        assert!(!state.is_active());
        assert_eq!(state.current_frame(), Some(to));

        assert!(!state.tick(1.5));
        assert!(state.tick(0.6)); // total 2.1s > 2.0s display_time
    }

    #[test]
    fn wipe_and_glitter_honor_all_angles() {
        let from = RgbaFrame::solid(16, 16, [0, 0, 0, 255]);
        let to = RgbaFrame::solid(16, 16, [255, 255, 255, 255]);
        for angle in [0.0, 90.0, 180.0, 270.0, 315.0] {
            let wipe = TransitionSpec {
                style: TransitionStyle::Wipe,
                direction: Some(angle),
                ..TransitionSpec::default()
            };
            let mid = composite_transition(&from, &to, wipe, 0.5);
            assert_ne!(mid, from);
            assert_ne!(mid, to);

            let glitter = TransitionSpec {
                style: TransitionStyle::Glitter,
                direction: Some(angle),
                ..TransitionSpec::default()
            };
            let gmid = composite_transition(&from, &to, glitter, 0.5);
            assert_ne!(gmid, from);
            assert_ne!(gmid, to);
        }
    }
}
