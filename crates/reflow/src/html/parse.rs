//! Turning HTML and XHTML text into a [`Dom`].

use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tree_builder::TreeBuilderOpts;
use html5ever::{Attribute, ParseOpts, QualName, parse_document};
use rupdf_core::xml;

use super::dom::{Dom, Element, MAX_NODES, Namespace, NodeData, NodeId};
use super::{HtmlSource, Syntax};

/// Bytes given to the HTML parser at once. Limits are checked between two pieces.
const PIECE: usize = 16 * 1024;

/// Elements nested deeper than this end the parsing of HTML, because the parser searches the list
/// of open elements for every tag.
const MAX_OPEN: u32 = 20_000;

/// A parsed document.
#[derive(Debug, Default)]
pub(super) struct Parsed {
    pub(super) dom: Dom,
    pub(super) warnings: Vec<String>,
}

pub(super) fn parse(source: &HtmlSource) -> Parsed {
    match source.syntax {
        Syntax::Html => parse_html(&source.html),
        Syntax::Xhtml => parse_xhtml(&source.html),
    }
}

pub(super) fn parse_html(html: &str) -> Parsed {
    let is_full = Rc::new(Cell::new(false));
    let sink = Sink {
        state: RefCell::new(State {
            dom: Dom::empty(),
            names: vec![document_name()],
            depths: vec![0],
            templates: HashMap::new(),
        }),
        is_full: Rc::clone(&is_full),
    };
    let options = ParseOpts {
        tree_builder: TreeBuilderOpts {
            // Scripts never run, so the content of `noscript` is shown.
            scripting_enabled: false,
            ..TreeBuilderOpts::default()
        },
        ..ParseOpts::default()
    };
    let mut parser = parse_document(sink, options);
    let mut rest = html;
    while !rest.is_empty() && !is_full.get() {
        let (piece, tail) = rest.split_at(rest.floor_char_boundary(PIECE.min(rest.len())));
        parser.process(StrTendril::from_slice(piece));
        rest = tail;
    }
    let mut parsed = parser.finish();
    if !rest.is_empty() {
        parsed.warnings.push(
            "the document has too many or too deeply nested elements; the rest is left out"
                .to_owned(),
        );
    }
    parsed
}

fn parse_xhtml(text: &str) -> Parsed {
    let text = replace_entities(text);
    let Ok(document) = xml::Document::parse(text.as_bytes()) else {
        let mut parsed = parse_html(&expand_empty_tags(&text));
        parsed
            .warnings
            .push("the XHTML is not well-formed and was read as HTML".to_owned());
        return parsed;
    };
    let mut parsed = Parsed::default();
    // Each open node of the source with its copy.
    let mut open = vec![(document.document_node(), NodeId::DOCUMENT)];
    let mut next = document.document_node().first_child();
    while let Some(node) = next {
        while open.len() > 1 && open.last().map(|(node, _)| *node) != node.parent() {
            open.pop();
        }
        let parent = open.last().map_or(NodeId::DOCUMENT, |(_, copy)| *copy);
        if parsed.dom.len() >= MAX_NODES {
            parsed
                .warnings
                .push("the document has too many elements; the rest is left out".to_owned());
            break;
        }
        match node.kind() {
            xml::NodeKind::Element => {
                let copy = parsed.dom.push(NodeData::Element(Box::new(element(node))));
                parsed.dom.link_last(parent, copy);
                open.push((node, copy));
            }
            xml::NodeKind::Text | xml::NodeKind::CData => {
                let text = node.value().unwrap_or_default();
                if parent != NodeId::DOCUMENT && !text.is_empty() {
                    parsed.dom.append_or_merge_text(parent, text);
                }
            }
            _ => {}
        }
        next = node.first_child().or_else(|| {
            let mut node = node;
            loop {
                if let Some(next) = node.next_sibling() {
                    return Some(next);
                }
                node = node.parent()?;
            }
        });
    }
    parsed
}

fn element(node: xml::Node<'_>) -> Element {
    let namespace = Namespace::from_uri(node.namespace().unwrap_or_default());
    let name = node.local_name();
    Element {
        name: if namespace == Namespace::Html {
            name.to_ascii_lowercase().into()
        } else {
            name.into()
        },
        namespace,
        attributes: node
            .attributes()
            .filter(|attribute| !attribute.name().starts_with("xmlns"))
            .map(|attribute| (attribute.name().into(), attribute.value().into()))
            .collect(),
    }
}

/// Replaces the entities that HTML defines and XML does not, such as `&nbsp;`.
fn replace_entities(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // Entity names are ASCII and at most 32 characters long.
        let end = rest.bytes().take(40).position(|byte| byte == b';');
        let entity = end.and_then(|end| {
            let name = &rest[1..=end];
            let built_in = ["amp;", "lt;", "gt;", "quot;", "apos;"].contains(&name);
            let &(first, second) = html5ever::data::NAMED_ENTITIES
                .get(name)
                .filter(|entity| !built_in && entity.0 != 0)?;
            Some((end, first, second))
        });
        match entity {
            Some((end, first, second)) => {
                out.extend(char::from_u32(first));
                if second != 0 {
                    out.extend(char::from_u32(second));
                }
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Writes `<a/>` as `<a></a>`, because HTML ignores the slash.
fn expand_empty_tags(text: &str) -> String {
    const VOID: [&str; 14] = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = tag_end(rest) else { break };
        let (tag, tail) = rest.split_at(end);
        rest = tail;
        let name: &str = tag[1..]
            .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
            .next()
            .unwrap_or_default();
        match tag.strip_suffix("/>") {
            Some(start) if !name.is_empty() && !VOID.contains(&name) => {
                out.push_str(start);
                out.push_str("></");
                out.push_str(name);
                out.push('>');
            }
            _ => out.push_str(tag),
        }
    }
    out.push_str(rest);
    out
}

/// Returns the length of the tag or comment at the start of `text`.
fn tag_end(text: &str) -> Option<usize> {
    if text.starts_with("<!--") {
        return text.find("-->").map(|end| end + 3);
    }
    let mut quote = None;
    for (index, byte) in text.bytes().enumerate() {
        match (quote, byte) {
            (None, b'>') => return Some(index + 1),
            (None, b'"' | b'\'') => quote = Some(byte),
            (Some(open), _) if open == byte => quote = None,
            _ => {}
        }
    }
    None
}

fn document_name() -> QualName {
    QualName::new(None, "".into(), "".into())
}

struct State {
    dom: Dom,
    /// The parser's names of the nodes, by index.
    names: Vec<QualName>,
    /// Nesting of each node when it was added.
    depths: Vec<u32>,
    /// Contents of `template` elements, which are never shown.
    templates: HashMap<NodeId, NodeId>,
}

impl State {
    fn add(&mut self, data: NodeData, name: QualName) -> NodeId {
        self.names.push(name);
        self.depths.push(0);
        self.dom.push(data)
    }

    /// Text nodes are added by the tree itself, so the other lists have to catch up.
    fn catch_up(&mut self) {
        self.names.resize_with(self.dom.len(), document_name);
        self.depths.resize(self.dom.len(), 0);
    }

    fn set_depth(&mut self, child: NodeId, parent: Option<NodeId>) -> u32 {
        let depth = parent.map_or(0, |parent| self.depths[parent.index()] + 1);
        self.depths[child.index()] = depth;
        depth
    }
}

/// Receives the tree that `html5ever` builds.
struct Sink {
    state: RefCell<State>,
    /// Set when a limit is reached; the caller then stops feeding the parser.
    is_full: Rc<Cell<bool>>,
}

impl Sink {
    fn check(&self, nodes: usize, depth: u32) {
        if nodes >= MAX_NODES || depth >= MAX_OPEN {
            self.is_full.set(true);
        }
    }
}

impl TreeSink for Sink {
    type Handle = NodeId;
    type Output = Parsed;
    type ElemName<'a> = Ref<'a, QualName>;

    fn finish(self) -> Parsed {
        Parsed {
            dom: self.state.into_inner().dom.compacted(),
            warnings: Vec::new(),
        }
    }

    // Browsers accept these errors silently, and so do we.
    fn parse_error(&self, _message: Cow<'static, str>) {}

    fn get_document(&self) -> NodeId {
        NodeId::DOCUMENT
    }

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> Ref<'a, QualName> {
        Ref::map(self.state.borrow(), |state| &state.names[target.index()])
    }

    fn create_element(
        &self,
        name: QualName,
        attributes: Vec<Attribute>,
        flags: ElementFlags,
    ) -> NodeId {
        let mut state = self.state.borrow_mut();
        let element = Element {
            name: (&*name.local).into(),
            namespace: Namespace::from_uri(&name.ns),
            attributes: attributes.iter().map(convert_attribute).collect(),
        };
        let node = state.add(NodeData::Element(Box::new(element)), name);
        if flags.template {
            let contents = state.add(NodeData::Document, document_name());
            state.templates.insert(node, contents);
        }
        self.check(state.dom.len(), 0);
        node
    }

    fn create_comment(&self, _text: StrTendril) -> NodeId {
        // An empty text node takes the place of a comment, which nothing needs.
        let mut state = self.state.borrow_mut();
        let node = state.add(NodeData::Text(String::new()), document_name());
        self.check(state.dom.len(), 0);
        node
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> NodeId {
        self.create_comment(StrTendril::new())
    }

    fn append(&self, parent: &NodeId, child: NodeOrText<NodeId>) {
        let mut state = self.state.borrow_mut();
        match child {
            NodeOrText::AppendNode(node) => {
                state.dom.unlink(node);
                state.dom.link_last(*parent, node);
                let depth = state.set_depth(node, Some(*parent));
                self.check(0, depth);
            }
            NodeOrText::AppendText(text) => {
                state.dom.append_or_merge_text(*parent, &text);
                state.catch_up();
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &NodeId,
        previous: &NodeId,
        child: NodeOrText<NodeId>,
    ) {
        let has_parent = self.state.borrow().dom.parent(*element).is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(previous, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &NodeId) -> NodeId {
        let state = self.state.borrow();
        state.templates.get(target).copied().unwrap_or(*target)
    }

    fn same_node(&self, x: &NodeId, y: &NodeId) -> bool {
        x == y
    }

    // Every document is laid out by the standard.
    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &NodeId, new_node: NodeOrText<NodeId>) {
        let mut state = self.state.borrow_mut();
        match new_node {
            NodeOrText::AppendNode(node) => {
                state.dom.unlink(node);
                state.dom.link_before(*sibling, node);
                let parent = state.dom.parent(*sibling);
                let depth = state.set_depth(node, parent);
                self.check(0, depth);
            }
            NodeOrText::AppendText(text) => {
                state.dom.insert_or_merge_text(*sibling, &text);
                state.catch_up();
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &NodeId, attributes: Vec<Attribute>) {
        let mut state = self.state.borrow_mut();
        if let Ok(element) = state.dom.element_mut(*target) {
            for (name, value) in attributes.iter().map(convert_attribute) {
                if !element.attributes.iter().any(|(known, _)| *known == name) {
                    element.attributes.push((name, value));
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &NodeId) {
        self.state.borrow_mut().dom.unlink(*target);
    }

    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        let mut state = self.state.borrow_mut();
        while let Some(child) = state.dom.first_child(*node) {
            state.dom.unlink(child);
            state.dom.link_last(*new_parent, child);
        }
    }
}

fn convert_attribute(attribute: &Attribute) -> (Box<str>, Box<str>) {
    let local = &*attribute.name.local;
    let name = match &attribute.name.prefix {
        Some(prefix) if !prefix.is_empty() => format!("{}:{local}", &**prefix).into(),
        _ => local.into(),
    };
    (name, (&*attribute.value).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_html_is_repaired() {
        let dom = parse_html("<p>one<p>two<table><tr><td>x</table>").dom;
        let body = dom.body();
        let names: Vec<_> = dom
            .children(body)
            .filter_map(|node| dom.name(node))
            .collect();
        assert_eq!(names, ["p", "p"]);
        assert!(dom.find(body, "tbody", None).is_some());
        assert_eq!(dom.text(body), "onetwox");
    }

    #[test]
    fn xhtml_keeps_empty_elements_empty() {
        let source = HtmlSource::xhtml(
            "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><a id=\"x\"/>t&nbsp;u</body></html>",
            "",
        );
        let dom = parse(&source).dom;
        let anchor = dom.find(dom.root(), "a", Some(("id", Some("x"))));
        assert_eq!(dom.text(anchor.expect("the anchor exists")), "");
        assert_eq!(dom.text(dom.body()), "t\u{a0}u");
    }

    #[test]
    fn malformed_xhtml_is_read_as_html() {
        let source = HtmlSource::xhtml("<html><body><a id='x'/>one<br>two</body></html>", "");
        let parsed = parse(&source);
        assert_eq!(parsed.warnings.len(), 1);
        let anchor = parsed.dom.find(parsed.dom.root(), "a", None);
        assert_eq!(parsed.dom.text(anchor.expect("the anchor exists")), "");
        assert_eq!(parsed.dom.text(parsed.dom.body()), "onetwo");
    }

    #[test]
    fn deep_nesting_ends_the_parsing() {
        let parsed = parse_html(&"<div>".repeat(100_000));
        assert!(!parsed.warnings.is_empty());
        assert!(parsed.dom.len() < 50_000);
    }

    #[test]
    fn foreign_elements_have_their_namespace() {
        let dom = parse_html("<svg viewBox='0 0 1 1'><use xlink:href='#a'/></svg><math><mi>x").dom;
        let svg = dom.find(dom.root(), "svg", None).expect("svg exists");
        assert_eq!(dom.element(svg).map(|e| e.namespace), Some(Namespace::Svg));
        assert_eq!(dom.attribute(svg, "viewBox"), Some("0 0 1 1"));
        let link = dom.find(svg, "use", None).expect("use exists");
        assert_eq!(dom.attribute(link, "xlink:href"), Some("#a"));
        let math = dom.find(dom.root(), "math", None).expect("math exists");
        assert_eq!(
            dom.element(math).map(|e| e.namespace),
            Some(Namespace::MathMl)
        );
    }
}
