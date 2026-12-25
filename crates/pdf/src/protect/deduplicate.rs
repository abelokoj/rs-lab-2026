//! Merging identical indirect resources and streams across a document.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use rupdf_codec::crypto::sha256;
use rupdf_core::CancelToken;

use super::ProtectError;
use crate::syntax::{Dict, Edit, File, ObjRef, Object, Stream};

/// Fixed-point passes so parent containers whose children merged become eligible to merge too.
const MAX_PASSES: usize = 16;

/// Object recursion depth when hashing or rewriting references.
const MAX_DEPTH: usize = 256;

/// Dictionary `/Type` values that carry identity of their own and must never be merged.
const UNIQUE_TYPES: [&str; 10] = [
    "Page",
    "Pages",
    "Catalog",
    "OCG",
    "StructElem",
    "StructTreeRoot",
    "Annot",
    "Sig",
    "DocTimeStamp",
    "XRef",
];

/// Whether [`deduplicate`] compares stream payloads as well as non-stream objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StreamDeduplication {
    /// Merge both identical non-stream objects and identical streams (images, fonts, forms, ICC).
    #[default]
    IncludeStreams,
    /// Merge only identical dictionaries, arrays, and scalars; leave streams separate.
    NonStreamsOnly,
}

/// Options for [`deduplicate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DeduplicateOptions {
    /// Whether streams participate in deduplication.
    pub streams: StreamDeduplication,
}

/// Summary of what [`deduplicate`] merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DeduplicateReport {
    /// Number of duplicate indirect objects eliminated.
    pub merged_objects: usize,
    /// Number of duplicate streams eliminated.
    pub merged_streams: usize,
    /// Approximate stream bytes saved by dropping duplicate streams.
    pub saved_stream_bytes: usize,
}

/// Merges identical indirect objects and streams (fonts, images, color spaces, ICC profiles,
/// graphics states, forms, shadings, patterns) into single canonical objects and returns a new
/// [`File`].
///
/// # Errors
///
/// Fails if `cancel` is cancelled.
pub fn deduplicate(
    file: &File,
    options: &DeduplicateOptions,
    cancel: &CancelToken,
) -> Result<(File, DeduplicateReport), ProtectError> {
    cancel.check()?;
    let mut current = file.clone();
    let mut report = DeduplicateReport::default();

    for _ in 0..MAX_PASSES {
        cancel.check()?;
        let ids = current.object_ids();
        let mut by_digest: HashMap<[u8; 32], Vec<(ObjRef, Object)>> = HashMap::new();
        let mut replacements: HashMap<u32, ObjRef> = HashMap::new();

        for id in &ids {
            let obj = current.object(*id);
            if !is_deduplicable(&current, &obj, options.streams) {
                continue;
            }
            let digest = canonical_digest(&current, &obj);
            let bucket = by_digest.entry(digest).or_default();
            if let Some((canonical_ref, _)) = bucket
                .iter()
                .find(|(_, existing)| objects_identical(&current, existing, &obj))
            {
                replacements.insert(id.number, *canonical_ref);
                report.merged_objects += 1;
                if let Object::Stream(stream) = &obj {
                    report.merged_streams += 1;
                    report.saved_stream_bytes += stream.data.len();
                }
            } else {
                bucket.push((*id, obj));
            }
        }

        if replacements.is_empty() {
            break;
        }

        let mut edit = Edit::new(&current);
        for id in &ids {
            if replacements.contains_key(&id.number) {
                edit.delete(*id);
                continue;
            }
            let obj = current.object(*id);
            if let Some(updated) = rewrite_refs(&obj, &replacements, 0) {
                edit.set(*id, updated);
            }
        }
        // Also update trailer references if any pointed to a merged object.
        for (key, value) in current.trailer().iter() {
            if let Some(updated) = rewrite_refs(value, &replacements, 0) {
                edit.set_trailer_entry(&key.to_text(), Some(updated));
            }
        }
        current = edit.commit();
    }

    Ok((current, report))
}

fn is_deduplicable(file: &File, object: &Object, streams: StreamDeduplication) -> bool {
    match object {
        Object::Null => false,
        Object::Stream(stream) => {
            if streams == StreamDeduplication::NonStreamsOnly {
                return false;
            }
            if stream.dict.is_type("ObjStm") || stream.dict.is_type("XRef") {
                return false;
            }
            !has_unique_type(file, &stream.dict)
        }
        Object::Dict(dict) => {
            if has_unique_type(file, dict) {
                return false;
            }
            // Form fields, outline nodes, and page tree nodes with /Parent carry tree identity.
            if dict.contains_key("Parent")
                || dict.contains_key("P")
                || dict.contains_key("ByteRange")
            {
                return false;
            }
            true
        }
        _ => true,
    }
}

fn has_unique_type(file: &File, dict: &Dict) -> bool {
    dict.get("Type")
        .map(|v| file.resolve(v))
        .and_then(|v| v.as_name().cloned())
        .is_some_and(|name| UNIQUE_TYPES.iter().any(|t| name == *t))
}

fn canonical_digest(file: &File, object: &Object) -> [u8; 32] {
    let mut buf = Vec::new();
    encode_canonical(file, object, &mut buf, 0);
    sha256(&buf)
}

fn encode_canonical(file: &File, object: &Object, out: &mut Vec<u8>, depth: usize) {
    if depth >= MAX_DEPTH {
        out.push(0xFF);
        return;
    }
    match object {
        Object::Null => out.push(0),
        Object::Bool(b) => {
            out.push(1);
            out.push(u8::from(*b));
        }
        Object::Int(i) => {
            out.push(2);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Object::Real(r) => {
            out.push(3);
            out.extend_from_slice(&r.value().to_bits().to_le_bytes());
        }
        Object::String(s) => {
            out.push(4);
            out.extend_from_slice(&(s.as_bytes().len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        Object::Name(n) => {
            out.push(5);
            out.extend_from_slice(&(n.as_bytes().len() as u64).to_le_bytes());
            out.extend_from_slice(n.as_bytes());
        }
        Object::Reference(r) => {
            out.push(6);
            out.extend_from_slice(&r.number.to_le_bytes());
        }
        Object::Array(items) => {
            out.push(7);
            out.extend_from_slice(&(items.len() as u64).to_le_bytes());
            for item in items.iter() {
                encode_canonical(file, item, out, depth + 1);
            }
        }
        Object::Dict(dict) => {
            out.push(8);
            encode_dict_canonical(file, dict, out, depth + 1, false);
        }
        Object::Stream(stream) => {
            out.push(9);
            encode_dict_canonical(file, &stream.dict, out, depth + 1, true);
            let raw = file.stream_raw(stream);
            out.extend_from_slice(&sha256(&raw));
            out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        }
    }
}

fn encode_dict_canonical(
    file: &File,
    dict: &Dict,
    out: &mut Vec<u8>,
    depth: usize,
    ignore_length: bool,
) {
    // Sort keys so dictionaries with the same entries in different orders produce the same hash.
    let mut sorted: BTreeMap<&[u8], &Object> = BTreeMap::new();
    for (k, v) in dict.iter() {
        if ignore_length && *k == "Length" {
            continue;
        }
        sorted.insert(k.as_bytes(), v);
    }
    out.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
    for (k, v) in sorted {
        out.extend_from_slice(&(k.len() as u64).to_le_bytes());
        out.extend_from_slice(k);
        encode_canonical(file, v, out, depth + 1);
    }
}

fn objects_identical(file: &File, a: &Object, b: &Object) -> bool {
    match (a, b) {
        (Object::Stream(sa), Object::Stream(sb)) => {
            let mut da = sa.dict.clone();
            let mut db = sb.dict.clone();
            da.remove("Length");
            db.remove("Length");
            da == db && file.stream_raw(sa) == file.stream_raw(sb)
        }
        _ => a == b,
    }
}

/// Replaces references according to `map`; returns `None` if nothing inside `object` changed.
fn rewrite_refs(object: &Object, map: &HashMap<u32, ObjRef>, depth: usize) -> Option<Object> {
    if depth >= MAX_DEPTH {
        return None;
    }
    match object {
        Object::Reference(id) => map.get(&id.number).map(|&target| Object::Reference(target)),
        Object::Array(items) => {
            let mut changed = false;
            let mut out = Vec::with_capacity(items.len());
            for item in items.iter() {
                if let Some(rep) = rewrite_refs(item, map, depth + 1) {
                    changed = true;
                    out.push(rep);
                } else {
                    out.push(item.clone());
                }
            }
            changed.then(|| Object::Array(Arc::new(out)))
        }
        Object::Dict(dict) => {
            rewrite_dict_refs(dict, map, depth + 1).map(|d| Object::Dict(Arc::new(d)))
        }
        Object::Stream(stream) => rewrite_dict_refs(&stream.dict, map, depth + 1).map(|dict| {
            let mut cloned = Stream::clone(stream);
            cloned.dict = dict;
            Object::Stream(Arc::new(cloned))
        }),
        _ => None,
    }
}

fn rewrite_dict_refs(dict: &Dict, map: &HashMap<u32, ObjRef>, depth: usize) -> Option<Dict> {
    let mut changed = false;
    let mut out = Dict::new();
    for (k, v) in dict.iter() {
        if let Some(rep) = rewrite_refs(v, map, depth) {
            changed = true;
            out.insert(k.clone(), rep);
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::{open_text, stream};

    #[test]
    fn merges_duplicate_images_and_then_their_identical_resource_dicts() {
        let img = stream(
            "/Type/XObject/Subtype/Image/Width 2/Height 2/BitsPerComponent 8/ColorSpace/DeviceGray",
            "abcd",
        );
        let file = open_text(&format!(
            "1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj \
             2 0 obj<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2/MediaBox[0 0 10 10]>>endobj \
             3 0 obj<</Type/Page/Parent 2 0 R/Resources 7 0 R>>endobj \
             4 0 obj<</Type/Page/Parent 2 0 R/Resources 8 0 R>>endobj \
             5 0 obj{img}endobj \
             6 0 obj{img}endobj \
             7 0 obj<</XObject<</Im1 5 0 R>>>>endobj \
             8 0 obj<</XObject<</Im1 6 0 R>>>>endobj"
        ));
        let (merged, report) = deduplicate(
            &file,
            &DeduplicateOptions::default(),
            &CancelToken::default(),
        )
        .expect("deduplicates");
        // Pass 1 merges images 5 & 6; Pass 2 merges resource dicts 7 & 8!
        assert_eq!(report.merged_streams, 1);
        assert_eq!(report.merged_objects, 2);
        assert_eq!(report.saved_stream_bytes, 4);
        assert_eq!(
            merged.page(0).expect("p0").dict().get("Resources"),
            merged.page(1).expect("p1").dict().get("Resources")
        );
    }
}
