//! Inserting, deleting, and rearranging pages.

use std::collections::HashSet;
use std::sync::Arc;

use super::edit::Edit;
use super::error::SyntaxError;
use super::object::{Dict, ObjRef, Object, int};
use super::pages::{DEFAULT_MEDIA_BOX, INHERITABLE, PageIndex, TreeNode};

/// Children of one node in a tree this crate builds.
const FANOUT: usize = 64;

impl Edit {
    /// Inserts a new page before page `at`, or after the last page when `at` is the page count.
    ///
    /// The page takes nothing from its new neighbors: attributes it lacks get their defaults.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::PageOutOfRange`] if `at` is greater than the page count, and
    /// [`SyntaxError::MissingData`] if the file is partly loaded.
    pub fn insert_page(&mut self, at: usize, page: Dict) -> Result<ObjRef, SyntaxError> {
        let id = self.allocate();
        self.insert_page_as(at, id, page)?;
        Ok(id)
    }

    /// Inserts a page as the object `id`.
    pub(crate) fn insert_page_as(
        &mut self,
        at: usize,
        id: ObjRef,
        mut page: Dict,
    ) -> Result<(), SyntaxError> {
        let index = Arc::clone(self.file().page_index()?);
        let count = index.entries.len();
        if at > count {
            return Err(SyntaxError::PageOutOfRange { index: at, count });
        }
        set_required_entries(&mut page);
        // Take the place of page `at`, or the one after the last page.
        let (neighbor, offset) = match index.entries.get(at) {
            Some(neighbor) => (Some(neighbor), 0),
            None => (index.entries.last(), 1),
        };
        let place = neighbor.and_then(|neighbor| {
            let parent = neighbor.parent.as_ref()?;
            let ancestors = ancestors(parent)?;
            Some((neighbor, ancestors))
        });
        let Some((neighbor, ancestors)) = place else {
            page.remove("Parent");
            self.set(id, page);
            let mut pages = self.detached_pages(&index)?;
            pages.insert(at, id);
            return self.rebuild_page_tree(&pages);
        };

        for key in INHERITABLE {
            if page.contains_key(key) || !neighbor.inherited.contains_key(key) {
                continue;
            }
            let default = match key {
                "Rotate" => Object::Int(0),
                "Resources" => Dict::new().into(),
                _ => page.get("MediaBox").cloned().unwrap_or_default(),
            };
            page.set(key, default);
        }
        let parent = ancestors[0];
        page.set("Parent", parent);
        self.set(id, page);
        let position = neighbor.position + offset;
        self.change_kids(parent, |kids| {
            kids.insert(position.min(kids.len()), id.into());
        })?;
        for ancestor in ancestors {
            self.set_count(ancestor, count_under(&index, ancestor) + 1)?;
        }
        Ok(())
    }

    /// Inserts several pages before page `at`, each as the object named beside it.
    pub(crate) fn insert_pages_as(
        &mut self,
        at: usize,
        pages: Vec<(ObjRef, Dict)>,
    ) -> Result<(), SyntaxError> {
        /// Up to this many pages, only the nodes above them change. Beyond, building a new tree
        /// once is faster than updating the old one for every page.
        const MAX_SINGLE_INSERTS: usize = 16;
        if pages.len() <= MAX_SINGLE_INSERTS {
            for (offset, (id, page)) in pages.into_iter().enumerate() {
                self.insert_page_as(at + offset, id, page)?;
            }
            return Ok(());
        }
        let index = Arc::clone(self.file().page_index()?);
        let count = index.entries.len();
        if at > count {
            return Err(SyntaxError::PageOutOfRange { index: at, count });
        }
        let mut all = self.detached_pages(&index)?;
        all.splice(at..at, pages.iter().map(|(id, _)| *id));
        for (id, mut page) in pages {
            set_required_entries(&mut page);
            self.set(id, page);
        }
        self.rebuild_page_tree(&all)
    }

    /// Deletes page `at`. Links to the page then lead nowhere.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::PageOutOfRange`] past the last page, and
    /// [`SyntaxError::MissingData`] if the file is partly loaded.
    pub fn delete_page(&mut self, at: usize) -> Result<(), SyntaxError> {
        let index = Arc::clone(self.file().page_index()?);
        let count = index.entries.len();
        let entry = index
            .entries
            .get(at)
            .ok_or(SyntaxError::PageOutOfRange { index: at, count })?;
        let Some(ancestors) = entry.parent.as_ref().and_then(ancestors) else {
            let mut pages = self.detached_pages(&index)?;
            let removed = pages.remove(at);
            if !pages.contains(&removed) {
                self.delete(removed);
            }
            return self.rebuild_page_tree(&pages);
        };
        self.change_kids(ancestors[0], |kids| {
            if entry.position < kids.len() {
                kids.remove(entry.position);
            }
        })?;
        let mut emptied = None;
        for (level, ancestor) in ancestors.iter().enumerate() {
            if let Some(child) = emptied.take() {
                let child = Object::Reference(child);
                self.change_kids(*ancestor, |kids| kids.retain(|kid| *kid != child))?;
            }
            let left = count_under(&index, *ancestor) - 1;
            if left == 0 && level + 1 < ancestors.len() {
                emptied = Some(*ancestor);
            } else {
                self.set_count(*ancestor, left)?;
            }
        }
        if let Some(id) = entry.kid.as_reference() {
            let others = index.entries.iter().filter(|other| {
                other
                    .kid
                    .as_reference()
                    .is_some_and(|other| other.number == id.number)
            });
            if others.count() == 1 {
                self.delete(id);
            }
        }
        Ok(())
    }

    /// Keeps the pages listed in `order`, in that order, and deletes the others.
    ///
    /// A page listed more than once is copied.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::PageOutOfRange`] if an index is past the last page, and
    /// [`SyntaxError::MissingData`] if the file is partly loaded.
    pub fn rearrange_pages(&mut self, order: &[usize]) -> Result<(), SyntaxError> {
        let index = Arc::clone(self.file().page_index()?);
        let count = index.entries.len();
        if let Some(&index) = order.iter().find(|at| **at >= count) {
            return Err(SyntaxError::PageOutOfRange { index, count });
        }
        let pages = self.detached_pages(&index)?;
        let mut used = HashSet::new();
        let mut arranged = Vec::with_capacity(order.len());
        for &at in order {
            let id = pages[at];
            if used.insert(id) {
                arranged.push(id);
            } else {
                let copy = self.file().object(id);
                arranged.push(self.add(copy));
            }
        }
        for id in pages {
            if used.insert(id) {
                self.delete(id);
            }
        }
        self.rebuild_page_tree(&arranged)
    }

    /// Makes every page an object of its own that inherits nothing, and returns them in order.
    fn detached_pages(&mut self, index: &PageIndex) -> Result<Vec<ObjRef>, SyntaxError> {
        let mut pages = Vec::with_capacity(index.entries.len());
        for (at, entry) in index.entries.iter().enumerate() {
            let inherits_nothing = INHERITABLE
                .iter()
                .all(|key| !entry.inherited.contains_key(key));
            let id = match entry.kid.as_reference() {
                Some(id) if inherits_nothing => id,
                kid => {
                    // The tree is still whole here, so the page can be read from it.
                    let page = index.page(self.file(), at)?.to_standalone_dict();
                    let id = kid.unwrap_or_else(|| self.allocate());
                    self.set(id, page);
                    id
                }
            };
            pages.push(id);
        }
        Ok(pages)
    }

    /// Hangs `pages`, which must inherit nothing, in a new balanced tree.
    pub(crate) fn rebuild_page_tree(&mut self, pages: &[ObjRef]) -> Result<(), SyntaxError> {
        let old_top = self
            .file()
            .root()
            .get("Pages")
            .and_then(Object::as_reference)
            .filter(|id| !pages.contains(id));
        let top = old_top.unwrap_or_else(|| self.allocate());
        let mut level: Vec<(ObjRef, usize)> = pages.iter().map(|page| (*page, 1)).collect();
        while level.len() > FANOUT {
            let mut above = Vec::with_capacity(level.len().div_ceil(FANOUT));
            for group in level.chunks(FANOUT) {
                let node = self.allocate();
                above.push((node, self.set_node(node, group)?));
            }
            level = above;
        }
        self.set_node(top, &level)?;
        self.update_root(|root| root.set("Pages", top));
        Ok(())
    }

    /// Writes a page tree node over `kids`, and returns the number of pages under it.
    fn set_node(&mut self, id: ObjRef, kids: &[(ObjRef, usize)]) -> Result<usize, SyntaxError> {
        for (kid, _) in kids {
            self.update_dict(*kid, |dict| dict.set("Parent", id))?;
        }
        let count = kids.iter().map(|(_, count)| *count).sum();
        let kids: Vec<Object> = kids.iter().map(|(kid, _)| (*kid).into()).collect();
        let mut node = Dict::new();
        node.set("Type", Object::name("Pages"));
        node.set("Kids", kids);
        node.set("Count", int(count));
        self.set(id, node);
        Ok(count)
    }

    fn change_kids(
        &mut self,
        node: ObjRef,
        change: impl FnOnce(&mut Vec<Object>),
    ) -> Result<(), SyntaxError> {
        let object = self.file().object(node);
        let kids = object
            .as_dict()
            .map_or(Object::Null, |dict| self.file().get(dict, "Kids"));
        let mut kids = kids.as_array().unwrap_or_default().to_vec();
        change(&mut kids);
        self.update_dict(node, |dict| dict.set("Kids", kids))
    }

    fn set_count(&mut self, node: ObjRef, count: usize) -> Result<(), SyntaxError> {
        self.update_dict(node, |dict| dict.set("Count", int(count)))
    }
}

/// Adds the entries without which a dictionary is no page.
fn set_required_entries(page: &mut Dict) {
    page.set("Type", Object::name("Page"));
    if !page.contains_key("MediaBox") {
        let sides = [
            DEFAULT_MEDIA_BOX.x0,
            DEFAULT_MEDIA_BOX.y0,
            DEFAULT_MEDIA_BOX.x1,
            DEFAULT_MEDIA_BOX.y1,
        ];
        let sides: Vec<Object> = sides.iter().map(|side| Object::Int(*side as i64)).collect();
        page.set("MediaBox", sides);
    }
}

/// Lists a node and those above it, or `None` if one of them is not an object of its own.
fn ancestors(node: &Arc<TreeNode>) -> Option<Vec<ObjRef>> {
    let mut found = Vec::new();
    let mut next = Some(node);
    while let Some(node) = next {
        found.push(node.id?);
        next = node.parent.as_ref();
    }
    Some(found)
}

/// Counts the pages under `node`, which mends a wrong `/Count` on the way.
fn count_under(index: &PageIndex, node: ObjRef) -> usize {
    index
        .entries
        .iter()
        .filter(|entry| {
            let mut next = entry.parent.as_ref();
            while let Some(found) = next {
                if found.id == Some(node) {
                    return true;
                }
                next = found.parent.as_ref();
            }
            false
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::file::File;

    fn page(number: usize) -> Dict {
        let mut dict = Dict::new();
        dict.set("N", int(number));
        dict
    }

    fn numbers(file: &File) -> Vec<i64> {
        (0..file.page_count())
            .filter_map(|at| file.page(at).ok()?.dict().get("N")?.as_int())
            .collect()
    }

    fn document(count: usize) -> File {
        let mut edit = Edit::new(&File::empty());
        for number in 0..count {
            edit.insert_page(number, page(number)).expect("inserts");
        }
        edit.commit()
    }

    /// Checks every `/Count` and `/Parent` of the tree.
    fn assert_sound(file: &File) {
        let index = file.page_index().expect("reads");
        assert!(index.problems.is_empty(), "{:?}", index.problems);
        for entry in &index.entries {
            let object = file.resolve(&entry.kid);
            let parent = object
                .as_dict()
                .and_then(|d| d.get("Parent")?.as_reference());
            assert_eq!(parent, entry.parent.as_ref().and_then(|node| node.id));
            for id in entry.parent.as_ref().and_then(ancestors).expect("objects") {
                let object = file.object(id);
                let count = object.as_dict().and_then(|d| d.get("Count")?.as_int());
                assert_eq!(count, int(count_under(index, id)).as_int());
            }
        }
    }

    #[test]
    fn insert_and_delete_anywhere() {
        let mut edit = Edit::new(&document(3));
        edit.insert_page(1, page(10)).expect("inserts");
        edit.delete_page(3).expect("deletes");
        edit.delete_page(0).expect("deletes");
        assert!(edit.insert_page(9, page(0)).is_err());
        assert!(edit.delete_page(2).is_err());
        let file = edit.commit();
        assert_eq!(numbers(&file), [10, 1]);
        assert_sound(&file);
        let mut edit = Edit::new(&file);
        edit.delete_page(0).expect("deletes");
        edit.delete_page(0).expect("deletes");
        assert_eq!(edit.commit().page_count(), 0);
    }

    #[test]
    fn rearranging_a_large_document() {
        let mut order: Vec<usize> = (0..200).rev().collect();
        order.push(5);
        let mut edit = Edit::new(&document(300));
        edit.rearrange_pages(&order).expect("rearranges");
        let file = edit.commit();
        let want: Vec<i64> = (0..200).rev().chain([5]).collect();
        assert_eq!(numbers(&file), want);
        assert_sound(&file);
        // Emptied nodes disappear as pages go.
        let mut edit = Edit::new(&file);
        for _ in 0..100 {
            edit.delete_page(0).expect("deletes");
        }
        let file = edit.commit();
        assert_eq!(numbers(&file), want[100..]);
        assert_sound(&file);
    }

    #[test]
    fn new_pages_do_not_inherit_from_their_neighbors() {
        let file = document(1);
        let mut edit = Edit::new(&file);
        let top = file.root().get("Pages").and_then(Object::as_reference);
        edit.update_dict(top.expect("a tree"), |dict| dict.set("Rotate", 90))
            .expect("a node");
        edit.insert_page(1, page(1)).expect("inserts");
        let file = edit.commit();
        let rotate = |at| {
            file.page(at)
                .ok()
                .and_then(|p| p.attribute("Rotate").cloned())
        };
        assert_eq!(rotate(0), Some(Object::Int(90)));
        assert_eq!(rotate(1), Some(Object::Int(0)));
    }
}
