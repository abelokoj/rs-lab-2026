//! Marked content (ISO 32000-2, 14.6 to 14.9): layers, structure, languages, and descriptions.

use std::collections::HashMap;
use std::sync::Arc;

use rupdf_display::{Event, MetatextKind, StructureRole};

use super::interpret::Interpreter;
use super::operation::Properties;
use super::read::{self, lookup};
use crate::syntax::{Dict, File, Name, ObjRef, Object, find_in_number_tree};

/// Levels of the structure tree above one piece of content.
const MAX_LEVELS: usize = 64;

/// Steps from a custom structure type to a standard one.
const MAX_ROLES: usize = 16;

/// Marked content open at the same time.
const MAX_MARKS: usize = 1024;

/// A structure element that content belongs to.
#[derive(Debug)]
struct Element {
    role: Option<StructureRole>,
    name: Arc<str>,
    index: u32,
    /// Descriptions that hold for the whole element.
    texts: Vec<(MetatextKind, Arc<str>)>,
    language: Option<Arc<str>>,
}

/// The elements from the root of the structure tree to one element.
type ElementPath = Arc<[Arc<Element>]>;

/// Open marked content.
#[derive(Debug, Clone, Default)]
struct Mark {
    path: ElementPath,
    language: Option<Arc<str>>,
    is_hidden: bool,
    has_layer: bool,
    /// Descriptions that end with the marked content.
    texts: usize,
}

/// The marked content of a page.
pub(super) struct Tags {
    marks: Vec<Mark>,
    /// Marked content past the limit, which has no effect.
    pub(super) ignored: usize,
    /// Structure elements that were begun and not ended.
    open: ElementPath,
    /// Above 0 while patterns, masks, and glyphs are drawn, which belong to no structure.
    pub(super) muted: usize,
    /// Language of the document.
    language: Option<Arc<str>>,
    root: Object,
    /// Entries of the parent tree.
    parents: HashMap<i64, Object>,
    paths: HashMap<u32, ElementPath>,
    /// Position of each child, by the object number of the parent.
    positions: HashMap<u32, HashMap<u32, u32>>,
}

fn shared(text: &str) -> Arc<str> {
    Arc::from(text)
}

impl Tags {
    pub(super) fn new(file: &File) -> Self {
        let catalog = file.root();
        Self {
            marks: Vec::new(),
            ignored: 0,
            open: ElementPath::default(),
            muted: 0,
            language: read::text(file, &catalog, "Lang")
                .filter(|language| !language.is_empty())
                .map(Arc::from),
            root: file.get(&catalog, "StructTreeRoot"),
            parents: HashMap::new(),
            paths: HashMap::new(),
            positions: HashMap::new(),
        }
    }

    pub(super) const fn depth(&self) -> usize {
        self.marks.len()
    }

    /// Returns the language of the content being drawn.
    pub(super) fn language(&self) -> Option<Arc<str>> {
        let own = self.marks.last().and_then(|mark| mark.language.clone());
        own.or_else(|| self.language.clone())
    }

    /// Returns new marked content that is like the one around it.
    fn inner(&self) -> Mark {
        self.marks
            .last()
            .map(|outer| Mark {
                path: Arc::clone(&outer.path),
                language: outer.language.clone(),
                ..Mark::default()
            })
            .unwrap_or_default()
    }

    /// Returns an entry of the parent tree, which leads from content to its elements.
    fn parent_entry(&mut self, file: &File, key: i64) -> Object {
        if let Some(known) = self.parents.get(&key) {
            return known.clone();
        }
        let entry = self
            .root
            .as_dict()
            .and_then(|root| root.get("ParentTree"))
            .and_then(|tree| find_in_number_tree(file, tree, key))
            .unwrap_or_default();
        self.parents.insert(key, entry.clone());
        entry
    }

    /// Returns the path to the element of marked content `mcid` in the stream with `key`.
    fn content_path(&mut self, file: &File, key: i64, mcid: i64) -> Option<ElementPath> {
        let entry = self.parent_entry(file, key);
        let elements = file.resolve(&entry);
        let element = elements.as_array()?.get(usize::try_from(mcid).ok()?)?;
        self.path(file, element)
    }

    /// Returns the path to the element of a whole annotation or external object.
    fn object_path(&mut self, file: &File, key: i64) -> Option<ElementPath> {
        let entry = self.parent_entry(file, key);
        self.path(file, &entry)
    }

    fn path(&mut self, file: &File, element: &Object) -> Option<ElementPath> {
        // Climb until a known element or the root.
        let mut chain = Vec::new();
        let mut path = ElementPath::default();
        let mut current = element.as_reference();
        while let Some(id) = current {
            if let Some(known) = self.paths.get(&id.number) {
                path = Arc::clone(known);
                break;
            }
            let object = file.object(id);
            let Some(dict) = object.as_dict().filter(|dict| dict.contains_key("S")) else {
                break;
            };
            if chain.len() == MAX_LEVELS {
                break;
            }
            let parent = dict.get("P").and_then(Object::as_reference);
            chain.push((id, parent, object.clone()));
            current = parent;
        }
        for (id, parent, object) in chain.into_iter().rev() {
            let dict = object.as_dict()?;
            let index = parent.map_or(0, |parent| self.position(file, parent.number, id.number));
            let element = self.read_element(file, dict, index);
            path = path
                .iter()
                .cloned()
                .chain(std::iter::once(Arc::new(element)))
                .collect();
            self.paths.insert(id.number, Arc::clone(&path));
        }
        (!path.is_empty()).then_some(path)
    }

    /// Returns the position of an element among its siblings.
    fn position(&mut self, file: &File, parent: u32, child: u32) -> u32 {
        let positions = self.positions.entry(parent).or_insert_with(|| {
            let object = file.object(ObjRef::new(parent, 0));
            let Some(dict) = object.as_dict() else {
                return HashMap::new();
            };
            let Object::Array(kids) = file.get(dict, "K") else {
                return HashMap::new();
            };
            let kids = kids.iter().zip(0..);
            kids.filter_map(|(kid, at)| Some((kid.as_reference()?.number, at)))
                .collect()
        });
        positions.get(&child).copied().unwrap_or(0)
    }

    fn read_element(&self, file: &File, dict: &Dict, index: u32) -> Element {
        let name = read::name(file, dict, "S").unwrap_or_else(|| Name::new(""));
        Element {
            role: self.role(file, dict, &name),
            name: shared(&name.to_text()),
            index,
            texts: descriptions(file, dict),
            language: read::text(file, dict, "Lang").map(Arc::from),
        }
    }

    /// Finds the standard role of a structure type through the role maps.
    fn role(&self, file: &File, element: &Dict, name: &Name) -> Option<StructureRole> {
        let root = self.root.as_dict()?;
        let general = file.get(root, "RoleMap");
        let mut space = file.get(element, "NS");
        let mut name = name.clone();
        for _ in 0..MAX_ROLES {
            if let Some(role) = StructureRole::from_name(&name.to_text()) {
                return Some(role);
            }
            let own = space.as_dict().map(|space| file.get(space, "RoleMapNS"));
            let own = own.as_ref().and_then(Object::as_dict);
            let mapped = own
                .and_then(|map| map.get_bytes(name.as_bytes()))
                .or_else(|| general.as_dict()?.get_bytes(name.as_bytes()));
            match file.resolve(mapped?) {
                Object::Name(next) => name = next,
                // A name with the namespace it belongs to.
                Object::Array(pair) => {
                    name = file.resolve(pair.first()?).as_name()?.clone();
                    space = pair
                        .get(1)
                        .map_or(Object::Null, |space| file.resolve(space));
                }
                _ => return None,
            }
        }
        None
    }
}

/// Reads the texts that a property list or structure element offers instead of its content.
fn descriptions(file: &File, dict: &Dict) -> Vec<(MetatextKind, Arc<str>)> {
    [
        ("ActualText", MetatextKind::ActualText),
        ("Alt", MetatextKind::Alternate),
        ("E", MetatextKind::Expansion),
        ("T", MetatextKind::Title),
    ]
    .into_iter()
    .filter_map(|(key, kind)| Some((kind, Arc::from(read::text(file, dict, key)?))))
    .collect()
}

impl Interpreter<'_> {
    /// `BMC` and `BDC`
    pub(super) fn begin_marked(&mut self, tag: &Name, properties: Option<&Properties>) {
        if self.tags.depth() >= MAX_MARKS {
            self.tags.ignored += 1;
            return;
        }
        let file = self.file();
        let properties = match properties {
            None => Object::Null,
            Some(Properties::Inline(dict)) => Object::Dict(Arc::clone(dict)),
            Some(Properties::Named(name)) => {
                lookup(file, &self.frame.resources, "Properties", name).unwrap_or_default()
            }
        };
        let mut mark = self.tags.inner();
        if *tag == "OC" {
            self.enter_layer(&mut mark, &properties);
        } else if self.tags.muted == 0 {
            let properties = file.resolve(&properties);
            let empty = Dict::new();
            let properties = properties.as_dict().unwrap_or(&empty);
            if *tag == "Artifact" {
                mark.path = Arc::new([Arc::new(Element {
                    role: Some(StructureRole::Artifact),
                    name: shared("Artifact"),
                    index: 0,
                    texts: Vec::new(),
                    language: None,
                })]);
            } else if let (Some(key), Some(mcid)) = (
                self.frame.struct_parents,
                file.get(properties, "MCID").as_int(),
            ) && let Some(path) = self.tags.content_path(file, key, mcid)
            {
                enter_path(&mut mark, path);
            }
            if let Some(language) = read::text(file, properties, "Lang") {
                mark.language = Some(Arc::from(language));
            }
            let texts = descriptions(file, properties);
            if !texts.is_empty() && self.hidden == 0 {
                mark.texts = texts.len();
                self.sync_path(&mark.path);
                for (kind, text) in texts {
                    self.emit(Event::BeginMetatext { kind, text });
                }
            }
        }
        self.tags.marks.push(mark);
    }

    /// Marks an external object or annotation as a whole, as its dictionary says.
    pub(super) fn begin_object(&mut self, dict: &Dict) {
        let file = self.file();
        if let Some(membership) = dict.get("OC") {
            let mut mark = self.tags.inner();
            self.enter_layer(&mut mark, membership);
            self.tags.marks.push(mark);
        }
        if self.tags.muted == 0
            && let Some(key) = file.get(dict, "StructParent").as_int()
            && let Some(path) = self.tags.object_path(file, key)
        {
            let mut mark = self.tags.inner();
            enter_path(&mut mark, path);
            self.tags.marks.push(mark);
        }
    }

    fn enter_layer(&mut self, mark: &mut Mark, membership: &Object) {
        if !self.layers.is_visible(self.file(), membership) {
            mark.is_hidden = true;
            self.hidden += 1;
        } else if self.tags.muted == 0
            && self.hidden == 0
            && let Some(name) = self.layers.name(self.file(), membership)
        {
            mark.has_layer = true;
            self.emit(Event::BeginLayer(name));
        }
    }

    /// Ends marked content until only `depth` levels are open.
    pub(super) fn end_marks(&mut self, depth: usize) {
        while self.tags.depth() > depth {
            let Some(mark) = self.tags.marks.pop() else {
                return;
            };
            if mark.texts > 0 {
                // Elements begun inside the description end before it does.
                self.sync_path(&mark.path);
            }
            for _ in 0..mark.texts {
                self.emit(Event::EndMetatext);
            }
            if mark.has_layer {
                self.emit(Event::EndLayer);
            }
            if mark.is_hidden {
                self.hidden = self.hidden.saturating_sub(1);
            }
        }
    }

    /// Begins and ends structure elements so that what is painted next lands in its own.
    pub(super) fn sync_tags(&mut self) {
        if self.tags.muted > 0 {
            return;
        }
        let path = match self.tags.marks.last() {
            Some(mark) => Arc::clone(&mark.path),
            None => ElementPath::default(),
        };
        self.sync_path(&path);
    }

    fn sync_path(&mut self, wanted: &ElementPath) {
        if Arc::ptr_eq(wanted, &self.tags.open) {
            return;
        }
        let open = std::mem::replace(&mut self.tags.open, Arc::clone(wanted));
        let common = open
            .iter()
            .zip(wanted.iter())
            .take_while(|(open, wanted)| Arc::ptr_eq(open, wanted))
            .count();
        for element in open.iter().skip(common).rev() {
            for _ in &element.texts {
                self.emit(Event::EndMetatext);
            }
            self.emit(Event::EndStructure);
        }
        for element in wanted.iter().skip(common) {
            self.emit(Event::BeginStructure {
                role: element.role,
                name: Arc::clone(&element.name),
                index: element.index,
            });
            for (kind, text) in &element.texts {
                self.emit(Event::BeginMetatext {
                    kind: *kind,
                    text: Arc::clone(text),
                });
            }
        }
    }
}

/// Moves marked content into a structure element, whose language applies as well.
fn enter_path(mark: &mut Mark, path: ElementPath) {
    let language = path
        .iter()
        .rev()
        .find_map(|element| element.language.clone());
    if language.is_some() {
        mark.language = language;
    }
    mark.path = path;
}
