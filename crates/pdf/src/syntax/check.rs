//! Finding and mending structural damage.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use rupdf_codec::{CodecError, encode_flate};

use super::edit::Edit;
use super::error::SyntaxError;
use super::file::{File, check_cancel};
use super::filters::{StreamFilter, with_filters};
use super::object::{Dict, ObjRef, Object, Stream, int};
use super::pages::{DEFAULT_MEDIA_BOX, PageIndex, read_rect};
use super::string::PdfString;
use super::trees::{
    is_sorted_name_tree, is_sorted_number_tree, read_name_tree, read_number_tree, write_name_tree,
    write_number_tree,
};

/// The compression level for streams rebuilt from what could be read of them.
const FLATE_LEVEL: u8 = 6;

/// Something wrong with a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The object it concerns, if it is one.
    pub object: Option<ObjRef>,
    /// What is wrong.
    pub message: String,
    /// Whether the file in the report no longer has it.
    pub is_fixed: bool,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(id) = self.object {
            write!(f, "object {} {}: ", id.number, id.generation)?;
        }
        f.write_str(&self.message)
    }
}

/// What [`check`] found.
#[derive(Debug, Clone)]
pub struct CheckReport {
    /// Every problem, by the order of the checks.
    pub problems: Vec<Problem>,
    /// The file with the problems mended where possible. Write it to keep the repairs.
    pub file: File,
}

/// Reads the whole file and mends what is wrong with its structure.
///
/// This covers the cross-reference table, the catalog, the page tree, page boxes, streams, name
/// and number trees, and the outline. It does not look into fonts, images, or page contents.
///
/// # Errors
///
/// Returns [`SyntaxError::MissingData`] if the file is partly loaded, and
/// [`SyntaxError::Cancelled`] if the work was cancelled.
pub fn check(file: &File) -> Result<CheckReport, SyntaxError> {
    let mut checker = Checker {
        edit: Edit::new(file),
        problems: Vec::new(),
    };
    checker.objects()?;
    checker.catalog();
    checker.page_tree()?;
    checker.pages()?;
    checker.trees();
    checker.outline();
    if file.was_repaired() {
        checker.fixed(None, "the cross-reference table was wrong");
    }
    Ok(CheckReport {
        problems: checker.problems,
        file: checker.edit.commit(),
    })
}

struct Checker {
    edit: Edit,
    problems: Vec<Problem>,
}

/// What reading one object showed.
enum Finding {
    Unreadable,
    /// The stream is damaged. Holds a replacement if part of it could be read.
    Stream(CodecError, Option<Object>),
}

impl Checker {
    fn fixed(&mut self, object: Option<ObjRef>, message: impl Into<String>) {
        self.report(object, message.into(), true);
    }

    fn report(&mut self, object: Option<ObjRef>, message: String, is_fixed: bool) {
        self.problems.push(Problem {
            object,
            message,
            is_fixed,
        });
    }

    /// Reads every object and decodes every stream.
    fn objects(&mut self) -> Result<(), SyntaxError> {
        let file = self.edit.file().clone();
        let findings: Vec<(ObjRef, Finding)> = file
            .object_ids()
            .par_iter()
            .map(|id| {
                check_cancel(file.cancel_token())?;
                let finding = match file.try_object(*id)? {
                    Object::Null => Some(Finding::Unreadable),
                    Object::Stream(stream) => check_stream(&file, &stream),
                    _ => None,
                };
                Ok(finding.map(|finding| (*id, finding)))
            })
            .filter_map(Result::transpose)
            .collect::<Result<_, SyntaxError>>()?;
        for (id, finding) in findings {
            match finding {
                Finding::Unreadable => {
                    // References to it read as null either way.
                    self.edit.delete(id);
                    self.fixed(Some(id), "the object is empty or cannot be read");
                }
                Finding::Stream(error, replacement) => {
                    let is_fixed = replacement.is_some();
                    if let Some(object) = replacement {
                        self.edit.set(id, object);
                    }
                    self.report(Some(id), format!("stream: {error}"), is_fixed);
                }
            }
        }
        Ok(())
    }

    fn catalog(&mut self) {
        let root = self.edit.file().root();
        if !root.is_type("Catalog") {
            self.edit
                .update_root(|root| root.set("Type", Object::name("Catalog")));
            self.fixed(None, "the catalog has the wrong type");
        }
        let trailer = self.edit.file().trailer();
        if trailer.contains_key("Info") && self.edit.file().get(trailer, "Info").as_dict().is_none()
        {
            self.edit.set_trailer_entry("Info", None);
            self.fixed(None, "the information dictionary is missing");
        }
    }

    /// Rebuilds the page tree if its links or counts are wrong.
    fn page_tree(&mut self) -> Result<(), SyntaxError> {
        let index = self.edit.file().page_index()?.clone();
        let mut messages = index.problems.clone();
        messages.extend(tree_problems(self.edit.file(), &index));
        if messages.is_empty() {
            return Ok(());
        }
        let order: Vec<usize> = (0..index.entries.len()).collect();
        self.edit.rearrange_pages(&order)?;
        for message in messages {
            self.fixed(None, message);
        }
        Ok(())
    }

    fn pages(&mut self) -> Result<(), SyntaxError> {
        let file = self.edit.file().clone();
        for at in 0..file.page_count() {
            let page = file.page(at)?;
            // After `page_tree`, only a sound tree has pages that are not objects of their own.
            let Some(id) = page.id() else {
                continue;
            };
            let mut changes: Vec<(&str, Object, &str)> = Vec::new();
            if !page.dict().is_type("Page") {
                changes.push(("Type", Object::name("Page"), "the page has the wrong type"));
            }
            let box_of = |key: &str| {
                page.attribute(key)
                    .and_then(|object| read_rect(&file, object))
            };
            let media = box_of("MediaBox");
            if media.is_none() {
                changes.push((
                    "MediaBox",
                    rect_object(DEFAULT_MEDIA_BOX),
                    "the page has no usable media box",
                ));
            }
            if page.attribute("CropBox").is_some() && box_of("CropBox").is_none() {
                changes.push((
                    "CropBox",
                    rect_object(media.unwrap_or(DEFAULT_MEDIA_BOX)),
                    "the page has an unusable crop box",
                ));
            }
            if let Some(rotate) = page.attribute("Rotate") {
                let rotate = file.resolve(rotate).as_int();
                if rotate.is_none_or(|angle| angle % 90 != 0) {
                    changes.push(("Rotate", 0.into(), "the page has an impossible rotation"));
                }
            }
            if page.attribute("Resources").is_none() {
                changes.push((
                    "Resources",
                    Dict::new().into(),
                    "the page has no resource dictionary",
                ));
            }
            for (key, value, message) in changes {
                self.edit.update_dict(id, |dict| dict.set(key, value))?;
                self.fixed(Some(id), message);
            }
        }
        Ok(())
    }

    /// Sorts name and number trees, which readers search by halves.
    fn trees(&mut self) {
        let root = self.edit.file().root();
        let names = self.edit.file().get(&root, "Names");
        if let Some(mut names) = names.as_dict().cloned() {
            let mut sorted = Vec::new();
            for (key, tree) in names.iter() {
                if !is_sorted_name_tree(self.edit.file(), tree) {
                    let entries: Vec<(PdfString, Object)> = read_name_tree(self.edit.file(), tree);
                    sorted.push((key.clone(), write_name_tree(&mut self.edit, entries)));
                }
            }
            if !sorted.is_empty() {
                for (key, tree) in sorted {
                    self.fixed(None, format!("the name tree {key} was not sorted"));
                    names.insert(key, tree);
                }
                self.edit.update_root(|root| root.set("Names", names));
            }
        }
        if let Some(labels) = root.get("PageLabels")
            && !is_sorted_number_tree(self.edit.file(), labels)
        {
            let entries = read_number_tree(self.edit.file(), labels);
            let tree = write_number_tree(&mut self.edit, entries);
            self.edit.update_root(|root| root.set("PageLabels", tree));
            self.fixed(None, "the page labels were not sorted");
        }
    }

    /// Mends the links between outline items, cutting loops.
    fn outline(&mut self) {
        let file = self.edit.file().clone();
        let root = file.root();
        let Some(top) = root.get("Outlines").and_then(Object::as_reference) else {
            return;
        };
        let mut visited = HashSet::from([top.number]);
        let mut parents = vec![top];
        while let Some(parent) = parents.pop() {
            let object = file.object(parent);
            let Some(dict) = object.as_dict() else {
                continue;
            };
            let mut children: Vec<ObjRef> = Vec::new();
            let mut next = dict.get("First").and_then(Object::as_reference);
            while let Some(child) = next {
                let object = file.object(child);
                let Some(found) = object.as_dict().filter(|_| visited.insert(child.number)) else {
                    break;
                };
                next = found.get("Next").and_then(Object::as_reference);
                children.push(child);
            }
            let mut is_sound = self.link(parent, "First", children.first().copied());
            is_sound &= self.link(parent, "Last", children.last().copied());
            for (at, child) in children.iter().enumerate() {
                let before = at.checked_sub(1).and_then(|at| children.get(at));
                is_sound &= self.link(*child, "Parent", Some(parent));
                is_sound &= self.link(*child, "Prev", before.copied());
                is_sound &= self.link(*child, "Next", children.get(at + 1).copied());
            }
            if !is_sound {
                self.fixed(Some(parent), "the links between outline items were wrong");
            }
            parents.extend(children);
        }
    }

    /// Makes `key` refer to `target`. Returns whether it already did.
    fn link(&mut self, item: ObjRef, key: &str, target: Option<ObjRef>) -> bool {
        let object = self.edit.file().object(item);
        let stated = object.as_dict().and_then(|dict| dict.get(key));
        if stated.and_then(Object::as_reference) == target && (target.is_some() || stated.is_none())
        {
            return true;
        }
        let changed = self.edit.update_dict(item, |dict| match target {
            Some(target) => dict.set(key, target),
            None => {
                dict.remove(key);
            }
        });
        debug_assert!(changed.is_ok(), "only dictionaries are linked");
        false
    }
}

fn rect_object(rect: rupdf_core::Rect) -> Object {
    let sides: Vec<Object> = [rect.x0, rect.y0, rect.x1, rect.y1]
        .map(|side| Object::from(f64::from(side)))
        .to_vec();
    sides.into()
}

/// Decodes a stream, and rebuilds it if it is damaged but partly readable.
fn check_stream(file: &File, stream: &Stream) -> Option<Finding> {
    let found = file.stream_partly_decoded(stream);
    let error = match found.decoded.error {
        // Data that is too large or in an unknown format is not damaged.
        None | Some(CodecError::LimitExceeded | CodecError::Unsupported(_)) => return None,
        Some(error) => error,
    };
    let data = found.decoded.data;
    if data.is_empty() || found.image.is_some() {
        return Some(Finding::Stream(error, None));
    }
    let dict = with_filters(stream.dict.clone(), &[StreamFilter::new("FlateDecode")]);
    let stream = Stream::new(dict, encode_flate(&data, FLATE_LEVEL));
    Some(Finding::Stream(error, Some(stream.into())))
}

/// Compares the `/Parent` and `/Count` entries of the page tree with its real shape.
fn tree_problems(file: &File, index: &PageIndex) -> Vec<String> {
    let mut problems = Vec::new();
    let mut counts: BTreeMap<ObjRef, usize> = BTreeMap::new();
    let mut pages = HashSet::new();
    let parent_of = |id: ObjRef| {
        let object = file.object(id);
        object
            .as_dict()
            .and_then(|dict| dict.get("Parent")?.as_reference())
    };
    let mut wrong_parents = HashSet::new();
    for entry in &index.entries {
        let id = entry.kid.as_reference();
        let is_new = id.is_some_and(|id| pages.insert(id.number));
        if !is_new {
            problems.push(match id {
                Some(id) => format!("page {id} is in the page tree twice"),
                None => "a page is not an object of its own".into(),
            });
        }
        let mut child = id;
        let mut node = entry.parent.as_deref();
        while let Some(found) = node {
            if let Some(id) = found.id {
                *counts.entry(id).or_default() += 1;
            }
            if let Some(child) = child.filter(|child| parent_of(*child) != found.id) {
                wrong_parents.insert(child);
            }
            child = found.id;
            node = found.parent.as_deref();
        }
    }
    let mut wrong_parents: Vec<ObjRef> = wrong_parents.into_iter().collect();
    wrong_parents.sort_unstable();
    for id in wrong_parents {
        problems.push(format!("{id} names the wrong parent in the page tree"));
    }
    for (id, count) in counts {
        let object = file.object(id);
        let stated = object.as_dict().map(|dict| file.get(dict, "Count"));
        if stated != Some(int(count)) {
            problems.push(format!("page tree node {id} has the wrong page count"));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::syntax::file::OpenOptions;

    fn open(data: &[u8]) -> File {
        File::open(Arc::from(data), &OpenOptions::default()).expect("opens")
    }

    #[test]
    fn a_new_document_is_sound() {
        let mut edit = Edit::new(&File::empty());
        let mut page = Dict::new();
        page.set("Resources", Dict::new());
        edit.insert_page(0, page).expect("inserts");
        let report = check(&edit.commit()).expect("checks");
        assert_eq!(report.problems, []);
    }

    #[test]
    fn damage_is_mended_once_and_for_all() {
        let file = open(
            b"%PDF-1.4 1 0 obj<</Pages 2 0 R/Outlines 6 0 R/Names<</Dests 9 0 R>>>>endobj \
              2 0 obj<</Type/Pages/Count 7/Kids[3 0 R null 3 0 R 4 0 R]>>endobj \
              3 0 obj<</Type/Page/Rotate 45/CropBox[0 0 0 0]>>endobj \
              4 0 obj<</Parent 2 0 R/MediaBox[0 0 9 9]/Contents 5 0 R>>endobj \
              5 0 obj<</Length 5/Filter/ASCIIHexDecode>>stream\n41zz>\nendstream endobj \
              6 0 obj<</First 7 0 R/Last 7 0 R>>endobj \
              7 0 obj<</Title(a)/Parent 6 0 R/Next 8 0 R>>endobj \
              8 0 obj<</Title(b)/Parent 6 0 R/Next 7 0 R>>endobj \
              9 0 obj<</Names[(b) 1 (a) 2]>>endobj \
              trailer<</Root 1 0 R>>",
        );
        let report = check(&file).expect("checks");
        assert!(report.problems.iter().all(|problem| problem.is_fixed));
        let messages: Vec<String> = report.problems.iter().map(ToString::to_string).collect();
        for part in ["catalog", "twice", "count", "media box", "crop", "rotation"] {
            assert!(
                messages.iter().any(|message| message.contains(part)),
                "{part}: {messages:?}"
            );
        }
        for part in ["outline", "name tree", "stream", "cross-reference"] {
            assert!(messages.iter().any(|message| message.contains(part)));
        }
        let fixed = report.file;
        assert_eq!(fixed.page_count(), 3);
        let last = fixed.object(ObjRef::new(8, 0));
        let last = last.as_dict().expect("an item");
        assert!(last.get("Next").is_none());
        assert_eq!(last.get("Prev"), Some(&ObjRef::new(7, 0).into()));

        // A second check finds nothing but the table, which writing the file replaces.
        let again = check(&fixed).expect("checks");
        assert_eq!(again.problems.len(), 1, "{:?}", again.problems);
    }
}
