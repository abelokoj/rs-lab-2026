//! Editing PDF navigation structures: page labels (ISO 32000-2, 12.4.2), document outlines /
//! bookmarks (12.3.3), and named destinations (12.3.2.3).

use std::sync::Arc;

use rupdf_core::Point;
use rupdf_display::{Destination, DestinationView, LinkTarget, OutlineItem};
use rupdf_font::FontLibrary;
use rupdf_font::cmap::NoCMaps;

use super::ProtectError;
use super::read;
use crate::PdfDocument;
use crate::resource::LoaderOptions;
use crate::syntax::{
    Dict, Edit, File, LabelRange, ObjRef, Object, PdfString, read_name_tree, write_name_tree,
};

/// Returns the page label ranges of `file`, sorted by first page.
#[must_use]
pub fn page_labels(file: &File) -> Vec<LabelRange> {
    file.page_labels()
}

/// Replaces the document's `/PageLabels` number tree and returns a new [`File`].
///
/// Passing an empty slice removes `/PageLabels`.
#[must_use]
pub fn set_page_labels(file: &File, ranges: &[LabelRange]) -> File {
    let mut edit = Edit::new(file);
    edit.set_page_labels(ranges);
    edit.commit()
}

/// Replaces the document outline (bookmarks, `/Catalog /Outlines`) and returns a new [`File`].
///
/// Passing an empty slice removes `/Outlines`.
///
/// # Errors
///
/// Fails if an outline item targets a page index that is out of range.
pub fn set_outline(file: &File, items: &[OutlineItem]) -> Result<File, ProtectError> {
    let mut edit = Edit::new(file);
    if items.is_empty() {
        edit.update_root(|root| {
            root.remove("Outlines");
        });
        return Ok(edit.commit());
    }

    let root_ref = edit.allocate();
    let (first, last, open_count) = write_outline_level(&mut edit, root_ref, items)?;

    let mut root_dict = Dict::new();
    root_dict.set("Type", Object::name("Outlines"));
    if let Some(first) = first {
        root_dict.set("First", first);
    }
    if let Some(last) = last {
        root_dict.set("Last", last);
    }
    root_dict.set("Count", i64::try_from(open_count).unwrap_or(i64::MAX));
    edit.set(root_ref, root_dict);
    edit.update_root(|root| root.set("Outlines", root_ref));
    Ok(edit.commit())
}

/// Returns every named destination in `file` (from `/Names /Dests` and legacy `/Catalog /Dests`).
#[must_use]
pub fn named_destinations(file: &File) -> Vec<(String, Destination)> {
    let doc = lightweight_document(file);
    let mut out = Vec::new();
    let root = file.root();

    // PDF 1.2+ /Names /Dests name tree.
    let names = read::dict(file, &root, "Names");
    if let Some(dests_tree) = names.get("Dests") {
        for (key, value) in read_name_tree(file, dests_tree) {
            if let Some(dest) = doc.destination(&value) {
                out.push((key.to_text(), dest));
            }
        }
    }

    // Legacy PDF 1.1 /Catalog /Dests dictionary.
    if let Object::Dict(legacy) = file.get(&root, "Dests") {
        for (key, value) in legacy.iter() {
            let name = key.to_text().into_owned();
            if !out.iter().any(|(existing, _)| existing == &name)
                && let Some(dest) = doc.destination(value)
            {
                out.push((name, dest));
            }
        }
    }

    out
}

/// Inserts or replaces a single named destination in `/Names /Dests` and returns a new [`File`].
///
/// # Errors
///
/// Fails if `destination.page` is out of range.
pub fn set_named_destination(
    file: &File,
    name: &str,
    destination: Destination,
) -> Result<File, ProtectError> {
    let mut edit = Edit::new(file);
    let dest_obj = encode_destination(edit.file(), destination)?;
    let dest_ref = edit.add(dest_obj);

    let root = edit.file().root();
    let mut names = read::dict(edit.file(), &root, "Names");
    let mut entries = match names.get("Dests") {
        Some(tree) => read_name_tree(edit.file(), tree),
        None => Vec::new(),
    };
    entries.retain(|(key, _)| key.to_text() != name);
    entries.push((PdfString::from_text(name), dest_ref.into()));

    let tree = write_name_tree(&mut edit, entries);
    names.set("Dests", tree);
    edit.update_root(|root| {
        root.set("Names", names);
    });
    Ok(edit.commit())
}

/// Removes a named destination from `/Names /Dests` (and legacy `/Catalog /Dests`).
///
/// Returns `(File, removed)`.
#[must_use]
pub fn remove_named_destination(file: &File, name: &str) -> (File, bool) {
    let mut edit = Edit::new(file);
    let mut removed = false;
    let root = edit.file().root();

    let mut names = read::dict(edit.file(), &root, "Names");
    if let Some(tree) = names.get("Dests").cloned() {
        let mut entries = read_name_tree(edit.file(), &tree);
        let before = entries.len();
        entries.retain(|(key, _)| key.to_text() != name);
        if entries.len() < before {
            removed = true;
            if entries.is_empty() {
                names.remove("Dests");
            } else {
                let new_tree = write_name_tree(&mut edit, entries);
                names.set("Dests", new_tree);
            }
            edit.update_root(|root| {
                if names.is_empty() {
                    root.remove("Names");
                } else {
                    root.set("Names", names);
                }
            });
        }
    }

    if let Object::Dict(legacy) = edit.file().get(&edit.file().root(), "Dests") {
        let mut legacy = Dict::clone(&legacy);
        if legacy.remove(name).is_some() {
            removed = true;
            edit.update_root(|root| {
                if legacy.is_empty() {
                    root.remove("Dests");
                } else {
                    root.set("Dests", legacy);
                }
            });
        }
    }

    (edit.commit(), removed)
}

/// Replaces all named destinations in `/Names /Dests` with `destinations`.
///
/// # Errors
///
/// Fails if any destination targets a page index out of range.
pub fn set_named_destinations(
    file: &File,
    destinations: &[(String, Destination)],
) -> Result<File, ProtectError> {
    let mut edit = Edit::new(file);
    let mut entries = Vec::with_capacity(destinations.len());
    for (name, dest) in destinations {
        let dest_obj = encode_destination(edit.file(), *dest)?;
        let dest_ref = edit.add(dest_obj);
        entries.push((PdfString::from_text(name), dest_ref.into()));
    }

    let root = edit.file().root();
    let mut names = read::dict(edit.file(), &root, "Names");
    if entries.is_empty() {
        names.remove("Dests");
    } else {
        let tree = write_name_tree(&mut edit, entries);
        names.set("Dests", tree);
    }
    edit.update_root(|root| {
        root.remove("Dests");
        if names.is_empty() {
            root.remove("Names");
        } else {
            root.set("Names", names);
        }
    });
    Ok(edit.commit())
}

// =========================================================================
// Helpers
// =========================================================================

fn write_outline_level(
    edit: &mut Edit,
    parent: ObjRef,
    items: &[OutlineItem],
) -> Result<(Option<ObjRef>, Option<ObjRef>, usize), ProtectError> {
    if items.is_empty() {
        return Ok((None, None, 0));
    }
    let ids: Vec<ObjRef> = (0..items.len()).map(|_| edit.allocate()).collect();
    let mut visible_total = items.len();

    for (index, (item, &id)) in items.iter().zip(&ids).enumerate() {
        let (child_first, child_last, child_open) = write_outline_level(edit, id, &item.children)?;

        let mut dict = Dict::new();
        dict.set("Title", PdfString::from_text(&item.title));
        dict.set("Parent", parent);
        if index > 0 {
            dict.set("Prev", ids[index - 1]);
        }
        if index + 1 < ids.len() {
            dict.set("Next", ids[index + 1]);
        }
        if let Some(first) = child_first {
            dict.set("First", first);
        }
        if let Some(last) = child_last {
            dict.set("Last", last);
        }
        if !item.children.is_empty() {
            let signed_count = i64::try_from(child_open).unwrap_or(i64::MAX);
            if item.open {
                dict.set("Count", signed_count);
                visible_total = visible_total.saturating_add(child_open);
            } else {
                dict.set("Count", -signed_count);
            }
        }
        let flags = i64::from(item.italic) | (i64::from(item.bold) << 1);
        if flags != 0 {
            dict.set("F", flags);
        }
        if let Some(color) = item.color {
            dict.set("C", read::number_array(color));
        }
        if let Some(target) = &item.target {
            attach_target(edit.file(), &mut dict, target)?;
        }
        edit.set(id, dict);
    }

    Ok((ids.first().copied(), ids.last().copied(), visible_total))
}

fn attach_target(file: &File, dict: &mut Dict, target: &LinkTarget) -> Result<(), ProtectError> {
    match target {
        LinkTarget::Internal(dest) => {
            dict.set("Dest", encode_destination(file, *dest)?);
        }
        LinkTarget::Uri(uri) => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("URI"));
            action.set("URI", PdfString::new(uri.as_bytes()));
            dict.set("A", action);
        }
        LinkTarget::File { path, destination } => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("GoToR"));
            action.set("F", PdfString::from_text(path));
            if let Some(dest) = destination.as_deref()
                && let Some(d) = remote_dest_object(dest)
            {
                action.set("D", d);
            }
            dict.set("A", action);
        }
        LinkTarget::Attachment { name, destination } => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("GoToE"));
            let mut tdict = Dict::new();
            tdict.set("R", Object::name("C"));
            tdict.set("N", PdfString::from_text(name));
            action.set("T", tdict);
            if let Some(dest) = destination.as_deref()
                && let Some(d) = remote_dest_object(dest)
            {
                action.set("D", d);
            }
            dict.set("A", action);
        }
        LinkTarget::Named(name) => {
            dict.set("Dest", PdfString::from_text(name));
        }
        LinkTarget::Command(cmd) => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("Named"));
            action.set("N", Object::name(cmd));
            dict.set("A", action);
        }
        LinkTarget::Launch(path) => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("Launch"));
            action.set("F", PdfString::from_text(path));
            dict.set("A", action);
        }
        LinkTarget::Script(js) => {
            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("JavaScript"));
            action.set("JS", PdfString::from_text(js));
            dict.set("A", action);
        }
        _ => {}
    }
    Ok(())
}

fn remote_dest_object(target: &LinkTarget) -> Option<Object> {
    match target {
        LinkTarget::Named(name) => Some(PdfString::from_text(name).into()),
        LinkTarget::Internal(dest) => {
            let page = Object::Int(i64::try_from(dest.page).unwrap_or(0));
            let items: Vec<Object> = match dest.view {
                DestinationView::Position { x, y, zoom } => vec![
                    page,
                    Object::name("XYZ"),
                    x.map_or(Object::Null, read::number),
                    y.map_or(Object::Null, read::number),
                    zoom.map_or(Object::Null, read::number),
                ],
                DestinationView::Fit => vec![page, Object::name("Fit")],
                DestinationView::FitWidth(top) => vec![
                    page,
                    Object::name("FitH"),
                    top.map_or(Object::Null, read::number),
                ],
                DestinationView::FitHeight(left) => vec![
                    page,
                    Object::name("FitV"),
                    left.map_or(Object::Null, read::number),
                ],
                DestinationView::FitArea(rect) => vec![
                    page,
                    Object::name("FitR"),
                    read::number(rect.x0),
                    read::number(rect.y0),
                    read::number(rect.x1),
                    read::number(rect.y1),
                ],
                _ => vec![page, Object::name("Fit")],
            };
            Some(items.into())
        }
        _ => None,
    }
}

fn lightweight_document(file: &File) -> PdfDocument {
    PdfDocument::new(
        file.clone(),
        LoaderOptions {
            fonts: Arc::new(FontLibrary::new()),
            cmaps: Arc::new(NoCMaps),
        },
    )
}

fn encode_destination(file: &File, dest: Destination) -> Result<Object, ProtectError> {
    let page = file.page(dest.page)?;
    let target: Object = match page.id() {
        Some(id) => id.into(),
        None => read::count(dest.page),
    };
    let to_pdf = page.geometry(file).to_pdf();
    let mut items = vec![target];
    match dest.view {
        DestinationView::Fit => {
            items.push(Object::name("Fit"));
        }
        DestinationView::Position { x, y, zoom } => {
            items.push(Object::name("XYZ"));
            let pt = to_pdf.transform_point(Point::new(x.unwrap_or(0.0), y.unwrap_or(0.0)));
            items.push(x.map_or(Object::Null, |_| read::number(pt.x)));
            items.push(y.map_or(Object::Null, |_| read::number(pt.y)));
            items.push(zoom.map_or(Object::Null, read::number));
        }
        DestinationView::FitWidth(top) => {
            items.push(Object::name("FitH"));
            let pdf_y = top.map(|y| to_pdf.transform_point(Point::new(0.0, y)).y);
            items.push(pdf_y.map_or(Object::Null, read::number));
        }
        DestinationView::FitHeight(left) => {
            items.push(Object::name("FitV"));
            let pdf_x = left.map(|x| to_pdf.transform_point(Point::new(x, 0.0)).x);
            items.push(pdf_x.map_or(Object::Null, read::number));
        }
        DestinationView::FitArea(rect) => {
            items.push(Object::name("FitR"));
            let pdf_r = to_pdf.transform_rect(rect);
            items.extend([
                read::number(pdf_r.x0),
                read::number(pdf_r.y0),
                read::number(pdf_r.x1),
                read::number(pdf_r.y1),
            ]);
        }
        _ => {
            items.push(Object::name("Fit"));
        }
    }
    Ok(items.into())
}

#[cfg(test)]
mod tests {
    use rupdf_display::PagedDocument;

    use super::*;
    use crate::protect::testing::page_file;
    use crate::syntax::LabelStyle;

    #[test]
    fn outlines_named_destinations_and_page_labels_round_trip() {
        let file = page_file("", "", "");

        // 1. Page labels.
        let ranges = vec![LabelRange {
            first_page: 0,
            style: Some(LabelStyle::LowerRoman),
            prefix: "p-".into(),
            start: 1,
        }];
        let file = set_page_labels(&file, &ranges);
        assert_eq!(page_labels(&file), ranges);
        assert_eq!(file.page_label(0), "p-i");

        // 2. Outlines.
        let outline = vec![OutlineItem {
            title: "Chapter 1".into(),
            target: Some(LinkTarget::Internal(Destination {
                page: 0,
                view: DestinationView::Fit,
            })),
            open: true,
            bold: true,
            italic: false,
            color: Some([0.1, 0.2, 0.8]),
            children: vec![OutlineItem {
                title: "Section 1.1".into(),
                target: Some(LinkTarget::Uri("https://example.org".into())),
                open: false,
                bold: false,
                italic: true,
                color: None,
                children: Vec::new(),
            }],
        }];
        let file = set_outline(&file, &outline).expect("sets outline");
        let doc = lightweight_document(&file);
        let read_outline = doc.outline();
        assert_eq!(read_outline.len(), 1);
        assert_eq!(read_outline[0].title, "Chapter 1");
        assert!(read_outline[0].bold && read_outline[0].open);
        assert_eq!(read_outline[0].children.len(), 1);
        assert_eq!(read_outline[0].children[0].title, "Section 1.1");

        // 3. Named destinations.
        let dest = Destination {
            page: 0,
            view: DestinationView::FitWidth(Some(20.0)),
        };
        let file = set_named_destination(&file, "intro", dest).expect("sets dest");
        let listed = named_destinations(&file);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "intro");
        assert_eq!(listed[0].1.page, 0);

        let (file, removed) = remove_named_destination(&file, "intro");
        assert!(removed);
        assert!(named_destinations(&file).is_empty());
    }
}
