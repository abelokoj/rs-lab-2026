//! `MathML`: rows, fractions, scripts, roots, tables, and stretched fences.
//!
//! shortcut: distances follow the usual proportions of math typesetting, not the `MATH` table of
//! the font. Read that table if formulas must match the spacing of a certain math font.

use std::sync::Arc;

use rupdf_font::{ShapeDirection, ShapeOptions, shape_with_fallback};

use super::css::{Display, FontStyle, Style, Styler};
use super::dom::{Dom, Namespace, NodeId};
use super::layout::RunGlyph;
use super::resource::Fonts;

/// Formulas nested deeper than this are shown as plain text.
const MAX_DEPTH: usize = 48;

/// Size of scripts relative to the text around them, and the least size in points.
const SCRIPT: f32 = 0.71;
const SMALLEST: f32 = 4.5;

/// Height of the middle of a minus sign, in em.
const AXIS: f32 = 0.25;

/// Thickness of lines in em.
const RULE: f32 = 0.05;

/// A part of a formula.
#[derive(Debug, Clone)]
pub(super) struct MathNode {
    style: Arc<Style>,
    kind: MathKind,
}

#[derive(Debug, Clone)]
enum MathKind {
    Row(Vec<MathNode>),
    /// A row set like a formula on its own line, or like one among text.
    Styled(Vec<MathNode>, bool),
    Text(String),
    Operator(Operator),
    /// Width, ascent, and descent in points.
    Space(f32, f32, f32),
    Fraction {
        parts: Box<[MathNode; 2]>,
        /// Relative to the usual thickness.
        thickness: f32,
    },
    Scripts {
        base: Box<MathNode>,
        /// Pairs of subscripts and superscripts after the base, and before it.
        after: Vec<[Option<MathNode>; 2]>,
        before: Vec<[Option<MathNode>; 2]>,
    },
    Limits {
        base: Box<MathNode>,
        under: Option<Box<MathNode>>,
        over: Option<Box<MathNode>>,
        /// Whether an accent keeps its size and sits close to the base.
        is_accent: bool,
    },
    Root {
        base: Box<MathNode>,
        index: Option<Box<MathNode>>,
    },
    Table {
        rows: Vec<Vec<MathNode>>,
        /// Alignment by column: -1 left, 0 center, 1 right. The last one repeats.
        align: Vec<i8>,
    },
    /// Takes space but shows nothing.
    Phantom(Box<MathNode>),
}

#[derive(Debug, Clone)]
struct Operator {
    text: String,
    /// Space before and after, in em.
    space: (f32, f32),
    is_stretchy: bool,
    /// A sign such as a sum, which is larger on a line of its own.
    is_large: bool,
    /// Whether limits go beside it among text.
    moves_limits: bool,
}

/// A formula with its size and what it is made of. Positions are relative to the start of the
/// baseline, with `y` pointing down.
#[derive(Debug, Clone, Default)]
pub(super) struct MathLayout {
    pub(super) width: f32,
    pub(super) ascent: f32,
    pub(super) descent: f32,
    pub(super) items: Vec<MathItem>,
}

#[derive(Debug, Clone)]
pub(super) enum MathItem {
    Glyphs {
        x: f32,
        y: f32,
        font: rupdf_font::Font,
        style: Arc<Style>,
        /// Size in points, across and along the baseline.
        size: (f32, f32),
        text: Arc<str>,
        glyphs: Vec<RunGlyph>,
    },
    /// A filled rectangle.
    Rule {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        style: Arc<Style>,
    },
    /// A line through some points.
    Stroke {
        points: Vec<(f32, f32)>,
        width: f32,
        style: Arc<Style>,
    },
}

impl MathLayout {
    /// Adds another formula with its origin at the given place.
    fn add(&mut self, other: Self, x: f32, y: f32) {
        self.width = self.width.max(x + other.width);
        self.ascent = self.ascent.max(other.ascent - y);
        self.descent = self.descent.max(other.descent + y);
        self.items.extend(other.items.into_iter().map(|mut item| {
            match &mut item {
                MathItem::Glyphs {
                    x: own_x, y: own_y, ..
                }
                | MathItem::Rule {
                    x: own_x, y: own_y, ..
                } => {
                    *own_x += x;
                    *own_y += y;
                }
                MathItem::Stroke { points, .. } => {
                    for point in points {
                        point.0 += x;
                        point.1 += y;
                    }
                }
            }
            item
        }));
    }
}

/// Reads a `math` element.
pub(super) fn build(
    dom: &Dom,
    node: NodeId,
    styler: &mut Styler<'_>,
    style: &Arc<Style>,
) -> MathNode {
    let is_display = style.display == Display::Block
        || dom
            .attribute(node, "display")
            .is_some_and(|value| value.eq_ignore_ascii_case("block"))
        || attribute_is(dom, node, "displaystyle", "true");
    let mut reader = Reader { dom, styler };
    let children = reader.children(node, style, 0);
    MathNode {
        style: Arc::clone(style),
        kind: MathKind::Styled(children, is_display),
    }
}

fn attribute_is(dom: &Dom, node: NodeId, name: &str, value: &str) -> bool {
    dom.attribute(node, name)
        .is_some_and(|own| own.trim().eq_ignore_ascii_case(value))
}

struct Reader<'r, 'c> {
    dom: &'r Dom,
    styler: &'r mut Styler<'c>,
}

impl Reader<'_, '_> {
    fn children(&mut self, node: NodeId, style: &Arc<Style>, depth: usize) -> Vec<MathNode> {
        let children: Vec<NodeId> = self.dom.child_elements(node).collect();
        let count = children.len();
        children
            .into_iter()
            .enumerate()
            .filter_map(|(index, child)| {
                // The place of an operator decides about the space around it.
                let place = if count > 1 && index == 0 {
                    Place::Prefix
                } else if count > 1 && index + 1 == count {
                    Place::Postfix
                } else {
                    Place::Infix
                };
                self.read(child, style, depth + 1, place)
            })
            .collect()
    }

    /// Reads one element; `None` if it shows nothing.
    fn read(
        &mut self,
        node: NodeId,
        parent: &Arc<Style>,
        depth: usize,
        place: Place,
    ) -> Option<MathNode> {
        let dom = self.dom;
        let mut style = self.styler.style(node, parent);
        if style.display == Display::None {
            return None;
        }
        let element = dom.element(node)?;
        let text = || {
            let words: Vec<String> = dom
                .text(node)
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            words.join(" ")
        };
        let is_math = element.namespace == Namespace::MathMl;
        if depth > MAX_DEPTH || !is_math {
            return Some(MathNode {
                style,
                kind: MathKind::Text(text()),
            });
        }
        let variant = dom
            .attribute(node, "mathvariant")
            .map(str::to_ascii_lowercase);
        let name = &*element.name;
        if matches!(name, "mi" | "mn" | "mo" | "mtext" | "ms") {
            let is_single = name == "mi" && text().chars().count() == 1;
            let variant = variant
                .as_deref()
                .unwrap_or(if is_single { "italic" } else { "" });
            if variant.contains("bold") || variant.contains("italic") {
                let mut own = Style::clone(&style);
                if variant.contains("bold") {
                    own.font_weight = own.font_weight.max(700.0);
                }
                if variant.contains("italic") {
                    own.font_style = FontStyle::Italic;
                }
                style = Arc::new(own);
            }
            let text: String = text().chars().map(|c| styled_letter(variant, c)).collect();
            let kind = if name == "mo" {
                MathKind::Operator(self.operator(node, text, place))
            } else {
                MathKind::Text(text)
            };
            return Some(MathNode { style, kind });
        }
        let mut children = self.children(node, &style, depth);
        // Missing children are empty.
        let blank = || MathNode {
            style: Arc::clone(&style),
            kind: MathKind::Row(Vec::new()),
        };
        let length = |name: &str| {
            let value = dom.attribute(node, name)?;
            math_length(value, style.font_size)
        };
        let kind = match name {
            "mfrac" => {
                children.resize_with(2, blank);
                let mut parts = children.into_iter();
                let (above, below) = (parts.next()?, parts.next()?);
                let thickness = match dom.attribute(node, "linethickness").map(str::trim) {
                    Some("thin") => 0.5,
                    Some("thick") => 2.0,
                    Some("medium") | None => 1.0,
                    Some(value) => match value.parse::<f32>() {
                        Ok(factor) => factor,
                        Err(_) => {
                            math_length(value, style.font_size).unwrap_or(RULE * style.font_size)
                                / (RULE * style.font_size).max(0.01)
                        }
                    },
                };
                MathKind::Fraction {
                    parts: Box::new([above, below]),
                    thickness: thickness.clamp(0.0, 100.0),
                }
            }
            "msub" | "msup" | "msubsup" => {
                let mut parts = children.into_iter();
                let base = parts.next().unwrap_or_else(blank);
                let first = parts.next();
                let pair = match name {
                    "msub" => [first, None],
                    "msup" => [None, first],
                    _ => [first, parts.next()],
                };
                MathKind::Scripts {
                    base: Box::new(base),
                    after: vec![pair],
                    before: Vec::new(),
                }
            }
            "mmultiscripts" => self.many_scripts(node, &style, depth),
            "munder" | "mover" | "munderover" => {
                let mut parts = children.into_iter();
                let base = parts.next().unwrap_or_else(blank);
                let first = parts.next().map(Box::new);
                let (under, over) = match name {
                    "munder" => (first, None),
                    "mover" => (None, first),
                    _ => (first, parts.next().map(Box::new)),
                };
                let accent = over.as_ref().or(under.as_ref()).is_some_and(|mark| {
                    let MathKind::Operator(mark) = &mark.kind else {
                        return false;
                    };
                    mark.is_stretchy && mark.text.chars().count() == 1
                });
                MathKind::Limits {
                    base: Box::new(base),
                    is_accent: accent
                        || attribute_is(dom, node, "accent", "true")
                        || attribute_is(dom, node, "accentunder", "true"),
                    under,
                    over,
                }
            }
            "msqrt" => MathKind::Root {
                base: Box::new(MathNode {
                    kind: MathKind::Row(children),
                    ..blank()
                }),
                index: None,
            },
            "mroot" => {
                let mut parts = children.into_iter();
                MathKind::Root {
                    base: Box::new(parts.next().unwrap_or_else(blank)),
                    index: parts.next().map(Box::new),
                }
            }
            "mtable" => {
                let rows = self.rows(node, &style, depth);
                let align = dom.attribute(node, "columnalign").unwrap_or("center");
                MathKind::Table {
                    rows,
                    align: align
                        .split_whitespace()
                        .map(|word| match word {
                            "left" => -1,
                            "right" => 1,
                            _ => 0,
                        })
                        .collect(),
                }
            }
            "mspace" => MathKind::Space(
                length("width").unwrap_or(0.0),
                length("height").unwrap_or(0.0),
                length("depth").unwrap_or(0.0),
            ),
            "mfenced" => {
                let operator = |text: &str| MathNode {
                    kind: MathKind::Operator(Operator {
                        text: text.to_owned(),
                        space: (0.0, if text == "," { 0.17 } else { 0.0 }),
                        is_stretchy: text != ",",
                        is_large: false,
                        moves_limits: false,
                    }),
                    ..blank()
                };
                let separators = dom.attribute(node, "separators").unwrap_or(",");
                let separators: Vec<char> =
                    separators.chars().filter(|c| !c.is_whitespace()).collect();
                let mut row = vec![operator(dom.attribute(node, "open").unwrap_or("("))];
                for (index, child) in children.into_iter().enumerate() {
                    let separator = index
                        .checked_sub(1)
                        .and_then(|index| separators.get(index).or_else(|| separators.last()));
                    if let Some(separator) = separator {
                        row.push(operator(&separator.to_string()));
                    }
                    row.push(child);
                }
                row.push(operator(dom.attribute(node, "close").unwrap_or(")")));
                MathKind::Row(row)
            }
            "mphantom" => MathKind::Phantom(Box::new(MathNode {
                kind: MathKind::Row(children),
                ..blank()
            })),
            // The first child is the formula, the others say the same in other languages.
            "semantics" | "maction" => {
                children.truncate(1);
                MathKind::Row(children)
            }
            "mstyle" if dom.attribute(node, "displaystyle").is_some() => {
                let is_display = attribute_is(dom, node, "displaystyle", "true");
                MathKind::Styled(children, is_display)
            }
            _ => MathKind::Row(children),
        };
        Some(MathNode { style, kind })
    }

    fn many_scripts(&mut self, node: NodeId, style: &Arc<Style>, depth: usize) -> MathKind {
        let dom = self.dom;
        let mut base = None;
        let mut lists: [Vec<Option<MathNode>>; 2] = [Vec::new(), Vec::new()];
        let mut side = 0;
        let children: Vec<NodeId> = dom.child_elements(node).collect();
        for child in children {
            if dom.name(child) == Some("mprescripts") {
                side = 1;
                continue;
            }
            let is_empty = dom.name(child) == Some("none");
            let read = self
                .read(child, style, depth + 1, Place::Infix)
                .filter(|_| !is_empty);
            if base.is_none() && side == 0 {
                base = read.or_else(|| {
                    Some(MathNode {
                        style: Arc::clone(style),
                        kind: MathKind::Row(Vec::new()),
                    })
                });
            } else {
                lists[side].push(read);
            }
        }
        let pairs = |list: Vec<Option<MathNode>>| {
            let mut list = list.into_iter();
            let mut pairs = Vec::new();
            while let Some(sub) = list.next() {
                pairs.push([sub, list.next().flatten()]);
            }
            pairs
        };
        let [after, before] = lists.map(pairs);
        MathKind::Scripts {
            base: Box::new(base.unwrap_or_else(|| MathNode {
                style: Arc::clone(style),
                kind: MathKind::Row(Vec::new()),
            })),
            after,
            before,
        }
    }

    fn rows(&mut self, node: NodeId, style: &Arc<Style>, depth: usize) -> Vec<Vec<MathNode>> {
        let dom = self.dom;
        let rows: Vec<NodeId> = dom.child_elements(node).collect();
        rows.into_iter()
            .map(|row| {
                let own = self.styler.style(row, style);
                // The label of a numbered row comes first; it is left out of the columns.
                let skipped = usize::from(dom.name(row) == Some("mlabeledtr"));
                let cells: Vec<NodeId> = dom.child_elements(row).skip(skipped).collect();
                cells
                    .into_iter()
                    .map(|cell| {
                        let own = self.styler.style(cell, &own);
                        let children = self.children(cell, &own, depth + 2);
                        MathNode {
                            style: own,
                            kind: MathKind::Row(children),
                        }
                    })
                    .collect()
            })
            .collect()
    }

    fn operator(&self, node: NodeId, text: String, place: Place) -> Operator {
        let dom = self.dom;
        let place = match dom.attribute(node, "form") {
            Some("prefix") => Place::Prefix,
            Some("postfix") => Place::Postfix,
            Some("infix") => Place::Infix,
            _ => place,
        };
        let mut chars = text.chars();
        let first = chars.next().unwrap_or(' ');
        let is_single = chars.next().is_none();
        let is_fence = matches!(
            first,
            '(' | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '|'
                | '‖'
                | '⌈'
                | '⌉'
                | '⌊'
                | '⌋'
                | '⟨'
                | '⟩'
                | '∣'
                | '∥'
        );
        let is_accent = matches!(
            first,
            '¯' | '‾' | '_' | '^' | 'ˆ' | '~' | '˜' | '⏞' | '⏟' | '⏜' | '⏝' | '⎴' | '⎵'
        ) || is_arrow(first);
        let is_large = matches!(first, '∏'..='∑' | '∫'..='∳' | '⋀'..='⋃' | '⨀'..='⨌');
        let is_integral = matches!(first, '∫'..='∳');
        let both = |space: f32| (space, space);
        let mut space = match (place, first) {
            (_, '\u{2061}'..='\u{2064}') => both(0.0),
            _ if is_large => (0.17, 0.17),
            _ if is_fence => both(0.0),
            (_, ',' | ';') => (0.0, 0.17),
            (Place::Prefix | Place::Postfix, _) if !is_relation(first) => both(0.0),
            (
                _,
                '+' | '-' | '−' | '±' | '∓' | '×' | '÷' | '*' | '∗' | '∘' | '⊕' | '⊗' | '∪' | '∩'
                | '∧' | '∨',
            ) => both(0.22),
            _ if is_relation(first) => both(0.28),
            (_, '/' | '!' | '.' | '\'' | '′') => both(0.0),
            _ if first.is_alphanumeric() => both(0.17),
            _ => both(0.0),
        };
        // Names such as "lim" are followed by a small space.
        if !is_single && first.is_alphabetic() {
            space = (0.0, 0.17);
        }
        let edge = |name: &str| {
            let value = dom.attribute(node, name)?;
            math_length(value, 1.0)
        };
        Operator {
            space: (
                edge("lspace").unwrap_or(space.0),
                edge("rspace").unwrap_or(space.1),
            ),
            is_stretchy: is_single
                && match dom.attribute(node, "stretchy") {
                    Some(value) => value.trim().eq_ignore_ascii_case("true"),
                    None => is_fence || is_accent,
                },
            is_large: match dom.attribute(node, "largeop") {
                Some(value) => value.trim().eq_ignore_ascii_case("true"),
                None => is_large,
            },
            moves_limits: match dom.attribute(node, "movablelimits") {
                Some(value) => value.trim().eq_ignore_ascii_case("true"),
                None => {
                    is_large && !is_integral
                        || matches!(&*text, "lim" | "max" | "min" | "sup" | "inf")
                }
            },
            text,
        }
    }
}

/// Where an operator stands in its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Prefix,
    Infix,
    Postfix,
}

const fn is_arrow(c: char) -> bool {
    matches!(c, '←'..='⇿' | '⟵'..='⟿')
}

const fn is_relation(c: char) -> bool {
    matches!(c, '=' | '<' | '>' | ':' | '∈'..='∍' | '∝' | '∼'..='⊋' | '⊢'..='⊯' | '∣' | '∥' | '⩽' | '⩾')
        || is_arrow(c)
}

/// Reads a length such as `0.2em`. `size` is the font size.
fn math_length(text: &str, size: f32) -> Option<f32> {
    let text = text.trim();
    let named = match text {
        "veryverythinmathspace" => Some(1.0),
        "verythinmathspace" => Some(2.0),
        "thinmathspace" => Some(3.0),
        "mediummathspace" => Some(4.0),
        "thickmathspace" => Some(5.0),
        "verythickmathspace" => Some(6.0),
        "veryverythickmathspace" => Some(7.0),
        _ => None,
    };
    if let Some(parts) = named {
        return Some(parts / 18.0 * size);
    }
    let end = text
        .find(|c: char| c.is_ascii_alphabetic() || c == '%')
        .unwrap_or(text.len());
    let number: f32 = text.get(..end)?.trim().parse().ok()?;
    let unit = text.get(end..)?;
    let length = match unit {
        "em" => number * size,
        "ex" => number * size / 2.0,
        "" if number == 0.0 => 0.0,
        unit => number * super::css::values::absolute_unit(unit)?,
    };
    length
        .is_finite()
        .then(|| length.clamp(-10_000.0, 10_000.0))
}

/// Returns the mathematical letter for a variant that is not a font style.
fn styled_letter(variant: &str, c: char) -> char {
    let is_bold = variant.contains("bold");
    let (upper, lower, digit) = match variant {
        "double-struck" => (0x1d538, 0x1d552, Some(0x1d7d8)),
        "script" => (0x1d49c, 0x1d4b6, None),
        "bold-script" => (0x1d4d0, 0x1d4ea, None),
        "fraktur" => (0x1d504, 0x1d51e, None),
        "bold-fraktur" => (0x1d56c, 0x1d586, None),
        _ => return c,
    };
    // Some letters were in Unicode before the others.
    let old = match (variant, c) {
        ("double-struck", 'C') | ("fraktur", 'C') => {
            Some(if variant == "fraktur" { 'ℭ' } else { 'ℂ' })
        }
        ("double-struck", 'H') => Some('ℍ'),
        ("double-struck", 'N') => Some('ℕ'),
        ("double-struck", 'P') => Some('ℙ'),
        ("double-struck", 'Q') => Some('ℚ'),
        ("double-struck", 'R') => Some('ℝ'),
        ("double-struck", 'Z') => Some('ℤ'),
        ("script", 'B') => Some('ℬ'),
        ("script", 'E') => Some('ℰ'),
        ("script", 'F') => Some('ℱ'),
        ("script" | "fraktur", 'H') => Some(if variant == "fraktur" { 'ℌ' } else { 'ℋ' }),
        ("script" | "fraktur", 'I') => Some(if variant == "fraktur" { 'ℑ' } else { 'ℐ' }),
        ("script", 'L') => Some('ℒ'),
        ("script", 'M') => Some('ℳ'),
        ("script" | "fraktur", 'R') => Some(if variant == "fraktur" { 'ℜ' } else { 'ℛ' }),
        ("fraktur", 'Z') => Some('ℨ'),
        ("script", 'e') => Some('ℯ'),
        ("script", 'g') => Some('ℊ'),
        ("script", 'o') => Some('ℴ'),
        _ => None,
    };
    if let Some(old) = old.filter(|_| !is_bold) {
        return old;
    }
    let code = match c {
        'A'..='Z' => Some(upper + (c as u32 - 'A' as u32)),
        'a'..='z' => Some(lower + (c as u32 - 'a' as u32)),
        '0'..='9' => digit.map(|digit| digit + (c as u32 - '0' as u32)),
        _ => None,
    };
    code.and_then(char::from_u32).unwrap_or(c)
}

/// Lays out a formula.
pub(super) fn lay_out(node: &MathNode, fonts: &Fonts) -> MathLayout {
    let setter = Setter { fonts };
    let context = Context {
        scale: 1.0,
        is_display: false,
    };
    let mut layout = setter.set(node, context);
    // Leave room for one line of text, so that short formulas do not move the lines around them.
    let (ascent, descent) = setter.heights(&node.style, 1.0);
    layout.ascent = layout.ascent.max(ascent);
    layout.descent = layout.descent.max(descent);
    layout
}

#[derive(Debug, Clone, Copy)]
struct Context {
    /// Font size relative to that of the style.
    scale: f32,
    /// Whether the formula has a line of its own.
    is_display: bool,
}

impl Context {
    /// Returns the context for scripts and for the parts of small fractions.
    fn script(self) -> Self {
        Self {
            scale: self.scale * SCRIPT,
            is_display: false,
        }
    }
}

struct Setter<'s> {
    fonts: &'s Fonts,
}

fn size_of(style: &Style, context: Context) -> f32 {
    (style.font_size * context.scale).max(SMALLEST.min(style.font_size))
}

impl Setter<'_> {
    fn heights(&self, style: &Style, scale: f32) -> (f32, f32) {
        let size = style.font_size * scale;
        let font = self.fonts.choose(style).first().map(|cf| cf.font.clone());
        font.map_or((0.8 * size, 0.2 * size), |font| {
            (font.ascent() * size, -font.descent() * size)
        })
    }

    fn set(&self, node: &MathNode, context: Context) -> MathLayout {
        let style = &node.style;
        let size = size_of(style, context);
        match &node.kind {
            MathKind::Row(children) => self.row(children, context),
            MathKind::Styled(children, is_display) => self.row(
                children,
                Context {
                    is_display: *is_display,
                    ..context
                },
            ),
            MathKind::Text(text) => self.text(style, text, (size, size)),
            MathKind::Operator(operator) => self.operator(style, operator, context, None),
            MathKind::Space(width, ascent, descent) => MathLayout {
                width: width * context.scale,
                ascent: ascent * context.scale,
                descent: descent * context.scale,
                items: Vec::new(),
            },
            MathKind::Phantom(inner) => MathLayout {
                items: Vec::new(),
                ..self.set(inner, context)
            },
            MathKind::Fraction { parts, thickness } => {
                let inner = if context.is_display {
                    Context {
                        is_display: false,
                        ..context
                    }
                } else {
                    context.script()
                };
                let [above, below] = &**parts;
                let (above, below) = (self.set(above, inner), self.set(below, inner));
                let rule = RULE * size * thickness;
                let gap = size * if context.is_display { 0.18 } else { 0.1 };
                let pad = 0.1 * size;
                let width = above.width.max(below.width) + 2.0 * pad;
                let axis = -AXIS * size;
                let mut layout = MathLayout::default();
                if rule > 0.0 {
                    layout.items.push(MathItem::Rule {
                        x: pad / 2.0,
                        y: axis - rule / 2.0,
                        width: width - pad,
                        height: rule,
                        style: Arc::clone(style),
                    });
                }
                let (left, right) = ((width - above.width) / 2.0, (width - below.width) / 2.0);
                let up = axis - rule / 2.0 - gap - above.descent;
                let down = axis + rule / 2.0 + gap + below.ascent;
                layout.add(above, left, up);
                layout.add(below, right, down);
                layout.width = width;
                layout
            }
            MathKind::Scripts {
                base,
                after,
                before,
            } => {
                let inner = context.script();
                let base = self.set(base, context);
                let up = (0.4 * size).max(base.ascent - 0.45 * size);
                let down = (0.18 * size).max(base.descent + 0.1 * size);
                let mut layout = MathLayout::default();
                let mut x = 0.0;
                let place = |layout: &mut MathLayout,
                             x: &mut f32,
                             pair: &[Option<MathNode>; 2],
                             is_before: bool| {
                    let [sub, sup] = pair
                        .each_ref()
                        .map(|script| script.as_ref().map(|script| self.set(script, inner)));
                    let width = [&sub, &sup]
                        .into_iter()
                        .flatten()
                        .map(|script| script.width)
                        .fold(0.0, f32::max);
                    // Keep the two apart.
                    let mut down = down;
                    if let (Some(sub), Some(sup)) = (&sub, &sup) {
                        let room = up - sup.descent - (sub.ascent - down);
                        down += (0.1 * size - room).max(0.0);
                    }
                    let shift =
                        |script: &MathLayout| if is_before { width - script.width } else { 0.0 };
                    if let Some(sub) = sub {
                        let own = *x + shift(&sub);
                        layout.add(sub, own, down);
                    }
                    if let Some(sup) = sup {
                        let own = *x + shift(&sup);
                        layout.add(sup, own, -up);
                    }
                    *x += width + 0.05 * size;
                };
                for pair in before {
                    place(&mut layout, &mut x, pair, true);
                }
                let base_width = base.width;
                layout.add(base, x, 0.0);
                x += base_width + 0.03 * size;
                for pair in after {
                    place(&mut layout, &mut x, pair, false);
                }
                layout.width = x;
                layout
            }
            MathKind::Limits {
                base,
                under,
                over,
                is_accent,
            } => {
                let moves = matches!(&base.kind, MathKind::Operator(own) if own.moves_limits);
                if moves && !context.is_display {
                    let pair = [under, over].map(|part| part.as_deref().cloned());
                    let scripts = MathNode {
                        style: Arc::clone(style),
                        kind: MathKind::Scripts {
                            base: base.clone(),
                            after: vec![pair],
                            before: Vec::new(),
                        },
                    };
                    return self.set(&scripts, context);
                }
                let base = self.set(base, context);
                let inner = if *is_accent {
                    context
                } else {
                    context.script()
                };
                let mark = |part: &MathNode| match &part.kind {
                    MathKind::Operator(own) if own.is_stretchy => {
                        self.wide(&part.style, own, inner, base.width)
                    }
                    _ => self.set(part, inner),
                };
                let (under, over) = (under.as_deref().map(mark), over.as_deref().map(mark));
                let width = [&under, &over]
                    .into_iter()
                    .flatten()
                    .map(|part| part.width)
                    .fold(base.width, f32::max);
                let gap = size * if *is_accent { 0.05 } else { 0.15 };
                let center = |own: f32| (width - own) / 2.0;
                let (above, below) = (base.ascent, base.descent);
                let mut layout = MathLayout::default();
                let left = center(base.width);
                layout.add(base, left, 0.0);
                if let Some(over) = over {
                    let (x, y) = (center(over.width), -above - gap - over.descent);
                    layout.add(over, x, y);
                }
                if let Some(under) = under {
                    let (x, y) = (center(under.width), below + gap + under.ascent);
                    layout.add(under, x, y);
                }
                layout.width = width;
                layout
            }
            MathKind::Root { base, index } => {
                let base = self.set(base, context);
                let rule = RULE * size;
                let gap = 0.12 * size;
                let (top, bottom) = (-(base.ascent + gap + rule), base.descent.max(0.05 * size));
                let height = bottom - top;
                // The sign gets a little wider as it grows.
                let sign = 0.45 * size + 0.08 * height;
                let small = Context {
                    scale: context.scale * SCRIPT * SCRIPT,
                    is_display: false,
                };
                let index = index.as_deref().map(|index| self.set(index, small));
                let start = index
                    .as_ref()
                    .map_or(0.0, |index| (index.width - 0.45 * sign).max(0.0));
                let mut layout = MathLayout::default();
                let middle = bottom - height * 0.45;
                let end = start + sign + base.width + 0.1 * size;
                layout.items.push(MathItem::Stroke {
                    points: vec![
                        (start, middle + 0.08 * size),
                        (start + 0.18 * sign, middle),
                        (start + 0.5 * sign, bottom),
                        (start + sign, top + rule / 2.0),
                        (end, top + rule / 2.0),
                    ],
                    width: rule,
                    style: Arc::clone(style),
                });
                if let Some(index) = index {
                    let x = start + 0.45 * sign - index.width;
                    let y = middle - 0.1 * size - index.descent;
                    layout.add(index, x.max(0.0), y);
                }
                layout.add(base, start + sign, 0.0);
                layout.width = end;
                layout.ascent = layout.ascent.max(rule - top);
                layout.descent = layout.descent.max(bottom);
                layout
            }
            MathKind::Table { rows, align } => self.table(rows, align, size, context),
        }
    }

    /// Sets parts beside each other. Fences grow with the others.
    fn row(&self, children: &[MathNode], context: Context) -> MathLayout {
        let is_fence = |node: &MathNode| match &node.kind {
            MathKind::Operator(operator) => {
                operator.is_stretchy && !operator.text.starts_with(is_arrow)
            }
            _ => false,
        };
        let mut parts: Vec<Option<MathLayout>> = children
            .iter()
            .map(|child| (!is_fence(child)).then(|| self.set(child, context)))
            .collect();
        let (ascent, descent) = parts
            .iter()
            .flatten()
            .fold((0.0_f32, 0.0_f32), |(ascent, descent), part| {
                (ascent.max(part.ascent), descent.max(part.descent))
            });
        let mut layout = MathLayout::default();
        let mut x = 0.0;
        for (child, part) in children.iter().zip(&mut parts) {
            let part = part.take().unwrap_or_else(|| match &child.kind {
                MathKind::Operator(operator) => {
                    self.operator(&child.style, operator, context, Some((ascent, descent)))
                }
                _ => MathLayout::default(),
            });
            let width = part.width;
            layout.add(part, x, 0.0);
            x += width;
        }
        layout.width = x;
        layout
    }

    /// Sets an operator, stretched to cover the given ascent and descent.
    fn operator(
        &self,
        style: &Arc<Style>,
        operator: &Operator,
        context: Context,
        cover: Option<(f32, f32)>,
    ) -> MathLayout {
        let size = size_of(style, context);
        let axis = AXIS * size;
        let is_script = context.scale < 1.0;
        let space = if is_script {
            (0.0, 0.0)
        } else {
            operator.space
        };
        if matches!(
            operator.text.chars().next(),
            None | Some('\u{2061}'..='\u{2064}')
        ) {
            return MathLayout::default();
        }
        let grown = if operator.is_large && context.is_display {
            1.5
        } else {
            1.0
        };
        let mut inner = self.text(style, &operator.text, (size * grown, size * grown));
        let reach = cover.map_or(0.0, |(up, down)| (up - axis).max(down + axis));
        if operator.is_large || reach > 0.0 {
            // Center the sign on the axis, and make it as tall as what it encloses.
            let (top, bottom) = (inner.ascent, inner.descent);
            let height = (top + bottom).max(0.01);
            let factor = if reach > 0.0 {
                (2.0 * reach * 0.95 / height).clamp(1.0, 200.0)
            } else {
                1.0
            };
            if factor > 1.0 {
                inner = self.text(style, &operator.text, (size * grown, size * grown * factor));
            }
            if operator.is_large || factor > 1.0 {
                let shift = (inner.ascent - inner.descent) / 2.0 - axis;
                let mut centered = MathLayout::default();
                centered.add(inner, 0.0, shift);
                inner = centered;
            }
        }
        let mut layout = MathLayout::default();
        let width = inner.width;
        layout.add(inner, space.0 * size, 0.0);
        layout.width = (space.0 * size + width + space.1 * size).max(0.0);
        layout
    }

    /// Sets an accent or brace that is as wide as its base.
    fn wide(
        &self,
        style: &Arc<Style>,
        operator: &Operator,
        context: Context,
        width: f32,
    ) -> MathLayout {
        let size = size_of(style, context);
        if matches!(operator.text.as_str(), "¯" | "‾" | "_") {
            let rule = RULE * size;
            return MathLayout {
                width,
                ascent: rule,
                descent: 0.0,
                items: vec![MathItem::Rule {
                    x: 0.0,
                    y: -rule,
                    width,
                    height: rule,
                    style: Arc::clone(style),
                }],
            };
        }
        let own = self.text(style, &operator.text, (size, size));
        let factor = (width / own.width.max(0.01)).clamp(1.0, 200.0);
        let mut own = if factor > 1.0 {
            self.text(style, &operator.text, (size * factor, size))
        } else {
            own
        };
        // Accents are drawn high above the baseline. Bring them down to it.
        let bottom = -own.descent;
        if bottom != 0.0 {
            let mut lowered = MathLayout::default();
            let (width, height) = (own.width, own.ascent + own.descent);
            lowered.add(own, 0.0, bottom);
            own = MathLayout {
                width,
                ascent: height,
                descent: 0.0,
                items: lowered.items,
            };
        }
        own
    }

    /// Sets text at a size across and along the baseline. The heights are those of the ink.
    fn text(&self, style: &Arc<Style>, text: &str, size: (f32, f32)) -> MathLayout {
        let mut layout = MathLayout::default();
        if text.is_empty() {
            return layout;
        }
        let fonts = self.fonts.choose(style);
        if fonts.is_empty() {
            return layout;
        }
        let options = ShapeOptions {
            direction: Some(ShapeDirection::LeftToRight),
            ..ShapeOptions::default()
        };
        let query = Fonts::fallback_query(style);
        let whole: Arc<str> = Arc::from(text);
        let (mut top, mut bottom) = (f32::NEG_INFINITY, f32::INFINITY);
        let mut pieces: Vec<((usize, usize), Option<usize>)> = Vec::new();
        for (offset, c) in text.char_indices() {
            let end = offset + c.len_utf8();
            let chosen = match pieces.last() {
                Some((_, prev)) if c.is_whitespace() => *prev,
                _ => fonts.iter().position(|cf| cf.covers(c)),
            };
            match pieces.last_mut() {
                Some((range, prev)) if *prev == chosen => range.1 = end,
                _ => pieces.push(((offset, end), chosen)),
            }
        }
        for ((piece_start, piece_end), chosen) in pieces {
            let sub = &text[piece_start..piece_end];
            let font = chosen
                .and_then(|i| fonts.get(i).map(|cf| cf.font.clone()))
                .or_else(|| self.fonts.fallback_font(style, sub));
            let Some(font) = font else {
                continue;
            };
            for run in shape_with_fallback(self.fonts.library(), &font, sub, &options, &query) {
                let start = layout.width;
                let mut x = 0.0;
                let mut glyphs = Vec::with_capacity(run.glyphs.len());
                let mut last = usize::MAX;
                for (index, glyph) in run.glyphs.iter().enumerate() {
                    let end = run.glyphs[index..]
                        .iter()
                        .map(|next| next.cluster)
                        .find(|&next| next != glyph.cluster)
                        .unwrap_or(run.range.end);
                    let bounds = run.font.glyph_bounds(glyph.glyph);
                    if !bounds.is_empty() {
                        top = top.max(bounds.y1 * glyph.scale + glyph.y_offset);
                        bottom = bottom.min(bounds.y0 * glyph.scale + glyph.y_offset);
                    }
                    let cluster_start = piece_start + glyph.cluster;
                    let cluster_end = piece_start + end;
                    glyphs.push(RunGlyph {
                        glyph: glyph.glyph,
                        x: x + glyph.x_offset * size.0,
                        y: -glyph.y_offset * size.1,
                        advance: glyph.x_advance * size.0,
                        scale: glyph.scale,
                        text: if glyph.cluster == last {
                            (0, 0)
                        } else {
                            (cluster_start as u32, cluster_end as u32)
                        },
                    });
                    last = glyph.cluster;
                    x += glyph.x_advance * size.0;
                }
                layout.items.push(MathItem::Glyphs {
                    x: start,
                    y: 0.0,
                    font: run.font,
                    style: Arc::clone(style),
                    size,
                    text: Arc::clone(&whole),
                    glyphs,
                });
                layout.width += x;
            }
        }
        if top > bottom {
            layout.ascent = top * size.1;
            layout.descent = -bottom * size.1;
        }
        layout
    }

    fn table(
        &self,
        rows: &[Vec<MathNode>],
        align: &[i8],
        size: f32,
        context: Context,
    ) -> MathLayout {
        let inner = Context {
            is_display: false,
            ..context
        };
        let cells: Vec<Vec<MathLayout>> = rows
            .iter()
            .map(|row| row.iter().map(|cell| self.set(cell, inner)).collect())
            .collect();
        let count = cells.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0.0_f32; count];
        for row in &cells {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = width.max(cell.width);
            }
        }
        let gap = 0.8 * size;
        let mut layout = MathLayout::default();
        let mut y = 0.0;
        for (index, row) in cells.into_iter().enumerate() {
            let ascent = row
                .iter()
                .map(|cell| cell.ascent)
                .fold(0.7 * size, f32::max);
            let descent = row
                .iter()
                .map(|cell| cell.descent)
                .fold(0.25 * size, f32::max);
            if index > 0 {
                y += 0.3 * size;
            }
            y += ascent;
            let mut x = 0.0;
            for (column, cell) in row.into_iter().enumerate() {
                let free = widths[column] - cell.width;
                let own = align
                    .get(column)
                    .or_else(|| align.last())
                    .copied()
                    .unwrap_or(0);
                let shift = match own {
                    -1 => 0.0,
                    1 => free,
                    _ => free / 2.0,
                };
                layout.add(cell, x + shift, y);
                x += widths[column] + gap;
            }
            y += descent;
        }
        // The middle of the table is on the axis.
        let shift = -y / 2.0 - AXIS * size;
        let mut centered = MathLayout::default();
        centered.add(layout, 0.0, shift);
        let gaps = gap * count.saturating_sub(1) as f32;
        centered.width = widths.iter().sum::<f32>() + gaps;
        centered.ascent = y / 2.0 + AXIS * size;
        centered.descent = y / 2.0 - AXIS * size;
        centered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_have_units_and_names() {
        assert_eq!(math_length("0.5em", 10.0), Some(5.0));
        assert_eq!(math_length(" 2ex ", 10.0), Some(10.0));
        assert_eq!(math_length("3pt", 10.0), Some(3.0));
        assert_eq!(math_length("thickmathspace", 18.0), Some(5.0));
        assert_eq!(math_length("wide", 10.0), None);
    }

    #[test]
    fn letters_have_mathematical_variants() {
        assert_eq!(styled_letter("double-struck", 'R'), 'ℝ');
        assert_eq!(styled_letter("double-struck", 'A'), '𝔸');
        assert_eq!(styled_letter("fraktur", 'g'), '𝔤');
        assert_eq!(styled_letter("italic", 'x'), 'x');
    }
}
