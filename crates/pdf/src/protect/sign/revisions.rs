//! Listing, extracting, and comparing incremental revisions of a PDF file.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use crate::protect::ProtectError;
use crate::protect::fields::{Field, read_fields};
use crate::protect::read;
use crate::syntax::{Dict, File, ObjRef, Object, OpenOptions, Page};

/// Maximum incremental revisions recognized in one file.
const MAX_REVISIONS: usize = 10_000;

/// One saved revision in a PDF file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RevisionInfo {
    /// Zero-based revision index, oldest first.
    pub index: usize,
    /// Byte span in [`File::source`] covered by this revision (`0..end`).
    pub byte_range: Range<usize>,
    /// Names of signature fields whose `/ByteRange` ends at this revision.
    pub signed_by: Vec<String>,
}

/// One semantic change observed between two revisions of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RevisionChange {
    /// Document security store (`/DSS`) or validation-related info (`/VRI`) was added or extended.
    DssAndVri,
    /// A signature field was signed or added.
    SignatureAdded {
        /// Fully qualified field name.
        field: String,
    },
    /// A document time stamp (`/DocTimeStamp`) was added.
    DocumentTimestampAdded {
        /// Fully qualified field name, if stored in a field.
        field: String,
    },
    /// A form field value or dictionary changed.
    FormFieldChanged {
        /// Fully qualified field name.
        field: String,
    },
    /// Annotations on a page changed.
    AnnotationChanged {
        /// Zero-based page index.
        page: usize,
    },
    /// Page content or resources on a page changed.
    PageContentChanged {
        /// Zero-based page index.
        page: usize,
    },
    /// Pages were added or removed.
    PageCountChanged {
        /// Page count in the older revision.
        before: usize,
        /// Page count in the newer revision.
        after: usize,
    },
    /// Document metadata (`/Info` or `/Metadata`) changed.
    MetadataChanged,
    /// Another catalog entry changed.
    CatalogEntryChanged {
        /// Dictionary key name.
        key: String,
    },
    /// An indirect object changed that is not classified above.
    OtherObjectChanged {
        /// Indirect object number.
        number: u32,
    },
}

/// Summary of differences between an earlier revision and a newer one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct RevisionDiff {
    /// Semantic changes between the two revisions.
    pub changes: Vec<RevisionChange>,
    /// Indirect object numbers whose resolved value differs between the two revisions.
    pub changed_objects: Vec<u32>,
}

/// Lists every incremental revision found in `file.source()`.
///
/// For a file created in memory without source bytes, returns an empty list.
#[must_use]
pub fn revisions(file: &File) -> Vec<RevisionInfo> {
    let source = file.source();
    if source.is_empty() {
        return Vec::new();
    }
    let mut ends = find_revision_ends(source);
    let sig_ends = signature_revision_ends(file);
    for (_, end) in &sig_ends {
        if *end > 0 && *end <= source.len() && !ends.contains(end) {
            ends.push(*end);
        }
    }
    ends.sort_unstable();
    ends.dedup();
    if ends.is_empty() {
        ends.push(source.len());
    }
    ends.into_iter()
        .enumerate()
        .map(|(index, end)| {
            let signed_by = sig_ends
                .iter()
                .filter(|(_, sig_end)| *sig_end == end)
                .map(|(name, _)| name.clone())
                .collect();
            RevisionInfo {
                index,
                byte_range: 0..end,
                signed_by,
            }
        })
        .collect()
}

/// Returns the raw bytes of revision `index` (zero-based, oldest first).
///
/// # Errors
///
/// Returns [`ProtectError::NotFound`] if `index` is out of range.
pub fn extract_revision(file: &File, index: usize) -> Result<Vec<u8>, ProtectError> {
    let list = revisions(file);
    let info = list
        .get(index)
        .ok_or_else(|| ProtectError::NotFound(format!("revision {index}")))?;
    let slice = file
        .source()
        .get(info.byte_range.clone())
        .ok_or(ProtectError::InvalidInput("revision range exceeds file"))?;
    Ok(slice.to_vec())
}

/// Opens revision `index` as an independent [`File`] snapshot.
///
/// # Errors
///
/// Fails if the revision does not exist or cannot be opened with `options`.
pub fn open_revision(
    file: &File,
    index: usize,
    options: &OpenOptions,
) -> Result<File, ProtectError> {
    let bytes = extract_revision(file, index)?;
    Ok(File::open(Arc::from(bytes), options)?)
}

/// Compares an earlier revision `older` against a later revision `newer`.
#[must_use]
pub fn diff_revisions(older: &File, newer: &File) -> RevisionDiff {
    let mut changes = Vec::new();
    let mut classified_objects: BTreeSet<u32> = BTreeSet::new();

    // 1. Page count and per-page content/annotation changes.
    let old_pages = older.page_count();
    let new_pages = newer.page_count();
    if old_pages != new_pages {
        changes.push(RevisionChange::PageCountChanged {
            before: old_pages,
            after: new_pages,
        });
    }
    for index in 0..old_pages.min(new_pages) {
        if let (Ok(old_page), Ok(new_page)) = (older.page(index), newer.page(index)) {
            if let Some(id) = new_page.id() {
                classified_objects.insert(id.number);
            }
            if page_content_differs(older, &old_page, newer, &new_page) {
                changes.push(RevisionChange::PageContentChanged { page: index });
            }
            if annotations_differ(older, &old_page, newer, &new_page) {
                changes.push(RevisionChange::AnnotationChanged { page: index });
            }
        }
    }

    // 2. Form fields and signatures.
    let old_fields = field_map(&read_fields(older));
    let new_fields = field_map(&read_fields(newer));
    for (name, new_field) in &new_fields {
        if let Some(id) = new_field.id {
            classified_objects.insert(id.number);
        }
        if let Some(v_ref) = new_field.value.as_reference() {
            classified_objects.insert(v_ref.number);
        }
        for (widget_id, _) in &new_field.widgets {
            if let Some(id) = widget_id {
                classified_objects.insert(id.number);
            }
        }
        let old_field = old_fields.get(name);
        if new_field.is("Sig") {
            let old_has_sig = old_field.is_some_and(|field| has_signature_value(older, field));
            let new_has_sig = has_signature_value(newer, new_field);
            if new_has_sig && !old_has_sig {
                if is_doc_timestamp(newer, new_field) {
                    changes.push(RevisionChange::DocumentTimestampAdded {
                        field: name.clone(),
                    });
                } else {
                    changes.push(RevisionChange::SignatureAdded {
                        field: name.clone(),
                    });
                }
                continue;
            }
            if old_has_sig && !new_has_sig {
                changes.push(RevisionChange::FormFieldChanged {
                    field: name.clone(),
                });
                continue;
            }
        }
        match old_field {
            None => changes.push(RevisionChange::FormFieldChanged {
                field: name.clone(),
            }),
            Some(old_field) => {
                let old_val = older.resolve(&old_field.value);
                let new_val = newer.resolve(&new_field.value);
                if old_val != new_val {
                    changes.push(RevisionChange::FormFieldChanged {
                        field: name.clone(),
                    });
                }
            }
        }
    }
    for name in old_fields.keys() {
        if !new_fields.contains_key(name) {
            changes.push(RevisionChange::FormFieldChanged {
                field: name.clone(),
            });
        }
    }

    // 3. Catalog entries: DSS, Metadata, AcroForm, Perms, etc.
    let old_root = older.root();
    let new_root = newer.root();
    if let Some(id) = newer.trailer().get("Root").and_then(Object::as_reference) {
        classified_objects.insert(id.number);
    }
    let old_dss = older.get(&old_root, "DSS");
    let new_dss = newer.get(&new_root, "DSS");
    if old_dss != new_dss {
        changes.push(RevisionChange::DssAndVri);
        collect_referenced_objects(newer, new_root.get("DSS"), &mut classified_objects, 0);
    }
    let info_differs = older.get(older.trailer(), "Info") != newer.get(newer.trailer(), "Info");
    let xmp_differs = !streams_equal(
        older,
        &older.get(&old_root, "Metadata"),
        newer,
        &newer.get(&new_root, "Metadata"),
    );
    if info_differs || xmp_differs {
        changes.push(RevisionChange::MetadataChanged);
        if let Some(id) = newer.trailer().get("Info").and_then(Object::as_reference) {
            classified_objects.insert(id.number);
        }
        if let Some(id) = new_root.get("Metadata").and_then(Object::as_reference) {
            classified_objects.insert(id.number);
        }
    }

    // Mark AcroForm and Perms objects as classified when accounted for by fields/signatures.
    collect_referenced_objects(newer, new_root.get("AcroForm"), &mut classified_objects, 0);
    collect_referenced_objects(newer, new_root.get("Perms"), &mut classified_objects, 0);

    let known_catalog_keys = ["DSS", "Metadata", "AcroForm", "Perms", "Pages"];
    let mut catalog_keys: BTreeSet<String> = old_root
        .iter()
        .chain(new_root.iter())
        .map(|(k, _)| k.to_text().into_owned())
        .collect();
    for key in known_catalog_keys {
        catalog_keys.remove(key);
    }
    for key in catalog_keys {
        if older.get(&old_root, &key) != newer.get(&new_root, &key) {
            changes.push(RevisionChange::CatalogEntryChanged { key });
        }
    }

    // 4. Raw object-level diff for completeness.
    let mut all_ids: BTreeSet<u32> = older
        .object_ids()
        .into_iter()
        .chain(newer.object_ids())
        .map(|id| id.number)
        .collect();
    // Skip XRef and ObjStm infrastructure objects when comparing semantics.
    all_ids.retain(|&num| {
        let obj = newer.object(ObjRef::new(num, 0));
        !obj.as_dict()
            .is_some_and(|dict| dict.is_type("XRef") || dict.is_type("ObjStm"))
    });
    let mut changed_objects = Vec::new();
    for number in all_ids {
        let id = ObjRef::new(number, 0);
        let a = older.object(id);
        let b = newer.object(id);
        if !objects_equal(older, &a, newer, &b) {
            changed_objects.push(number);
            if !classified_objects.contains(&number) {
                // Only report OtherObjectChanged if not already covered by a page/field/DSS/etc.
                let is_page_tree = b.as_dict().is_some_and(|dict| dict.is_type("Pages"));
                if !is_page_tree {
                    changes.push(RevisionChange::OtherObjectChanged { number });
                }
            }
        }
    }

    RevisionDiff {
        changes,
        changed_objects,
    }
}

/// Finds the byte end of every `startxref ... %%EOF` section in `source`.
pub(super) fn find_revision_ends(source: &[u8]) -> Vec<usize> {
    const MARK: &[u8] = b"%%EOF";
    let mut ends = Vec::new();
    let mut pos = 0;
    while pos + MARK.len() <= source.len() && ends.len() < MAX_REVISIONS {
        let Some(rel) = source[pos..].windows(MARK.len()).position(|w| w == MARK) else {
            break;
        };
        let mark_start = pos + rel;
        let mark_end = mark_start + MARK.len();
        if precedes_valid_startxref(source, mark_start) {
            // Include immediate trailing line endings (\r\n or \n or \r).
            let mut end = mark_end;
            if source.get(end) == Some(&b'\r') {
                end += 1;
            }
            if source.get(end) == Some(&b'\n') {
                end += 1;
            }
            ends.push(end);
        }
        pos = mark_end;
    }
    ends
}

/// Checks whether a `startxref <offset>` precedes `eof_pos` within 128 bytes.
fn precedes_valid_startxref(source: &[u8], eof_pos: usize) -> bool {
    const KEY: &[u8] = b"startxref";
    let window_start = eof_pos.saturating_sub(128);
    let window = &source[window_start..eof_pos];
    let Some(rel) = window.windows(KEY.len()).rposition(|w| w == KEY) else {
        return false;
    };
    let after = &window[rel + KEY.len()..];
    let trimmed = trim_pdf_ws(after);
    if trimmed.is_empty() || !trimmed.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(trimmed) else {
        return false;
    };
    let Ok(offset) = text.parse::<usize>() else {
        return false;
    };
    // Offset 0 is used in synthetic test PDFs without an xref table; otherwise check bounds.
    offset == 0 || offset < eof_pos
}

fn trim_pdf_ws(mut bytes: &[u8]) -> &[u8] {
    let is_ws = |b: &u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00);
    while let Some((first, rest)) = bytes.split_first() {
        if is_ws(first) {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if is_ws(last) {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Returns `(field_name, byte_range_end)` for every signature in `file`.
fn signature_revision_ends(file: &File) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for field in read_fields(file) {
        if !field.is("Sig") {
            continue;
        }
        let value = file.resolve(&field.value);
        let Some(dict) = value.as_dict() else {
            continue;
        };
        if let Some([_, _, o1, l1]) = read_byte_range(file, dict)
            && let Some(end) = o1.checked_add(l1)
        {
            out.push((field.name, end));
        }
    }
    out
}

/// Reads `/ByteRange [o0 l0 o1 l1]` as four non-negative `usize` values.
pub(super) fn read_byte_range(file: &File, dict: &Dict) -> Option<[usize; 4]> {
    let arr = file.get(dict, "ByteRange");
    let items = arr.as_array()?;
    if items.len() != 4 {
        return None;
    }
    let mut values = [0_usize; 4];
    for (slot, item) in values.iter_mut().zip(items.iter()) {
        let n = file.resolve(item).as_int()?;
        *slot = usize::try_from(n).ok()?;
    }
    Some(values)
}

fn field_map(fields: &[Field]) -> BTreeMap<String, Field> {
    fields
        .iter()
        .map(|field| (field.name.clone(), field.clone()))
        .collect()
}

fn has_signature_value(file: &File, field: &Field) -> bool {
    let value = file.resolve(&field.value);
    value
        .as_dict()
        .is_some_and(|dict| dict.contains_key("Contents") && dict.contains_key("ByteRange"))
}

fn is_doc_timestamp(file: &File, field: &Field) -> bool {
    let value = file.resolve(&field.value);
    let Some(dict) = value.as_dict() else {
        return false;
    };
    read::name(file, dict, "Type").as_deref() == Some("DocTimeStamp")
        || read::name(file, dict, "SubFilter").as_deref() == Some("ETSI.RFC3161")
}

fn page_content_differs(older: &File, old_page: &Page, newer: &File, new_page: &Page) -> bool {
    let old_content = read::page_content(older, old_page).unwrap_or_default();
    let new_content = read::page_content(newer, new_page).unwrap_or_default();
    if old_content != new_content {
        return true;
    }
    let old_media = old_page.media_box(older);
    let new_media = new_page.media_box(newer);
    if old_media != new_media {
        return true;
    }
    let old_crop = old_page.crop_box(older);
    let new_crop = new_page.crop_box(newer);
    old_crop != new_crop
}

fn annotations_differ(older: &File, old_page: &Page, newer: &File, new_page: &Page) -> bool {
    let extract = |file: &File, page: &Page| -> Vec<Dict> {
        read::array(file, page.dict(), "Annots")
            .into_iter()
            .filter_map(|item| {
                let dict = file.resolve(&item).as_dict()?.clone();
                // Widgets are tracked under form fields / signatures.
                if read::name(file, &dict, "Subtype").as_deref() == Some("Widget") {
                    return None;
                }
                Some(dict)
            })
            .collect()
    };
    extract(older, old_page) != extract(newer, new_page)
}

fn streams_equal(older: &File, a: &Object, newer: &File, b: &Object) -> bool {
    match (a, b) {
        (Object::Null, Object::Null) => true,
        (Object::Stream(sa), Object::Stream(sb)) => {
            older.stream_bytes(sa).data == newer.stream_bytes(sb).data
        }
        _ => a == b,
    }
}

fn objects_equal(older: &File, a: &Object, newer: &File, b: &Object) -> bool {
    match (a, b) {
        (Object::Stream(sa), Object::Stream(sb)) => {
            sa.dict == sb.dict && older.stream_raw(sa) == newer.stream_raw(sb)
        }
        _ => a == b,
    }
}

fn collect_referenced_objects(
    file: &File,
    object: Option<&Object>,
    seen: &mut BTreeSet<u32>,
    depth: usize,
) {
    const MAX_DEPTH: usize = 16;
    if depth >= MAX_DEPTH {
        return;
    }
    let Some(object) = object else {
        return;
    };
    match object {
        Object::Reference(id) => {
            if seen.insert(id.number) {
                let resolved = file.object(*id);
                collect_referenced_objects(file, Some(&resolved), seen, depth + 1);
            }
        }
        Object::Array(items) => {
            for item in items.iter() {
                collect_referenced_objects(file, Some(item), seen, depth + 1);
            }
        }
        Object::Dict(dict) => {
            for (_, value) in dict.iter() {
                collect_referenced_objects(file, Some(value), seen, depth + 1);
            }
        }
        Object::Stream(stream) => {
            for (_, value) in stream.dict.iter() {
                collect_referenced_objects(file, Some(value), seen, depth + 1);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::page_file;
    use crate::syntax::write::{WriteMode, WriteOptions, write};
    use crate::syntax::{Edit, PdfString};

    #[test]
    fn lists_and_extracts_incremental_revisions() {
        let base = page_file("", "BT ET", "");
        let v1_bytes = write(&base, &WriteOptions::default()).expect("writes v1");
        let v1 = File::open(Arc::from(v1_bytes.clone()), &OpenOptions::default()).expect("opens");

        let mut edit = Edit::new(&v1);
        let mut info = Dict::new();
        info.set("Title", PdfString::from_text("Updated"));
        let info_id = edit.add(info);
        edit.set_trailer_entry("Info", Some(info_id.into()));
        let v2_bytes = write(
            &edit.commit(),
            &WriteOptions {
                mode: WriteMode::Incremental,
                ..WriteOptions::default()
            },
        )
        .expect("writes v2");
        let v2 = File::open(Arc::from(v2_bytes), &OpenOptions::default()).expect("opens v2");

        let list = revisions(&v2);
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(list[0].byte_range, 0..v1_bytes.len());
        let extracted = extract_revision(&v2, 0).expect("rev 0");
        assert_eq!(extracted, v1_bytes);

        let reopened = open_revision(&v2, 0, &OpenOptions::default()).expect("opens rev 0");
        let diff = diff_revisions(&reopened, &v2);
        assert!(diff.changes.contains(&RevisionChange::MetadataChanged));
    }
}
