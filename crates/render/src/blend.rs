//! The 16 blend modes (ISO 32000-2, 11.3.5).

use rupdf_color::{ColorSpace, ColorSpaceKind, IccSpace};
use rupdf_display::BlendMode;

/// Whether larger values of a process color are lighter or darker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Polarity {
    Additive,
    Subtractive,
}

impl Polarity {
    /// Returns `None` for spaces in which pages cannot be drawn.
    pub(crate) fn of(space: &ColorSpace) -> Option<Self> {
        match space.kind() {
            ColorSpaceKind::Gray
            | ColorSpaceKind::Rgb
            | ColorSpaceKind::Bgr
            | ColorSpaceKind::CalGray
            | ColorSpaceKind::CalRgb => Some(Self::Additive),
            ColorSpaceKind::Cmyk => Some(Self::Subtractive),
            ColorSpaceKind::Icc => match space.icc_profile()?.space() {
                IccSpace::Gray | IccSpace::Rgb => Some(Self::Additive),
                IccSpace::Cmyk | IccSpace::Cmy => Some(Self::Subtractive),
                _ => None,
            },
            _ => None,
        }
    }

    /// The value of unprinted paper.
    pub(crate) const fn paper(self) -> f32 {
        match self {
            Self::Additive => 1.0,
            Self::Subtractive => 0.0,
        }
    }

    /// The brightness of a color, from 0 to 1.
    pub(crate) fn luminosity(self, color: &[f32]) -> f32 {
        match (self, color) {
            (Self::Additive, [r, g, b]) => luminance([*r, *g, *b]),
            (Self::Subtractive, [c, m, y, rest @ ..]) => {
                let black = rest.first().copied().unwrap_or(0.0);
                (1.0 - luminance([*c, *m, *y]) - black).max(0.0)
            }
            (Self::Additive, _) => color.first().copied().unwrap_or(0.0),
            (Self::Subtractive, _) => 1.0 - color.first().copied().unwrap_or(0.0),
        }
    }
}

/// Blends whole colors: `process` components of the given polarity, then spot colors.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Blender {
    pub(crate) mode: BlendMode,
    pub(crate) polarity: Polarity,
    pub(crate) process: usize,
}

impl Blender {
    /// Blends `source` with `backdrop`. All slices have the same length.
    pub(crate) fn blend(&self, backdrop: &[f32], source: &[f32], out: &mut [f32]) {
        if self.mode == BlendMode::Normal {
            out.copy_from_slice(source);
            return;
        }
        let (process, spots) = out.split_at_mut(self.process);
        let (process_backdrop, spot_backdrop) = backdrop.split_at(self.process);
        let (process_source, spot_source) = source.split_at(self.process);
        if self.mode.is_separable() {
            for ((o, b), s) in process.iter_mut().zip(process_backdrop).zip(process_source) {
                *o = match self.polarity {
                    Polarity::Additive => separable(self.mode, *b, *s),
                    Polarity::Subtractive => 1.0 - separable(self.mode, 1.0 - b, 1.0 - s),
                };
            }
        } else {
            self.inseparable(process_backdrop, process_source, process);
        }
        // Spot colors only take modes that keep white paper white (11.7.4.2).
        let is_normal = !self.mode.is_separable()
            || matches!(self.mode, BlendMode::Difference | BlendMode::Exclusion);
        for ((o, b), s) in spots.iter_mut().zip(spot_backdrop).zip(spot_source) {
            *o = if is_normal {
                *s
            } else {
                1.0 - separable(self.mode, 1.0 - b, 1.0 - s)
            };
        }
    }

    fn inseparable(&self, backdrop: &[f32], source: &[f32], out: &mut [f32]) {
        let light = |color: &[f32]| -> [f32; 3] {
            let first = color.first().copied().unwrap_or(0.0);
            std::array::from_fn(|i| {
                let value = color.get(i).copied().unwrap_or(first);
                match self.polarity {
                    Polarity::Additive => value,
                    Polarity::Subtractive => 1.0 - value,
                }
            })
        };
        let (b, s) = (light(backdrop), light(source));
        let mixed = match self.mode {
            BlendMode::Hue => with_luminance(with_saturation(s, saturation(b)), luminance(b)),
            BlendMode::Saturation => {
                with_luminance(with_saturation(b, saturation(s)), luminance(b))
            }
            BlendMode::Color => with_luminance(s, luminance(b)),
            _ => with_luminance(b, luminance(s)),
        };
        for (o, value) in out.iter_mut().zip(mixed) {
            *o = match self.polarity {
                Polarity::Additive => value,
                Polarity::Subtractive => 1.0 - value,
            };
        }
        // Black follows the color that supplies the luminosity (11.3.5.3).
        if let (Some(o), Some(b), Some(s)) = (out.get_mut(3), backdrop.get(3), source.get(3)) {
            *o = if self.mode == BlendMode::Luminosity {
                *s
            } else {
                *b
            };
        }
    }
}

/// Blends one additive component.
fn separable(mode: BlendMode, b: f32, s: f32) -> f32 {
    match mode {
        BlendMode::Multiply => b * s,
        BlendMode::Screen => b + s - b * s,
        BlendMode::Overlay => separable(BlendMode::HardLight, s, b),
        BlendMode::Darken => b.min(s),
        BlendMode::Lighten => b.max(s),
        BlendMode::ColorDodge => {
            if b <= 0.0 {
                0.0
            } else if b >= 1.0 - s {
                1.0
            } else {
                b / (1.0 - s)
            }
        }
        BlendMode::ColorBurn => {
            if b >= 1.0 {
                1.0
            } else if 1.0 - b >= s {
                0.0
            } else {
                1.0 - (1.0 - b) / s
            }
        }
        BlendMode::HardLight => {
            if s <= 0.5 {
                b * 2.0 * s
            } else {
                separable(BlendMode::Screen, b, 2.0 * s - 1.0)
            }
        }
        BlendMode::SoftLight => {
            if s <= 0.5 {
                b - (1.0 - 2.0 * s) * b * (1.0 - b)
            } else {
                let d = if b <= 0.25 {
                    ((16.0 * b - 12.0) * b + 4.0) * b
                } else {
                    b.sqrt()
                };
                b + (2.0 * s - 1.0) * (d - b)
            }
        }
        BlendMode::Difference => (b - s).abs(),
        BlendMode::Exclusion => b + s - 2.0 * b * s,
        BlendMode::Normal
        | BlendMode::Hue
        | BlendMode::Saturation
        | BlendMode::Color
        | BlendMode::Luminosity => s,
    }
}

fn luminance([r, g, b]: [f32; 3]) -> f32 {
    0.3 * r + 0.59 * g + 0.11 * b
}

fn saturation(color: [f32; 3]) -> f32 {
    let (low, high) = range(color);
    high - low
}

fn range([r, g, b]: [f32; 3]) -> (f32, f32) {
    (r.min(g).min(b), r.max(g).max(b))
}

/// Shifts a color to a luminance, then pulls it toward gray until it can be shown.
pub(crate) fn with_luminance(color: [f32; 3], target: f32) -> [f32; 3] {
    let shift = target - luminance(color);
    let color = color.map(|v| v + shift);
    let gray = luminance(color);
    let (low, high) = range(color);
    let mut factor = 1.0_f32;
    if low < 0.0 && gray > low {
        factor = factor.min(gray / (gray - low));
    }
    if high > 1.0 && high > gray {
        factor = factor.min((1.0 - gray) / (high - gray));
    }
    color.map(|v| (gray + (v - gray) * factor).clamp(0.0, 1.0))
}

/// Stretches a color so that its largest and smallest components differ by `target`.
fn with_saturation(color: [f32; 3], target: f32) -> [f32; 3] {
    let (low, high) = range(color);
    if high <= low {
        return [0.0; 3];
    }
    color.map(|v| (v - low) * target / (high - low))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blend(
        mode: BlendMode,
        polarity: Polarity,
        b: &[f32],
        s: &[f32],
        process: usize,
    ) -> Vec<f32> {
        let mut out = vec![0.0; b.len()];
        Blender {
            mode,
            polarity,
            process,
        }
        .blend(b, s, &mut out);
        out
    }

    fn close(got: &[f32], want: &[f32]) -> bool {
        got.len() == want.len() && got.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-5)
    }

    #[test]
    fn separable_modes_follow_the_formulas() {
        for (mode, want) in [
            (BlendMode::Normal, 0.25),
            (BlendMode::Multiply, 0.125),
            (BlendMode::Screen, 0.625),
            (BlendMode::Overlay, 0.25),
            (BlendMode::Darken, 0.25),
            (BlendMode::Lighten, 0.5),
            (BlendMode::ColorDodge, 0.5 / 0.75),
            (BlendMode::ColorBurn, 0.0),
            (BlendMode::HardLight, 0.25),
            (BlendMode::SoftLight, 0.375),
            (BlendMode::Difference, 0.25),
            (BlendMode::Exclusion, 0.5),
        ] {
            let got = blend(mode, Polarity::Additive, &[0.5], &[0.25], 1);
            assert!(close(&got, &[want]), "{mode:?}: {got:?}");
        }
    }

    #[test]
    fn inks_blend_as_light() {
        // Multiplying light adds up the ink.
        let got = blend(
            BlendMode::Multiply,
            Polarity::Subtractive,
            &[0.5],
            &[0.5],
            1,
        );
        assert!(close(&got, &[0.75]), "{got:?}");
    }

    #[test]
    fn inseparable_modes_keep_the_right_parts() {
        let (b, s) = ([0.2, 0.4, 0.6], [0.9, 0.1, 0.1]);
        for mode in [BlendMode::Hue, BlendMode::Saturation, BlendMode::Color] {
            let got = blend(mode, Polarity::Additive, &b, &s, 3);
            let got = [got[0], got[1], got[2]];
            assert!((luminance(got) - luminance(b)).abs() < 1e-5, "{mode:?}");
        }
        let cmyk = blend(
            BlendMode::Luminosity,
            Polarity::Subtractive,
            &[0.1, 0.2, 0.3, 0.4],
            &[0.5, 0.5, 0.5, 0.9],
            4,
        );
        assert!((cmyk[3] - 0.9).abs() < 1e-6);
        let gray = blend(BlendMode::Color, Polarity::Additive, &[0.3], &[0.8], 1);
        assert!(close(&gray, &[0.3]), "{gray:?}");
    }

    #[test]
    fn spots_ignore_modes_that_darken_paper() {
        let got = blend(
            BlendMode::Difference,
            Polarity::Subtractive,
            &[0.0, 0.5],
            &[0.0, 0.3],
            1,
        );
        assert!((got[1] - 0.3).abs() < 1e-6);
        let got = blend(
            BlendMode::Multiply,
            Polarity::Subtractive,
            &[0.0, 0.5],
            &[0.0, 0.5],
            1,
        );
        assert!((got[1] - 0.75).abs() < 1e-6);
    }
}
