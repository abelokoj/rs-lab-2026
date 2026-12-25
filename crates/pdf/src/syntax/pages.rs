//! The page tree (ISO 32000-2, 7.7.3): finding pages, their inherited attributes, and rebuilding
//! a lost tree.

use std::collections::HashSet;
use std::sync::Arc;

use rayon::prelude::{IntoParallelIterator, ParallelIterator};
use rupdf_core::Rect;
use rupdf_core::page_space::PageGeometry;

use super::edit::Edit;
use super::error::SyntaxError;
use super::file::File;
use super::object::{Dict, ObjRef, Object};

/// The attributes that pages inherit from the nodes above them.
pub(crate) const INHERITABLE: [&str; 4] = ["Resources", "MediaBox", "CropBox", "Rotate"];

/// Nested page tree nodes. Real trees have fewer than ten levels.
const MAX_TREE_DEPTH: usize = 256;

/// US Letter, used when a page has no media box.
pub(crate) const DEFAULT_MEDIA_BOX: Rect = Rect {
    x0: 0.0,
    y0: 0.0,
    x1: 612.0,
    y1: 792.0,
};

/// A node of the page tree and the way up from it.
#[derive(Debug)]
pub(crate) struct TreeNode {
    pub(crate) id: Option<ObjRef>,
    pub(crate) parent: Option<Arc<Self>>,
}

/// Where one page hangs in the tree.
#[derive(Debug)]
pub(crate) struct PageEntry {
    /// The item of `/Kids`: normally a reference, in damaged files the dictionary itself.
    pub(crate) kid: Object,
    pub(crate) inherited: Arc<Dict>,
    pub(crate) parent: Option<Arc<TreeNode>>,
    /// The index in the `/Kids` of `parent`.
    pub(crate) position: usize,
}

/// Every page of a document, in order.
#[derive(Debug, Default)]
pub(crate) struct PageIndex {
    pub(crate) entries: Vec<PageEntry>,
    /// What is wrong with the tree.
    pub(crate) problems: Vec<String>,
}

/// One level of the walk through the tree.
struct Frame {
    kids: Arc<Vec<Object>>,
    next: usize,
    inherited: Arc<Dict>,
    node: Option<Arc<TreeNode>>,
}

impl PageIndex {
    // shortcut: reads every page dictionary before the first page is known; descend by /Count if
    // opening files with far more than 10,000 pages turns out slow.
    pub(crate) fn read(file: &File) -> Result<Self, SyntaxError> {
        let mut index = Self::default();
        let root = file.try_root()?;
        let Some(top) = root.get("Pages") else {
            index.problems.push("the catalog has no page tree".into());
            return Ok(index);
        };
        let mut visited = HashSet::new();
        let mut stack = vec![Frame {
            kids: Arc::new(vec![top.clone()]),
            next: 0,
            inherited: Arc::default(),
            node: None,
        }];
        while let Some(frame) = stack.last_mut() {
            let position = frame.next;
            let Some(kid) = frame.kids.get(position).cloned() else {
                stack.pop();
                continue;
            };
            frame.next += 1;
            let inherited = Arc::clone(&frame.inherited);
            let parent = frame.node.clone();
            let object = file.try_resolve(&kid)?;
            let Some(dict) = object.as_dict() else {
                index.problems.push(match kid.as_reference() {
                    Some(id) => format!("page tree item {id} is not a dictionary"),
                    None => "a page tree item is not a dictionary".into(),
                });
                continue;
            };
            let kids = match dict.get("Kids") {
                Some(kids) if !dict.is_type("Page") => file.try_resolve(kids)?,
                _ => Object::Null,
            };
            if let Object::Array(kids) = kids {
                let id = kid.as_reference();
                // Every node is visited once, so neither a cycle nor a node that is shared many
                // times over can make this walk long.
                let seen = id.is_some_and(|id| !visited.insert(id.number));
                if seen || stack.len() >= MAX_TREE_DEPTH {
                    index
                        .problems
                        .push("a page tree node is repeated or too deep".into());
                    continue;
                }
                stack.push(Frame {
                    kids,
                    next: 0,
                    inherited: inherit(inherited, dict),
                    node: Some(Arc::new(TreeNode { id, parent })),
                });
            } else if dict.is_type("Pages") {
                index
                    .problems
                    .push("a page tree node has no children".into());
            } else {
                index.entries.push(PageEntry {
                    kid,
                    inherited,
                    parent,
                    position,
                });
            }
        }
        Ok(index)
    }

    pub(crate) fn page(&self, file: &File, at: usize) -> Result<Page, SyntaxError> {
        let entry = self.entries.get(at).ok_or(SyntaxError::PageOutOfRange {
            index: at,
            count: self.entries.len(),
        })?;
        let object = file.try_resolve(&entry.kid)?;
        Ok(Page {
            id: entry.kid.as_reference(),
            dict: object.as_dict().cloned().unwrap_or_default(),
            inherited: Arc::clone(&entry.inherited),
        })
    }
}

/// Adds the inheritable attributes of `node` to those from above.
fn inherit(above: Arc<Dict>, node: &Dict) -> Arc<Dict> {
    let mut own = INHERITABLE
        .iter()
        .filter_map(|key| Some((*key, node.get(key)?)))
        .filter(|(_, value)| !value.is_null())
        .peekable();
    if own.peek().is_none() {
        return above;
    }
    let mut merged = Arc::unwrap_or_clone(above);
    for (key, value) in own {
        merged.set(key, value.clone());
    }
    Arc::new(merged)
}

/// A page: its dictionary, and the attributes it inherits.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    id: Option<ObjRef>,
    dict: Dict,
    inherited: Arc<Dict>,
}

impl Page {
    /// Returns the page object, or `None` if the file stores the page inside the tree itself.
    #[must_use]
    pub const fn id(&self) -> Option<ObjRef> {
        self.id
    }

    /// Returns the page dictionary, without inherited attributes.
    #[must_use]
    pub const fn dict(&self) -> &Dict {
        &self.dict
    }

    /// Returns an attribute of the page, inherited if need be. References are not followed.
    #[must_use]
    pub fn attribute(&self, key: &str) -> Option<&Object> {
        self.dict
            .get(key)
            .filter(|value| !value.is_null())
            .or_else(|| self.inherited.get(key))
    }

    /// Returns the page dictionary with its inherited attributes written into it.
    #[must_use]
    pub fn to_standalone_dict(&self) -> Dict {
        let mut dict = self.dict.clone();
        for key in INHERITABLE {
            if let Some(value) = self.attribute(key).cloned() {
                dict.set(key, value);
            }
        }
        dict
    }

    /// Returns the media box, or US Letter if the page has none that is usable.
    #[must_use]
    pub fn media_box(&self, file: &File) -> Rect {
        self.rect(file, "MediaBox").unwrap_or(DEFAULT_MEDIA_BOX)
    }

    /// Returns the crop box, limited to the media box, which also stands in for a missing one.
    #[must_use]
    pub fn crop_box(&self, file: &File) -> Rect {
        self.geometry(file).crop_box()
    }

    /// Returns the size and orientation of the page, with damaged values repaired.
    #[must_use]
    pub fn geometry(&self, file: &File) -> PageGeometry {
        let media = self.media_box(file);
        let crop = self.rect(file, "CropBox").unwrap_or(media);
        let number = |key| {
            self.attribute(key)
                .and_then(|value| file.resolve(value).as_f64())
        };
        // Float casts saturate, and `PageGeometry` repairs what is out of range.
        let rotate = number("Rotate").unwrap_or(0.0) as i32;
        let user_unit = number("UserUnit").unwrap_or(1.0) as f32;
        PageGeometry::new(media, crop, rotate, user_unit)
    }

    fn rect(&self, file: &File, key: &str) -> Option<Rect> {
        read_rect(file, self.attribute(key)?)
    }
}

/// Reads a rectangle with an area. Its corners may come in any order.
pub(crate) fn read_rect(file: &File, object: &Object) -> Option<Rect> {
    let object = file.resolve(object);
    let corner = |at: usize| {
        let value = file.resolve(object.as_array()?.get(at)?).as_f64()? as f32;
        value.is_finite().then_some(value)
    };
    let rect = Rect::new(corner(0)?, corner(1)?, corner(2)?, corner(3)?);
    (!rect.is_empty()).then_some(rect)
}

impl File {
    /// Returns the number of pages that can be reached.
    #[must_use]
    pub fn page_count(&self) -> usize {
        match self.page_index() {
            Ok(index) => index.entries.len(),
            // Part of the tree has not arrived, but a linearized file states the count up front.
            Err(_) => self.linearization().map_or(0, |found| found.page_count),
        }
    }

    /// Returns page `index`, counted from 0.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::PageOutOfRange`] past the last page, and
    /// [`SyntaxError::MissingData`] if the file is partly loaded and the page has not arrived.
    /// The first page of a linearized file needs only the front of the file.
    pub fn page(&self, index: usize) -> Result<Page, SyntaxError> {
        match self.page_index() {
            Ok(pages) => pages.page(self, index),
            Err(error) => {
                let first = self
                    .linearization()
                    .filter(|found| found.first_page == index)
                    .ok_or(error)?;
                let id = ObjRef::new(first.first_page_object, 0);
                let object = self.try_object(id)?;
                let dict = object
                    .as_dict()
                    .ok_or(SyntaxError::WrongObject("the first page is not a page"))?
                    .clone();
                let inherited = Arc::new(attributes_from_parents(self, &dict)?);
                Ok(Page {
                    id: Some(id),
                    dict,
                    inherited,
                })
            }
        }
    }
}

/// Collects inheritable attributes by following `/Parent` up from a page.
fn attributes_from_parents(file: &File, page: &Dict) -> Result<Dict, SyntaxError> {
    /// More levels than any real tree has; the limit also ends cycles.
    const MAX_LEVELS: usize = 64;
    let mut found = Dict::new();
    let mut parent = page.get("Parent").cloned();
    for _ in 0..MAX_LEVELS {
        let missing = INHERITABLE
            .iter()
            .any(|key| !page.contains_key(key) && !found.contains_key(key));
        let Some(next) = parent.filter(|_| missing) else {
            break;
        };
        let object = file.try_resolve(&next)?;
        let Some(dict) = object.as_dict() else {
            break;
        };
        for key in INHERITABLE {
            if let Some(value) = dict.get(key)
                && !found.contains_key(key)
            {
                found.set(key, value.clone());
            }
        }
        parent = dict.get("Parent").cloned();
    }
    Ok(found)
}

/// Finds the catalog and pages of a file whose trailer or page tree is lost.
pub(crate) fn restore_structure(file: File) -> Result<File, SyntaxError> {
    /// Catalogs to try. Each one costs a walk through its page tree.
    const MAX_CATALOGS: usize = 16;

    if file.page_count() > 0 {
        return Ok(file);
    }
    let types: Vec<(ObjRef, &'static str)> = file
        .object_ids()
        .into_par_iter()
        .filter_map(|id| {
            let object = file.object(id);
            let dict = object.as_dict()?;
            let kind = ["Catalog", "Page"]
                .into_iter()
                .find(|kind| dict.is_type(kind))?;
            Some((id, kind))
        })
        .collect();
    let in_file_order = |wanted: &str| {
        let mut ids: Vec<ObjRef> = types
            .iter()
            .filter(|(_, kind)| *kind == wanted)
            .map(|(id, _)| *id)
            .collect();
        ids.sort_by_key(|id| file.file_position(id.number));
        ids
    };
    let catalogs = in_file_order("Catalog");
    for catalog in catalogs.iter().rev().take(MAX_CATALOGS) {
        let mut edit = Edit::new(&file);
        edit.set_trailer_entry("Root", Some((*catalog).into()));
        let candidate = edit.commit();
        if candidate.page_count() > 0 {
            return Ok(candidate);
        }
    }

    let pages = in_file_order("Page");
    let has_root = !file.root().is_empty();
    if pages.is_empty() {
        return if has_root {
            Ok(file)
        } else {
            Err(SyntaxError::Damaged("it has no catalog and no pages"))
        };
    }
    file.diagnostics()
        .warn("the page tree was rebuilt from the pages found");
    let mut edit = Edit::new(&file);
    if !has_root {
        match catalogs.last() {
            Some(catalog) => edit.set_trailer_entry("Root", Some((*catalog).into())),
            None => {
                let mut catalog = Dict::new();
                catalog.set("Type", Object::name("Catalog"));
                let id = edit.add(catalog);
                edit.set_trailer_entry("Root", Some(id.into()));
            }
        }
    }
    for page in &pages {
        let object = file.object(*page);
        let inherited = match object.as_dict() {
            Some(dict) => attributes_from_parents(&file, dict)?,
            None => continue,
        };
        edit.update_dict(*page, |dict| {
            for (key, value) in inherited {
                if dict.get_bytes(key.as_bytes()).is_none() {
                    dict.insert(key, value);
                }
            }
        })?;
    }
    edit.rebuild_page_tree(&pages)?;
    Ok(edit.commit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::file::OpenOptions;

    fn open(data: &str) -> File {
        // No table, so that the tests need no offsets.
        File::open(Arc::from(data.as_bytes()), &OpenOptions::default()).expect("opens")
    }

    #[test]
    fn attributes_come_from_the_nearest_node() {
        let file = open(
            "%PDF-1.4 1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj \
             2 0 obj<</Kids[3 0 R 5 0 R]/Rotate 90/MediaBox[0 0 100 200]>>endobj \
             3 0 obj<</Kids[4 0 R]/Rotate 180>>endobj \
             4 0 obj<</Type/Page/CropBox[90 190 10 10]/Rotate null>>endobj \
             5 0 obj<</Type/Page/Rotate 0/UserUnit 2>>endobj trailer<</Root 1 0 R>>",
        );
        assert_eq!(file.page_count(), 2);
        let first = file.page(0).expect("page 1");
        assert_eq!(first.attribute("Rotate"), Some(&Object::Int(180)));
        assert_eq!(first.geometry(&file).size(), (80.0, 180.0));
        assert_eq!(first.crop_box(&file), Rect::new(10.0, 10.0, 90.0, 190.0));
        let second = file.page(1).expect("page 2");
        assert_eq!(second.geometry(&file).size(), (200.0, 400.0));
        assert!(second.to_standalone_dict().contains_key("MediaBox"));
        let past = Err(SyntaxError::PageOutOfRange { index: 2, count: 2 });
        assert_eq!(file.page(2), past);
    }

    #[test]
    fn cycles_shared_nodes_and_wrong_counts() {
        let file = open(
            "%PDF-1.4 1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj \
             2 0 obj<</Type/Pages/Count -7/Kids[2 0 R 3 0 R 3 0 R 9 0 R 4 0 R 4 0 R]>>endobj \
             3 0 obj<</Type/Pages/Kids[2 0 R 4 0 R]>>endobj \
             4 0 obj<</Type/Page>>endobj trailer<</Root 1 0 R>>",
        );
        // Page 4 is listed three times by nodes that are each read once.
        assert_eq!(file.page_count(), 3);
        assert!(!file.page_index().expect("reads").problems.is_empty());
    }

    #[test]
    fn pages_survive_without_catalog_or_tree() {
        let file = open(
            "%PDF-1.4 8 0 obj<</Type/Page/Parent 7 0 R/N 1>>endobj \
             7 0 obj<</Type/Pages/MediaBox[0 0 5 5]>>endobj 3 0 obj<</Type/Page/N 2>>endobj",
        );
        assert_eq!(file.page_count(), 2);
        let first = file.page(0).expect("page 1");
        assert_eq!(first.dict().get("N"), Some(&Object::Int(1)));
        assert_eq!(first.media_box(&file), Rect::new(0.0, 0.0, 5.0, 5.0));
        assert_eq!(
            file.page(1).expect("page 2").media_box(&file),
            DEFAULT_MEDIA_BOX
        );
    }
}
