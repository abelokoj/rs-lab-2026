//! Logical structure tree editing and heuristic auto-tagging for untagged PDFs
//! (ISO 32000-2, clauses 14.6 to 14.8; `PDF/UA`).
//!
//! - [`TagEditor`] loads an existing `/StructTreeRoot` (or initializes a new `Document` root),
//!   exposes safe tree manipulation (`set_role`, `set_alt_text`, `set_actual_text`, `set_lang`,
//!   `add_child`, `remove_node`, `reorder_children`), and commits valid `/StructTreeRoot`,
//!   `/RoleMap`, `/ParentTree`, and `/MarkInfo << /Marked true >>` structures back into a [`File`].
//! - [`auto_tag_pdf`] inspects page content operators (text sizes, vertical gaps, bullet prefixes,
//!   images, and vector artwork) to wrap untagged page content in marked-content sequences
//!   (`BDC`/`EMC` with `/MCID`) and construct a logical structure tree (`Document` ->
//!   `H1`/`H2`/`H3`/`P`/`L`/`LI`/`Figure`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_core::Matrix;
use rupdf_display::StructureRole;

use super::error::InteractiveError;
use super::read;
use crate::content::{Operation, OperationParser, Properties, TextItem, write_operations};
use crate::syntax::{
    Dict, Edit, File, Name, ObjRef, Object, PdfString, Stream, decode_pdf_doc, write_number_tree,
};

/// Maximum structure elements visited when reading an existing `/StructTreeRoot`.
const MAX_TREE_NODES: usize = 100_000;

/// Maximum nesting depth when reading an existing `/StructTreeRoot`.
const MAX_TREE_DEPTH: usize = 256;

/// Compression level for rewritten page content streams.
const FLATE_LEVEL: u8 = 6;

/// Handle identifying a [`TagNode`] inside a [`TagEditor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TagNodeId(pub usize);

/// One logical structure element inside [`TagEditor`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TagNode {
    /// Arena identifier of this node.
    pub id: TagNodeId,
    /// Structure type (`/S`), such as `"Document"`, `"H1"`, `"P"`, `"L"`, `"LI"`, or `"Figure"`.
    pub role: String,
    /// Optional human-readable title (`/T`).
    pub title: Option<String>,
    /// Optional alternate description (`/Alt`).
    pub alt: Option<String>,
    /// Optional replacement text (`/ActualText`).
    pub actual_text: Option<String>,
    /// Optional `BCP 47` language override (`/Lang`).
    pub lang: Option<String>,
    /// Zero-based page index (`/Pg`) associated with this element's marked content, if any.
    pub page_index: Option<usize>,
    /// Marked-content identifiers (`/MCID`) directly owned by this element on [`Self::page_index`].
    pub mcids: Vec<i64>,
    /// Ordered child structure elements.
    pub children: Vec<TagNodeId>,
}

/// Editable in-memory representation of a PDF document's `/StructTreeRoot`.
#[derive(Debug, Clone)]
pub struct TagEditor {
    nodes: Vec<Option<TagNode>>,
    parents: Vec<Option<TagNodeId>>,
    root: TagNodeId,
    role_map: BTreeMap<String, String>,
    document_lang: Option<String>,
}

impl TagEditor {
    /// Loads the existing `/StructTreeRoot` from `file`, or initializes an empty `Document` root
    /// when the file is untagged.
    #[must_use]
    pub fn load(file: &File) -> Self {
        let mut editor = Self::new_empty();
        let catalog = file.root();
        editor.document_lang = read::text(file, &catalog, "Lang");

        let struct_root_obj = file.get(&catalog, "StructTreeRoot");
        let Some(struct_root) = struct_root_obj.as_dict() else {
            return editor;
        };

        if let Some(rm) = file.get(struct_root, "RoleMap").as_dict() {
            for (k, v) in rm.iter() {
                if let Some(target) = file.resolve(v).as_name() {
                    editor
                        .role_map
                        .insert(k.to_text().into_owned(), target.to_text().into_owned());
                }
            }
        }

        let mut page_obj_to_idx: HashMap<u32, usize> = HashMap::new();
        for idx in 0..file.page_count() {
            if let Ok(page) = file.page(idx)
                && let Some(id) = page.id()
            {
                page_obj_to_idx.insert(id.number, idx);
            }
        }

        let Some(root_k) = struct_root.get("K") else {
            return editor;
        };

        let mut visited: HashSet<u32> = HashSet::new();
        let mut loaded_roots = Vec::new();
        load_k_entries(
            file,
            root_k,
            None,
            &page_obj_to_idx,
            &mut visited,
            0,
            &mut editor,
            &mut loaded_roots,
        );

        if loaded_roots.len() == 1 {
            let single = loaded_roots[0];
            // Replace synthetic root with the single top-level structure element.
            editor.nodes[editor.root.0] = None;
            editor.parents[single.0] = None;
            editor.root = single;
        } else if !loaded_roots.is_empty() {
            for child in loaded_roots {
                editor.parents[child.0] = Some(editor.root);
                if let Some(root_node) = editor.nodes[editor.root.0].as_mut() {
                    root_node.children.push(child);
                }
            }
        }

        editor
    }

    /// Creates a new [`TagEditor`] containing a single empty `Document` root node.
    #[must_use]
    pub fn new_empty() -> Self {
        let root = TagNodeId(0);
        let root_node = TagNode {
            id: root,
            role: "Document".to_owned(),
            title: None,
            alt: None,
            actual_text: None,
            lang: None,
            page_index: None,
            mcids: Vec::new(),
            children: Vec::new(),
        };
        Self {
            nodes: vec![Some(root_node)],
            parents: vec![None],
            root,
            role_map: BTreeMap::new(),
            document_lang: None,
        }
    }

    /// Returns the identifier of the root structure element.
    #[must_use]
    pub const fn root(&self) -> TagNodeId {
        self.root
    }

    /// Returns a shared reference to the node identified by `id`, if present.
    #[must_use]
    pub fn node(&self, id: TagNodeId) -> Option<&TagNode> {
        self.nodes.get(id.0)?.as_ref()
    }

    /// Returns the custom role mapping table (`/RoleMap`).
    #[must_use]
    pub const fn role_map(&self) -> &BTreeMap<String, String> {
        &self.role_map
    }

    /// Adds or updates a `/RoleMap` entry mapping `custom_role` to `standard_role`.
    pub fn set_role_mapping(
        &mut self,
        custom_role: impl Into<String>,
        standard_role: impl Into<String>,
    ) {
        self.role_map
            .insert(custom_role.into(), standard_role.into());
    }

    /// Sets the document-level `/Catalog /Lang` tag written on [`Self::commit`].
    pub fn set_document_lang(&mut self, lang: Option<String>) {
        self.document_lang = lang;
    }

    /// Sets the structure type (`/S`) of `id`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `id` does not exist or `role` is empty.
    pub fn set_role(
        &mut self,
        id: TagNodeId,
        role: impl Into<String>,
    ) -> Result<(), InteractiveError> {
        let role = role.into();
        if role.trim().is_empty() {
            return Err(InteractiveError::InvalidData("tag role must not be empty"));
        }
        let node = self.node_mut(id)?;
        node.role = role;
        Ok(())
    }

    /// Sets or clears `/T` (title) on `id`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `id` does not exist.
    pub fn set_title(
        &mut self,
        id: TagNodeId,
        title: Option<String>,
    ) -> Result<(), InteractiveError> {
        self.node_mut(id)?.title = title;
        Ok(())
    }

    /// Sets or clears `/Alt` (alternate description) on `id`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `id` does not exist.
    pub fn set_alt_text(
        &mut self,
        id: TagNodeId,
        alt: Option<String>,
    ) -> Result<(), InteractiveError> {
        self.node_mut(id)?.alt = alt;
        Ok(())
    }

    /// Sets or clears `/ActualText` (replacement text) on `id`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `id` does not exist.
    pub fn set_actual_text(
        &mut self,
        id: TagNodeId,
        actual_text: Option<String>,
    ) -> Result<(), InteractiveError> {
        self.node_mut(id)?.actual_text = actual_text;
        Ok(())
    }

    /// Sets or clears `/Lang` (`BCP 47` language tag) on `id`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `id` does not exist.
    pub fn set_lang(
        &mut self,
        id: TagNodeId,
        lang: Option<String>,
    ) -> Result<(), InteractiveError> {
        self.node_mut(id)?.lang = lang;
        Ok(())
    }

    /// Sets the page index and marked-content IDs owned by `id`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `id` does not exist.
    pub fn set_page_mcids(
        &mut self,
        id: TagNodeId,
        page_index: Option<usize>,
        mcids: Vec<i64>,
    ) -> Result<(), InteractiveError> {
        let node = self.node_mut(id)?;
        node.page_index = page_index;
        node.mcids = mcids;
        Ok(())
    }

    /// Appends a new child node with `role` under `parent` and returns its [`TagNodeId`].
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `parent` does not exist or `role` is empty.
    pub fn add_child(
        &mut self,
        parent: TagNodeId,
        role: impl Into<String>,
    ) -> Result<TagNodeId, InteractiveError> {
        let role = role.into();
        if role.trim().is_empty() {
            return Err(InteractiveError::InvalidData("tag role must not be empty"));
        }
        if self.node(parent).is_none() {
            return Err(InteractiveError::InvalidData("parent tag node not found"));
        }
        let id = self.alloc_node(role, Some(parent));
        if let Some(parent_node) = self.nodes[parent.0].as_mut() {
            parent_node.children.push(id);
        }
        Ok(id)
    }

    /// Removes `id` and its entire subtree from the structure tree.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `id` is the root node or does not exist.
    pub fn remove_node(&mut self, id: TagNodeId) -> Result<(), InteractiveError> {
        if id == self.root {
            return Err(InteractiveError::InvalidData(
                "cannot remove the root structure element",
            ));
        }
        if self.node(id).is_none() {
            return Err(InteractiveError::InvalidData("tag node not found"));
        }
        if let Some(parent_id) = self.parents.get(id.0).copied().flatten()
            && let Some(parent) = self.nodes.get_mut(parent_id.0).and_then(Option::as_mut)
        {
            parent.children.retain(|&c| c != id);
        }
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if let Some(node) = self.nodes.get_mut(cur.0).and_then(Option::take) {
                self.parents[cur.0] = None;
                stack.extend(node.children);
            }
        }
        Ok(())
    }

    /// Reorders the direct children of `parent` according to `new_order`.
    ///
    /// `new_order` must be an exact permutation of `parent`'s current child list.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::InvalidData`] if `parent` does not exist or `new_order` is not
    /// an exact permutation of its children.
    pub fn reorder_children(
        &mut self,
        parent: TagNodeId,
        new_order: &[TagNodeId],
    ) -> Result<(), InteractiveError> {
        let node = self.node_mut(parent)?;
        if node.children.len() != new_order.len() {
            return Err(InteractiveError::InvalidData(
                "new_order length must match current children count",
            ));
        }
        let existing: HashSet<TagNodeId> = node.children.iter().copied().collect();
        let incoming: HashSet<TagNodeId> = new_order.iter().copied().collect();
        if existing != incoming {
            return Err(InteractiveError::InvalidData(
                "new_order must be an exact permutation of parent's children",
            ));
        }
        node.children = new_order.to_vec();
        Ok(())
    }

    /// Returns all live nodes in pre-order traversal along with their tree depth (root = 0).
    #[must_use]
    pub fn preorder(&self) -> Vec<(usize, &TagNode)> {
        let mut out = Vec::new();
        let mut stack = vec![(0_usize, self.root)];
        let mut seen = HashSet::new();
        while let Some((depth, id)) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(node) = self.node(id) else {
                continue;
            };
            out.push((depth, node));
            for &child in node.children.iter().rev() {
                stack.push((depth + 1, child));
            }
        }
        out
    }

    /// Formats the structure tree as an indented plain-text outline for inspection.
    #[must_use]
    pub fn dump_tree(&self) -> String {
        let mut out = String::new();
        for (depth, node) in self.preorder() {
            for _ in 0..depth {
                out.push_str("  ");
            }
            let _ = write!(out, "#{} <{}>", node.id.0, node.role);
            if let Some(pg) = node.page_index {
                let _ = write!(out, " page={}", pg + 1);
            }
            if !node.mcids.is_empty() {
                let _ = write!(out, " mcids={:?}", node.mcids);
            }
            if let Some(alt) = &node.alt {
                let _ = write!(out, " alt={alt:?}");
            }
            if let Some(actual) = &node.actual_text {
                let _ = write!(out, " actual={actual:?}");
            }
            if let Some(lang) = &node.lang {
                let _ = write!(out, " lang={lang:?}");
            }
            out.push('\n');
        }
        out
    }

    /// Writes this structure tree into `file` as `/StructTreeRoot`, `/RoleMap`, `/ParentTree`,
    /// per-page `/StructParents`, and `/MarkInfo << /Marked true >>`.
    ///
    /// # Errors
    ///
    /// Returns [`InteractiveError::Syntax`] if a referenced page is out of range or cannot be
    /// updated.
    pub fn commit(&self, file: &File) -> Result<File, InteractiveError> {
        let mut edit = Edit::new(file);
        let page_count = file.page_count();
        let mut page_refs: Vec<Option<ObjRef>> = Vec::with_capacity(page_count);
        for idx in 0..page_count {
            let page = file.page(idx)?;
            page_refs.push(page.id());
        }

        let order = self.preorder();
        let struct_root_ref = edit.allocate();

        let mut id_to_ref: HashMap<TagNodeId, ObjRef> = HashMap::with_capacity(order.len());
        for (_, node) in &order {
            id_to_ref.insert(node.id, edit.allocate());
        }

        // Map page_index -> (struct_parents_key, Vec<Option<ObjRef>> indexed by MCID).
        let mut page_mcid_parents: BTreeMap<usize, BTreeMap<i64, ObjRef>> = BTreeMap::new();
        let mut auto_role_map = self.role_map.clone();

        for (_, node) in &order {
            let elem_ref = id_to_ref[&node.id];
            if StructureRole::from_name(&node.role).is_none()
                && !auto_role_map.contains_key(&node.role)
            {
                auto_role_map.insert(node.role.clone(), "Span".to_owned());
            }

            let parent_ref = self
                .parents
                .get(node.id.0)
                .copied()
                .flatten()
                .and_then(|pid| id_to_ref.get(&pid).copied())
                .unwrap_or(struct_root_ref);

            let mut dict = Dict::new();
            dict.set("Type", Object::name("StructElem"));
            dict.set("S", Object::name(&node.role));
            dict.set("P", parent_ref);

            let node_page_ref = node
                .page_index
                .and_then(|pg| page_refs.get(pg).copied().flatten());
            if let Some(pg_ref) = node_page_ref {
                dict.set("Pg", pg_ref);
            }
            if let Some(title) = &node.title {
                dict.set("T", PdfString::from_text(title));
            }
            if let Some(alt) = &node.alt {
                dict.set("Alt", PdfString::from_text(alt));
            }
            if let Some(actual) = &node.actual_text {
                dict.set("ActualText", PdfString::from_text(actual));
            }
            if let Some(lang) = &node.lang {
                dict.set("Lang", PdfString::from_text(lang));
            }

            let mut kids: Vec<Object> = Vec::with_capacity(node.mcids.len() + node.children.len());
            for &mcid in &node.mcids {
                kids.push(Object::Int(mcid));
                if let Some(pg_idx) = node.page_index {
                    page_mcid_parents
                        .entry(pg_idx)
                        .or_default()
                        .insert(mcid, elem_ref);
                }
            }
            for &child_id in &node.children {
                if let Some(&child_ref) = id_to_ref.get(&child_id) {
                    kids.push(Object::Reference(child_ref));
                }
            }
            if kids.len() == 1 {
                dict.set("K", kids.remove(0));
            } else if !kids.is_empty() {
                dict.set("K", kids);
            }
            edit.set(elem_ref, dict);
        }

        // Build /ParentTree and assign /StructParents on every page with tagged MCIDs.
        let mut parent_tree_entries: Vec<(i64, Object)> = Vec::new();
        let mut next_parent_key = 0_i64;
        for (pg_idx, mcid_map) in page_mcid_parents {
            let max_mcid = mcid_map
                .keys()
                .copied()
                .filter(|&m| m >= 0)
                .max()
                .unwrap_or(-1);
            let slot_count = usize::try_from(max_mcid + 1).unwrap_or(0);
            let mut arr = vec![Object::Null; slot_count];
            for (mcid, elem_ref) in mcid_map {
                if let Ok(slot) = usize::try_from(mcid)
                    && slot < arr.len()
                {
                    arr[slot] = Object::Reference(elem_ref);
                }
            }
            let key = next_parent_key;
            next_parent_key += 1;
            let arr_ref = edit.add(arr);
            parent_tree_entries.push((key, Object::Reference(arr_ref)));

            if let Some(Some(page_id)) = page_refs.get(pg_idx) {
                edit.update_dict(*page_id, |page_dict| {
                    page_dict.set("StructParents", key);
                    if !page_dict.contains_key("Tabs") {
                        page_dict.set("Tabs", Object::name("S"));
                    }
                })?;
            }
        }

        let parent_tree_obj = write_number_tree(&mut edit, parent_tree_entries);
        let parent_tree_ref = match parent_tree_obj {
            Object::Reference(r) => r,
            other => edit.add(other),
        };

        let mut sr = Dict::new();
        sr.set("Type", Object::name("StructTreeRoot"));
        if let Some(&root_elem_ref) = id_to_ref.get(&self.root) {
            sr.set("K", root_elem_ref);
        }
        sr.set("ParentTree", parent_tree_ref);
        sr.set("ParentTreeNextKey", next_parent_key);
        if !auto_role_map.is_empty() {
            let mut rm = Dict::new();
            for (custom, std_name) in &auto_role_map {
                rm.insert(Name::new(custom), Object::name(std_name));
            }
            sr.set("RoleMap", rm);
        }
        edit.set(struct_root_ref, sr);

        let mut mark_info = Dict::new();
        mark_info.set("Marked", true);
        edit.update_root(|root| {
            root.set("StructTreeRoot", struct_root_ref);
            root.set("MarkInfo", mark_info);
            if let Some(lang) = &self.document_lang
                && !lang.trim().is_empty()
            {
                root.set("Lang", PdfString::from_text(lang.trim()));
            }
        });

        Ok(edit.commit())
    }

    fn alloc_node(&mut self, role: String, parent: Option<TagNodeId>) -> TagNodeId {
        let id = TagNodeId(self.nodes.len());
        self.nodes.push(Some(TagNode {
            id,
            role,
            title: None,
            alt: None,
            actual_text: None,
            lang: None,
            page_index: None,
            mcids: Vec::new(),
            children: Vec::new(),
        }));
        self.parents.push(parent);
        id
    }

    fn node_mut(&mut self, id: TagNodeId) -> Result<&mut TagNode, InteractiveError> {
        self.nodes
            .get_mut(id.0)
            .and_then(Option::as_mut)
            .ok_or(InteractiveError::InvalidData("tag node not found"))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive structure loader passes shared read-only maps and cycle tracker"
)]
fn load_k_entries(
    file: &File,
    item: &Object,
    parent: Option<TagNodeId>,
    page_obj_to_idx: &HashMap<u32, usize>,
    visited: &mut HashSet<u32>,
    depth: usize,
    editor: &mut TagEditor,
    out_children: &mut Vec<TagNodeId>,
) {
    if depth >= MAX_TREE_DEPTH || editor.nodes.len() >= MAX_TREE_NODES {
        return;
    }
    if let Some(obj_ref) = item.as_reference()
        && !visited.insert(obj_ref.number)
    {
        return;
    }
    match file.resolve(item) {
        Object::Array(items) => {
            for kid in items.iter() {
                load_k_entries(
                    file,
                    kid,
                    parent,
                    page_obj_to_idx,
                    visited,
                    depth + 1,
                    editor,
                    out_children,
                );
            }
        }
        Object::Dict(dict) => {
            let obj_type = read::name_text(file, &dict, "Type");
            if matches!(obj_type.as_deref(), Some("MCR" | "OBJR")) {
                if obj_type.as_deref() == Some("MCR")
                    && let Some(parent_id) = parent
                    && let Some(mcid) = file.get(&dict, "MCID").as_int()
                {
                    let pg_idx = dict
                        .get("Pg")
                        .and_then(Object::as_reference)
                        .and_then(|r| page_obj_to_idx.get(&r.number).copied());
                    if let Some(pnode) = editor.nodes[parent_id.0].as_mut() {
                        if pnode.page_index.is_none() {
                            pnode.page_index = pg_idx;
                        }
                        pnode.mcids.push(mcid);
                    }
                }
                return;
            }
            let Some(role) = read::name_text(file, &dict, "S") else {
                return;
            };
            let id = editor.alloc_node(role, parent);
            let page_index = dict
                .get("Pg")
                .and_then(Object::as_reference)
                .and_then(|r| page_obj_to_idx.get(&r.number).copied());
            if let Some(node) = editor.nodes[id.0].as_mut() {
                node.title = read::text(file, &dict, "T");
                node.alt = read::text(file, &dict, "Alt");
                node.actual_text = read::text(file, &dict, "ActualText");
                node.lang = read::text(file, &dict, "Lang");
                node.page_index = page_index;
            }
            out_children.push(id);

            if let Some(k) = dict.get("K") {
                let mut child_ids = Vec::new();
                load_k_entries(
                    file,
                    k,
                    Some(id),
                    page_obj_to_idx,
                    visited,
                    depth + 1,
                    editor,
                    &mut child_ids,
                );
                if let Some(node) = editor.nodes[id.0].as_mut() {
                    node.children.extend(child_ids);
                }
            }
        }
        Object::Int(mcid) => {
            if let Some(parent_id) = parent
                && let Some(pnode) = editor.nodes[parent_id.0].as_mut()
            {
                pnode.mcids.push(mcid);
            }
        }
        _ => {}
    }
}

// =========================================================================
// Heuristic Auto-Tagger (E-50)
// =========================================================================

/// Whether [`auto_tag_pdf`] replaces an existing `/StructTreeRoot` or preserves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TagOverwritePolicy {
    /// Leave documents that already have a valid `/StructTreeRoot` untouched.
    #[default]
    PreserveExisting,
    /// Rebuild page marked content and `/StructTreeRoot` even if tags already exist.
    ReplaceExisting,
}

/// Heuristic thresholds and defaults for [`auto_tag_pdf`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct AutoTagOptions {
    /// Optional `BCP 47` language tag written to `/Catalog /Lang` when absent.
    pub language: Option<String>,
    /// Minimum ratio of text size to median body size classified as `H1` (default `1.6`).
    pub h1_ratio: f32,
    /// Minimum ratio of text size to median body size classified as `H2` (default `1.35`).
    pub h2_ratio: f32,
    /// Minimum ratio of text size to median body size classified as `H3` (default `1.15`).
    pub h3_ratio: f32,
    /// Default `/Alt` description assigned to detected `Figure` elements.
    pub default_figure_alt: String,
    /// Whether to overwrite an existing structure tree.
    pub overwrite: TagOverwritePolicy,
}

impl Default for AutoTagOptions {
    fn default() -> Self {
        Self {
            language: None,
            h1_ratio: 1.6,
            h2_ratio: 1.35,
            h3_ratio: 1.15,
            default_figure_alt: "Figure".to_owned(),
            overwrite: TagOverwritePolicy::PreserveExisting,
        }
    }
}

/// Summary of structure tags generated by [`auto_tag_pdf`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct AutoTagReport {
    /// Number of pages whose content streams were tagged.
    pub pages_tagged: usize,
    /// Number of heading elements (`H1`, `H2`, `H3`) created.
    pub headings: usize,
    /// Number of paragraph elements (`P`) created.
    pub paragraphs: usize,
    /// Number of list containers (`L`) created.
    pub lists: usize,
    /// Number of list item elements (`LI`) created.
    pub list_items: usize,
    /// Number of figure elements (`Figure`) created.
    pub figures: usize,
    /// Total marked-content IDs (`/MCID`) inserted across all pages.
    pub total_mcids: usize,
    /// `true` when the document was already tagged and [`TagOverwritePolicy::PreserveExisting`]
    /// skipped modification.
    pub skipped_already_tagged: bool,
}

/// Automatically tags an untagged PDF using layout heuristics (font size ratios for `H1`/`H2`/`H3`,
/// bullet/numbered prefix detection for `L`/`LI`, text runs for `P`, and images or vector graphics
/// for `Figure`).
///
/// Wraps page content operators in `/<Tag> << /MCID n >> BDC ... EMC` sequences and builds a
/// complete `/StructTreeRoot`, `/ParentTree`, and `/MarkInfo << /Marked true >>`.
///
/// # Errors
///
/// Returns [`InteractiveError::Syntax`] if any page dictionary cannot be read or updated.
pub fn auto_tag_pdf(
    file: &File,
    options: &AutoTagOptions,
) -> Result<(File, AutoTagReport), InteractiveError> {
    let root = file.root();
    let already_tagged = read::bool(file, &read::dict(file, &root, "MarkInfo"), "Marked")
        == Some(true)
        && file
            .get(&root, "StructTreeRoot")
            .as_dict()
            .is_some_and(|d| d.contains_key("K"));

    if already_tagged && options.overwrite == TagOverwritePolicy::PreserveExisting {
        return Ok((
            file.clone(),
            AutoTagReport {
                skipped_already_tagged: true,
                ..AutoTagReport::default()
            },
        ));
    }

    let page_count = file.page_count();
    let mut page_ops: Vec<Vec<Operation>> = Vec::with_capacity(page_count);
    let mut all_font_sizes: Vec<f32> = Vec::new();

    for idx in 0..page_count {
        let page = file.page(idx)?;
        let content = read_page_content(file, &page);
        let ops: Vec<Operation> = OperationParser::new(&content, 64).collect();
        collect_font_sizes(&ops, &mut all_font_sizes);
        page_ops.push(ops);
    }

    let body_size = median_font_size(&mut all_font_sizes).unwrap_or(11.0);
    let mut editor = TagEditor::new_empty();
    let doc_root = editor.root();
    let lang = options
        .language
        .clone()
        .or_else(|| read::text(file, &root, "Lang"));
    editor.set_document_lang(lang);

    let mut edit = Edit::new(file);
    let mut report = AutoTagReport::default();

    for (page_idx, ops) in page_ops.into_iter().enumerate() {
        let page = file.page(page_idx)?;
        let Some(page_id) = page.id() else {
            continue;
        };
        let image_names = collect_image_xobject_names(file, &page);
        let (tagged_ops, items) = tag_page_operations(&ops, &image_names, body_size, options);

        let mut active_list: Option<TagNodeId> = None;
        for item in &items {
            match item.kind {
                DetectedKind::ListItem => {
                    let list_id = match active_list {
                        Some(id) => id,
                        None => {
                            let id = editor.add_child(doc_root, "L")?;
                            report.lists += 1;
                            active_list = Some(id);
                            id
                        }
                    };
                    let li = editor.add_child(list_id, "LI")?;
                    editor.set_page_mcids(li, Some(page_idx), vec![item.mcid])?;
                    report.list_items += 1;
                }
                DetectedKind::Heading(level) => {
                    active_list = None;
                    let role = match level {
                        1 => "H1",
                        2 => "H2",
                        _ => "H3",
                    };
                    let node = editor.add_child(doc_root, role)?;
                    editor.set_page_mcids(node, Some(page_idx), vec![item.mcid])?;
                    report.headings += 1;
                }
                DetectedKind::Paragraph => {
                    active_list = None;
                    let node = editor.add_child(doc_root, "P")?;
                    editor.set_page_mcids(node, Some(page_idx), vec![item.mcid])?;
                    report.paragraphs += 1;
                }
                DetectedKind::Figure => {
                    active_list = None;
                    let node = editor.add_child(doc_root, "Figure")?;
                    editor.set_page_mcids(node, Some(page_idx), vec![item.mcid])?;
                    editor.set_alt_text(node, Some(options.default_figure_alt.clone()))?;
                    report.figures += 1;
                }
            }
        }
        report.total_mcids += items.len();
        report.pages_tagged += 1;

        let encoded = write_operations(&tagged_ops);
        let mut stm_dict = Dict::new();
        let compressed = encode_flate(&encoded, FLATE_LEVEL);
        let stream = if compressed.len() < encoded.len() {
            stm_dict.set("Filter", Object::name("FlateDecode"));
            Stream::new(stm_dict, compressed)
        } else {
            Stream::new(stm_dict, encoded)
        };
        let stm_ref = edit.add(stream);
        edit.update_dict(page_id, |dict| {
            dict.set("Contents", stm_ref);
        })?;
    }

    let with_content = edit.commit();
    let tagged = editor.commit(&with_content)?;
    Ok((tagged, report))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectedKind {
    Heading(u8),
    Paragraph,
    ListItem,
    Figure,
}

impl DetectedKind {
    const fn pdf_tag(self) -> &'static str {
        match self {
            Self::Heading(1) => "H1",
            Self::Heading(2) => "H2",
            Self::Heading(_) => "H3",
            Self::Paragraph => "P",
            Self::ListItem => "LI",
            Self::Figure => "Figure",
        }
    }
}

struct TaggedItem {
    kind: DetectedKind,
    mcid: i64,
}

fn tag_page_operations(
    ops: &[Operation],
    image_names: &HashSet<Name>,
    body_size: f32,
    options: &AutoTagOptions,
) -> (Vec<Operation>, Vec<TaggedItem>) {
    let mut out: Vec<Operation> = Vec::with_capacity(ops.len() + 32);
    let mut items: Vec<TaggedItem> = Vec::new();
    let mut next_mcid = 0_i64;

    let mut ctm = Matrix::IDENTITY;
    let mut ctm_stack: Vec<Matrix> = Vec::new();
    let mut font_size = body_size;
    let mut i = 0;

    while i < ops.len() {
        match &ops[i] {
            Operation::Save => {
                ctm_stack.push(ctm);
                out.push(ops[i].clone());
                i += 1;
            }
            Operation::Restore => {
                ctm = ctm_stack.pop().unwrap_or(Matrix::IDENTITY);
                out.push(ops[i].clone());
                i += 1;
            }
            Operation::Concat(m) => {
                ctm = m.concat(ctm);
                out.push(ops[i].clone());
                i += 1;
            }
            Operation::Font { size, .. } => {
                font_size = size.abs();
                out.push(ops[i].clone());
                i += 1;
            }
            // Strip any existing BDC/BMC/EMC wrappers when re-tagging.
            Operation::BeginMarked { .. } | Operation::EndMarked => {
                i += 1;
            }
            Operation::BeginText => {
                // Gather complete BT .. ET block so marked content wraps cleanly around it.
                let start = i;
                let mut end = i + 1;
                let mut local_size = font_size;
                let mut max_effective_size = 0.0_f32;
                let mut text_sample = String::new();
                let mut text_scale_y = 1.0_f32;

                while end < ops.len() {
                    match &ops[end] {
                        Operation::Font { size, .. } => {
                            local_size = size.abs();
                        }
                        Operation::TextMatrix(tm) => {
                            let s = tm.d.hypot(tm.c).max(tm.a.hypot(tm.b));
                            if s > 0.0 {
                                text_scale_y = s;
                            }
                        }
                        Operation::ShowText(s)
                        | Operation::NextLineShow(s)
                        | Operation::NextLineShowSpaced { text: s, .. } => {
                            let eff = effective_text_size(local_size, text_scale_y, ctm);
                            if eff > max_effective_size {
                                max_effective_size = eff;
                            }
                            text_sample.push_str(&decode_pdf_doc(s.as_bytes()));
                        }
                        Operation::ShowAdjusted(arr) => {
                            let eff = effective_text_size(local_size, text_scale_y, ctm);
                            if eff > max_effective_size {
                                max_effective_size = eff;
                            }
                            for ti in arr.iter() {
                                if let TextItem::Text(s) = ti {
                                    text_sample.push_str(&decode_pdf_doc(s.as_bytes()));
                                }
                            }
                        }
                        Operation::EndText => {
                            end += 1;
                            break;
                        }
                        _ => {}
                    }
                    end += 1;
                }
                font_size = local_size;

                let has_visible_text = !text_sample.trim().is_empty();
                if has_visible_text {
                    let eff_size = if max_effective_size > 0.0 {
                        max_effective_size
                    } else {
                        body_size
                    };
                    let kind = classify_text_block(&text_sample, eff_size, body_size, options);
                    let mcid = next_mcid;
                    next_mcid += 1;
                    out.push(make_bdc(kind.pdf_tag(), mcid));
                    for op in &ops[start..end] {
                        if !matches!(op, Operation::BeginMarked { .. } | Operation::EndMarked) {
                            out.push(op.clone());
                        }
                    }
                    out.push(Operation::EndMarked);
                    items.push(TaggedItem { kind, mcid });
                } else {
                    for op in &ops[start..end] {
                        if !matches!(op, Operation::BeginMarked { .. } | Operation::EndMarked) {
                            out.push(op.clone());
                        }
                    }
                }
                i = end;
            }
            Operation::XObject(name) if image_names.contains(name) => {
                let mcid = next_mcid;
                next_mcid += 1;
                out.push(make_bdc("Figure", mcid));
                out.push(ops[i].clone());
                out.push(Operation::EndMarked);
                items.push(TaggedItem {
                    kind: DetectedKind::Figure,
                    mcid,
                });
                i += 1;
            }
            Operation::InlineImage(_) => {
                let mcid = next_mcid;
                next_mcid += 1;
                out.push(make_bdc("Figure", mcid));
                out.push(ops[i].clone());
                out.push(Operation::EndMarked);
                items.push(TaggedItem {
                    kind: DetectedKind::Figure,
                    mcid,
                });
                i += 1;
            }
            op if op.builds_path() => {
                // Collect a contiguous path construction + painting sequence.
                let start = i;
                let mut end = i + 1;
                let mut paints = false;
                while end < ops.len() {
                    let cur = &ops[end];
                    if cur.builds_path() || matches!(cur, Operation::Clip(_)) {
                        end += 1;
                    } else if let Operation::PaintPath(p) = cur {
                        paints = !matches!(p, crate::content::PathPainting::Discard);
                        end += 1;
                        break;
                    } else {
                        break;
                    }
                }
                if paints {
                    let mcid = next_mcid;
                    next_mcid += 1;
                    out.push(make_bdc("Figure", mcid));
                    out.extend_from_slice(&ops[start..end]);
                    out.push(Operation::EndMarked);
                    items.push(TaggedItem {
                        kind: DetectedKind::Figure,
                        mcid,
                    });
                } else {
                    out.extend_from_slice(&ops[start..end]);
                }
                i = end;
            }
            _ => {
                out.push(ops[i].clone());
                i += 1;
            }
        }
    }

    (out, items)
}

fn make_bdc(tag: &str, mcid: i64) -> Operation {
    let mut props = Dict::new();
    props.set("MCID", mcid);
    Operation::BeginMarked {
        tag: Name::new(tag),
        properties: Some(Properties::Inline(Arc::new(props))),
    }
}

fn effective_text_size(font_size: f32, text_scale: f32, ctm: Matrix) -> f32 {
    let ctm_scale = ctm.d.hypot(ctm.c).max(ctm.a.hypot(ctm.b)).max(1e-3);
    (font_size * text_scale * ctm_scale).abs()
}

fn classify_text_block(
    text: &str,
    effective_size: f32,
    body_size: f32,
    options: &AutoTagOptions,
) -> DetectedKind {
    let trimmed = text.trim();
    if is_bullet_or_numbered_item(trimmed) {
        return DetectedKind::ListItem;
    }
    let ratio = if body_size > 0.1 {
        effective_size / body_size
    } else {
        1.0
    };
    if ratio >= options.h1_ratio {
        DetectedKind::Heading(1)
    } else if ratio >= options.h2_ratio {
        DetectedKind::Heading(2)
    } else if ratio >= options.h3_ratio {
        DetectedKind::Heading(3)
    } else {
        DetectedKind::Paragraph
    }
}

fn is_bullet_or_numbered_item(trimmed: &str) -> bool {
    if trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("\u{2022}")
        || trimmed.starts_with("\u{2023}")
        || trimmed.starts_with("\u{25E6}")
        || trimmed.starts_with("\u{2043}")
    {
        return true;
    }
    // Check numbered prefix like "1. " or "12) ".
    let digits_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits_len) {
        let rest = &trimmed[digits_len..];
        if rest.starts_with(". ") || rest.starts_with(") ") {
            return true;
        }
    }
    false
}

fn collect_font_sizes(ops: &[Operation], sizes: &mut Vec<f32>) {
    let mut ctm = Matrix::IDENTITY;
    let mut ctm_stack: Vec<Matrix> = Vec::new();
    let mut current_size = 0.0_f32;
    let mut text_scale = 1.0_f32;
    for op in ops {
        match op {
            Operation::Save => ctm_stack.push(ctm),
            Operation::Restore => ctm = ctm_stack.pop().unwrap_or(Matrix::IDENTITY),
            Operation::Concat(m) => ctm = m.concat(ctm),
            Operation::BeginText => text_scale = 1.0,
            Operation::Font { size, .. } => current_size = size.abs(),
            Operation::TextMatrix(tm) => {
                let s = tm.d.hypot(tm.c).max(tm.a.hypot(tm.b));
                if s > 0.0 {
                    text_scale = s;
                }
            }
            Operation::ShowText(_)
            | Operation::ShowAdjusted(_)
            | Operation::NextLineShow(_)
            | Operation::NextLineShowSpaced { .. } => {
                let eff = effective_text_size(current_size, text_scale, ctm);
                if eff > 0.5 && eff.is_finite() {
                    sizes.push(eff);
                }
            }
            _ => {}
        }
    }
}

fn median_font_size(sizes: &mut [f32]) -> Option<f32> {
    if sizes.is_empty() {
        return None;
    }
    sizes.sort_by(|a, b| a.total_cmp(b));
    Some(sizes[sizes.len() / 2])
}

fn read_page_content(file: &File, page: &crate::syntax::Page) -> Vec<u8> {
    let contents = file.get(page.dict(), "Contents");
    let parts = match &contents {
        Object::Array(arr) => arr.as_slice(),
        single => std::slice::from_ref(single),
    };
    let mut out = Vec::new();
    for part in parts {
        if let Object::Stream(stream) = file.resolve(part) {
            out.extend_from_slice(&file.stream_bytes(&stream).data);
            out.push(b'\n');
        }
    }
    out
}

fn collect_image_xobject_names(file: &File, page: &crate::syntax::Page) -> HashSet<Name> {
    let mut names = HashSet::new();
    let Some(res_obj) = page.attribute("Resources") else {
        return names;
    };
    let Some(res) = file.resolve(res_obj).as_dict().cloned() else {
        return names;
    };
    if let Some(xobjs) = file.get(&res, "XObject").as_dict() {
        for (name, val) in xobjs.iter() {
            if let Object::Stream(stream) = file.resolve(val)
                && file
                    .get(&stream.dict, "Subtype")
                    .as_name()
                    .is_some_and(|s| *s == "Image")
            {
                names.insert(name.clone());
            }
        }
    }
    names
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<TagNodeId>();
    assert_shared::<TagNode>();
    assert_shared::<TagEditor>();
    assert_shared::<TagOverwritePolicy>();
    assert_shared::<AutoTagOptions>();
    assert_shared::<AutoTagReport>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::OpenOptions;

    fn make_untagged_pdf(content: &str) -> File {
        let raw = format!(
            "%PDF-1.7\n\
             1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
             2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >> endobj\n\
             3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n\
             4 0 obj << /Length {} >>\nstream\n{content}\nendstream\nendobj\n\
             5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n\
             trailer << /Root 1 0 R >>\nstartxref\n0\n%%EOF\n",
            content.len()
        );
        File::open(Arc::from(raw.into_bytes()), &OpenOptions::default()).expect("opens")
    }

    #[test]
    fn auto_tag_classifies_headings_paragraphs_lists_and_figures() {
        let content = "\
BT /F1 24 Tf 72 720 Td (Annual Report) Tj ET
BT /F1 12 Tf 72 680 Td (First body paragraph line.) Tj ET
BT /F1 12 Tf 72 660 Td (Second body paragraph line.) Tj ET
BT /F1 12 Tf 72 640 Td (- Bullet item one) Tj ET
BT /F1 12 Tf 72 620 Td (- Bullet item two) Tj ET
10 10 80 40 re f";
        let file = make_untagged_pdf(content);

        let opts = AutoTagOptions {
            language: Some("en-US".to_owned()),
            ..Default::default()
        };
        let (tagged, report) = auto_tag_pdf(&file, &opts).expect("auto-tags");

        assert_eq!(report.pages_tagged, 1);
        assert_eq!(report.headings, 1);
        assert_eq!(report.paragraphs, 2);
        assert_eq!(report.lists, 1);
        assert_eq!(report.list_items, 2);
        assert_eq!(report.figures, 1);
        assert_eq!(report.total_mcids, 6);

        let root = tagged.root();
        assert_eq!(
            tagged
                .get(&root, "MarkInfo")
                .as_dict()
                .and_then(|d| tagged.get(d, "Marked").as_bool()),
            Some(true)
        );
        assert!(tagged.get(&root, "StructTreeRoot").as_dict().is_some());

        // Round-trip through TagEditor::load, edit alt text, reorder, and commit.
        let mut editor = TagEditor::load(&tagged);
        let root_id = editor.root();
        let children = editor.node(root_id).expect("root").children.clone();
        assert_eq!(children.len(), 5); // H1, P, P, L, Figure
        assert_eq!(editor.node(children[0]).expect("h1").role, "H1");
        assert_eq!(editor.node(children[3]).expect("list").role, "L");
        assert_eq!(editor.node(children[4]).expect("fig").role, "Figure");

        editor
            .set_alt_text(children[4], Some("Revenue Chart".to_owned()))
            .expect("sets alt");
        editor.set_role(children[0], "Title").expect("changes role");
        let mut reversed = children.clone();
        reversed.reverse();
        editor
            .reorder_children(root_id, &reversed)
            .expect("reorders");

        let recommitted = editor.commit(&tagged).expect("commits");
        let reloaded = TagEditor::load(&recommitted);
        let reloaded_children = reloaded
            .node(reloaded.root())
            .expect("root")
            .children
            .clone();
        assert_eq!(reloaded_children.len(), 5);
        assert_eq!(
            reloaded
                .node(reloaded_children[0])
                .expect("fig")
                .alt
                .as_deref(),
            Some("Revenue Chart")
        );
        assert_eq!(
            reloaded.node(reloaded_children[4]).expect("title").role,
            "Title"
        );
    }

    #[test]
    fn tag_editor_add_and_remove_nodes() {
        let file = make_untagged_pdf("BT /F1 12 Tf 10 10 Td (Hi) Tj ET");
        let mut editor = TagEditor::load(&file);
        let root = editor.root();
        let sect = editor.add_child(root, "Sect").expect("adds Sect");
        let p = editor.add_child(sect, "P").expect("adds P");
        editor.set_lang(p, Some("fr-FR".to_owned())).expect("lang");
        editor
            .set_actual_text(p, Some("Bonjour".to_owned()))
            .expect("actual");

        let saved = editor.commit(&file).expect("commits");
        let mut reloaded = TagEditor::load(&saved);
        assert!(reloaded.dump_tree().contains("<Sect>"));
        assert!(reloaded.dump_tree().contains("Bonjour"));

        let sect_id = reloaded.node(reloaded.root()).expect("root").children[0];
        reloaded.remove_node(sect_id).expect("removes subtree");
        assert!(
            reloaded
                .node(reloaded.root())
                .expect("root")
                .children
                .is_empty()
        );
    }
}
