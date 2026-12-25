//! `util.printx` and the fixed patterns of the special formats.

/// Fills a mask with characters of a text.
pub(super) fn printx(format: &str, source: &str) -> String {
    #[derive(Clone, Copy)]
    enum Case {
        Keep,
        Upper,
        Lower,
    }
    fn push(out: &mut String, c: char, case: Case) {
        match case {
            Case::Keep => out.push(c),
            Case::Upper => out.extend(c.to_uppercase()),
            Case::Lower => out.extend(c.to_lowercase()),
        }
    }

    let mut out = String::new();
    let mut case = Case::Keep;
    let mut source = source.chars();
    let mut mask = format.chars();
    while let Some(c) = mask.next() {
        let next = match c {
            '?' => source.next(),
            'X' => source.find(|c| c.is_alphanumeric()),
            'A' => source.find(|c| c.is_alphabetic()),
            '9' => source.find(char::is_ascii_digit),
            '*' => {
                source.by_ref().for_each(|c| push(&mut out, c, case));
                None
            }
            '\\' => {
                out.extend(mask.next());
                None
            }
            '>' => {
                case = Case::Upper;
                None
            }
            '<' => {
                case = Case::Lower;
                None
            }
            '=' => {
                case = Case::Keep;
                None
            }
            literal => {
                out.push(literal);
                None
            }
        };
        if let Some(c) = next {
            push(&mut out, c, case);
        }
    }
    out
}

/// How much of a mask a text must fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fill {
    /// The start is enough, while the user types.
    Part,
    Whole,
}

/// Whether text has the form of a mask of `AFSpecial_KeystrokeEx`.
pub(super) fn fits(text: &str, mask: &str, fill: Fill) -> bool {
    let mut text = text.chars();
    for place in mask.chars() {
        match text.next() {
            Some(c) if accepts(place, c) => {}
            Some(_) => return false,
            None => return fill == Fill::Part,
        }
    }
    text.next().is_none()
}

fn accepts(place: char, c: char) -> bool {
    match place {
        '9' => c.is_ascii_digit(),
        'A' => c.is_alphabetic(),
        'O' => c.is_alphanumeric(),
        'X' => true,
        literal => c == literal,
    }
}

/// Puts the fixed characters of a mask between the characters typed after `position`.
pub(super) fn add_literals(mask: &str, position: usize, typed: &str) -> String {
    let mut places = mask.chars().skip(position);
    let mut out = String::new();
    for c in typed.chars() {
        for place in places.by_ref() {
            if matches!(place, '9' | 'A' | 'O' | 'X') || place == c {
                break;
            }
            out.push(place);
        }
        out.push(c);
    }
    out
}

/// The formats of `AFSpecial_Format` and `AFSpecial_Keystroke`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Special {
    Zip,
    ZipPlusFour,
    Phone,
    SocialSecurity,
}

impl Special {
    /// The four values of `psf`.
    pub(super) fn from_number(number: f64) -> Option<Self> {
        Some(match number {
            0.0 => Self::Zip,
            1.0 => Self::ZipPlusFour,
            2.0 => Self::Phone,
            3.0 => Self::SocialSecurity,
            _ => return None,
        })
    }

    pub(super) fn format(self, value: &str) -> String {
        let mask = match self {
            Self::Zip => "99999",
            Self::ZipPlusFour => "99999-9999",
            Self::Phone if value.chars().filter(char::is_ascii_digit).count() >= 10 => {
                "(999) 999-9999"
            }
            Self::Phone => "999-9999",
            Self::SocialSecurity => "999-99-9999",
        };
        printx(mask, value)
    }

    /// Whether the user may type this. The signs between the groups may be left out.
    pub(super) fn accepts(self, value: &str, fill: Fill) -> bool {
        let masks: &[&str] = match self {
            Self::Zip => &["99999"],
            Self::ZipPlusFour => &["99999~9999"],
            Self::Phone => &["999~9999", "999~999~9999", "(999)~999~9999"],
            Self::SocialSecurity => &["999~99~9999"],
        };
        let is_abroad = self == Self::Phone
            && value
                .strip_prefix("011")
                .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || is_separator(c)));
        is_abroad || masks.iter().any(|mask| fits_loosely(value, mask, fill))
    }
}

fn is_separator(c: char) -> bool {
    matches!(c, '-' | '.' | ' ')
}

/// Like [`fits`], where `~` is a separator that may be missing.
fn fits_loosely(text: &str, mask: &str, fill: Fill) -> bool {
    let mut text = text.chars().peekable();
    for place in mask.chars() {
        if place == '~' {
            text.next_if(|&c| is_separator(c));
            continue;
        }
        match text.next() {
            Some(c) if accepts(place, c) => {}
            Some(_) => return false,
            None => return fill == Fill::Part,
        }
    }
    text.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_masks() {
        assert_eq!(
            printx("9 (999) 999-9999", "aaa14159697489zzz"),
            "1 (415) 969-7489"
        );
        assert_eq!(printx(">AAA<AAA=AAA", "abcDEFgHi"), "ABCdefgHi");
        assert_eq!(printx("\\9-XX", "?a!b"), "9-ab");
        assert_eq!(printx("??*", "a-bcd"), "a-bcd");
        assert_eq!(printx("999", "1"), "1");
    }

    #[test]
    fn formats_special_values() {
        assert_eq!(Special::Zip.format("94110"), "94110");
        assert_eq!(Special::ZipPlusFour.format("941101234"), "94110-1234");
        assert_eq!(Special::Phone.format("4155551234"), "(415) 555-1234");
        assert_eq!(Special::Phone.format("5551234"), "555-1234");
        assert_eq!(Special::SocialSecurity.format("123456789"), "123-45-6789");
    }

    #[test]
    fn checks_special_values() {
        for value in [
            "(415) 555-1234",
            "415.555.1234",
            "4155551234",
            "555-1234",
            "011 44 20",
        ] {
            assert!(Special::Phone.accepts(value, Fill::Whole), "{value}");
        }
        assert!(Special::Phone.accepts("(41", Fill::Part));
        assert!(!Special::Phone.accepts("(41", Fill::Whole));
        assert!(!Special::Phone.accepts("41a", Fill::Part));
        assert!(Special::ZipPlusFour.accepts("941101234", Fill::Whole));
        assert!(!Special::Zip.accepts("941101", Fill::Part));
        assert!(Special::SocialSecurity.accepts("123-45-6789", Fill::Whole));
    }

    #[test]
    fn helps_to_type_a_mask() {
        assert_eq!(add_literals("(999) 999", 0, "415"), "(415");
        assert_eq!(add_literals("(999) 999", 4, "5"), ") 5");
        assert_eq!(add_literals("(999) 999", 0, "(4"), "(4");
        assert!(fits("(415) 5", "(999) 999", Fill::Part));
        assert!(!fits("(415) 5", "(999) 999", Fill::Whole));
        assert!(fits("a1-?", "AO-X", Fill::Whole));
    }
}
