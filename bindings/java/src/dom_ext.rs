//! JNI entry points for `DOM` (XML/HTML tree parsing, traversal, editing, and serialization),
//! `Story` DOM inspection, and `BarcodeInfo` (encoding/decoding binary payloads, ECI, bounds,
//! `Pixmap`, `DisplayList`, and SVG output).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use jni::EnvUnowned;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jfloat, jint, jlong};
use rupdf_barcode::{
    BarcodeFormat, DecodeOptions as BarcodeDecodeOptions, EncodeOptions as BarcodeEncodeOptions,
    decode_display_list, decode_page, decode_pixmap, encode_bytes,
};
use rupdf_core::xml::{
    Document as XmlDocument, Node as XmlNode, NodeKind as XmlNodeKind, escape_attribute,
    escape_text,
};
use rupdf_reflow::html::{Dom, NodeId as DomNodeId};
use serde::Serialize;

use crate::convert::{
    new_byte_array, new_jstring, quad_to_array, read_bytes, read_opt_string, read_string,
    rect_from_coords, rect_to_array, to_json_jstring,
};
use crate::error::{BindingResult, JniBindingError, ThrowRuPdfException};
use crate::handles::{DomSession, HandleEntry, global_handles};

// ---------------------------------------------------------------------------
// DOM (XML & HTML tree wrapper)
// ---------------------------------------------------------------------------

/// Parses XML or HTML UTF-8 bytes into an editable [`DomSession`] handle (`strict_xml`: `true` rejects malformed XML).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domParse<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    bytes: JByteArray<'local>,
    strict_xml: jni::sys::jboolean,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let raw = read_bytes(env, &bytes, "bytes")?;
            let session = parse_dom_session(&raw, strict_xml)?;
            Ok(global_handles().insert(HandleEntry::Dom(Arc::new(Mutex::new(session)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Extracts a snapshot [`DomSession`] handle from an existing `Story`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_storyGetDom<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    story_handle: jlong,
) -> jlong {
    unowned_env
        .with_env(|_env| -> BindingResult<jlong> {
            let story = global_handles().story(story_handle)?;
            let mut guard = story.lock().expect("story lock poisoned");
            let cloned_dom = guard.dom_mut().clone();
            drop(guard);
            let common_attrs = [
                "id", "class", "style", "href", "src", "alt", "title", "name", "value", "type",
                "lang", "dir", "width", "height", "colspan", "rowspan",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            let session = DomSession::from_dom(cloned_dom, &common_attrs);
            Ok(global_handles().insert(HandleEntry::Dom(Arc::new(Mutex::new(session)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Navigates from `node_id` (`0`=rootElement, `1`=body, `2`=firstChild, `3`=lastChild,
/// `4`=nextSibling, `5`=prevSibling, `6`=parent) and returns the target node ID, or `-1` if none.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domNavigate<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
    op: jint,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let dom_arc = global_handles().dom(handle)?;
            let mut guard = dom_arc.lock().expect("dom session lock poisoned");
            let target = match op {
                0 => {
                    let doc_root = guard.dom.root();
                    guard
                        .dom
                        .children(doc_root)
                        .find(|&n| guard.dom.name(n).is_some())
                        .or(Some(doc_root))
                }
                1 => Some(guard.dom.body()),
                2 => {
                    let cur = guard.resolve(node_id)?;
                    guard.dom.first_child(cur)
                }
                3 => {
                    let cur = guard.resolve(node_id)?;
                    guard.dom.last_child(cur)
                }
                4 => {
                    let cur = guard.resolve(node_id)?;
                    guard.dom.next_sibling(cur)
                }
                5 => {
                    let cur = guard.resolve(node_id)?;
                    guard.dom.previous_sibling(cur)
                }
                6 => {
                    let cur = guard.resolve(node_id)?;
                    guard.dom.parent(cur).filter(|&p| p != guard.dom.root())
                }
                _ => None,
            };
            Ok(target.map_or(-1, |nid| guard.intern(nid)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Searches descendants (`is_next == false`) or following document nodes (`is_next == true`) for
/// `(tag, attr, value)` and returns the matched node ID, or `-1` if not found.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domFind<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
    is_next: jni::sys::jboolean,
    tag: JString<'local>,
    attr: JString<'local>,
    val: JString<'local>,
) -> jint {
    unowned_env
        .with_env(|env| -> BindingResult<jint> {
            let tag_str = read_opt_string(env, &tag)?.unwrap_or_default();
            let attr_opt = read_opt_string(env, &attr)?;
            let val_opt = read_opt_string(env, &val)?;
            let dom_arc = global_handles().dom(handle)?;
            let mut guard = dom_arc.lock().expect("dom session lock poisoned");
            let start = guard.resolve(node_id)?;
            let attr_filter = attr_opt
                .as_deref()
                .filter(|a| !a.is_empty())
                .map(|a| (a, val_opt.as_deref()));
            let found = if is_next {
                guard.dom.find_next(start, &tag_str, attr_filter)
            } else if !tag_str.is_empty()
                && guard
                    .original_tags
                    .get(&start)
                    .is_some_and(|orig| orig == &tag_str)
            {
                // Also support exact case-sensitive XML tag search via descendants.
                guard.dom.find(start, &tag_str, attr_filter)
            } else {
                guard.dom.find(start, &tag_str, attr_filter)
            };
            Ok(found.map_or(-1, |nid| guard.intern(nid)))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the node kind (`0`=Document, `1`=Element, `2`=Text).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domNodeKind<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let dom_arc = global_handles().dom(handle)?;
            let guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = guard.resolve(node_id)?;
            let kind = if nid == guard.dom.root() {
                0
            } else if guard.dom.name(nid).is_some() {
                1
            } else {
                2
            };
            Ok(kind)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the element tag name of `node_id`, or null for text/document nodes.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domGetTag<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let dom_arc = global_handles().dom(handle)?;
            let guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = guard.resolve(node_id)?;
            if let Some(orig) = guard.original_tags.get(&nid) {
                return new_jstring(env, orig);
            }
            match guard.dom.name(nid) {
                Some(name) => new_jstring(env, name),
                None => Ok(JString::default()),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns the joined text content of `node_id`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domGetText<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let dom_arc = global_handles().dom(handle)?;
            let guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = guard.resolve(node_id)?;
            new_jstring(env, &guard.dom.text(nid))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Replaces the text content of `node_id`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domSetText<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
    text: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let val = read_opt_string(env, &text)?.unwrap_or_default();
            let dom_arc = global_handles().dom(handle)?;
            let mut guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = guard.resolve(node_id)?;
            guard.dom.set_text(nid, val)?;
            let children: Vec<DomNodeId> = guard.dom.children(nid).collect();
            for c in children {
                let _ = guard.intern(c);
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Returns an attribute value on `node_id`, or null if absent.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domGetAttribute<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
    name: JString<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let attr = read_string(env, &name, "name")?;
            let dom_arc = global_handles().dom(handle)?;
            let mut guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = guard.resolve(node_id)?;
            let found = guard
                .dom
                .attribute(nid, &attr)
                .map(str::to_owned)
                .or_else(|| {
                    let lower = attr.to_ascii_lowercase();
                    guard.dom.attribute(nid, &lower).map(str::to_owned)
                });
            match found {
                Some(v) => {
                    guard.record_attr(nid, &attr);
                    new_jstring(env, &v)
                }
                None => Ok(JString::default()),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Returns all known attributes on `node_id` as a JSON object.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domGetAttributesJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let dom_arc = global_handles().dom(handle)?;
            let guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = guard.resolve(node_id)?;
            let mut map = BTreeMap::new();
            if let Some(names) = guard.attr_names.get(&nid) {
                for key in names {
                    if let Some(val) = guard.dom.attribute(nid, key) {
                        map.insert(key.clone(), val.to_owned());
                    }
                }
            }
            to_json_jstring(env, &map)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Sets or updates an attribute (or inline style property when `is_style == true`) on `node_id`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domSetAttribute<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
    name: JString<'local>,
    value: JString<'local>,
    is_style: jni::sys::jboolean,
) {
    unowned_env
        .with_env(|env| -> BindingResult<()> {
            let key = read_string(env, &name, "name")?;
            let val = read_string(env, &value, "value")?;
            let dom_arc = global_handles().dom(handle)?;
            let mut guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = guard.resolve(node_id)?;
            if is_style {
                guard.dom.set_style(nid, &key, &val)?;
                guard.record_attr(nid, "style");
            } else {
                guard.dom.set_attribute(nid, &key, &val)?;
                guard.record_attr(nid, &key);
            }
            Ok(())
        })
        .resolve::<ThrowRuPdfException>();
}

/// Removes attribute `name` from `node_id` and returns its previous value, or null if absent.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domRemoveAttribute<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
    name: JString<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let key = read_string(env, &name, "name")?;
            let dom_arc = global_handles().dom(handle)?;
            let mut guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = guard.resolve(node_id)?;
            let removed = guard.dom.remove_attribute(nid, &key)?;
            guard.forget_attr(nid, &key);
            match removed {
                Some(prev) => new_jstring(env, &prev),
                None => Ok(JString::default()),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Creates a detached element (`is_text == false`) or text node (`is_text == true`) and returns its node ID.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domCreateNode<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    tag_or_text: JString<'local>,
    is_text: jni::sys::jboolean,
) -> jint {
    unowned_env
        .with_env(|env| -> BindingResult<jint> {
            let val = read_string(env, &tag_or_text, "value")?;
            let dom_arc = global_handles().dom(handle)?;
            let mut guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = if is_text {
                guard.dom.create_text(val)
            } else {
                let created = guard.dom.create_element(&val);
                if val.chars().any(|c| c.is_ascii_uppercase()) {
                    guard.original_tags.insert(created, val);
                }
                created
            };
            Ok(guard.intern(nid))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Mutates tree structure (`0`=appendChild, `1`=insertBefore, `2`=insertAfter, `3`=remove, `4`=cloneNode).
/// Returns the affected or newly cloned node ID.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domMutate<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    target_id: jint,
    other_id: jint,
    op: jint,
) -> jint {
    unowned_env
        .with_env(|_env| -> BindingResult<jint> {
            let dom_arc = global_handles().dom(handle)?;
            let mut guard = dom_arc.lock().expect("dom session lock poisoned");
            let target = guard.resolve(target_id)?;
            match op {
                0 => {
                    let child = guard.resolve(other_id)?;
                    guard.dom.append(target, child)?;
                    Ok(other_id)
                }
                1 => {
                    let node = guard.resolve(other_id)?;
                    guard.dom.insert_before(target, node)?;
                    Ok(other_id)
                }
                2 => {
                    let node = guard.resolve(other_id)?;
                    guard.dom.insert_after(target, node)?;
                    Ok(other_id)
                }
                3 => {
                    guard.dom.remove(target)?;
                    Ok(target_id)
                }
                4 => {
                    let orig_nodes: Vec<DomNodeId> = std::iter::once(target)
                        .chain(guard.dom.descendants(target))
                        .collect();
                    let cloned = guard.dom.clone_node(target)?;
                    let cloned_nodes: Vec<DomNodeId> = std::iter::once(cloned)
                        .chain(guard.dom.descendants(cloned))
                        .collect();
                    for (&src, &dst) in orig_nodes.iter().zip(&cloned_nodes) {
                        if let Some(attrs) = guard.attr_names.get(&src).cloned() {
                            guard.attr_names.insert(dst, attrs);
                        }
                        if let Some(orig_tag) = guard.original_tags.get(&src).cloned() {
                            guard.original_tags.insert(dst, orig_tag);
                        }
                        let _ = guard.intern(dst);
                    }
                    Ok(guard.intern(cloned))
                }
                _ => Err(JniBindingError::InvalidArgument(format!(
                    "unknown DOM mutation op {op}"
                ))),
            }
        })
        .resolve::<ThrowRuPdfException>()
}

/// Serializes `node_id` (or the entire document when `node_id <= 0`) to well-formed XML/HTML markup.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_domSerialize<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    node_id: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let dom_arc = global_handles().dom(handle)?;
            let guard = dom_arc.lock().expect("dom session lock poisoned");
            let nid = if node_id <= 0 {
                guard.dom.root()
            } else {
                guard.resolve(node_id)?
            };
            let mut out = String::new();
            serialize_dom_node(&guard, nid, &mut out);
            new_jstring(env, &out)
        })
        .resolve::<ThrowRuPdfException>()
}

fn parse_dom_session(bytes: &[u8], strict_xml: bool) -> BindingResult<DomSession> {
    let trimmed = std::str::from_utf8(bytes).unwrap_or_default().trim_start();
    let looks_html = trimmed
        .get(..15)
        .is_some_and(|p| p.to_ascii_lowercase().starts_with("<!doctype html"))
        || trimmed
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("<html"));

    if strict_xml {
        let xml_doc = XmlDocument::parse(bytes)?;
        return Ok(dom_session_from_xml(&xml_doc));
    }
    if !looks_html && let Ok(xml_doc) = XmlDocument::parse(bytes) {
        return Ok(dom_session_from_xml(&xml_doc));
    }
    let markup = String::from_utf8_lossy(bytes);
    let candidate_attrs = scan_attribute_names(&markup);
    Ok(DomSession::from_dom(Dom::parse(&markup), &candidate_attrs))
}

fn dom_session_from_xml(xml: &XmlDocument) -> DomSession {
    let mut dom = Dom::default();
    let doc_root = dom.root();
    let mut session = DomSession {
        dom,
        nodes: Vec::new(),
        index_of: HashMap::new(),
        attr_names: HashMap::new(),
        original_tags: HashMap::new(),
    };
    let _ = session.intern(doc_root);
    for child in xml.document_node().children() {
        copy_xml_node(&mut session, doc_root, child);
    }
    session
}

use std::collections::HashMap;

fn copy_xml_node(session: &mut DomSession, parent: DomNodeId, node: XmlNode<'_>) {
    match node.kind() {
        XmlNodeKind::Element => {
            let tag = node.name();
            let elem = session.dom.create_element(tag);
            if tag.chars().any(|c| c.is_ascii_uppercase() || c == ':') {
                session.original_tags.insert(elem, tag.to_owned());
            }
            for attr in node.attributes() {
                let _ = session.dom.set_attribute(elem, attr.name(), attr.value());
                session.record_attr(elem, attr.name());
            }
            let _ = session.dom.append(parent, elem);
            let _ = session.intern(elem);
            for child in node.children() {
                copy_xml_node(session, elem, child);
            }
        }
        XmlNodeKind::Text | XmlNodeKind::CData => {
            if let Some(val) = node.value()
                && !val.is_empty()
                && let Ok(tid) = session.dom.append_text(parent, val)
            {
                let _ = session.intern(tid);
            }
        }
        _ => {}
    }
}

fn scan_attribute_names(markup: &str) -> Vec<String> {
    let mut out = vec![
        "id".to_owned(),
        "class".to_owned(),
        "style".to_owned(),
        "href".to_owned(),
        "src".to_owned(),
        "alt".to_owned(),
        "title".to_owned(),
        "name".to_owned(),
        "value".to_owned(),
        "type".to_owned(),
    ];
    let bytes = markup.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' && bytes.get(i + 1).is_some_and(|&b| b != b'/' && b != b'!') {
            i += 1;
            // Skip tag name
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            while i < bytes.len() && bytes[i] != b'>' {
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
                {
                    i += 1;
                }
                if i > start {
                    let attr = markup[start..i].to_ascii_lowercase();
                    if !out.contains(&attr) {
                        out.push(attr);
                    }
                }
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'=' {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                        let quote = bytes[i];
                        i += 1;
                        while i < bytes.len() && bytes[i] != quote {
                            i += 1;
                        }
                        if i < bytes.len() {
                            i += 1;
                        }
                    } else {
                        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>'
                        {
                            i += 1;
                        }
                    }
                } else if i == start {
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn serialize_dom_node(session: &DomSession, node: DomNodeId, out: &mut String) {
    if node == session.dom.root() {
        for child in session.dom.children(node) {
            serialize_dom_node(session, child, out);
        }
        return;
    }
    if let Some(raw_tag) = session.dom.name(node) {
        let tag = session
            .original_tags
            .get(&node)
            .map_or(raw_tag, String::as_str);
        out.push('<');
        out.push_str(tag);
        if let Some(attrs) = session.attr_names.get(&node) {
            for key in attrs {
                if let Some(val) = session.dom.attribute(node, key) {
                    let _ = write!(out, " {key}=\"{}\"", escape_attribute(val));
                }
            }
        }
        let mut children = session.dom.children(node).peekable();
        if children.peek().is_none() {
            out.push_str("/>");
        } else {
            out.push('>');
            for child in children {
                serialize_dom_node(session, child, out);
            }
            let _ = write!(out, "</{tag}>");
        }
    } else {
        out.push_str(&escape_text(&session.dom.text(node)));
    }
}

// ---------------------------------------------------------------------------
// BarcodeInfo (binary & text encoding/decoding, ECI, bounds, SVG, DisplayList)
// ---------------------------------------------------------------------------

/// Encodes `payload_bytes` in `format_name` and returns JSON metadata (`format`, `width`, `height`,
/// `quiet_zone`, `total_width`, `total_height`, `ecc_level`, `version`, `text`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_barcodeEncodeInfoJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    format_name: JString<'local>,
    payload_bytes: JByteArray<'local>,
    scale: jint,
) -> JString<'local> {
    #[derive(Serialize)]
    struct EncodedInfoDto {
        format: &'static str,
        text: String,
        width: f32,
        height: f32,
        ecc_level: Option<String>,
        version: Option<String>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let fmt_str = read_string(env, &format_name, "format")?;
            let raw = read_bytes(env, &payload_bytes, "payload")?;
            let fmt = BarcodeFormat::from_name(&fmt_str).ok_or_else(|| {
                JniBindingError::InvalidArgument(format!("unknown barcode format: {fmt_str}"))
            })?;
            let symbol = encode_bytes(fmt, &raw, &BarcodeEncodeOptions::default())?;
            let unit = scale.max(1) as f32;
            let dto = EncodedInfoDto {
                format: symbol.format().mutool_name(),
                text: symbol.payload_text().to_owned(),
                width: (symbol.total_width() as f32) * unit,
                height: (symbol.total_height() as f32) * unit,
                ecc_level: symbol.ecc_level().map(|e| format!("{e:?}")),
                version: symbol.version().map(str::to_owned),
            };
            to_json_jstring(env, &dto)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Encodes `payload_bytes` as a barcode in `format_name` and returns a crisp sRGB `Pixmap` handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_barcodeEncodeBytesToPixmap<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    format_name: JString<'local>,
    payload_bytes: JByteArray<'local>,
    scale: jint,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let fmt_str = read_string(env, &format_name, "format")?;
            let raw = read_bytes(env, &payload_bytes, "payload")?;
            let fmt = BarcodeFormat::from_name(&fmt_str).ok_or_else(|| {
                JniBindingError::InvalidArgument(format!("unknown barcode format: {fmt_str}"))
            })?;
            let symbol = encode_bytes(fmt, &raw, &BarcodeEncodeOptions::default())?;
            let pixmap = symbol.to_pixmap(u32::try_from(scale.max(1)).unwrap_or(4))?;
            Ok(global_handles().insert(HandleEntry::Pixmap(Arc::new(Mutex::new(pixmap)))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Encodes `payload_bytes` as a barcode in `format_name` and returns standalone SVG markup.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_barcodeEncodeBytesToSvg<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    format_name: JString<'local>,
    payload_bytes: JByteArray<'local>,
    scale: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let fmt_str = read_string(env, &format_name, "format")?;
            let raw = read_bytes(env, &payload_bytes, "payload")?;
            let fmt = BarcodeFormat::from_name(&fmt_str).ok_or_else(|| {
                JniBindingError::InvalidArgument(format!("unknown barcode format: {fmt_str}"))
            })?;
            let symbol = encode_bytes(fmt, &raw, &BarcodeEncodeOptions::default())?;
            let svg = symbol.to_svg(scale.max(1) as f32);
            new_jstring(env, &svg)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Encodes `payload_bytes` as a vector `DisplayList` placed inside `[x0, y0, x1, y1]`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_barcodeEncodeToDisplayList<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    format_name: JString<'local>,
    payload_bytes: JByteArray<'local>,
    x0: jfloat,
    y0: jfloat,
    x1: jfloat,
    y1: jfloat,
) -> jlong {
    unowned_env
        .with_env(|env| -> BindingResult<jlong> {
            let fmt_str = read_string(env, &format_name, "format")?;
            let raw = read_bytes(env, &payload_bytes, "payload")?;
            let fmt = BarcodeFormat::from_name(&fmt_str).ok_or_else(|| {
                JniBindingError::InvalidArgument(format!("unknown barcode format: {fmt_str}"))
            })?;
            let symbol = encode_bytes(fmt, &raw, &BarcodeEncodeOptions::default())?;
            let list = symbol.to_display_list(rect_from_coords(x0, y0, x1, y1));
            Ok(global_handles().insert(HandleEntry::DisplayList(Arc::new(list))))
        })
        .resolve::<ThrowRuPdfException>()
}

/// Decodes barcodes from a `Pixmap` (`source_kind == 0`), `Page` (`1`), or `DisplayList` (`2`),
/// returning full JSON metadata including raw bytes, ECI, bounds, quad, ECC level, and version.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rupdf_NativeBridge_barcodeDecodeFullJson<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    source_kind: jint,
    cookie_handle: jlong,
) -> JString<'local> {
    #[derive(Serialize)]
    struct BarcodeFullDto {
        format: &'static str,
        text: String,
        raw_bytes: Vec<u8>,
        eci: i32,
        bounds: [f32; 4],
        quad: [f32; 8],
        orientation_degrees: f32,
        errors_corrected: usize,
        ecc_level: Option<String>,
        version: Option<String>,
    }

    unowned_env
        .with_env(|env| -> BindingResult<JString<'local>> {
            let cancel = global_handles().cancel_token_or_default(cookie_handle)?;
            let mut opts = BarcodeDecodeOptions::default();
            opts.cancel = cancel;
            let found = match source_kind {
                1 => {
                    let (page, _) = global_handles().page(handle)?;
                    let list = page.display_list()?;
                    decode_page(&list, &opts)?
                }
                2 => {
                    let list = global_handles().display_list(handle)?;
                    decode_display_list(&list, &opts)?
                }
                _ => {
                    let pix = global_handles().pixmap(handle)?;
                    let guard = pix.lock().expect("pixmap lock poisoned");
                    decode_pixmap(&guard, &opts)?
                }
            };
            let dtos: Vec<BarcodeFullDto> = found
                .into_iter()
                .map(|b| {
                    let bounds = rect_to_array(b.quad.bounds());
                    BarcodeFullDto {
                        format: b.format.mutool_name(),
                        text: b.text,
                        raw_bytes: b.raw_bytes,
                        eci: b.eci.and_then(|v| i32::try_from(v).ok()).unwrap_or(-1),
                        bounds,
                        quad: quad_to_array(b.quad),
                        orientation_degrees: b.orientation.degrees(),
                        errors_corrected: b.errors_corrected,
                        ecc_level: b.ecc_level.map(|e| format!("{e:?}")),
                        version: b.version,
                    }
                })
                .collect();
            to_json_jstring(env, &dtos)
        })
        .resolve::<ThrowRuPdfException>()
}

/// Exposed for internal unit testing of `DOM` parsing, mutation, and serialization.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_dom_round_trips_tags_attributes_and_mutations() {
        let mut session = parse_dom_session(
            b"<Catalog id=\"1\"><Book lang=\"en\">RuPDF</Book></Catalog>",
            true,
        )
        .expect("parses strict xml");
        let root_elem = session
            .dom
            .children(session.dom.root())
            .next()
            .expect("root elem");
        assert_eq!(
            session.original_tags.get(&root_elem).map(String::as_str),
            Some("Catalog")
        );
        assert_eq!(session.dom.attribute(root_elem, "id"), Some("1"));

        let added = session.dom.create_element("Author");
        session.original_tags.insert(added, "Author".to_owned());
        session
            .dom
            .set_attribute(added, "role", "primary")
            .expect("attr");
        session.record_attr(added, "role");
        session.dom.append_text(added, "Ada & Grace").expect("text");
        session.dom.append(root_elem, added).expect("append");

        let mut xml = String::new();
        serialize_dom_node(&session, session.dom.root(), &mut xml);
        assert_eq!(
            xml,
            "<Catalog id=\"1\"><Book lang=\"en\">RuPDF</Book><Author role=\"primary\">Ada &amp; Grace</Author></Catalog>"
        );
    }
}
