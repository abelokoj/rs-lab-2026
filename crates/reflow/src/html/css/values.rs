//! Numbers, lengths, and the math functions `calc()`, `min()`, `max()`, and `clamp()`.

use std::sync::Arc;

use super::token::{Token, matching_close, split_commas, trim};

/// Math functions nested deeper than this are invalid.
const MAX_NESTING: usize = 24;

/// Points in one CSS pixel.
pub(crate) const PIXEL: f32 = 0.75;

/// Lengths beyond this many points are cut off, so that sums stay finite and exact enough.
const MAX_LENGTH: f32 = 1e7;

/// What relative units refer to, in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Units {
    pub(crate) font_size: f32,
    pub(crate) root_font_size: f32,
    pub(crate) line_height: f32,
    /// Width and height of the page.
    pub(crate) viewport: (f32, f32),
}

impl Units {
    /// Returns the size of a unit in points.
    fn size(&self, unit: &str) -> Option<f32> {
        let (width, height) = self.viewport;
        Some(match unit {
            "em" | "ic" => self.font_size,
            // shortcut: these come from the font size, because styles are computed before fonts
            // are loaded; measure the font here if a book shows that it matters.
            "ex" | "ch" | "cap" => self.font_size * 0.5,
            "rem" => self.root_font_size,
            "rex" | "rch" => self.root_font_size * 0.5,
            "lh" => self.line_height,
            "rlh" => self.root_font_size * 1.2,
            "vw" | "svw" | "lvw" | "dvw" | "vi" => width / 100.0,
            "vh" | "svh" | "lvh" | "dvh" | "vb" => height / 100.0,
            "vmin" | "svmin" | "lvmin" | "dvmin" => width.min(height) / 100.0,
            "vmax" | "svmax" | "lvmax" | "dvmax" => width.max(height) / 100.0,
            unit => absolute_unit(unit)?,
        })
    }
}

/// Returns the size in points of a unit that depends on nothing.
pub(crate) fn absolute_unit(unit: &str) -> Option<f32> {
    Some(match unit {
        "px" => PIXEL,
        "pt" => 1.0,
        "pc" => 12.0,
        "in" => 72.0,
        "cm" => 72.0 / 2.54,
        "mm" => 72.0 / 25.4,
        "q" => 72.0 / 101.6,
        _ => return None,
    })
}

/// A length that may depend on a percentage of something known only during layout.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Length {
    /// A fixed part in points plus a fraction of the reference length.
    Linear {
        points: f32,
        fraction: f32,
    },
    Math(Arc<Math>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Math {
    Sum(Length, Length),
    Scaled(Length, f32),
    Smallest(Vec<Length>),
    Largest(Vec<Length>),
}

impl Default for Length {
    fn default() -> Self {
        Self::ZERO
    }
}

impl Length {
    pub(crate) const ZERO: Self = Self::points(0.0);

    pub(crate) const fn points(points: f32) -> Self {
        Self::Linear {
            points,
            fraction: 0.0,
        }
    }

    pub(crate) const fn fraction(fraction: f32) -> Self {
        Self::Linear {
            points: 0.0,
            fraction,
        }
    }

    /// Returns the length in points, with percentages taken of `reference`.
    pub(crate) fn resolve(&self, reference: f32) -> f32 {
        let value = match self {
            Self::Linear { points, fraction } => fraction.mul_add(reference, *points),
            // The parser limits how deep these are nested.
            Self::Math(math) => match &**math {
                Math::Sum(a, b) => a.resolve(reference) + b.resolve(reference),
                Math::Scaled(length, factor) => length.resolve(reference) * factor,
                Math::Smallest(list) => list
                    .iter()
                    .map(|length| length.resolve(reference))
                    .fold(f32::INFINITY, f32::min),
                Math::Largest(list) => list
                    .iter()
                    .map(|length| length.resolve(reference))
                    .fold(f32::NEG_INFINITY, f32::max),
            },
        };
        if value.is_nan() {
            0.0
        } else {
            value.clamp(-MAX_LENGTH, MAX_LENGTH)
        }
    }

    pub(crate) fn has_percent(&self) -> bool {
        match self {
            Self::Linear { fraction, .. } => *fraction != 0.0,
            Self::Math(math) => match &**math {
                Math::Sum(a, b) => a.has_percent() || b.has_percent(),
                Math::Scaled(length, _) => length.has_percent(),
                Math::Smallest(list) | Math::Largest(list) => list.iter().any(Self::has_percent),
            },
        }
    }

    fn plus(self, other: Self) -> Self {
        match (self, other) {
            (
                Self::Linear { points, fraction },
                Self::Linear {
                    points: more_points,
                    fraction: more_fraction,
                },
            ) => Self::Linear {
                points: points + more_points,
                fraction: fraction + more_fraction,
            },
            (a, b) => Self::Math(Arc::new(Math::Sum(a, b))),
        }
    }

    pub(crate) fn times(self, factor: f32) -> Self {
        match self {
            Self::Linear { points, fraction } => Self::Linear {
                points: points * factor,
                fraction: fraction * factor,
            },
            length @ Self::Math(_) => Self::Math(Arc::new(Math::Scaled(length, factor))),
        }
    }

    /// Returns `100% - self`.
    pub(crate) fn opposite(self) -> Self {
        Self::fraction(1.0).plus(self.times(-1.0))
    }

    fn is_negative(&self) -> bool {
        matches!(self, Self::Linear { points, fraction } if *points < 0.0 || *fraction < 0.0)
    }
}

/// A value of `width`, `height`, and their limits.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum Size {
    /// `auto`, or `none` for a maximum.
    #[default]
    Auto,
    Length(Length),
    MinContent,
    MaxContent,
    FitContent,
}

impl Size {
    /// Returns the size in points. `None` stands for a size that depends on the content, or on a
    /// `reference` that is not known.
    pub(crate) fn resolve(&self, reference: Option<f32>) -> Option<f32> {
        match (self, reference) {
            (Self::Length(length), Some(reference)) => Some(length.resolve(reference)),
            (Self::Length(length), None) if !length.has_percent() => Some(length.resolve(0.0)),
            _ => None,
        }
    }
}

/// The result of a math function.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Number(f32),
    Length(Length),
    /// In degrees.
    Angle(f32),
}

impl Value {
    fn plus(self, other: Self) -> Option<Self> {
        Some(match (self, other) {
            (Self::Number(a), Self::Number(b)) => Self::Number(a + b),
            (Self::Angle(a), Self::Angle(b)) => Self::Angle(a + b),
            (Self::Length(a), Self::Length(b)) => Self::Length(a.plus(b)),
            _ => return None,
        })
    }

    fn times(self, factor: f32) -> Self {
        match self {
            Self::Number(value) => Self::Number(value * factor),
            Self::Angle(value) => Self::Angle(value * factor),
            Self::Length(length) => Self::Length(length.times(factor)),
        }
    }
}

fn degrees(value: f32, unit: &str) -> Option<f32> {
    Some(match unit {
        "deg" => value,
        "grad" => value * 0.9,
        "rad" => value.to_degrees(),
        "turn" => value * 360.0,
        _ => return None,
    })
}

/// Evaluates math written with tokens, from the outside in.
struct Evaluator<'t> {
    tokens: &'t [Token],
    at: usize,
    units: &'t Units,
    depth: usize,
}

impl Evaluator<'_> {
    fn skip_space(&mut self) {
        while self.tokens.get(self.at) == Some(&Token::Whitespace) {
            self.at += 1;
        }
    }

    fn operator(&mut self, accepted: [char; 2]) -> Option<char> {
        self.skip_space();
        match self.tokens.get(self.at) {
            Some(Token::Delim(c)) if accepted.contains(c) => {
                self.at += 1;
                Some(*c)
            }
            _ => None,
        }
    }

    fn sum(&mut self) -> Option<Value> {
        let mut total = self.product()?;
        while let Some(operator) = self.operator(['+', '-']) {
            let next = self.product()?;
            total = total.plus(if operator == '-' {
                next.times(-1.0)
            } else {
                next
            })?;
        }
        Some(total)
    }

    fn product(&mut self) -> Option<Value> {
        let mut total = self.operand()?;
        while let Some(operator) = self.operator(['*', '/']) {
            total = match (total, operator, self.operand()?) {
                (value, '*', Value::Number(factor)) | (Value::Number(factor), '*', value) => {
                    value.times(factor)
                }
                (value, '/', Value::Number(divisor)) if divisor != 0.0 => {
                    value.times(1.0 / divisor)
                }
                _ => return None,
            };
        }
        Some(total)
    }

    fn operand(&mut self) -> Option<Value> {
        self.skip_space();
        let start = self.at;
        self.at += 1;
        Some(match self.tokens.get(start)? {
            Token::Number(value) => Value::Number(*value),
            Token::Percent(value) => Value::Length(Length::fraction(value / 100.0)),
            Token::Dimension(value, unit) => match degrees(*value, unit) {
                Some(angle) => Value::Angle(angle),
                None => Value::Length(Length::points(value * self.units.size(unit)?)),
            },
            Token::Ident(name) if name.eq_ignore_ascii_case("pi") => {
                Value::Number(std::f32::consts::PI)
            }
            Token::Ident(name) if name.eq_ignore_ascii_case("e") => {
                Value::Number(std::f32::consts::E)
            }
            Token::Open('(') => self.nested("calc", start)?,
            Token::Function(name) => self.nested(&name.to_ascii_lowercase(), start)?,
            _ => return None,
        })
    }

    /// Evaluates the function or parenthesis at `start` and goes on behind it.
    fn nested(&mut self, name: &str, start: usize) -> Option<Value> {
        let close = matching_close(self.tokens, start);
        self.at = close + 1;
        function(
            name,
            self.tokens.get(start + 1..close)?,
            self.units,
            self.depth + 1,
        )
    }
}

fn evaluate(tokens: &[Token], units: &Units, depth: usize) -> Option<Value> {
    if depth > MAX_NESTING {
        return None;
    }
    let mut evaluator = Evaluator {
        tokens: trim(tokens),
        at: 0,
        units,
        depth,
    };
    let value = evaluator.sum()?;
    (evaluator.at >= evaluator.tokens.len()).then_some(value)
}

fn function(name: &str, inner: &[Token], units: &Units, depth: usize) -> Option<Value> {
    if name == "calc" || name == "-webkit-calc" {
        return evaluate(inner, units, depth);
    }
    let parts = split_commas(inner);
    let is_open = |part: &[Token]| matches!(part, [token] if token.is_ident("none"));
    let values = parts
        .iter()
        .filter(|part| name != "clamp" || !is_open(part))
        .map(|part| evaluate(part, units, depth))
        .collect::<Option<Vec<Value>>>()?;
    match (name, parts.as_slice()) {
        ("min", [_, ..]) => extreme(values, Extreme::Smallest),
        ("max", [_, ..]) => extreme(values, Extreme::Largest),
        ("clamp", [least, _, most]) => {
            let mut values = values.into_iter();
            let least = if is_open(least) { None } else { values.next() };
            let mut value = values.next()?;
            if !is_open(most) {
                value = extreme(vec![value, values.next()?], Extreme::Smallest)?;
            }
            match least {
                Some(least) => extreme(vec![least, value], Extreme::Largest),
                None => Some(value),
            }
        }
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Extreme {
    Smallest,
    Largest,
}

/// Returns the smallest or largest of values of the same kind.
fn extreme(values: Vec<Value>, which: Extreme) -> Option<Value> {
    let pick = if which == Extreme::Smallest {
        f32::min
    } else {
        f32::max
    };
    if values.iter().all(|value| matches!(value, Value::Length(_))) {
        let lengths: Vec<Length> = values
            .into_iter()
            .filter_map(|value| match value {
                Value::Length(length) => Some(length),
                _ => None,
            })
            .collect();
        if !lengths.iter().any(Length::has_percent) {
            let points = lengths
                .iter()
                .map(|length| length.resolve(0.0))
                .reduce(pick)?;
            return Some(Value::Length(Length::points(points)));
        }
        let math = if which == Extreme::Smallest {
            Math::Smallest(lengths)
        } else {
            Math::Largest(lengths)
        };
        return Some(Value::Length(Length::Math(Arc::new(math))));
    }
    values
        .into_iter()
        .map(Some)
        .reduce(|a, b| match (a?, b?) {
            (Value::Number(a), Value::Number(b)) => Some(Value::Number(pick(a, b))),
            (Value::Angle(a), Value::Angle(b)) => Some(Value::Angle(pick(a, b))),
            _ => None,
        })
        .flatten()
}

fn single_value(tokens: &[Token], units: &Units) -> Option<Value> {
    match tokens {
        [_] | [Token::Function(_), ..] => evaluate(tokens, units, 0),
        _ => None,
    }
}

pub(crate) fn number(tokens: &[Token], units: &Units) -> Option<f32> {
    match single_value(tokens, units)? {
        Value::Number(value) if value.is_finite() => Some(value),
        _ => None,
    }
}

pub(crate) fn integer(tokens: &[Token], units: &Units) -> Option<i32> {
    let value = number(tokens, units)?;
    let is_math = matches!(tokens.first(), Some(Token::Function(_)));
    (is_math || value.fract() == 0.0).then(|| value.round() as i32)
}

/// Reads a number or a percentage, where 100% is 1.
pub(crate) fn number_or_percent(tokens: &[Token], units: &Units) -> Option<f32> {
    match tokens {
        [Token::Percent(value)] => Some(value / 100.0),
        _ => number(tokens, units),
    }
}

/// Reads an angle in degrees.
pub(crate) fn angle(tokens: &[Token], units: &Units) -> Option<f32> {
    match single_value(tokens, units)? {
        Value::Angle(value) if value.is_finite() => Some(value),
        Value::Number(0.0) => Some(0.0),
        _ => None,
    }
}

/// Reads a length or percentage. A bare 0 is a length.
pub(crate) fn length(tokens: &[Token], units: &Units) -> Option<Length> {
    match single_value(tokens, units)? {
        Value::Length(length) => Some(length),
        Value::Number(0.0) => Some(Length::ZERO),
        _ => None,
    }
}

pub(crate) fn positive_length(tokens: &[Token], units: &Units) -> Option<Length> {
    length(tokens, units).filter(|length| !length.is_negative())
}

/// Reads a length that is not a percentage, in points.
pub(crate) fn points(tokens: &[Token], units: &Units) -> Option<f32> {
    let length = length(tokens, units)?;
    (!length.has_percent()).then(|| length.resolve(0.0))
}

pub(crate) fn positive_points(tokens: &[Token], units: &Units) -> Option<f32> {
    points(tokens, units).filter(|&points| points >= 0.0)
}

pub(crate) fn size(tokens: &[Token], units: &Units) -> Option<Size> {
    if let [Token::Ident(word)] = tokens {
        return Some(match word.to_ascii_lowercase().as_str() {
            "auto" | "none" => Size::Auto,
            "min-content" | "-webkit-min-content" | "-moz-min-content" => Size::MinContent,
            "max-content" | "-webkit-max-content" | "-moz-max-content" | "intrinsic" => {
                Size::MaxContent
            }
            "fit-content" | "-webkit-fit-content" | "-moz-fit-content" => Size::FitContent,
            "stretch" | "-webkit-fill-available" | "-moz-available" => {
                Size::Length(Length::fraction(1.0))
            }
            _ => return None,
        });
    }
    positive_length(tokens, units).map(Size::Length)
}

#[cfg(test)]
mod tests {
    use super::super::token::tokenize;
    use super::*;

    const UNITS: Units = Units {
        font_size: 10.0,
        root_font_size: 12.0,
        line_height: 15.0,
        viewport: (400.0, 600.0),
    };

    fn resolved(text: &str) -> Option<f32> {
        length(&tokenize(text), &UNITS).map(|length| length.resolve(200.0))
    }

    #[test]
    fn units_become_points() {
        for (text, points) in [
            ("16px", 12.0),
            ("1in", 72.0),
            ("2em", 20.0),
            ("2rem", 24.0),
            ("10vw", 40.0),
            ("50%", 100.0),
            ("0", 0.0),
        ] {
            assert_eq!(resolved(text), Some(points), "{text}");
        }
        assert_eq!(resolved("5"), None);
        assert_eq!(resolved("5blah"), None);
    }

    #[test]
    fn math_mixes_units() {
        for (text, points) in [
            ("calc(100% - 2em)", 180.0),
            ("calc((1pt + 2pt) * 3 / 2)", 4.5),
            ("min(50%, 30pt)", 30.0),
            ("max(50%, 30pt)", 100.0),
            ("clamp(10pt, 1%, 20pt)", 10.0),
            ("calc(10pt + min(10%, 30pt) * 2)", 50.0),
        ] {
            assert_eq!(resolved(text), Some(points), "{text}");
        }
        for text in [
            "calc(1px + 1)",
            "calc(1px / 0)",
            "calc()",
            "calc(1px * 1px)",
            "min()",
        ] {
            assert_eq!(resolved(text), None, "{text}");
        }
        assert_eq!(resolved(&"calc(".repeat(50_000)), None);
    }

    #[test]
    fn angles_and_numbers() {
        assert_eq!(angle(&tokenize("0.5turn"), &UNITS), Some(180.0));
        assert_eq!(number(&tokenize("calc(1 + 2 * 3)"), &UNITS), Some(7.0));
        assert_eq!(integer(&tokenize("1.5"), &UNITS), None);
    }
}
