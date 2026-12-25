//! A small XML document tree.
//!
//! [`Document::parse`] accepts well-formed XML. [`Document::parse_lenient`] accepts anything and
//! recovers as a browser would. Both read any encoding named by a byte order mark or the XML
//! declaration. External entities are never loaded, and entities declared in the document are
//! expanded only when they hold plain text, up to a fixed total size.

mod parse;
mod write;

use std::error::Error;
use std::fmt;
use std::iter;

pub use write::{escape_attribute, escape_text};

/// Marks a missing link between nodes.
const NONE: u32 = u32::MAX;

/// Elements nested deeper than this are an error, or are flattened when parsing leniently.
pub const MAX_DEPTH: usize = 4096;

/// Why [`Document::parse`] rejected a file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum XmlError {
    /// The file is larger than 1 GiB.
    TooLarge,
    /// The bytes are not valid in the file's encoding.
    InvalidEncoding,
    /// The file breaks a rule of XML.
    Syntax {
        /// Line of the mistake, counting from 1.
        line: usize,
        /// What is wrong.
        message: &'static str,
    },
}

impl fmt::Display for XmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("xml file is larger than 1 GiB"),
            Self::InvalidEncoding => f.write_str("xml file has bytes that its encoding forbids"),
            Self::Syntax { line, message } => write!(f, "xml line {line}: {message}"),
        }
    }
}

impl Error for XmlError {}

/// A byte range of the document's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Span {
    start: u32,
    end: u32,
}

/// What a [`Node`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKind {
    /// The document itself, above the root element.
    Document,
    /// An element.
    Element,
    /// Text, with entities replaced.
    Text,
    /// Text from a CDATA section.
    CData,
    /// A comment.
    Comment,
    /// A processing instruction.
    ProcessingInstruction,
}

#[derive(Debug, Clone)]
struct NodeData {
    kind: NodeKind,
    parent: u32,
    next: u32,
    first_child: u32,
    last_child: u32,
    /// Element name or processing instruction target.
    name: Span,
    /// Namespace of an element; content of any other node.
    value: Span,
    first_attribute: u32,
    end_attribute: u32,
}

#[derive(Debug, Clone)]
struct AttributeData {
    name: Span,
    value: Span,
    namespace: Span,
}

/// A parsed XML file.
#[derive(Debug, Clone)]
pub struct Document {
    /// The decoded file, followed by the strings that differ from it because of entities.
    text: String,
    /// All nodes in document order. The first one is the document.
    nodes: Vec<NodeData>,
    attributes: Vec<AttributeData>,
    warnings: Vec<String>,
}

impl Document {
    /// Parses a well-formed XML file.
    ///
    /// # Errors
    ///
    /// Fails at the first broken rule, when elements nest deeper than [`MAX_DEPTH`], when the
    /// bytes do not fit the declared encoding, or when the file is larger than 1 GiB.
    pub fn parse(bytes: &[u8]) -> Result<Self, XmlError> {
        parse::parse(bytes, parse::Mode::Strict)
    }

    /// Parses whatever can be read from a file, however damaged.
    ///
    /// The mistakes found are in [`warnings`](Self::warnings). A file larger than 1 GiB gives an
    /// empty document.
    #[must_use]
    pub fn parse_lenient(bytes: &[u8]) -> Self {
        parse::parse(bytes, parse::Mode::Lenient).unwrap_or_else(|error| {
            let mut document = Self::empty(String::new());
            document.warnings.push(error.to_string());
            document
        })
    }

    fn empty(text: String) -> Self {
        Self {
            text,
            nodes: vec![NodeData {
                kind: NodeKind::Document,
                parent: NONE,
                next: NONE,
                first_child: NONE,
                last_child: NONE,
                name: Span::default(),
                value: Span::default(),
                first_attribute: 0,
                end_attribute: 0,
            }],
            attributes: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// Returns the node that holds the root element and the comments around it.
    #[must_use]
    pub fn document_node(&self) -> Node<'_> {
        Node {
            document: self,
            index: 0,
        }
    }

    /// Returns the root element, or `None` when a lenient parse found no element.
    #[must_use]
    pub fn root(&self) -> Option<Node<'_>> {
        self.document_node().elements().next()
    }

    /// Returns the node with the given [`Node::id`].
    #[must_use]
    pub fn node(&self, id: NodeId) -> Option<Node<'_>> {
        self.link(id.0)
    }

    /// Returns the mistakes that a lenient parse recovered from.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Writes the document as XML text, without an XML declaration or document type.
    #[must_use]
    pub fn to_xml(&self) -> String {
        self.document_node().to_xml()
    }

    fn slice(&self, span: Span) -> &str {
        self.text
            .get(span.start as usize..span.end as usize)
            .unwrap_or_default()
    }

    fn link(&self, index: u32) -> Option<Node<'_>> {
        ((index as usize) < self.nodes.len()).then_some(Node {
            document: self,
            index,
        })
    }
}

/// Identifies a node within its [`Document`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(u32);

/// A node of a [`Document`]. Copying it is free.
#[derive(Clone, Copy)]
pub struct Node<'doc> {
    document: &'doc Document,
    /// Always a valid index into `document.nodes`.
    index: u32,
}

impl PartialEq for Node<'_> {
    /// Two nodes are equal when they are the same node of the same document.
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.document, other.document) && self.index == other.index
    }
}

impl Eq for Node<'_> {}

impl fmt::Debug for Node<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Node")
            .field("index", &self.index)
            .field("kind", &self.kind())
            .field("name", &self.name())
            .field("value", &self.value())
            .finish()
    }
}

impl<'doc> Node<'doc> {
    fn data(self) -> &'doc NodeData {
        &self.document.nodes[self.index as usize]
    }

    /// Returns a number that finds this node again through [`Document::node`].
    #[must_use]
    pub fn id(self) -> NodeId {
        NodeId(self.index)
    }

    /// Returns what this node is.
    #[must_use]
    pub fn kind(self) -> NodeKind {
        self.data().kind
    }

    /// Returns `true` for elements.
    #[must_use]
    pub fn is_element(self) -> bool {
        self.kind() == NodeKind::Element
    }

    /// Returns the element name as written, with its prefix, such as `w:p`.
    ///
    /// For a processing instruction this is the target. Other nodes have an empty name.
    #[must_use]
    pub fn name(self) -> &'doc str {
        self.document.slice(self.data().name)
    }

    /// Returns the element name without its prefix.
    #[must_use]
    pub fn local_name(self) -> &'doc str {
        split_name(self.name()).1
    }

    /// Returns the prefix of the element name, if it has one.
    #[must_use]
    pub fn prefix(self) -> Option<&'doc str> {
        split_name(self.name()).0
    }

    /// Returns the namespace of the element, if it is in one.
    #[must_use]
    pub fn namespace(self) -> Option<&'doc str> {
        let data = self.data();
        let namespace = self.document.slice(data.value);
        (data.kind == NodeKind::Element && !namespace.is_empty()).then_some(namespace)
    }

    /// Returns the content of a text, CDATA, comment, or processing instruction node.
    ///
    /// Elements and the document have none; see [`text`](Self::text).
    #[must_use]
    pub fn value(self) -> Option<&'doc str> {
        let data = self.data();
        let has_value = !matches!(data.kind, NodeKind::Element | NodeKind::Document);
        has_value.then(|| self.document.slice(data.value))
    }

    /// Iterates over the attributes in the order written, including namespace declarations.
    pub fn attributes(self) -> impl Iterator<Item = Attribute<'doc>> {
        let data = self.data();
        let document = self.document;
        document
            .attributes
            .get(data.first_attribute as usize..data.end_attribute as usize)
            .unwrap_or_default()
            .iter()
            .map(move |attribute| Attribute {
                name: document.slice(attribute.name),
                value: document.slice(attribute.value),
                namespace: document.slice(attribute.namespace),
            })
    }

    /// Returns the value of an attribute, by its name as written, such as `r:id`.
    #[must_use]
    pub fn attr(self, name: &str) -> Option<&'doc str> {
        self.attributes()
            .find(|attribute| attribute.name == name)
            .map(|attribute| attribute.value)
    }

    /// Returns the value of an attribute by namespace and local name, whatever its prefix.
    #[must_use]
    pub fn attr_ns(self, namespace: &str, local_name: &str) -> Option<&'doc str> {
        self.attributes()
            .find(|attribute| {
                attribute.namespace == namespace && attribute.local_name() == local_name
            })
            .map(|attribute| attribute.value)
    }

    /// Returns the node this one is in, or `None` for the document.
    #[must_use]
    pub fn parent(self) -> Option<Self> {
        self.document.link(self.data().parent)
    }

    /// Returns the first node inside this one.
    #[must_use]
    pub fn first_child(self) -> Option<Self> {
        self.document.link(self.data().first_child)
    }

    /// Returns the node after this one, in the same parent.
    #[must_use]
    pub fn next_sibling(self) -> Option<Self> {
        self.document.link(self.data().next)
    }

    /// Iterates over the nodes directly inside this one, of every kind.
    pub fn children(self) -> impl Iterator<Item = Self> {
        iter::successors(self.first_child(), |node| node.next_sibling())
    }

    /// Iterates over the elements directly inside this one.
    pub fn elements(self) -> impl Iterator<Item = Self> {
        self.children().filter(|node| node.is_element())
    }

    /// Returns the first element directly inside this one that [`matches`](Self::matches) `name`.
    #[must_use]
    pub fn child(self, name: &str) -> Option<Self> {
        self.elements().find(|node| node.matches(name))
    }

    /// Iterates over all nodes below this one, in document order.
    pub fn descendants(self) -> impl Iterator<Item = Self> {
        iter::successors(self.next_within(self), move |node| node.next_within(self))
    }

    /// Returns the first element below this one that [`matches`](Self::matches) `name`.
    #[must_use]
    pub fn find(self, name: &str) -> Option<Self> {
        self.descendants().find(|node| node.matches(name))
    }

    /// Iterates over the elements below this one that [`matches`](Self::matches) `name`.
    pub fn find_all(self, name: &str) -> impl Iterator<Item = Self> {
        self.descendants().filter(move |node| node.matches(name))
    }

    /// Returns `true` for an element called `name`.
    ///
    /// A `name` with a colon is compared with the whole name, and one without is compared with
    /// the local name, so `p` matches both `<p>` and `<w:p>`.
    #[must_use]
    pub fn matches(self, name: &str) -> bool {
        let own = if name.contains(':') {
            self.name()
        } else {
            self.local_name()
        };
        self.is_element() && own == name
    }

    /// Returns all the text in this node, joined.
    #[must_use]
    pub fn text(self) -> String {
        let is_text = |node: &Self| matches!(node.kind(), NodeKind::Text | NodeKind::CData);
        if is_text(&self) {
            return self.value().unwrap_or_default().to_owned();
        }
        self.descendants()
            .filter(is_text)
            .filter_map(Self::value)
            .collect()
    }

    /// Writes this node and everything in it as XML text.
    ///
    /// Namespaces declared on elements around this one are not repeated.
    #[must_use]
    pub fn to_xml(self) -> String {
        write::write(self)
    }

    /// Returns the node after this one in document order, without leaving `top`.
    fn next_within(self, top: Self) -> Option<Self> {
        if let Some(child) = self.first_child() {
            return Some(child);
        }
        let mut node = self;
        while node.index != top.index {
            if let Some(next) = node.next_sibling() {
                return Some(next);
            }
            node = node.parent()?;
        }
        None
    }
}

/// One attribute of an element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attribute<'doc> {
    name: &'doc str,
    value: &'doc str,
    namespace: &'doc str,
}

impl<'doc> Attribute<'doc> {
    /// Returns the name as written, with its prefix.
    #[must_use]
    pub fn name(self) -> &'doc str {
        self.name
    }

    /// Returns the name without its prefix.
    #[must_use]
    pub fn local_name(self) -> &'doc str {
        split_name(self.name).1
    }

    /// Returns the namespace that the prefix stands for. Attributes without a prefix have none.
    #[must_use]
    pub fn namespace(self) -> Option<&'doc str> {
        (!self.namespace.is_empty()).then_some(self.namespace)
    }

    /// Returns the value, with entities replaced.
    #[must_use]
    pub fn value(self) -> &'doc str {
        self.value
    }
}

fn split_name(name: &str) -> (Option<&str>, &str) {
    match name.split_once(':') {
        Some((prefix, local)) => (Some(prefix), local),
        None => (None, name),
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Document>();
    assert_send_sync::<Node<'_>>();
    assert_send_sync::<XmlError>();
};

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = br#"<?xml version="1.0"?>
<!-- top -->
<r xmlns="urn:a" xmlns:b="urn:b"><b:p id="1" b:id="2">one &amp; <i>two</i></b:p><q/><![CDATA[<x>]]></r>"#;

    #[test]
    fn walks_the_tree() {
        let document = Document::parse(SAMPLE).expect("sample is well formed");
        let root = document.root().expect("sample has a root");
        assert_eq!((root.name(), root.namespace()), ("r", Some("urn:a")));
        let p = root.child("p").expect("p is a child");
        assert_eq!((p.name(), p.local_name()), ("b:p", "p"));
        assert_eq!((p.prefix(), p.namespace()), (Some("b"), Some("urn:b")));
        assert_eq!(p.attr("id"), Some("1"));
        assert_eq!(p.attr("b:id"), Some("2"));
        assert_eq!(p.attr_ns("urn:b", "id"), Some("2"));
        assert_eq!(p.attr("none"), None);
        assert_eq!(p.text(), "one & two");
        assert_eq!(p.parent(), Some(root));
        assert_eq!(root.text(), "one & two<x>");
        let i = root.find("i").expect("i is below the root");
        assert_eq!(i.namespace(), Some("urn:a"));
        assert_eq!(i.descendants().count(), 1);
        assert_eq!(document.node(i.id()), Some(i));
        assert_eq!(root.children().count(), 3);
        assert_eq!(root.elements().count(), 2);
        assert_eq!(root.find_all("q").count(), 1);
        assert_eq!(root.find("b:p"), Some(p));
        assert_eq!(document.document_node().children().count(), 2);
    }

    #[test]
    fn descendants_stay_inside() {
        let document = Document::parse(b"<a><b><c/></b><d/></a>").expect("well formed");
        let b = document.root().and_then(|a| a.child("b")).expect("b");
        let names: Vec<&str> = b.descendants().map(Node::name).collect();
        assert_eq!(names, ["c"]);
        let c = b.child("c").expect("c");
        assert_eq!(c.descendants().count(), 0);
    }
}
