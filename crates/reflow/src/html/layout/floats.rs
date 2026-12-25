//! Floats and the space they leave.

use crate::html::css::Clear;

#[derive(Debug, Clone, Copy)]
struct Area {
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    is_left: bool,
}

/// The floats of one block formatting context, in its coordinates.
#[derive(Debug, Default)]
pub(super) struct Floats {
    areas: Vec<Area>,
    /// Top of the last float. Later ones are not placed above it.
    top: f32,
    left_bottom: f32,
    right_bottom: f32,
}

/// Rounding errors smaller than this do not push a box below a float.
const SLACK: f32 = 0.01;

impl Floats {
    pub(super) fn is_empty(&self) -> bool {
        self.areas.is_empty()
    }

    /// Returns the bottom of the lowest float.
    pub(super) fn bottom(&self) -> f32 {
        self.left_bottom.max(self.right_bottom)
    }

    /// Returns the position below the floats that `clear` names.
    pub(super) fn clear(&self, clear: Clear) -> f32 {
        match clear {
            Clear::None => f32::NEG_INFINITY,
            Clear::Left => self.left_bottom,
            Clear::Right => self.right_bottom,
            Clear::Both => self.bottom(),
        }
    }

    /// Returns the part of the space from `left` to `right` that is free at all heights from
    /// `top` to `bottom`.
    pub(super) fn band(&self, top: f32, bottom: f32, left: f32, right: f32) -> (f32, f32) {
        let bottom = bottom.max(top + SLACK);
        let mut band = (left, right);
        for area in &self.areas {
            if area.top < bottom - SLACK / 2.0 && area.bottom > top + SLACK / 2.0 {
                if area.is_left {
                    band.0 = band.0.max(area.right);
                } else {
                    band.1 = band.1.min(area.left);
                }
            }
        }
        band
    }

    /// Returns the next position below `y` where a float ends.
    pub(super) fn next_edge(&self, y: f32) -> Option<f32> {
        self.areas
            .iter()
            .map(|area| area.bottom)
            .filter(|bottom| *bottom > y + SLACK)
            .min_by(f32::total_cmp)
    }

    /// Finds room for a box between `left` and `right`, not above `y`, and takes it. Returns the
    /// top left corner.
    pub(super) fn place(
        &mut self,
        size: (f32, f32),
        y: f32,
        is_left: bool,
        (left, right): (f32, f32),
    ) -> (f32, f32) {
        let (width, height) = size;
        let mut y = y.max(self.top);
        // Floats that end above can no longer matter. This keeps the search short.
        if self.areas.len() > 32 {
            self.areas.retain(|area| area.bottom > y);
        }
        let band = loop {
            let band = self.band(y, y + height, left, right);
            if width <= band.1 - band.0 + SLACK {
                break band;
            }
            match self.next_edge(y) {
                Some(next) => y = next,
                None => break (left, right),
            }
        };
        let x = if is_left { band.0 } else { band.1 - width };
        self.top = y;
        if height > 0.0 && width > 0.0 {
            self.areas.push(Area {
                left: x,
                right: x + width,
                top: y,
                bottom: y + height,
                is_left,
            });
        }
        let bottom = if is_left {
            &mut self.left_bottom
        } else {
            &mut self.right_bottom
        };
        *bottom = bottom.max(y + height);
        (x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_stack_beside_and_below_each_other() {
        let mut floats = Floats::default();
        assert_eq!(
            floats.place((40.0, 10.0), 0.0, true, (0.0, 100.0)),
            (0.0, 0.0)
        );
        assert_eq!(
            floats.place((40.0, 20.0), 0.0, true, (0.0, 100.0)),
            (40.0, 0.0)
        );
        // Too wide for the 20 that are left, so it goes below the first one.
        assert_eq!(
            floats.place((50.0, 5.0), 0.0, false, (0.0, 100.0)),
            (50.0, 20.0)
        );
        assert_eq!(floats.band(5.0, 6.0, 0.0, 100.0), (80.0, 100.0));
        assert_eq!(floats.band(15.0, 16.0, 0.0, 100.0), (80.0, 100.0));
        assert_eq!(floats.band(21.0, 22.0, 0.0, 100.0), (0.0, 50.0));
        assert_eq!(floats.next_edge(0.0), Some(10.0));
        assert_eq!(floats.clear(Clear::Left), 20.0);
        assert_eq!(floats.clear(Clear::Both), 25.0);
    }
}
