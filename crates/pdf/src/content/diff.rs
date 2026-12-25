//! Finding out what to draw again after an edit.

use std::collections::HashSet;
use std::mem;
use std::sync::Arc;

use rupdf_core::Rect;
use rupdf_display::{
    Event, GlyphDrawing, MaskKind, PageError, PageOptions, PagedDocument, Paint, Text, TextFont,
};

use super::document::PdfDocument;
use super::error::page_error;
use crate::syntax::{Dict, File, Object, Page};

/// Separate areas reported. More are joined.
const MAX_AREAS: usize = 32;

/// Objects followed from a page.
const MAX_OBJECTS: usize = 200_000;

/// Levels of nested objects, and of glyphs drawn by glyphs.
const MAX_DEPTH: usize = 64;

/// Which parts of a page changed.
#[derive(Debug, Clone, PartialEq)]
pub enum PageChange {
    /// The page looks the same.
    None,
    /// Only these areas changed. They are in page space and do not overlap; draw one more pixel
    /// on each side.
    Areas(Vec<Rect>),
    /// The whole page has to be drawn again. Its size may have changed too.
    Everything,
}

pub(super) fn page_change(
    old: &PdfDocument,
    new: &PdfDocument,
    index: usize,
    options: &PageOptions,
) -> Result<PageChange, PageError> {
    let old_page = old.file().page(index).map_err(page_error)?;
    let new_page = new.file().page(index).map_err(page_error)?;
    if old.layers().same_state(new.layers())
        && is_untouched(old.file(), new.file(), &old_page, &new_page)
    {
        return Ok(PageChange::None);
    }
    if old_page.geometry(old.file()) != new_page.geometry(new.file()) {
        return Ok(PageChange::Everything);
    }
    let before = old.display_list(index, options)?;
    let after = new.display_list(index, options)?;
    let before: Vec<&Event> = before.events().filter(|event| !is_marker(event)).collect();
    let after: Vec<&Event> = after.events().filter(|event| !is_marker(event)).collect();
    let bounds = new_page.geometry(new.file()).bounds();
    let areas =
        compare_pairs(&before, &after, bounds).or_else(|| compare_middle(&before, &after, bounds));
    Ok(match areas.map(join) {
        None => PageChange::Everything,
        Some(areas) if areas.is_empty() => PageChange::None,
        Some(areas) => PageChange::Areas(areas),
    })
}

/// Returns whether nothing that a page is made of was changed. `false` only means "maybe".
fn is_untouched(old: &File, new: &File, old_page: &Page, new_page: &Page) -> bool {
    if !Arc::ptr_eq(old.source(), new.source()) {
        return false;
    }
    let changed: HashSet<u32> = old.changed_between(new).into_iter().collect();
    if changed.is_empty() {
        return true;
    }
    let root = new.trailer().get("Root").and_then(Object::as_reference);
    if root.is_none_or(|root| changed.contains(&root.number)) {
        return false;
    }
    let without_parent = |page: &Page| {
        let mut dict = page.to_standalone_dict();
        dict.remove("Parent");
        dict
    };
    let page = without_parent(new_page);
    if page != without_parent(old_page) {
        return false;
    }
    let mut search = Search {
        file: new,
        changed: &changed,
        seen: HashSet::new(),
    };
    let catalog = new.root();
    let settings = ["OCProperties", "OutputIntents"];
    search.dict_is_unchanged(&page, 0)
        && settings
            .iter()
            .filter_map(|key| catalog.get(key))
            .all(|setting| search.is_unchanged(setting, 0))
}

/// Follows references from a page and looks for changed objects.
struct Search<'a> {
    file: &'a File,
    changed: &'a HashSet<u32>,
    seen: HashSet<u32>,
}

impl Search<'_> {
    fn is_unchanged(&mut self, object: &Object, depth: usize) -> bool {
        if depth > MAX_DEPTH || self.seen.len() > MAX_OBJECTS {
            return false;
        }
        match object {
            Object::Reference(id) => {
                if self.changed.contains(&id.number) {
                    return false;
                }
                if !self.seen.insert(id.number) {
                    return true;
                }
                let object = self.file.object(*id);
                // Links lead to other pages, whose looks do not matter here.
                let is_page = object
                    .as_dict()
                    .is_some_and(|dict| dict.is_type("Page") || dict.is_type("Pages"));
                is_page || self.is_unchanged(&object, depth + 1)
            }
            Object::Array(items) => items.iter().all(|item| self.is_unchanged(item, depth + 1)),
            Object::Dict(dict) => self.dict_is_unchanged(dict, depth + 1),
            Object::Stream(stream) => self.dict_is_unchanged(&stream.dict, depth + 1),
            _ => true,
        }
    }

    fn dict_is_unchanged(&mut self, dict: &Dict, depth: usize) -> bool {
        dict.iter()
            .filter(|(key, _)| !matches!(key.as_bytes(), b"Parent" | b"P" | b"Popup" | b"IRT"))
            .all(|(_, value)| self.is_unchanged(value, depth))
    }
}

/// Returns whether an event draws nothing by itself or through others.
const fn is_marker(event: &Event) -> bool {
    matches!(
        event,
        Event::BeginLayer(_)
            | Event::EndLayer
            | Event::BeginStructure { .. }
            | Event::EndStructure
            | Event::BeginMetatext { .. }
            | Event::EndMetatext
            | Event::IgnoreText { .. }
    )
}

/// Which areas an event at some place in a list can touch.
struct Extent {
    scopes: Vec<Scope>,
    bounds: Rect,
}

#[derive(Clone, Copy)]
struct Scope {
    /// Area outside of which nothing shows.
    clip: Rect,
    /// Set inside masks and pattern cells, where any change can show anywhere in this area.
    whole: Option<Rect>,
}

impl Extent {
    const fn new(bounds: Rect) -> Self {
        Self {
            scopes: Vec::new(),
            bounds,
        }
    }

    fn scope(&self) -> Scope {
        self.scopes.last().copied().unwrap_or(Scope {
            clip: self.bounds,
            whole: None,
        })
    }

    /// Returns the area that changes when `event` does.
    fn of(&self, event: &Event) -> Rect {
        let scope = self.scope();
        let area = scope.whole.unwrap_or_else(|| event.bounds());
        let area = if area.is_valid() && area.is_empty() {
            // A zero-width hairline still covers whole pixels.
            area.inset(-0.5, -0.5)
        } else {
            area
        };
        area.intersect(scope.clip)
    }

    /// Moves past an event. Returns `None` if it ends something that is not open.
    fn pass(&mut self, event: &Event) -> Option<()> {
        let outer = self.scope();
        // Thin clips still let whole pixels through.
        let clip = event.bounds().inset(-1.0, -1.0).intersect(outer.clip);
        match event {
            Event::ClipPath { .. }
            | Event::ClipStrokePath { .. }
            | Event::ClipText { .. }
            | Event::ClipStrokeText { .. }
            | Event::ClipStencil { .. }
            | Event::BeginGroup(_) => self.scopes.push(Scope { clip, ..outer }),
            Event::BeginMask(_) | Event::BeginTile(_) => self.scopes.push(Scope {
                clip,
                whole: Some(outer.whole.unwrap_or(clip)),
            }),
            Event::EndMask => {
                // The mask is a clip now, inside the same scope as before it.
                let clip = self.scopes.pop()?.clip;
                let outer = self.scope();
                self.scopes.push(Scope { clip, ..outer });
            }
            Event::PopClip | Event::EndGroup | Event::EndTile => {
                self.scopes.pop()?;
            }
            _ => {}
        }
        Some(())
    }
}

/// Compares two lists event by event. Returns `None` if they are not built alike.
fn compare_pairs(before: &[&Event], after: &[&Event], bounds: Rect) -> Option<Vec<Rect>> {
    if before.len() != after.len() {
        return None;
    }
    let mut extent = Extent::new(bounds);
    let mut later = Extent::new(bounds);
    let mut areas = Vec::new();
    for (old, new) in before.iter().zip(after) {
        if mem::discriminant(*old) != mem::discriminant(*new) {
            return None;
        }
        if !is_same(old, new, 0) {
            if matches!(new, Event::SetHints(_) | Event::SetDefaultColorSpaces(_)) {
                return None;
            }
            areas.extend([extent.of(old), later.of(new)]);
        }
        extent.pass(old)?;
        later.pass(new)?;
    }
    Some(areas)
}

/// Compares two lists that differ in one stretch. Returns `None` if that is not self-contained.
fn compare_middle(before: &[&Event], after: &[&Event], bounds: Rect) -> Option<Vec<Rect>> {
    let same = |(old, new): &(&&Event, &&Event)| is_same(old, new, 0);
    let start = before.iter().zip(after).take_while(same).count();
    let (common, before) = before.split_at_checked(start)?;
    let after = after.get(start..)?;
    let end = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take_while(same)
        .count();
    let mut extent = Extent::new(bounds);
    for event in common {
        extent.pass(event)?;
    }
    let mut areas = Vec::new();
    for events in [before, after] {
        let mut extent = Extent {
            scopes: extent.scopes.clone(),
            bounds,
        };
        let outside = extent.scopes.len();
        for event in events.get(..events.len().checked_sub(end)?)? {
            if matches!(event, Event::SetHints(_) | Event::SetDefaultColorSpaces(_)) {
                return None;
            }
            areas.push(extent.of(event));
            extent.pass(event)?;
            if extent.scopes.len() < outside {
                return None;
            }
        }
        if extent.scopes.len() != outside {
            return None;
        }
    }
    Some(areas)
}

fn same_text(a: &Text, b: &Text, depth: usize) -> bool {
    a.spans.len() == b.spans.len()
        && a.spans.iter().zip(&b.spans).all(|(a, b)| {
            a.matrix == b.matrix
                && a.glyphs.len() == b.glyphs.len()
                && a.glyphs
                    .iter()
                    .zip(&b.glyphs)
                    .all(|(a, b)| a.id == b.id && a.origin == b.origin)
                && match (&a.font, &b.font) {
                    (TextFont::Font(a), TextFont::Font(b)) => a.id() == b.id(),
                    (TextFont::Program(one), TextFont::Program(other)) => {
                        a.glyphs.iter().filter_map(|glyph| glyph.id).all(|glyph| {
                            same_drawing(
                                one.glyph(glyph).as_ref(),
                                other.glyph(glyph).as_ref(),
                                depth,
                            )
                        })
                    }
                    _ => false,
                }
        })
}

fn same_drawing(a: Option<&GlyphDrawing>, b: Option<&GlyphDrawing>, depth: usize) -> bool {
    let (a, b) = match (a, b) {
        (None, None) => return true,
        (Some(GlyphDrawing::Shape(a)), Some(GlyphDrawing::Shape(b)))
        | (Some(GlyphDrawing::Colored(a)), Some(GlyphDrawing::Colored(b))) => (a, b),
        _ => return false,
    };
    Arc::ptr_eq(a, b)
        || (depth < MAX_DEPTH
            && a.len() == b.len()
            && a.events()
                .zip(b.events())
                .all(|(a, b)| is_same(a, b, depth + 1)))
}

fn same_paint(a: &Paint, b: &Paint) -> bool {
    a.space == b.space && a.components == b.components && a.alpha == b.alpha && a.params == b.params
}

/// Returns whether two events draw the same. When in doubt, they do not.
fn is_same(a: &Event, b: &Event, depth: usize) -> bool {
    use Event as E;
    match (a, b) {
        (
            E::FillPath {
                path,
                rule,
                transform,
                paint,
            },
            E::FillPath {
                path: other_path,
                rule: other_rule,
                transform: other_transform,
                paint: other_paint,
            },
        ) => {
            transform == other_transform
                && rule == other_rule
                && same_paint(paint, other_paint)
                && path == other_path
        }
        (
            E::StrokePath {
                path,
                style,
                transform,
                paint,
            },
            E::StrokePath {
                path: other_path,
                style: other_style,
                transform: other_transform,
                paint: other_paint,
            },
        ) => {
            transform == other_transform
                && style == other_style
                && same_paint(paint, other_paint)
                && path == other_path
        }
        (
            E::ClipPath {
                path,
                rule,
                transform,
            },
            E::ClipPath {
                path: other_path,
                rule: other_rule,
                transform: other_transform,
            },
        ) => transform == other_transform && rule == other_rule && path == other_path,
        (
            E::ClipStrokePath {
                path,
                style,
                transform,
            },
            E::ClipStrokePath {
                path: other_path,
                style: other_style,
                transform: other_transform,
            },
        ) => transform == other_transform && style == other_style && path == other_path,
        (
            E::FillText {
                text,
                transform,
                paint,
            },
            E::FillText {
                text: other_text,
                transform: other_transform,
                paint: other_paint,
            },
        ) => {
            transform == other_transform
                && same_paint(paint, other_paint)
                && same_text(text, other_text, depth)
        }
        (
            E::StrokeText {
                text,
                style,
                transform,
                paint,
            },
            E::StrokeText {
                text: other_text,
                style: other_style,
                transform: other_transform,
                paint: other_paint,
            },
        ) => {
            transform == other_transform
                && style == other_style
                && same_paint(paint, other_paint)
                && same_text(text, other_text, depth)
        }
        (
            E::ClipText { text, transform },
            E::ClipText {
                text: other_text,
                transform: other_transform,
            },
        ) => transform == other_transform && same_text(text, other_text, depth),
        (
            E::ClipStrokeText {
                text,
                style,
                transform,
            },
            E::ClipStrokeText {
                text: other_text,
                style: other_style,
                transform: other_transform,
            },
        ) => {
            transform == other_transform
                && style == other_style
                && same_text(text, other_text, depth)
        }
        (
            E::FillShading {
                shading,
                transform,
                alpha,
                params,
            },
            E::FillShading {
                shading: other_shading,
                transform: other_transform,
                alpha: other_alpha,
                params: other_params,
            },
        ) => {
            Arc::ptr_eq(shading, other_shading)
                && transform == other_transform
                && alpha == other_alpha
                && params == other_params
        }
        (
            E::FillImage {
                image,
                transform,
                alpha,
                params,
            },
            E::FillImage {
                image: other_image,
                transform: other_transform,
                alpha: other_alpha,
                params: other_params,
            },
        ) => {
            image.id() == other_image.id()
                && transform == other_transform
                && alpha == other_alpha
                && params == other_params
        }
        (
            E::FillStencil {
                image,
                transform,
                paint,
            },
            E::FillStencil {
                image: other_image,
                transform: other_transform,
                paint: other_paint,
            },
        ) => {
            image.id() == other_image.id()
                && transform == other_transform
                && same_paint(paint, other_paint)
        }
        (
            E::ClipStencil { image, transform },
            E::ClipStencil {
                image: other_image,
                transform: other_transform,
            },
        ) => image.id() == other_image.id() && transform == other_transform,
        (E::BeginMask(a), E::BeginMask(b)) => {
            let same_kind = match (&a.kind, &b.kind) {
                (MaskKind::Alpha, MaskKind::Alpha)
                | (MaskKind::Luminosity(None), MaskKind::Luminosity(None)) => true,
                (MaskKind::Luminosity(Some(a)), MaskKind::Luminosity(Some(b))) => {
                    a.space == b.space && a.components == b.components
                }
                _ => false,
            };
            let same_transfer = match (&a.transfer, &b.transfer) {
                (None, None) => true,
                (Some(a), Some(b)) => std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b)),
                _ => false,
            };
            same_kind && same_transfer && a.area == b.area && a.transform == b.transform
        }
        (E::BeginGroup(a), E::BeginGroup(b)) => {
            a.area == b.area
                && a.transform == b.transform
                && a.space == b.space
                && (a.isolated, a.knockout) == (b.isolated, b.knockout)
                && a.blend_mode == b.blend_mode
                && a.alpha == b.alpha
        }
        (E::BeginTile(a), E::BeginTile(b)) => {
            (a.area, a.cell) == (b.area, b.cell)
                && (a.x_step, a.y_step) == (b.x_step, b.y_step)
                && a.transform == b.transform
        }
        (E::SetHints(a), E::SetHints(b)) => a == b,
        (E::SetDefaultColorSpaces(a), E::SetDefaultColorSpaces(b)) => a == b,
        (E::PopClip, E::PopClip)
        | (E::EndMask, E::EndMask)
        | (E::EndGroup, E::EndGroup)
        | (E::EndTile, E::EndTile) => true,
        _ => false,
    }
}

/// Joins areas that overlap, and drops empty ones.
fn join(areas: Vec<Rect>) -> Vec<Rect> {
    let mut joined: Vec<Rect> = Vec::new();
    for mut area in areas {
        if area.is_empty() {
            continue;
        }
        // Growing can make an area touch others, so look again after each step.
        while let Some(at) = joined
            .iter()
            .position(|other| !other.intersect(area).is_empty())
        {
            area = area.enclose(joined.swap_remove(at));
        }
        joined.push(area);
        if joined.len() > MAX_AREAS {
            let whole = joined
                .iter()
                .fold(Rect::INVALID, |whole, area| whole.enclose(*area));
            joined = vec![whole];
        }
    }
    joined
}
