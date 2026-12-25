//! Actions, destinations, links, and outlines (ISO 32000-2, 12.3, 12.5.6.5, and 12.6).

use std::collections::{HashMap, HashSet};

use rupdf_core::{Matrix, Point, Quad, Rect};
use rupdf_display::{Destination, DestinationView, Link, LinkTarget, OutlineItem, Usage};

use super::annotation::{annotations, is_shown};
use super::layers::{LayerSwitch, RadioGroups};
use super::operation::real;
use super::read;
use crate::syntax::{
    Dict, File, FileSpec, Name, ObjRef, Object, Page, PdfString, encode_pdf_doc, find_in_name_tree,
};

/// Actions in one chain.
const MAX_ACTIONS: usize = 256;

/// Levels of an outline.
const MAX_LEVELS: usize = 64;

/// Entries of an outline.
const MAX_ITEMS: usize = 200_000;

/// Files embedded in one another.
const MAX_EMBEDDED: usize = 16;

/// Structure elements searched for the page of a destination.
const MAX_ELEMENTS: usize = 1000;

/// Points by which the areas of a link may stick out of its rectangle.
const LINK_TOLERANCE: f32 = 2.0;

/// What an interactive element does.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Action {
    /// Goes somewhere, opens something, or runs a command or script.
    Open(LinkTarget),
    /// `SetOCGState`: shows and hides layers; see
    /// [`LayerState::apply`](super::LayerState::apply).
    SetLayers {
        /// The changes in order.
        changes: Vec<(ObjRef, LayerSwitch)>,
        /// Whether radio-button groups are respected.
        groups: RadioGroups,
    },
    /// Any other action, such as those about forms and media.
    Other {
        /// The type, such as `SubmitForm`.
        kind: Name,
        /// The action dictionary.
        dict: Dict,
    },
}

/// Finds places in a document.
#[derive(Debug, Clone)]
pub(super) struct Navigator {
    /// Page indexes by object number.
    pages: HashMap<u32, usize>,
    base: Option<String>,
}

impl Navigator {
    pub(super) fn new(file: &File) -> Self {
        let mut pages = HashMap::new();
        if let Ok(index) = file.page_index() {
            for (at, entry) in index.entries.iter().enumerate() {
                if let Some(id) = entry.kid.as_reference() {
                    pages.entry(id.number).or_insert(at);
                }
            }
        }
        let uri = file.get(&file.root(), "URI");
        let base = uri.as_dict().and_then(|uri| uri_text(file, uri, "Base"));
        Self { pages, base }
    }

    /// Returns the index of a page object.
    pub(super) fn page_of(&self, object: &Object) -> Option<usize> {
        self.pages.get(&object.as_reference()?.number).copied()
    }

    /// Finds a destination: explicit, or the name of one.
    pub(super) fn destination(&self, file: &File, object: &Object) -> Option<Destination> {
        let resolved = file.resolve(object);
        let named = match &resolved {
            Object::Name(name) => find_named(file, name.as_bytes())?,
            Object::String(name) => find_named(file, name.as_bytes())?,
            _ => resolved,
        };
        let named = file.resolve(&named);
        let explicit = match named.as_dict() {
            Some(dict) => {
                let explicit = file.get(dict, "D");
                if explicit.as_array().is_none() {
                    return self.structure_destination(file, dict);
                }
                explicit
            }
            None => named,
        };
        let (target, view) = explicit.as_array()?.split_first()?;
        let page = self
            .page_of(target)
            .or_else(|| usize::try_from(file.resolve(target).as_int()?).ok())?;
        self.on_page(file, page, view)
    }

    /// Finds the destination `SD`, which names a structure element instead of a page.
    fn structure_destination(&self, file: &File, dict: &Dict) -> Option<Destination> {
        let destination = file.get(dict, "SD");
        let (element, view) = destination.as_array()?.split_first()?;
        let page = self.page_of_element(file, element)?;
        self.on_page(file, page, view)
    }

    /// Returns the page on which a structure element begins.
    fn page_of_element(&self, file: &File, element: &Object) -> Option<usize> {
        let mut waiting = vec![element.clone()];
        for _ in 0..MAX_ELEMENTS {
            let object = file.resolve(&waiting.pop()?);
            match &object {
                Object::Dict(dict) => {
                    if let Some(page) = dict.get("Pg").and_then(|page| self.page_of(page)) {
                        return Some(page);
                    }
                    waiting.extend(dict.get("K").cloned());
                }
                Object::Array(kids) => {
                    waiting.extend(kids.iter().take(MAX_ELEMENTS).rev().cloned());
                }
                _ => {}
            }
        }
        None
    }

    fn on_page(&self, file: &File, page: usize, view: &[Object]) -> Option<Destination> {
        let to_page = file.page(page).ok()?.geometry(file).to_page();
        Some(Destination {
            page,
            view: read_view(file, view, to_page),
        })
    }

    /// Reads an action and those chained to it, in the order to run them.
    pub(super) fn actions(&self, file: &File, action: &Object) -> Vec<Action> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let mut waiting = vec![action.clone()];
        while let Some(next) = waiting.pop() {
            if found.len() == MAX_ACTIONS || seen.len() == MAX_ACTIONS {
                break;
            }
            if let Some(id) = next.as_reference()
                && !seen.insert(id.number)
            {
                continue;
            }
            match file.resolve(&next) {
                Object::Dict(dict) => {
                    found.extend(self.action(file, &dict));
                    waiting.extend(dict.get("Next").cloned());
                }
                Object::Array(actions) => {
                    waiting.extend(actions.iter().take(MAX_ACTIONS).rev().cloned());
                }
                _ => {}
            }
        }
        found
    }

    fn action(&self, file: &File, dict: &Dict) -> Option<Action> {
        // Some writers leave out the type of links to web pages.
        let kind = read::name(file, dict, "S").or_else(|| {
            let is_uri = dict.contains_key("URI");
            is_uri.then(|| Name::new("URI"))
        })?;
        let target = match kind.as_bytes() {
            b"GoTo" => {
                let structure = self.structure_destination(file, dict);
                structure
                    .or_else(|| self.destination(file, dict.get("D")?))
                    .map(LinkTarget::Internal)
            }
            b"GoToR" => dict
                .get("F")
                .and_then(|spec| FileSpec::read(file, spec))
                .map(|spec| LinkTarget::File {
                    path: spec.name,
                    destination: remote_destination(file, dict).map(Box::new),
                }),
            b"GoToE" => self.embedded_target(file, dict),
            b"URI" => uri_text(file, dict, "URI").map(|uri| {
                LinkTarget::Uri(match &self.base {
                    Some(base) => resolve_uri(base, &uri),
                    None => uri,
                })
            }),
            b"Launch" => {
                let windows = file.get(dict, "Win");
                let spec = dict
                    .get("F")
                    .or_else(|| windows.as_dict()?.get("F"))
                    .and_then(|spec| FileSpec::read(file, spec));
                spec.map(|spec| LinkTarget::Launch(spec.name))
            }
            b"Named" => read::name(file, dict, "N")
                .map(|name| LinkTarget::Command(name.to_text().into_owned())),
            b"JavaScript" => script(file, dict).map(LinkTarget::Script),
            b"SetOCGState" => {
                return Some(Action::SetLayers {
                    changes: layer_changes(&file.get(dict, "State")),
                    groups: if file.get(dict, "PreserveRB").as_bool() == Some(false) {
                        RadioGroups::Ignore
                    } else {
                        RadioGroups::Keep
                    },
                });
            }
            _ => {
                return Some(Action::Other {
                    kind,
                    dict: dict.clone(),
                });
            }
        };
        if target.is_none() {
            file.diagnostics()
                .warn(format!("action {kind} leads nowhere"));
        }
        target.map(Action::Open)
    }

    /// Follows the target dictionaries of `GoToE` to a file inside other files.
    fn embedded_target(&self, file: &File, dict: &Dict) -> Option<LinkTarget> {
        let place = remote_destination(file, dict);
        let root = dict
            .get("F")
            .and_then(|spec| FileSpec::read(file, spec))
            .map(|spec| spec.name);
        // The names of the attachments to open one after the other.
        let mut steps: Vec<String> = Vec::new();
        let mut leaves_file = false;
        let mut step = file.get(dict, "T");
        for _ in 0..MAX_EMBEDDED {
            let Some(target) = step.as_dict() else {
                break;
            };
            if read::name(file, target, "R").is_some_and(|relation| relation == "P") {
                if steps.pop().is_none() {
                    leaves_file = true;
                }
            } else if let Some(name) = self.attachment_name(file, target) {
                steps.push(name);
            }
            step = file.get(target, "T");
        }
        if leaves_file {
            // The file that holds this one is not known here.
            return None;
        }
        let mut target = place;
        for name in steps.into_iter().rev() {
            target = Some(LinkTarget::Attachment {
                name,
                destination: target.map(Box::new),
            });
        }
        match root {
            Some(path) => Some(LinkTarget::File {
                path,
                destination: target.map(Box::new),
            }),
            None => target,
        }
    }

    /// Returns the name of the attachment that a target dictionary leads to.
    fn attachment_name(&self, file: &File, target: &Dict) -> Option<String> {
        if let Some(name) = read::text(file, target, "N") {
            return Some(name);
        }
        // Otherwise it belongs to an annotation of a page.
        let page = match file.get(target, "P") {
            Object::Int(page) => usize::try_from(page).ok()?,
            other => self.destination(file, &other)?.page,
        };
        let page = file.page(page).ok()?;
        let annotations = annotations(file, &page);
        let annotation = match file.get(target, "A") {
            Object::Int(at) => &annotations.get(usize::try_from(at).ok()?)?.1,
            Object::String(name) => {
                let named = annotations.iter().find(|(_, annotation)| {
                    read::text(file, annotation, "NM") == Some(name.to_text())
                });
                &named?.1
            }
            _ => return None,
        };
        let spec = annotation.get("FS")?;
        FileSpec::read(file, spec).map(|spec| spec.name)
    }

    /// Returns the target of a link annotation or outline item.
    fn target(&self, file: &File, dict: &Dict) -> Option<LinkTarget> {
        if let Some(destination) = dict.get("Dest") {
            return self
                .destination(file, destination)
                .map(LinkTarget::Internal);
        }
        let actions = self.actions(file, dict.get("A")?);
        actions.into_iter().find_map(|action| match action {
            Action::Open(target) => Some(target),
            _ => None,
        })
    }

    /// Returns the links of a page from top to bottom.
    pub(super) fn links(&self, file: &File, page: &Page) -> Vec<Link> {
        let to_page = page.geometry(file).to_page();
        let mut links: Vec<(Rect, Link)> = annotations(file, page)
            .into_iter()
            .filter(|(_, dict)| {
                read::name(file, dict, "Subtype").is_some_and(|subtype| subtype == "Link")
                    && is_shown(file, dict, Usage::View)
            })
            .filter_map(|(_, dict)| {
                let areas: Vec<Quad> = link_areas(file, &dict)?
                    .into_iter()
                    .map(|area| to_page.transform_quad(area))
                    .collect();
                let bounds = areas
                    .iter()
                    .fold(Rect::INVALID, |bounds, area| bounds.enclose(area.bounds()));
                let link = Link {
                    areas,
                    target: self.target(file, &dict)?,
                    description: read::text(file, &dict, "Contents")
                        .filter(|text| !text.is_empty()),
                };
                Some((bounds, link))
            })
            .collect();
        links.sort_by(|(a, _), (b, _)| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)));
        links.into_iter().map(|(_, link)| link).collect()
    }

    /// Returns the outline of the document.
    pub(super) fn outline(&self, file: &File) -> Vec<OutlineItem> {
        let root = file.get(&file.root(), "Outlines");
        let mut seen = HashSet::new();
        root.as_dict()
            .map(|root| self.outline_items(file, root, &mut seen, 0))
            .unwrap_or_default()
    }

    fn outline_items(
        &self,
        file: &File,
        parent: &Dict,
        seen: &mut HashSet<u32>,
        level: usize,
    ) -> Vec<OutlineItem> {
        let mut items = Vec::new();
        if level == MAX_LEVELS {
            return items;
        }
        let mut next = parent.get("First").and_then(Object::as_reference);
        while let Some(id) = next {
            if seen.len() == MAX_ITEMS || !seen.insert(id.number) {
                file.diagnostics().warn("the outline goes in circles");
                break;
            }
            let object = file.object(id);
            let Some(dict) = object.as_dict() else {
                break;
            };
            let flags = file.get(dict, "F").as_int().unwrap_or(0);
            let color = read::number_array(file, dict, "C");
            items.push(OutlineItem {
                title: read::text(file, dict, "Title").unwrap_or_default(),
                target: self.target(file, dict),
                open: file
                    .get(dict, "Count")
                    .as_int()
                    .is_some_and(|count| count > 0),
                bold: flags & 2 != 0,
                italic: flags & 1 != 0,
                color: color
                    .and_then(|color| color.first_chunk::<3>().copied())
                    // Black is what every item has without a color.
                    .filter(|color| *color != [0.0; 3]),
                children: self.outline_items(file, dict, seen, level + 1),
            });
            next = dict.get("Next").and_then(Object::as_reference);
        }
        items
    }
}

/// Finds a named destination in the catalog.
fn find_named(file: &File, name: &[u8]) -> Option<Object> {
    let root = file.root();
    // PDF 1.1 keeps names in a dictionary, later versions strings in a tree. Writers mix both up.
    let old = file.get(&root, "Dests");
    if let Some(found) = old.as_dict().and_then(|names| names.get_bytes(name)) {
        return Some(found.clone());
    }
    let names = file.get(&root, "Names");
    find_in_name_tree(file, names.as_dict()?.get("Dests")?, name)
}

/// Finds a named destination given as text.
pub(super) fn find_named_text(file: &File, name: &str) -> Option<Object> {
    let encodings = [
        Some(name.as_bytes().to_vec()),
        encode_pdf_doc(name),
        Some(PdfString::from_text(name).as_bytes().to_vec()),
    ];
    let mut encodings = encodings.into_iter().flatten();
    encodings.find_map(|name| find_named(file, &name))
}

/// Reads the view of an explicit destination, whose coordinates `to_page` maps to page space.
fn read_view(file: &File, view: &[Object], to_page: Matrix) -> DestinationView {
    let view: Vec<Object> = view.iter().take(5).map(|item| file.resolve(item)).collect();
    let number = |at: usize| view.get(at).and_then(real);
    // On a page turned by a quarter, across becomes down.
    let is_turned = to_page.a == 0.0;
    let at_left = |left: f32| {
        let at = to_page.transform_point(Point::new(left, 0.0));
        if is_turned { at.y } else { at.x }
    };
    let at_top = |top: f32| {
        let at = to_page.transform_point(Point::new(0.0, top));
        if is_turned { at.x } else { at.y }
    };
    type FitView = fn(Option<f32>) -> DestinationView;
    let (fit_down, fit_across): (FitView, FitView) = if is_turned {
        (DestinationView::FitHeight, DestinationView::FitWidth)
    } else {
        (DestinationView::FitWidth, DestinationView::FitHeight)
    };
    match view.first().and_then(Object::as_name).map(Name::as_bytes) {
        Some(b"XYZ") => {
            let (left, top) = (number(1).map(at_left), number(2).map(at_top));
            let (x, y) = if is_turned { (top, left) } else { (left, top) };
            DestinationView::Position {
                x,
                y,
                zoom: number(3).filter(|zoom| *zoom > 0.0),
            }
        }
        Some(b"FitH" | b"FitBH") => fit_down(number(1).map(at_top)),
        Some(b"FitV" | b"FitBV") => fit_across(number(1).map(at_left)),
        Some(b"FitR") => match (number(1), number(2), number(3), number(4)) {
            (Some(x0), Some(y0), Some(x1), Some(y1)) => {
                DestinationView::FitArea(to_page.transform_rect(Rect::new(x0, y0, x1, y1)))
            }
            _ => DestinationView::Fit,
        },
        _ => DestinationView::Fit,
    }
}

/// Reads a destination in another file. Only the page is known, because positions depend on
/// the size of that page.
fn remote_destination(file: &File, dict: &Dict) -> Option<LinkTarget> {
    match file.get(dict, "D") {
        Object::Name(name) => Some(LinkTarget::Named(name.to_text().into_owned())),
        Object::String(name) => Some(LinkTarget::Named(name.to_text())),
        Object::Array(explicit) => {
            let page = file.resolve(explicit.first()?).as_int()?;
            Some(LinkTarget::Internal(Destination::page_top(
                usize::try_from(page).ok()?,
            )))
        }
        _ => None,
    }
}

/// Reads the source text of a script, which is a string or a stream.
fn script(file: &File, dict: &Dict) -> Option<String> {
    match file.get(dict, "JS") {
        Object::String(text) => Some(text.to_text()),
        Object::Stream(stream) => Some(PdfString::new(file.stream_bytes(&stream).data).to_text()),
        _ => None,
    }
}

/// Reads the array `State` of a `SetOCGState` action.
fn layer_changes(state: &Object) -> Vec<(ObjRef, LayerSwitch)> {
    let mut switch = LayerSwitch::On;
    let mut changes = Vec::new();
    for item in state.as_array().unwrap_or_default() {
        match item {
            Object::Name(name) => match name.as_bytes() {
                b"ON" => switch = LayerSwitch::On,
                b"OFF" => switch = LayerSwitch::Off,
                b"Toggle" => switch = LayerSwitch::Toggle,
                _ => {}
            },
            Object::Reference(id) => changes.push((*id, switch)),
            _ => {}
        }
    }
    changes
}

/// Returns the areas of a link in the default user space of its page.
fn link_areas(file: &File, link: &Dict) -> Option<Vec<Quad>> {
    let rect = read::rect(file, link, "Rect")?;
    let numbers = read::number_array(file, link, "QuadPoints").unwrap_or_default();
    let areas: Vec<Quad> = numbers.as_chunks::<8>().0.iter().map(read_quad).collect();
    let outside = rect.inset(-LINK_TOLERANCE, -LINK_TOLERANCE);
    // Areas that reach out of the rectangle are to be ignored.
    if areas.is_empty()
        || !areas
            .iter()
            .all(|area| outside.contains_rect(area.bounds()))
    {
        return Some(vec![Quad {
            ul: Point::new(rect.x0, rect.y1),
            ur: Point::new(rect.x1, rect.y1),
            ll: Point::new(rect.x0, rect.y0),
            lr: Point::new(rect.x1, rect.y0),
        }]);
    }
    Some(areas)
}

/// Reads four corners. The standard goes around the area, but most programs go row by row.
pub(super) fn read_quad(numbers: &[f32; 8]) -> Quad {
    let [x1, y1, x2, y2, x3, y3, x4, y4] = *numbers;
    let along_same_way = (x2 - x1) * (x4 - x3) + (y2 - y1) * (y4 - y3) >= 0.0;
    let (first, second) = (Point::new(x1, y1), Point::new(x2, y2));
    let (third, fourth) = (Point::new(x3, y3), Point::new(x4, y4));
    if along_same_way {
        Quad {
            ul: first,
            ur: second,
            ll: third,
            lr: fourth,
        }
    } else {
        Quad {
            ul: fourth,
            ur: third,
            ll: first,
            lr: second,
        }
    }
}

/// Reads a URI, which should be ASCII but often is not.
fn uri_text(file: &File, dict: &Dict, key: &str) -> Option<String> {
    let value = file.get(dict, key);
    let text = value.as_string()?;
    Some(match std::str::from_utf8(text.as_bytes()) {
        Ok(uri) => uri.trim().to_owned(),
        Err(_) => text.to_text().trim().to_owned(),
    })
}

/// Splits a URI into scheme, authority, path, query, and fragment (RFC 3986, appendix B).
fn split_uri(uri: &str) -> (Option<&str>, Option<&str>, &str, Option<&str>, Option<&str>) {
    let (uri, fragment) = match uri.split_once('#') {
        Some((uri, fragment)) => (uri, Some(fragment)),
        None => (uri, None),
    };
    let (uri, query) = match uri.split_once('?') {
        Some((uri, query)) => (uri, Some(query)),
        None => (uri, None),
    };
    let scheme = uri.split_once(':').filter(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    });
    let (scheme, rest) = match scheme {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, uri),
    };
    match rest.strip_prefix("//") {
        Some(rest) => {
            let end = rest.find('/').unwrap_or(rest.len());
            let (authority, path) = rest.split_at(end);
            (scheme, Some(authority), path, query, fragment)
        }
        None => (scheme, None, rest, query, fragment),
    }
}

/// Resolves a reference against a base URI (RFC 3986, 5.2).
fn resolve_uri(base: &str, reference: &str) -> String {
    let (scheme, authority, path, query, fragment) = split_uri(reference);
    let (base_scheme, base_authority, base_path, base_query, _) = split_uri(base);
    let Some(base_scheme) = base_scheme.filter(|_| scheme.is_none()) else {
        return reference.to_owned();
    };
    let (authority, path, query) = if authority.is_some() {
        (authority, remove_dots(path), query)
    } else if path.is_empty() {
        (base_authority, base_path.to_owned(), query.or(base_query))
    } else if path.starts_with('/') {
        (base_authority, remove_dots(path), query)
    } else {
        let folder = match base_path.rfind('/') {
            Some(end) => &base_path[..=end],
            None if base_authority.is_some() => "/",
            None => "",
        };
        (
            base_authority,
            remove_dots(&format!("{folder}{path}")),
            query,
        )
    };
    let mut resolved = format!("{base_scheme}:");
    for (mark, part) in [
        ("//", authority),
        ("", Some(path.as_str())),
        ("?", query),
        ("#", fragment),
    ] {
        if let Some(part) = part {
            resolved.push_str(mark);
            resolved.push_str(part);
        }
    }
    resolved
}

fn remove_dots(path: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut segments = path.split('/').peekable();
    while let Some(segment) = segments.next() {
        let is_last = segments.peek().is_none();
        match segment {
            "." | ".." => {
                if segment == ".." && kept.len() > 1 {
                    kept.pop();
                }
                if is_last {
                    // `a/.` is the folder `a/`.
                    kept.push("");
                }
            }
            _ => kept.push(segment),
        }
    }
    kept.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::testing::{file_with, id, page_file};

    #[test]
    fn uris_resolve_against_the_base() {
        // Examples of RFC 3986, 5.4.
        let base = "http://a/b/c/d;p?q";
        for (reference, wanted) in [
            ("g:h", "g:h"),
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y#s", "http://a/b/c/g?y#s"),
            ("#s", "http://a/b/c/d;p?q#s"),
            ("", "http://a/b/c/d;p?q"),
            (".", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../../g", "http://a/g"),
            ("../../../g", "http://a/g"),
        ] {
            assert_eq!(resolve_uri(base, reference), wanted, "{reference:?}");
        }
    }

    #[test]
    fn destinations_are_in_page_space() {
        // Page 3 is 100 by 200, and page 4 the same but turned.
        let file = file_with(
            "/Names << /Dests << /Names [(a) [3 0 R /XYZ 10 150 0] (b) << /D [4 0 R /FitH 20] >>] >> >>",
            &[],
        );
        let navigator = Navigator::new(&file);
        let find = |name: &str| navigator.destination(&file, &find_named_text(&file, name)?);
        assert_eq!(
            find("a"),
            Some(Destination {
                page: 0,
                view: DestinationView::Position {
                    x: Some(10.0),
                    y: Some(50.0),
                    zoom: None
                }
            })
        );
        assert_eq!(
            find("b"),
            Some(Destination {
                page: 1,
                view: DestinationView::FitHeight(Some(20.0))
            })
        );
        assert_eq!(find("c"), None);
    }

    #[test]
    fn links_have_areas_and_targets() {
        let file = page_file(
            "",
            "/Annots [<< /Subtype /Link /Rect [10 10 30 20] /A << /S /URI /URI (http://x.org/) >> >> \
             << /Subtype /Link /Rect [0 100 50 120] /Dest [4 0 R /Fit] \
             /QuadPoints [0 120 50 120 0 100 50 100] >> \
             << /Subtype /Link /F 2 /Rect [0 0 1 1] /Dest [3 0 R /Fit] >>]",
            &[],
        );
        let links = Navigator::new(&file).links(&file, &file.page(0).expect("a page"));
        assert_eq!(links.len(), 2);
        // The upper link comes first.
        assert_eq!(
            links[0].target,
            LinkTarget::Internal(Destination {
                page: 1,
                view: DestinationView::Fit
            })
        );
        assert_eq!(links[0].areas[0].ul, Point::new(0.0, 80.0));
        assert_eq!(links[1].target, LinkTarget::Uri("http://x.org/".into()));
        assert_eq!(
            links[1].areas[0].bounds(),
            Rect::new(10.0, 180.0, 30.0, 190.0)
        );
    }

    #[test]
    fn action_chains_end_even_in_circles() {
        let file = file_with(
            "",
            &[
                (10, "<< /S /Named /N /NextPage /Next 11 0 R >>"),
                (
                    11,
                    "<< /S /SetOCGState /State [/OFF 12 0 R /Toggle 13 0 R] /Next [10 0 R 14 0 R] >>",
                ),
                (14, "<< /S /JavaScript /JS (app.beep\\(\\)) >>"),
            ],
        );
        let actions = Navigator::new(&file).actions(&file, &Object::Reference(id(10)));
        assert_eq!(
            actions,
            [
                Action::Open(LinkTarget::Command("NextPage".into())),
                Action::SetLayers {
                    changes: vec![(id(12), LayerSwitch::Off), (id(13), LayerSwitch::Toggle)],
                    groups: RadioGroups::Keep
                },
                Action::Open(LinkTarget::Script("app.beep()".into())),
            ]
        );
    }

    #[test]
    fn outlines_nest_and_do_not_loop() {
        let file = file_with(
            "/Outlines 10 0 R",
            &[
                (10, "<< /First 11 0 R >>"),
                (
                    11,
                    "<< /Title (One) /Count 1 /F 2 /First 12 0 R /Next 13 0 R /Dest [3 0 R /Fit] >>",
                ),
                (12, "<< /Title (Below) /Next 12 0 R >>"),
                (13, "<< /Title (Two) /C [1 0 0] >>"),
            ],
        );
        let outline = Navigator::new(&file).outline(&file);
        assert_eq!(outline.len(), 2);
        assert!(outline[0].open && outline[0].bold && !outline[0].italic);
        assert_eq!(outline[0].children[0].title, "Below");
        assert_eq!(outline[1].color, Some([1.0, 0.0, 0.0]));
        assert_eq!(outline[1].target, None);
    }

    #[test]
    fn corners_of_areas_come_in_two_orders() {
        let rows = read_quad(&[0.0, 9.0, 5.0, 9.0, 0.0, 1.0, 5.0, 1.0]);
        let around = read_quad(&[0.0, 1.0, 5.0, 1.0, 5.0, 9.0, 0.0, 9.0]);
        assert_eq!(rows, around);
    }
}
