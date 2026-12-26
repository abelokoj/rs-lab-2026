//! Document navigation, links, outlines, page labels, named destinations, attachments,
//! metadata `/Info`, and viewer preferences.

use std::collections::BTreeMap;

use rupdf_codec::crypto::md5;
use rupdf_core::{Matrix, Point, Quad, Rect};
use rupdf_display::{Destination, DestinationView, Link, LinkTarget, OutlineItem};

use super::conformance::WriterConformanceState;
use super::error::WritePdfError;
use super::objects::{
    Target, f32_array, pack, real32, rect_array, write_name_tree_target, write_number_tree_target,
};
use super::options::{DocumentMetadata, PdfALevel, ViewerPreferences};
use crate::syntax::object::int;
use crate::syntax::{Dict, FileSpec, LabelRange, LabelStyle, ObjRef, Object, PdfString};

/// Resolves page indices to indirect page [`ObjRef`]s and known page heights, and accepts
/// newly allocated PDF objects directly.
pub(super) trait PageLocator: Target {
    /// Returns (or pre-allocates) the [`ObjRef`] for `page_index`.
    fn page_ref(&mut self, page_index: usize) -> Result<ObjRef, WritePdfError>;
    /// Returns the page height in points for `page_index`, if already known.
    fn page_height(&self, page_index: usize) -> f32;
}

/// Converts a [`Destination`] (in page space, y down) into a PDF explicit destination array.
pub(super) fn destination_array<L: PageLocator + ?Sized>(
    dest: &Destination,
    locator: &mut L,
) -> Result<Object, WritePdfError> {
    let page_ref = locator.page_ref(dest.page)?;
    let height = locator.page_height(dest.page);
    let to_pdf_y = |y: f32| height - y;
    let items: Vec<Object> = match dest.view {
        DestinationView::Position { x, y, zoom } => vec![
            Object::Reference(page_ref),
            Object::name("XYZ"),
            x.map_or(Object::Null, real32),
            y.map_or(Object::Null, |v| real32(to_pdf_y(v))),
            zoom.map_or(Object::Null, real32),
        ],
        DestinationView::Fit => vec![Object::Reference(page_ref), Object::name("Fit")],
        DestinationView::FitWidth(top) => vec![
            Object::Reference(page_ref),
            Object::name("FitH"),
            top.map_or(Object::Null, |v| real32(to_pdf_y(v))),
        ],
        DestinationView::FitHeight(left) => vec![
            Object::Reference(page_ref),
            Object::name("FitV"),
            left.map_or(Object::Null, real32),
        ],
        DestinationView::FitArea(rect) => {
            let pdf_rect = Rect::new(rect.x0, to_pdf_y(rect.y1), rect.x1, to_pdf_y(rect.y0));
            vec![
                Object::Reference(page_ref),
                Object::name("FitR"),
                real32(pdf_rect.x0),
                real32(pdf_rect.y0),
                real32(pdf_rect.x1),
                real32(pdf_rect.y1),
            ]
        }
        _ => vec![Object::Reference(page_ref), Object::name("Fit")],
    };
    Ok(items.into())
}

/// Converts a [`LinkTarget`] into either a `/Dest` object or an `/A` action dictionary.
pub(super) fn target_entry<L: PageLocator + ?Sized>(
    target: &LinkTarget,
    locator: &mut L,
    conformance: &mut WriterConformanceState,
) -> Result<Option<(&'static str, Object)>, WritePdfError> {
    match target {
        LinkTarget::Internal(dest) => {
            let arr = destination_array(dest, locator)?;
            Ok(Some(("Dest", arr)))
        }
        LinkTarget::Named(name) => Ok(Some(("Dest", PdfString::from_text(name).into()))),
        LinkTarget::Uri(uri) => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("URI"));
            action.set("URI", PdfString::new(uri.as_bytes()));
            Ok(Some(("A", action.into())))
        }
        LinkTarget::File { path, destination } => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("GoToR"));
            let mut fspec = Dict::new();
            fspec.set("Type", Object::name("Filespec"));
            fspec.set("F", PdfString::from_text(path));
            fspec.set("UF", PdfString::from_text(path));
            action.set("F", fspec);
            if let Some(dest) = destination.as_deref()
                && let Some(d_obj) = remote_dest_object(dest)
            {
                action.set("D", d_obj);
            }
            Ok(Some(("A", action.into())))
        }
        LinkTarget::Attachment { name, destination } => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("GoToE"));
            let mut target_dict = Dict::new();
            target_dict.set("R", Object::name("C"));
            target_dict.set("N", PdfString::from_text(name));
            action.set("T", target_dict);
            if let Some(dest) = destination.as_deref()
                && let Some(d_obj) = remote_dest_object(dest)
            {
                action.set("D", d_obj);
            }
            Ok(Some(("A", action.into())))
        }
        LinkTarget::Command(cmd) => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("Named"));
            action.set("N", Object::name(cmd));
            Ok(Some(("A", action.into())))
        }
        LinkTarget::Launch(path) => {
            conformance.has_forbidden_actions = true;
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("Launch"));
            action.set("F", PdfString::from_text(path));
            Ok(Some(("A", action.into())))
        }
        LinkTarget::Script(js) => {
            conformance.has_forbidden_actions = true;
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("JavaScript"));
            action.set("JS", PdfString::from_text(js));
            Ok(Some(("A", action.into())))
        }
        _ => Ok(None),
    }
}

fn remote_dest_object(target: &LinkTarget) -> Option<Object> {
    match target {
        LinkTarget::Named(name) => Some(PdfString::from_text(name).into()),
        LinkTarget::Internal(dest) => {
            let page = int(dest.page);
            let items: Vec<Object> = match dest.view {
                DestinationView::Position { x, y, zoom } => vec![
                    page,
                    Object::name("XYZ"),
                    x.map_or(Object::Null, real32),
                    y.map_or(Object::Null, real32),
                    zoom.map_or(Object::Null, real32),
                ],
                DestinationView::Fit => vec![page, Object::name("Fit")],
                DestinationView::FitWidth(top) => {
                    vec![page, Object::name("FitH"), top.map_or(Object::Null, real32)]
                }
                DestinationView::FitHeight(left) => vec![
                    page,
                    Object::name("FitV"),
                    left.map_or(Object::Null, real32),
                ],
                DestinationView::FitArea(rect) => vec![
                    page,
                    Object::name("FitR"),
                    real32(rect.x0),
                    real32(rect.y0),
                    real32(rect.x1),
                    real32(rect.y1),
                ],
                _ => vec![page, Object::name("Fit")],
            };
            Some(items.into())
        }
        _ => None,
    }
}

/// Writes a `/Subtype /Link` annotation for `link` on `page_ref` and returns its [`ObjRef`].
///
/// If `preallocated` is `Some`, writes into that object number instead of allocating a new one.
#[allow(clippy::too_many_arguments)]
pub(super) fn write_link_annotation<L: PageLocator + ?Sized>(
    locator: &mut L,
    preallocated: Option<ObjRef>,
    link: &Link,
    page_ref: ObjRef,
    to_pdf: Matrix,
    struct_parent: Option<i64>,
    conformance: &mut WriterConformanceState,
) -> Result<Option<ObjRef>, WritePdfError> {
    if link.areas.is_empty() {
        return Ok(None);
    }
    let mut bounds = Rect::INVALID;
    let mut quad_points: Vec<f32> = Vec::with_capacity(link.areas.len() * 8);
    for quad in &link.areas {
        let q = to_pdf.transform_quad(*quad);
        bounds = bounds.enclose(q.bounds());
        for p in [q.ul, q.ur, q.ll, q.lr] {
            quad_points.push(p.x);
            quad_points.push(p.y);
        }
    }
    if !bounds.is_valid() {
        return Ok(None);
    }

    let mut dict = Dict::new();
    dict.set("Type", Object::name("Annot"));
    dict.set("Subtype", Object::name("Link"));
    dict.set("Rect", rect_array(bounds));
    dict.set(
        "Border",
        vec![Object::Int(0), Object::Int(0), Object::Int(0)],
    );
    dict.set("F", 4); // Print flag (required by PDF/A).
    dict.set("P", page_ref);
    if link.areas.len() > 1 || !is_axis_aligned_rect(&link.areas[0], bounds, to_pdf) {
        dict.set("QuadPoints", f32_array(&quad_points));
    }
    if let Some(desc) = &link.description
        && !desc.trim().is_empty()
    {
        dict.set("Contents", PdfString::from_text(desc));
    } else {
        conformance.links_missing_alt += 1;
    }
    if let Some(sp) = struct_parent {
        dict.set("StructParent", sp);
    }
    if let Some((key, val)) = target_entry(&link.target, locator, conformance)? {
        dict.set(key, val);
    }
    let id = match preallocated {
        Some(id) => {
            locator.put(id, dict.into())?;
            id
        }
        None => locator.add(dict)?,
    };
    Ok(Some(id))
}

fn is_axis_aligned_rect(quad: &Quad, pdf_bounds: Rect, to_pdf: Matrix) -> bool {
    let q = to_pdf.transform_quad(*quad);
    let close = |a: Point, b: Point| (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3;
    close(q.ul, Point::new(pdf_bounds.x0, pdf_bounds.y1))
        && close(q.ur, Point::new(pdf_bounds.x1, pdf_bounds.y1))
        && close(q.ll, Point::new(pdf_bounds.x0, pdf_bounds.y0))
        && close(q.lr, Point::new(pdf_bounds.x1, pdf_bounds.y0))
}

/// Writes the document `/Outlines` tree and returns its root [`ObjRef`], or `None` if empty.
pub(super) fn write_outlines<L: PageLocator + ?Sized>(
    locator: &mut L,
    items: &[OutlineItem],
    conformance: &mut WriterConformanceState,
) -> Result<Option<ObjRef>, WritePdfError> {
    if items.is_empty() {
        return Ok(None);
    }
    let root_ref = locator.allocate()?;
    let (first, last, visible) = write_outline_siblings(locator, items, root_ref, conformance)?;
    let mut root = Dict::new();
    root.set("Type", Object::name("Outlines"));
    if let (Some(first), Some(last)) = (first, last) {
        root.set("First", first);
        root.set("Last", last);
        root.set("Count", visible);
    }
    locator.put(root_ref, root.into())?;
    Ok(Some(root_ref))
}

fn write_outline_siblings<L: PageLocator + ?Sized>(
    locator: &mut L,
    items: &[OutlineItem],
    parent: ObjRef,
    conformance: &mut WriterConformanceState,
) -> Result<(Option<ObjRef>, Option<ObjRef>, i64), WritePdfError> {
    if items.is_empty() {
        return Ok((None, None, 0));
    }
    let mut refs = Vec::with_capacity(items.len());
    for _ in items {
        refs.push(locator.allocate()?);
    }
    let mut total_visible: i64 = 0;
    for (idx, item) in items.iter().enumerate() {
        let id = refs[idx];
        let (child_first, child_last, child_visible) =
            write_outline_siblings(locator, &item.children, id, conformance)?;
        let mut dict = Dict::new();
        dict.set("Title", PdfString::from_text(&item.title));
        dict.set("Parent", parent);
        if idx > 0 {
            dict.set("Prev", refs[idx - 1]);
        }
        if idx + 1 < refs.len() {
            dict.set("Next", refs[idx + 1]);
        }
        if let (Some(f), Some(l)) = (child_first, child_last) {
            dict.set("First", f);
            dict.set("Last", l);
            let count = if item.open {
                child_visible
            } else {
                -child_visible
            };
            dict.set("Count", count);
        }
        if let Some(link_target) = &item.target
            && let Some((key, val)) = target_entry(link_target, locator, conformance)?
        {
            dict.set(key, val);
        }
        let flags = i64::from(item.italic) | (i64::from(item.bold) << 1);
        if flags != 0 {
            dict.set("F", flags);
        }
        if let Some(color) = item.color {
            dict.set("C", f32_array(&color));
        }
        locator.put(id, dict.into())?;
        total_visible += 1;
        if item.open {
            total_visible += child_visible;
        }
    }
    Ok((refs.first().copied(), refs.last().copied(), total_visible))
}

/// Writes a `/PageLabels` number tree, or `None` if `ranges` is empty.
pub(super) fn write_page_labels<T: Target + ?Sized>(
    target: &mut T,
    ranges: &[LabelRange],
) -> Result<Option<Object>, WritePdfError> {
    if ranges.is_empty() {
        return Ok(None);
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
            (
                int(range.first_page).as_int().unwrap_or(i64::MAX),
                dict.into(),
            )
        })
        .collect();
    if !entries.iter().any(|(first, _)| *first == 0) {
        let mut dict = Dict::new();
        dict.set("S", Object::name("D"));
        entries.push((0, dict.into()));
    }
    Ok(Some(write_number_tree_target(target, entries)?))
}

/// Writes the `/Dests` name tree for named destinations.
pub(super) fn write_named_destinations<L: PageLocator + ?Sized>(
    locator: &mut L,
    dests: &BTreeMap<String, Destination>,
) -> Result<Option<Object>, WritePdfError> {
    if dests.is_empty() {
        return Ok(None);
    }
    let mut entries = Vec::with_capacity(dests.len());
    for (name, dest) in dests {
        let mut d = Dict::new();
        d.set("D", destination_array(dest, locator)?);
        let d_ref = locator.add(d)?;
        entries.push((PdfString::from_text(name), Object::Reference(d_ref)));
    }
    Ok(Some(write_name_tree_target(locator, entries)?))
}

/// Writes embedded file attachments and returns `(/EmbeddedFiles tree, /AF array refs)`.
pub(super) fn write_attachments<T: Target + ?Sized>(
    target: &mut T,
    attachments: &[(FileSpec, Vec<u8>)],
    conformance: &mut WriterConformanceState,
) -> Result<(Option<Object>, Vec<ObjRef>), WritePdfError> {
    if attachments.is_empty() {
        return Ok((None, Vec::new()));
    }
    conformance.has_attachments = true;
    let mut entries = Vec::with_capacity(attachments.len());
    let mut af_refs = Vec::with_capacity(attachments.len());
    for (spec, data) in attachments {
        if spec.relationship.is_none() {
            conformance.attachments_missing_af_rel += 1;
        }
        if spec.mime_type.is_none() {
            conformance.attachments_missing_mime += 1;
        }
        let mut params = Dict::new();
        params.set("Size", int(data.len()));
        params.set("CheckSum", PdfString::new_hex(md5(data)));
        if let Some(created) = spec.created {
            params.set("CreationDate", created.to_pdf_string());
        }
        if let Some(modified) = spec.modified {
            params.set("ModDate", modified.to_pdf_string());
        }
        let mut stream_dict = Dict::new();
        stream_dict.set("Type", Object::name("EmbeddedFile"));
        if let Some(mime) = &spec.mime_type {
            stream_dict.set("Subtype", Object::name(mime));
        }
        stream_dict.set("Params", params);
        let ef_ref = target.add(pack(stream_dict, data.clone()))?;

        let mut ef = Dict::new();
        ef.set("F", ef_ref);
        ef.set("UF", ef_ref);

        let mut fs = Dict::new();
        fs.set("Type", Object::name("Filespec"));
        fs.set("F", PdfString::from_text(&spec.name));
        fs.set("UF", PdfString::from_text(&spec.name));
        fs.set("EF", ef);
        if let Some(desc) = &spec.description {
            fs.set("Desc", PdfString::from_text(desc));
        }
        if let Some(rel) = &spec.relationship {
            fs.set("AFRelationship", rel.clone());
        }
        let fs_ref = target.add(fs)?;
        af_refs.push(fs_ref);
        entries.push((PdfString::from_text(&spec.name), Object::Reference(fs_ref)));
    }
    Ok((Some(write_name_tree_target(target, entries)?), af_refs))
}

/// Builds a `/ViewerPreferences` dictionary if any preference is set.
pub(super) fn viewer_preferences_dict(prefs: &ViewerPreferences) -> Option<Dict> {
    if prefs.is_empty_dict() {
        return None;
    }
    let mut dict = Dict::new();
    if prefs.hide_toolbar {
        dict.set("HideToolbar", true);
    }
    if prefs.hide_menubar {
        dict.set("HideMenubar", true);
    }
    if prefs.hide_window_ui {
        dict.set("HideWindowUI", true);
    }
    if prefs.fit_window {
        dict.set("FitWindow", true);
    }
    if prefs.center_window {
        dict.set("CenterWindow", true);
    }
    if prefs.display_doc_title {
        dict.set("DisplayDocTitle", true);
    }
    if let Some(mode) = prefs.non_full_screen_page_mode {
        dict.set("NonFullScreenPageMode", Object::name(mode.pdf_name()));
    }
    if let Some(dir) = prefs.direction {
        dict.set("Direction", Object::name(dir.pdf_name()));
    }
    if let Some(scaling) = prefs.print_scaling {
        dict.set("PrintScaling", Object::name(scaling.pdf_name()));
    }
    if let Some(duplex) = prefs.duplex {
        dict.set("Duplex", Object::name(duplex.pdf_name()));
    }
    Some(dict)
}

/// Builds the trailer `/Info` dictionary synchronized with XMP metadata.
///
/// For PDF/A-4 (ISO 19005-4, 6.1.3), only `/CreationDate` and `/ModDate` are written so `/Info`
/// stays conformant with PDF 2.0 deprecation rules.
pub(super) fn info_dict(meta: &DocumentMetadata, pdf_a: Option<PdfALevel>) -> Option<Dict> {
    let mut dict = Dict::new();
    if matches!(pdf_a, Some(PdfALevel::A4 | PdfALevel::A4f)) {
        if let Some(created) = meta.created {
            dict.set("CreationDate", created.to_pdf_string());
        }
        if let Some(modified) = meta.modified {
            dict.set("ModDate", modified.to_pdf_string());
        }
        return (!dict.is_empty()).then_some(dict);
    }
    if let Some(title) = &meta.title {
        dict.set("Title", PdfString::from_text(title));
    }
    if let Some(author) = &meta.author {
        dict.set("Author", PdfString::from_text(author));
    }
    if let Some(subject) = &meta.subject {
        dict.set("Subject", PdfString::from_text(subject));
    }
    if let Some(keywords) = &meta.keywords {
        dict.set("Keywords", PdfString::from_text(keywords));
    }
    if let Some(creator) = &meta.creator {
        dict.set("Creator", PdfString::from_text(creator));
    }
    let producer = meta.producer.as_deref().unwrap_or("RuPDF");
    dict.set("Producer", PdfString::from_text(producer));
    if let Some(created) = meta.created {
        dict.set("CreationDate", created.to_pdf_string());
    }
    if let Some(modified) = meta.modified {
        dict.set("ModDate", modified.to_pdf_string());
    }
    if let Some(trapped) = meta.trapped {
        dict.set("Trapped", Object::name(trapped.pdf_name()));
    }
    (!dict.is_empty()).then_some(dict)
}
