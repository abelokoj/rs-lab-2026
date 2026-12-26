//! Copying objects and pages from one file into another.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use super::edit::Edit;
use super::error::SyntaxError;
use super::file::File;
use super::object::{Dict, ObjRef, Object, Stream};
use super::serialize::MAX_WRITE_DEPTH;
use super::string::PdfString;
use super::trees::{LabelRange, LabelStyle, read_name_tree, write_name_tree};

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

    /// Merges selected `pages` from `source` into `edit` at index `at`, preserving document-level
    /// structures alongside the copied pages:
    ///
    /// - Widget `/Parent` chains and pruned `/AcroForm` field hierarchies (disambiguating root
    ///   `/T` collisions across distinct merged files without dragging in uncopied pages),
    /// - `/OCProperties` optional-content layers (`/OCGs` and `/D` configuration arrays),
    /// - `/Outlines` bookmark trees (remapping destinations to grafted pages and omitting or
    ///   neutralizing links to unselected pages),
    /// - `/PageLabels` number trees (offsetting ranges at `at` and preventing earlier numbering
    ///   styles from bleeding into unlabelled appended sources),
    /// - Named destinations (`/Names /Dests` and legacy `/Catalog /Dests`).
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::PageOutOfRange`] if any index in `pages` or `at` is out of range,
    /// and [`SyntaxError::MissingData`] if a file is partly loaded.
    pub fn merge_pages(
        &mut self,
        edit: &mut Edit,
        pages: &[usize],
        at: usize,
    ) -> Result<Vec<ObjRef>, SyntaxError> {
        let before_count = edit.file().page_index()?.entries.len();
        if at > before_count {
            return Err(SyntaxError::PageOutOfRange {
                index: at,
                count: before_count,
            });
        }
        let found: Vec<_> = pages
            .iter()
            .map(|page| self.source.page(*page))
            .collect::<Result<_, _>>()?;
        if found.is_empty() {
            return Ok(Vec::new());
        }

        let target_had_page_labels = !edit.file().get(&edit.file().root(), "PageLabels").is_null();
        let before_labels = edit.file().page_labels();

        // Allocate target page object IDs first so internal links resolve cleanly.
        let mut ids = Vec::with_capacity(found.len());
        let mut copied_page_map: HashMap<u32, ObjRef> = HashMap::new();
        let mut page_index_to_new_ref: HashMap<usize, ObjRef> = HashMap::new();
        for ((&src_idx, page), slot) in pages.iter().zip(&found).zip(0..found.len()) {
            let _ = slot;
            let reserved = page
                .id()
                .map(|id| *self.map.entry(id.number).or_insert_with(|| edit.allocate()));
            let id = reserved
                .filter(|id| !ids.contains(id) && edit.file().object(*id).is_null())
                .unwrap_or_else(|| edit.allocate());
            if let Some(src_id) = page.id() {
                copied_page_map.entry(src_id.number).or_insert(id);
            }
            page_index_to_new_ref.entry(src_idx).or_insert(id);
            ids.push(id);
        }

        let mut all_source_page_nums = HashSet::new();
        if let Ok(src_index) = self.source.page_index() {
            for entry in &src_index.entries {
                if let Some(pid) = entry.kid.as_reference() {
                    all_source_page_nums.insert(pid.number);
                }
            }
        }

        // Collect existing target named destinations and pre-plan source named destinations so
        // colliding keys can be disambiguated consistently across annotations and outlines.
        let mut target_dests = collect_named_destinations(edit.file());
        let source_raw_dests = collect_named_destinations(&self.source);
        let mut valid_src_named_dests: HashSet<Vec<u8>> = HashSet::new();
        let mut dest_rename_map: HashMap<Vec<u8>, PdfString> = HashMap::new();
        let mut pending_src_dests: Vec<(PdfString, Object)> = Vec::new();

        for (raw_bytes, (orig_key, dest_obj)) in source_raw_dests {
            if !dest_targets_selected_page(
                &self.source,
                &dest_obj,
                &copied_page_map,
                &page_index_to_new_ref,
            ) {
                continue;
            }
            valid_src_named_dests.insert(raw_bytes.clone());
            let final_key = if target_dests.contains_key(&raw_bytes) {
                let base = String::from_utf8_lossy(&raw_bytes);
                let mut suffix = 2_usize;
                let chosen = loop {
                    let candidate = format!("{base}_{suffix}");
                    if !target_dests.contains_key(candidate.as_bytes())
                        && !dest_rename_map
                            .values()
                            .any(|v| v.as_bytes() == candidate.as_bytes())
                    {
                        break PdfString::from_text(&candidate);
                    }
                    suffix += 1;
                };
                dest_rename_map.insert(raw_bytes, chosen.clone());
                chosen
            } else {
                orig_key
            };
            pending_src_dests.push((final_key, dest_obj));
        }

        // Identify copied annotations, widgets, and their ancestor AcroForm fields.
        let mut copied_annot_nums = HashSet::new();
        let mut copied_widget_nums = HashSet::new();
        let mut copied_field_nums = HashSet::new();
        let mut widget_target_page: HashMap<u32, ObjRef> = HashMap::new();

        for (page, &new_page_id) in found.iter().zip(&ids) {
            let annots = self.source.get(page.dict(), "Annots");
            for item in annots.as_array().unwrap_or_default() {
                if let Some(aid) = item.as_reference() {
                    copied_annot_nums.insert(aid.number);
                }
                let resolved = self.source.resolve(item);
                let Some(adict) = resolved.as_dict() else {
                    continue;
                };
                let is_widget = self
                    .source
                    .get(adict, "Subtype")
                    .as_name()
                    .is_some_and(|n| *n == "Widget")
                    || adict.contains_key("FT");
                if !is_widget {
                    continue;
                }
                if let Some(wid) = item.as_reference() {
                    copied_widget_nums.insert(wid.number);
                    widget_target_page.entry(wid.number).or_insert(new_page_id);
                    if adict.contains_key("FT") || adict.contains_key("T") {
                        copied_field_nums.insert(wid.number);
                    }
                }
                let mut parent = adict.get("Parent").and_then(Object::as_reference);
                let mut hops = 0_usize;
                while let Some(pid) = parent {
                    if hops >= 64 || !copied_field_nums.insert(pid.number) {
                        break;
                    }
                    hops += 1;
                    parent = self
                        .source
                        .object(pid)
                        .as_dict()
                        .and_then(|d| d.get("Parent"))
                        .and_then(Object::as_reference);
                }
            }
        }

        let plan = MergePlan {
            copied_page_map,
            page_index_to_new_ref,
            all_source_page_nums,
            copied_annot_nums,
            copied_widget_nums,
            copied_field_nums,
            widget_target_page,
            valid_src_named_dests,
            dest_rename_map,
        };

        // 1. Copy and insert selected pages.
        let mut copies = Vec::with_capacity(found.len());
        for (page, &new_page_id) in found.iter().zip(&ids) {
            let mut dict = page.to_standalone_dict();
            for key in ["Parent", "StructParents", "Tabs", "B"] {
                dict.remove(key);
            }
            let mut waiting = Vec::new();
            let translated = self.translate_merge_dict(
                edit,
                &plan,
                None,
                Some(new_page_id),
                &dict,
                &mut waiting,
                0,
            );
            self.finish_merge(edit, &plan, waiting);
            copies.push((new_page_id, translated));
        }
        edit.insert_pages_as(at, copies)?;

        // 2. Merge /AcroForm.
        self.merge_acroform(edit, &plan, pages.len() == self.source.page_count());

        // 3. Merge /OCProperties.
        self.merge_oc_properties(edit, &plan);

        // 4. Merge Named Destinations (/Names /Dests and legacy /Catalog /Dests).
        if !pending_src_dests.is_empty() {
            for (final_key, dest_obj) in pending_src_dests {
                if let Some(remapped) = self.remap_dest_object(edit, &plan, &dest_obj) {
                    target_dests.insert(final_key.as_bytes().to_vec(), (final_key, remapped));
                }
            }
            let entries: Vec<(PdfString, Object)> = target_dests.into_values().collect();
            let dests_tree = write_name_tree(edit, entries);
            let existing_names = edit
                .file()
                .get(&edit.file().root(), "Names")
                .as_dict()
                .cloned()
                .unwrap_or_default();
            let mut names_dict = existing_names;
            names_dict.set("Dests", dests_tree);
            let names_ref = edit.add(names_dict);
            edit.update_root(|root| {
                root.set("Names", names_ref);
                root.remove("Dests");
            });
        }

        // 5. Merge /Outlines.
        self.merge_outlines(edit, &plan);

        // 6. Merge /PageLabels.
        self.merge_page_labels(
            edit,
            pages,
            at,
            before_count,
            target_had_page_labels,
            &before_labels,
        );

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

    fn finish_merge(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        mut waiting: Vec<(ObjRef, Option<u32>, Object)>,
    ) {
        while let Some((dst_id, src_num, object)) = waiting.pop() {
            let copied = match &object {
                Object::Dict(dict) => self
                    .translate_merge_dict(edit, plan, src_num, None, dict, &mut waiting, 0)
                    .into(),
                Object::Stream(stream) => {
                    let mut dict = self.translate_merge_dict(
                        edit,
                        plan,
                        src_num,
                        None,
                        &stream.dict,
                        &mut waiting,
                        0,
                    );
                    dict.remove("Length");
                    Object::Stream(Arc::new(Stream {
                        dict,
                        data: stream.data.clone(),
                    }))
                }
                other => self.translate_merge(edit, plan, None, other, &mut waiting, 0),
            };
            edit.set(dst_id, copied);
        }
    }

    fn translate_merge(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        current_page: Option<ObjRef>,
        object: &Object,
        waiting: &mut Vec<(ObjRef, Option<u32>, Object)>,
        depth: usize,
    ) -> Object {
        if depth > MAX_WRITE_DEPTH {
            return Object::Null;
        }
        match object {
            Object::Reference(id) => self.translate_merge_reference(edit, plan, *id, waiting),
            Object::Array(items) => {
                let items: Vec<Object> = items
                    .iter()
                    .map(|item| {
                        self.translate_merge(edit, plan, current_page, item, waiting, depth + 1)
                    })
                    .collect();
                items.into()
            }
            Object::Dict(dict) => self
                .translate_merge_dict(edit, plan, None, current_page, dict, waiting, depth + 1)
                .into(),
            Object::Stream(stream) => {
                let mut dict = self.translate_merge_dict(
                    edit,
                    plan,
                    None,
                    current_page,
                    &stream.dict,
                    waiting,
                    depth + 1,
                );
                dict.remove("Length");
                Object::Stream(Arc::new(Stream {
                    dict,
                    data: stream.data.clone(),
                }))
            }
            other => other.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn translate_merge_dict(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        src_num: Option<u32>,
        current_page: Option<ObjRef>,
        dict: &Dict,
        waiting: &mut Vec<(ObjRef, Option<u32>, Object)>,
        depth: usize,
    ) -> Dict {
        let is_field = src_num.is_some_and(|n| plan.copied_field_nums.contains(&n));
        let subtype = self.source.get(dict, "Subtype");
        let is_widget = subtype.as_name().is_some_and(|n| *n == "Widget")
            || src_num.is_some_and(|n| plan.copied_widget_nums.contains(&n));
        let is_annotation = dict.contains_key("Subtype") && dict.contains_key("Rect");

        let mut out = Dict::new();
        for (key, value) in dict.iter() {
            let key_bytes = key.as_bytes();

            // Strip logical structure back-pointers since pages are copied without StructTreeRoot.
            if (is_annotation || is_field || is_widget) && key_bytes == b"StructParent" {
                continue;
            }

            // Handle /Parent on annotations and fields.
            if key_bytes == b"Parent" {
                if is_widget || is_field {
                    if let Some(pid) = value.as_reference()
                        && plan.copied_field_nums.contains(&pid.number)
                    {
                        let mapped = self.translate_merge_reference(edit, plan, pid, waiting);
                        out.insert(key.clone(), mapped);
                    }
                    continue;
                }
                if is_annotation {
                    if let Some(pid) = value.as_reference()
                        && plan.copied_annot_nums.contains(&pid.number)
                    {
                        let mapped = self.translate_merge_reference(edit, plan, pid, waiting);
                        out.insert(key.clone(), mapped);
                    }
                    continue;
                }
            }

            // Prune /Kids on copied AcroForm field dictionaries so uncopied sibling widgets or
            // subfields (and their uncopied pages) are never dragged in.
            if is_field && key_bytes == b"Kids" {
                let resolved_kids = self.source.resolve(value);
                if let Some(items) = resolved_kids.as_array() {
                    let kept: Vec<Object> = items
                        .iter()
                        .filter(|item| {
                            item.as_reference().is_some_and(|r| {
                                plan.copied_widget_nums.contains(&r.number)
                                    || plan.copied_field_nums.contains(&r.number)
                            })
                        })
                        .map(|item| {
                            self.translate_merge(edit, plan, current_page, item, waiting, depth + 1)
                        })
                        .collect();
                    if !kept.is_empty() || !dict.contains_key("Rect") {
                        out.insert(key.clone(), kept.into());
                    }
                }
                continue;
            }

            // Remap /P on widgets, fields, and annotations to the grafted page, stripping /P when
            // it points to an uncopied page.
            if (is_widget || is_field || is_annotation) && key_bytes == b"P" {
                if let Some(n) = src_num
                    && let Some(&target_page) = plan.widget_target_page.get(&n)
                {
                    out.insert(key.clone(), target_page.into());
                } else if let Some(p_ref) = value.as_reference()
                    && let Some(&mapped_page) = plan.copied_page_map.get(&p_ref.number)
                {
                    out.insert(key.clone(), mapped_page.into());
                } else if let Some(cur) = current_page {
                    out.insert(key.clone(), cur.into());
                }
                continue;
            }

            // Remap /Dest and /A on annotations so links to unselected pages or renamed named
            // destinations are handled cleanly.
            if is_annotation && key_bytes == b"Dest" {
                if let Some(remapped) =
                    self.remap_link_dest_value(edit, plan, value, waiting, depth + 1)
                {
                    out.insert(key.clone(), remapped);
                }
                continue;
            }
            if is_annotation && key_bytes == b"A" {
                if let Some(remapped) =
                    self.remap_action_value(edit, plan, value, waiting, depth + 1)
                {
                    out.insert(key.clone(), remapped);
                }
                continue;
            }

            let translated =
                self.translate_merge(edit, plan, current_page, value, waiting, depth + 1);
            out.insert(key.clone(), translated);
        }
        out
    }

    fn translate_merge_reference(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        id: ObjRef,
        waiting: &mut Vec<(ObjRef, Option<u32>, Object)>,
    ) -> Object {
        if let Some(&mapped_page) = plan.copied_page_map.get(&id.number) {
            return Object::Reference(mapped_page);
        }
        if plan.all_source_page_nums.contains(&id.number) {
            // Unselected page in source: do not allocate a dangling page reference.
            return Object::Null;
        }
        if let Some(&known) = self.map.get(&id.number) {
            return Object::Reference(known);
        }
        let object = self.source.object(id);
        let dict = object.as_dict();
        if object.is_null()
            || dict.is_some_and(|dict| dict.is_type("Pages") || dict.is_type("Page"))
        {
            return Object::Null;
        }
        let copy = edit.allocate();
        self.map.insert(id.number, copy);
        waiting.push((copy, Some(id.number), object));
        Object::Reference(copy)
    }

    fn remap_link_dest_value(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        value: &Object,
        waiting: &mut Vec<(ObjRef, Option<u32>, Object)>,
        depth: usize,
    ) -> Option<Object> {
        let resolved = self.source.resolve(value);
        match &resolved {
            Object::String(s) => {
                if !plan.valid_src_named_dests.contains(s.as_bytes()) {
                    return None;
                }
                let mapped_name = plan
                    .dest_rename_map
                    .get(s.as_bytes())
                    .cloned()
                    .unwrap_or_else(|| s.clone());
                Some(Object::String(mapped_name))
            }
            Object::Name(n) => {
                if !plan.valid_src_named_dests.contains(n.as_bytes()) {
                    return None;
                }
                if let Some(renamed) = plan.dest_rename_map.get(n.as_bytes()) {
                    Some(Object::String(renamed.clone()))
                } else {
                    Some(Object::Name(n.clone()))
                }
            }
            Object::Array(items) => {
                let new_page = resolve_dest_page_target(&self.source, items.first()?, plan)?;
                let mut out = Vec::with_capacity(items.len());
                out.push(Object::Reference(new_page));
                for rest in items.iter().skip(1) {
                    out.push(self.translate_merge(edit, plan, None, rest, waiting, depth + 1));
                }
                Some(out.into())
            }
            Object::Dict(d) if d.contains_key("D") => {
                let inner = d.get("D")?;
                let mapped_inner =
                    self.remap_link_dest_value(edit, plan, inner, waiting, depth + 1)?;
                let mut copy =
                    self.translate_merge_dict(edit, plan, None, None, d, waiting, depth + 1);
                copy.set("D", mapped_inner);
                Some(copy.into())
            }
            _ => None,
        }
    }

    fn remap_action_value(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        value: &Object,
        waiting: &mut Vec<(ObjRef, Option<u32>, Object)>,
        depth: usize,
    ) -> Option<Object> {
        let resolved = self.source.resolve(value);
        let dict = resolved.as_dict()?;
        let kind = self.source.get(dict, "S");
        if kind.as_name().is_some_and(|n| *n == "GoTo") {
            let d_val = dict.get("D")?;
            let mapped_d = self.remap_link_dest_value(edit, plan, d_val, waiting, depth + 1)?;
            let mut out =
                self.translate_merge_dict(edit, plan, None, None, dict, waiting, depth + 1);
            out.set("D", mapped_d);
            return Some(out.into());
        }
        Some(self.translate_merge(edit, plan, None, value, waiting, depth + 1))
    }

    fn remap_dest_object(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        dest_obj: &Object,
    ) -> Option<Object> {
        let mut waiting = Vec::new();
        let remapped = self.remap_link_dest_value(edit, plan, dest_obj, &mut waiting, 0)?;
        self.finish_merge(edit, plan, waiting);
        Some(remapped)
    }

    fn merge_acroform(&mut self, edit: &mut Edit, plan: &MergePlan, copied_all_pages: bool) {
        let src_acro = self.source.get(&self.source.root(), "AcroForm");
        let Some(src_form) = src_acro.as_dict() else {
            return;
        };

        let src_fields_obj = self.source.get(src_form, "Fields");
        let src_fields = src_fields_obj.as_array().unwrap_or_default();

        let mut waiting = Vec::new();
        let mut incoming_roots: Vec<Object> = Vec::new();
        let mut seen_src_roots = HashSet::new();
        for item in src_fields {
            if let Some(r) = item.as_reference() {
                if !plan.copied_field_nums.contains(&r.number) || !seen_src_roots.insert(r.number) {
                    continue;
                }
                let mapped = self.translate_merge_reference(edit, plan, r, &mut waiting);
                if !mapped.is_null() {
                    incoming_roots.push(mapped);
                }
            } else if copied_all_pages {
                let mapped = self.translate_merge(edit, plan, None, item, &mut waiting, 0);
                if !mapped.is_null() {
                    incoming_roots.push(mapped);
                }
            }
        }
        self.finish_merge(edit, plan, waiting);

        if incoming_roots.is_empty() && !edit.file().root().contains_key("AcroForm") {
            return;
        }

        // Collect existing target root field /T names so collisions from another source file are
        // disambiguated while keeping shared parent groups within this source intact.
        let target_snapshot = edit.file().clone();
        let target_root = target_snapshot.root();
        let existing_form_ref = target_root.get("AcroForm").and_then(Object::as_reference);
        let mut target_form = target_snapshot
            .get(&target_root, "AcroForm")
            .as_dict()
            .cloned()
            .unwrap_or_default();
        let mut target_fields: Vec<Object> = target_snapshot
            .get(&target_form, "Fields")
            .as_array()
            .unwrap_or_default()
            .to_vec();

        let mut existing_root_names: HashSet<String> = HashSet::new();
        let mut existing_root_nums: HashSet<u32> = HashSet::new();
        for item in &target_fields {
            if let Some(r) = item.as_reference() {
                existing_root_nums.insert(r.number);
            }
            if let Some(d) = target_snapshot.resolve(item).as_dict()
                && let Some(t) = target_snapshot.get(d, "T").as_string()
            {
                let name = t.to_text();
                if !name.is_empty() {
                    existing_root_names.insert(name);
                }
            }
        }

        for incoming in incoming_roots {
            if let Some(fid) = incoming.as_reference() {
                if !existing_root_nums.insert(fid.number) {
                    continue;
                }
                let current_obj = edit.file().object(fid);
                if let Some(d) = current_obj.as_dict()
                    && let Some(t_str) = edit.file().get(d, "T").as_string()
                {
                    let base = t_str.to_text();
                    if !base.is_empty() {
                        if existing_root_names.contains(&base) {
                            let mut n = 2_usize;
                            let disambiguated = loop {
                                let candidate = format!("{base}_{n}");
                                if !existing_root_names.contains(&candidate) {
                                    break candidate;
                                }
                                n += 1;
                            };
                            existing_root_names.insert(disambiguated.clone());
                            let _ = edit.update_dict(fid, |fd| {
                                fd.set("T", PdfString::from_text(&disambiguated));
                            });
                        } else {
                            existing_root_names.insert(base);
                        }
                    }
                }
            }
            target_fields.push(incoming);
        }
        target_form.set("Fields", target_fields);

        // Merge /DR default resources dictionary without overwriting existing target entries.
        if let Some(src_dr) = self.source.get(src_form, "DR").as_dict() {
            let mut dr_waiting = Vec::new();
            let grafted_dr =
                self.translate_merge_dict(edit, plan, None, None, src_dr, &mut dr_waiting, 0);
            self.finish_merge(edit, plan, dr_waiting);

            let mut target_dr = edit
                .file()
                .get(&target_form, "DR")
                .as_dict()
                .cloned()
                .unwrap_or_default();
            for (sub_key, sub_val) in grafted_dr.iter() {
                if let Some(src_sub) = edit.file().resolve(sub_val).as_dict() {
                    let mut dst_sub = target_dr
                        .get_bytes(sub_key.as_bytes())
                        .and_then(|v| edit.file().resolve(v).as_dict().cloned())
                        .unwrap_or_default();
                    for (rk, rv) in src_sub.iter() {
                        if dst_sub.get_bytes(rk.as_bytes()).is_none() {
                            dst_sub.insert(rk.clone(), rv.clone());
                        }
                    }
                    target_dr.insert(sub_key.clone(), dst_sub.into());
                } else if target_dr.get_bytes(sub_key.as_bytes()).is_none() {
                    target_dr.insert(sub_key.clone(), sub_val.clone());
                }
            }
            if !target_dr.is_empty() {
                target_form.set("DR", target_dr);
            }
        }

        // Merge /DA and /Q when absent on target.
        if !target_form.contains_key("DA")
            && let Some(da) = src_form.get("DA")
        {
            let mut w = Vec::new();
            let v = self.translate_merge(edit, plan, None, da, &mut w, 0);
            self.finish_merge(edit, plan, w);
            target_form.set("DA", v);
        }
        if !target_form.contains_key("Q")
            && let Some(q) = src_form.get("Q")
        {
            let mut w = Vec::new();
            let v = self.translate_merge(edit, plan, None, q, &mut w, 0);
            self.finish_merge(edit, plan, w);
            target_form.set("Q", v);
        }

        // Merge /SigFlags (bitwise OR).
        let target_sig = edit
            .file()
            .get(&target_form, "SigFlags")
            .as_int()
            .unwrap_or(0);
        let src_sig = self.source.get(src_form, "SigFlags").as_int().unwrap_or(0);
        if (target_sig | src_sig) != 0 {
            target_form.set("SigFlags", target_sig | src_sig);
        }

        // Merge /NeedAppearances (logical OR).
        if self.source.get(src_form, "NeedAppearances").as_bool() == Some(true) {
            target_form.set("NeedAppearances", true);
        }

        // Merge /CO calculation order for copied fields.
        if let Some(src_co) = self.source.get(src_form, "CO").as_array() {
            let mut target_co: Vec<Object> = edit
                .file()
                .get(&target_form, "CO")
                .as_array()
                .unwrap_or_default()
                .to_vec();
            let mut seen_co: HashSet<u32> = target_co
                .iter()
                .filter_map(|o| o.as_reference().map(|r| r.number))
                .collect();
            for item in src_co {
                if let Some(r) = item.as_reference()
                    && (plan.copied_field_nums.contains(&r.number)
                        || plan.copied_widget_nums.contains(&r.number))
                    && let Some(&mapped) = self.map.get(&r.number)
                    && seen_co.insert(mapped.number)
                {
                    target_co.push(mapped.into());
                }
            }
            if !target_co.is_empty() {
                target_form.set("CO", target_co);
            }
        }

        match existing_form_ref {
            Some(form_ref) if edit.file().object(form_ref).as_dict().is_some() => {
                edit.set(form_ref, target_form);
            }
            _ => {
                let form_ref = edit.add(target_form);
                edit.update_root(|root| root.set("AcroForm", form_ref));
            }
        }
    }

    fn merge_oc_properties(&mut self, edit: &mut Edit, plan: &MergePlan) {
        let src_ocp = self.source.get(&self.source.root(), "OCProperties");
        let Some(src_ocp_dict) = src_ocp.as_dict() else {
            return;
        };

        let mut waiting = Vec::new();
        let grafted_ocp =
            self.translate_merge_dict(edit, plan, None, None, src_ocp_dict, &mut waiting, 0);
        self.finish_merge(edit, plan, waiting);

        let snap = edit.file().clone();
        let root = snap.root();
        let existing_ref = root.get("OCProperties").and_then(Object::as_reference);
        let Some(mut target_ocp) = snap.get(&root, "OCProperties").as_dict().cloned() else {
            let ocp_ref = edit.add(grafted_ocp);
            edit.update_root(|r| r.set("OCProperties", ocp_ref));
            return;
        };

        let merged_ocgs = merge_unique_ref_arrays(
            snap.get(&target_ocp, "OCGs").as_array().unwrap_or_default(),
            edit.file()
                .get(&grafted_ocp, "OCGs")
                .as_array()
                .unwrap_or_default(),
        );
        target_ocp.set("OCGs", merged_ocgs);

        if let Some(grafted_d) = edit.file().get(&grafted_ocp, "D").as_dict() {
            let mut target_d = snap
                .get(&target_ocp, "D")
                .as_dict()
                .cloned()
                .unwrap_or_default();
            if !target_d.contains_key("BaseState")
                && let Some(bs) = grafted_d.get("BaseState")
            {
                target_d.set("BaseState", bs.clone());
            }
            for key in ["ON", "OFF", "Order"] {
                let a = snap.get(&target_d, key);
                let b = edit.file().get(grafted_d, key);
                if a.as_array().is_some() || b.as_array().is_some() {
                    let merged = merge_unique_ref_arrays(
                        a.as_array().unwrap_or_default(),
                        b.as_array().unwrap_or_default(),
                    );
                    if !merged.is_empty() {
                        target_d.set(key, merged);
                    }
                }
            }
            for key in ["RBGroups", "AS"] {
                let mut combined: Vec<Object> = snap
                    .get(&target_d, key)
                    .as_array()
                    .unwrap_or_default()
                    .to_vec();
                combined.extend_from_slice(
                    edit.file()
                        .get(grafted_d, key)
                        .as_array()
                        .unwrap_or_default(),
                );
                if !combined.is_empty() {
                    target_d.set(key, combined);
                }
            }
            target_ocp.set("D", target_d);
        }

        match existing_ref {
            Some(r) if edit.file().object(r).as_dict().is_some() => {
                edit.set(r, target_ocp);
            }
            _ => {
                let r = edit.add(target_ocp);
                edit.update_root(|cat| cat.set("OCProperties", r));
            }
        }
    }

    fn merge_outlines(&mut self, edit: &mut Edit, plan: &MergePlan) {
        let src_outlines = self.source.get(&self.source.root(), "Outlines");
        let Some(src_root) = src_outlines.as_dict() else {
            return;
        };
        let Some(first) = src_root.get("First") else {
            return;
        };

        let mut visited = HashSet::new();
        let top_nodes = self.collect_outline_siblings(edit, plan, first, &mut visited, 0);
        if top_nodes.is_empty() {
            return;
        }

        let snap = edit.file().clone();
        let root = snap.root();
        let outlines_id = match root.get("Outlines").and_then(Object::as_reference) {
            Some(id) if snap.object(id).as_dict().is_some() => id,
            _ => {
                let mut fresh = Dict::new();
                fresh.set("Type", Object::name("Outlines"));
                let id = edit.add(fresh);
                edit.update_root(|cat| cat.set("Outlines", id));
                id
            }
        };

        let existing_outlines = edit
            .file()
            .object(outlines_id)
            .as_dict()
            .cloned()
            .unwrap_or_default();
        let old_first = existing_outlines
            .get("First")
            .and_then(Object::as_reference);
        let old_last = existing_outlines.get("Last").and_then(Object::as_reference);
        let old_count = edit
            .file()
            .get(&existing_outlines, "Count")
            .as_int()
            .unwrap_or(0)
            .max(0);

        let (Some(new_first), Some(new_last), added_visible) =
            write_grafted_outline_siblings(edit, &top_nodes, outlines_id, old_last)
        else {
            return;
        };

        if let Some(prev_last) = old_last {
            let _ = edit.update_dict(prev_last, |d| d.set("Next", new_first));
        }

        let mut updated_root = existing_outlines;
        updated_root.set("Type", Object::name("Outlines"));
        if old_first.is_none() {
            updated_root.set("First", new_first);
        }
        updated_root.set("Last", new_last);
        updated_root.set("Count", old_count + added_visible);
        edit.set(outlines_id, updated_root);
    }

    fn collect_outline_siblings(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        first_obj: &Object,
        visited: &mut HashSet<u32>,
        depth: usize,
    ) -> Vec<GraftedOutline> {
        if depth > 64 {
            return Vec::new();
        }
        let mut nodes = Vec::new();
        let mut current = Some(first_obj.clone());
        let mut steps = 0_usize;
        while let Some(item_obj) = current {
            if steps >= 100_000 {
                break;
            }
            steps += 1;
            if let Some(id) = item_obj.as_reference()
                && !visited.insert(id.number)
            {
                break;
            }
            let resolved = self.source.resolve(&item_obj);
            let Some(dict) = resolved.as_dict() else {
                break;
            };
            current = dict.get("Next").cloned();

            let children = match dict.get("First") {
                Some(child_first) => {
                    self.collect_outline_siblings(edit, plan, child_first, visited, depth + 1)
                }
                None => Vec::new(),
            };

            let link = self.remap_outline_target(edit, plan, dict);
            if matches!(link, OutlineTarget::UnselectedPage) && children.is_empty() {
                // Leaf bookmark pointing solely to an unselected page: omit.
                continue;
            }

            let title = self
                .source
                .get(dict, "Title")
                .as_string()
                .cloned()
                .unwrap_or_else(|| PdfString::from_text(""));
            let is_open = self.source.get(dict, "Count").as_int().unwrap_or(0) >= 0;
            let flags = self.source.get(dict, "F").as_int().filter(|&f| f != 0);
            let color = dict.get("C").map(|c| {
                let mut w = Vec::new();
                let v = self.translate_merge(edit, plan, None, c, &mut w, 0);
                self.finish_merge(edit, plan, w);
                v
            });

            nodes.push(GraftedOutline {
                title,
                is_open,
                flags,
                color,
                target: link,
                children,
            });
        }
        nodes
    }

    fn remap_outline_target(
        &mut self,
        edit: &mut Edit,
        plan: &MergePlan,
        dict: &Dict,
    ) -> OutlineTarget {
        if let Some(dest) = dict.get("Dest") {
            let mut waiting = Vec::new();
            let mapped = self.remap_link_dest_value(edit, plan, dest, &mut waiting, 0);
            self.finish_merge(edit, plan, waiting);
            return match mapped {
                Some(d) => OutlineTarget::Dest(d),
                None => OutlineTarget::UnselectedPage,
            };
        }
        if let Some(action) = dict.get("A") {
            let resolved = self.source.resolve(action);
            if let Some(adict) = resolved.as_dict()
                && self
                    .source
                    .get(adict, "S")
                    .as_name()
                    .is_some_and(|n| *n == "GoTo")
            {
                let mut waiting = Vec::new();
                let mapped = self.remap_action_value(edit, plan, action, &mut waiting, 0);
                self.finish_merge(edit, plan, waiting);
                return match mapped {
                    Some(a) => OutlineTarget::Action(a),
                    None => OutlineTarget::UnselectedPage,
                };
            }
            let mut waiting = Vec::new();
            let mapped = self.translate_merge(edit, plan, None, action, &mut waiting, 0);
            self.finish_merge(edit, plan, waiting);
            return OutlineTarget::Action(mapped);
        }
        OutlineTarget::None
    }

    fn merge_page_labels(
        &self,
        edit: &mut Edit,
        pages: &[usize],
        at: usize,
        before_count: usize,
        target_had_page_labels: bool,
        before_labels: &[LabelRange],
    ) {
        let src_had_page_labels = !self.source.get(&self.source.root(), "PageLabels").is_null();
        if !target_had_page_labels && !src_had_page_labels {
            return;
        }
        let src_labels = self.source.page_labels();

        let total_pages = before_count + pages.len();
        let to_num = |n: usize| 1_u32.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
        let mut specs: Vec<(Option<LabelStyle>, String, u32)> = Vec::with_capacity(total_pages);

        for p in 0..at {
            specs.push(if target_had_page_labels {
                label_spec_at(before_labels, p)
            } else {
                (Some(LabelStyle::Decimal), String::new(), to_num(p))
            });
        }
        for (i, &src_p) in pages.iter().enumerate() {
            specs.push(if src_had_page_labels {
                label_spec_at(&src_labels, src_p)
            } else {
                (Some(LabelStyle::Decimal), String::new(), to_num(i))
            });
        }
        for p in at..before_count {
            specs.push(if target_had_page_labels {
                label_spec_at(before_labels, p)
            } else {
                (Some(LabelStyle::Decimal), String::new(), to_num(p))
            });
        }

        let mut merged_ranges: Vec<LabelRange> = Vec::new();
        for (idx, (style, prefix, num)) in specs.into_iter().enumerate() {
            let continues = merged_ranges.last().is_some_and(|last: &LabelRange| {
                let delta = u32::try_from(idx - last.first_page).unwrap_or(u32::MAX);
                last.style == style
                    && last.prefix == prefix
                    && (style.is_none() || num == last.start.saturating_add(delta))
            });
            if !continues {
                merged_ranges.push(LabelRange {
                    first_page: idx,
                    style,
                    prefix,
                    start: if style.is_some() { num.max(1) } else { 1 },
                });
            }
        }
        edit.set_page_labels(&merged_ranges);
    }
}

/// Merges selected page slices from multiple `(source, pages)` pairs into a new [`File`],
/// preserving `/AcroForm` fields, `/OCProperties` layers, `/Outlines` bookmarks, `/PageLabels`,
/// and named destinations.
///
/// # Errors
///
/// Returns [`SyntaxError::PageOutOfRange`] if any requested page index is out of range for its
/// source file, or [`SyntaxError::MissingData`] if a source file is partly loaded.
pub fn merge_files(sources: &[(&File, &[usize])]) -> Result<File, SyntaxError> {
    let mut edit = Edit::new(&File::empty());
    for &(source, pages) in sources {
        let at = edit.file().page_index()?.entries.len();
        let mut graft = Graft::new(source);
        graft.merge_pages(&mut edit, pages, at)?;
    }
    Ok(edit.commit())
}

struct MergePlan {
    copied_page_map: HashMap<u32, ObjRef>,
    page_index_to_new_ref: HashMap<usize, ObjRef>,
    all_source_page_nums: HashSet<u32>,
    copied_annot_nums: HashSet<u32>,
    copied_widget_nums: HashSet<u32>,
    copied_field_nums: HashSet<u32>,
    widget_target_page: HashMap<u32, ObjRef>,
    valid_src_named_dests: HashSet<Vec<u8>>,
    dest_rename_map: HashMap<Vec<u8>, PdfString>,
}

enum OutlineTarget {
    Dest(Object),
    Action(Object),
    UnselectedPage,
    None,
}

struct GraftedOutline {
    title: PdfString,
    is_open: bool,
    flags: Option<i64>,
    color: Option<Object>,
    target: OutlineTarget,
    children: Vec<Self>,
}

fn write_grafted_outline_siblings(
    edit: &mut Edit,
    nodes: &[GraftedOutline],
    parent: ObjRef,
    prev_before_first: Option<ObjRef>,
) -> (Option<ObjRef>, Option<ObjRef>, i64) {
    if nodes.is_empty() {
        return (None, None, 0);
    }
    let ids: Vec<ObjRef> = (0..nodes.len()).map(|_| edit.allocate()).collect();
    let mut total_visible = 0_i64;

    for (idx, node) in nodes.iter().enumerate() {
        let id = ids[idx];
        let (child_first, child_last, child_visible) =
            write_grafted_outline_siblings(edit, &node.children, id, None);
        let mut dict = Dict::new();
        dict.set("Title", node.title.clone());
        dict.set("Parent", parent);
        if idx > 0 {
            dict.set("Prev", ids[idx - 1]);
        } else if let Some(prev) = prev_before_first {
            dict.set("Prev", prev);
        }
        if idx + 1 < ids.len() {
            dict.set("Next", ids[idx + 1]);
        }
        if let (Some(cf), Some(cl)) = (child_first, child_last) {
            dict.set("First", cf);
            dict.set("Last", cl);
            let count = if node.is_open {
                child_visible
            } else {
                -child_visible
            };
            dict.set("Count", count);
        }
        match &node.target {
            OutlineTarget::Dest(d) => dict.set("Dest", d.clone()),
            OutlineTarget::Action(a) => dict.set("A", a.clone()),
            OutlineTarget::UnselectedPage | OutlineTarget::None => {}
        }
        if let Some(flags) = node.flags {
            dict.set("F", flags);
        }
        if let Some(color) = &node.color {
            dict.set("C", color.clone());
        }
        edit.set(id, dict);

        total_visible += 1;
        if node.is_open {
            total_visible += child_visible;
        }
    }

    (ids.first().copied(), ids.last().copied(), total_visible)
}

fn collect_named_destinations(file: &File) -> BTreeMap<Vec<u8>, (PdfString, Object)> {
    let mut map = BTreeMap::new();
    let root = file.root();
    if let Some(legacy) = file.get(&root, "Dests").as_dict() {
        for (name, val) in legacy.iter() {
            let key = PdfString::new(name.as_bytes());
            map.insert(name.as_bytes().to_vec(), (key, val.clone()));
        }
    }
    if let Some(names) = file.get(&root, "Names").as_dict()
        && let Some(dests_tree) = names.get("Dests")
    {
        for (key, val) in read_name_tree(file, dests_tree) {
            map.insert(key.as_bytes().to_vec(), (key, val));
        }
    }
    map
}

fn dest_targets_selected_page(
    source: &File,
    dest_obj: &Object,
    copied_page_map: &HashMap<u32, ObjRef>,
    page_index_to_new_ref: &HashMap<usize, ObjRef>,
) -> bool {
    let resolved = source.resolve(dest_obj);
    let array_obj = match &resolved {
        Object::Array(_) => resolved,
        Object::Dict(d) => source.get(d, "D"),
        _ => return false,
    };
    let Some(first) = array_obj.as_array().and_then(<[Object]>::first) else {
        return false;
    };
    match first {
        Object::Reference(r) => copied_page_map.contains_key(&r.number),
        other => source
            .resolve(other)
            .as_int()
            .and_then(|n| usize::try_from(n).ok())
            .is_some_and(|idx| page_index_to_new_ref.contains_key(&idx)),
    }
}

fn resolve_dest_page_target(source: &File, target: &Object, plan: &MergePlan) -> Option<ObjRef> {
    match target {
        Object::Reference(r) => plan.copied_page_map.get(&r.number).copied(),
        other => {
            let idx = usize::try_from(source.resolve(other).as_int()?).ok()?;
            plan.page_index_to_new_ref.get(&idx).copied()
        }
    }
}

fn merge_unique_ref_arrays(existing: &[Object], incoming: &[Object]) -> Vec<Object> {
    let mut out = existing.to_vec();
    let mut seen: HashSet<u32> = out
        .iter()
        .filter_map(|o| o.as_reference().map(|r| r.number))
        .collect();
    for item in incoming {
        match item.as_reference() {
            Some(r) => {
                if seen.insert(r.number) {
                    out.push(item.clone());
                }
            }
            None => out.push(item.clone()),
        }
    }
    out
}

fn label_spec_at(ranges: &[LabelRange], page: usize) -> (Option<LabelStyle>, String, u32) {
    let found = ranges.iter().rfind(|r| r.first_page <= page);
    match found {
        Some(r) => {
            let offset = u32::try_from(page - r.first_page).unwrap_or(u32::MAX);
            (r.style, r.prefix.clone(), r.start.saturating_add(offset))
        }
        None => (
            Some(LabelStyle::Decimal),
            String::new(),
            1_u32.saturating_add(u32::try_from(page).unwrap_or(u32::MAX)),
        ),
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

    #[test]
    fn merge_files_preserves_acroform_ocgs_outlines_page_labels_and_named_dests() {
        // Build source A: 2 pages, Roman page labels, AcroForm parent field "shared" with
        // widgets on page 0 and page 1 (only page 0 will be selected!), an OCG layer, an outline
        // with one selected child and one unselected leaf, and a named destination "sec".
        let file_a = {
            let mut e = Edit::new(&File::empty());
            let p0 = e.insert_page(0, Dict::new()).expect("p0");
            let p1 = e.insert_page(1, Dict::new()).expect("p1");

            let parent_field = e.allocate();
            let mut w0 = Dict::new();
            w0.set("Type", Object::name("Annot"));
            w0.set("Subtype", Object::name("Widget"));
            w0.set(
                "Rect",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(50),
                    Object::Int(20),
                ],
            );
            w0.set("T", PdfString::from_text("first"));
            w0.set("Parent", parent_field);
            w0.set("P", p0);
            let w0_id = e.add(w0);

            let mut w1 = Dict::new();
            w1.set("Type", Object::name("Annot"));
            w1.set("Subtype", Object::name("Widget"));
            w1.set(
                "Rect",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(50),
                    Object::Int(20),
                ],
            );
            w1.set("T", PdfString::from_text("uncopied"));
            w1.set("Parent", parent_field);
            w1.set("P", p1);
            let w1_id = e.add(w1);

            let mut pf = Dict::new();
            pf.set("FT", Object::name("Tx"));
            pf.set("T", PdfString::from_text("shared"));
            pf.set("Kids", vec![Object::from(w0_id), Object::from(w1_id)]);
            e.set(parent_field, pf);

            e.update_dict(p0, |d| d.set("Annots", vec![Object::from(w0_id)]))
                .expect("annots p0");
            e.update_dict(p1, |d| d.set("Annots", vec![Object::from(w1_id)]))
                .expect("annots p1");

            let mut acro = Dict::new();
            acro.set("Fields", vec![Object::from(parent_field)]);
            acro.set("DA", PdfString::from_text("/Helv 12 Tf 0 g"));
            let acro_id = e.add(acro);

            let mut ocg = Dict::new();
            ocg.set("Type", Object::name("OCG"));
            ocg.set("Name", PdfString::from_text("LayerA"));
            let ocg_id = e.add(ocg);
            let mut ocp_d = Dict::new();
            ocp_d.set("ON", vec![Object::from(ocg_id)]);
            ocp_d.set("Order", vec![Object::from(ocg_id)]);
            let mut ocp = Dict::new();
            ocp.set("OCGs", vec![Object::from(ocg_id)]);
            ocp.set("D", ocp_d);

            // Outlines: item1 -> p0 (kept), item2 -> p1 (unselected leaf, omitted).
            let out_root = e.allocate();
            let item1 = e.allocate();
            let item2 = e.allocate();
            let mut d1 = Dict::new();
            d1.set("Title", PdfString::from_text("Intro"));
            d1.set("Parent", out_root);
            d1.set("Next", item2);
            d1.set("Dest", vec![Object::from(p0), Object::name("Fit")]);
            e.set(item1, d1);
            let mut d2 = Dict::new();
            d2.set("Title", PdfString::from_text("Skipped"));
            d2.set("Parent", out_root);
            d2.set("Prev", item1);
            d2.set("Dest", vec![Object::from(p1), Object::name("Fit")]);
            e.set(item2, d2);
            let mut oroot = Dict::new();
            oroot.set("Type", Object::name("Outlines"));
            oroot.set("First", item1);
            oroot.set("Last", item2);
            oroot.set("Count", 2);
            e.set(out_root, oroot);

            let dests_tree = write_name_tree(
                &mut e,
                vec![
                    (
                        PdfString::from_text("sec"),
                        vec![Object::from(p0), Object::name("Fit")].into(),
                    ),
                    (
                        PdfString::from_text("dead"),
                        vec![Object::from(p1), Object::name("Fit")].into(),
                    ),
                ],
            );
            let mut names = Dict::new();
            names.set("Dests", dests_tree);

            e.set_page_labels(&[LabelRange {
                first_page: 0,
                style: Some(LabelStyle::LowerRoman),
                prefix: String::new(),
                start: 1,
            }]);

            e.update_root(|r| {
                r.set("AcroForm", acro_id);
                r.set("OCProperties", ocp);
                r.set("Outlines", out_root);
                r.set("Names", names);
            });
            e.commit()
        };

        // Build source B: 2 pages, NO /PageLabels (must not inherit Roman!), colliding AcroForm
        // root field "shared", an OCG "LayerB", an outline, and colliding named dest "sec".
        let file_b = {
            let mut e = Edit::new(&File::empty());
            let p0 = e.insert_page(0, Dict::new()).expect("b0");
            let _p1 = e.insert_page(1, Dict::new()).expect("b1");

            let mut wf = Dict::new();
            wf.set("Type", Object::name("Annot"));
            wf.set("Subtype", Object::name("Widget"));
            wf.set("FT", Object::name("Tx"));
            wf.set("T", PdfString::from_text("shared"));
            wf.set(
                "Rect",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(60),
                    Object::Int(20),
                ],
            );
            wf.set("P", p0);
            let wf_id = e.add(wf);
            e.update_dict(p0, |d| d.set("Annots", vec![Object::from(wf_id)]))
                .expect("annots b0");

            let mut acro = Dict::new();
            acro.set("Fields", vec![Object::from(wf_id)]);
            acro.set("NeedAppearances", true);
            let acro_id = e.add(acro);

            let mut ocg = Dict::new();
            ocg.set("Type", Object::name("OCG"));
            ocg.set("Name", PdfString::from_text("LayerB"));
            let ocg_id = e.add(ocg);
            let mut ocp_d = Dict::new();
            ocp_d.set("ON", vec![Object::from(ocg_id)]);
            ocp_d.set("Order", vec![Object::from(ocg_id)]);
            let mut ocp = Dict::new();
            ocp.set("OCGs", vec![Object::from(ocg_id)]);
            ocp.set("D", ocp_d);

            let out_root = e.allocate();
            let item = e.allocate();
            let mut go_to = Dict::new();
            go_to.set("S", Object::name("GoTo"));
            go_to.set("D", vec![Object::from(p0), Object::name("Fit")]);
            let mut di = Dict::new();
            di.set("Title", PdfString::from_text("Part B"));
            di.set("Parent", out_root);
            di.set("A", go_to);
            e.set(item, di);
            let mut oroot = Dict::new();
            oroot.set("Type", Object::name("Outlines"));
            oroot.set("First", item);
            oroot.set("Last", item);
            oroot.set("Count", 1);
            e.set(out_root, oroot);

            let mut legacy_dests = Dict::new();
            legacy_dests.set("sec", vec![Object::from(p0), Object::name("Fit")]);

            e.update_root(|r| {
                r.set("AcroForm", acro_id);
                r.set("OCProperties", ocp);
                r.set("Outlines", out_root);
                r.set("Dests", legacy_dests);
            });
            e.commit()
        };

        let merged = merge_files(&[(&file_a, &[0]), (&file_b, &[0, 1])]).expect("merges");
        assert_eq!(merged.page_count(), 3);

        // Page labels: page 0 is "i", pages 1..=2 reset to decimal "1", "2" (no Roman bleed!).
        assert_eq!(merged.page_label(0), "i");
        assert_eq!(merged.page_label(1), "1");
        assert_eq!(merged.page_label(2), "2");

        // AcroForm: 2 root fields ("shared" with 1 pruned kid, and disambiguated "shared_2").
        let root = merged.root();
        let acro = merged
            .get(&root, "AcroForm")
            .as_dict()
            .cloned()
            .expect("AcroForm");
        assert_eq!(merged.get(&acro, "NeedAppearances").as_bool(), Some(true));
        let fields = merged
            .get(&acro, "Fields")
            .as_array()
            .expect("Fields")
            .to_vec();
        assert_eq!(fields.len(), 2);
        let f0 = merged.resolve(&fields[0]).as_dict().cloned().expect("f0");
        let f1 = merged.resolve(&fields[1]).as_dict().cloned().expect("f1");
        assert_eq!(
            merged.get(&f0, "T").as_string().map(PdfString::to_text),
            Some("shared".to_owned())
        );
        let f0_kids = merged
            .get(&f0, "Kids")
            .as_array()
            .expect("f0 kids")
            .to_vec();
        assert_eq!(f0_kids.len(), 1, "uncopied sibling widget must be pruned");
        let w0_merged = merged.resolve(&f0_kids[0]).as_dict().cloned().expect("w0");
        assert_eq!(w0_merged.get("Parent"), Some(&fields[0]));
        assert_eq!(
            w0_merged.get("P"),
            merged.page(0).expect("mp0").id().map(Object::from).as_ref()
        );
        assert_eq!(
            merged.get(&f1, "T").as_string().map(PdfString::to_text),
            Some("shared_2".to_owned())
        );

        // OCProperties: 2 OCGs merged.
        let ocp = merged
            .get(&root, "OCProperties")
            .as_dict()
            .cloned()
            .expect("OCProperties");
        assert_eq!(
            merged.get(&ocp, "OCGs").as_array().map(<[Object]>::len),
            Some(2)
        );

        // Outlines: 2 surviving top-level items ("Intro" -> page 0, "Part B" -> page 1).
        let outlines = merged
            .get(&root, "Outlines")
            .as_dict()
            .cloned()
            .expect("Outlines");
        assert_eq!(merged.get(&outlines, "Count").as_int(), Some(2));
        let first_out = merged
            .get(&outlines, "First")
            .as_dict()
            .cloned()
            .expect("first outline");
        assert_eq!(
            merged
                .get(&first_out, "Title")
                .as_string()
                .map(PdfString::to_text),
            Some("Intro".to_owned())
        );
        let second_out = merged
            .get(&first_out, "Next")
            .as_dict()
            .cloned()
            .expect("second outline");
        assert_eq!(
            merged
                .get(&second_out, "Title")
                .as_string()
                .map(PdfString::to_text),
            Some("Part B".to_owned())
        );

        // Named destinations: "sec" and disambiguated "sec_2" present, "dead" omitted.
        let names = merged
            .get(&root, "Names")
            .as_dict()
            .cloned()
            .expect("Names");
        let dest_entries = read_name_tree(&merged, names.get("Dests").expect("Dests"));
        let dest_keys: Vec<String> = dest_entries.iter().map(|(k, _)| k.to_text()).collect();
        assert_eq!(dest_keys, vec!["sec".to_owned(), "sec_2".to_owned()]);
    }
}
