use std::fmt;

use unicode_script::UnicodeScript;

/// The writing system a character belongs to (Unicode Standard Annex #24).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Script(unicode_script::Script);

impl Script {
    /// Characters used with many scripts, such as digits and punctuation.
    pub const COMMON: Self = Self(unicode_script::Script::Common);
    /// Marks that take the script of the character before them.
    pub const INHERITED: Self = Self(unicode_script::Script::Inherited);
    /// Characters that Unicode assigns to no script.
    pub const UNKNOWN: Self = Self(unicode_script::Script::Unknown);
    /// Latin.
    pub const LATIN: Self = Self(unicode_script::Script::Latin);
    /// Greek.
    pub const GREEK: Self = Self(unicode_script::Script::Greek);
    /// Cyrillic.
    pub const CYRILLIC: Self = Self(unicode_script::Script::Cyrillic);
    /// Hebrew.
    pub const HEBREW: Self = Self(unicode_script::Script::Hebrew);
    /// Arabic.
    pub const ARABIC: Self = Self(unicode_script::Script::Arabic);
    /// Devanagari.
    pub const DEVANAGARI: Self = Self(unicode_script::Script::Devanagari);
    /// Thai.
    pub const THAI: Self = Self(unicode_script::Script::Thai);
    /// Chinese characters, in any language.
    pub const HAN: Self = Self(unicode_script::Script::Han);
    /// Hiragana.
    pub const HIRAGANA: Self = Self(unicode_script::Script::Hiragana);
    /// Katakana.
    pub const KATAKANA: Self = Self(unicode_script::Script::Katakana);
    /// Hangul.
    pub const HANGUL: Self = Self(unicode_script::Script::Hangul);

    /// Returns the script of `c`.
    #[must_use]
    pub fn of(c: char) -> Self {
        Self(c.script())
    }

    /// Looks a script up by its four-letter ISO 15924 code, such as `Latn`.
    #[must_use]
    pub fn from_iso15924(code: &str) -> Option<Self> {
        unicode_script::Script::from_short_name(code).map(Self)
    }

    /// Returns the four-letter ISO 15924 code, such as `Latn`.
    #[must_use]
    pub fn iso15924(self) -> &'static str {
        self.0.short_name()
    }

    /// Returns `true` for [`COMMON`](Self::COMMON) and [`INHERITED`](Self::INHERITED), whose
    /// characters take the script of the text around them.
    #[must_use]
    pub fn follows_context(self) -> bool {
        self == Self::COMMON || self == Self::INHERITED
    }
}

impl fmt::Debug for Script {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Script({})", self.iso15924())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_scripts() {
        for (c, code) in [
            ('a', "Latn"),
            ('я', "Cyrl"),
            ('ع', "Arab"),
            ('漢', "Hani"),
            ('か', "Hira"),
            ('1', "Zyyy"),
        ] {
            assert_eq!(Script::of(c).iso15924(), code, "script of {c:?}");
            assert_eq!(Script::from_iso15924(code), Some(Script::of(c)));
        }
        assert!(Script::of('\u{301}').follows_context());
        assert_eq!(Script::from_iso15924("nope"), None);
    }
}
