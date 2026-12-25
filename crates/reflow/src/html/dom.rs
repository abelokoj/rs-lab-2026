//! A compact tree of elements and text.

use std::error::Error;
use std::fmt;
use std::iter;

/// Marks a missing link between nodes.
const NONE: u32 = u32::MAX;

/// Most nodes in one tree.
pub(crate) const MAX_NODES: usize = 8_000_000;

/// Identifies a node of a [`Dom`]. It stays valid while the tree is edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub(crate) u32);

impl NodeId {
    /// The node above the root element.
    pub(crate) const DOCUMENT: Self = Self(0);

    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }

    const fn from_link(link: u32) -> Option<Self> {
        if link == NONE { None } else { Some(Self(link)) }
    }
}

/// Which vocabulary an element belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Namespace {
    Html,
    Svg,
    MathMl,
    Other,
}

impl Namespace {
    pub(crate) fn from_uri(uri: &str) -> Self {
        match uri {
            "http://www.w3.org/1999/xhtml" | "" => Self::Html,
            "http://www.w3.org/2000/svg" => Self::Svg,
            "http://www.w3.org/1998/Math/MathML" => Self::MathMl,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Element {
    pub(crate) name: Box<str>,
    pub(crate) namespace: Namespace,
    /// Names as written, with their prefix; those of HTML elements are in lower case.
    pub(crate) attributes: Vec<(Box<str>, Box<str>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NodeData {
    Document,
    Element(Box<Element>),
    Text(String),
}

#[derive(Debug, Clone)]
struct Node {
    parent: u32,
    previous: u32,
    next: u32,
    first: u32,
    last: u32,
    data: NodeData,
}

/// Why a [`Dom`] could not be edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DomError {
    /// The node does not belong to this tree.
    UnknownNode,
    /// Text cannot contain other nodes, and the document node cannot be moved or removed.
    WrongKind,
    /// The node would end up inside itself.
    Cycle,
    /// The node to insert next to is not in the tree.
    Detached,
}

impl fmt::Display for DomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnknownNode => "the node does not belong to this tree",
            Self::WrongKind => "this kind of node does not allow the change",
            Self::Cycle => "a node cannot be moved into itself",
            Self::Detached => "the reference node is not in the tree",
        })
    }
}

impl Error for DomError {}

/// A document that can be searched and edited.
///
/// New nodes start outside the tree: create them, then [`append`](Self::append) them.
///
/// # Examples
///
/// ```
/// use rupdf_reflow::html::Dom;
///
/// # fn main() -> Result<(), rupdf_reflow::html::DomError> {
/// let mut dom = Dom::parse("<ul id=list></ul>");
/// let list = dom.find(dom.root(), "ul", None).expect("the list is there");
/// let item = dom.create_element("li");
/// dom.append(list, item)?;
/// dom.append_text(item, "First")?;
/// dom.set_style(item, "color", "red")?;
/// assert_eq!(dom.text(list), "First");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Dom {
    nodes: Vec<Node>,
}

impl Default for Dom {
    fn default() -> Self {
        Self::empty()
    }
}

impl Dom {
    /// Parses HTML, repairing it where needed. The result always has a `body` element.
    #[must_use]
    pub fn parse(html: &str) -> Self {
        super::parse::parse_html(html).dom
    }

    pub(crate) fn empty() -> Self {
        Self {
            nodes: vec![Node::new(NodeData::Document)],
        }
    }

    /// Returns the node above the root element.
    #[must_use]
    pub const fn root(&self) -> NodeId {
        NodeId::DOCUMENT
    }

    /// Returns the `body` element, or the root if there is none.
    #[must_use]
    pub fn body(&self) -> NodeId {
        self.find(self.root(), "body", None)
            .unwrap_or_else(|| self.root())
    }

    /// Returns the first element inside `within`, in document order, that has this name and
    /// attribute.
    ///
    /// An empty `name` stands for any element. `attribute` is a name and, optionally, the value it
    /// must have.
    #[must_use]
    pub fn find(
        &self,
        within: NodeId,
        name: &str,
        attribute: Option<(&str, Option<&str>)>,
    ) -> Option<NodeId> {
        self.descendants(within)
            .find(|&node| self.matches(node, name, attribute))
    }

    /// Returns the next element after `node` that has this name and attribute, looking through the
    /// rest of the document.
    #[must_use]
    pub fn find_next(
        &self,
        node: NodeId,
        name: &str,
        attribute: Option<(&str, Option<&str>)>,
    ) -> Option<NodeId> {
        self.node(node)?;
        iter::successors(self.following(node, NodeId::DOCUMENT), |&node| {
            self.following(node, NodeId::DOCUMENT)
        })
        .find(|&node| self.matches(node, name, attribute))
    }

    fn matches(&self, node: NodeId, name: &str, attribute: Option<(&str, Option<&str>)>) -> bool {
        let Some(element) = self.element(node) else {
            return false;
        };
        (name.is_empty() || element.name.eq_ignore_ascii_case(name))
            && attribute.is_none_or(|(key, value)| {
                let found = self.attribute(node, key);
                found.is_some() && value.is_none_or(|value| found == Some(value))
            })
    }

    /// Returns the name of an element, or `None` for text.
    #[must_use]
    pub fn name(&self, node: NodeId) -> Option<&str> {
        self.element(node).map(|element| &*element.name)
    }

    /// Returns the value of an attribute.
    #[must_use]
    pub fn attribute(&self, node: NodeId, name: &str) -> Option<&str> {
        self.element(node)?
            .attributes
            .iter()
            .find(|(key, _)| &**key == name)
            .map(|(_, value)| &**value)
    }

    /// Returns all text inside a node, joined.
    #[must_use]
    pub fn text(&self, node: NodeId) -> String {
        iter::once(node)
            .chain(self.descendants(node))
            .filter_map(|node| self.own_text(node))
            .collect()
    }

    /// Returns the node around this one.
    #[must_use]
    pub fn parent(&self, node: NodeId) -> Option<NodeId> {
        NodeId::from_link(self.node(node)?.parent)
    }

    /// Returns the first node inside this one.
    #[must_use]
    pub fn first_child(&self, node: NodeId) -> Option<NodeId> {
        NodeId::from_link(self.node(node)?.first)
    }

    /// Returns the last node inside this one.
    #[must_use]
    pub fn last_child(&self, node: NodeId) -> Option<NodeId> {
        NodeId::from_link(self.node(node)?.last)
    }

    /// Returns the node after this one in the same parent.
    #[must_use]
    pub fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        NodeId::from_link(self.node(node)?.next)
    }

    /// Returns the node before this one in the same parent.
    #[must_use]
    pub fn previous_sibling(&self, node: NodeId) -> Option<NodeId> {
        NodeId::from_link(self.node(node)?.previous)
    }

    /// Iterates over the nodes directly inside this one.
    pub fn children(&self, node: NodeId) -> impl Iterator<Item = NodeId> {
        iter::successors(self.first_child(node), move |&child| {
            self.next_sibling(child)
        })
    }

    /// Iterates over all nodes inside this one, in document order.
    pub fn descendants(&self, node: NodeId) -> impl Iterator<Item = NodeId> {
        iter::successors(self.following(node, node), move |&next| {
            self.following(next, node)
        })
    }

    /// Creates an element that is not in the tree yet.
    pub fn create_element(&mut self, name: &str) -> NodeId {
        self.push(NodeData::Element(Box::new(Element {
            name: name.to_ascii_lowercase().into(),
            namespace: Namespace::Html,
            attributes: Vec::new(),
        })))
    }

    /// Creates a piece of text that is not in the tree yet.
    pub fn create_text(&mut self, text: impl Into<String>) -> NodeId {
        self.push(NodeData::Text(text.into()))
    }

    /// Copies a node and everything inside it. The copy is not in the tree yet.
    ///
    /// # Errors
    ///
    /// Fails if the node does not exist or is the document node.
    pub fn clone_node(&mut self, node: NodeId) -> Result<NodeId, DomError> {
        if node == NodeId::DOCUMENT {
            return Err(DomError::WrongKind);
        }
        let sources: Vec<NodeId> = iter::once(node).chain(self.descendants(node)).collect();
        let mut copies = std::collections::HashMap::with_capacity(sources.len());
        let mut copy_of_node = None;
        for source in sources {
            let original = self.node(source).ok_or(DomError::UnknownNode)?;
            let (data, parent) = (original.data.clone(), original.parent);
            let copy = self.push(data);
            copies.insert(source.0, copy);
            match copy_of_node {
                None => copy_of_node = Some(copy),
                Some(_) => {
                    if let Some(&parent) = copies.get(&parent) {
                        self.link_last(parent, copy);
                    }
                }
            }
        }
        copy_of_node.ok_or(DomError::UnknownNode)
    }

    /// Puts a node at the end of `parent`, moving it if it is elsewhere in the tree.
    ///
    /// # Errors
    ///
    /// Fails if a node does not exist, `parent` is text, or `parent` is inside `child`.
    pub fn append(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        self.check_move(parent, child)?;
        self.unlink(child);
        self.link_last(parent, child);
        Ok(())
    }

    /// Adds text at the end of `parent` and returns its node.
    ///
    /// # Errors
    ///
    /// Fails if `parent` does not exist or is text.
    pub fn append_text(
        &mut self,
        parent: NodeId,
        text: impl Into<String>,
    ) -> Result<NodeId, DomError> {
        let node = self.create_text(text);
        self.append(parent, node)?;
        Ok(node)
    }

    /// Adds an image at the end of `parent` and returns its element.
    ///
    /// `source` is a path in the archive of the document or a `data:` address, and `alternate`
    /// describes the image to readers who cannot see it.
    ///
    /// # Errors
    ///
    /// Fails if `parent` does not exist or is text.
    pub fn append_image(
        &mut self,
        parent: NodeId,
        source: &str,
        alternate: &str,
    ) -> Result<NodeId, DomError> {
        let node = self.create_element("img");
        self.set_attribute(node, "src", source)?;
        self.set_attribute(node, "alt", alternate)?;
        self.append(parent, node)?;
        Ok(node)
    }

    /// Puts a node before `sibling`.
    ///
    /// # Errors
    ///
    /// Fails if a node does not exist, `sibling` has no parent, or `sibling` is inside `node`.
    pub fn insert_before(&mut self, sibling: NodeId, node: NodeId) -> Result<(), DomError> {
        let parent = self.parent(sibling).ok_or(DomError::Detached)?;
        self.check_move(parent, node)?;
        if sibling == node {
            return Ok(());
        }
        self.unlink(node);
        self.link_before(sibling, node);
        Ok(())
    }

    /// Puts a node after `sibling`.
    ///
    /// # Errors
    ///
    /// Fails if a node does not exist, `sibling` has no parent, or `sibling` is inside `node`.
    pub fn insert_after(&mut self, sibling: NodeId, node: NodeId) -> Result<(), DomError> {
        let parent = self.parent(sibling).ok_or(DomError::Detached)?;
        self.check_move(parent, node)?;
        if sibling == node {
            return Ok(());
        }
        self.unlink(node);
        match self.next_sibling(sibling) {
            Some(next) => self.link_before(next, node),
            None => self.link_last(parent, node),
        }
        Ok(())
    }

    /// Takes a node out of the tree. It can be put back later.
    ///
    /// # Errors
    ///
    /// Fails if the node does not exist or is the document node.
    pub fn remove(&mut self, node: NodeId) -> Result<(), DomError> {
        self.node(node).ok_or(DomError::UnknownNode)?;
        if node == NodeId::DOCUMENT {
            return Err(DomError::WrongKind);
        }
        self.unlink(node);
        Ok(())
    }

    /// Sets an attribute, replacing its old value.
    ///
    /// # Errors
    ///
    /// Fails if the node is not an element.
    pub fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), DomError> {
        let element = self.element_mut(node)?;
        match element
            .attributes
            .iter_mut()
            .find(|(key, _)| **key == *name)
        {
            Some((_, old)) => *old = value.into(),
            None => element.attributes.push((name.into(), value.into())),
        }
        Ok(())
    }

    /// Removes an attribute and returns its value.
    ///
    /// # Errors
    ///
    /// Fails if the node is not an element.
    pub fn remove_attribute(
        &mut self,
        node: NodeId,
        name: &str,
    ) -> Result<Option<String>, DomError> {
        let attributes = &mut self.element_mut(node)?.attributes;
        let position = attributes.iter().position(|(key, _)| **key == *name);
        Ok(position.map(|index| attributes.remove(index).1.into_string()))
    }

    /// Adds a CSS property to the `style` attribute of an element.
    ///
    /// # Errors
    ///
    /// Fails if the node is not an element.
    pub fn set_style(&mut self, node: NodeId, property: &str, value: &str) -> Result<(), DomError> {
        // Later declarations win, so the old value may stay.
        let old = self.attribute(node, "style").unwrap_or_default().trim_end();
        let separator = if old.is_empty() || old.ends_with(';') {
            ""
        } else {
            ";"
        };
        let style = format!("{old}{separator}{property}:{value}");
        self.set_attribute(node, "style", &style)
    }

    /// Replaces the content of an element with text, or the characters of a piece of text.
    ///
    /// # Errors
    ///
    /// Fails if the node does not exist.
    pub fn set_text(&mut self, node: NodeId, text: impl Into<String>) -> Result<(), DomError> {
        let data = &mut self.node_mut(node).ok_or(DomError::UnknownNode)?.data;
        if let NodeData::Text(old) = data {
            *old = text.into();
            return Ok(());
        }
        while let Some(child) = self.first_child(node) {
            self.unlink(child);
        }
        self.append_text(node, text).map(|_| ())
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn element(&self, node: NodeId) -> Option<&Element> {
        match &self.node(node)?.data {
            NodeData::Element(element) => Some(element),
            NodeData::Document | NodeData::Text(_) => None,
        }
    }

    /// Returns the characters of a text node.
    pub(crate) fn own_text(&self, node: NodeId) -> Option<&str> {
        match &self.node(node)?.data {
            NodeData::Text(text) => Some(text),
            NodeData::Document | NodeData::Element(_) => None,
        }
    }

    /// Whether the node is an HTML element with this name.
    pub(crate) fn is_html(&self, node: NodeId, name: &str) -> bool {
        self.element(node)
            .is_some_and(|element| element.namespace == Namespace::Html && *element.name == *name)
    }

    /// Returns the element around this one.
    pub(crate) fn parent_element(&self, node: NodeId) -> Option<NodeId> {
        self.parent(node).filter(|&parent| parent != self.root())
    }

    /// Iterates over the element children of a node.
    pub(crate) fn child_elements(&self, node: NodeId) -> impl Iterator<Item = NodeId> {
        self.children(node)
            .filter(move |&child| self.element(child).is_some())
    }

    /// Returns the node after `node` in document order, without leaving `top`.
    pub(crate) fn following(&self, node: NodeId, top: NodeId) -> Option<NodeId> {
        self.first_child(node)
            .or_else(|| self.following_outside(node, top))
    }

    /// Like [`following`](Self::following), but skips what is inside `node`.
    pub(crate) fn following_outside(&self, mut node: NodeId, top: NodeId) -> Option<NodeId> {
        while node != top {
            if let Some(next) = self.next_sibling(node) {
                return Some(next);
            }
            node = self.parent(node)?;
        }
        None
    }

    /// Adds a node without links.
    pub(crate) fn push(&mut self, data: NodeData) -> NodeId {
        // Parsers stop at MAX_NODES. Editing far past that would exhaust memory first.
        let index = u32::try_from(self.nodes.len()).expect("fewer than 2^32 nodes");
        self.nodes.push(Node::new(data));
        NodeId(index)
    }

    /// Adds text at the end of `parent`, joining it with text already there.
    pub(crate) fn append_or_merge_text(&mut self, parent: NodeId, text: &str) {
        if let Some(last) = self.last_child(parent)
            && let Some(NodeData::Text(old)) = self.node_mut(last).map(|node| &mut node.data)
        {
            old.push_str(text);
            return;
        }
        let node = self.push(NodeData::Text(text.to_owned()));
        self.link_last(parent, node);
    }

    /// Adds text before `sibling`, joining it with text already there.
    pub(crate) fn insert_or_merge_text(&mut self, sibling: NodeId, text: &str) {
        if let Some(previous) = self.previous_sibling(sibling)
            && let Some(NodeData::Text(old)) = self.node_mut(previous).map(|node| &mut node.data)
        {
            old.push_str(text);
            return;
        }
        let node = self.push(NodeData::Text(text.to_owned()));
        self.link_before(sibling, node);
    }

    /// Returns the same tree with nodes numbered in document order and without detached ones.
    pub(crate) fn compacted(mut self) -> Self {
        let order: Vec<NodeId> = iter::once(self.root())
            .chain(self.descendants(self.root()))
            .collect();
        let mut renumbered = vec![NONE; self.nodes.len()];
        for (new, old) in (0_u32..).zip(&order) {
            renumbered[old.index()] = new;
        }
        let renumber = |link: u32| renumbered.get(link as usize).copied().unwrap_or(NONE);
        let nodes = order
            .iter()
            .map(|old| {
                let node = &mut self.nodes[old.index()];
                Node {
                    parent: renumber(node.parent),
                    previous: renumber(node.previous),
                    next: renumber(node.next),
                    first: renumber(node.first),
                    last: renumber(node.last),
                    data: std::mem::replace(&mut node.data, NodeData::Document),
                }
            })
            .collect();
        Self { nodes }
    }

    fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.index())
    }

    fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.get_mut(id.index())
    }

    pub(crate) fn element_mut(&mut self, node: NodeId) -> Result<&mut Element, DomError> {
        match &mut self.node_mut(node).ok_or(DomError::UnknownNode)?.data {
            NodeData::Element(element) => Ok(element),
            NodeData::Document | NodeData::Text(_) => Err(DomError::WrongKind),
        }
    }

    fn check_move(&self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        let parent_data = &self.node(parent).ok_or(DomError::UnknownNode)?.data;
        self.node(child).ok_or(DomError::UnknownNode)?;
        if matches!(parent_data, NodeData::Text(_)) || child == NodeId::DOCUMENT {
            return Err(DomError::WrongKind);
        }
        let mut around = iter::successors(Some(parent), |&node| self.parent(node));
        if around.any(|node| node == child) {
            return Err(DomError::Cycle);
        }
        Ok(())
    }

    /// Takes a node out of its parent, if it has one.
    pub(crate) fn unlink(&mut self, id: NodeId) {
        let Some(node) = self.node_mut(id) else {
            return;
        };
        let parent = std::mem::replace(&mut node.parent, NONE);
        let previous = std::mem::replace(&mut node.previous, NONE);
        let next = std::mem::replace(&mut node.next, NONE);
        match self.node_mut(NodeId(previous)) {
            Some(previous) => previous.next = next,
            None => {
                if let Some(parent) = self.node_mut(NodeId(parent)) {
                    parent.first = next;
                }
            }
        }
        match self.node_mut(NodeId(next)) {
            Some(next) => next.previous = previous,
            None => {
                if let Some(parent) = self.node_mut(NodeId(parent)) {
                    parent.last = previous;
                }
            }
        }
    }

    /// Puts an unlinked node at the end of `parent`.
    pub(crate) fn link_last(&mut self, parent: NodeId, child: NodeId) {
        let Some(parent_node) = self.node_mut(parent) else {
            return;
        };
        let last = std::mem::replace(&mut parent_node.last, child.0);
        if last == NONE {
            parent_node.first = child.0;
        }
        if let Some(last) = self.node_mut(NodeId(last)) {
            last.next = child.0;
        }
        if let Some(node) = self.node_mut(child) {
            node.parent = parent.0;
            node.previous = last;
        }
    }

    /// Puts an unlinked node before `sibling`, which must have a parent.
    pub(crate) fn link_before(&mut self, sibling: NodeId, node: NodeId) {
        let Some(sibling_node) = self.node_mut(sibling) else {
            return;
        };
        let parent = sibling_node.parent;
        let previous = std::mem::replace(&mut sibling_node.previous, node.0);
        match self.node_mut(NodeId(previous)) {
            Some(previous) => previous.next = node.0,
            None => {
                if let Some(parent) = self.node_mut(NodeId(parent)) {
                    parent.first = node.0;
                }
            }
        }
        if let Some(new) = self.node_mut(node) {
            new.parent = parent;
            new.previous = previous;
            new.next = sibling.0;
        }
    }
}

impl Node {
    const fn new(data: NodeData) -> Self {
        Self {
            parent: NONE,
            previous: NONE,
            next: NONE,
            first: NONE,
            last: NONE,
            data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outline(dom: &Dom, node: NodeId) -> String {
        dom.children(node)
            .map(|child| match dom.name(child) {
                Some(name) => format!("{name}({})", outline(dom, child)),
                None => dom.text(child),
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn nodes_move_between_places() {
        let mut dom = Dom::empty();
        let root = dom.root();
        let (a, b, c) = (
            dom.create_element("a"),
            dom.create_element("b"),
            dom.create_element("c"),
        );
        dom.append(root, a).expect("a fits");
        dom.append(root, c).expect("c fits");
        dom.insert_before(c, b).expect("b fits");
        assert_eq!(outline(&dom, root), "a(),b(),c()");
        dom.insert_after(c, a).expect("a moves");
        assert_eq!(outline(&dom, root), "b(),c(),a()");
        dom.append(b, c).expect("c moves");
        assert_eq!(outline(&dom, root), "b(c()),a()");
        assert_eq!(dom.append(c, b), Err(DomError::Cycle));
        dom.remove(b).expect("b goes");
        assert_eq!(outline(&dom, root), "a()");
        assert_eq!(dom.insert_before(b, c), Err(DomError::Detached));
    }

    #[test]
    fn copies_are_independent() {
        let mut dom = Dom::empty();
        let root = dom.root();
        let list = dom.create_element("ul");
        dom.append(root, list).expect("it fits");
        let item = dom.create_element("li");
        dom.append(list, item).expect("it fits");
        dom.append_text(item, "one").expect("it fits");
        let copy = dom.clone_node(list).expect("it can be copied");
        dom.append(root, copy).expect("it fits");
        dom.set_text(item, "two").expect("it has text");
        assert_eq!(outline(&dom, root), "ul(li(two)),ul(li(one))");
    }

    #[test]
    fn compacting_puts_nodes_in_document_order() {
        let mut dom = Dom::empty();
        let root = dom.root();
        let (late, early) = (dom.create_element("late"), dom.create_element("early"));
        dom.create_element("lost");
        dom.append(root, late).expect("it fits");
        dom.insert_before(late, early).expect("it fits");
        let dom = dom.compacted();
        assert_eq!(dom.len(), 3);
        assert_eq!(dom.name(NodeId(1)), Some("early"));
        assert_eq!(dom.name(NodeId(2)), Some("late"));
        assert_eq!(dom.previous_sibling(NodeId(2)), Some(NodeId(1)));
    }
}
