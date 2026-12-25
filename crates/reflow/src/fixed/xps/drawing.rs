//! Turns the visuals of a page into drawing events.

use std::collections::HashMap;
use std::sync::Arc;

use rupdf_core::xml::{Document, Node};
use rupdf_core::{CancelToken, Cancelled, Matrix, Path, Point, Quad, Rect};
use rupdf_display::{
    BlendMode, DisplayList, DisplayListBuilder, Event, Group, LineCap, LineJoin, Mask, MaskKind,
    StrokeStyle,
};

use super::assets::Assets;
use super::brush::Brush;
use super::markup::{Dictionary, Place, elements, property_element};
use super::shapes::{Shape, matrix, number, shape};
use crate::fixed::geometry::numbers;
use crate::fixed::uri;

/// Points in one unit of XPS, which is 1/96 inch.
const UNIT: f32 = 0.75;
/// Most elements drawn on a page, counting each use of a shared one.
const MAX_ELEMENTS: usize = 1_000_000;
/// Most levels of nesting, so that drawing fits a small stack.
const MAX_DEPTH: usize = 64;
/// Longest side of a page in points; larger ones are mistakes.
const MAX_PAGE_SIDE: f32 = 1e6;

/// What drawing a page gives.
pub(super) struct Drawn {
    pub(super) list: DisplayList,
    /// Areas that lead to a URI, which may be relative to the page.
    pub(super) links: Vec<(Quad, String)>,
    /// Places that links can lead to.
    pub(super) names: HashMap<String, Point>,
}

/// Returns the size of a page in points.
pub(super) fn page_size(document: &Document) -> Option<(f32, f32)> {
    let root = document.root()?;
    let side = |name| {
        number(root, name)
            .map(|side| side * UNIT)
            .filter(|side| *side > 0.0 && *side < MAX_PAGE_SIDE)
    };
    Some((side("Width")?, side("Height")?))
}

/// Draws a page.
pub(super) fn draw(
    assets: &Assets,
    part: &str,
    document: Arc<Document>,
    (width, height): (f32, f32),
    max_depth: usize,
    cancel: &CancelToken,
) -> Result<Drawn, Cancelled> {
    let area = Rect::new(0.0, 0.0, width, height);
    let mut painter = Painter {
        assets,
        out: DisplayList::builder(area),
        cancel,
        links: Vec::new(),
        names: HashMap::new(),
        painted: Rect::INVALID,
        is_in_brush: false,
        depth: max_depth.min(MAX_DEPTH),
        budget: MAX_ELEMENTS,
    };
    let place = Place {
        document: Arc::clone(&document),
        part: Arc::from(part),
        scope: None,
    };
    if let Some(root) = document.root() {
        let place = painter.with_resources(root, &place);
        let state = State {
            transform: Matrix::scale(UNIT, UNIT),
            clip: area,
        };
        if let Some(name) = root.attr("Name") {
            painter.names.insert(name.to_owned(), Point::default());
        }
        for child in elements(root) {
            painter.visual(child, &place, state)?;
        }
    }
    Ok(Drawn {
        list: painter.out.finish(),
        links: painter.links,
        names: painter.names,
    })
}

/// Where and within which area to draw.
#[derive(Debug, Clone, Copy)]
pub(super) struct State {
    /// Maps units of the element to page space.
    pub(super) transform: Matrix,
    /// Bounds of the current clip in page space.
    pub(super) clip: Rect,
}

/// Properties that all visuals share, after they were applied.
pub(super) struct Effects {
    pub(super) state: State,
    /// Opacity that is left for the caller to apply.
    pub(super) alpha: f32,
    /// Events that end the effects, last one first.
    closers: Vec<Event>,
}

/// Whether a visual can apply its opacity to its only paint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Opacity {
    OfPaint,
    OfGroup,
}

pub(super) struct Painter<'a> {
    pub(super) assets: &'a Assets,
    pub(super) out: DisplayListBuilder,
    cancel: &'a CancelToken,
    links: Vec<(Quad, String)>,
    names: HashMap<String, Point>,
    /// What the visuals since the last reset cover.
    painted: Rect,
    is_in_brush: bool,
    /// Levels of nesting that are left.
    depth: usize,
    /// Elements that may still be drawn.
    budget: usize,
}

impl Painter<'_> {
    pub(super) fn warn(&self, place: &Place, message: &str) {
        self.assets
            .diagnostics
            .warn(format!("{}: {message}", place.part));
    }

    /// Draws a visual and collects its link.
    pub(super) fn visual(
        &mut self,
        node: Node<'_>,
        place: &Place,
        state: State,
    ) -> Result<(), Cancelled> {
        self.cancel.check()?;
        if self.budget == 0 {
            return Ok(());
        }
        self.budget -= 1;
        if self.budget == 0 {
            self.warn(place, "too many elements; the rest is left out");
            return Ok(());
        }
        if self.depth == 0 {
            self.warn(place, "too deeply nested elements are left out");
            return Ok(());
        }
        self.depth -= 1;
        let outside = std::mem::replace(&mut self.painted, Rect::INVALID);
        let result = match node.local_name() {
            "Canvas" => self.canvas(node, place, state),
            "Path" => self.path(node, place, state),
            "Glyphs" => self.glyphs(node, place, state),
            // Properties are read by their owners.
            name if name.contains('.') => Ok(()),
            name => {
                self.warn(place, &format!("unknown element {name}"));
                Ok(())
            }
        };
        self.depth += 1;
        if !self.is_in_brush {
            self.remember_name(node, place, state);
            if let Some(target) = node.attr("FixedPage.NavigateUri")
                && self.painted.is_valid()
            {
                let area = Quad::from_rect(self.painted);
                self.links.push((area, target.trim().to_owned()));
            }
        }
        self.painted = self.painted.enclose(outside);
        result
    }

    /// Draws something that belongs to a brush, whose links and names mean nothing.
    pub(super) fn in_brush(
        &mut self,
        draw: impl FnOnce(&mut Self) -> Result<(), Cancelled>,
    ) -> Result<(), Cancelled> {
        let painted = self.painted;
        let was_in_brush = std::mem::replace(&mut self.is_in_brush, true);
        let result = draw(self);
        self.is_in_brush = was_in_brush;
        self.painted = painted;
        result
    }

    /// Notes where a visual that was just drawn is, if it has a name.
    fn remember_name(&mut self, node: Node<'_>, place: &Place, state: State) {
        let Some(name) = node.attr("Name") else {
            return;
        };
        let corner = if self.painted.is_valid() {
            Point::new(self.painted.x0, self.painted.y0)
        } else {
            // Nothing was drawn, as in a canvas that only marks a place.
            let own = place.property(node, "RenderTransform").and_then(matrix);
            let transform = own.map_or(state.transform, |own| own.concat(state.transform));
            Point::new(transform.e, transform.f)
        };
        self.names.entry(name.to_owned()).or_insert(corner);
    }

    /// Returns the place inside an element, where its own shared resources can be used.
    fn with_resources(&self, node: Node<'_>, place: &Place) -> Place {
        let dictionary = property_element(node, "Resources")
            .and_then(|holder| elements(holder).into_iter().next())
            .filter(|dictionary| dictionary.matches("ResourceDictionary"));
        let Some(dictionary) = dictionary else {
            return place.clone();
        };
        let outer = place.scope.clone();
        let scope = match dictionary.attr("Source") {
            None => Some(Dictionary::new(dictionary, place, outer)),
            Some(source) => self.remote_dictionary(source, place),
        };
        Place {
            scope,
            ..place.clone()
        }
    }

    /// Loads a dictionary that is a part of its own; without it, the outer resources remain.
    fn remote_dictionary(&self, source: &str, place: &Place) -> Option<std::rc::Rc<Dictionary>> {
        let outer = place.scope.clone();
        let remote = uri::resolve(&place.part, source).and_then(|part| {
            Some(Place {
                document: self.assets.shared_markup(&part)?,
                part: Arc::from(part),
                scope: None,
            })
        });
        let Some(remote) = remote else {
            return outer;
        };
        let document = Arc::clone(&remote.document);
        match document.root() {
            Some(root) if root.matches("ResourceDictionary") => {
                Some(Dictionary::new(root, &remote, outer))
            }
            _ => {
                self.warn(&remote, "not a resource dictionary");
                outer
            }
        }
    }

    /// Applies the transform, clip, opacity, and opacity mask of a visual.
    ///
    /// Returns `None` if nothing of the visual can be seen.
    pub(super) fn effects(
        &mut self,
        node: Node<'_>,
        place: &Place,
        mut state: State,
        opacity: Opacity,
    ) -> Result<Option<Effects>, Cancelled> {
        if let Some(value) = place.property(node, "RenderTransform") {
            match matrix(value) {
                Some(matrix) => state.transform = matrix.concat(state.transform),
                None => self.warn(place, "unreadable transform"),
            }
        }
        let mut alpha = number(node, "Opacity").unwrap_or(1.0).clamp(0.0, 1.0);
        let mut mask = None;
        if let Some(value) = place.property(node, "OpacityMask") {
            match self.brush(value, place) {
                Brush::Solid(paint) => alpha *= paint.alpha,
                Brush::Area(resource) => mask = Some(resource),
                Brush::Nothing => {}
            }
        }
        if alpha <= 0.0 || state.transform.invert().is_none() {
            return Ok(None);
        }
        let mut closers = Vec::new();
        if let Some(value) = place.property(node, "Clip") {
            match shape(value) {
                Some(clip) => {
                    let area = state.transform.transform_rect(clip.fill.bounds());
                    state.clip = state.clip.intersect(area);
                    if state.clip.is_empty() {
                        return Ok(None);
                    }
                    self.out.push(Event::ClipPath {
                        path: clip.fill,
                        rule: clip.rule,
                        transform: state.transform,
                    });
                    closers.push(Event::PopClip);
                }
                None => self.warn(place, "unreadable clip"),
            }
        }
        if alpha < 1.0 && opacity == Opacity::OfGroup {
            self.begin_group(state.clip, alpha);
            closers.push(Event::EndGroup);
            alpha = 1.0;
        }
        if let Some(mask) = mask {
            self.out.push(Event::BeginMask(Arc::new(Mask {
                area: state.clip,
                transform: Matrix::IDENTITY,
                kind: MaskKind::Alpha,
                transfer: None,
            })));
            self.in_brush(|painter| painter.fill_area(&mask, state, state.clip, 1.0))?;
            self.out.push(Event::EndMask);
            closers.push(Event::PopClip);
        }
        Ok(Some(Effects {
            state,
            alpha,
            closers,
        }))
    }

    pub(super) fn begin_group(&mut self, area: Rect, alpha: f32) {
        self.out.push(Event::BeginGroup(Arc::new(Group {
            area,
            transform: Matrix::IDENTITY,
            space: None,
            isolated: true,
            knockout: false,
            blend_mode: BlendMode::Normal,
            alpha,
        })));
    }

    pub(super) fn finish(&mut self, effects: Effects) {
        for event in effects.closers.into_iter().rev() {
            self.out.push(event);
        }
    }

    /// Notes that a visual covers an area of the page.
    pub(super) fn cover(&mut self, area: Rect, state: State) {
        let visible = area.intersect(state.clip);
        // The default stands for areas that do not meet.
        if visible != Rect::default() {
            self.painted = self.painted.enclose(visible);
        }
    }

    fn canvas(&mut self, node: Node<'_>, place: &Place, state: State) -> Result<(), Cancelled> {
        let place = self.with_resources(node, place);
        let Some(effects) = self.effects(node, &place, state, Opacity::OfGroup)? else {
            return Ok(());
        };
        for child in elements(node) {
            self.visual(child, &place, effects.state)?;
        }
        self.finish(effects);
        Ok(())
    }

    fn path(&mut self, node: Node<'_>, place: &Place, state: State) -> Result<(), Cancelled> {
        let Some(data) = place.property(node, "Data") else {
            return Ok(());
        };
        let Some(data) = shape(data) else {
            self.warn(place, "unreadable geometry");
            return Ok(());
        };
        if data.is_damaged {
            self.warn(place, "damaged geometry is drawn up to the mistake");
        }
        let brush = |name| {
            place
                .property(node, name)
                .map_or(Brush::Nothing, |value| self.brush(value, place))
        };
        let (fill, stroke) = (brush("Fill"), brush("Stroke"));
        let opacity = match (&fill, &stroke) {
            (Brush::Nothing, _) | (_, Brush::Nothing) => Opacity::OfPaint,
            _ => Opacity::OfGroup,
        };
        let Some(effects) = self.effects(node, place, state, opacity)? else {
            return Ok(());
        };
        self.fill_shape(&data, &fill, &effects)?;
        if !matches!(stroke, Brush::Nothing) {
            self.stroke_shape(&data.stroke, stroke_style(node), &stroke, &effects)?;
        }
        self.finish(effects);
        Ok(())
    }

    fn fill_shape(
        &mut self,
        data: &Shape,
        brush: &Brush,
        effects: &Effects,
    ) -> Result<(), Cancelled> {
        let (path, rule) = (&data.fill, data.rule);
        let transform = effects.state.transform;
        let area = transform.transform_rect(path.bounds());
        self.cover(area, effects.state);
        let clip = Event::ClipPath {
            path: Arc::clone(path),
            rule,
            transform,
        };
        self.paint(brush, area, effects, clip, |paint| Event::FillPath {
            path: Arc::clone(path),
            rule,
            transform,
            paint,
        })
    }

    fn stroke_shape(
        &mut self,
        path: &Arc<Path>,
        style: StrokeStyle,
        brush: &Brush,
        effects: &Effects,
    ) -> Result<(), Cancelled> {
        let transform = effects.state.transform;
        let reach = style.reach();
        let area = transform.transform_rect(path.bounds().inset(-reach, -reach));
        self.cover(area, effects.state);
        let style = Arc::new(style);
        let clip = Event::ClipStrokePath {
            path: Arc::clone(path),
            style: Arc::clone(&style),
            transform,
        };
        self.paint(brush, area, effects, clip, |paint| Event::StrokePath {
            path: Arc::clone(path),
            style,
            transform,
            paint,
        })
    }
}

fn stroke_style(node: Node<'_>) -> StrokeStyle {
    let cap = |name| match node.attr(name) {
        Some("Square") => LineCap::Square,
        Some("Round") => LineCap::Round,
        Some("Triangle") => LineCap::Triangle,
        _ => LineCap::Butt,
    };
    let width = number(node, "StrokeThickness").unwrap_or(1.0).abs();
    let mut dashes = numbers(node.attr("StrokeDashArray").unwrap_or_default());
    if dashes.iter().any(|dash| *dash < 0.0) || dashes.iter().sum::<f32>() <= 0.0 {
        dashes.clear();
    }
    if dashes.len() % 2 == 1 {
        dashes.extend_from_within(..);
    }
    StrokeStyle {
        width,
        start_cap: cap("StrokeStartLineCap"),
        dash_cap: cap("StrokeDashCap"),
        end_cap: cap("StrokeEndLineCap"),
        join: match node.attr("StrokeLineJoin") {
            Some("Bevel") => LineJoin::Bevel,
            Some("Round") => LineJoin::Round,
            _ => LineJoin::MiterClip,
        },
        // XPS compares half the miter with half the width, which gives the same ratio.
        miter_limit: number(node, "StrokeMiterLimit").unwrap_or(10.0).max(1.0),
        // Dashes are measured in line widths.
        dash_phase: number(node, "StrokeDashOffset").unwrap_or(0.0) * width,
        dashes: dashes.into_iter().map(|dash| dash * width).collect(),
        ..StrokeStyle::default()
    }
}
