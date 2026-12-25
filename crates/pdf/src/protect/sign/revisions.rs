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

/// Maximum object graph recursion depth when comparing dictionaries, arrays, and streams.
const MAX_COMPARE_DEPTH: usize = 64;

/// Maximum object pairs visited in one deep semantic equality check.
const MAX_COMPARE_PAIRS: usize = 50_000;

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
    let mut flagged_pages: BTreeSet<usize> = BTreeSet::new();

    let old_fields_list = read_fields(older);
    let new_fields_list = read_fields(newer);
    let old_acro_widgets = collect_field_widget_ids(&old_fields_list);
    let new_acro_widgets = collect_field_widget_ids(&new_fields_list);
    let old_widget_pages = map_widgets_to_pages(older);
    let new_widget_pages = map_widgets_to_pages(newer);

    // 1. Page count and per-page content/resource/box/rotation/annotation changes.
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
            let unowned_widget_changed = unowned_widgets_differ(
                older,
                &old_page,
                &old_acro_widgets,
                newer,
                &new_page,
                &new_acro_widgets,
            );
            if page_content_differs(older, &old_page, newer, &new_page) || unowned_widget_changed {
                flagged_pages.insert(index);
            }
            if annotations_differ(older, &old_page, newer, &new_page) {
                changes.push(RevisionChange::AnnotationChanged { page: index });
                classify_non_widget_annotations(newer, &new_page, &mut classified_objects);
            } else {
                classify_non_widget_annotations(newer, &new_page, &mut classified_objects);
            }
        }
    }

    // 2. Form fields, widget visual integrity, and signatures.
    let old_fields = field_map(&old_fields_list);
    let new_fields = field_map(&new_fields_list);
    let mut any_legit_ap_update = false;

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
                // Signing an unsigned field or adding a new signature field. Verify that if the
                // widget already existed before signing, its /Rect was not stretched/moved.
                let rect_tampered = old_field.is_some_and(|of| {
                    existing_sig_widget_rect_changed(older, of, newer, new_field)
                });
                if rect_tampered {
                    flag_field_pages(
                        old_field,
                        Some(new_field),
                        &old_widget_pages,
                        &new_widget_pages,
                        &mut flagged_pages,
                    );
                } else {
                    collect_referenced_objects(
                        newer,
                        Some(&new_field.value),
                        &mut classified_objects,
                        0,
                    );
                    classify_field_appearances(newer, new_field, &mut classified_objects);
                    any_legit_ap_update = true;
                }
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
                if let Some(of) = old_field
                    && widgets_geometry_or_flags_differ(older, of, newer, new_field)
                {
                    flag_field_pages(
                        Some(of),
                        Some(new_field),
                        &old_widget_pages,
                        &new_widget_pages,
                        &mut flagged_pages,
                    );
                }
                continue;
            }
            if old_has_sig
                && new_has_sig
                && let Some(of) = old_field
            {
                let sig_val_changed = !deep_equal(older, &of.value, newer, &new_field.value);
                let widget_changed = widgets_visually_differ(older, of, newer, new_field);
                if sig_val_changed || widget_changed {
                    changes.push(RevisionChange::FormFieldChanged {
                        field: name.clone(),
                    });
                    flag_field_pages(
                        Some(of),
                        Some(new_field),
                        &old_widget_pages,
                        &new_widget_pages,
                        &mut flagged_pages,
                    );
                } else {
                    collect_referenced_objects(
                        newer,
                        Some(&new_field.value),
                        &mut classified_objects,
                        0,
                    );
                    classify_field_appearances(newer, new_field, &mut classified_objects);
                }
                continue;
            }
        }

        match old_field {
            None => {
                changes.push(RevisionChange::FormFieldChanged {
                    field: name.clone(),
                });
                // Adding a brand-new non-signature widget with visual appearance or non-empty Rect
                // onto an already-signed page alters the visual page rather than filling an
                // existing field.
                let adds_visible_overlay = new_field.widgets.iter().any(|(_, w)| {
                    w.contains_key("AP")
                        || read::rect(newer, w, "Rect").is_some_and(|r| !r.is_empty())
                });
                if adds_visible_overlay {
                    flag_field_pages(
                        None,
                        Some(new_field),
                        &old_widget_pages,
                        &new_widget_pages,
                        &mut flagged_pages,
                    );
                }
            }
            Some(of) => {
                let val_changed = !deep_equal(older, &of.value, newer, &new_field.value);
                let geom_or_flags_changed =
                    widgets_geometry_or_flags_differ(older, of, newer, new_field);
                let ap_or_as_changed =
                    widgets_appearance_or_state_differ(older, of, newer, new_field);
                let meta_changed = field_non_value_entries_differ(older, of, newer, new_field);

                if val_changed || geom_or_flags_changed || ap_or_as_changed || meta_changed {
                    changes.push(RevisionChange::FormFieldChanged {
                        field: name.clone(),
                    });
                }
                if geom_or_flags_changed || (!val_changed && ap_or_as_changed) {
                    // Unauthorized visual tampering: widget /Rect, /F, /MK, /BS, /A, /AA changed,
                    // or /AP / /AS changed without a field value update.
                    flag_field_pages(
                        Some(of),
                        Some(new_field),
                        &old_widget_pages,
                        &new_widget_pages,
                        &mut flagged_pages,
                    );
                } else {
                    if val_changed {
                        any_legit_ap_update = true;
                    }
                    classify_field_appearances(newer, new_field, &mut classified_objects);
                }
            }
        }
    }
    for (name, of) in &old_fields {
        if !new_fields.contains_key(name) {
            changes.push(RevisionChange::FormFieldChanged {
                field: name.clone(),
            });
            flag_field_pages(
                Some(of),
                None,
                &old_widget_pages,
                &new_widget_pages,
                &mut flagged_pages,
            );
        }
    }

    for page in flagged_pages {
        changes.push(RevisionChange::PageContentChanged { page });
    }

    // 3. Catalog entries: DSS, Metadata, AcroForm, Perms, etc.
    let old_root = older.root();
    let new_root = newer.root();
    if let Some(id) = newer.trailer().get("Root").and_then(Object::as_reference) {
        classified_objects.insert(id.number);
    }
    let old_dss = older.get(&old_root, "DSS");
    let new_dss = newer.get(&new_root, "DSS");
    if !deep_equal(older, &old_dss, newer, &new_dss) {
        changes.push(RevisionChange::DssAndVri);
        collect_referenced_objects(newer, new_root.get("DSS"), &mut classified_objects, 0);
    }
    let info_differs = !deep_equal(
        older,
        older.trailer().get("Info").unwrap_or(&Object::Null),
        newer,
        newer.trailer().get("Info").unwrap_or(&Object::Null),
    );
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

    // Classify AcroForm container and field group containers without blindly hiding /XFA tampering.
    classify_acroform(
        older,
        &old_root,
        newer,
        &new_root,
        any_legit_ap_update,
        &mut classified_objects,
        &mut changes,
    );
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
        if !deep_equal(
            older,
            old_root.get(&key).unwrap_or(&Object::Null),
            newer,
            new_root.get(&key).unwrap_or(&Object::Null),
        ) {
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
    let old_content = read::page_content(older, old_page).ok();
    let new_content = read::page_content(newer, new_page).ok();
    if old_content != new_content {
        return true;
    }
    if old_page.media_box(older) != new_page.media_box(newer) {
        return true;
    }
    if old_page.crop_box(older) != new_page.crop_box(newer) {
        return true;
    }
    let old_geom = old_page.geometry(older);
    let new_geom = new_page.geometry(newer);
    if old_geom.rotation() != new_geom.rotation()
        || (old_geom.user_unit() - new_geom.user_unit()).abs() > 1e-6
    {
        return true;
    }

    // Compare direct and inherited `/Resources` deeply (fonts, XObjects, ExtGStates, patterns,
    // shadings, color spaces, property lists) to defeat resource-swapping shadow attacks.
    let old_res = Object::Dict(read::page_resources(older, old_page));
    let new_res = Object::Dict(read::page_resources(newer, new_page));
    if !deep_equal(older, &old_res, newer, &new_res) {
        return true;
    }

    // Compare `/Rotate`, `/UserUnit`, `/BleedBox`, `/TrimBox`, `/ArtBox`, `/Group`, and any other
    // visual/action page attribute (direct or inherited).
    for key in [
        "Rotate", "UserUnit", "BleedBox", "TrimBox", "ArtBox", "Group", "AA", "B", "Trans", "Dur",
        "PZ", "VP",
    ] {
        let a = old_page.attribute(key).unwrap_or(&Object::Null);
        let b = new_page.attribute(key).unwrap_or(&Object::Null);
        if !deep_equal(older, a, newer, b) {
            return true;
        }
    }

    // Check any remaining keys on the page dictionary itself (excluding keys handled separately).
    const HANDLED_PAGE_KEYS: [&str; 18] = [
        "Type",
        "Parent",
        "Contents",
        "Resources",
        "MediaBox",
        "CropBox",
        "BleedBox",
        "TrimBox",
        "ArtBox",
        "Rotate",
        "UserUnit",
        "Group",
        "AA",
        "B",
        "Trans",
        "Dur",
        "PZ",
        "VP",
    ];
    let mut extra_keys: BTreeSet<String> = old_page
        .dict()
        .iter()
        .chain(new_page.dict().iter())
        .map(|(k, _)| k.to_text().into_owned())
        .collect();
    for k in HANDLED_PAGE_KEYS {
        extra_keys.remove(k);
    }
    extra_keys.remove("Annots");
    for key in extra_keys {
        let a = old_page.dict().get(&key).unwrap_or(&Object::Null);
        let b = new_page.dict().get(&key).unwrap_or(&Object::Null);
        if !deep_equal(older, a, newer, b) {
            return true;
        }
    }
    false
}

fn annotations_differ(older: &File, old_page: &Page, newer: &File, new_page: &Page) -> bool {
    let extract = |file: &File, page: &Page| -> Vec<Dict> {
        read::array(file, page.dict(), "Annots")
            .into_iter()
            .filter_map(|item| {
                let mut dict = file.resolve(&item).as_dict()?.clone();
                // Widgets are tracked under form fields / signatures (or unowned_widgets_differ).
                if read::name(file, &dict, "Subtype").as_deref() == Some("Widget") {
                    return None;
                }
                dict.remove("P");
                Some(dict)
            })
            .collect()
    };
    let old_annots = extract(older, old_page);
    let new_annots = extract(newer, new_page);
    if old_annots.len() != new_annots.len() {
        return true;
    }
    old_annots.into_iter().zip(new_annots).any(|(a, b)| {
        !deep_equal(
            older,
            &Object::Dict(Arc::new(a)),
            newer,
            &Object::Dict(Arc::new(b)),
        )
    })
}

fn classify_non_widget_annotations(file: &File, page: &Page, seen: &mut BTreeSet<u32>) {
    for item in read::array(file, page.dict(), "Annots") {
        let Some(dict) = file.resolve(&item).as_dict().cloned() else {
            continue;
        };
        if read::name(file, &dict, "Subtype").as_deref() == Some("Widget") {
            continue;
        }
        if let Some(id) = item.as_reference() {
            seen.insert(id.number);
        }
        collect_referenced_objects(file, dict.get("AP"), seen, 0);
        if let Some(popup_id) = dict.get("Popup").and_then(Object::as_reference) {
            seen.insert(popup_id.number);
        }
    }
}

fn collect_field_widget_ids(fields: &[Field]) -> BTreeSet<u32> {
    let mut ids = BTreeSet::new();
    for field in fields {
        if let Some(id) = field.id {
            ids.insert(id.number);
        }
        for (wid, _) in &field.widgets {
            if let Some(id) = wid {
                ids.insert(id.number);
            }
        }
    }
    ids
}

fn map_widgets_to_pages(file: &File) -> BTreeMap<u32, Vec<usize>> {
    let mut map: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for page_index in 0..file.page_count() {
        let Ok(page) = file.page(page_index) else {
            continue;
        };
        for item in read::array(file, page.dict(), "Annots") {
            if let Some(id) = item.as_reference() {
                let pages = map.entry(id.number).or_default();
                if !pages.contains(&page_index) {
                    pages.push(page_index);
                }
            }
        }
    }
    map
}

fn unowned_widgets_differ(
    older: &File,
    old_page: &Page,
    old_acro_widgets: &BTreeSet<u32>,
    newer: &File,
    new_page: &Page,
    new_acro_widgets: &BTreeSet<u32>,
) -> bool {
    let collect_unowned = |file: &File, page: &Page, owned: &BTreeSet<u32>| -> Vec<Dict> {
        read::array(file, page.dict(), "Annots")
            .into_iter()
            .filter_map(|item| {
                if let Some(id) = item.as_reference()
                    && owned.contains(&id.number)
                {
                    return None;
                }
                let mut dict = file.resolve(&item).as_dict()?.clone();
                if read::name(file, &dict, "Subtype").as_deref() != Some("Widget") {
                    return None;
                }
                dict.remove("P");
                Some(dict)
            })
            .collect()
    };
    let a = collect_unowned(older, old_page, old_acro_widgets);
    let b = collect_unowned(newer, new_page, new_acro_widgets);
    if a.len() != b.len() {
        return true;
    }
    a.into_iter().zip(b).any(|(da, db)| {
        !deep_equal(
            older,
            &Object::Dict(Arc::new(da)),
            newer,
            &Object::Dict(Arc::new(db)),
        )
    })
}

fn existing_sig_widget_rect_changed(
    older: &File,
    old_field: &Field,
    newer: &File,
    new_field: &Field,
) -> bool {
    if old_field.widgets.len() != new_field.widgets.len() {
        return true;
    }
    for ((old_id, old_w), (new_id, new_w)) in old_field.widgets.iter().zip(&new_field.widgets) {
        if old_id.map(|i| i.number) != new_id.map(|i| i.number) {
            return true;
        }
        if read::rect(older, old_w, "Rect") != read::rect(newer, new_w, "Rect") {
            return true;
        }
    }
    false
}

fn widgets_geometry_or_flags_differ(
    older: &File,
    old_field: &Field,
    newer: &File,
    new_field: &Field,
) -> bool {
    if old_field.widgets.len() != new_field.widgets.len() {
        return true;
    }
    for ((old_id, old_w), (new_id, new_w)) in old_field.widgets.iter().zip(&new_field.widgets) {
        if old_id.map(|i| i.number) != new_id.map(|i| i.number) {
            return true;
        }
        if read::rect(older, old_w, "Rect") != read::rect(newer, new_w, "Rect") {
            return true;
        }
        if read::int(older, old_w, "F").unwrap_or(0) != read::int(newer, new_w, "F").unwrap_or(0) {
            return true;
        }
        for key in ["MK", "BS", "Border", "C", "A", "AA", "OC"] {
            let a = old_w.get(key).unwrap_or(&Object::Null);
            let b = new_w.get(key).unwrap_or(&Object::Null);
            if !deep_equal(older, a, newer, b) {
                return true;
            }
        }
    }
    false
}

fn widgets_appearance_or_state_differ(
    older: &File,
    old_field: &Field,
    newer: &File,
    new_field: &Field,
) -> bool {
    if old_field.widgets.len() != new_field.widgets.len() {
        return true;
    }
    for ((_, old_w), (_, new_w)) in old_field.widgets.iter().zip(&new_field.widgets) {
        for key in ["AP", "AS"] {
            let a = old_w.get(key).unwrap_or(&Object::Null);
            let b = new_w.get(key).unwrap_or(&Object::Null);
            if !deep_equal(older, a, newer, b) {
                return true;
            }
        }
    }
    false
}

fn widgets_visually_differ(
    older: &File,
    old_field: &Field,
    newer: &File,
    new_field: &Field,
) -> bool {
    widgets_geometry_or_flags_differ(older, old_field, newer, new_field)
        || widgets_appearance_or_state_differ(older, old_field, newer, new_field)
}

fn field_non_value_entries_differ(
    older: &File,
    old_field: &Field,
    newer: &File,
    new_field: &Field,
) -> bool {
    for key in ["FT", "Ff", "DV", "Opt", "MaxLen", "DA", "Q", "DS", "RV"] {
        let a = old_field.dict.get(key).unwrap_or(&Object::Null);
        let b = new_field.dict.get(key).unwrap_or(&Object::Null);
        if !deep_equal(older, a, newer, b) {
            return true;
        }
    }
    false
}

fn classify_field_appearances(file: &File, field: &Field, seen: &mut BTreeSet<u32>) {
    collect_referenced_objects(file, field.dict.get("AP"), seen, 0);
    for (_, w) in &field.widgets {
        collect_referenced_objects(file, w.get("AP"), seen, 0);
    }
}

fn flag_field_pages(
    old_field: Option<&Field>,
    new_field: Option<&Field>,
    old_widget_pages: &BTreeMap<u32, Vec<usize>>,
    new_widget_pages: &BTreeMap<u32, Vec<usize>>,
    flagged: &mut BTreeSet<usize>,
) {
    let mut any = false;
    let mut record = |file_pages: &BTreeMap<u32, Vec<usize>>, field: &Field| {
        if let Some(fid) = field.id
            && let Some(pages) = file_pages.get(&fid.number)
        {
            for &p in pages {
                flagged.insert(p);
                any = true;
            }
        }
        for (wid, _) in &field.widgets {
            if let Some(id) = wid
                && let Some(pages) = file_pages.get(&id.number)
            {
                for &p in pages {
                    flagged.insert(p);
                    any = true;
                }
            }
        }
    };
    if let Some(of) = old_field {
        record(old_widget_pages, of);
    }
    if let Some(nf) = new_field {
        record(new_widget_pages, nf);
    }
    if !any {
        flagged.insert(0);
    }
}

fn classify_acroform(
    older: &File,
    old_root: &Dict,
    newer: &File,
    new_root: &Dict,
    allow_dr_growth: bool,
    classified: &mut BTreeSet<u32>,
    changes: &mut Vec<RevisionChange>,
) {
    if let Some(id) = new_root.get("AcroForm").and_then(Object::as_reference) {
        classified.insert(id.number);
    }
    let old_acro = older
        .get(old_root, "AcroForm")
        .as_dict()
        .cloned()
        .unwrap_or_default();
    let new_acro = newer
        .get(new_root, "AcroForm")
        .as_dict()
        .cloned()
        .unwrap_or_default();

    // Detect any tampering with `/AcroForm /XFA`.
    if !deep_equal(
        older,
        old_acro.get("XFA").unwrap_or(&Object::Null),
        newer,
        new_acro.get("XFA").unwrap_or(&Object::Null),
    ) {
        changes.push(RevisionChange::CatalogEntryChanged {
            key: "AcroForm.XFA".into(),
        });
    } else {
        collect_referenced_objects(newer, new_acro.get("XFA"), classified, 0);
    }

    // Classify `/DR` when unchanged or legitimately extended for regenerated field appearances.
    let dr_unchanged = deep_equal(
        older,
        old_acro.get("DR").unwrap_or(&Object::Null),
        newer,
        new_acro.get("DR").unwrap_or(&Object::Null),
    );
    if dr_unchanged || allow_dr_growth {
        collect_referenced_objects(newer, new_acro.get("DR"), classified, 0);
    }

    // Classify intermediate field group nodes along `/Fields` -> `/Kids`.
    if let Some(fields_arr) = newer.get(&new_acro, "Fields").as_array() {
        let mut stack: Vec<(Object, usize)> =
            fields_arr.iter().map(|o| (o.clone(), 0_usize)).collect();
        let mut visited = BTreeSet::new();
        while let Some((obj, depth)) = stack.pop() {
            if depth > 64 {
                continue;
            }
            if let Some(id) = obj.as_reference() {
                if !visited.insert(id.number) {
                    continue;
                }
                classified.insert(id.number);
            }
            if let Object::Dict(dict) = newer.resolve(&obj)
                && let Object::Array(kids) = newer.get(&dict, "Kids")
            {
                for kid in kids.iter() {
                    stack.push((kid.clone(), depth + 1));
                }
            }
        }
    }
}

fn deep_equal(older: &File, a: &Object, newer: &File, b: &Object) -> bool {
    let mut seen = BTreeSet::new();
    let mut budget = MAX_COMPARE_PAIRS;
    deep_equal_inner(older, a, newer, b, &mut seen, &mut budget, 0)
}

fn deep_equal_inner(
    older: &File,
    a: &Object,
    newer: &File,
    b: &Object,
    seen: &mut BTreeSet<(u32, u32)>,
    budget: &mut usize,
    depth: usize,
) -> bool {
    if *budget == 0 || depth > MAX_COMPARE_DEPTH {
        return false;
    }
    *budget -= 1;

    if let (Object::Reference(ia), Object::Reference(ib)) = (a, b) {
        if !seen.insert((ia.number, ib.number)) {
            return true;
        }
        let oa = older.object(*ia);
        let ob = newer.object(*ib);
        return deep_equal_inner(older, &oa, newer, &ob, seen, budget, depth + 1);
    }

    let ra = older.resolve(a);
    let rb = newer.resolve(b);
    match (&ra, &rb) {
        (Object::Null, Object::Null) => true,
        (Object::Bool(x), Object::Bool(y)) => x == y,
        (Object::Int(x), Object::Int(y)) => x == y,
        (Object::Real(x), Object::Real(y)) => x == y,
        (Object::Int(x), Object::Real(y)) => (*x as f64) == y.value(),
        (Object::Real(x), Object::Int(y)) => x.value() == (*y as f64),
        (Object::Name(x), Object::Name(y)) => x == y,
        (Object::String(x), Object::String(y)) => x == y,
        (Object::Array(xa), Object::Array(xb)) => {
            xa.len() == xb.len()
                && xa
                    .iter()
                    .zip(xb.iter())
                    .all(|(va, vb)| deep_equal_inner(older, va, newer, vb, seen, budget, depth + 1))
        }
        (Object::Dict(da), Object::Dict(db)) => {
            dicts_deep_equal(older, da, newer, db, &[], seen, budget, depth + 1)
        }
        (Object::Stream(sa), Object::Stream(sb)) => {
            let da = older.stream_bytes(sa);
            let db = newer.stream_bytes(sb);
            let bytes_match = if da.error.is_none() && db.error.is_none() {
                da.data == db.data
            } else {
                older.stream_raw(sa) == newer.stream_raw(sb)
            };
            bytes_match
                && dicts_deep_equal(
                    older,
                    &sa.dict,
                    newer,
                    &sb.dict,
                    &["Length", "Filter", "DecodeParms"],
                    seen,
                    budget,
                    depth + 1,
                )
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn dicts_deep_equal(
    older: &File,
    da: &Dict,
    newer: &File,
    db: &Dict,
    skip_keys: &[&str],
    seen: &mut BTreeSet<(u32, u32)>,
    budget: &mut usize,
    depth: usize,
) -> bool {
    if depth > MAX_COMPARE_DEPTH {
        return false;
    }
    let mut keys: BTreeSet<&[u8]> = BTreeSet::new();
    for (k, _) in da.iter() {
        if !skip_keys.iter().any(|s| s.as_bytes() == k.as_bytes()) {
            keys.insert(k.as_bytes());
        }
    }
    for (k, _) in db.iter() {
        if !skip_keys.iter().any(|s| s.as_bytes() == k.as_bytes()) {
            keys.insert(k.as_bytes());
        }
    }
    for key in keys {
        let va = da.get_bytes(key).unwrap_or(&Object::Null);
        let vb = db.get_bytes(key).unwrap_or(&Object::Null);
        if !deep_equal_inner(older, va, newer, vb, seen, budget, depth) {
            return false;
        }
    }
    true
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

    #[test]
    fn detects_shadow_attacks_on_resources_inherited_pages_boxes_rotation_and_widgets() {
        use crate::protect::testing::{open_text, page_file_with, stream};
        use crate::syntax::Stream;

        let inc_save = |file: &File| -> File {
            let bytes = write(
                file,
                &WriteOptions {
                    mode: WriteMode::Incremental,
                    ..WriteOptions::default()
                },
            )
            .expect("incremental write");
            File::open(Arc::from(bytes), &OpenOptions::default()).expect("reopens")
        };

        // 1. Resource-swap shadow attack: two images pre-exist before signing; incremental update
        // swaps page /Resources /XObject /Im1 from 6 0 R to 7 0 R without touching /Contents!
        let im_orig = stream(
            "/Type/XObject/Subtype/Image/Width 1/Height 1/BitsPerComponent 8/ColorSpace/DeviceGray",
            "\x10",
        );
        let im_shadow = stream(
            "/Type/XObject/Subtype/Image/Width 1/Height 1/BitsPerComponent 8/ColorSpace/DeviceGray",
            "\x70",
        );
        let base_raw = format!(
            "1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj \
             2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1/MediaBox[0 0 100 100]>>endobj \
             3 0 obj<</Type/Page/Parent 2 0 R/Resources<</XObject<</Im1 6 0 R>>>>/Contents 5 0 R>>endobj \
             5 0 obj{}endobj \
             6 0 obj{im_orig}endobj \
             7 0 obj{im_shadow}endobj",
            stream("", "q 100 0 0 100 0 0 cm /Im1 Do Q")
        );
        let v1_bytes = write(&open_text(&base_raw), &WriteOptions::default()).expect("v1");
        let v1 = File::open(Arc::from(v1_bytes), &OpenOptions::default()).expect("opens v1");

        let mut edit = Edit::new(&v1);
        let page_id = v1.page(0).expect("page").id().expect("page id");
        let mut xobjs = Dict::new();
        xobjs.set("Im1", ObjRef::new(7, 0));
        let mut res = Dict::new();
        res.set("XObject", xobjs);
        edit.update_dict(page_id, |d| d.set("Resources", res))
            .expect("swaps resource");
        let v2_res = inc_save(&edit.commit());
        let diff_res = diff_revisions(&v1, &v2_res);
        assert!(
            diff_res
                .changes
                .contains(&RevisionChange::PageContentChanged { page: 0 }),
            "expected PageContentChanged for /Resources swap, got {diff_res:?}"
        );

        // 2. Inherited /Pages /Resources modification & /Rotate / /UserUnit / /TrimBox changes.
        let mut edit_tree = Edit::new(&v1);
        edit_tree
            .update_dict(ObjRef::new(2, 0), |d| d.set("Rotate", 90))
            .expect("rotates parent Pages node");
        let v2_rot = inc_save(&edit_tree.commit());
        assert!(
            diff_revisions(&v1, &v2_rot)
                .changes
                .contains(&RevisionChange::PageContentChanged { page: 0 })
        );

        let mut edit_box = Edit::new(&v1);
        edit_box
            .update_dict(page_id, |d| {
                d.set("UserUnit", 2);
                d.set(
                    "TrimBox",
                    vec![
                        Object::Int(5),
                        Object::Int(5),
                        Object::Int(95),
                        Object::Int(95),
                    ],
                );
            })
            .expect("updates UserUnit & TrimBox");
        let v2_box = inc_save(&edit_box.commit());
        assert!(
            diff_revisions(&v1, &v2_box)
                .changes
                .contains(&RevisionChange::PageContentChanged { page: 0 })
        );

        // 3. Widget appearance/rect tampering without value update vs legitimate value update.
        let ap_v1 = stream("/Type/XObject/Subtype/Form/BBox[0 0 80 20]", "0 g");
        let field_doc = page_file_with(
            "/AcroForm<</Fields[6 0 R]>>",
            "/Annots[6 0 R]",
            "BT ET",
            &format!(
                "5 0 obj{ap_v1}endobj \
                 6 0 obj<</Type/Annot/Subtype/Widget/FT/Tx/T(amount)/V($90)/Rect[10 10 90 30]/F 4/AP<</N 5 0 R>>>>endobj"
            ),
        );
        let fv1_bytes = write(&field_doc, &WriteOptions::default()).expect("fv1");
        let fv1 = File::open(Arc::from(fv1_bytes), &OpenOptions::default()).expect("opens fv1");

        // Tamper with widget /AP while leaving /V ($90) unchanged -> must report PageContentChanged!
        let mut tamper_ap = Edit::new(&fv1);
        let mut fake_form = Dict::new();
        fake_form.set("Type", Object::name("XObject"));
        fake_form.set("Subtype", Object::name("Form"));
        fake_form.set(
            "BBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(80),
                Object::Int(20),
            ],
        );
        let fake_ap = tamper_ap.add(Stream::new(fake_form, b"1 0 0 rg 0 0 80 20 re f".to_vec()));
        tamper_ap
            .update_dict(ObjRef::new(6, 0), |d| {
                let mut ap = Dict::new();
                ap.set("N", fake_ap);
                d.set("AP", ap);
            })
            .expect("tampers AP");
        let fv2_tampered = inc_save(&tamper_ap.commit());
        let diff_tamper = diff_revisions(&fv1, &fv2_tampered);
        assert!(
            diff_tamper
                .changes
                .contains(&RevisionChange::PageContentChanged { page: 0 }),
            "non-value widget /AP spoof must report PageContentChanged: {diff_tamper:?}"
        );

        // Legitimate form fill: /V changes to ($120) and /AP updates while /Rect and /F stay intact.
        let mut legit_fill = Edit::new(&fv1);
        let mut new_form = Dict::new();
        new_form.set("Type", Object::name("XObject"));
        new_form.set("Subtype", Object::name("Form"));
        new_form.set(
            "BBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(80),
                Object::Int(20),
            ],
        );
        let new_ap = legit_fill.add(Stream::new(new_form, b"0.2 g".to_vec()));
        legit_fill
            .update_dict(ObjRef::new(6, 0), |d| {
                d.set("V", PdfString::from_text("$120"));
                let mut ap = Dict::new();
                ap.set("N", new_ap);
                d.set("AP", ap);
            })
            .expect("fills field");
        let fv2_legit = inc_save(&legit_fill.commit());
        let diff_legit = diff_revisions(&fv1, &fv2_legit);
        assert_eq!(
            diff_legit.changes,
            vec![RevisionChange::FormFieldChanged {
                field: "amount".into()
            }],
            "legitimate form fill with regenerated AP must only report FormFieldChanged: {diff_legit:?}"
        );
    }
}
