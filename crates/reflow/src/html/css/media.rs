//! Media queries (Media Queries Level 4).

use super::token::{Token, split_at_top, split_commas, trim};

/// Conditions nested deeper than this count as unknown.
const MAX_NESTING: usize = 16;

/// What media queries ask about.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MediaContext {
    /// Page width in points.
    pub(crate) width: f32,
    /// Page height in points; 0 for endless pages.
    pub(crate) height: f32,
    /// Default text size in points.
    pub(crate) font_size: f32,
}

impl Default for MediaContext {
    fn default() -> Self {
        Self {
            width: 420.0,
            height: 595.0,
            font_size: 12.0,
        }
    }
}

/// A comma-separated list of queries; an empty one always matches.
#[derive(Debug, Default)]
pub(crate) struct MediaList {
    queries: Vec<Vec<Token>>,
}

impl MediaList {
    pub(crate) fn parse(tokens: &[Token]) -> Self {
        let queries = split_commas(tokens)
            .into_iter()
            .filter(|query| !query.is_empty())
            .map(<[Token]>::to_vec)
            .collect();
        Self { queries }
    }

    pub(crate) fn matches(&self, context: &MediaContext) -> bool {
        self.queries.is_empty()
            || self
                .queries
                .iter()
                .any(|query| evaluate(query, context, 0) == Some(true))
    }
}

/// Returns `None` for conditions that are not understood, which `not` does not turn into a match.
fn evaluate(tokens: &[Token], context: &MediaContext, depth: usize) -> Option<bool> {
    if depth >= MAX_NESTING {
        return None;
    }
    let tokens = trim(tokens);
    if let [Token::Ident(word), rest @ ..] = tokens {
        if word.eq_ignore_ascii_case("not") {
            return evaluate(rest, context, depth + 1).map(|holds| !holds);
        }
        if word.eq_ignore_ascii_case("only") {
            return evaluate(rest, context, depth + 1);
        }
    }
    let alternatives = split_at_top(tokens, |token| token.is_ident("or"));
    if alternatives.len() > 1 {
        let results: Vec<Option<bool>> = alternatives
            .iter()
            .map(|part| evaluate(part, context, depth + 1))
            .collect();
        return if results.contains(&Some(true)) {
            Some(true)
        } else {
            results
                .into_iter()
                .collect::<Option<Vec<bool>>>()
                .map(|_| false)
        };
    }
    let parts = split_at_top(tokens, |token| token.is_ident("and"));
    if parts.len() > 1 {
        let results: Vec<Option<bool>> = parts
            .iter()
            .map(|part| evaluate(part, context, depth + 1))
            .collect();
        return if results.contains(&Some(false)) {
            Some(false)
        } else {
            results
                .into_iter()
                .collect::<Option<Vec<bool>>>()
                .map(|_| true)
        };
    }
    match tokens {
        // Pages are shown on a screen first; rules for paper usually assume a paper size.
        [Token::Ident(kind)] => Some(
            ["all", "screen"]
                .iter()
                .any(|k| kind.eq_ignore_ascii_case(k)),
        ),
        [Token::Open('('), inner @ .., Token::Close(')')] => {
            let inner = trim(inner);
            match inner.first() {
                Some(Token::Open('(')) => evaluate(inner, context, depth + 1),
                Some(Token::Ident(word)) if word.eq_ignore_ascii_case("not") => {
                    evaluate(inner, context, depth + 1)
                }
                _ => feature(inner, context),
            }
        }
        _ => None,
    }
}

/// Evaluates a feature test: `name`, `name: value`, or a comparison.
fn feature(tokens: &[Token], context: &MediaContext) -> Option<bool> {
    if let [Token::Ident(name), rest @ ..] = tokens {
        let name = name.to_ascii_lowercase();
        match trim(rest) {
            [] => {
                return Some(match name.as_str() {
                    "width" | "height" | "color" | "aspect-ratio" | "orientation" => true,
                    "monochrome" | "grid" | "hover" | "pointer" => false,
                    _ => return None,
                });
            }
            [Token::Colon, value @ ..] => return named_value(&name, trim(value), context),
            _ => {}
        }
    }
    // A comparison such as `width >= 30em` or `10em < width <= 20em`.
    let is_operator = |token: &Token| matches!(token, Token::Delim('<' | '>' | '='));
    let mut holds = true;
    let mut left: Option<f32> = None;
    let mut operator = String::new();
    for part in tokens.chunk_by(|a, b| is_operator(a) == is_operator(b)) {
        if part.first().is_some_and(is_operator) {
            operator = part
                .iter()
                .map(|token| if let Token::Delim(c) = token { *c } else { ' ' })
                .collect();
            continue;
        }
        let part = trim(part);
        let value = match part {
            [Token::Ident(name)] => measured(&name.to_ascii_lowercase(), context)?,
            _ => length_or_ratio(part, context)?,
        };
        if let Some(left) = left {
            holds &= match operator.as_str() {
                "<" => left < value,
                "<=" => left <= value,
                ">" => left > value,
                ">=" => left >= value,
                "=" => (left - value).abs() < 0.01,
                _ => return None,
            };
        }
        left = Some(value);
    }
    (!operator.is_empty()).then_some(holds)
}

fn named_value(name: &str, value: &[Token], context: &MediaContext) -> Option<bool> {
    match (name, value) {
        ("orientation", [Token::Ident(word)]) => {
            let is_portrait = context.height == 0.0 || context.height >= context.width;
            return Some(word.eq_ignore_ascii_case(if is_portrait {
                "portrait"
            } else {
                "landscape"
            }));
        }
        ("prefers-color-scheme", [Token::Ident(word)]) => {
            return Some(word.eq_ignore_ascii_case("light"));
        }
        ("overflow-block", [Token::Ident(word)]) => {
            return Some(word.eq_ignore_ascii_case("paged"));
        }
        (
            "hover" | "any-hover" | "pointer" | "any-pointer" | "update" | "scripting",
            [Token::Ident(word)],
        ) => return Some(word.eq_ignore_ascii_case("none")),
        ("prefers-reduced-motion", [Token::Ident(word)]) => {
            return Some(word.eq_ignore_ascii_case("reduce"));
        }
        _ => {}
    }
    let wanted = length_or_ratio(value, context)?;
    if let Some(name) = name.strip_prefix("min-") {
        return Some(measured(name, context)? >= wanted);
    }
    if let Some(name) = name.strip_prefix("max-") {
        return Some(measured(name, context)? <= wanted);
    }
    Some((measured(name, context)? - wanted).abs() < 0.01)
}

fn measured(name: &str, context: &MediaContext) -> Option<f32> {
    // An endless page is taller than any limit.
    let height = if context.height > 0.0 {
        context.height
    } else {
        f32::MAX
    };
    match name.strip_prefix("device-").unwrap_or(name) {
        "width" => Some(context.width),
        "height" => Some(height),
        "aspect-ratio" => Some(context.width / height),
        "resolution" => Some(1.0),
        "color" => Some(8.0),
        "monochrome" | "grid" | "color-index" => Some(0.0),
        _ => None,
    }
}

fn length_or_ratio(tokens: &[Token], context: &MediaContext) -> Option<f32> {
    let parts: Vec<&Token> = tokens.iter().filter(|t| **t != Token::Whitespace).collect();
    match parts.as_slice() {
        [Token::Number(value)] => Some(*value),
        [Token::Number(over), Token::Delim('/'), Token::Number(under)] if *under > 0.0 => {
            Some(over / under)
        }
        [Token::Dimension(value, unit)] => {
            let scale = match &**unit {
                "em" | "rem" => context.font_size,
                "ex" | "ch" => context.font_size / 2.0,
                "dppx" | "x" => 1.0,
                "dpi" => 1.0 / 96.0,
                "dpcm" => 2.54 / 96.0,
                unit => super::values::absolute_unit(unit)?,
            };
            Some(value * scale)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::token::tokenize;
    use super::*;

    fn matches(query: &str) -> bool {
        let context = MediaContext {
            width: 300.0,
            height: 600.0,
            font_size: 12.0,
        };
        MediaList::parse(&tokenize(query)).matches(&context)
    }

    #[test]
    fn types_and_lists() {
        assert!(matches(""));
        assert!(matches("print, screen"));
        assert!(!matches("print"));
        assert!(matches("not print"));
        assert!(!matches("amzn-mobi"));
        assert!(matches("only screen and (color)"));
    }

    #[test]
    fn sizes() {
        // 300 points are 400 CSS pixels.
        assert!(matches("(min-width: 400px)"));
        assert!(!matches("(min-width: 401px)"));
        assert!(matches(
            "screen and (max-width: 30em) and (orientation: portrait)"
        ));
        assert!(matches("(200px < width <= 400px)"));
        assert!(!matches("(width > 400px)"));
        assert!(matches("(min-width: 900px) or (height >= 100px)"));
        assert!(!matches("(aspect-ratio: 2/1)"));
    }

    #[test]
    fn unknown_conditions_never_match() {
        assert!(!matches("(shape: round)"));
        assert!(!matches("not (shape: round)"));
        assert!(!matches(&"(".repeat(1000)));
    }
}
