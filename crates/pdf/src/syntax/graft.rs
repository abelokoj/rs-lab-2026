//! Copying objects and pages from one file into another.

use std::collections::HashMap;
use std::sync::Arc;

use super::edit::Edit;
use super::error::SyntaxError;
use super::file::File;
use super::object::{Dict, ObjRef, Object, Stream};
use super::serialize::MAX_WRITE_DEPTH;

/// Copies objects from one file into an [`Edit`] of another.
///
/// The graft remembers what it copied, so objects that several pages share are copied once. Use
/// one graft for each source file and target document.
///
/// Page tree nodes are never copied. A link to a page that has not been copied leads nowhere until
/// that page is copied too.
#[derive(Debug, Clone)]
pub struct Graft {
    source: File,
    map: HashMap<u32, ObjRef>,
}

impl Graft {
    /// Starts copying from `source`.
    #[must_use]
    pub fn new(source: &File) -> Self {
        Self {
            source: source.clone(),
            map: HashMap::new(),
        }
    }

    /// Returns the file that objects come from.
    #[must_use]
    pub const fn source(&self) -> &File {
        &self.source
    }

    /// Copies `object` and everything it refers to, and returns it with its new references.
    pub fn object(&mut self, edit: &mut Edit, object: &Object) -> Object {
        let mut waiting = Vec::new();
        let copied = self.translate(edit, object, &mut waiting, 0);
        self.finish(edit, waiting);
        copied
    }

    /// Copies pages into the target, before its page `at`, in the order given.
    ///
    /// Links between the copied pages keep working. Form fields come along with their widgets,
    /// but not the fields' parents, and the pages leave their logical structure behind.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::PageOutOfRange`] if a page or `at` does not exist, and
    /// [`SyntaxError::MissingData`] if a file is partly loaded.
    pub fn pages(
        &mut self,
        edit: &mut Edit,
        pages: &[usize],
        at: usize,
    ) -> Result<Vec<ObjRef>, SyntaxError> {
        let count = edit.file().page_index()?.entries.len();
        if at > count {
            return Err(SyntaxError::PageOutOfRange { index: at, count });
        }
        let found: Vec<_> = pages
            .iter()
            .map(|page| self.source.page(*page))
            .collect::<Result<_, _>>()?;
        // Give every page its new number first, so that links between them find it.
        let mut ids = Vec::with_capacity(found.len());
        for page in &found {
            let reserved = page
                .id()
                .map(|id| *self.map.entry(id.number).or_insert_with(|| edit.allocate()));
            let id = reserved
                .filter(|id| !ids.contains(id) && edit.file().object(*id).is_null())
                .unwrap_or_else(|| edit.allocate());
            ids.push(id);
        }
        let mut copies = Vec::with_capacity(found.len());
        for (page, id) in found.iter().zip(&ids) {
            let mut dict = page.to_standalone_dict();
            for key in ["Parent", "StructParents", "Tabs", "B"] {
                dict.remove(key);
            }
            let mut waiting = Vec::new();
            let dict = self.translate_dict(edit, &dict, &mut waiting, 0);
            self.finish(edit, waiting);
            copies.push((*id, dict));
        }
        edit.insert_pages_as(at, copies)?;
        Ok(ids)
    }

    /// Copies the objects in `waiting`, and those they refer to, until none are left.
    fn finish(&mut self, edit: &mut Edit, mut waiting: Vec<(ObjRef, Object)>) {
        while let Some((id, object)) = waiting.pop() {
            let copied = self.translate(edit, &object, &mut waiting, 0);
            edit.set(id, copied);
        }
    }

    /// Replaces the references in `object`. Objects seen for the first time join `waiting`.
    fn translate(
        &mut self,
        edit: &mut Edit,
        object: &Object,
        waiting: &mut Vec<(ObjRef, Object)>,
        depth: usize,
    ) -> Object {
        if depth > MAX_WRITE_DEPTH {
            return Object::Null;
        }
        match object {
            Object::Reference(id) => self.translate_reference(edit, *id, waiting),
            Object::Array(items) => {
                let items: Vec<Object> = items
                    .iter()
                    .map(|item| self.translate(edit, item, waiting, depth + 1))
                    .collect();
                items.into()
            }
            Object::Dict(dict) => self.translate_dict(edit, dict, waiting, depth + 1).into(),
            Object::Stream(stream) => {
                let mut dict = self.translate_dict(edit, &stream.dict, waiting, depth + 1);
                // The writer states the length itself.
                dict.remove("Length");
                Object::Stream(Arc::new(Stream {
                    dict,
                    data: stream.data.clone(),
                }))
            }
            other => other.clone(),
        }
    }

    fn translate_dict(
        &mut self,
        edit: &mut Edit,
        dict: &Dict,
        waiting: &mut Vec<(ObjRef, Object)>,
        depth: usize,
    ) -> Dict {
        // A widget's parent leads to the whole form, and through it to every other page.
        let is_annotation = dict.contains_key("Subtype") && dict.contains_key("Rect");
        dict.iter()
            .filter(|(key, _)| !(is_annotation && (**key == *"Parent" || **key == *"StructParent")))
            .map(|(key, value)| (key.clone(), self.translate(edit, value, waiting, depth)))
            .collect()
    }

    fn translate_reference(
        &mut self,
        edit: &mut Edit,
        id: ObjRef,
        waiting: &mut Vec<(ObjRef, Object)>,
    ) -> Object {
        if let Some(known) = self.map.get(&id.number) {
            return Object::Reference(*known);
        }
        let object = self.source.object(id);
        let dict = object.as_dict();
        if object.is_null() || dict.is_some_and(|dict| dict.is_type("Pages")) {
            return Object::Null;
        }
        let copy = edit.allocate();
        self.map.insert(id.number, copy);
        // A page only gets its number: it is filled in if the caller copies that page later.
        if !dict.is_some_and(|dict| dict.is_type("Page")) {
            waiting.push((copy, object));
        }
        Object::Reference(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::object::Name;

    /// Two pages that share a font; page 1 links to page 2, and the font to itself.
    fn source() -> File {
        let mut edit = Edit::new(&File::empty());
        let font = edit.allocate();
        let mut dict = Dict::new();
        dict.set("Self", font);
        edit.set(font, dict);
        let mut page = Dict::new();
        page.set("Font", font);
        let first = edit.insert_page(0, page.clone()).expect("inserts");
        let second = edit.insert_page(1, page).expect("inserts");
        edit.update_dict(first, |dict| dict.set("Next", second))
            .expect("a page");
        edit.commit()
    }

    fn reference(file: &File, page: usize, key: &str) -> Option<ObjRef> {
        file.page(page).ok()?.dict().get(key)?.as_reference()
    }

    #[test]
    fn shared_objects_are_copied_once() {
        let source = source();
        let mut edit = Edit::new(&File::empty());
        let mut graft = Graft::new(&source);
        graft.pages(&mut edit, &[0], 0).expect("copies");
        let half = edit.file().clone();
        // The link waits for its page.
        let next = reference(&half, 0, "Next").expect("a link");
        assert!(half.object(next).is_null());
        graft.pages(&mut edit, &[1], 1).expect("copies");
        let file = edit.commit();
        assert_eq!(file.page_count(), 2);
        assert_eq!(file.page(1).expect("page 2").id(), Some(next));
        assert_eq!(reference(&file, 0, "Font"), reference(&file, 1, "Font"));
        let font = reference(&file, 0, "Font").expect("a font");
        let object = file.object(font);
        assert_eq!(
            object.as_dict().and_then(|d| d.get("Self")),
            Some(&font.into())
        );
    }

    #[test]
    fn a_page_copied_twice_becomes_two_pages() {
        let source = source();
        let mut edit = Edit::new(&File::empty());
        let mut graft = Graft::new(&source);
        let ids = graft.pages(&mut edit, &[0, 1, 0], 0).expect("copies");
        assert_eq!(ids.len(), 3);
        assert_ne!(ids[0], ids[2]);
        let many = graft.pages(&mut edit, &[1; 40], 1).expect("copies");
        let all: Vec<_> = (0..43)
            .map(|at| edit.file().page(at).ok().and_then(|page| page.id()))
            .collect();
        assert_eq!(all[0], Some(ids[0]));
        assert_eq!(all[1..41], many.into_iter().map(Some).collect::<Vec<_>>());
        assert_eq!(all[41..], [Some(ids[1]), Some(ids[2])]);
        assert!(graft.pages(&mut edit, &[7], 0).is_err());
        assert!(graft.pages(&mut edit, &[0], 99).is_err());
        assert_eq!(edit.commit().page_count(), 43);
    }

    #[test]
    fn direct_objects_copy_with_their_references() {
        let source = source();
        let font = reference(&source, 0, "Font").expect("a font");
        let mut edit = Edit::new(&File::empty());
        let object = Object::from(vec![Object::Name(Name::new("X")), font.into()]);
        let copied = Graft::new(&source).object(&mut edit, &object);
        let id = copied.as_array().and_then(|items| items[1].as_reference());
        assert!(
            edit.file()
                .object(id.expect("a reference"))
                .as_dict()
                .is_some()
        );
    }
}
