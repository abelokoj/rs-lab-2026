//! Reading style sheets into rules.

use std::sync::Arc;

use super::media::{MediaContext, MediaList};
use super::page::PageRule;
use super::properties;
use super::selector::{Selector, parse_selector_list};
use super::token::{
    Token, matching_close, split_at_top, split_commas, split_spaces, tokenize, trim,
};
use crate::html::resource::resolve_reference;

/// At-rules nested deeper than this are ignored.
const MAX_NESTING: usize = 16;

/// Most rules read from one style sheet.
const MAX_RULES: usize = 200_000;

/// Most tokens in the value of one declaration.
const MAX_VALUE: usize = 20_000;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Declaration {
    /// The property in lower case, except for custom properties, which keep their case.
    pub(crate) name: Box<str>,
    pub(crate) value: Box<[Token]>,
    pub(crate) is_important: bool,
}

/// The conditions of the `@media` rules around a rule.
#[derive(Debug)]
pub(crate) struct Condition {
    media: MediaList,
    outer: Option<Arc<Self>>,
}

impl Condition {
    pub(crate) fn holds(&self, context: &MediaContext) -> bool {
        let mut condition = Some(self);
        while let Some(current) = condition {
            if !current.media.matches(context) {
                return false;
            }
            condition = current.outer.as_deref();
        }
        true
    }
}

#[derive(Debug)]
pub(crate) struct StyleRule {
    pub(crate) selectors: Vec<Selector>,
    pub(crate) declarations: Arc<[Declaration]>,
    pub(crate) condition: Option<Arc<Condition>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FontSource {
    /// Address of a font file.
    Url(String),
    /// Name of an installed font.
    Local(String),
}

/// An `@font-face` rule.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FontFace {
    pub(crate) family: String,
    pub(crate) sources: Vec<FontSource>,
    /// Lightest and heaviest weight the font covers.
    pub(crate) weight: (f32, f32),
    /// Narrowest and widest stretch percentage the font covers (`100.0` is `normal`).
    pub(crate) stretch: (f32, f32),
    pub(crate) is_italic: bool,
    /// Inclusive Unicode code point ranges covered by this face; empty means all code points.
    pub(crate) unicode_range: Arc<[(u32, u32)]>,
}

impl FontFace {
    /// Whether this `@font-face` covers `c` according to its `unicode-range` descriptor.
    pub(crate) fn covers_char(&self, c: char) -> bool {
        unicode_ranges_contain(&self.unicode_range, c)
    }
}

/// Whether `c` falls within `ranges` (an empty slice stands for the universal range `U+0-10FFFF`).
pub(crate) fn unicode_ranges_contain(ranges: &[(u32, u32)], c: char) -> bool {
    if ranges.is_empty() {
        return true;
    }
    let code = u32::from(c);
    ranges
        .iter()
        .any(|&(start, end)| (start..=end).contains(&code))
}

/// An `@import` rule.
#[derive(Debug)]
pub(crate) struct Import {
    pub(crate) address: String,
    media: MediaList,
}

impl Import {
    pub(crate) fn applies(&self, context: &MediaContext) -> bool {
        self.media.matches(context)
    }
}

/// The rules of one style sheet.
#[derive(Debug, Default)]
pub(crate) struct Stylesheet {
    pub(crate) rules: Vec<StyleRule>,
    pub(crate) pages: Vec<PageRule>,
    pub(crate) fonts: Vec<FontFace>,
    pub(crate) imports: Vec<Import>,
    /// The `media` attribute of the element that brought the sheet.
    media: MediaList,
}

impl Stylesheet {
    /// Reads a style sheet. References in it start from the folder of `base`.
    pub(crate) fn parse(text: &str, base: &str) -> Self {
        let mut tokens = tokenize(text);
        for token in &mut tokens {
            if let Token::Url(address) = token {
                *address = resolve_reference(base, address).into();
            }
        }
        let mut sheet = Self::default();
        sheet.read_rules(&tokens, base, None, 0);
        sheet
    }

    pub(crate) fn with_media(mut self, media: &str) -> Self {
        self.media = MediaList::parse(&tokenize(media));
        self
    }

    pub(crate) fn applies(&self, context: &MediaContext) -> bool {
        self.media.matches(context)
    }

    fn read_rules(
        &mut self,
        tokens: &[Token],
        base: &str,
        condition: Option<&Arc<Condition>>,
        depth: usize,
    ) {
        let mut at = 0;
        while let Some(token) = tokens.get(at) {
            match token {
                Token::Whitespace | Token::Semicolon | Token::Close(_) => at += 1,
                Token::AtKeyword(name) => {
                    let (prelude, block, next) = rule_parts(tokens, at + 1, Ends::AtSemicolon);
                    at = next;
                    let name = name.to_ascii_lowercase();
                    self.read_at_rule(&name, prelude, block, base, condition, depth);
                }
                _ => {
                    let (prelude, block, next) = rule_parts(tokens, at, Ends::AtBlock);
                    at = next;
                    if let Some(block) = block {
                        self.read_style_rule(prelude, block, condition);
                    }
                }
            }
        }
    }

    fn read_style_rule(
        &mut self,
        prelude: &[Token],
        block: &[Token],
        condition: Option<&Arc<Condition>>,
    ) {
        if self.rules.len() >= MAX_RULES {
            return;
        }
        let Some(selectors) = parse_selector_list(prelude) else {
            return;
        };
        let (declarations, _) = parse_declarations(block);
        if !declarations.is_empty() {
            self.rules.push(StyleRule {
                selectors,
                declarations: declarations.into(),
                condition: condition.cloned(),
            });
        }
    }

    fn read_at_rule(
        &mut self,
        name: &str,
        prelude: &[Token],
        block: Option<&[Token]>,
        base: &str,
        condition: Option<&Arc<Condition>>,
        depth: usize,
    ) {
        let Some(block) = block else {
            if name == "import" {
                self.read_import(prelude, base);
            }
            return;
        };
        if depth >= MAX_NESTING {
            return;
        }
        match name {
            "media" => {
                let inner = Arc::new(Condition {
                    media: MediaList::parse(prelude),
                    outer: condition.cloned(),
                });
                self.read_rules(block, base, Some(&inner), depth + 1);
            }
            "supports" if supports(prelude, 0) => {
                self.read_rules(block, base, condition, depth + 1);
            }
            // Layers would only change the order of rules that conflict.
            "layer" => self.read_rules(block, base, condition, depth + 1),
            "font-face" => self.fonts.extend(font_face(block, base)),
            "page" => {
                let (declarations, nested) = parse_declarations(block);
                if let Some(mut rules) = PageRule::parse(prelude, declarations, &nested) {
                    for rule in &mut rules {
                        rule.condition = condition.cloned();
                    }
                    self.pages.extend(rules);
                }
            }
            _ => {}
        }
    }

    fn read_import(&mut self, prelude: &[Token], base: &str) {
        let (address, media) = match prelude {
            [Token::Url(address), rest @ ..] => (address.to_string(), rest),
            [Token::String(address), rest @ ..] => (resolve_reference(base, address), rest),
            _ => return,
        };
        self.imports.push(Import {
            address,
            media: MediaList::parse(media),
        });
    }
}

/// What ends a rule.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ends {
    /// Only a block.
    AtBlock,
    /// A block or a semicolon.
    AtSemicolon,
}

/// Returns what comes before the block of a rule, the inside of the block, and where to go on.
fn rule_parts(tokens: &[Token], start: usize, ends: Ends) -> (&[Token], Option<&[Token]>, usize) {
    let mut at = start;
    while let Some(token) = tokens.get(at) {
        match token {
            Token::Open('{') => {
                let close = matching_close(tokens, at);
                let block = &tokens[at + 1..close.max(at + 1)];
                return (trim(&tokens[start..at]), Some(block), close + 1);
            }
            Token::Open(_) | Token::Function(_) => at = matching_close(tokens, at) + 1,
            Token::Semicolon if ends == Ends::AtSemicolon => {
                return (trim(&tokens[start..at]), None, at + 1);
            }
            _ => at += 1,
        }
    }
    (trim(&tokens[start.min(tokens.len())..]), None, tokens.len())
}

/// An at-rule inside a block: its name and the inside of its own block.
pub(crate) type NestedRule<'t> = (String, &'t [Token]);

/// Reads the inside of a block, or a `style` attribute.
pub(crate) fn parse_declarations(tokens: &[Token]) -> (Vec<Declaration>, Vec<NestedRule<'_>>) {
    let mut declarations = Vec::new();
    let mut nested = Vec::new();
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        match token {
            Token::Whitespace | Token::Semicolon => at += 1,
            Token::AtKeyword(name) => {
                let (_, block, next) = rule_parts(tokens, at + 1, Ends::AtSemicolon);
                at = next;
                nested.extend(block.map(|block| (name.to_ascii_lowercase(), block)));
            }
            _ => {
                let mut end = at;
                while let Some(token) = tokens.get(end) {
                    match token {
                        Token::Semicolon => break,
                        Token::Open(_) | Token::Function(_) => {
                            end = matching_close(tokens, end) + 1;
                        }
                        _ => end += 1,
                    }
                }
                let end = end.min(tokens.len());
                declarations.extend(declaration(&tokens[at..end]));
                at = end + 1;
            }
        }
    }
    (declarations, nested)
}

pub(crate) fn parse_style_attribute(text: &str, base: &str) -> Vec<Declaration> {
    let mut tokens = tokenize(text);
    for token in &mut tokens {
        if let Token::Url(address) = token {
            *address = resolve_reference(base, address).into();
        }
    }
    parse_declarations(&tokens).0
}

fn declaration(tokens: &[Token]) -> Option<Declaration> {
    let (Token::Ident(name), rest) = tokens.split_first()? else {
        return None;
    };
    let [Token::Colon, value @ ..] = trim(rest) else {
        return None;
    };
    let mut value = trim(value);
    let mut is_important = false;
    if let [before @ .., Token::Ident(word)] = value
        && let [before @ .., Token::Delim('!')] = trim(before)
        && word.eq_ignore_ascii_case("important")
    {
        is_important = true;
        value = trim(before);
    }
    let is_custom = name.starts_with("--");
    let is_usable = value.len() <= MAX_VALUE
        && !value.contains(&Token::Bad)
        && (is_custom || !value.is_empty());
    is_usable.then(|| Declaration {
        name: if is_custom {
            name.clone()
        } else {
            properties::canonical_name(&name.to_ascii_lowercase()).into()
        },
        value: value.into(),
        is_important,
    })
}

/// Evaluates the condition of a `@supports` rule.
fn supports(tokens: &[Token], depth: usize) -> bool {
    if depth >= MAX_NESTING {
        return false;
    }
    let tokens = trim(tokens);
    if let [Token::Ident(not), rest @ ..] = tokens
        && not.eq_ignore_ascii_case("not")
    {
        return !supports(rest, depth + 1);
    }
    for (word, is_any) in [("or", true), ("and", false)] {
        let parts = split_at_top(tokens, |token| token.is_ident(word));
        if parts.len() > 1 {
            let mut results = parts.iter().map(|part| supports(part, depth + 1));
            return if is_any {
                results.any(|holds| holds)
            } else {
                results.all(|holds| holds)
            };
        }
    }
    match tokens {
        [Token::Open('('), inner @ .., Token::Close(')')] => match declaration(trim(inner)) {
            Some(declaration) => properties::is_known(&declaration.name),
            None => supports(inner, depth + 1),
        },
        [Token::Function(name), inner @ .., Token::Close(')')] => {
            name.eq_ignore_ascii_case("selector") && parse_selector_list(inner).is_some()
        }
        _ => false,
    }
}

fn font_face(block: &[Token], base: &str) -> Option<FontFace> {
    let mut face = FontFace {
        family: String::new(),
        sources: Vec::new(),
        weight: (400.0, 400.0),
        stretch: (100.0, 100.0),
        is_italic: false,
        unicode_range: Arc::default(),
    };
    let stretch_part = |part: &[Token]| -> Option<f32> {
        match part {
            [Token::Ident(word)] => properties::font_stretch_keyword(word),
            [Token::Percent(pct)] if *pct >= 0.0 => Some(pct.clamp(0.0, 1000.0)),
            _ => None,
        }
    };
    for declaration in parse_declarations(block).0 {
        let value = &declaration.value;
        match &*declaration.name {
            "font-family" => face.family = family_name(value)?,
            "src" => {
                face.sources = split_commas(value)
                    .into_iter()
                    .filter_map(|source| match source {
                        [Token::Url(address), ..] => Some(FontSource::Url(address.to_string())),
                        [Token::String(address), ..] => {
                            Some(FontSource::Url(resolve_reference(base, address)))
                        }
                        [Token::Function(name), ..] if name.eq_ignore_ascii_case("local") => {
                            let end = matching_close(source, 0).min(source.len());
                            family_name(&source[1..end]).map(FontSource::Local)
                        }
                        _ => None,
                    })
                    .collect();
            }
            "font-weight" => {
                let weights: Vec<f32> = split_spaces(value)
                    .into_iter()
                    .filter_map(|part| match part {
                        [Token::Number(weight)] => Some(*weight),
                        [Token::Ident(word)] if word.eq_ignore_ascii_case("bold") => Some(700.0),
                        [Token::Ident(word)] if word.eq_ignore_ascii_case("normal") => Some(400.0),
                        _ => None,
                    })
                    .collect();
                if let (Some(&first), Some(&last)) = (weights.first(), weights.last()) {
                    face.weight = (first.min(last), first.max(last));
                }
            }
            "font-stretch" => {
                let parts = split_spaces(value);
                if matches!(parts.as_slice(), [[tok]] if tok.is_ident("auto")) {
                    face.stretch = (0.0, 1000.0);
                } else if (1..=2).contains(&parts.len()) {
                    let parsed: Option<Vec<f32>> = parts.into_iter().map(stretch_part).collect();
                    if let Some(vals) = parsed
                        && let (Some(&first), Some(&last)) = (vals.first(), vals.last())
                    {
                        face.stretch = (first.min(last), first.max(last));
                    }
                }
            }
            "font-style" => {
                face.is_italic = matches!(value.first(), Some(Token::Ident(word))
                    if word.eq_ignore_ascii_case("italic") || word.eq_ignore_ascii_case("oblique"));
            }
            "unicode-range" => {
                let parts = split_commas(value);
                let parsed: Option<Vec<(u32, u32)>> = parts
                    .into_iter()
                    .map(|part| match part {
                        [Token::UnicodeRange(start, end)] => Some((*start, *end)),
                        _ => None,
                    })
                    .collect();
                if let Some(ranges) = parsed.filter(|r| !r.is_empty()) {
                    face.unicode_range = ranges.into();
                }
            }
            _ => {}
        }
    }
    (!face.family.is_empty() && !face.sources.is_empty()).then_some(face)
}

/// Reads one font family: a string, or words separated by spaces.
pub(crate) fn family_name(tokens: &[Token]) -> Option<String> {
    match trim(tokens) {
        [Token::String(name)] => Some(name.trim().to_owned()),
        words => {
            let words: Option<Vec<&str>> = words
                .iter()
                .filter(|token| **token != Token::Whitespace)
                .map(|token| match token {
                    Token::Ident(word) => Some(&**word),
                    _ => None,
                })
                .collect();
            words
                .map(|words| words.join(" "))
                .filter(|name| !name.is_empty())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_survive_errors_around_them() {
        let sheet = Stylesheet::parse(
            "p { color: red; bad; margin 3; padding: 1px !important } \
             a:nope { color: blue } @unknown x { y: z } @charset \"utf-8\"; \
             div, b { width: calc(1px + (2px)) }",
            "",
        );
        assert_eq!(sheet.rules.len(), 2);
        let first = &sheet.rules[0].declarations;
        assert_eq!(first.len(), 2);
        assert!(first[1].is_important);
        assert_eq!(sheet.rules[1].selectors.len(), 2);
    }

    #[test]
    fn references_start_from_the_sheet() {
        let sheet = Stylesheet::parse(
            "@import 'more.css' screen; \
             @font-face { font-family: My Font; \
             src: local('Other') format('truetype'), url(../f/a.ttf) format('truetype'); \
             font-weight: bold }",
            "css/main.css",
        );
        assert_eq!(sheet.imports[0].address, "/css/more.css");
        let face = &sheet.fonts[0];
        assert_eq!(face.family, "My Font");
        assert_eq!(face.weight, (700.0, 700.0));
        assert_eq!(face.sources[0], FontSource::Local("Other".to_owned()));
        assert_eq!(face.sources[1], FontSource::Url("/f/a.ttf".to_owned()));
    }

    #[test]
    fn supports_conditions() {
        let holds = |text: &str| supports(&tokenize(text), 0);
        assert!(holds("(display: grid)"));
        assert!(!holds("(dance: wild)"));
        assert!(holds("not (dance: wild)"));
        assert!(holds("(dance: wild) or ((color: red) and (width: 1px))"));
        assert!(!holds(&"(".repeat(10_000)));
    }

    #[test]
    fn nested_media_rules_are_kept_with_their_conditions() {
        let sheet = Stylesheet::parse("@media print { @media all { p { color: red } } }", "");
        let condition = sheet.rules[0].condition.as_ref().expect("a condition");
        assert!(!condition.holds(&MediaContext::default()));
    }

    #[test]
    fn font_face_parses_unicode_range_and_font_stretch() {
        let sheet = Stylesheet::parse(
            "@font-face { \
               font-family: 'Subset'; \
               src: url(sub.ttf); \
               font-stretch: condensed 125%; \
               unicode-range: U+0400-04FF, U+4E00-9FFF, U+00??; \
             }",
            "",
        );
        let face = &sheet.fonts[0];
        assert_eq!(face.stretch, (75.0, 125.0));
        assert_eq!(
            &*face.unicode_range,
            &[(0x0400, 0x04FF), (0x4E00, 0x9FFF), (0x0000, 0x00FF)]
        );
        assert!(face.covers_char('A'));
        assert!(face.covers_char('\u{0416}'));
        assert!(face.covers_char('\u{6C34}'));
        assert!(!face.covers_char('\u{03B1}'));
    }
}
