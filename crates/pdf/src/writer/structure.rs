//! Tagged PDF structure tree construction (ISO 32000-2, 14.7 and 14.8; ISO 14289).
//!
//! Builds `/StructTreeRoot`, `/ParentTree`, `/RoleMap`, `/Alt`, `/ActualText`, `/E`, `/T`,
//! `/Lang`, `/Artifact`, and table attributes (`TH` with `/Scope`, `RowSpan`, `ColSpan`, and
//! `Headers`).

use std::collections::BTreeMap;

use rupdf_display::{MetatextKind, StructureRole};

use super::conformance::WriterConformanceState;
use super::error::WritePdfError;
use super::objects::{Target, write_number_tree_target};
use crate::syntax::object::int;
use crate::syntax::{
    Dict, Edit, Name, ObjRef, Object, PdfString, read_number_tree, write_number_tree,
};

/// Scope of a table header cell (`TH`) for accessibility (ISO 32000-2, Table 384).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableScope {
    /// Header applies to cells in the same row.
    Row,
    /// Header applies to cells in the same column.
    Column,
    /// Header applies to both its row and its column.
    Both,
}

impl TableScope {
    /// Returns the PDF name for `/Scope`.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::Row => "Row",
            Self::Column => "Column",
            Self::Both => "Both",
        }
    }
}

/// Optional attributes attached to a structure element.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct StructureAttributes {
    /// Alternate description for non-textual content (`/Alt`).
    pub alt: Option<String>,
    /// Replacement text (`/ActualText`).
    pub actual_text: Option<String>,
    /// Expanded form of an abbreviation (`/E`).
    pub expansion: Option<String>,
    /// Title of the structure element (`/T`).
    pub title: Option<String>,
    /// BCP 47 language tag overriding the document language (`/Lang`).
    pub language: Option<String>,
    /// Element identifier (`/ID`), useful for table `Headers` references.
    pub id: Option<String>,
    /// Table header scope (`/Scope` in `/O /Table` attribute dictionary).
    pub table_scope: Option<TableScope>,
    /// Number of rows spanned by a `TH` or `TD` cell (when > 1).
    pub row_span: Option<u32>,
    /// Number of columns spanned by a `TH` or `TD` cell (when > 1).
    pub col_span: Option<u32>,
    /// IDs of `TH` header cells associated with a `TD` cell (`/Headers`).
    pub headers: Vec<String>,
    /// Optional summary of a `Table` element (`/Summary`).
    pub table_summary: Option<String>,
}

/// Handle identifying an element inside [`StructureBuilder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StructureNodeId(pub(super) usize);

#[derive(Debug, Clone)]
enum Kid {
    Element(usize),
    Mcid {
        page_ref: ObjRef,
        stm_ref: Option<ObjRef>,
        mcid: i64,
    },
    ObjectRef {
        page_ref: ObjRef,
        annot_ref: ObjRef,
    },
}

#[derive(Debug, Clone)]
struct ElementNode {
    name: String,
    role: Option<StructureRole>,
    parent: Option<usize>,
    page_ref: Option<ObjRef>,
    attrs: StructureAttributes,
    kids: Vec<Kid>,
}

/// Accumulates the logical structure tree of a tagged PDF document across pages.
#[derive(Debug, Default)]
pub struct StructureBuilder {
    nodes: Vec<ElementNode>,
    /// Stack of open structure elements (indexes into `nodes`), starting at root `Document` (0).
    stack: Vec<usize>,
    /// Custom structure type name -> standard PDF role name (`/RoleMap`).
    role_map: BTreeMap<String, String>,
    /// Per-page parent tree entries: `struct_parents_key -> Vec<element_index>` indexed by MCID.
    page_parents: BTreeMap<i64, Vec<usize>>,
    /// Per-annotation parent tree entries: `struct_parent_key -> element_index`.
    object_parents: BTreeMap<i64, usize>,
    /// Next available `/ParentTree` key.
    next_parent_key: i64,
    /// Last seen heading level (1..=6) for PDF/UA heading order diagnostics.
    last_heading: Option<u8>,
}

impl StructureBuilder {
    /// Creates an empty structure builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a structure builder whose `/ParentTree` keys begin at `start_key` so newly inserted
    /// pages and objects never collide with an existing document's `/ParentTree`.
    #[must_use]
    pub(super) fn with_start_key(start_key: i64) -> Self {
        Self {
            next_parent_key: start_key.max(0),
            ..Self::default()
        }
    }

    /// Returns `true` when at least one structure element has been added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Ensures the root `Document` element exists and returns its index (`0`).
    fn ensure_root(&mut self) -> usize {
        if self.nodes.is_empty() {
            self.nodes.push(ElementNode {
                name: "Document".to_owned(),
                role: Some(StructureRole::Document),
                parent: None,
                page_ref: None,
                attrs: StructureAttributes::default(),
                kids: Vec::new(),
            });
            self.stack.push(0);
        }
        0
    }

    /// Allocates a new `/StructParents` key for a page.
    pub(super) fn alloc_page_key(&mut self) -> i64 {
        let key = self.next_parent_key;
        self.next_parent_key += 1;
        key
    }

    /// Allocates a new `/StructParent` key for an annotation or external object.
    pub(super) fn alloc_object_key(&mut self) -> i64 {
        let key = self.next_parent_key;
        self.next_parent_key += 1;
        key
    }

    /// Opens a structure element as a child of the currently open element.
    ///
    /// If `name` is not a standard PDF role name and `role` is `Some`, an entry is automatically
    /// added to `/RoleMap`.
    pub fn begin_element(
        &mut self,
        role: Option<StructureRole>,
        name: &str,
        page_ref: Option<ObjRef>,
        attrs: StructureAttributes,
    ) -> StructureNodeId {
        let root = self.ensure_root();
        let parent = self.stack.last().copied().unwrap_or(root);
        let elem_name = if name.is_empty() {
            role.map_or("Span", StructureRole::name).to_owned()
        } else {
            name.to_owned()
        };
        if let Some(std_role) = role {
            let std_name = std_role.name();
            if elem_name != std_name && StructureRole::from_name(&elem_name).is_none() {
                self.role_map
                    .entry(elem_name.clone())
                    .or_insert_with(|| std_name.to_owned());
            }
        }
        // Avoid nesting a redundant top-level Document directly inside the synthetic Document root.
        if parent == 0
            && self.nodes[0].kids.is_empty()
            && role == Some(StructureRole::Document)
            && elem_name == "Document"
        {
            self.nodes[0].attrs = attrs;
            self.stack.push(0);
            return StructureNodeId(0);
        }
        let index = self.nodes.len();
        self.nodes.push(ElementNode {
            name: elem_name,
            role,
            parent: Some(parent),
            page_ref,
            attrs,
            kids: Vec::new(),
        });
        self.nodes[parent].kids.push(Kid::Element(index));
        self.stack.push(index);
        StructureNodeId(index)
    }

    /// Closes the most recently opened structure element.
    pub fn end_element(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
        }
    }

    /// Returns the currently open structure element index, if any (excluding empty tree).
    #[must_use]
    pub(super) fn current(&self) -> Option<usize> {
        self.stack.last().copied()
    }

    /// Attaches a metatext property (`/Alt`, `/ActualText`, `/E`, or `/T`) to the current element.
    pub(super) fn set_metatext(&mut self, kind: MetatextKind, text: &str) {
        let Some(idx) = self.current() else {
            return;
        };
        let Some(node) = self.nodes.get_mut(idx) else {
            return;
        };
        match kind {
            MetatextKind::Alternate => node.attrs.alt = Some(text.to_owned()),
            MetatextKind::ActualText => node.attrs.actual_text = Some(text.to_owned()),
            MetatextKind::Expansion => node.attrs.expansion = Some(text.to_owned()),
            MetatextKind::Title => node.attrs.title = Some(text.to_owned()),
        }
    }

    /// Sets the BCP 47 language on the current structure element if not already set.
    pub(super) fn set_language(&mut self, language: &str) {
        if let Some(idx) = self.current()
            && let Some(node) = self.nodes.get_mut(idx)
            && node.attrs.language.is_none()
        {
            node.attrs.language = Some(language.to_owned());
        }
    }

    /// Records a marked-content identifier (`MCID`) on `page_ref` (or inside Form `XObject`
    /// `stm_ref` when `Some`) under the current element and registers it in `/ParentTree`.
    pub(super) fn add_mcid_in_stream(
        &mut self,
        stream_key: i64,
        page_ref: ObjRef,
        stm_ref: Option<ObjRef>,
        mcid: i64,
    ) -> Option<&str> {
        let idx = self.current()?;
        let entries = self.page_parents.entry(stream_key).or_default();
        let slot = usize::try_from(mcid).ok()?;
        if entries.len() <= slot {
            entries.resize(slot + 1, idx);
        } else {
            entries[slot] = idx;
        }
        let node = self.nodes.get_mut(idx)?;
        if node.page_ref.is_none() {
            node.page_ref = Some(page_ref);
        }
        node.kids.push(Kid::Mcid {
            page_ref,
            stm_ref,
            mcid,
        });
        Some(node.name.as_str())
    }

    /// Attaches a link annotation object reference (`OBJR`) into the structure tree and returns
    /// its `/StructParent` key.
    pub(super) fn add_link_annotation(
        &mut self,
        page_ref: ObjRef,
        annot_ref: ObjRef,
        alt: Option<&str>,
    ) -> i64 {
        let root = self.ensure_root();
        let parent = self.stack.last().copied().unwrap_or(root);
        let link_idx = if self
            .nodes
            .get(parent)
            .is_some_and(|n| n.role == Some(StructureRole::Link))
        {
            parent
        } else {
            let idx = self.nodes.len();
            let attrs = StructureAttributes {
                alt: alt.map(str::to_owned),
                ..StructureAttributes::default()
            };
            self.nodes.push(ElementNode {
                name: "Link".to_owned(),
                role: Some(StructureRole::Link),
                parent: Some(parent),
                page_ref: Some(page_ref),
                attrs,
                kids: Vec::new(),
            });
            self.nodes[parent].kids.push(Kid::Element(idx));
            idx
        };
        self.nodes[link_idx].kids.push(Kid::ObjectRef {
            page_ref,
            annot_ref,
        });
        let key = self.alloc_object_key();
        self.object_parents.insert(key, link_idx);
        key
    }

    /// Evaluates structure-tree conformance metrics into `state` before writing.
    pub(super) fn audit(&mut self, state: &mut WriterConformanceState) {
        state.has_structure = !self.nodes.is_empty();
        self.last_heading = None;
        for (idx, node) in self.nodes.iter().enumerate() {
            let role = node.role.or_else(|| StructureRole::from_name(&node.name));
            if role == Some(StructureRole::Figure) {
                let has_alt = node
                    .attrs
                    .alt
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || node
                        .attrs
                        .actual_text
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty());
                if !has_alt {
                    state.figures_missing_alt += 1;
                }
            }
            if let Some(level) = heading_level(role) {
                if let Some(prev) = self.last_heading
                    && level > prev + 1
                {
                    state.heading_skips.push((prev, level));
                }
                self.last_heading = Some(level);
            }
            if role == Some(StructureRole::Table) && !self.subtree_has_th(idx) {
                state.tables_without_headers += 1;
            }
        }
    }

    fn subtree_has_th(&self, start: usize) -> bool {
        let mut stack = vec![start];
        while let Some(idx) = stack.pop() {
            let Some(node) = self.nodes.get(idx) else {
                continue;
            };
            let role = node.role.or_else(|| StructureRole::from_name(&node.name));
            if role == Some(StructureRole::TableHeader) {
                return true;
            }
            for kid in &node.kids {
                if let Kid::Element(child) = *kid {
                    stack.push(child);
                }
            }
        }
        false
    }

    /// Writes `/StructTreeRoot`, all structure elements, `/ParentTree`, and `/RoleMap` to `target`.
    ///
    /// Returns `Ok(None)` if no structure elements were created.
    pub(super) fn write<T: Target + ?Sized>(
        &self,
        target: &mut T,
    ) -> Result<Option<ObjRef>, WritePdfError> {
        if self.nodes.is_empty() {
            return Ok(None);
        }
        let struct_root_ref = target.allocate()?;
        let mut elem_refs = Vec::with_capacity(self.nodes.len());
        for _ in 0..self.nodes.len() {
            elem_refs.push(target.allocate()?);
        }

        // Emit every structure element dictionary.
        for (idx, node) in self.nodes.iter().enumerate() {
            let mut dict = Dict::new();
            dict.set("Type", Object::name("StructElem"));
            dict.set("S", Object::name(&node.name));
            let parent_ref = match node.parent {
                Some(p) => elem_refs[p],
                None => struct_root_ref,
            };
            dict.set("P", parent_ref);
            if let Some(pg) = node.page_ref {
                dict.set("Pg", pg);
            }
            if let Some(alt) = &node.attrs.alt {
                dict.set("Alt", PdfString::from_text(alt));
            }
            if let Some(actual) = &node.attrs.actual_text {
                dict.set("ActualText", PdfString::from_text(actual));
            }
            if let Some(exp) = &node.attrs.expansion {
                dict.set("E", PdfString::from_text(exp));
            }
            if let Some(title) = &node.attrs.title {
                dict.set("T", PdfString::from_text(title));
            }
            if let Some(lang) = &node.attrs.language {
                dict.set("Lang", PdfString::from_text(lang));
            }
            if let Some(elem_id) = &node.attrs.id {
                dict.set("ID", PdfString::new(elem_id.as_bytes()));
            }
            if let Some(table_attr) = build_table_attributes(&node.attrs) {
                dict.set("A", table_attr);
            }

            let kids: Vec<Object> = node
                .kids
                .iter()
                .map(|kid| match *kid {
                    Kid::Element(child_idx) => Object::Reference(elem_refs[child_idx]),
                    Kid::Mcid {
                        page_ref,
                        stm_ref,
                        mcid,
                    } => {
                        if stm_ref.is_none() && node.page_ref == Some(page_ref) {
                            Object::Int(mcid)
                        } else {
                            let mut mcr = Dict::new();
                            mcr.set("Type", Object::name("MCR"));
                            mcr.set("Pg", page_ref);
                            if let Some(stm) = stm_ref {
                                mcr.set("Stm", stm);
                            }
                            mcr.set("MCID", mcid);
                            mcr.into()
                        }
                    }
                    Kid::ObjectRef {
                        page_ref,
                        annot_ref,
                    } => {
                        let mut objr = Dict::new();
                        objr.set("Type", Object::name("OBJR"));
                        objr.set("Pg", page_ref);
                        objr.set("Obj", annot_ref);
                        objr.into()
                    }
                })
                .collect();
            if kids.len() == 1 {
                dict.set("K", kids[0].clone());
            } else if !kids.is_empty() {
                dict.set("K", kids);
            }
            target.put(elem_refs[idx], dict.into())?;
        }

        // Build /ParentTree number tree.
        let mut parent_entries: Vec<(i64, Object)> = Vec::new();
        for (&page_key, elem_indices) in &self.page_parents {
            let arr: Vec<Object> = elem_indices
                .iter()
                .map(|&idx| Object::Reference(elem_refs[idx]))
                .collect();
            let arr_ref = target.add(arr)?;
            parent_entries.push((page_key, arr_ref.into()));
        }
        for (&obj_key, &elem_idx) in &self.object_parents {
            parent_entries.push((obj_key, Object::Reference(elem_refs[elem_idx])));
        }
        let parent_tree = write_number_tree_target(target, parent_entries)?;
        let parent_tree_ref = target.add(parent_tree)?;

        let mut root_dict = Dict::new();
        root_dict.set("Type", Object::name("StructTreeRoot"));
        root_dict.set("K", elem_refs[0]);
        root_dict.set("ParentTree", parent_tree_ref);
        root_dict.set("ParentTreeNextKey", self.next_parent_key);
        if !self.role_map.is_empty() {
            let mut rm = Dict::new();
            for (custom, std_name) in &self.role_map {
                rm.insert(Name::new(custom), Object::name(std_name));
            }
            root_dict.set("RoleMap", rm);
        }
        target.put(struct_root_ref, root_dict.into())?;
        Ok(Some(struct_root_ref))
    }

    /// Writes a new `/StructTreeRoot` or merges newly created structure elements, `/ParentTree`
    /// entries, and `/RoleMap` mappings into an existing `/StructTreeRoot` on `edit`.
    pub(super) fn write_or_merge(&self, edit: &mut Edit) -> Result<Option<ObjRef>, WritePdfError> {
        if self.nodes.is_empty() {
            return Ok(None);
        }
        let snap = edit.file().clone();
        let catalog = snap.root();
        let existing_sr_entry = catalog.get("StructTreeRoot").cloned();
        let Some(existing_sr) = existing_sr_entry
            .as_ref()
            .and_then(|o| snap.resolve(o).as_dict().cloned())
        else {
            return self.write(edit);
        };

        let struct_root_ref = match existing_sr_entry.as_ref().and_then(Object::as_reference) {
            Some(id) if snap.object(id).as_dict().is_some() => id,
            _ => edit.allocate(),
        };

        let mut elem_refs = Vec::with_capacity(self.nodes.len());
        for _ in 0..self.nodes.len() {
            elem_refs.push(edit.allocate());
        }

        // If node 0 is our synthetic Document wrapper without direct MCIDs/attributes, attach its
        // top-level child elements straight onto the existing StructTreeRoot so we don't nest a
        // duplicate Document node when editing an already-tagged document.
        let unwrap_synthetic_doc = self.nodes[0].name == "Document"
            && self.nodes[0].attrs == StructureAttributes::default()
            && self.nodes[0]
                .kids
                .iter()
                .all(|k| matches!(k, Kid::Element(_)));

        for (idx, node) in self.nodes.iter().enumerate() {
            if idx == 0 && unwrap_synthetic_doc {
                continue;
            }
            let mut dict = Dict::new();
            dict.set("Type", Object::name("StructElem"));
            dict.set("S", Object::name(&node.name));
            let parent_ref = match node.parent {
                Some(0) if unwrap_synthetic_doc => struct_root_ref,
                Some(p) => elem_refs[p],
                None => struct_root_ref,
            };
            dict.set("P", parent_ref);
            if let Some(pg) = node.page_ref {
                dict.set("Pg", pg);
            }
            if let Some(alt) = &node.attrs.alt {
                dict.set("Alt", PdfString::from_text(alt));
            }
            if let Some(actual) = &node.attrs.actual_text {
                dict.set("ActualText", PdfString::from_text(actual));
            }
            if let Some(exp) = &node.attrs.expansion {
                dict.set("E", PdfString::from_text(exp));
            }
            if let Some(title) = &node.attrs.title {
                dict.set("T", PdfString::from_text(title));
            }
            if let Some(lang) = &node.attrs.language {
                dict.set("Lang", PdfString::from_text(lang));
            }
            if let Some(elem_id) = &node.attrs.id {
                dict.set("ID", PdfString::new(elem_id.as_bytes()));
            }
            if let Some(table_attr) = build_table_attributes(&node.attrs) {
                dict.set("A", table_attr);
            }

            let kids: Vec<Object> = node
                .kids
                .iter()
                .map(|kid| match *kid {
                    Kid::Element(child_idx) => Object::Reference(elem_refs[child_idx]),
                    Kid::Mcid {
                        page_ref,
                        stm_ref,
                        mcid,
                    } => {
                        if stm_ref.is_none() && node.page_ref == Some(page_ref) {
                            Object::Int(mcid)
                        } else {
                            let mut mcr = Dict::new();
                            mcr.set("Type", Object::name("MCR"));
                            mcr.set("Pg", page_ref);
                            if let Some(stm) = stm_ref {
                                mcr.set("Stm", stm);
                            }
                            mcr.set("MCID", mcid);
                            mcr.into()
                        }
                    }
                    Kid::ObjectRef {
                        page_ref,
                        annot_ref,
                    } => {
                        let mut objr = Dict::new();
                        objr.set("Type", Object::name("OBJR"));
                        objr.set("Pg", page_ref);
                        objr.set("Obj", annot_ref);
                        objr.into()
                    }
                })
                .collect();
            if kids.len() == 1 {
                dict.set("K", kids[0].clone());
            } else if !kids.is_empty() {
                dict.set("K", kids);
            }
            edit.set(elem_refs[idx], dict);
        }

        let new_top_kids: Vec<Object> = if unwrap_synthetic_doc {
            self.nodes[0]
                .kids
                .iter()
                .filter_map(|k| match *k {
                    Kid::Element(c) => Some(Object::Reference(elem_refs[c])),
                    _ => None,
                })
                .collect()
        } else {
            vec![Object::Reference(elem_refs[0])]
        };

        let mut merged_k: Vec<Object> = match existing_sr.get("K") {
            None => Vec::new(),
            Some(k_obj) => match snap.resolve(k_obj) {
                Object::Array(arr) => arr.to_vec(),
                Object::Null => Vec::new(),
                _ => vec![k_obj.clone()],
            },
        };
        merged_k.extend(new_top_kids);

        let mut parent_entries: Vec<(i64, Object)> = existing_sr
            .get("ParentTree")
            .map(|pt| read_number_tree(&snap, pt))
            .unwrap_or_default();
        for (&page_key, elem_indices) in &self.page_parents {
            let arr: Vec<Object> = elem_indices
                .iter()
                .map(|&idx| Object::Reference(elem_refs[idx]))
                .collect();
            let arr_ref = edit.add(arr);
            parent_entries.retain(|(k, _)| *k != page_key);
            parent_entries.push((page_key, arr_ref.into()));
        }
        for (&obj_key, &elem_idx) in &self.object_parents {
            parent_entries.retain(|(k, _)| *k != obj_key);
            parent_entries.push((obj_key, Object::Reference(elem_refs[elem_idx])));
        }
        let parent_tree_obj = write_number_tree(edit, parent_entries);
        let parent_tree_ref = match parent_tree_obj {
            Object::Reference(r) => r,
            other => edit.add(other),
        };

        let mut updated_sr = existing_sr;
        updated_sr.set("Type", Object::name("StructTreeRoot"));
        if merged_k.len() == 1 {
            updated_sr.set("K", merged_k.remove(0));
        } else if !merged_k.is_empty() {
            updated_sr.set("K", merged_k);
        }
        updated_sr.set("ParentTree", parent_tree_ref);
        let prev_next = snap
            .get(&updated_sr, "ParentTreeNextKey")
            .as_int()
            .unwrap_or(0);
        updated_sr.set("ParentTreeNextKey", prev_next.max(self.next_parent_key));

        if !self.role_map.is_empty() {
            let mut rm = snap
                .get(&updated_sr, "RoleMap")
                .as_dict()
                .cloned()
                .unwrap_or_default();
            for (custom, std_name) in &self.role_map {
                if !rm.contains_key(custom) {
                    rm.insert(Name::new(custom), Object::name(std_name));
                }
            }
            updated_sr.set("RoleMap", rm);
        }

        edit.set(struct_root_ref, updated_sr);
        Ok(Some(struct_root_ref))
    }
}

fn build_table_attributes(attrs: &StructureAttributes) -> Option<Object> {
    let has_table = attrs.table_scope.is_some()
        || attrs.row_span.is_some_and(|n| n > 1)
        || attrs.col_span.is_some_and(|n| n > 1)
        || !attrs.headers.is_empty()
        || attrs.table_summary.is_some();
    if !has_table {
        return None;
    }
    let mut dict = Dict::new();
    dict.set("O", Object::name("Table"));
    if let Some(scope) = attrs.table_scope {
        dict.set("Scope", Object::name(scope.pdf_name()));
    }
    if let Some(rows) = attrs.row_span.filter(|&n| n > 1) {
        dict.set("RowSpan", int(rows as usize));
    }
    if let Some(cols) = attrs.col_span.filter(|&n| n > 1) {
        dict.set("ColSpan", int(cols as usize));
    }
    if !attrs.headers.is_empty() {
        let headers: Vec<Object> = attrs
            .headers
            .iter()
            .map(|h| Object::String(PdfString::new(h.as_bytes())))
            .collect();
        dict.set("Headers", headers);
    }
    if let Some(summary) = &attrs.table_summary {
        dict.set("Summary", PdfString::from_text(summary));
    }
    Some(dict.into())
}

fn heading_level(role: Option<StructureRole>) -> Option<u8> {
    match role? {
        StructureRole::H1 => Some(1),
        StructureRole::H2 => Some(2),
        StructureRole::H3 => Some(3),
        StructureRole::H4 => Some(4),
        StructureRole::H5 => Some(5),
        StructureRole::H6 => Some(6),
        _ => None,
    }
}
