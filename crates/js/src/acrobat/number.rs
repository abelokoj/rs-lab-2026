//! Numbers as Acrobat's forms write and read them.

/// The signs between groups of digits and before the decimals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Separators {
    group: Option<char>,
    pub(super) decimal: char,
}

impl Separators {
    /// The separators of `sepStyle`, which `printf` numbers the same way.
    pub(super) fn from_style(style: f64) -> Option<Self> {
        let (group, decimal) = match style {
            0.0 => (Some(','), '.'),
            1.0 => (None, '.'),
            2.0 => (Some('.'), ','),
            3.0 => (None, ','),
            4.0 => (Some('\''), '.'),
            _ => return None,
        };
        Some(Self { group, decimal })
    }

    pub(super) const PLAIN: Self = Self {
        group: None,
        decimal: '.',
    };
}

/// Writes the size of a number, without its sign, with this many decimals.
pub(super) fn fixed(value: f64, decimals: usize, separators: Separators) -> String {
    let text = format!("{:.decimals$}", round_ties_away(value.abs(), decimals));
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let mut out = String::with_capacity(text.len() * 2);
    for (index, digit) in whole.chars().enumerate() {
        if let Some(group) = separators.group
            && index > 0
            && (whole.len() - index).is_multiple_of(3)
            && digit.is_ascii_digit()
        {
            out.push(group);
        }
        out.push(digit);
    }
    if !fraction.is_empty() {
        out.push(separators.decimal);
        out.push_str(fraction);
    }
    out
}

/// Moves a value that lies exactly between two results up, where Rust would pick the even one.
fn round_ties_away(value: f64, decimals: usize) -> f64 {
    // Powers of ten above 10^22 are not exact, and such ties have other digits before them.
    let Some(exponent) = i32::try_from(decimals)
        .ok()
        .filter(|&exponent| exponent <= 22)
    else {
        return value;
    };
    let power = 10_f64.powi(exponent);
    let scaled = value * power;
    let is_exact = value.mul_add(power, -scaled) == 0.0;
    if is_exact && scaled.fract() == 0.5 {
        scaled.ceil() / power
    } else {
        value
    }
}

/// Whether text written by [`fixed`] shows only zeros.
pub(super) fn is_zero(text: &str) -> bool {
    !text.chars().any(|c| ('1'..='9').contains(&c))
}

/// Reads a number that may have a currency sign, groups of digits, and either decimal sign.
///
/// With both signs present the last is the decimal one, and a sign that repeats separates groups.
/// One sign alone is taken as the decimal one.
pub(super) fn parse(text: &str) -> Option<f64> {
    if let Some(number) = text
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
    {
        return Some(number);
    }
    let is_part = |c: char| c.is_ascii_digit() || matches!(c, '.' | ',');
    let core = text.trim_matches(|c: char| !is_part(c));
    if core.contains(|c: char| !is_part(c) && !matches!(c, '\'' | ' ' | '\u{a0}')) {
        return None;
    }
    let decimal = core.rfind(['.', ',']).filter(|&at| {
        core.get(at..=at)
            .is_some_and(|sign| core.matches(sign).count() == 1)
    });
    let mut plain = String::with_capacity(core.len());
    for (at, c) in core.char_indices() {
        if Some(at) == decimal {
            plain.push('.');
        } else if c.is_ascii_digit() {
            plain.push(c);
        }
    }
    let number = plain
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())?;
    Some(if text.contains('-') { -number } else { number })
}

/// The runs of digits in a text. A text that starts with a decimal sign gets a zero before it.
pub(super) fn digit_runs(text: &str) -> Vec<String> {
    let runs = text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|run| !run.is_empty());
    let zero = text.starts_with(['.', ',']).then(|| "0".to_owned());
    zero.into_iter().chain(runs.map(str::to_owned)).collect()
}

/// Whether text can be the start of a number.
pub(super) fn can_start(text: &str, decimal: char) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (whole, fraction) = digits.split_once(decimal).unwrap_or((digits, ""));
    whole
        .chars()
        .chain(fraction.chars())
        .all(|c| c.is_ascii_digit())
}

/// Whether text is a complete number without groups. Either decimal sign will do, since scripts
/// store numbers with a period whatever the field shows.
pub(super) fn is_complete(text: &str) -> bool {
    let has_digit = text.contains(|c: char| c.is_ascii_digit());
    (has_digit && (can_start(text, '.') || can_start(text, ',')))
        || text.parse::<f64>().is_ok_and(f64::is_finite)
}

/// How to show a number below zero, apart from its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Negative {
    pub(super) in_red: bool,
    pub(super) in_parentheses: bool,
}

impl Negative {
    /// The four values of `negStyle`.
    pub(super) fn from_style(style: f64) -> Self {
        Self {
            in_red: style == 1.0 || style == 3.0,
            in_parentheses: style == 2.0 || style == 3.0,
        }
    }
}

/// Writes an amount for `AFNumber_Format`. A red number needs no other sign.
pub(super) fn amount(
    value: f64,
    decimals: usize,
    separators: Separators,
    negative: Negative,
    (before, after): (&str, &str),
) -> String {
    let digits = fixed(value, decimals, separators);
    let text = format!("{before}{digits}{after}");
    if value >= 0.0 || is_zero(&digits) {
        text
    } else if negative.in_parentheses {
        format!("({text})")
    } else if negative.in_red {
        text
    } else {
        format!("-{text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn separators(style: u8) -> Separators {
        Separators::from_style(f64::from(style)).expect("a known style")
    }

    #[test]
    fn writes_each_separator_style() {
        let shown: Vec<String> = (0..5)
            .map(|style| fixed(1_234_567.891, 2, separators(style)))
            .collect();
        let wanted = [
            "1,234,567.89",
            "1234567.89",
            "1.234.567,89",
            "1234567,89",
            "1'234'567.89",
        ];
        assert_eq!(shown, wanted);
        assert_eq!(fixed(999.0, 0, separators(0)), "999");
        assert!(Separators::from_style(5.0).is_none());
        assert!(Separators::from_style(f64::NAN).is_none());
    }

    #[test]
    fn rounds_only_exact_ties_away_from_zero() {
        assert_eq!(fixed(0.125, 2, Separators::PLAIN), "0.13");
        assert_eq!(fixed(2.5, 0, Separators::PLAIN), "3");
        // The nearest double lies below 2.675.
        assert_eq!(fixed(2.675, 2, Separators::PLAIN), "2.67");
    }

    #[test]
    fn writes_negative_amounts() {
        let show = |style: f64| {
            amount(
                -1234.5,
                2,
                separators(0),
                Negative::from_style(style),
                ("$", ""),
            )
        };
        assert_eq!(show(0.0), "-$1,234.50");
        assert_eq!(show(1.0), "$1,234.50");
        assert_eq!(show(2.0), "($1,234.50)");
        assert_eq!(show(3.0), "($1,234.50)");
        assert_eq!(
            amount(
                -0.001,
                2,
                separators(1),
                Negative::from_style(0.0),
                ("", "")
            ),
            "0.00"
        );
    }

    #[test]
    fn reads_numbers() {
        for (text, wanted) in [
            ("12", Some(12.0)),
            ("1e3", Some(1000.0)),
            ("1,234.56", Some(1234.56)),
            ("1.234,56", Some(1234.56)),
            ("1.234.567", Some(1_234_567.0)),
            ("12,5", Some(12.5)),
            ("-$1'234.50", Some(-1234.5)),
            (".5", Some(0.5)),
            ("", None),
            ("abc", None),
            ("1 to 2", None),
            ("inf", None),
        ] {
            assert_eq!(parse(text), wanted, "{text}");
        }
    }

    #[test]
    fn checks_numbers_while_they_are_typed() {
        for text in ["", "-", "12", "12.", "-.5"] {
            assert!(can_start(text, '.'), "{text}");
        }
        for text in ["a", "1-", "1.2.3", "1,2"] {
            assert!(!can_start(text, '.'), "{text}");
        }
        assert!(is_complete("1234,5"));
        assert!(is_complete("1e-7"));
        assert!(!is_complete("-"));
        assert!(!is_complete("12a"));
    }

    #[test]
    fn finds_runs_of_digits() {
        assert_eq!(digit_runs("(555) 12-34"), ["555", "12", "34"]);
        assert_eq!(digit_runs(".5"), ["0", "5"]);
        assert!(digit_runs("none").is_empty());
    }
}
