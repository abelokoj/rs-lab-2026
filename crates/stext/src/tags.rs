//! Structure tags of the page.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use rupdf_display::StructureRole;

use crate::{StructureElement, StructureId, TextRole};

/// Elements nested deeper than this count as their ancestor at this depth.
const MAX_DEPTH: usize = 128;

/// Returns the public name of a node, or `None` for 0.
pub(crate) fn structure_id(node: u32) -> Option<StructureId> {
    NonZeroU32::new(node).map(StructureId)
}

/// Collects the structure elements that hold content. Node 0 is the page itself.
#[derive(Debug, Default)]
pub(crate) struct TagTree {
    elements: Vec<StructureElement>,
    depths: Vec<usize>,
    /// Finds an element that is opened again.
    known: HashMap<(u32, u32, Arc<str>), u32>,
    open: Vec<u32>,
}

impl TagTree {
    /// Returns the innermost open element, or 0.
    pub(crate) fn current(&self) -> u32 {
        self.open.last().copied().unwrap_or(0)
    }

    pub(crate) fn begin(&mut self, role: Option<StructureRole>, name: &Arc<str>, index: u32) {
        let parent = self.current();
        let depth = match parent {
            0 => 1,
            _ => self.depths.get(parent as usize - 1).map_or(1, |d| d + 1),
        };
        if depth > MAX_DEPTH {
            self.open.push(parent);
            return;
        }
        let key = (parent, index, Arc::clone(name));
        if let Some(&node) = self.known.get(&key) {
            self.open.push(node);
            return;
        }
        let Ok(node) = u32::try_from(self.elements.len() + 1) else {
            self.open.push(parent);
            return;
        };
        self.elements.push(StructureElement {
            parent: structure_id(parent),
            role,
            name: Arc::clone(name),
            index,
        });
        self.depths.push(depth);
        self.known.insert(key, node);
        self.open.push(node);
    }

    pub(crate) fn end(&mut self) {
        self.open.pop();
    }

    pub(crate) fn finish(self) -> Tags {
        Tags::new(self.elements)
    }
}

/// The structure elements of a page, with their logical order.
#[derive(Debug, Default)]
pub(crate) struct Tags {
    elements: Vec<StructureElement>,
    /// Position of each node in logical order; node 0 comes first.
    ranks: Vec<u32>,
}

impl Tags {
    fn new(elements: Vec<StructureElement>) -> Self {
        // Children always come after their parents, so nothing here can loop.
        let mut children: Vec<Vec<u32>> = vec![Vec::new(); elements.len() + 1];
        for (node, element) in (1_u32..).zip(&elements) {
            let parent = element.parent.map_or(0, |parent| parent.0.get());
            if let Some(siblings) = children.get_mut(parent as usize) {
                siblings.push(node);
            }
        }
        let mut ranks = vec![0; elements.len() + 1];
        let mut open = vec![0_u32];
        let mut rank = 0;
        while let Some(node) = open.pop() {
            if let Some(place) = ranks.get_mut(node as usize) {
                *place = rank;
            }
            rank += 1;
            if let Some(siblings) = children.get_mut(node as usize) {
                siblings.sort_by_key(|&child| {
                    elements
                        .get(child as usize - 1)
                        .map_or(0, |element| element.index)
                });
                open.extend(siblings.iter().rev());
            }
        }
        Self { elements, ranks }
    }

    pub(crate) fn element(&self, node: u32) -> Option<&StructureElement> {
        self.elements.get((node as usize).checked_sub(1)?)
    }

    pub(crate) fn into_elements(self) -> Vec<StructureElement> {
        self.elements
    }

    /// Returns the position in logical order.
    pub(crate) fn rank(&self, node: u32) -> u32 {
        self.ranks.get(node as usize).copied().unwrap_or(0)
    }

    /// Returns a node and its ancestors, innermost first.
    fn ancestors(&self, node: u32) -> impl Iterator<Item = (u32, &StructureElement)> {
        let mut next = node;
        std::iter::from_fn(move || {
            let element = self.element(next)?;
            let node = next;
            next = element.parent.map_or(0, |parent| parent.0.get());
            Some((node, element))
        })
    }

    /// Returns the nodes from the outermost ancestor down to `node` itself.
    pub(crate) fn path(&self, node: u32) -> Vec<u32> {
        let mut path: Vec<u32> = self.ancestors(node).map(|(node, _)| node).collect();
        path.reverse();
        path
    }

    /// Returns `true` for content that is not part of the document's text.
    pub(crate) fn is_artifact(&self, node: u32) -> bool {
        self.ancestors(node)
            .any(|(_, element)| element.role == Some(StructureRole::Artifact))
    }

    /// Returns the element that forms the block around a node.
    pub(crate) fn block_node(&self, node: u32) -> u32 {
        let mut found = 0;
        for (node, element) in self.ancestors(node) {
            match element.role {
                Some(StructureRole::ListItem) => return node,
                // A list item's label and body belong to one block.
                Some(StructureRole::Paragraph) if found == 0 => found = node,
                Some(StructureRole::ListBody | StructureRole::Label) => {}
                role if found == 0 && !role.is_some_and(is_inline) => return node,
                _ if found != 0 => return found,
                _ => {}
            }
        }
        found
    }

    /// Returns the part that content of a node plays, if a tag tells.
    pub(crate) fn text_role(&self, node: u32) -> Option<TextRole> {
        self.ancestors(node).find_map(|(_, element)| {
            Some(match element.role? {
                StructureRole::Title | StructureRole::Heading | StructureRole::H1 => {
                    TextRole::Heading(1)
                }
                StructureRole::H2 => TextRole::Heading(2),
                StructureRole::H3 => TextRole::Heading(3),
                StructureRole::H4 => TextRole::Heading(4),
                StructureRole::H5 => TextRole::Heading(5),
                StructureRole::H6 => TextRole::Heading(6),
                StructureRole::ListItem => TextRole::ListItem,
                StructureRole::Caption => TextRole::Caption,
                StructureRole::Note | StructureRole::FeNote => TextRole::Footnote,
                StructureRole::Aside => TextRole::Sidebar,
                StructureRole::Code => TextRole::Code,
                _ => return None,
            })
        })
    }
}

/// Elements that are parts of a line.
fn is_inline(role: StructureRole) -> bool {
    matches!(
        role,
        StructureRole::Sub
            | StructureRole::Label
            | StructureRole::Span
            | StructureRole::Quote
            | StructureRole::Note
            | StructureRole::Reference
            | StructureRole::BibEntry
            | StructureRole::Code
            | StructureRole::Link
            | StructureRole::Annot
            | StructureRole::Em
            | StructureRole::Strong
            | StructureRole::Ruby
            | StructureRole::RubyBase
            | StructureRole::RubyText
            | StructureRole::RubyPunctuation
            | StructureRole::Warichu
            | StructureRole::WarichuText
            | StructureRole::WarichuPunctuation
            | StructureRole::NonStruct
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(tree: &mut TagTree, role: StructureRole, index: u32) -> u32 {
        tree.begin(Some(role), &Arc::from(role.name()), index);
        tree.current()
    }

    #[test]
    fn elements_are_ordered_by_index_and_reopened() {
        let mut tree = TagTree::default();
        let root = open(&mut tree, StructureRole::Document, 0);
        let second = open(&mut tree, StructureRole::Paragraph, 1);
        tree.end();
        let first = open(&mut tree, StructureRole::Paragraph, 0);
        tree.end();
        assert_eq!(open(&mut tree, StructureRole::Paragraph, 1), second);
        let tags = tree.finish();
        assert!(tags.rank(root) < tags.rank(first) && tags.rank(first) < tags.rank(second));
        assert_eq!(tags.path(second), [root, second]);
    }

    #[test]
    fn labels_and_bodies_share_the_block_of_their_item() {
        let mut tree = TagTree::default();
        let list = open(&mut tree, StructureRole::List, 0);
        let item = open(&mut tree, StructureRole::ListItem, 0);
        let label = open(&mut tree, StructureRole::Label, 0);
        tree.end();
        open(&mut tree, StructureRole::ListBody, 1);
        let paragraph = open(&mut tree, StructureRole::Paragraph, 0);
        let strong = open(&mut tree, StructureRole::Strong, 0);
        let tags = tree.finish();
        for node in [label, paragraph, strong] {
            assert_eq!(tags.block_node(node), item);
            assert_eq!(tags.text_role(node), Some(TextRole::ListItem));
        }
        assert_eq!(tags.block_node(list), list);
        assert_eq!(tags.block_node(0), 0);
    }

    #[test]
    fn deep_nesting_is_cut_off() {
        let mut tree = TagTree::default();
        for _ in 0..100_000 {
            tree.begin(None, &Arc::from("X"), 0);
        }
        assert_eq!(tree.finish().elements.len(), MAX_DEPTH);
    }
}
