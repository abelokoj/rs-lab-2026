//! Structural byte-budget audit report by PDF object and resource category.

use std::collections::{BTreeMap, HashMap, HashSet};

use rupdf_core::CancelToken;
use rupdf_core::number::format_real;

use super::ProtectError;
use super::read;
use crate::syntax::{Dict, File, ObjRef, Object};

/// Category of indirect PDF object counted in an [`AuditReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ObjectCategory {
    /// Page dictionaries and page tree nodes (`/Page`, `/Pages`).
    Pages,
    /// Page content streams (`/Page /Contents`).
    ContentStreams,
    /// Image `XObject`s and image masks.
    Images,
    /// Form `XObject`s.
    Forms,
    /// Fonts, font descriptors, `CMap`s, `ToUnicode` streams, and embedded font programs.
    Fonts,
    /// Color spaces and ICC color profiles.
    ColorSpaces,
    /// Shadings and patterns.
    ShadingsAndPatterns,
    /// Extended graphics state dictionaries (`/ExtGState`).
    ExtGStates,
    /// Non-widget annotations and their appearance streams.
    Annotations,
    /// Interactive `/AcroForm`, form fields, widgets, and their appearances.
    FormFields,
    /// Digital signatures, `/DocTimeStamp`, and `/DSS` / `/VRI` validation objects.
    Signatures,
    /// Tagged structure tree (`/StructTreeRoot`, `/StructElem`, `/ParentTree`).
    Structure,
    /// Document metadata (`/Info` and XMP `/Metadata`).
    Metadata,
    /// Outlines, page labels, and named destinations.
    Navigation,
    /// File specifications and embedded file streams (`/EmbeddedFiles`, `/AF`).
    EmbeddedFiles,
    /// Catalog, cross-reference streams, object streams, and unclassified objects.
    Other,
}

/// Byte budget aggregated for one [`ObjectCategory`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct CategoryBudget {
    /// Object category.
    pub category: ObjectCategory,
    /// Number of indirect objects in this category.
    pub object_count: usize,
    /// Serialized non-stream object / dictionary bytes.
    pub dict_bytes: usize,
    /// Stored (encoded) stream payload bytes.
    pub stream_stored_bytes: usize,
    /// Decoded stream payload bytes.
    pub stream_decoded_bytes: usize,
    /// Total stored bytes (`dict_bytes + stream_stored_bytes`).
    pub total_bytes: usize,
    /// Fraction of the document's accounted bytes (`0.0..=1.0`).
    pub share: f64,
}

/// Byte budget of a single indirect object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObjectBudget {
    /// Indirect object identifier.
    pub id: ObjRef,
    /// Assigned category.
    pub category: ObjectCategory,
    /// Serialized non-stream / dictionary bytes.
    pub dict_bytes: usize,
    /// Stored stream bytes.
    pub stream_stored_bytes: usize,
    /// Decoded stream bytes.
    pub stream_decoded_bytes: usize,
    /// Total stored bytes (`dict_bytes + stream_stored_bytes`).
    pub total_bytes: usize,
    /// Whether this object is reachable from the document trailer.
    pub reachable: bool,
}

/// Structural byte-budget audit report for a PDF document.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct AuditReport {
    /// Total byte length of [`File::source`] (0 for unsaved in-memory documents).
    pub file_bytes: usize,
    /// Total indirect objects present in the file.
    pub total_objects: usize,
    /// Indirect objects reachable from the trailer.
    pub reachable_objects: usize,
    /// Indirect objects not reachable from the trailer.
    pub unused_objects: usize,
    /// Stored bytes occupied by unreachable indirect objects.
    pub unused_bytes: usize,
    /// Estimated file overhead (headers, xref tables/streams, free entries, earlier revisions).
    pub xref_and_overhead_bytes: usize,
    /// Per-category breakdown sorted by `total_bytes` descending.
    pub categories: Vec<CategoryBudget>,
    /// Up to `top_n` largest indirect objects sorted by `total_bytes` descending.
    pub largest_objects: Vec<ObjectBudget>,
}

/// Produces a structural byte-budget audit report for `file`.
///
/// `top_n` caps the number of entries returned in [`AuditReport::largest_objects`].
///
/// # Errors
///
/// Returns [`ProtectError::Cancelled`] if `cancel` is cancelled.
pub fn audit(file: &File, top_n: usize, cancel: &CancelToken) -> Result<AuditReport, ProtectError> {
    cancel.check()?;
    let mut categories: HashMap<u32, ObjectCategory> = HashMap::new();
    let mut reachable: HashSet<u32> = HashSet::new();

    classify_document(file, &mut categories, &mut reachable);

    let ids = file.object_ids();
    let mut per_cat: BTreeMap<ObjectCategory, CategoryBudget> = BTreeMap::new();
    let mut object_entries: Vec<ObjectBudget> = Vec::with_capacity(ids.len());
    let mut accounted_bytes = 0_usize;
    let mut unused_objects = 0_usize;
    let mut unused_bytes = 0_usize;

    for (idx, id) in ids.iter().enumerate() {
        if idx % 256 == 0 {
            cancel.check()?;
        }
        let obj = file.object(*id);
        let is_reachable = reachable.contains(&id.number);
        let category = categories
            .get(&id.number)
            .copied()
            .unwrap_or_else(|| infer_category(file, &obj));

        let (dict_bytes, stream_stored_bytes, stream_decoded_bytes) = measure_object(file, &obj);
        let total_bytes = dict_bytes.saturating_add(stream_stored_bytes);
        accounted_bytes = accounted_bytes.saturating_add(total_bytes);

        if !is_reachable {
            unused_objects += 1;
            unused_bytes = unused_bytes.saturating_add(total_bytes);
        }

        let entry = per_cat.entry(category).or_insert(CategoryBudget {
            category,
            object_count: 0,
            dict_bytes: 0,
            stream_stored_bytes: 0,
            stream_decoded_bytes: 0,
            total_bytes: 0,
            share: 0.0,
        });
        entry.object_count += 1;
        entry.dict_bytes = entry.dict_bytes.saturating_add(dict_bytes);
        entry.stream_stored_bytes = entry
            .stream_stored_bytes
            .saturating_add(stream_stored_bytes);
        entry.stream_decoded_bytes = entry
            .stream_decoded_bytes
            .saturating_add(stream_decoded_bytes);
        entry.total_bytes = entry.total_bytes.saturating_add(total_bytes);

        object_entries.push(ObjectBudget {
            id: *id,
            category,
            dict_bytes,
            stream_stored_bytes,
            stream_decoded_bytes,
            total_bytes,
            reachable: is_reachable,
        });
    }

    let file_bytes = file.source().len();
    let denom = file_bytes.max(accounted_bytes).max(1) as f64;
    let mut cat_list: Vec<CategoryBudget> = per_cat
        .into_values()
        .map(|mut budget| {
            budget.share = budget.total_bytes as f64 / denom;
            budget
        })
        .collect();
    cat_list.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.category.cmp(&b.category))
    });

    object_entries.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.id.number.cmp(&b.id.number))
    });
    object_entries.truncate(top_n);

    let total_objects = ids.len();
    let reachable_objects = total_objects.saturating_sub(unused_objects);
    let xref_and_overhead_bytes = file_bytes.saturating_sub(accounted_bytes);

    Ok(AuditReport {
        file_bytes,
        total_objects,
        reachable_objects,
        unused_objects,
        unused_bytes,
        xref_and_overhead_bytes,
        categories: cat_list,
        largest_objects: object_entries,
    })
}

fn classify_document(
    file: &File,
    cats: &mut HashMap<u32, ObjectCategory>,
    reachable: &mut HashSet<u32>,
) {
    // 1. Mark everything reachable from the trailer.
    for (_, value) in file.trailer().iter() {
        mark_reachable(file, value, reachable);
    }

    // 2. Trailer /Info -> Metadata.
    if let Some(info) = file.trailer().get("Info") {
        tag_subtree(file, info, ObjectCategory::Metadata, cats);
    }

    let root = file.root();
    if let Some(meta) = root.get("Metadata") {
        tag_subtree(file, meta, ObjectCategory::Metadata, cats);
    }
    if let Some(dss) = root.get("DSS") {
        tag_subtree(file, dss, ObjectCategory::Signatures, cats);
    }
    if let Some(perms) = root.get("Perms") {
        tag_subtree(file, perms, ObjectCategory::Signatures, cats);
    }
    if let Some(struct_root) = root.get("StructTreeRoot") {
        tag_subtree(file, struct_root, ObjectCategory::Structure, cats);
    }
    if let Some(outlines) = root.get("Outlines") {
        tag_subtree(file, outlines, ObjectCategory::Navigation, cats);
    }
    if let Some(labels) = root.get("PageLabels") {
        tag_subtree(file, labels, ObjectCategory::Navigation, cats);
    }
    if let Some(dests) = root.get("Dests") {
        tag_subtree(file, dests, ObjectCategory::Navigation, cats);
    }
    if let Some(af) = root.get("AF") {
        tag_subtree(file, af, ObjectCategory::EmbeddedFiles, cats);
    }
    if let Some(col) = root.get("Collection") {
        tag_subtree(file, col, ObjectCategory::EmbeddedFiles, cats);
    }
    if let Object::Dict(names) = file.get(&root, "Names") {
        if let Some(ef) = names.get("EmbeddedFiles") {
            tag_subtree(file, ef, ObjectCategory::EmbeddedFiles, cats);
        }
        if let Some(dests) = names.get("Dests") {
            tag_subtree(file, dests, ObjectCategory::Navigation, cats);
        }
    }
    if let Some(oi) = root.get("OutputIntents") {
        tag_subtree(file, oi, ObjectCategory::ColorSpaces, cats);
    }
    if let Some(acro) = root.get("AcroForm") {
        classify_acroform(file, acro, cats);
    }

    // 3. Walk pages: Contents, Resources, Annots.
    for index in 0..file.page_count() {
        let Ok(page) = file.page(index) else {
            continue;
        };
        if let Some(id) = page.id() {
            cats.insert(id.number, ObjectCategory::Pages);
        }
        if let Some(contents) = page.dict().get("Contents") {
            tag_subtree(file, contents, ObjectCategory::ContentStreams, cats);
        }
        let resources = read::page_resources(file, &page);
        classify_resources(file, &resources, cats, 0);
        if let Some(annots) = page.dict().get("Annots") {
            classify_annots(file, annots, cats);
        }
        if let Some(af) = page.dict().get("AF") {
            tag_subtree(file, af, ObjectCategory::EmbeddedFiles, cats);
        }
    }
}

fn classify_acroform(file: &File, acro_obj: &Object, cats: &mut HashMap<u32, ObjectCategory>) {
    if let Some(id) = acro_obj.as_reference() {
        cats.insert(id.number, ObjectCategory::FormFields);
    }
    let resolved = file.resolve(acro_obj);
    let Some(dict) = resolved.as_dict() else {
        return;
    };
    if let Some(dr) = dict.get("DR")
        && let Object::Dict(dr_dict) = file.resolve(dr)
    {
        classify_resources(file, &dr_dict, cats, 0);
    }
    if let Some(fields) = dict.get("Fields") {
        classify_field_list(file, fields, cats, 0);
    }
}

fn classify_field_list(
    file: &File,
    list: &Object,
    cats: &mut HashMap<u32, ObjectCategory>,
    depth: usize,
) {
    if depth > 64 {
        return;
    }
    let resolved = file.resolve(list);
    let Some(items) = resolved.as_array() else {
        return;
    };
    for item in items {
        if let Some(id) = item.as_reference() {
            cats.entry(id.number).or_insert(ObjectCategory::FormFields);
        }
        let resolved_item = file.resolve(item);
        let Some(dict) = resolved_item.as_dict() else {
            continue;
        };
        if read::name(file, dict, "FT").as_deref() == Some("Sig")
            && let Some(v) = dict.get("V")
        {
            tag_subtree(file, v, ObjectCategory::Signatures, cats);
        }
        if let Some(ap) = dict.get("AP") {
            tag_subtree(file, ap, ObjectCategory::FormFields, cats);
        }
        if let Some(kids) = dict.get("Kids") {
            classify_field_list(file, kids, cats, depth + 1);
        }
    }
}

fn classify_annots(file: &File, annots_obj: &Object, cats: &mut HashMap<u32, ObjectCategory>) {
    let resolved = file.resolve(annots_obj);
    let Some(items) = resolved.as_array() else {
        return;
    };
    for item in items {
        let resolved_item = file.resolve(item);
        let Some(dict) = resolved_item.as_dict() else {
            continue;
        };
        let is_widget = read::name(file, dict, "Subtype").as_deref() == Some("Widget");
        let cat = if is_widget {
            ObjectCategory::FormFields
        } else {
            ObjectCategory::Annotations
        };
        if let Some(id) = item.as_reference() {
            cats.insert(id.number, cat);
        }
        if let Some(ap) = dict.get("AP") {
            tag_subtree(file, ap, cat, cats);
        }
    }
}

fn classify_resources(
    file: &File,
    resources: &Dict,
    cats: &mut HashMap<u32, ObjectCategory>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    if let Object::Dict(fonts) = file.get(resources, "Font") {
        for (_, v) in fonts.iter() {
            tag_subtree(file, v, ObjectCategory::Fonts, cats);
        }
    }
    if let Object::Dict(spaces) = file.get(resources, "ColorSpace") {
        for (_, v) in spaces.iter() {
            tag_subtree(file, v, ObjectCategory::ColorSpaces, cats);
        }
    }
    if let Object::Dict(shadings) = file.get(resources, "Shading") {
        for (_, v) in shadings.iter() {
            tag_subtree(file, v, ObjectCategory::ShadingsAndPatterns, cats);
        }
    }
    if let Object::Dict(patterns) = file.get(resources, "Pattern") {
        for (_, v) in patterns.iter() {
            tag_subtree(file, v, ObjectCategory::ShadingsAndPatterns, cats);
        }
    }
    if let Object::Dict(gstates) = file.get(resources, "ExtGState") {
        for (_, v) in gstates.iter() {
            tag_subtree(file, v, ObjectCategory::ExtGStates, cats);
        }
    }
    if let Object::Dict(xobjects) = file.get(resources, "XObject") {
        for (_, v) in xobjects.iter() {
            let resolved = file.resolve(v);
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            match read::name(file, dict, "Subtype").as_deref() {
                Some("Image") => {
                    if let Some(id) = v.as_reference() {
                        cats.insert(id.number, ObjectCategory::Images);
                    }
                    if let Some(smask) = dict.get("SMask") {
                        tag_subtree(file, smask, ObjectCategory::Images, cats);
                    }
                    if let Some(mask) = dict.get("Mask") {
                        tag_subtree(file, mask, ObjectCategory::Images, cats);
                    }
                    if let Some(cs) = dict.get("ColorSpace") {
                        tag_subtree(file, cs, ObjectCategory::ColorSpaces, cats);
                    }
                }
                Some("Form") => {
                    if let Some(id) = v.as_reference() {
                        cats.insert(id.number, ObjectCategory::Forms);
                    }
                    if let Object::Dict(form_res) = file.get(dict, "Resources") {
                        classify_resources(file, &form_res, cats, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }
}

fn tag_subtree(
    file: &File,
    object: &Object,
    category: ObjectCategory,
    cats: &mut HashMap<u32, ObjectCategory>,
) {
    let mut worklist = vec![object.clone()];
    while let Some(current) = worklist.pop() {
        match current {
            Object::Reference(id) => {
                if let std::collections::hash_map::Entry::Vacant(slot) = cats.entry(id.number) {
                    slot.insert(category);
                    worklist.push(file.object(id));
                }
            }
            Object::Array(items) => {
                worklist.extend(items.iter().cloned());
            }
            Object::Dict(dict) => {
                for (k, v) in dict.iter() {
                    // Never follow back-pointers to pages or parents when tagging subtrees.
                    if *k == "Parent" || *k == "P" || *k == "Pg" {
                        continue;
                    }
                    worklist.push(v.clone());
                }
            }
            Object::Stream(stream) => {
                for (k, v) in stream.dict.iter() {
                    if *k == "Parent" || *k == "P" || *k == "Pg" {
                        continue;
                    }
                    worklist.push(v.clone());
                }
            }
            _ => {}
        }
    }
}

fn mark_reachable(file: &File, object: &Object, reachable: &mut HashSet<u32>) {
    let mut worklist = vec![object.clone()];
    while let Some(current) = worklist.pop() {
        match current {
            Object::Reference(id) => {
                if reachable.insert(id.number) {
                    worklist.push(file.object(id));
                }
            }
            Object::Array(items) => {
                worklist.extend(items.iter().cloned());
            }
            Object::Dict(dict) => {
                worklist.extend(dict.iter().map(|(_, v)| v.clone()));
            }
            Object::Stream(stream) => {
                worklist.extend(stream.dict.iter().map(|(_, v)| v.clone()));
            }
            _ => {}
        }
    }
}

fn infer_category(file: &File, object: &Object) -> ObjectCategory {
    let Some(dict) = object.as_dict() else {
        return ObjectCategory::Other;
    };
    let kind = read::name(file, dict, "Type");
    let subtype = read::name(file, dict, "Subtype");
    match (kind.as_deref(), subtype.as_deref()) {
        (Some("Page" | "Pages"), _) => ObjectCategory::Pages,
        (_, Some("Image")) => ObjectCategory::Images,
        (_, Some("Form")) => ObjectCategory::Forms,
        (Some("Font" | "FontDescriptor" | "CMap" | "Encoding"), _) => ObjectCategory::Fonts,
        (Some("ExtGState"), _) => ObjectCategory::ExtGStates,
        (Some("Pattern"), _) => ObjectCategory::ShadingsAndPatterns,
        (_, Some("Widget")) => ObjectCategory::FormFields,
        (Some("Annot"), _) => ObjectCategory::Annotations,
        (Some("Sig" | "DocTimeStamp" | "DSS"), _) => ObjectCategory::Signatures,
        (Some("StructTreeRoot" | "StructElem"), _) => ObjectCategory::Structure,
        (Some("Metadata"), _) => ObjectCategory::Metadata,
        (Some("Outlines"), _) => ObjectCategory::Navigation,
        (Some("Filespec" | "EmbeddedFile" | "Collection"), _) => ObjectCategory::EmbeddedFiles,
        _ if dict.contains_key("ShadingType") => ObjectCategory::ShadingsAndPatterns,
        _ if dict.contains_key("N") && object.as_stream().is_some() => ObjectCategory::ColorSpaces,
        _ => ObjectCategory::Other,
    }
}

fn measure_object(file: &File, object: &Object) -> (usize, usize, usize) {
    let dict_bytes = estimate_object_bytes(object, 0);
    match object {
        Object::Stream(stream) => {
            let stored = stream.data.len();
            let decoded = file.stream_bytes(stream).data.len();
            // Account for "stream\n...\nendstream" framing (~18 bytes).
            (dict_bytes.saturating_add(18), stored, decoded)
        }
        _ => (dict_bytes, 0, 0),
    }
}

fn estimate_object_bytes(object: &Object, depth: usize) -> usize {
    if depth > 64 {
        return 4;
    }
    match object {
        Object::Null => 4,
        Object::Bool(true) => 4,
        Object::Bool(false) => 5,
        Object::Int(i) => i.to_string().len(),
        Object::Real(r) => r
            .text()
            .map_or_else(|| format_real(r.value()).len(), str::len),
        Object::Name(n) => n.as_bytes().len() + 1,
        Object::String(s) => {
            if s.is_hex() {
                s.as_bytes().len() * 2 + 2
            } else {
                s.as_bytes().len() + 2
            }
        }
        Object::Reference(r) => r.to_string().len(),
        Object::Array(items) => {
            let inner: usize = items
                .iter()
                .map(|i| estimate_object_bytes(i, depth + 1) + 1)
                .sum();
            inner + 2
        }
        Object::Dict(dict) => estimate_dict_bytes(dict, depth + 1),
        Object::Stream(stream) => estimate_dict_bytes(&stream.dict, depth + 1),
    }
}

fn estimate_dict_bytes(dict: &Dict, depth: usize) -> usize {
    let inner: usize = dict
        .iter()
        .map(|(k, v)| k.as_bytes().len() + 2 + estimate_object_bytes(v, depth))
        .sum();
    inner + 4
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::{page_file, stream};

    #[test]
    fn audits_categories_and_unused_objects() {
        let img = stream(
            "/Type/XObject/Subtype/Image/Width 4/Height 4/BitsPerComponent 8/ColorSpace/DeviceGray",
            &"x".repeat(160),
        );
        let orphan = stream("", &"z".repeat(40));
        let file = page_file(
            "/Resources<</XObject<</Im1 5 0 R>>>>",
            "q 10 0 0 10 0 0 cm /Im1 Do Q",
            &format!("5 0 obj{img}endobj\n6 0 obj{orphan}endobj"),
        );

        let report = audit(&file, 5, &CancelToken::default()).expect("audits");
        assert_eq!(report.total_objects, 6);
        assert_eq!(report.unused_objects, 1);
        assert!(report.unused_bytes >= 40);
        // Largest object must be the 160-byte image (object 5).
        assert_eq!(report.largest_objects[0].id.number, 5);
        assert_eq!(report.largest_objects[0].category, ObjectCategory::Images);
        assert_eq!(report.largest_objects[0].stream_stored_bytes, 160);
    }

    #[test]
    fn deep_outline_next_chain_beyond_256_nodes_is_fully_reachable() {
        use crate::syntax::{Edit, PdfString};

        let mut edit = Edit::new(&page_file("", "BT ET", ""));
        let chain_len = 400_usize;
        let out_root = edit.allocate();
        let node_ids: Vec<ObjRef> = (0..chain_len).map(|_| edit.allocate()).collect();
        for (i, &id) in node_ids.iter().enumerate() {
            let mut d = Dict::new();
            d.set("Title", PdfString::from_text(&format!("Bookmark {i}")));
            d.set("Parent", out_root);
            if i > 0 {
                d.set("Prev", node_ids[i - 1]);
            }
            if i + 1 < chain_len {
                d.set("Next", node_ids[i + 1]);
            }
            edit.set(id, d);
        }
        let mut root_dict = Dict::new();
        root_dict.set("Type", Object::name("Outlines"));
        root_dict.set("First", node_ids[0]);
        root_dict.set("Last", node_ids[chain_len - 1]);
        root_dict.set("Count", chain_len as i64);
        edit.set(out_root, root_dict);
        edit.update_root(|cat| cat.set("Outlines", out_root));
        let file = edit.commit();

        let report = audit(&file, 10, &CancelToken::default()).expect("audits deep chain");
        assert_eq!(
            report.unused_objects, 0,
            "deep /Next bookmark chain must have zero false unused objects"
        );
        let nav_count = report
            .categories
            .iter()
            .find(|c| c.category == ObjectCategory::Navigation)
            .map_or(0, |c| c.object_count);
        assert_eq!(nav_count, chain_len + 1);
    }
}
