//! Acrobat's colour arrays.

/// A colour in one of the spaces that Acrobat scripts use. Parts run from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Color {
    Transparent,
    Gray(f64),
    Rgb([f64; 3]),
    Cmyk([f64; 4]),
}

/// The constants of the `color` object.
pub(super) const CONSTANTS: &[(&str, Color)] = &[
    ("transparent", Color::Transparent),
    ("black", Color::Gray(0.0)),
    ("white", Color::Gray(1.0)),
    ("dkGray", Color::Gray(0.25)),
    ("gray", Color::Gray(0.5)),
    ("ltGray", Color::Gray(0.75)),
    ("red", Color::Rgb([1.0, 0.0, 0.0])),
    ("green", Color::Rgb([0.0, 1.0, 0.0])),
    ("blue", Color::Rgb([0.0, 0.0, 1.0])),
    ("cyan", Color::Cmyk([1.0, 0.0, 0.0, 0.0])),
    ("magenta", Color::Cmyk([0.0, 1.0, 0.0, 0.0])),
    ("yellow", Color::Cmyk([0.0, 0.0, 1.0, 0.0])),
];

impl Color {
    /// Reads a colour. As Adobe documents, anything invalid is black.
    pub(super) fn new(space: &str, parts: &[f64]) -> Self {
        match (space, parts) {
            ("T", _) => Self::Transparent,
            ("G", &[gray, ..]) => Self::Gray(gray),
            ("RGB", &[r, g, b, ..]) => Self::Rgb([r, g, b]),
            ("CMYK", &[c, m, y, k, ..]) => Self::Cmyk([c, m, y, k]),
            _ => Self::Gray(0.0),
        }
    }

    pub(super) fn parts(&self) -> (&'static str, &[f64]) {
        match self {
            Self::Transparent => ("T", &[]),
            Self::Gray(gray) => ("G", std::slice::from_ref(gray)),
            Self::Rgb(parts) => ("RGB", parts),
            Self::Cmyk(parts) => ("CMYK", parts),
        }
    }

    /// Converts to a space. A transparent colour stays so, and an unknown space changes nothing.
    pub(super) fn convert(self, space: &str) -> Self {
        if self.parts().0 == space || self == Self::Transparent {
            return self;
        }
        match (space, self) {
            ("T", _) => Self::Transparent,
            ("RGB", _) => Self::Rgb(self.rgb()),
            ("G", _) => {
                let [r, g, b] = self.rgb();
                Self::Gray(0.3 * r + 0.59 * g + 0.11 * b)
            }
            ("CMYK", Self::Gray(gray)) => Self::Cmyk([0.0, 0.0, 0.0, 1.0 - gray]),
            // Adobe documents that no black is generated.
            ("CMYK", _) => {
                let [r, g, b] = self.rgb();
                Self::Cmyk([1.0 - r, 1.0 - g, 1.0 - b, 0.0])
            }
            _ => self,
        }
    }

    fn rgb(self) -> [f64; 3] {
        match self {
            Self::Transparent => [0.0; 3],
            Self::Gray(gray) => [gray; 3],
            Self::Rgb(parts) => parts,
            Self::Cmyk([c, m, y, k]) => [c, m, y].map(|ink| 1.0 - (ink + k).min(1.0)),
        }
    }

    pub(super) fn is_same(self, other: Self) -> bool {
        if self == other {
            return true;
        }
        if self == Self::Transparent || other == Self::Transparent {
            return false;
        }
        self.rgb()
            .iter()
            .zip(other.rgb())
            .all(|(a, b)| (a - b).abs() < 1e-6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_the_documented_examples() {
        let red = Color::new("RGB", &[1.0, 0.0, 0.0]);
        assert_eq!(red.convert("CMYK"), Color::Cmyk([0.0, 1.0, 1.0, 0.0]));
        let yellow = Color::new("CMYK", &[0.0, 0.0, 1.0, 0.0]);
        assert!(Color::new("RGB", &[1.0, 1.0, 0.0]).is_same(yellow));
        assert!(!red.is_same(yellow));
        assert!(!Color::Transparent.is_same(Color::Gray(0.0)));
    }

    #[test]
    fn reads_invalid_colors_as_black() {
        assert_eq!(Color::new("RGB", &[1.0]), Color::Gray(0.0));
        assert_eq!(Color::new("HSV", &[1.0, 1.0, 1.0]), Color::Gray(0.0));
        assert_eq!(
            Color::Gray(0.25).convert("CMYK"),
            Color::Cmyk([0.0, 0.0, 0.0, 0.75])
        );
    }
}
