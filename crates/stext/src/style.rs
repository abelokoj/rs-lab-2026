//! What is known about the look of a character.

use std::ops::{BitOr, BitOrAssign};

/// A set of properties of a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Style(u16);

impl Style {
    /// Bold, by the font or by painting the character twice.
    pub const BOLD: Self = Self(1);
    /// Italic or slanted.
    pub const ITALIC: Self = Self(1 << 1);
    /// Set in a font with serifs.
    pub const SERIF: Self = Self(1 << 2);
    /// Set in a font whose characters all have the same width.
    pub const MONOSPACE: Self = Self(1 << 3);
    /// Has a line below it.
    pub const UNDERLINE: Self = Self(1 << 4);
    /// Has a line through it.
    pub const STRIKEOUT: Self = Self(1 << 5);
    /// Has a colored box behind it.
    pub const HIGHLIGHT: Self = Self(1 << 6);
    /// The inside of the glyph is painted.
    pub const FILLED: Self = Self(1 << 7);
    /// The outline of the glyph is painted.
    pub const STROKED: Self = Self(1 << 8);
    /// Lies completely outside the clip.
    pub const CLIPPED: Self = Self(1 << 9);
    /// Is not painted, such as the text layer of a scanned page.
    pub const INVISIBLE: Self = Self(1 << 10);
    /// Smaller and higher than the rest of its line.
    pub const SUPERSCRIPT: Self = Self(1 << 11);
    /// Smaller and lower than the rest of its line.
    pub const SUBSCRIPT: Self = Self(1 << 12);
    /// A space that the document does not contain but its layout shows.
    pub const SYNTHETIC: Self = Self(1 << 13);
    /// A hyphen that only joins the parts of a word broken between two lines.
    pub const LINE_HYPHEN: Self = Self(1 << 14);
    /// The Unicode value is unknown; the character is a code, a glyph number, or U+FFFD.
    pub const UNKNOWN: Self = Self(1 << 15);

    /// The properties that show up as formatting in rich text.
    pub(crate) const FORMATTING: Self = Self(
        Self::BOLD.0
            | Self::ITALIC.0
            | Self::MONOSPACE.0
            | Self::UNDERLINE.0
            | Self::STRIKEOUT.0
            | Self::HIGHLIGHT.0
            | Self::SUPERSCRIPT.0
            | Self::SUBSCRIPT.0,
    );

    /// Every property with its name.
    const NAMES: [(&'static str, Self); 16] = [
        ("bold", Self::BOLD),
        ("italic", Self::ITALIC),
        ("serif", Self::SERIF),
        ("monospace", Self::MONOSPACE),
        ("underline", Self::UNDERLINE),
        ("strikeout", Self::STRIKEOUT),
        ("highlight", Self::HIGHLIGHT),
        ("filled", Self::FILLED),
        ("stroked", Self::STROKED),
        ("clipped", Self::CLIPPED),
        ("invisible", Self::INVISIBLE),
        ("superscript", Self::SUPERSCRIPT),
        ("subscript", Self::SUBSCRIPT),
        ("synthetic", Self::SYNTHETIC),
        ("line-hyphen", Self::LINE_HYPHEN),
        ("unknown", Self::UNKNOWN),
    ];

    /// Returns the set as a number with one bit per property.
    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Returns `true` when this set has every property of `other`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns the properties that both sets have.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns this set without the properties of `other`.
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Returns `true` when the set has no properties.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the names of the properties, in a fixed order.
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        Self::NAMES
            .into_iter()
            .filter(move |(_, style)| self.contains(*style))
            .map(|(name, _)| name)
    }
}

impl BitOr for Style {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOrAssign for Style {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_combine() {
        let style = Style::BOLD | Style::UNDERLINE;
        assert!(style.contains(Style::BOLD) && !style.contains(Style::ITALIC));
        assert!(!style.contains(Style::BOLD | Style::ITALIC));
        assert_eq!(style.without(Style::BOLD), Style::UNDERLINE);
        assert_eq!(style.names().collect::<Vec<_>>(), ["bold", "underline"]);
    }
}
