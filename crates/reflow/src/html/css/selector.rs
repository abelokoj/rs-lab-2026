//! Selectors: parsing, specificity, and matching (Selectors Level 3 and part of Level 4).

use std::collections::HashMap;

use super::token::{Token, matching_close, split_commas, trim};
use crate::html::dom::{Dom, Namespace, NodeId};

/// `:is()` and `:not()` nested deeper than this make a selector invalid.
const MAX_NESTING: usize = 8;

/// Most compounds in one selector; matching recurses this deep.
const MAX_COMPOUNDS: usize = 64;

/// Added to the specificity for each ID, class, or element name. Counts stay below 1024.
const ID: u32 = 1 << 20;
const CLASS: u32 = 1 << 10;
const TAG: u32 = 1;

/// A part of an element, or a box it generates, that has its own style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PseudoKind {
    Before,
    After,
    Marker,
    FirstLetter,
    FirstLine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
    NextSibling,
    LaterSibling,
}

#[derive(Debug, Clone, PartialEq)]
struct Compound {
    simple: Vec<Simple>,
    /// How this compound relates to the next one to its left.
    combinator: Combinator,
}

/// A complex selector with its specificity.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Selector {
    /// From right to left.
    compounds: Vec<Compound>,
    pub(crate) pseudo: Option<PseudoKind>,
    pub(crate) specificity: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttributeTest {
    Exists,
    Equals,
    Word,
    Language,
    Prefix,
    Suffix,
    Contains,
}

#[derive(Debug, Clone, PartialEq)]
enum Simple {
    Tag(Box<str>),
    Id(Box<str>),
    Class(Box<str>),
    Attribute {
        name: Box<str>,
        test: AttributeTest,
        value: Box<str>,
        ignore_case: bool,
    },
    Root,
    Empty,
    Link,
    Checked,
    Disabled,
    Enabled,
    Language(Vec<Box<str>>),
    /// `:nth-child(an+b)` and its relatives.
    Nth {
        step: i32,
        offset: i32,
        from_end: bool,
        of_type: bool,
        of: Vec<Selector>,
    },
    OnlyChild {
        of_type: bool,
    },
    Not(Vec<Selector>),
    Any(Vec<Selector>),
    /// States that pages never have, such as `:hover`.
    Never,
}

/// The key under which a rule is filed, so that most rules need not be tried on an element.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Key<'s> {
    Id(&'s str),
    Class(&'s str),
    Tag(&'s str),
    Any,
}

impl Selector {
    /// Returns the most selective name that an element must have to match.
    pub(crate) fn key(&self) -> Key<'_> {
        let first = self.compounds.first();
        let simple = first.map(|c| c.simple.as_slice()).unwrap_or_default();
        let mut key = Key::Any;
        for test in simple {
            match test {
                Simple::Id(id) => return Key::Id(id),
                Simple::Class(class) => key = Key::Class(class),
                Simple::Tag(tag) if key == Key::Any => key = Key::Tag(tag),
                _ => {}
            }
        }
        key
    }
}

/// Parses a comma-separated list. One mistake makes the whole list invalid, as CSS demands.
pub(crate) fn parse_selector_list(tokens: &[Token]) -> Option<Vec<Selector>> {
    parse_list(tokens, 0)
}

fn parse_list(tokens: &[Token], depth: usize) -> Option<Vec<Selector>> {
    split_commas(tokens)
        .into_iter()
        .map(|part| parse_selector(part, depth))
        .collect()
}

/// Parses the list inside `:is()` or `:where()`, where invalid selectors are left out.
fn parse_forgiving_list(tokens: &[Token], depth: usize) -> Vec<Selector> {
    split_commas(tokens)
        .into_iter()
        .filter_map(|part| parse_selector(part, depth))
        .collect()
}

fn parse_selector(tokens: &[Token], depth: usize) -> Option<Selector> {
    if depth > MAX_NESTING {
        return None;
    }
    let mut compounds: Vec<Compound> = Vec::new();
    let mut pseudo = None;
    let mut specificity = 0_u32;
    let mut at = 0;
    let mut combinator = Combinator::Descendant;
    while at < tokens.len() {
        // A pseudo-element is always last.
        if pseudo.is_some() || compounds.len() >= MAX_COMPOUNDS {
            return None;
        }
        let (simple, next) = parse_compound(tokens, at, depth, &mut pseudo, &mut specificity)?;
        if next == at {
            return None;
        }
        at = next;
        compounds.push(Compound { simple, combinator });
        let gap = at;
        while let Some(Token::Whitespace) = tokens.get(at) {
            at += 1;
        }
        combinator = match tokens.get(at) {
            Some(Token::Delim('>')) => Combinator::Child,
            Some(Token::Delim('+')) => Combinator::NextSibling,
            Some(Token::Delim('~')) => Combinator::LaterSibling,
            None => break,
            Some(_) if at > gap => {
                combinator = Combinator::Descendant;
                continue;
            }
            Some(_) => return None,
        };
        at += 1;
        while let Some(Token::Whitespace) = tokens.get(at) {
            at += 1;
        }
        if at == tokens.len() {
            return None;
        }
    }
    if compounds.is_empty() {
        return None;
    }
    // While parsing, a compound held its relation to the one before it; that is the one to its
    // left, which comes next in the reversed list.
    compounds.reverse();
    Some(Selector {
        compounds,
        pseudo,
        specificity,
    })
}

fn parse_compound(
    tokens: &[Token],
    start: usize,
    depth: usize,
    pseudo: &mut Option<PseudoKind>,
    specificity: &mut u32,
) -> Option<(Vec<Simple>, usize)> {
    let mut simple = Vec::new();
    let mut at = start;
    // Namespace prefixes are ignored, as in `svg|a` and `*|a`.
    if let [Token::Ident(_) | Token::Delim('*'), Token::Delim('|'), ..] = &tokens[at..] {
        at += 2;
    }
    match tokens.get(at) {
        Some(Token::Ident(name)) => {
            simple.push(Simple::Tag(name.to_ascii_lowercase().into()));
            *specificity += TAG;
            at += 1;
        }
        Some(Token::Delim('*')) => at += 1,
        _ => {}
    }
    while let Some(token) = tokens.get(at) {
        match token {
            Token::Hash(id) => {
                simple.push(Simple::Id(id.clone()));
                *specificity += ID;
                at += 1;
            }
            Token::Delim('.') => {
                let Some(Token::Ident(class)) = tokens.get(at + 1) else {
                    return None;
                };
                simple.push(Simple::Class(class.clone()));
                *specificity += CLASS;
                at += 2;
            }
            Token::Open('[') => {
                let close = matching_close(tokens, at);
                simple.push(parse_attribute(trim(tokens.get(at + 1..close)?))?);
                *specificity += CLASS;
                at = (close + 1).min(tokens.len());
            }
            Token::Colon => {
                let is_double = tokens.get(at + 1) == Some(&Token::Colon);
                at += if is_double { 2 } else { 1 };
                match tokens.get(at)? {
                    Token::Ident(name) => {
                        at += 1;
                        let name = name.to_ascii_lowercase();
                        if let Some(kind) = pseudo_element(&name, is_double) {
                            *pseudo = Some(kind);
                            *specificity += TAG;
                            // Nothing may follow, such as `::before:hover`.
                            return Some((simple, at));
                        }
                        if is_double {
                            return None;
                        }
                        simple.push(pseudo_class(&name)?);
                        *specificity += CLASS;
                    }
                    Token::Function(name) if !is_double => {
                        let close = matching_close(tokens, at);
                        let inner = trim(tokens.get(at + 1..close)?);
                        let (test, own) =
                            functional_pseudo_class(&name.to_ascii_lowercase(), inner, depth)?;
                        simple.push(test);
                        *specificity += own;
                        at = (close + 1).min(tokens.len());
                    }
                    _ => return None,
                }
            }
            _ => break,
        }
    }
    Some((simple, at))
}

fn pseudo_element(name: &str, is_double: bool) -> Option<PseudoKind> {
    match name {
        "before" => Some(PseudoKind::Before),
        "after" => Some(PseudoKind::After),
        "first-letter" => Some(PseudoKind::FirstLetter),
        "first-line" => Some(PseudoKind::FirstLine),
        "marker" if is_double => Some(PseudoKind::Marker),
        _ => None,
    }
}

fn pseudo_class(name: &str) -> Option<Simple> {
    let nth = |from_end, of_type| Simple::Nth {
        step: 0,
        offset: 1,
        from_end,
        of_type,
        of: Vec::new(),
    };
    Some(match name {
        "root" => Simple::Root,
        "empty" => Simple::Empty,
        "link" | "any-link" => Simple::Link,
        "checked" => Simple::Checked,
        "disabled" => Simple::Disabled,
        "enabled" => Simple::Enabled,
        "first-child" => nth(false, false),
        "last-child" => nth(true, false),
        "first-of-type" => nth(false, true),
        "last-of-type" => nth(true, true),
        "only-child" => Simple::OnlyChild { of_type: false },
        "only-of-type" => Simple::OnlyChild { of_type: true },
        "scope" => Simple::Root,
        "visited" | "hover" | "active" | "focus" | "focus-within" | "focus-visible" | "target" => {
            Simple::Never
        }
        _ => return None,
    })
}

/// Returns the test and its specificity.
fn functional_pseudo_class(name: &str, inner: &[Token], depth: usize) -> Option<(Simple, u32)> {
    let highest = |list: &[Selector]| list.iter().map(|s| s.specificity).max().unwrap_or(0);
    Some(match name {
        "not" => {
            let list = parse_list(inner, depth + 1)?;
            let specificity = highest(&list);
            (Simple::Not(list), specificity)
        }
        "is" | "matches" | "-webkit-any" | "-moz-any" => {
            let list = parse_forgiving_list(inner, depth + 1);
            let specificity = highest(&list);
            (Simple::Any(list), specificity)
        }
        "where" => (Simple::Any(parse_forgiving_list(inner, depth + 1)), 0),
        "lang" => {
            let languages = split_commas(inner).into_iter().map(|part| match part {
                [Token::Ident(name) | Token::String(name)] => Some(name.clone()),
                _ => None,
            });
            (Simple::Language(languages.collect::<Option<_>>()?), CLASS)
        }
        "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
            let of_type = name.ends_with("of-type");
            let split = inner.iter().position(|token| token.is_ident("of"));
            let (formula, of) = match split {
                Some(at) if !of_type => {
                    (&inner[..at], parse_list(trim(&inner[at + 1..]), depth + 1)?)
                }
                Some(_) => return None,
                None => (inner, Vec::new()),
            };
            let (step, offset) = parse_nth(formula)?;
            let specificity = CLASS + highest(&of);
            let test = Simple::Nth {
                step,
                offset,
                from_end: name.starts_with("nth-last"),
                of_type,
                of,
            };
            (test, specificity)
        }
        _ => return None,
    })
}

/// Parses `an+b`, `odd`, or `even`.
fn parse_nth(tokens: &[Token]) -> Option<(i32, i32)> {
    let mut text = String::new();
    for token in tokens {
        match token {
            Token::Ident(word) => text.push_str(&word.to_ascii_lowercase()),
            Token::Number(value) => {
                // `2n+1` arrives as `2n` and `+1`, without the sign.
                if text.ends_with('n') && *value >= 0.0 {
                    text.push('+');
                }
                text.push_str(&format!("{}", *value as i32));
            }
            Token::Dimension(value, unit) => text.push_str(&format!("{}{unit}", *value as i32)),
            Token::Delim(c @ ('+' | '-')) => text.push(*c),
            Token::Whitespace => {}
            _ => return None,
        }
    }
    let number = |text: &str| text.trim_start_matches('+').parse::<i32>().ok();
    match text.as_str() {
        "odd" => return Some((2, 1)),
        "even" => return Some((2, 0)),
        _ => {}
    }
    let Some((step, offset)) = text.split_once('n') else {
        return Some((0, number(&text)?));
    };
    let step = match step {
        "" | "+" => 1,
        "-" => -1,
        step => number(step)?,
    };
    let offset = if offset.is_empty() {
        0
    } else {
        number(offset)?
    };
    Some((step, offset))
}

fn parse_attribute(tokens: &[Token]) -> Option<Simple> {
    let (name, rest) = match tokens {
        [
            Token::Ident(_) | Token::Delim('*'),
            Token::Delim('|'),
            Token::Ident(name),
            rest @ ..,
        ] if rest.first() != Some(&Token::Delim('=')) || rest.len() > 1 => {
            // `[lang|=en]` also has this shape, but then no name follows the bar.
            (name, rest)
        }
        [Token::Ident(name), rest @ ..] => (name, rest),
        _ => return None,
    };
    let rest = trim(rest);
    let (test, rest) = match rest {
        [] => (AttributeTest::Exists, rest),
        [Token::Delim('='), rest @ ..] => (AttributeTest::Equals, rest),
        [Token::Delim(operator), Token::Delim('='), rest @ ..] => {
            let test = match operator {
                '~' => AttributeTest::Word,
                '|' => AttributeTest::Language,
                '^' => AttributeTest::Prefix,
                '$' => AttributeTest::Suffix,
                '*' => AttributeTest::Contains,
                _ => return None,
            };
            (test, rest)
        }
        _ => return None,
    };
    let (value, flags) = match trim(rest) {
        [] if test == AttributeTest::Exists => ("".into(), &[][..]),
        [Token::Ident(value) | Token::String(value), flags @ ..] => (value.clone(), trim(flags)),
        // Unquoted numbers are not allowed, but they are common.
        [Token::Number(value)] => (value.to_string().into(), &[][..]),
        _ => return None,
    };
    let ignore_case = match flags {
        [] => false,
        [flag] if flag.is_ident("i") => true,
        [flag] if flag.is_ident("s") => false,
        _ => return None,
    };
    Some(Simple::Attribute {
        name: name.clone(),
        test,
        value,
        ignore_case,
    })
}

/// Where an element stands among its siblings, counting from 1.
#[derive(Debug, Clone, Copy, Default)]
struct Place {
    from_start: u32,
    from_end: u32,
    type_from_start: u32,
    type_from_end: u32,
}

/// Matches selectors against the elements of one document.
#[derive(Debug)]
pub(crate) struct Matcher<'dom> {
    dom: &'dom Dom,
    places: HashMap<NodeId, Place>,
}

/// Why a match failed, which tells how far back to look for another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Matched,
    /// Another earlier sibling may match.
    TrySibling,
    /// Another ancestor may match.
    TryAncestor,
    /// Nothing further out can match.
    GiveUp,
}

impl<'dom> Matcher<'dom> {
    pub(crate) fn new(dom: &'dom Dom) -> Self {
        let mut places = HashMap::new();
        let mut parent = Some(dom.root());
        while let Some(node) = parent {
            if dom.first_child(node).is_some() {
                place_children(dom, node, &mut places);
            }
            parent = dom.following(node, dom.root());
        }
        Self { dom, places }
    }

    pub(crate) fn matches(&self, selector: &Selector, node: NodeId) -> bool {
        self.match_from(selector, 0, node) == Outcome::Matched
    }

    /// Matches the compounds from `index` on, starting at `node`.
    ///
    /// The outcome of a failure limits backtracking, so matching takes polynomial time.
    fn match_from(&self, selector: &Selector, index: usize, node: NodeId) -> Outcome {
        let Some(compound) = selector.compounds.get(index) else {
            return Outcome::Matched;
        };
        if !self.matches_all(&compound.simple, node) {
            return Outcome::TrySibling;
        }
        if index + 1 == selector.compounds.len() {
            return Outcome::Matched;
        }
        let is_sibling = matches!(
            compound.combinator,
            Combinator::NextSibling | Combinator::LaterSibling
        );
        let mut current = node;
        loop {
            let next = if is_sibling {
                self.previous_element(current)
            } else {
                self.dom.parent_element(current)
            };
            let Some(next) = next else {
                return if is_sibling {
                    Outcome::TryAncestor
                } else {
                    Outcome::GiveUp
                };
            };
            current = next;
            let outcome = self.match_from(selector, index + 1, current);
            match (outcome, compound.combinator) {
                (Outcome::Matched | Outcome::GiveUp, _)
                | (Outcome::TrySibling, Combinator::NextSibling)
                | (Outcome::TryAncestor, Combinator::NextSibling | Combinator::LaterSibling) => {
                    return outcome;
                }
                (_, Combinator::Child) => return Outcome::TryAncestor,
                (Outcome::TrySibling, Combinator::LaterSibling) | (_, Combinator::Descendant) => {}
            }
        }
    }

    fn previous_element(&self, node: NodeId) -> Option<NodeId> {
        let mut previous = self.dom.previous_sibling(node);
        while let Some(node) = previous {
            if self.dom.element(node).is_some() {
                return Some(node);
            }
            previous = self.dom.previous_sibling(node);
        }
        None
    }

    fn matches_all(&self, simple: &[Simple], node: NodeId) -> bool {
        simple.iter().all(|test| self.matches_simple(test, node))
    }

    fn matches_simple(&self, test: &Simple, node: NodeId) -> bool {
        let Some(element) = self.dom.element(node) else {
            return false;
        };
        let attribute = |name: &str| self.dom.attribute(node, name);
        match test {
            Simple::Tag(tag) => element.name.eq_ignore_ascii_case(tag),
            Simple::Id(id) => attribute("id") == Some(&**id),
            Simple::Class(class) => attribute("class")
                .is_some_and(|value| value.split_ascii_whitespace().any(|word| *word == **class)),
            Simple::Attribute {
                name,
                test,
                value,
                ignore_case,
            } => element
                .attributes
                .iter()
                .filter(|(key, _)| {
                    let local = key.rsplit(':').next().unwrap_or(key);
                    key.eq_ignore_ascii_case(name) || local.eq_ignore_ascii_case(name)
                })
                .any(|(_, actual)| {
                    if *ignore_case {
                        test.holds(&actual.to_lowercase(), &value.to_lowercase())
                    } else {
                        test.holds(actual, value)
                    }
                }),
            Simple::Root => self.dom.parent(node) == Some(self.dom.root()),
            Simple::Empty => self
                .dom
                .children(node)
                .all(|child| self.dom.own_text(child).is_some_and(str::is_empty)),
            Simple::Link => matches!(&*element.name, "a" | "area") && attribute("href").is_some(),
            Simple::Checked => attribute("checked")
                .or_else(|| attribute("selected"))
                .is_some(),
            Simple::Disabled => attribute("disabled").is_some(),
            Simple::Enabled => {
                element.namespace == Namespace::Html
                    && attribute("disabled").is_none()
                    && matches!(
                        &*element.name,
                        "input" | "button" | "select" | "textarea" | "option" | "fieldset"
                    )
            }
            Simple::Language(ranges) => {
                let mut current = Some(node);
                let language = loop {
                    let Some(node) = current else { break None };
                    let own = self.dom.attribute(node, "xml:lang");
                    if let Some(language) = own.or_else(|| self.dom.attribute(node, "lang")) {
                        break Some(language);
                    }
                    current = self.dom.parent(node);
                };
                language.is_some_and(|language| {
                    ranges.iter().any(|range| {
                        AttributeTest::Language
                            .holds(&language.to_ascii_lowercase(), &range.to_ascii_lowercase())
                    })
                })
            }
            Simple::Nth {
                step,
                offset,
                from_end,
                of_type,
                of,
            } => {
                let position = if of.is_empty() {
                    let place = self.places.get(&node).copied().unwrap_or_default();
                    match (from_end, of_type) {
                        (false, false) => place.from_start,
                        (true, false) => place.from_end,
                        (false, true) => place.type_from_start,
                        (true, true) => place.type_from_end,
                    }
                } else {
                    if !of.iter().any(|selector| self.matches(selector, node)) {
                        return false;
                    }
                    self.position_among(node, of, *from_end)
                };
                let distance = i64::from(position) - i64::from(*offset);
                match i64::from(*step) {
                    0 => distance == 0,
                    step => distance % step == 0 && distance / step >= 0,
                }
            }
            Simple::OnlyChild { of_type } => {
                let place = self.places.get(&node).copied().unwrap_or_default();
                if *of_type {
                    place.type_from_start == 1 && place.type_from_end == 1
                } else {
                    place.from_start == 1 && place.from_end == 1
                }
            }
            Simple::Not(list) => !list.iter().any(|selector| self.matches(selector, node)),
            Simple::Any(list) => list.iter().any(|selector| self.matches(selector, node)),
            Simple::Never => false,
        }
    }

    /// Counts the siblings up to and including `node` that match one of `of`.
    fn position_among(&self, node: NodeId, of: &[Selector], from_end: bool) -> u32 {
        let mut count = 0;
        let mut current = Some(node);
        while let Some(sibling) = current {
            count += u32::from(of.iter().any(|selector| self.matches(selector, sibling)));
            current = if from_end {
                self.dom.next_sibling(sibling)
            } else {
                self.dom.previous_sibling(sibling)
            };
        }
        count
    }
}

fn place_children(dom: &Dom, parent: NodeId, places: &mut HashMap<NodeId, Place>) {
    let children: Vec<NodeId> = dom.child_elements(parent).collect();
    let mut types: HashMap<&str, u32> = HashMap::new();
    for (position, &child) in (1..).zip(&children) {
        let count = types
            .entry(dom.name(child).unwrap_or_default())
            .or_insert(0);
        *count += 1;
        let place = places.entry(child).or_default();
        place.from_start = position;
        place.type_from_start = *count;
    }
    types.clear();
    for (position, &child) in (1..).zip(children.iter().rev()) {
        let count = types
            .entry(dom.name(child).unwrap_or_default())
            .or_insert(0);
        *count += 1;
        let place = places.entry(child).or_default();
        place.from_end = position;
        place.type_from_end = *count;
    }
}

impl AttributeTest {
    fn holds(self, actual: &str, value: &str) -> bool {
        match self {
            Self::Exists => true,
            Self::Equals => actual == value,
            Self::Word => !value.is_empty() && actual.split_ascii_whitespace().any(|w| w == value),
            Self::Language => actual
                .strip_prefix(value)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-')),
            Self::Prefix => !value.is_empty() && actual.starts_with(value),
            Self::Suffix => !value.is_empty() && actual.ends_with(value),
            Self::Contains => !value.is_empty() && actual.contains(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::token::tokenize;
    use super::*;

    const PAGE: &str = "<div id=top class='a b'><p lang=en-US>1</p><p>2</p><span></span>\
        <p title='Hello World'>3 <a href=x>l</a></p></div><p id=last>4</p>";

    /// Returns the texts or IDs of the elements that match.
    fn select(selector: &str) -> Vec<String> {
        let dom = Dom::parse(PAGE);
        let matcher = Matcher::new(&dom);
        let selectors = parse_selector_list(&tokenize(selector)).unwrap_or_default();
        dom.descendants(dom.body())
            .filter(|&node| dom.element(node).is_some())
            .filter(|&node| selectors.iter().any(|s| matcher.matches(s, node)))
            .map(|node| match dom.attribute(node, "id") {
                Some(id) => format!("#{id}"),
                None => dom.text(node),
            })
            .collect()
    }

    #[test]
    fn names_classes_and_attributes() {
        assert_eq!(select("#top"), ["#top"]);
        assert_eq!(select("DIV.a.b"), ["#top"]);
        assert_eq!(select("[title]"), ["3 l"]);
        assert_eq!(select("[title~=World]"), ["3 l"]);
        assert_eq!(select("[title^='hello' i]"), ["3 l"]);
        assert_eq!(select("[lang|=en]"), ["1"]);
        assert_eq!(select("p:lang(en)"), ["1"]);
        assert_eq!(select(":link"), ["l"]);
    }

    #[test]
    fn combinators() {
        assert_eq!(select("div > p"), ["1", "2", "3 l"]);
        assert_eq!(select("div a"), ["l"]);
        assert_eq!(select("p+p"), ["2"]);
        assert_eq!(select("p ~ p"), ["2", "3 l"]);
        assert_eq!(select("div ~ p"), ["#last"]);
        assert_eq!(select("body > div p ~ p a"), ["l"]);
    }

    #[test]
    fn positions() {
        assert_eq!(select("p:nth-child(2n+1)"), ["1"]);
        assert_eq!(select("p:nth-child(even)"), ["2", "3 l", "#last"]);
        assert_eq!(select("p:nth-of-type(3)"), ["3 l"]);
        assert_eq!(select("div p:last-child"), ["3 l"]);
        assert_eq!(select("p:nth-child(-n+2)"), ["1", "2", "#last"]);
        assert_eq!(select(":nth-child(3 of p)"), ["3 l"]);
        assert_eq!(select("span:empty"), [""]);
        assert_eq!(select("a:only-child"), ["l"]);
    }

    #[test]
    fn functions_that_take_selectors() {
        assert_eq!(select("div > :not(p)"), [""]);
        assert_eq!(select("div :is(a, span, ::bad)"), ["", "l"]);
        assert_eq!(select("p:not(div p)"), ["#last"]);
    }

    #[test]
    fn specificity_and_pseudo_elements() {
        let parse = |text: &str| parse_selector_list(&tokenize(text)).map(|list| list[0].clone());
        let specificity = |text| parse(text).map(|s| s.specificity);
        assert_eq!(specificity("#a .b p"), Some(ID + CLASS + TAG));
        assert_eq!(specificity(":where(#a)"), Some(0));
        assert_eq!(specificity(":is(#a, p)"), Some(ID));
        assert_eq!(specificity("*"), Some(0));
        let first = parse("p::first-letter").expect("it is valid");
        assert_eq!(first.pseudo, Some(PseudoKind::FirstLetter));
        for bad in [
            "p >",
            "> p",
            "p..a",
            ":unknown",
            "::before p",
            "[a=",
            "",
            "a,,b",
        ] {
            assert!(parse(bad).is_none(), "{bad:?} is invalid");
        }
    }

    #[test]
    fn hostile_selectors_end() {
        assert!(parse_selector_list(&tokenize(&":not(".repeat(5000))).is_none());
        let selector = "p ~ ".repeat(40) + "b";
        assert!(select(&selector).is_empty());
    }
}
