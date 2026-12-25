//! Name trees, number trees (ISO 32000-2, 7.9.6 and 7.9.7), and page labels (12.4.2).

use std::cmp::Ordering;
use std::collections::HashSet;

use super::edit::Edit;
use super::file::File;
use super::object::{Dict, Object, int};
use super::string::PdfString;

/// Entries in one leaf, and children of one node, of a tree this crate writes.
const FANOUT: usize = 64;

/// Nested nodes. A sound tree with this many levels would not fit in any file.
const MAX_TREE_DEPTH: usize = 64;

/// A key of a name tree or a number tree.
trait Key: Clone {
    /// The dictionary entry that holds the leaves.
    const LEAVES: &'static str;

    fn read(object: &Object) -> Option<Self>;
    fn write(&self) -> Object;
    fn order(&self, other: &Self) -> Ordering;
}

impl Key for PdfString {
    const LEAVES: &'static str = "Names";

    fn read(object: &Object) -> Option<Self> {
        object.as_string().cloned()
    }

    fn write(&self) -> Object {
        Object::String(self.clone())
    }

    fn order(&self, other: &Self) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl Key for i64 {
    const LEAVES: &'static str = "Nums";

    fn read(object: &Object) -> Option<Self> {
        object.as_int()
    }

    fn write(&self) -> Object {
        Object::Int(*self)
    }

    fn order(&self, other: &Self) -> Ordering {
        self.cmp(other)
    }
}

/// Walks a tree in order, calling `visit` with each entry until it returns `false`.
///
/// `enter` decides from the limits of a node whether to look inside.
fn walk<K: Key>(
    file: &File,
    root: &Object,
    enter: &dyn Fn(&K, &K) -> bool,
    visit: &mut dyn FnMut(K, &Object) -> bool,
) {
    let mut visited = HashSet::new();
    // Items still to visit, the next one last, each with its depth.
    let mut stack = vec![(root.clone(), 0usize)];
    while let Some((item, depth)) = stack.pop() {
        if let Some(id) = item.as_reference()
            && !visited.insert(id.number)
        {
            continue;
        }
        let node = file.resolve(&item);
        let Some(dict) = node.as_dict() else {
            continue;
        };
        if depth > 0 {
            let limits = file.get(dict, "Limits");
            let limit = |at: usize| K::read(&file.resolve(limits.as_array()?.get(at)?));
            if let (Some(low), Some(high)) = (limit(0), limit(1))
                && !enter(&low, &high)
            {
                continue;
            }
        }
        if let Some(leaves) = file.get(dict, K::LEAVES).as_array() {
            for pair in leaves.as_chunks::<2>().0 {
                if let Some(key) = K::read(&file.resolve(&pair[0]))
                    && !visit(key, &pair[1])
                {
                    return;
                }
            }
        }
        if depth < MAX_TREE_DEPTH
            && let Some(kids) = file.get(dict, "Kids").as_array()
        {
            stack.extend(kids.iter().rev().map(|kid| (kid.clone(), depth + 1)));
        }
    }
}

fn read_all<K: Key>(file: &File, root: &Object) -> Vec<(K, Object)> {
    let mut entries = Vec::new();
    walk(file, root, &|_, _| true, &mut |key, value| {
        entries.push((key, value.clone()));
        true
    });
    entries
}

fn find<K: Key>(file: &File, root: &Object, wanted: &K) -> Option<Object> {
    let mut found = None;
    let mut visit = |key: K, value: &Object| {
        if key.order(wanted).is_eq() {
            found = Some(file.resolve(value));
        }
        found.is_none()
    };
    let within = |low: &K, high: &K| low.order(wanted).is_le() && high.order(wanted).is_ge();
    walk(file, root, &within, &mut visit);
    if found.is_none() {
        // The limits may be wrong, so look everywhere before giving up.
        let mut visit = |key: K, value: &Object| {
            if key.order(wanted).is_eq() {
                found = Some(file.resolve(value));
            }
            found.is_none()
        };
        walk(file, root, &|_, _| true, &mut visit);
    }
    found
}

fn write_tree<K: Key>(edit: &mut Edit, mut entries: Vec<(K, Object)>) -> Object {
    entries.sort_by(|(a, _), (b, _)| a.order(b));
    entries.dedup_by(|(b, _), (a, _)| a.order(b).is_eq());
    let leaves = |entries: &[(K, Object)]| -> Object {
        let items: Vec<Object> = entries
            .iter()
            .flat_map(|(key, value)| [key.write(), value.clone()])
            .collect();
        items.into()
    };
    let mut root = Dict::new();
    if entries.len() <= FANOUT {
        root.set(K::LEAVES, leaves(&entries));
        return root.into();
    }
    // Each level: the node, its first key, and its last key.
    let mut level: Vec<(Object, K, K)> = Vec::new();
    for group in entries.chunks(FANOUT) {
        if let ([(first, _), ..], [.., (last, _)]) = (group, group) {
            let mut leaf = Dict::new();
            leaf.set("Limits", vec![first.write(), last.write()]);
            leaf.set(K::LEAVES, leaves(group));
            level.push((edit.add(leaf).into(), first.clone(), last.clone()));
        }
    }
    while level.len() > FANOUT {
        let mut above: Vec<(Object, K, K)> = Vec::new();
        for group in level.chunks(FANOUT) {
            if let ([(_, first, _), ..], [.., (_, _, last)]) = (group, group) {
                let kids: Vec<Object> = group.iter().map(|(node, _, _)| node.clone()).collect();
                let mut node = Dict::new();
                node.set("Limits", vec![first.write(), last.write()]);
                node.set("Kids", kids);
                above.push((edit.add(node).into(), first.clone(), last.clone()));
            }
        }
        level = above;
    }
    let kids: Vec<Object> = level.into_iter().map(|(node, _, _)| node).collect();
    root.set("Kids", kids);
    root.into()
}

/// Reads every entry of a name tree, in the order stored. Values may be references.
#[must_use]
pub fn read_name_tree(file: &File, root: &Object) -> Vec<(PdfString, Object)> {
    read_all(file, root)
}

/// Finds one entry of a name tree and resolves its value.
#[must_use]
pub fn find_in_name_tree(file: &File, root: &Object, name: &[u8]) -> Option<Object> {
    find(file, root, &PdfString::new(name))
}

/// Builds a name tree, sorted as the standard asks. Of equal names, the first one stays.
///
/// Returns the root node, for the caller to store.
pub fn write_name_tree(edit: &mut Edit, entries: Vec<(PdfString, Object)>) -> Object {
    write_tree(edit, entries)
}

/// Reads every entry of a number tree, in the order stored. Values may be references.
#[must_use]
pub fn read_number_tree(file: &File, root: &Object) -> Vec<(i64, Object)> {
    read_all(file, root)
}

/// Finds one entry of a number tree and resolves its value.
#[must_use]
pub fn find_in_number_tree(file: &File, root: &Object, number: i64) -> Option<Object> {
    find(file, root, &number)
}

/// Builds a number tree, sorted as the standard asks. Of equal numbers, the first one stays.
///
/// Returns the root node, for the caller to store.
pub fn write_number_tree(edit: &mut Edit, entries: Vec<(i64, Object)>) -> Object {
    write_tree(edit, entries)
}

fn is_sorted<K: Key>(file: &File, root: &Object) -> bool {
    let entries: Vec<(K, Object)> = read_all(file, root);
    entries.is_sorted_by(|(a, _), (b, _)| a.order(b).is_lt())
}

/// Returns whether the names are in rising order, as searching by halves needs.
pub(crate) fn is_sorted_name_tree(file: &File, root: &Object) -> bool {
    is_sorted::<PdfString>(file, root)
}

/// Returns whether the numbers are in rising order, as searching by halves needs.
pub(crate) fn is_sorted_number_tree(file: &File, root: &Object) -> bool {
    is_sorted::<i64>(file, root)
}

/// How page numbers look in a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LabelStyle {
    /// 1, 2, 3
    Decimal,
    /// I, II, III
    UpperRoman,
    /// i, ii, iii
    LowerRoman,
    /// A to Z, then AA to ZZ
    UpperLetters,
    /// a to z, then aa to zz
    LowerLetters,
}

/// The labels of a run of pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelRange {
    /// The index of the first page of the run.
    pub first_page: usize,
    /// The numbering, or `None` for the prefix alone.
    pub style: Option<LabelStyle>,
    /// Text before each number.
    pub prefix: String,
    /// The number of the first page of the run, from 1.
    pub start: u32,
}

impl File {
    /// Returns the label ranges, sorted by first page.
    #[must_use]
    pub fn page_labels(&self) -> Vec<LabelRange> {
        let root = self.get(&self.root(), "PageLabels");
        let mut ranges: Vec<LabelRange> = read_number_tree(self, &root)
            .into_iter()
            .filter_map(|(first, value)| {
                let value = self.resolve(&value);
                let dict = value.as_dict()?;
                let style = match self.get(dict, "S") {
                    Object::Name(name) => match name.as_bytes() {
                        b"D" => Some(LabelStyle::Decimal),
                        b"R" => Some(LabelStyle::UpperRoman),
                        b"r" => Some(LabelStyle::LowerRoman),
                        b"A" => Some(LabelStyle::UpperLetters),
                        b"a" => Some(LabelStyle::LowerLetters),
                        _ => None,
                    },
                    _ => None,
                };
                let prefix = self.get(dict, "P").as_string().map(PdfString::to_text);
                let start = self.get(dict, "St").as_int().unwrap_or(1).max(1);
                Some(LabelRange {
                    first_page: usize::try_from(first).ok()?,
                    style,
                    prefix: prefix.unwrap_or_default(),
                    start: u32::try_from(start).unwrap_or(u32::MAX),
                })
            })
            .collect();
        ranges.sort_by_key(|range| range.first_page);
        ranges
    }

    /// Returns the label of page `index`, such as `iv` or `A-3`.
    ///
    /// Pages without one get their plain number.
    #[must_use]
    pub fn page_label(&self, index: usize) -> String {
        label_from(&self.page_labels(), index)
    }
}

/// Returns the label of page `index` under sorted `ranges`.
#[must_use]
pub fn label_from(ranges: &[LabelRange], index: usize) -> String {
    let after = ranges.partition_point(|range| range.first_page <= index);
    let Some(range) = after.checked_sub(1).and_then(|at| ranges.get(at)) else {
        return (index + 1).to_string();
    };
    let offset = u32::try_from(index - range.first_page).unwrap_or(u32::MAX);
    let number = range.start.saturating_add(offset);
    let text = match range.style {
        None => String::new(),
        Some(LabelStyle::Decimal) => number.to_string(),
        Some(LabelStyle::UpperRoman) => roman(number),
        Some(LabelStyle::LowerRoman) => roman(number).to_ascii_lowercase(),
        Some(LabelStyle::UpperLetters) => letters(number),
        Some(LabelStyle::LowerLetters) => letters(number).to_ascii_lowercase(),
    };
    format!("{}{text}", range.prefix)
}

fn roman(number: u32) -> String {
    const PARTS: [(u32, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    // Beyond this, the numeral would only be a long row of M.
    if number > 100_000 {
        return number.to_string();
    }
    let mut rest = number;
    let mut out = String::new();
    for (value, text) in PARTS {
        while rest >= value {
            out.push_str(text);
            rest -= value;
        }
    }
    out
}

/// Writes 1 to 26 as A to Z, 27 to 52 as AA to ZZ, and so on.
fn letters(number: u32) -> String {
    const MAX_REPEATS: u32 = 1_000;
    let zero_based = number.saturating_sub(1);
    let repeats = zero_based / 26 + 1;
    if repeats > MAX_REPEATS {
        return number.to_string();
    }
    let letter = char::from(b'A' + (zero_based % 26) as u8);
    std::iter::repeat_n(letter, repeats as usize).collect()
}

impl Edit {
    /// Replaces the page labels. An empty slice removes them.
    pub fn set_page_labels(&mut self, ranges: &[LabelRange]) {
        if ranges.is_empty() {
            self.update_root(|root| {
                root.remove("PageLabels");
            });
            return;
        }
        let mut entries: Vec<(i64, Object)> = ranges
            .iter()
            .map(|range| {
                let mut dict = Dict::new();
                if let Some(style) = range.style {
                    let name = match style {
                        LabelStyle::Decimal => "D",
                        LabelStyle::UpperRoman => "R",
                        LabelStyle::LowerRoman => "r",
                        LabelStyle::UpperLetters => "A",
                        LabelStyle::LowerLetters => "a",
                    };
                    dict.set("S", Object::name(name));
                }
                if !range.prefix.is_empty() {
                    dict.set("P", PdfString::from_text(&range.prefix));
                }
                if range.start > 1 {
                    dict.set("St", range.start);
                }
                let first = int(range.first_page).as_int().unwrap_or(i64::MAX);
                (first, dict.into())
            })
            .collect();
        if !entries.iter().any(|(first, _)| *first == 0) {
            // The standard requires an entry for the first page.
            let mut dict = Dict::new();
            dict.set("S", Object::name("D"));
            entries.push((0, dict.into()));
        }
        let tree = write_number_tree(self, entries);
        self.update_root(|root| root.set("PageLabels", tree));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_trees_round_trip_and_search() {
        let mut edit = Edit::new(&File::empty());
        let entries: Vec<(PdfString, Object)> = (0..5_000)
            .rev()
            .map(|i| (PdfString::new(format!("n{i:05}")), Object::Int(i)))
            .collect();
        let root = write_name_tree(&mut edit, entries);
        let file = edit.commit();
        let read = read_name_tree(&file, &root);
        assert_eq!(read.len(), 5_000);
        assert_eq!(read[7].1, Object::Int(7));
        assert!(is_sorted_name_tree(&file, &root));
        let find = |name: &str| find_in_name_tree(&file, &root, name.as_bytes());
        assert_eq!(find("n04321"), Some(Object::Int(4_321)));
        assert_eq!(find("n99999"), None);
    }

    #[test]
    fn wrong_limits_and_cycles_do_not_lose_entries() {
        let mut edit = Edit::new(&File::empty());
        let node = edit.allocate();
        let mut dict = Dict::new();
        dict.set("Limits", vec![Object::Int(50), Object::Int(60)]);
        dict.set("Nums", vec![Object::Int(5), Object::Bool(true)]);
        dict.set("Kids", vec![Object::from(node); 2]);
        edit.set(node, dict);
        let mut root = Dict::new();
        root.set("Kids", vec![Object::from(node)]);
        let file = edit.commit();
        let root = root.into();
        assert_eq!(
            find_in_number_tree(&file, &root, 5),
            Some(Object::Bool(true))
        );
        assert_eq!(read_number_tree(&file, &root).len(), 1);
    }

    #[test]
    fn labels_in_every_style() {
        let range = |first_page, style, prefix: &str, start| LabelRange {
            first_page,
            style,
            prefix: prefix.into(),
            start,
        };
        let ranges = [
            range(0, Some(LabelStyle::LowerRoman), "", 1),
            range(4, Some(LabelStyle::Decimal), "", 1),
            range(6, Some(LabelStyle::UpperLetters), "App-", 26),
            range(8, None, "Cover", 1),
        ];
        let mut edit = Edit::new(&File::empty());
        edit.set_page_labels(&ranges);
        let file = edit.commit();
        assert_eq!(file.page_labels(), ranges);
        let labels: Vec<String> = (0..9).map(|index| file.page_label(index)).collect();
        let want = ["i", "ii", "iii", "iv", "1", "2", "App-Z", "App-AA", "Cover"];
        assert_eq!(labels, want);
        assert_eq!(File::empty().page_label(3), "4");
        assert_eq!(roman(1_994), "MCMXCIV");
        assert_eq!(letters(u32::MAX), u32::MAX.to_string());
    }
}
