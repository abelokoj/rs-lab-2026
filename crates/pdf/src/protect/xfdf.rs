//! Importing and exporting annotations and form fields in XFDF (ISO 19444-1) and FDF
//! (ISO 32000-2, 12.7.8).

use std::collections::{BTreeMap, HashMap};

use rupdf_core::number::{format_real, format_real_f32};
use rupdf_core::xml::{Document as XmlDocument, Node, escape_attribute, escape_text};

use super::ProtectError;
use super::fields::{Field, form, read_fields};
use super::read;
use crate::syntax::{
    Dict, Edit, File, Lexer, ObjRef, Object, Parser, PdfString, Token, is_regular,
};

/// Which data [`export_xfdf`], [`import_xfdf`], [`export_fdf`], and [`import_fdf`] include.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExchangeScope {
    /// Both form fields and non-widget annotations.
    #[default]
    All,
    /// Only form field values.
    FieldsOnly,
    /// Only non-widget annotations.
    AnnotationsOnly,
}

/// Options for exporting XFDF or FDF.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ExportOptions {
    /// Whether to export fields, annotations, or both.
    pub scope: ExchangeScope,
    /// Optional reference path or URL of the source PDF (`<f href="..."/>` / `/F`).
    pub source_href: Option<String>,
}

/// Options for importing XFDF or FDF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ImportOptions {
    /// Whether to import fields, annotations, or both.
    pub scope: ExchangeScope,
}

/// Summary of what [`import_xfdf`] or [`import_fdf`] updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ImportReport {
    /// Form fields whose values were updated.
    pub fields_updated: usize,
    /// Annotations added or updated.
    pub annotations_imported: usize,
}

// =========================================================================
// XFDF Export (ISO 19444-1)
// =========================================================================

/// Exports form fields and/or annotations of `file` as an XFDF 2.0 XML document.
///
/// # Errors
///
/// Fails if a page cannot be read.
pub fn export_xfdf(file: &File, options: &ExportOptions) -> Result<String, ProtectError> {
    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<xfdf xmlns=\"http://ns.adobe.com/xfdf/\" xml:space=\"preserve\">\n");
    if let Some(href) = &options.source_href {
        xml.push_str(&format!("  <f href=\"{}\"/>\n", escape_attribute(href)));
    }

    if matches!(
        options.scope,
        ExchangeScope::All | ExchangeScope::FieldsOnly
    ) {
        let fields = read_fields(file);
        let mut tree = FieldTreeNode::default();
        for field in &fields {
            if field.is("Sig") || field.name.is_empty() {
                continue;
            }
            let values = extract_field_values(file, field);
            if !values.is_empty() {
                tree.insert(&field.name, values);
            }
        }
        if !tree.children.is_empty() {
            xml.push_str("  <fields>\n");
            tree.write_xfdf(&mut xml, 4);
            xml.push_str("  </fields>\n");
        }
    }

    if matches!(
        options.scope,
        ExchangeScope::All | ExchangeScope::AnnotationsOnly
    ) {
        let mut annots_xml = String::new();
        for page_index in 0..file.page_count() {
            let page = file.page(page_index)?;
            for item in read::array(file, page.dict(), "Annots") {
                let resolved = file.resolve(&item);
                let Some(dict) = resolved.as_dict() else {
                    continue;
                };
                let subtype = read::name(file, dict, "Subtype").unwrap_or_default();
                if subtype == "Widget" || subtype == "Link" {
                    continue;
                }
                write_annot_xfdf(file, page_index, &subtype, dict, &mut annots_xml);
            }
        }
        if !annots_xml.is_empty() {
            xml.push_str("  <annots>\n");
            xml.push_str(&annots_xml);
            xml.push_str("  </annots>\n");
        }
    }

    xml.push_str("</xfdf>\n");
    Ok(xml)
}

/// Imports form field values and/or annotations from XFDF XML bytes into `file`.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `xfdf` is not valid XML or does not have an
/// `<xfdf>` root element.
pub fn import_xfdf(
    file: &File,
    xfdf: &[u8],
    options: &ImportOptions,
) -> Result<(File, ImportReport), ProtectError> {
    let doc = XmlDocument::parse(xfdf)
        .map_err(|_| ProtectError::InvalidInput("XFDF XML is malformed"))?;
    let root = doc
        .root()
        .filter(|node| node.local_name().eq_ignore_ascii_case("xfdf"))
        .ok_or(ProtectError::InvalidInput("XML root element is not <xfdf>"))?;

    let mut edit = Edit::new(file);
    let mut report = ImportReport::default();

    if matches!(
        options.scope,
        ExchangeScope::All | ExchangeScope::FieldsOnly
    ) && let Some(fields_node) = root.child("fields")
    {
        let mut collected: BTreeMap<String, Vec<String>> = BTreeMap::new();
        collect_xfdf_fields(fields_node, "", &mut collected);
        report.fields_updated += apply_field_values(&mut edit, &collected);
    }

    if matches!(
        options.scope,
        ExchangeScope::All | ExchangeScope::AnnotationsOnly
    ) && let Some(annots_node) = root.child("annots")
    {
        let mut pending_replies: Vec<(ObjRef, usize, String)> = Vec::new();
        for elem in annots_node.elements() {
            if let Some((page_index, dict, in_reply_to)) = parse_xfdf_annot(elem)
                && page_index < edit.file().page_count()
            {
                let annot_id = add_or_replace_annot(&mut edit, page_index, dict)?;
                if let Some(target_nm) = in_reply_to.filter(|s| !s.is_empty()) {
                    pending_replies.push((annot_id, page_index, target_nm));
                }
                report.annotations_imported += 1;
            }
        }
        for (annot_id, page_index, target_nm) in pending_replies {
            if let Some(target_id) = find_annot_by_nm(edit.file(), page_index, &target_nm) {
                let _ = edit.update_dict(annot_id, |d| d.set("IRT", target_id));
            }
        }
    }

    Ok((edit.commit(), report))
}

// =========================================================================
// FDF Export & Import (ISO 32000-2, 12.7.8)
// =========================================================================

/// Exports form fields and/or annotations of `file` as an FDF 1.2 byte stream (`%FDF-1.2`).
///
/// # Errors
///
/// Fails if a page cannot be read.
pub fn export_fdf(file: &File, options: &ExportOptions) -> Result<Vec<u8>, ProtectError> {
    let mut objects: Vec<(u32, Object)> = Vec::new();
    let mut next_id = 2_u32;

    let mut fdf_dict = Dict::new();
    if let Some(href) = &options.source_href {
        fdf_dict.set("F", PdfString::from_text(href));
    }

    if matches!(
        options.scope,
        ExchangeScope::All | ExchangeScope::FieldsOnly
    ) {
        let fields = read_fields(file);
        let mut tree = FieldTreeNode::default();
        for field in &fields {
            if field.is("Sig") || field.name.is_empty() {
                continue;
            }
            let values = extract_field_values(file, field);
            if !values.is_empty() {
                tree.insert(&field.name, values);
            }
        }
        let field_objs = tree.to_fdf_objects();
        if !field_objs.is_empty() {
            fdf_dict.set("Fields", field_objs);
        }
    }

    if matches!(
        options.scope,
        ExchangeScope::All | ExchangeScope::AnnotationsOnly
    ) {
        let mut annot_refs = Vec::new();
        for page_index in 0..file.page_count() {
            let page = file.page(page_index)?;
            for item in read::array(file, page.dict(), "Annots") {
                let resolved = file.resolve(&item);
                let Some(dict) = resolved.as_dict() else {
                    continue;
                };
                let subtype = read::name(file, dict, "Subtype").unwrap_or_default();
                if subtype == "Widget" || subtype == "Link" {
                    continue;
                }
                let mut cloned = clone_direct_annot(file, dict);
                cloned.set("Page", read::count(page_index));
                let id = next_id;
                next_id += 1;
                objects.push((id, cloned.into()));
                annot_refs.push(Object::Reference(ObjRef::new(id, 0)));
            }
        }
        if !annot_refs.is_empty() {
            fdf_dict.set("Annots", annot_refs);
        }
    }

    let mut root_dict = Dict::new();
    root_dict.set("FDF", fdf_dict);

    let mut out = Vec::new();
    out.extend_from_slice(b"%FDF-1.2\n%\xE2\xE3\xCF\xD3\n");
    out.extend_from_slice(b"1 0 obj\n");
    write_fdf_object(&mut out, &root_dict.into(), 0);
    out.extend_from_slice(b"\nendobj\n");
    for (id, obj) in objects {
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        write_fdf_object(&mut out, &obj, 0);
        out.extend_from_slice(b"\nendobj\n");
    }
    out.extend_from_slice(b"trailer\n<</Root 1 0 R>>\n%%EOF\n");
    Ok(out)
}

/// Imports form field values and/or annotations from an FDF byte stream into `file`.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `fdf` does not contain a valid `/FDF` dictionary.
pub fn import_fdf(
    file: &File,
    fdf: &[u8],
    options: &ImportOptions,
) -> Result<(File, ImportReport), ProtectError> {
    let parsed = parse_fdf_objects(fdf)?;
    let fdf_dict = parsed.fdf_dict().ok_or(ProtectError::InvalidInput(
        "FDF file has no /FDF dictionary",
    ))?;

    let mut edit = Edit::new(file);
    let mut report = ImportReport::default();

    if matches!(
        options.scope,
        ExchangeScope::All | ExchangeScope::FieldsOnly
    ) && let Some(fields_obj) = fdf_dict.get("Fields")
    {
        let mut collected = BTreeMap::new();
        collect_fdf_fields(&parsed, fields_obj, "", &mut collected, 0);
        report.fields_updated += apply_field_values(&mut edit, &collected);
    }

    if matches!(
        options.scope,
        ExchangeScope::All | ExchangeScope::AnnotationsOnly
    ) && let Some(annots_obj) = fdf_dict.get("Annots")
        && let Some(items) = parsed.resolve(annots_obj).as_array()
    {
        for item in items {
            let resolved = parsed.resolve(item);
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            let Some(page_num) = dict
                .get("Page")
                .and_then(|v| parsed.resolve(v).as_int())
                .and_then(|n| usize::try_from(n).ok())
            else {
                continue;
            };
            if page_num >= edit.file().page_count() {
                continue;
            }
            let mut clean = Dict::new();
            for (k, v) in dict.iter() {
                if *k == "Page" || *k == "P" || *k == "AP" || *k == "Popup" {
                    continue;
                }
                clean.insert(k.clone(), parsed.resolve_deep(v, 0));
            }
            clean.set("Type", Object::name("Annot"));
            let _ = add_or_replace_annot(&mut edit, page_num, clean)?;
            report.annotations_imported += 1;
        }
    }

    Ok((edit.commit(), report))
}

// =========================================================================
// Shared field tree helpers
// =========================================================================

#[derive(Default)]
struct FieldTreeNode {
    values: Vec<String>,
    children: BTreeMap<String, Self>,
}

impl FieldTreeNode {
    fn insert(&mut self, full_name: &str, values: Vec<String>) {
        let mut node = self;
        for part in full_name.split('.') {
            node = node.children.entry(part.to_owned()).or_default();
        }
        node.values = values;
    }

    fn write_xfdf(&self, out: &mut String, indent: usize) {
        let pad = " ".repeat(indent);
        for (name, child) in &self.children {
            out.push_str(&format!(
                "{pad}<field name=\"{}\">\n",
                escape_attribute(name)
            ));
            for val in &child.values {
                out.push_str(&format!("{pad}  <value>{}</value>\n", escape_text(val)));
            }
            if !child.children.is_empty() {
                child.write_xfdf(out, indent + 2);
            }
            out.push_str(&format!("{pad}</field>\n"));
        }
    }

    fn to_fdf_objects(&self) -> Vec<Object> {
        let mut out = Vec::new();
        for (name, child) in &self.children {
            let mut dict = Dict::new();
            dict.set("T", PdfString::from_text(name));
            if child.values.len() == 1 {
                dict.set("V", PdfString::from_text(&child.values[0]));
            } else if child.values.len() > 1 {
                let arr: Vec<Object> = child
                    .values
                    .iter()
                    .map(|v| PdfString::from_text(v).into())
                    .collect();
                dict.set("V", arr);
            }
            let kids = child.to_fdf_objects();
            if !kids.is_empty() {
                dict.set("Kids", kids);
            }
            out.push(dict.into());
        }
        out
    }
}

fn extract_field_values(file: &File, field: &Field) -> Vec<String> {
    match file.resolve(&field.value) {
        Object::String(s) => vec![s.to_text()],
        Object::Name(n) => vec![n.to_text().into_owned()],
        Object::Array(items) => items
            .iter()
            .filter_map(|item| match file.resolve(item) {
                Object::String(s) => Some(s.to_text()),
                Object::Name(n) => Some(n.to_text().into_owned()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn collect_xfdf_fields(node: Node<'_>, prefix: &str, out: &mut BTreeMap<String, Vec<String>>) {
    for child in node.elements() {
        if !child.local_name().eq_ignore_ascii_case("field") {
            continue;
        }
        let Some(name) = child.attr("name") else {
            continue;
        };
        let full = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}.{name}")
        };
        let vals: Vec<String> = child
            .elements()
            .filter(|e| e.local_name().eq_ignore_ascii_case("value"))
            .map(|e| e.text())
            .collect();
        if !vals.is_empty() {
            out.insert(full.clone(), vals);
        }
        collect_xfdf_fields(child, &full, out);
    }
}

fn apply_field_values(edit: &mut Edit, values: &BTreeMap<String, Vec<String>>) -> usize {
    if values.is_empty() {
        return 0;
    }
    let fields = read_fields(edit.file());
    let mut updated = 0;
    let mut needs_appearances = false;

    for field in fields {
        if field.is("Sig") {
            continue;
        }
        let Some(vals) = values.get(&field.name) else {
            continue;
        };
        let Some(field_id) = field.id else {
            continue;
        };
        let is_btn = field.is("Btn");
        let chosen = vals.first().map_or("Off", String::as_str);
        let new_value: Object = if vals.is_empty() {
            Object::Null
        } else if is_btn {
            Object::name(chosen)
        } else if vals.len() == 1 {
            PdfString::from_text(&vals[0]).into()
        } else {
            vals.iter()
                .map(|v| PdfString::from_text(v).into())
                .collect::<Vec<Object>>()
                .into()
        };
        if edit
            .update_dict(field_id, |dict| {
                dict.set("V", new_value);
            })
            .is_ok()
        {
            if is_btn {
                let snap = edit.file().clone();
                let ff = snap.get(&field.dict, "Ff").as_int().unwrap_or(0);
                let is_radio = (ff & (1 << 15)) != 0;
                let unison = (ff & (1 << 25)) != 0;
                let opt_exports: Vec<String> = snap
                    .get(&field.dict, "Opt")
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|it| match snap.resolve(it) {
                                Object::String(s) => Some(s.to_text()),
                                Object::Name(n) => Some(n.to_text().into_owned()),
                                Object::Array(pair) => pair.first().and_then(|o| {
                                    snap.resolve(o).as_string().map(PdfString::to_text)
                                }),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let mut matched_one = false;
                for (w_idx, (wid, wdict)) in field.widgets.iter().enumerate() {
                    let Some(wid) = *wid else {
                        continue;
                    };
                    let ap_states = snap
                        .get(wdict, "AP")
                        .as_dict()
                        .and_then(|ap| snap.get(ap, "N").as_dict().cloned());
                    let on_state = ap_states
                        .as_ref()
                        .and_then(|n_dict| {
                            n_dict
                                .iter()
                                .map(|(k, _)| k.to_text().into_owned())
                                .find(|s| s != "Off")
                        })
                        .or_else(|| opt_exports.get(w_idx).cloned())
                        .unwrap_or_else(|| "Yes".to_owned());
                    let export_match = opt_exports.get(w_idx).is_some_and(|exp| exp == chosen);
                    let is_match = chosen != "Off" && (on_state == chosen || export_match);
                    let active = is_match && (!is_radio || unison || !matched_one);
                    if active {
                        matched_one = true;
                    }
                    let target_as = if active { on_state.as_str() } else { "Off" };
                    let has_ap_stream = ap_states
                        .as_ref()
                        .and_then(|n_dict| n_dict.get(target_as))
                        .is_some_and(|o| snap.resolve(o).as_stream().is_some());
                    if !has_ap_stream {
                        needs_appearances = true;
                    }
                    let _ = edit.update_dict(wid, |d| d.set("AS", Object::name(target_as)));
                }
            } else {
                needs_appearances = true;
            }
            updated += 1;
        }
    }

    if updated > 0 && needs_appearances {
        let mut acro = form(edit.file());
        if !acro.is_empty() {
            acro.set("NeedAppearances", true);
            let acro_ref = edit
                .file()
                .root()
                .get("AcroForm")
                .and_then(Object::as_reference);
            match acro_ref {
                Some(id) => edit.set(id, acro),
                None => edit.update_root(|root| root.set("AcroForm", acro)),
            }
        }
    }
    updated
}

// =========================================================================
// XFDF Annotation serialization & parsing
// =========================================================================

fn annot_xml_tag(subtype: &str) -> Option<&'static str> {
    Some(match subtype {
        "Text" => "text",
        "FreeText" => "freetext",
        "Line" => "line",
        "Square" => "square",
        "Circle" => "circle",
        "Polygon" => "polygon",
        "PolyLine" => "polyline",
        "Highlight" => "highlight",
        "Underline" => "underline",
        "Squiggly" => "squiggly",
        "StrikeOut" => "strikeout",
        "Caret" => "caret",
        "Stamp" => "stamp",
        "Ink" => "ink",
        "Redact" => "redact",
        "Popup" => "popup",
        "FileAttachment" => "fileattachment",
        _ => return None,
    })
}

fn xml_tag_to_subtype(tag: &str) -> Option<&'static str> {
    Some(match tag.to_ascii_lowercase().as_str() {
        "text" => "Text",
        "freetext" => "FreeText",
        "line" => "Line",
        "square" => "Square",
        "circle" => "Circle",
        "polygon" => "Polygon",
        "polyline" => "PolyLine",
        "highlight" => "Highlight",
        "underline" => "Underline",
        "squiggly" => "Squiggly",
        "strikeout" => "StrikeOut",
        "caret" => "Caret",
        "stamp" => "Stamp",
        "ink" => "Ink",
        "redact" => "Redact",
        "popup" => "Popup",
        "fileattachment" => "FileAttachment",
        _ => return None,
    })
}

fn write_annot_xfdf(file: &File, page: usize, subtype: &str, dict: &Dict, out: &mut String) {
    let Some(tag) = annot_xml_tag(subtype) else {
        return;
    };
    out.push_str(&format!("    <{tag} page=\"{page}\""));
    if let Some(rect) = read::rect(file, dict, "Rect") {
        let nums = [rect.x0, rect.y0, rect.x1, rect.y1]
            .map(format_real_f32)
            .join(",");
        out.push_str(&format!(" rect=\"{nums}\""));
    }
    if let Some(color) = format_hex_color(&read::numbers(file, dict, "C")) {
        out.push_str(&format!(" color=\"{color}\""));
    }
    if let Some(ic) = format_hex_color(&read::numbers(file, dict, "IC")) {
        out.push_str(&format!(" interior-color=\"{ic}\""));
    }
    if let Some(ca) = read::real(&file.get(dict, "CA")) {
        out.push_str(&format!(" opacity=\"{}\"", format_real_f32(ca)));
    }
    if let Some(flags) = read::int(file, dict, "F") {
        let flag_str = format_xfdf_flags(flags);
        if !flag_str.is_empty() {
            out.push_str(&format!(" flags=\"{flag_str}\""));
        }
    }
    for (pdf_key, attr_name) in [
        ("NM", "name"),
        ("T", "title"),
        ("Subj", "subject"),
        ("M", "date"),
        ("CreationDate", "creationdate"),
        ("State", "state"),
        ("StateModel", "statemodel"),
    ] {
        if let Some(text) = read::text(file, dict, pdf_key) {
            out.push_str(&format!(" {attr_name}=\"{}\"", escape_attribute(&text)));
        }
    }
    if let Some(icon) = read::name(file, dict, "Name") {
        out.push_str(&format!(" icon=\"{}\"", escape_attribute(&icon)));
    }
    if let Some(rt) = read::name(file, dict, "RT") {
        out.push_str(&format!(" replyType=\"{}\"", escape_attribute(&rt)));
    }
    if let Some(irt) = dict
        .get("IRT")
        .and_then(|o| file.resolve(o).as_dict().cloned())
        && let Some(nm) = read::text(file, &irt, "NM")
    {
        out.push_str(&format!(" inreplyto=\"{}\"", escape_attribute(&nm)));
    }
    let bs = read::dict(file, dict, "BS");
    if let Some(w) = read::real(&file.get(&bs, "W")) {
        out.push_str(&format!(" width=\"{}\"", format_real_f32(w)));
    }
    if let Some(style) = read::name(file, &bs, "S") {
        let label = match style.as_str() {
            "D" => "dash",
            "B" => "bevelled",
            "I" => "inset",
            "U" => "underline",
            _ => "solid",
        };
        out.push_str(&format!(" style=\"{label}\""));
    }
    let quads = read::numbers(file, dict, "QuadPoints");
    if !quads.is_empty() {
        let joined: Vec<String> = quads.into_iter().map(format_real_f32).collect();
        out.push_str(&format!(" coords=\"{}\"", joined.join(",")));
    }
    let line = read::numbers(file, dict, "L");
    if line.len() == 4 {
        out.push_str(&format!(
            " start=\"{},{}\" end=\"{},{}\"",
            format_real_f32(line[0]),
            format_real_f32(line[1]),
            format_real_f32(line[2]),
            format_real_f32(line[3])
        ));
    }
    let le = read::array(file, dict, "LE");
    if le.len() == 2 {
        if let Some(head) = file.resolve(&le[0]).as_name() {
            out.push_str(&format!(" head=\"{}\"", escape_attribute(&head.to_text())));
        }
        if let Some(tail) = file.resolve(&le[1]).as_name() {
            out.push_str(&format!(" tail=\"{}\"", escape_attribute(&tail.to_text())));
        }
    }

    let mut body = String::new();
    if let Some(contents) = read::text(file, dict, "Contents") {
        body.push_str(&format!(
            "      <contents>{}</contents>\n",
            escape_text(&contents)
        ));
    }
    if let Some(rc) = read::text(file, dict, "RC") {
        body.push_str(&format!(
            "      <contents-richtext>{}</contents-richtext>\n",
            escape_text(&rc)
        ));
    }
    if let Some(da) = read::text(file, dict, "DA") {
        body.push_str(&format!(
            "      <defaultappearance>{}</defaultappearance>\n",
            escape_text(&da)
        ));
    }
    if let Some(ds) = read::text(file, dict, "DS") {
        body.push_str(&format!(
            "      <defaultstyle>{}</defaultstyle>\n",
            escape_text(&ds)
        ));
    }
    let vertices = read::numbers(file, dict, "Vertices");
    if !vertices.is_empty() {
        let joined: Vec<String> = vertices.into_iter().map(format_real_f32).collect();
        body.push_str(&format!(
            "      <vertices>{}</vertices>\n",
            joined.join(",")
        ));
    }
    let ink = read::array(file, dict, "InkList");
    if !ink.is_empty() {
        body.push_str("      <inklist>\n");
        for stroke in ink {
            if let Some(arr) = file.resolve(&stroke).as_array() {
                let coords: Vec<String> = arr
                    .iter()
                    .filter_map(|v| read::real(&file.resolve(v)).map(format_real_f32))
                    .collect();
                if !coords.is_empty() {
                    body.push_str(&format!(
                        "        <gesture>{}</gesture>\n",
                        coords.join(",")
                    ));
                }
            }
        }
        body.push_str("      </inklist>\n");
    }

    if body.is_empty() {
        out.push_str("/>\n");
    } else {
        out.push_str(">\n");
        out.push_str(&body);
        out.push_str(&format!("    </{tag}>\n"));
    }
}

fn parse_xfdf_annot(elem: Node<'_>) -> Option<(usize, Dict, Option<String>)> {
    let subtype = xml_tag_to_subtype(elem.local_name())?;
    let page = elem.attr("page")?.trim().parse::<usize>().ok()?;
    let in_reply_to = elem.attr("inreplyto").map(str::to_owned);
    let mut dict = Dict::new();
    dict.set("Type", Object::name("Annot"));
    dict.set("Subtype", Object::name(subtype));

    if let Some(rect_str) = elem.attr("rect") {
        let nums = parse_csv_f32(rect_str);
        if nums.len() >= 4 {
            dict.set("Rect", read::number_array(nums[..4].iter().copied()));
        }
    }
    if let Some(hex) = elem.attr("color").and_then(parse_hex_color) {
        dict.set("C", read::number_array(hex));
    }
    if let Some(hex) = elem.attr("interior-color").and_then(parse_hex_color) {
        dict.set("IC", read::number_array(hex));
    }
    if let Some(op) = elem
        .attr("opacity")
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
    {
        dict.set("CA", read::number(op.clamp(0.0, 1.0)));
    }
    if let Some(flags_str) = elem.attr("flags") {
        dict.set("F", parse_xfdf_flags(flags_str));
    }
    for (attr_name, pdf_key) in [
        ("name", "NM"),
        ("title", "T"),
        ("subject", "Subj"),
        ("date", "M"),
        ("creationdate", "CreationDate"),
        ("state", "State"),
        ("statemodel", "StateModel"),
    ] {
        if let Some(val) = elem.attr(attr_name) {
            dict.set(pdf_key, PdfString::from_text(val));
        }
    }
    if let Some(icon) = elem.attr("icon") {
        dict.set("Name", Object::name(icon));
    }
    if let Some(rt) = elem.attr("replyType") {
        dict.set("RT", Object::name(rt));
    }
    let mut bs = Dict::new();
    if let Some(w) = elem
        .attr("width")
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
    {
        bs.set("W", read::number(w));
    }
    if let Some(style) = elem.attr("style") {
        let code = match style {
            "dash" => "D",
            "bevelled" => "B",
            "inset" => "I",
            "underline" => "U",
            _ => "S",
        };
        bs.set("S", Object::name(code));
    }
    if !bs.is_empty() {
        dict.set("BS", bs);
    }
    if let Some(coords) = elem.attr("coords") {
        let nums = parse_csv_f32(coords);
        if !nums.is_empty() {
            dict.set("QuadPoints", read::number_array(nums));
        }
    }
    if let (Some(start), Some(end)) = (elem.attr("start"), elem.attr("end")) {
        let mut pts = parse_csv_f32(start);
        pts.extend(parse_csv_f32(end));
        if pts.len() >= 4 {
            dict.set("L", read::number_array(pts[..4].iter().copied()));
        }
    }
    if elem.attr("head").is_some() || elem.attr("tail").is_some() {
        let head = elem.attr("head").unwrap_or("None");
        let tail = elem.attr("tail").unwrap_or("None");
        dict.set("LE", vec![Object::name(head), Object::name(tail)]);
    }

    if let Some(contents) = elem.child("contents") {
        dict.set("Contents", PdfString::from_text(&contents.text()));
    }
    if let Some(rc) = elem.child("contents-richtext") {
        let rich = extract_richtext_xml(rc);
        dict.set("RC", PdfString::from_text(&rich));
    }
    if let Some(da) = elem.child("defaultappearance") {
        dict.set("DA", PdfString::from_text(&da.text()));
    }
    if let Some(ds) = elem.child("defaultstyle") {
        dict.set("DS", PdfString::from_text(&ds.text()));
    }
    if let Some(verts) = elem.child("vertices") {
        let nums = parse_csv_f32(&verts.text());
        if !nums.is_empty() {
            dict.set("Vertices", read::number_array(nums));
        }
    }
    if let Some(inklist) = elem.child("inklist") {
        let strokes: Vec<Object> = inklist
            .elements()
            .filter(|e| e.local_name().eq_ignore_ascii_case("gesture"))
            .map(|g| read::number_array(parse_csv_f32(&g.text())))
            .collect();
        if !strokes.is_empty() {
            dict.set("InkList", strokes);
        }
    }

    Some((page, dict, in_reply_to))
}

fn extract_richtext_xml(rc: Node<'_>) -> String {
    use rupdf_core::xml::NodeKind;
    if rc.elements().next().is_some() {
        let mut out = String::new();
        for child in rc.children() {
            match child.kind() {
                NodeKind::Element => out.push_str(&child.to_xml()),
                NodeKind::Text => out.push_str(&escape_text(&child.text())),
                _ => {}
            }
        }
        out.trim().to_owned()
    } else {
        rc.text()
    }
}

fn find_annot_by_nm(file: &File, preferred_page: usize, target_nm: &str) -> Option<ObjRef> {
    let check_page = |p_idx: usize| -> Option<ObjRef> {
        let page = file.page(p_idx).ok()?;
        for item in read::array(file, page.dict(), "Annots") {
            let id = item.as_reference()?;
            let resolved = file.resolve(&item);
            if let Some(d) = resolved.as_dict()
                && read::text(file, d, "NM").as_deref() == Some(target_nm)
            {
                return Some(id);
            }
        }
        None
    };
    if let Some(id) = check_page(preferred_page) {
        return Some(id);
    }
    (0..file.page_count())
        .filter(|&p| p != preferred_page)
        .find_map(check_page)
}

fn add_or_replace_annot(
    edit: &mut Edit,
    page_index: usize,
    mut annot_dict: Dict,
) -> Result<ObjRef, ProtectError> {
    let snap = edit.file().clone();
    let page = snap.page(page_index)?;
    let Some(page_id) = page.id() else {
        return Err(ProtectError::Unsupported("inline page dictionary"));
    };
    annot_dict.set("P", page_id);

    let new_nm = read::text(&snap, &annot_dict, "NM");
    let mut annots = read::array(&snap, page.dict(), "Annots");

    // If an annotation with matching /NM already exists on the page, update it in place.
    if let Some(nm) = &new_nm {
        for item in &mut annots {
            let resolved = snap.resolve(item);
            if let Some(existing) = resolved.as_dict()
                && read::text(&snap, existing, "NM").as_deref() == Some(nm.as_str())
            {
                if let Some(id) = item.as_reference() {
                    edit.set(id, annot_dict);
                    return Ok(id);
                }
                let id = edit.add(annot_dict);
                *item = id.into();
                edit.update_dict(page_id, |d| d.set("Annots", annots))?;
                return Ok(id);
            }
        }
    }

    let annot_ref = edit.add(annot_dict);
    annots.push(annot_ref.into());
    edit.update_dict(page_id, |d| d.set("Annots", annots))?;
    Ok(annot_ref)
}

// =========================================================================
// Minimal self-contained FDF reader & writer
// =========================================================================

struct FdfStore {
    objects: HashMap<u32, Object>,
    root: Option<ObjRef>,
}

impl FdfStore {
    fn resolve(&self, obj: &Object) -> Object {
        let mut current = obj.clone();
        for _ in 0..16 {
            match current {
                Object::Reference(id) => {
                    current = self
                        .objects
                        .get(&id.number)
                        .cloned()
                        .unwrap_or(Object::Null);
                }
                other => return other,
            }
        }
        Object::Null
    }

    fn resolve_deep(&self, obj: &Object, depth: usize) -> Object {
        if depth > 32 {
            return Object::Null;
        }
        match self.resolve(obj) {
            Object::Array(items) => items
                .iter()
                .map(|i| self.resolve_deep(i, depth + 1))
                .collect::<Vec<Object>>()
                .into(),
            Object::Dict(dict) => {
                let mut out = Dict::new();
                for (k, v) in dict.iter() {
                    out.insert(k.clone(), self.resolve_deep(v, depth + 1));
                }
                out.into()
            }
            other => other,
        }
    }

    fn fdf_dict(&self) -> Option<Dict> {
        let root_obj = match self.root {
            Some(id) => self.objects.get(&id.number).cloned()?,
            None => self
                .objects
                .values()
                .find(|obj| obj.as_dict().is_some_and(|d| d.contains_key("FDF")))?
                .clone(),
        };
        let root_dict = self.resolve(&root_obj);
        let fdf_obj = root_dict.as_dict()?.get("FDF")?;
        self.resolve(fdf_obj).as_dict().cloned()
    }
}

fn parse_fdf_objects(data: &[u8]) -> Result<FdfStore, ProtectError> {
    let mut objects = HashMap::new();
    let mut root = None;
    let mut lexer = Lexer::new(data, 0);

    loop {
        match lexer.next_token() {
            Token::Eof => break,
            Token::Int(num) if num > 0 => {
                let saved = lexer.position();
                if let (Token::Int(generation), Token::Keyword(kw)) =
                    (lexer.next_token(), lexer.next_token())
                    && generation >= 0
                    && kw == b"obj"
                {
                    let mut parser = Parser::new(data, lexer.position(), 64);
                    if let Some(obj) = parser.parse_object() {
                        if let Ok(n) = u32::try_from(num) {
                            objects.insert(n, obj);
                        }
                        lexer.seek(parser.position());
                        continue;
                    }
                }
                lexer.seek(saved);
            }
            Token::Keyword(kw) if kw == b"trailer" => {
                let mut parser = Parser::new(data, lexer.position(), 64);
                if let Some(Object::Dict(trailer)) = parser.parse_object() {
                    if let Some(r) = trailer.get("Root").and_then(Object::as_reference) {
                        root = Some(r);
                    }
                    lexer.seek(parser.position());
                }
            }
            _ => {}
        }
    }

    if objects.is_empty() {
        return Err(ProtectError::InvalidInput("FDF contains no objects"));
    }
    Ok(FdfStore { objects, root })
}

fn collect_fdf_fields(
    store: &FdfStore,
    object: &Object,
    prefix: &str,
    out: &mut BTreeMap<String, Vec<String>>,
    depth: usize,
) {
    if depth > 64 {
        return;
    }
    let resolved = store.resolve(object);
    let Some(items) = resolved.as_array() else {
        return;
    };
    for item in items {
        let resolved_item = store.resolve(item);
        let Some(dict) = resolved_item.as_dict() else {
            continue;
        };
        let own = dict
            .get("T")
            .and_then(|t| store.resolve(t).as_string().map(PdfString::to_text))
            .unwrap_or_default();
        let full = match (prefix.is_empty(), own.is_empty()) {
            (true, _) => own,
            (false, true) => prefix.to_owned(),
            (false, false) => format!("{prefix}.{own}"),
        };
        if let Some(val_obj) = dict.get("V") {
            let vals = match store.resolve(val_obj) {
                Object::String(s) => vec![s.to_text()],
                Object::Name(n) => vec![n.to_text().into_owned()],
                Object::Array(arr) => arr
                    .iter()
                    .filter_map(|v| match store.resolve(v) {
                        Object::String(s) => Some(s.to_text()),
                        Object::Name(n) => Some(n.to_text().into_owned()),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            if !full.is_empty() && !vals.is_empty() {
                out.insert(full.clone(), vals);
            }
        }
        if let Some(kids) = dict.get("Kids") {
            collect_fdf_fields(store, kids, &full, out, depth + 1);
        }
    }
}

fn clone_direct_annot(file: &File, dict: &Dict) -> Dict {
    let mut out = Dict::new();
    for (k, v) in dict.iter() {
        if *k == "P" || *k == "AP" || *k == "Popup" || *k == "Parent" {
            continue;
        }
        out.insert(k.clone(), resolve_direct(file, v, 0));
    }
    out
}

fn resolve_direct(file: &File, obj: &Object, depth: usize) -> Object {
    if depth > 16 {
        return Object::Null;
    }
    match file.resolve(obj) {
        Object::Array(items) => items
            .iter()
            .map(|i| resolve_direct(file, i, depth + 1))
            .collect::<Vec<Object>>()
            .into(),
        Object::Dict(dict) => {
            let mut out = Dict::new();
            for (k, v) in dict.iter() {
                out.insert(k.clone(), resolve_direct(file, v, depth + 1));
            }
            out.into()
        }
        Object::Stream(_) => Object::Null,
        other => other,
    }
}

fn write_fdf_object(out: &mut Vec<u8>, obj: &Object, depth: usize) {
    if depth > 64 {
        out.extend_from_slice(b"null");
        return;
    }
    match obj {
        Object::Null | Object::Stream(_) => out.extend_from_slice(b"null"),
        Object::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Object::Int(i) => out.extend_from_slice(i.to_string().as_bytes()),
        Object::Real(r) => out.extend_from_slice(format_real(r.value()).as_bytes()),
        Object::Name(n) => {
            out.push(b'/');
            for &b in n.as_bytes() {
                if b.is_ascii_graphic() && is_regular(b) && b != b'#' {
                    out.push(b);
                } else {
                    out.extend_from_slice(format!("#{b:02X}").as_bytes());
                }
            }
        }
        Object::String(s) => {
            out.push(b'(');
            for &b in s.as_bytes() {
                match b {
                    b'(' | b')' | b'\\' => out.extend_from_slice(&[b'\\', b]),
                    b'\r' => out.extend_from_slice(b"\\r"),
                    _ => out.push(b),
                }
            }
            out.push(b')');
        }
        Object::Reference(r) => out.extend_from_slice(r.to_string().as_bytes()),
        Object::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b' ');
                }
                write_fdf_object(out, item, depth + 1);
            }
            out.push(b']');
        }
        Object::Dict(dict) => {
            out.extend_from_slice(b"<<");
            for (k, v) in dict.iter() {
                write_fdf_object(out, &Object::Name(k.clone()), depth + 1);
                out.push(b' ');
                write_fdf_object(out, v, depth + 1);
            }
            out.extend_from_slice(b">>");
        }
    }
}

fn format_hex_color(nums: &[f32]) -> Option<String> {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    match nums {
        [g] => {
            let v = to_u8(*g);
            Some(format!("#{v:02X}{v:02X}{v:02X}"))
        }
        [r, g, b, ..] => Some(format!(
            "#{:02X}{:02X}{:02X}",
            to_u8(*r),
            to_u8(*g),
            to_u8(*b)
        )),
        _ => None,
    }
}

fn parse_hex_color(text: &str) -> Option<[f32; 3]> {
    let hex = text.trim().strip_prefix('#')?;
    if !hex.is_ascii() {
        return None;
    }
    let (r, g, b) = match hex.len() {
        6 => (
            u8::from_str_radix(hex.get(0..2)?, 16).ok()?,
            u8::from_str_radix(hex.get(2..4)?, 16).ok()?,
            u8::from_str_radix(hex.get(4..6)?, 16).ok()?,
        ),
        3 => {
            let expand = |s: &str| u8::from_str_radix(s, 16).ok().map(|n| n * 17);
            (
                expand(hex.get(0..1)?)?,
                expand(hex.get(1..2)?)?,
                expand(hex.get(2..3)?)?,
            )
        }
        _ => return None,
    };
    Some([
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    ])
}

fn parse_csv_f32(text: &str) -> Vec<f32> {
    text.split(|c: char| c == ',' || c == ';' || c.is_ascii_whitespace())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .collect()
}

fn format_xfdf_flags(bits: i64) -> String {
    const TABLE: [(i64, &str); 10] = [
        (1 << 0, "invisible"),
        (1 << 1, "hidden"),
        (1 << 2, "print"),
        (1 << 3, "nozoom"),
        (1 << 4, "norotate"),
        (1 << 5, "noview"),
        (1 << 6, "readonly"),
        (1 << 7, "locked"),
        (1 << 8, "togglenoview"),
        (1 << 9, "lockedcontents"),
    ];
    TABLE
        .iter()
        .filter(|(mask, _)| bits & mask != 0)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_xfdf_flags(text: &str) -> i64 {
    let mut bits = 0_i64;
    for part in text.split(',').map(str::trim) {
        bits |= match part.to_ascii_lowercase().as_str() {
            "invisible" => 1 << 0,
            "hidden" => 1 << 1,
            "print" => 1 << 2,
            "nozoom" => 1 << 3,
            "norotate" => 1 << 4,
            "noview" => 1 << 5,
            "readonly" => 1 << 6,
            "locked" => 1 << 7,
            "togglenoview" => 1 << 8,
            "lockedcontents" => 1 << 9,
            _ => 0,
        };
    }
    bits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::page_file_with;

    #[test]
    fn xfdf_and_fdf_round_trip_fields_and_annotations() {
        let objects = "\
            5 0 obj<</Type/Annot/Subtype/Text/Rect[10 20 30 40]/NM(note-1)/T(Ada)/Contents(Hello & welcome)/C[1 0 0]/F 4>>endobj \
            6 0 obj<</Type/Annot/Subtype/Widget/FT/Tx/T(user)/V(Alice)/Rect[10 50 90 70]>>endobj";
        let src = page_file_with(
            "/AcroForm<</Fields[6 0 R]>>",
            "/Annots[5 0 R 6 0 R]",
            "",
            objects,
        );

        // Export XFDF and import into a clean target document with an empty "user" field.
        let xfdf = export_xfdf(
            &src,
            &ExportOptions {
                scope: ExchangeScope::All,
                source_href: Some("doc.pdf".into()),
            },
        )
        .expect("exports XFDF");
        assert!(xfdf.contains("<value>Alice</value>"));
        assert!(xfdf.contains("Hello &amp; welcome"));

        let dst = page_file_with(
            "/AcroForm<</Fields[5 0 R]>>",
            "/Annots[5 0 R]",
            "",
            "5 0 obj<</Type/Annot/Subtype/Widget/FT/Tx/T(user)/Rect[10 50 90 70]>>endobj",
        );
        let (imported, rep) =
            import_xfdf(&dst, xfdf.as_bytes(), &ImportOptions::default()).expect("imports XFDF");
        assert_eq!((rep.fields_updated, rep.annotations_imported), (1, 1));
        let fields = read_fields(&imported);
        assert_eq!(
            imported
                .resolve(&fields[0].value)
                .as_string()
                .expect("v")
                .to_text(),
            "Alice"
        );
        assert_eq!(
            read::array(&imported, imported.page(0).expect("p").dict(), "Annots").len(),
            2
        );

        // Export FDF and import into another clean document.
        let fdf = export_fdf(&src, &ExportOptions::default()).expect("exports FDF");
        assert!(fdf.starts_with(b"%FDF-1.2"));
        let (from_fdf, rep_fdf) =
            import_fdf(&dst, &fdf, &ImportOptions::default()).expect("imports FDF");
        assert_eq!(
            (rep_fdf.fields_updated, rep_fdf.annotations_imported),
            (1, 1)
        );
        let fields_fdf = read_fields(&from_fdf);
        assert_eq!(
            from_fdf
                .resolve(&fields_fdf[0].value)
                .as_string()
                .expect("v")
                .to_text(),
            "Alice"
        );
    }

    #[test]
    fn malformed_xfdf_colors_and_attributes_do_not_panic() {
        // 6-byte UTF-8 string after '#' where byte 2 splits a multi-byte scalar, plus short/bad hex
        // and non-finite numeric attributes.
        assert_eq!(parse_hex_color("#1\u{00e9}234"), None);
        assert_eq!(parse_hex_color("#"), None);
        assert_eq!(parse_hex_color("#12"), None);
        assert_eq!(parse_hex_color("#zzzzzz"), None);
        assert_eq!(parse_hex_color("#f0a"), Some([1.0, 0.0, 170.0 / 255.0]));

        let dst = page_file_with("", "", "", "");
        let bad_xfdf = r##"<?xml version="1.0" encoding="UTF-8"?>
<xfdf>
  <annots>
    <text page="0" rect="10,20" color="#1é234" interior-color="#12" opacity="NaN" width="inf" unknown-attr="xyz"/>
  </annots>
</xfdf>"##;
        let (imported, rep) = import_xfdf(&dst, bad_xfdf.as_bytes(), &ImportOptions::default())
            .expect("imports cleanly");
        assert_eq!(rep.annotations_imported, 1);
        let annots = read::array(&imported, imported.page(0).expect("page").dict(), "Annots");
        let annot = imported.resolve(&annots[0]);
        let dict = annot.as_dict().expect("annot dict");
        assert!(!dict.contains_key("C"));
        assert!(!dict.contains_key("IC"));
        assert!(!dict.contains_key("CA"));
        assert!(!dict.contains_key("BS"));
    }

    #[test]
    fn xfdf_imports_inreplyto_irt_nested_richtext_in_place_nm_updates_and_radio_as() {
        let objects = "\
            5 0 obj<</Type/Annot/Subtype/Text/Rect[10 10 30 30]/NM(note-root)/Contents(Initial)>>endobj \
            6 0 obj<</FT/Btn/Ff 32768/T(choice)/V/Off/Kids[7 0 R 8 0 R]>>endobj \
            7 0 obj<</Type/Annot/Subtype/Widget/Parent 6 0 R/Rect[10 40 30 60]/AS/Off/AP<</N<</OptA 9 0 R/Off 10 0 R>>>>>>endobj \
            8 0 obj<</Type/Annot/Subtype/Widget/Parent 6 0 R/Rect[40 40 60 60]/AS/Off/AP<</N<</OptB 9 0 R/Off 10 0 R>>>>>>endobj \
            9 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 20 20]/Length 0>>stream\n\nendstream\nendobj \
            10 0 obj<</Type/XObject/Subtype/Form/BBox[0 0 20 20]/Length 0>>stream\n\nendstream\nendobj";
        let base = page_file_with(
            "/AcroForm<</Fields[6 0 R]>>",
            "/Annots[5 0 R 7 0 R 8 0 R]",
            "",
            objects,
        );

        let xfdf = br#"<?xml version="1.0" encoding="UTF-8"?>
<xfdf xmlns="http://ns.adobe.com/xfdf/">
  <fields>
    <field name="choice"><value>OptB</value></field>
  </fields>
  <annots>
    <text page="0" rect="12,12,32,32" name="reply-1" inreplyto="note-root" replyType="R">
      <contents>Reply text</contents>
      <contents-richtext><body xmlns="http://www.w3.org/1999/xhtml"><p>Reply <b>bold</b></p></body></contents-richtext>
    </text>
    <text page="0" rect="10,10,30,30" name="note-root">
      <contents>Updated in place</contents>
    </text>
  </annots>
</xfdf>"#;

        let (imported, rep) = import_xfdf(&base, xfdf, &ImportOptions::default()).expect("imports");
        assert_eq!(rep.fields_updated, 1);
        assert_eq!(rep.annotations_imported, 2);

        // Existing note-root updated in place (3 Existing + 1 Reply = 4 annots, no duplicate!).
        let annots = read::array(&imported, imported.page(0).expect("p0").dict(), "Annots");
        assert_eq!(annots.len(), 4);

        let root_dict = imported
            .object(ObjRef::new(5, 0))
            .as_dict()
            .cloned()
            .expect("note-root");
        assert_eq!(
            read::text(&imported, &root_dict, "Contents").as_deref(),
            Some("Updated in place")
        );

        let reply_dict = imported
            .resolve(&annots[3])
            .as_dict()
            .cloned()
            .expect("reply-1");
        assert_eq!(
            reply_dict.get("IRT").and_then(Object::as_reference),
            Some(ObjRef::new(5, 0))
        );
        let rc = read::text(&imported, &reply_dict, "RC").expect("RC");
        assert!(
            rc.contains("<body") && rc.contains("<b>bold</b>"),
            "expected nested XHTML in /RC, got {rc:?}"
        );

        // Radio widgets: OptA widget stays /Off, OptB widget becomes /OptB, parent field has no /AS.
        let parent_f = imported
            .object(ObjRef::new(6, 0))
            .as_dict()
            .cloned()
            .expect("f6");
        assert!(!parent_f.contains_key("AS"));
        let w_a = imported
            .object(ObjRef::new(7, 0))
            .as_dict()
            .cloned()
            .expect("w7");
        let w_b = imported
            .object(ObjRef::new(8, 0))
            .as_dict()
            .cloned()
            .expect("w8");
        assert_eq!(read::name(&imported, &w_a, "AS").as_deref(), Some("Off"));
        assert_eq!(read::name(&imported, &w_b, "AS").as_deref(), Some("OptB"));
    }
}
