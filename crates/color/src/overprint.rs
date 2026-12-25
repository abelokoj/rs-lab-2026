//! Which colorants a painting operation changes (ISO 32000, 8.6.7 and 11.7.4).

use std::ops::{BitOr, BitOrAssign};

use crate::math::clean;
use crate::params::Overprint;
use crate::separation::{Route, Routing};
use crate::space::{ColorSpace, ColorSpaceKind};

/// A set of destination components: process components first, then spot colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ComponentMask(u64);

impl ComponentMask {
    /// No component.
    pub const NONE: Self = Self(0);
    /// The most components a mask can hold.
    pub const CAPACITY: usize = 64;

    /// The components `0..count`, up to [`Self::CAPACITY`].
    #[must_use]
    pub const fn first(count: usize) -> Self {
        if count >= Self::CAPACITY {
            Self(u64::MAX)
        } else {
            Self((1 << count) - 1)
        }
    }

    /// Only component `index`; empty past [`Self::CAPACITY`].
    #[must_use]
    pub const fn single(index: usize) -> Self {
        if index >= Self::CAPACITY {
            Self::NONE
        } else {
            Self(1 << index)
        }
    }

    /// Whether component `index` is written.
    #[must_use]
    pub const fn contains(self, index: usize) -> bool {
        self.0 & Self::single(index).0 != 0
    }

    /// Whether nothing is written.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The set as bits, component 0 in the lowest.
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }
}

impl BitOr for ComponentMask {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOrAssign for ComponentMask {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// Where the color of a painting operation comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaintSource {
    /// The current color of the graphics state, as for paths, text and image masks.
    CurrentColor,
    /// An image or a shading, to which overprint mode 1 does not apply.
    Sampled,
}

/// The colorants being painted on.
#[derive(Debug, Clone, Copy)]
pub struct Destination<'a> {
    /// The space of the process components.
    pub process: &'a ColorSpace,
    /// The spot colors that have a channel of their own, in channel order.
    pub spots: &'a [String],
}

/// Returns the components that painting `color` in `source` writes.
///
/// Without overprinting that is every component. With it, only those the source space
/// names, and with [`Overprint::OnPreserveZero`] a zero `DeviceCMYK` ink is also left
/// alone. An ink without a channel is painted with process colors. The colorant `None`
/// never writes anything. For an indexed source, `color` is the index.
#[must_use]
pub fn overprint_mask(
    source: &ColorSpace,
    color: &[f32],
    paint: PaintSource,
    destination: &Destination<'_>,
    overprint: Overprint,
) -> ComponentMask {
    let routing = Routing::new(source, destination.process, |name| {
        let spot = destination.spots.iter().position(|spot| spot == name);
        spot.map(Route::Spot)
    });
    let spots = destination.spots.len();
    mask_for(
        &routing,
        source,
        color,
        paint,
        (destination.process, spots),
        overprint,
    )
}

/// As [`overprint_mask`], when the way of each colorant is already known.
pub(crate) fn mask_for(
    routing: &Routing,
    source: &ColorSpace,
    color: &[f32],
    paint: PaintSource,
    (process, spots): (&ColorSpace, usize),
    overprint: Overprint,
) -> ComponentMask {
    let all_process = ComponentMask::first(process.components());
    let all = ComponentMask::first(process.components() + spots);
    let named = |routes: &[Route]| {
        let mut mask = ComponentMask::NONE;
        for route in routes {
            mask |= match route {
                Route::Process(index) => ComponentMask::single(*index),
                Route::Spot(index) => ComponentMask::single(process.components() + index),
                Route::Fallback => all_process,
                Route::Unpainted | Route::Disabled => ComponentMask::NONE,
            };
        }
        mask
    };
    match routing {
        Routing::Nothing => return ComponentMask::NONE,
        Routing::Registration => return all,
        Routing::Direct(routes) if named(routes).is_empty() => return ComponentMask::NONE,
        _ => {}
    }
    if overprint == Overprint::Off {
        return all;
    }
    match routing {
        Routing::Direct(routes) | Routing::Mixed(routes) => named(routes),
        Routing::Process => {
            // Mode 1 also covers a CMYK profile that matches the destination, because
            // such colors are treated as DeviceCMYK (8.6.5.7).
            let direct_cmyk = process.is_cmyk()
                && (source.kind() == ColorSpaceKind::Cmyk || source == process)
                && paint == PaintSource::CurrentColor;
            if overprint != Overprint::OnPreserveZero || !direct_cmyk {
                return all_process;
            }
            let mut mask = ComponentMask::NONE;
            for index in 0..process.components() {
                let ink = color.get(index).copied().unwrap_or(0.0);
                if clean(ink, 0.0, 1.0) > 0.0 {
                    mask |= ComponentMask::single(index);
                }
            }
            mask
        }
        Routing::Alternate(_) | Routing::Nothing | Routing::Registration => all_process,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::space::TintTransform;

    struct AsBlack;

    impl TintTransform for AsBlack {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            output.fill(0.0);
            if let Some(black) = output.last_mut() {
                *black = input.iter().sum();
            }
        }
    }

    fn inks(names: &[&str]) -> ColorSpace {
        let names = names.iter().map(|n| (*n).to_owned()).collect();
        ColorSpace::separation(names, ColorSpace::device_cmyk(), Arc::new(AsBlack))
    }

    fn mask(source: &ColorSpace, color: &[f32], overprint: Overprint) -> u64 {
        let process = ColorSpace::device_cmyk();
        let destination = Destination {
            process: &process,
            spots: &["Gold".to_owned(), "Varnish".to_owned()],
        };
        let paint = PaintSource::CurrentColor;
        overprint_mask(source, color, paint, &destination, overprint).bits()
    }

    #[test]
    fn device_cmyk() {
        let cmyk = ColorSpace::device_cmyk();
        let color = [0.5, 0.0, 0.0, 0.2];
        assert_eq!(mask(&cmyk, &color, Overprint::Off), 0b11_1111);
        assert_eq!(mask(&cmyk, &color, Overprint::On), 0b00_1111);
        assert_eq!(mask(&cmyk, &color, Overprint::OnPreserveZero), 0b00_1001);
    }

    #[test]
    fn mode_one_is_only_for_cmyk_current_colors() {
        let rgb = ColorSpace::device_rgb();
        assert_eq!(mask(&rgb, &[0.0; 3], Overprint::OnPreserveZero), 0b00_1111);
        let process = ColorSpace::device_cmyk();
        let destination = Destination {
            process: &process,
            spots: &[],
        };
        let image = overprint_mask(
            &process,
            &[0.0; 4],
            PaintSource::Sampled,
            &destination,
            Overprint::OnPreserveZero,
        );
        assert_eq!(image, ComponentMask::first(4));
    }

    #[test]
    fn named_inks() {
        let on = Overprint::On;
        assert_eq!(mask(&inks(&["Gold"]), &[0.0], on), 0b01_0000);
        assert_eq!(mask(&inks(&["Magenta"]), &[1.0], on), 0b00_0010);
        assert_eq!(mask(&inks(&["Cyan", "Varnish"]), &[1.0; 2], on), 0b10_0001);
        assert_eq!(mask(&inks(&["Unknown"]), &[1.0], on), 0b00_1111);
        assert_eq!(mask(&inks(&["Gold", "Unknown"]), &[1.0; 2], on), 0b00_1111);
        assert_eq!(mask(&inks(&["All"]), &[1.0], on), 0b11_1111);
        assert_eq!(mask(&inks(&["None"]), &[1.0], Overprint::Off), 0);
        assert_eq!(mask(&inks(&["Gold"]), &[1.0], Overprint::Off), 0b11_1111);
    }

    #[test]
    fn masks_do_not_overflow() {
        assert_eq!(ComponentMask::first(64).bits(), u64::MAX);
        assert!(ComponentMask::single(64).is_empty());
        assert!(!ComponentMask::first(3).contains(200));
    }
}
