//! The cascade: finds the rules for each element and computes its style.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use super::media::MediaContext;
use super::page::{PageQuery, PageRule, PageStyle, parse_size};
use super::properties::{self, BOLDER, LIGHTER, Sources};
use super::selector::{Key, Matcher, PseudoKind, Selector};
use super::sheet::{Declaration, Stylesheet, parse_style_attribute};
use super::style::*;
use super::token::{Token, matching_close, trim};
use super::values::Units;
use crate::html::dom::{Dom, Namespace, NodeId};

/// Most tokens that `var()` may produce in one value.
const MAX_SUBSTITUTED: usize = 20_000;

/// Deepest nesting of `var()` and of custom properties that refer to each other.
const MAX_NESTING: usize = 32;

/// Who wrote a style sheet. Later ones win, except for important declarations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Origin {
    Default,
    Reader,
    Document,
}

/// Position of a style attribute in the order of specificity.
const ATTRIBUTE: u32 = u32::MAX;

struct Entry<'s> {
    selector: &'s Selector,
    declarations: &'s Arc<[Declaration]>,
    origin: Origin,
}

/// Rules filed by the most selective name in their last compound.
#[derive(Default)]
struct Index<'s> {
    ids: HashMap<&'s str, Vec<u32>>,
    classes: HashMap<&'s str, Vec<u32>>,
    tags: HashMap<&'s str, Vec<u32>>,
    others: Vec<u32>,
}

impl Index<'_> {
    fn is_empty(&self) -> bool {
        self.others.is_empty()
            && self.ids.is_empty()
            && self.classes.is_empty()
            && self.tags.is_empty()
    }
}

/// The rules of all style sheets that apply to a page size.
pub(crate) struct Cascade<'s> {
    entries: Vec<Entry<'s>>,
    /// One for elements, then one for each kind of pseudo-element.
    indexes: [Index<'s>; 6],
    pages: Vec<(&'s PageRule, Origin)>,
    context: MediaContext,
}

const fn index_of(pseudo: Option<PseudoKind>) -> usize {
    match pseudo {
        None => 0,
        Some(PseudoKind::Before) => 1,
        Some(PseudoKind::After) => 2,
        Some(PseudoKind::Marker) => 3,
        Some(PseudoKind::FirstLetter) => 4,
        Some(PseudoKind::FirstLine) => 5,
    }
}

impl<'s> Cascade<'s> {
    /// Collects the rules of the sheets, which must be in the order in which they were given.
    pub(crate) fn new(
        sheets: impl IntoIterator<Item = (Origin, &'s Stylesheet)>,
        context: MediaContext,
    ) -> Self {
        let mut cascade = Self {
            entries: Vec::new(),
            indexes: Default::default(),
            pages: Vec::new(),
            context,
        };
        for (origin, sheet) in sheets {
            if !sheet.applies(&context) {
                continue;
            }
            for rule in &sheet.rules {
                let holds = rule.condition.as_ref().is_none_or(|c| c.holds(&context));
                if holds {
                    for selector in &rule.selectors {
                        cascade.add(Entry {
                            selector,
                            declarations: &rule.declarations,
                            origin,
                        });
                    }
                }
            }
            cascade
                .pages
                .extend(sheet.pages.iter().map(|page| (page, origin)));
        }
        cascade
    }

    fn add(&mut self, entry: Entry<'s>) {
        let Ok(id) = u32::try_from(self.entries.len()) else {
            return;
        };
        let selector = entry.selector;
        let index = &mut self.indexes[index_of(selector.pseudo)];
        let list = match selector.key() {
            Key::Id(name) => index.ids.entry(name).or_default(),
            Key::Class(name) => index.classes.entry(name).or_default(),
            Key::Tag(name) => index.tags.entry(name).or_default(),
            Key::Any => &mut index.others,
        };
        list.push(id);
        self.entries.push(entry);
    }

    /// Returns the rules that match an element or its pseudo-element, in the order in which they
    /// were given.
    fn matching(
        &self,
        dom: &Dom,
        matcher: &Matcher<'_>,
        node: NodeId,
        pseudo: Option<PseudoKind>,
    ) -> Vec<u32> {
        let index = &self.indexes[index_of(pseudo)];
        let mut found = Vec::new();
        if index.is_empty() {
            return found;
        }
        let mut check = |list: Option<&Vec<u32>>| {
            for &id in list.into_iter().flatten() {
                if matcher.matches(self.entries[id as usize].selector, node) {
                    found.push(id);
                }
            }
        };
        if let Some(id) = dom.attribute(node, "id") {
            check(index.ids.get(id));
        }
        for class in dom
            .attribute(node, "class")
            .unwrap_or_default()
            .split_ascii_whitespace()
        {
            check(index.classes.get(class));
        }
        if let Some(name) = dom.name(node) {
            if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
                check(index.tags.get(name.to_ascii_lowercase().as_str()));
            } else {
                check(index.tags.get(name));
            }
        }
        check(Some(&index.others));
        found.sort_unstable();
        found.dedup();
        found
    }

    /// Computes the style of a page and of its margin boxes.
    ///
    /// Pages inherit from `root`, so that lengths in `em` follow the text.
    pub(crate) fn page_style(&self, query: &PageQuery<'_>, root: &Arc<Style>) -> PageStyle {
        let mut rules: Vec<(&PageRule, Origin)> = self
            .pages
            .iter()
            .copied()
            .filter(|(rule, _)| rule.matches(query, &self.context))
            .collect();
        rules.sort_by_key(|(rule, origin)| (*origin, rule.specificity()));
        let blocks: Vec<Block<'_>> = rules
            .iter()
            .map(|(rule, origin)| Block {
                declarations: &rule.declarations,
                origin: *origin,
            })
            .collect();
        let units = self.units(root, root.font_size);
        let size = blocks
            .iter()
            .flat_map(|block| block.declarations.iter())
            .filter(|declaration| &*declaration.name == "size")
            .filter_map(|declaration| parse_size(&declaration.value, &units))
            .next_back();
        let mut parent = Style::child_of(root);
        // The writing mode of the text does not turn the page.
        parent.writing_mode = WritingMode::Horizontal;
        let parent = Arc::new(parent);
        let mut style = self.compute(&parent, &blocks, root.font_size, None);
        style.display = Display::Block;
        let style = Arc::new(style);

        let mut kinds = Vec::new();
        for (rule, _) in &rules {
            for (kind, _) in &rule.boxes {
                if !kinds.contains(kind) {
                    kinds.push(*kind);
                }
            }
        }
        let boxes = kinds.into_iter().map(|kind| {
            let (across, down) = kind.alignment();
            let default: Arc<[Declaration]> =
                parse_style_attribute(&format!("text-align:{across};vertical-align:{down}"), "")
                    .into();
            let mut blocks = vec![Block {
                declarations: &default,
                origin: Origin::Default,
            }];
            for (rule, origin) in &rules {
                for (own, declarations) in &rule.boxes {
                    if *own == kind {
                        blocks.push(Block {
                            declarations,
                            origin: *origin,
                        });
                    }
                }
            }
            let mut own = self.compute(&style, &blocks, root.font_size, None);
            own.display = Display::Block;
            (kind, Arc::new(own))
        });
        PageStyle {
            boxes: boxes.collect(),
            style,
            size,
        }
    }

    fn units(&self, style: &Style, root_font_size: f32) -> Units {
        Units {
            font_size: style.font_size,
            root_font_size,
            line_height: style.line_height_with(1.2),
            viewport: (self.context.width, self.context.height),
        }
    }

    /// Computes a style from blocks of declarations in ascending order of origin and specificity.
    fn compute(
        &self,
        parent: &Arc<Style>,
        blocks: &[Block<'_>],
        root_font_size: f32,
        language: Option<Arc<str>>,
    ) -> Style {
        let turned;
        let parent: &Style = if parent.writing_mode.is_vertical() {
            turned = parent.turned_back();
            &turned
        } else {
            parent
        };
        let mut style = Style::child_of(parent);
        if language.is_some() {
            style.language = language;
        }
        let mut ordered: Vec<(&Declaration, Origin)> = Vec::new();
        for block in blocks {
            let plain = block.declarations.iter().filter(|d| !d.is_important);
            ordered.extend(plain.map(|declaration| (declaration, block.origin)));
        }
        // Important declarations count in the opposite order of origins.
        for origin in [Origin::Document, Origin::Reader, Origin::Default] {
            for block in blocks.iter().filter(|block| block.origin == origin) {
                let important = block.declarations.iter().filter(|d| d.is_important);
                ordered.extend(important.map(|declaration| (declaration, origin)));
            }
        }
        let own: HashMap<&str, &[Token]> = ordered
            .iter()
            .filter(|(declaration, _)| declaration.name.starts_with("--"))
            .map(|(declaration, _)| (&*declaration.name, &*declaration.value))
            .collect();
        if !own.is_empty() {
            style.custom = Arc::new(custom_properties(&parent.custom, &own));
        }

        // Values without `var()` and `revert`.
        let mut values: Vec<(&str, Cow<'_, [Token]>)> = Vec::with_capacity(ordered.len());
        for (index, (declaration, origin)) in ordered.iter().enumerate() {
            let name = &*declaration.name;
            if name.starts_with("--") {
                continue;
            }
            let mut value: &[Token] = &declaration.value;
            if matches!(value, [token] if token.is_ident("revert")) {
                let earlier = ordered[..index]
                    .iter()
                    .rev()
                    .find(|(other, from)| from < origin && other.name == declaration.name);
                if let Some((earlier, _)) = earlier {
                    value = &earlier.value;
                }
            }
            if has_variables(value) {
                // A value that turns out to be invalid counts as if it were `unset`.
                values.push((name, Cow::Owned(vec![Token::Ident("unset".into())])));
                let mut out = Vec::new();
                let is_valid = substitute(value, &style.custom, &mut out, 0);
                if is_valid && !trim(&out).is_empty() {
                    values.push((name, Cow::Owned(trim(&out).to_vec())));
                }
            } else {
                values.push((name, Cow::Borrowed(value)));
            }
        }

        // The other values depend on these.
        let mut units = self.units(parent, root_font_size);
        units.line_height = self.context.font_size;
        let sources = Sources {
            parent,
            units: &units,
        };
        for (name, value) in &values {
            if matches!(*name, "direction" | "writing-mode") {
                properties::apply(name, value, &mut style, &sources);
            }
        }
        let flow = (style.writing_mode, style.direction);
        let mut longhands: Vec<(&str, Cow<'_, [Token]>)> = Vec::with_capacity(values.len());
        for (name, value) in values {
            match properties::expand(name, &value, flow, &units) {
                Some(expanded) => {
                    longhands.extend(
                        expanded
                            .into_iter()
                            .map(|(name, value)| (name, value.into())),
                    );
                }
                None => longhands.push((name, value)),
            }
        }
        for (name, value) in longhands.iter().filter(|(name, _)| *name == "font-size") {
            properties::apply(name, value, &mut style, &sources);
        }
        let units = self.units(&style, root_font_size);
        let sources = Sources {
            parent,
            units: &units,
        };
        for (name, value) in &longhands {
            if !matches!(*name, "font-size" | "direction" | "writing-mode") {
                properties::apply(name, value, &mut style, &sources);
            }
        }
        finish(&mut style, parent);
        style
    }
}

/// Declarations that belong together, with their origin.
struct Block<'d> {
    declarations: &'d Arc<[Declaration]>,
    origin: Origin,
}

fn has_variables(tokens: &[Token]) -> bool {
    tokens
        .iter()
        .any(|token| matches!(token, Token::Function(name) if name.eq_ignore_ascii_case("var")))
}

/// Replaces `var()` with values that contain none. Returns `false` if that is not possible.
fn substitute(
    tokens: &[Token],
    known: &CustomProperties,
    out: &mut Vec<Token>,
    depth: usize,
) -> bool {
    if depth > MAX_NESTING {
        return false;
    }
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        if out.len() > MAX_SUBSTITUTED {
            return false;
        }
        if !matches!(token, Token::Function(name) if name.eq_ignore_ascii_case("var")) {
            out.push(token.clone());
            at += 1;
            continue;
        }
        let close = matching_close(tokens, at);
        let inner = trim(tokens.get(at + 1..close).unwrap_or_default());
        at = close + 1;
        let Some((Token::Ident(name), rest)) = inner.split_first() else {
            return false;
        };
        if let Some(value) = known.get(name) {
            out.extend_from_slice(value);
        } else if let [Token::Comma, fallback @ ..] = trim(rest) {
            if !substitute(trim(fallback), known, out, depth + 1) {
                return false;
            }
        } else {
            return false;
        }
    }
    out.len() <= MAX_SUBSTITUTED
}

/// Computes the custom properties of an element from those of its parent and its own.
fn custom_properties(parent: &CustomProperties, own: &HashMap<&str, &[Token]>) -> CustomProperties {
    let mut known = parent.clone();
    known.retain(|name, _| !own.contains_key(&**name));
    let mut names: Vec<&str> = own.keys().copied().collect();
    names.sort_unstable();
    let mut unsettled: HashSet<&str> = names.iter().copied().collect();
    // Each round settles those that refer only to settled ones. What is left after the last
    // round refers to itself or to nothing.
    for _ in 0..MAX_NESTING {
        let before = names.len();
        names.retain(|name| {
            let value = own.get(name).copied().unwrap_or_default();
            let word = |word: &str| matches!(value, [token] if token.is_ident(word));
            if word("initial") {
                unsettled.remove(name);
                return false;
            }
            if word("inherit") || word("unset") || word("revert") {
                if let Some(value) = parent.get(*name) {
                    known.insert((*name).into(), Arc::clone(value));
                }
                unsettled.remove(name);
                return false;
            }
            if references(value).any(|other| unsettled.contains(other)) {
                return true;
            }
            let mut out = Vec::new();
            if substitute(value, &known, &mut out, 0) {
                known.insert((*name).into(), out.into());
            }
            unsettled.remove(name);
            false
        });
        if names.len() == before || names.is_empty() {
            break;
        }
    }
    known
}

/// Returns the names that `var()` refers to.
fn references(tokens: &[Token]) -> impl Iterator<Item = &str> {
    tokens.iter().enumerate().filter_map(move |(index, token)| {
        let is_var = matches!(token, Token::Function(name) if name.eq_ignore_ascii_case("var"));
        if !is_var {
            return None;
        }
        match trim(&tokens[index + 1..]).first() {
            Some(Token::Ident(name)) => Some(&**name),
            _ => None,
        }
    })
}

/// Settles values that depend on others, and turns the style for vertical text.
fn finish(style: &mut Style, parent: &Style) {
    if style.font_weight == BOLDER {
        style.font_weight = match parent.font_weight {
            weight if weight < 350.0 => 400.0,
            weight if weight < 550.0 => 700.0,
            weight => weight.max(900.0),
        };
    } else if style.font_weight == LIGHTER {
        style.font_weight = match parent.font_weight {
            weight if weight < 550.0 => weight.min(100.0),
            weight if weight < 750.0 => 400.0,
            _ => 700.0,
        };
    }
    style.font_size = style.font_size.clamp(0.0, 10_000.0);
    let widths = &mut style.border_width;
    for (width, kind) in [
        (&mut widths.top, style.border_style.top),
        (&mut widths.right, style.border_style.right),
        (&mut widths.bottom, style.border_style.bottom),
        (&mut widths.left, style.border_style.left),
        (&mut style.outline_width, style.outline_style),
        (&mut style.column_rule_width, style.column_rule_style),
    ] {
        if !kind.is_visible() {
            *width = 0.0;
        }
    }
    if style.position.is_out_of_flow() {
        style.float = Float::None;
    }
    let is_item = matches!(
        parent.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
    );
    if is_item && !style.position.is_out_of_flow() {
        style.float = Float::None;
    }
    if is_item || style.float != Float::None || style.position.is_out_of_flow() {
        style.display = style.display.blockified();
    }
    if style.display == Display::Inline && style.writing_mode != parent.writing_mode {
        style.display = Display::InlineBlock;
    }
    let starts_anew = style.float != Float::None
        || style.position.is_out_of_flow()
        || matches!(
            style.display,
            Display::InlineBlock | Display::InlineTable | Display::InlineFlex | Display::InlineGrid
        );
    if !starts_anew {
        style.decorations = Arc::clone(&parent.decorations);
    }
    if style.decoration_line != DecorationLines::default() {
        let own = Decoration {
            lines: style.decoration_line,
            style: style.decoration_style,
            color: style.decoration_color.or_current(style.color),
            thickness: style.decoration_thickness,
            offset: style.underline_offset,
            font_size: style.font_size,
        };
        // Documents with thousands of nested underlines gain nothing from drawing them all.
        if style.decorations.len() < 16 {
            style.decorations = style.decorations.iter().cloned().chain([own]).collect();
        }
    }
    match style.writing_mode {
        WritingMode::Horizontal => {}
        WritingMode::VerticalRl => style.turn(Turn::ToRightToLeft),
        WritingMode::VerticalLr => style.turn(Turn::LeftToRight),
    }
}

/// What decides the style of an element, apart from the document as a whole.
#[derive(PartialEq, Eq, Hash)]
struct StyleKey {
    /// Address of the style of the parent, which the cache keeps alive.
    parent: usize,
    rules: Vec<u32>,
    /// Declarations from attributes.
    attributes: String,
    language: Option<Arc<str>>,
}

/// Computes the styles of the elements of one document.
pub(crate) struct Styler<'c> {
    cascade: &'c Cascade<'c>,
    dom: &'c Dom,
    matcher: Matcher<'c>,
    /// Folder from which addresses in style attributes start.
    base: &'c str,
    /// Whether the attributes of the document may style it.
    uses_attributes: bool,
    root_font_size: Option<f32>,
    /// Styles that were computed before, with the style of the parent.
    cache: HashMap<StyleKey, (Arc<Style>, Arc<Style>)>,
}

impl<'c> Styler<'c> {
    pub(crate) fn new(
        cascade: &'c Cascade<'c>,
        dom: &'c Dom,
        base: &'c str,
        uses_attributes: bool,
    ) -> Self {
        Self {
            cascade,
            dom,
            matcher: Matcher::new(dom),
            base,
            uses_attributes,
            root_font_size: None,
            cache: HashMap::new(),
        }
    }

    /// Returns the style from which the root element inherits.
    pub(crate) fn base_style(&self) -> Arc<Style> {
        let mut style = Style::clone(Style::initial());
        style.font_size = self.cascade.context.font_size;
        Arc::new(style)
    }

    /// Computes the style of an element whose parent has the style `parent`.
    pub(crate) fn style(&mut self, node: NodeId, parent: &Arc<Style>) -> Arc<Style> {
        let rules = self.cascade.matching(self.dom, &self.matcher, node, None);
        let mut attributes = String::new();
        let mut hint_length = 0;
        if self.uses_attributes {
            hints(self.dom, node, &mut attributes);
            hint_length = attributes.len();
            attributes.push_str(self.dom.attribute(node, "style").unwrap_or_default());
        }
        let language = self
            .dom
            .attribute(node, "xml:lang")
            .or_else(|| self.dom.attribute(node, "lang"))
            .map(Arc::from);
        let style = self.cached(parent, rules, (attributes, hint_length), language);
        if self.root_font_size.is_none() {
            self.root_font_size = Some(style.font_size);
        }
        style
    }

    /// Computes the style of a pseudo-element, or returns `None` if no rule mentions it.
    pub(crate) fn pseudo(
        &mut self,
        node: NodeId,
        kind: PseudoKind,
        own: &Arc<Style>,
    ) -> Option<Arc<Style>> {
        let rules = self
            .cascade
            .matching(self.dom, &self.matcher, node, Some(kind));
        if rules.is_empty() {
            return None;
        }
        Some(self.cached(own, rules, (String::new(), 0), None))
    }

    /// Computes a style from rules and attributes, whose first part are presentational hints.
    fn cached(
        &mut self,
        parent: &Arc<Style>,
        rules: Vec<u32>,
        (attributes, hint_length): (String, usize),
        language: Option<Arc<str>>,
    ) -> Arc<Style> {
        let key = StyleKey {
            parent: Arc::as_ptr(parent) as usize,
            rules,
            attributes,
            language,
        };
        if let Some((_, style)) = self.cache.get(&key) {
            return Arc::clone(style);
        }
        let (hints, attribute) = key.attributes.split_at(hint_length);
        let parse = |text: &str| -> Arc<[Declaration]> {
            if text.is_empty() {
                Arc::default()
            } else {
                parse_style_attribute(text, self.base).into()
            }
        };
        let (hints, attribute) = (parse(hints), parse(attribute));
        let mut blocks = vec![(
            0,
            Block {
                declarations: &hints,
                origin: Origin::Document,
            },
        )];
        blocks.extend(key.rules.iter().map(|&id| {
            let entry = &self.cascade.entries[id as usize];
            let block = Block {
                declarations: entry.declarations,
                origin: entry.origin,
            };
            (entry.selector.specificity, block)
        }));
        blocks.push((
            ATTRIBUTE,
            Block {
                declarations: &attribute,
                origin: Origin::Document,
            },
        ));
        // The sort is stable, so rules of equal weight keep their order.
        blocks.sort_by_key(|(specificity, block)| (block.origin, *specificity));
        let blocks: Vec<Block<'_>> = blocks.into_iter().map(|(_, block)| block).collect();
        let root = self
            .root_font_size
            .unwrap_or(self.cascade.context.font_size);
        let style = self
            .cascade
            .compute(parent, &blocks, root, key.language.clone());
        let style = Arc::new(style);
        self.cache
            .insert(key, (Arc::clone(parent), Arc::clone(&style)));
        style
    }
}

/// Writes the attributes that style an element, such as `align` and `bgcolor`, as CSS.
fn hints(dom: &Dom, node: NodeId, out: &mut String) {
    let Some(element) = dom.element(node) else {
        return;
    };
    if element.namespace != Namespace::Html || element.attributes.is_empty() {
        // Cells may still get a style from their table.
        if !matches!(&*element.name, "td" | "th") {
            return;
        }
    }
    let name = &*element.name;
    let get = |key: &str| dom.attribute(node, key).map(str::trim);
    // Writing to a string cannot fail.
    let mut set = |property: &str, value: &str| {
        let _ = write!(out, "{property}:{value};");
    };
    let is_cell = matches!(name, "td" | "th");
    let is_table_part = is_cell || matches!(name, "tr" | "thead" | "tbody" | "tfoot");
    let is_replaced = matches!(
        name,
        "img" | "object" | "embed" | "iframe" | "video" | "canvas" | "applet"
    ) || (name == "input"
        && get("type").is_some_and(|kind| kind.eq_ignore_ascii_case("image")));

    if is_replaced || is_cell || matches!(name, "table" | "hr" | "col" | "colgroup") {
        for key in ["width", "height"] {
            if let Some(size) = get(key).and_then(dimension) {
                set(key, &size);
            }
        }
    }
    if let Some(align) = get("align") {
        let align = align.to_ascii_lowercase();
        match (name, align.as_str()) {
            ("table", "left" | "right") => set("float", &align),
            ("table", "center") => set("margin-inline", "auto"),
            ("hr", "left") => set("margin-left", "0"),
            ("hr", "right") => set("margin-right", "0"),
            ("caption", "bottom") => set("caption-side", "bottom"),
            (_, "left" | "right") if is_replaced => set("float", &align),
            (_, "top" | "bottom") if is_replaced => set("vertical-align", &align),
            (_, "middle" | "absmiddle" | "center") if is_replaced => {
                set("vertical-align", "middle");
            }
            (_, "left" | "right" | "center" | "justify")
                if is_table_part
                    || matches!(
                        name,
                        "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "caption"
                    ) =>
            {
                set("text-align", &align);
            }
            _ => {}
        }
    }
    if is_table_part {
        if let Some(align) = get("valign") {
            let align = align.to_ascii_lowercase();
            if matches!(align.as_str(), "top" | "middle" | "bottom" | "baseline") {
                set("vertical-align", &align);
            }
        }
        if get("nowrap").is_some() {
            set("white-space", "nowrap");
        }
    }
    if is_table_part || matches!(name, "table" | "body") {
        if let Some(color) = get("bgcolor").and_then(legacy_color) {
            set("background-color", &color);
        }
        if let Some(address) = get("background").filter(|address| !address.is_empty()) {
            let address = address.replace(['"', '\\', '\n'], "");
            set("background-image", &format!("url(\"{address}\")"));
        }
    }
    for (key, value) in [("hspace", "margin-inline"), ("vspace", "margin-block")] {
        if let Some(size) = get(key).filter(|_| is_replaced).and_then(dimension) {
            set(value, &size);
        }
    }
    let border = get("border").map(|value| if value.is_empty() { "1" } else { value });
    match name {
        "body" => {
            if let Some(color) = get("text").and_then(legacy_color) {
                set("color", &color);
            }
        }
        "font" => {
            if let Some(color) = get("color").and_then(legacy_color) {
                set("color", &color);
            }
            if let Some(face) = get("face") {
                set("font-family", &face.replace([';', '{', '}'], ""));
            }
            if let Some(size) = get("size").and_then(font_size) {
                set("font-size", size);
            }
        }
        "table" => {
            if let Some(size) = border.and_then(dimension).filter(|size| size != "0px") {
                set("border", &format!("{size} outset gray"));
            }
            if let Some(size) = get("cellspacing").and_then(dimension) {
                set("border-spacing", &size);
            }
            if get("rules").is_some_and(|rules| !rules.is_empty() && rules != "none") {
                set("border-collapse", "collapse");
            }
        }
        "td" | "th" => {
            let mut table = dom.parent(node);
            for _ in 0..4 {
                if table.is_some_and(|table| !dom.is_html(table, "table")) {
                    table = table.and_then(|node| dom.parent(node));
                }
            }
            if let Some(table) = table.filter(|&table| dom.is_html(table, "table")) {
                let has_border = dom
                    .attribute(table, "border")
                    .is_some_and(|border| border.trim() != "0");
                let rules = dom.attribute(table, "rules").unwrap_or_default();
                match rules.to_ascii_lowercase().as_str() {
                    "all" => set("border", "1px solid"),
                    "rows" => set("border-block", "1px solid"),
                    "cols" => set("border-inline", "1px solid"),
                    "none" | "groups" => {}
                    _ if has_border => set("border", "1px inset gray"),
                    _ => {}
                }
                if let Some(size) = dom.attribute(table, "cellpadding").and_then(dimension) {
                    set("padding", &size);
                }
            }
        }
        "img" => {
            if let Some(size) = border.and_then(dimension) {
                set("border", &format!("{size} solid"));
            }
        }
        "hr" => {
            if let Some(color) = get("color").and_then(legacy_color) {
                set("color", &color);
                set("border-style", "solid");
            }
            if get("noshade").is_some() {
                set("border-style", "solid");
            }
            if let Some(size) = get("size").and_then(dimension) {
                set("height", &size);
            }
        }
        "br" => {
            if let Some(clear) = get("clear") {
                set("clear", &clear.to_ascii_lowercase());
            }
        }
        "ol" | "ul" | "li" => {
            // Letters differ only by case, so CSS names cannot be used for them.
            let style = get("type").and_then(|kind| {
                Some(match kind {
                    "1" => "decimal",
                    "a" => "lower-alpha",
                    "A" => "upper-alpha",
                    "i" => "lower-roman",
                    "I" => "upper-roman",
                    _ => ["disc", "circle", "square", "none"]
                        .into_iter()
                        .find(|known| kind.eq_ignore_ascii_case(known))?,
                })
            });
            if let Some(style) = style {
                set("list-style-type", style);
            }
        }
        _ => {}
    }
}

/// Reads the number at the start of an attribute, with `%` if it follows.
fn dimension(text: &str) -> Option<String> {
    let text = text.trim();
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let value: f32 = text[..end].parse().ok()?;
    let unit = if text[end..].trim_start().starts_with('%') {
        "%"
    } else {
        "px"
    };
    Some(format!("{value}{unit}"))
}

/// Reads a color attribute, where the `#` is often missing.
fn legacy_color(text: &str) -> Option<String> {
    let is_hex = matches!(text.len(), 3 | 6) && text.bytes().all(|b| b.is_ascii_hexdigit());
    if is_hex {
        return Some(format!("#{text}"));
    }
    let is_plain = text
        .strip_prefix('#')
        .unwrap_or(text)
        .bytes()
        .all(|b| b.is_ascii_alphanumeric());
    (is_plain && !text.is_empty()).then(|| text.to_owned())
}

fn font_size(text: &str) -> Option<&'static str> {
    let number: i32 = text.trim_start_matches('+').parse().ok()?;
    let is_relative = text.starts_with(['+', '-']);
    Some(
        match if is_relative {
            number.saturating_add(3)
        } else {
            number
        } {
            ..=1 => "x-small",
            2 => "small",
            3 => "medium",
            4 => "large",
            5 => "x-large",
            6 => "xx-large",
            7.. => "xxx-large",
        },
    )
}

#[cfg(test)]
mod tests {
    use super::super::color::Rgba;
    use super::super::values::Length;
    use super::*;

    fn style_of(css: &str, html: &str, id: &str) -> Arc<Style> {
        let default = Stylesheet::parse(include_str!("default.css"), "");
        let sheet = Stylesheet::parse(css, "");
        let context = MediaContext::default();
        let sheets = [(Origin::Default, &default), (Origin::Document, &sheet)];
        let cascade = Cascade::new(sheets, context);
        let dom = Dom::parse(html);
        let mut styler = Styler::new(&cascade, &dom, "", true);
        let target = dom
            .find(dom.root(), "", Some(("id", Some(id))))
            .expect("it exists");
        let mut path = vec![target];
        while let Some(parent) = path.last().and_then(|&node| dom.parent_element(node)) {
            path.push(parent);
        }
        let mut style = styler.base_style();
        for node in path.into_iter().rev() {
            style = styler.style(node, &style);
        }
        style
    }

    const RED: Rgba = Rgba::opaque([1.0, 0.0, 0.0]);

    #[test]
    fn specificity_order_and_importance() {
        let css = "p { color: red } #x { color: blue } p.a { color: green !important } \
                   p { color: black !important }";
        let style = style_of(css, "<p id=x class=a style='color: yellow'>", "x");
        assert_eq!(style.color.rgb, [0.0, 128.0 / 255.0, 0.0]);
        let style = style_of("p { color: red } p { color: nonsense }", "<p id=x>", "x");
        assert_eq!(style.color, RED);
    }

    #[test]
    fn inheritance_and_relative_sizes() {
        let css = "body { font-size: 20pt } div { font-size: 50%; margin-left: 2em } \
                   p { margin: inherit; font-size: 2rem }";
        let style = style_of(css, "<div><p id=x>", "x");
        assert_eq!(style.margin.left, Some(Length::points(20.0)));
        assert_eq!(style.font_size, 24.0);
        assert_eq!(style.display, Display::Block);
    }

    #[test]
    fn variables() {
        let css = ":root { --a: var(--b, 1pt) 2pt; --c: red; --x: var(--y); --y: var(--x) } \
                   p { padding: var(--a); color: var(--c); margin-top: var(--x); \
                   background-color: var(--none, red) }";
        let style = style_of(css, "<p id=x>", "x");
        assert_eq!(style.padding.top, Length::points(1.0));
        assert_eq!(style.padding.left, Length::points(2.0));
        assert_eq!(style.color, RED);
        // The value is invalid, which leaves the initial one and not that of the default sheet.
        assert_eq!(style.margin.top, Some(Length::ZERO));
        assert_eq!(style.background_color.or_current(Rgba::BLACK), RED);
    }

    #[test]
    fn attributes_style_old_documents() {
        let html = "<table border=1 cellpadding=4><tr><td id=x bgcolor=ff0000 align=right>";
        let style = style_of("", html, "x");
        assert_eq!(style.padding.left, Length::points(3.0));
        assert_eq!(style.border_width.top, 0.75);
        assert_eq!(style.text_align, TextAlign::Right);
        assert_eq!(style.background_color.or_current(Rgba::BLACK), RED);
    }

    #[test]
    fn floats_become_blocks_and_decorations_add_up() {
        let css = "span { float: left } u { color: red }";
        let style = style_of(css, "<s><u><i id=y>a</i><span id=x>b</span></u></s>", "x");
        assert_eq!(style.display, Display::Block);
        assert!(style.decorations.is_empty());
        let style = style_of(css, "<s><u><i id=y>a</i></u></s>", "y");
        assert_eq!(style.decorations.len(), 2);
        assert_eq!(style.decorations[1].color, RED);
    }

    #[test]
    fn revert_brings_back_the_default() {
        let style = style_of(
            "p { display: inline } #x { display: revert }",
            "<p id=x>",
            "x",
        );
        assert_eq!(style.display, Display::Block);
    }

    #[test]
    fn pages_have_margins_and_boxes() {
        let css = "@page { margin: 10pt; @bottom-center { content: 'x'; color: red } } \
                   @page :first { margin-top: 50pt } @page wide { size: a4 landscape }";
        let sheet = Stylesheet::parse(css, "");
        let cascade = Cascade::new([(Origin::Document, &sheet)], MediaContext::default());
        let query = PageQuery {
            name: "wide",
            is_first: true,
            is_left: false,
            is_blank: false,
        };
        let page = cascade.page_style(&query, Style::initial());
        assert_eq!(page.style.margin.top, Some(Length::points(50.0)));
        assert_eq!(page.style.margin.left, Some(Length::points(10.0)));
        assert!(matches!(page.size, Some(super::super::page::PageSize::Fixed(w, h)) if w > h));
        assert_eq!(page.boxes.len(), 1);
        assert_eq!(page.boxes[0].1.color, RED);
        assert_eq!(page.boxes[0].1.text_align, TextAlign::Center);
    }
}
