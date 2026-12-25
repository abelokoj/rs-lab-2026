//! Shapes with their fills, strokes, and markers.

use std::rc::Rc;
use std::sync::Arc;

use rupdf_core::xml::Node;
use rupdf_core::{Cancelled, Matrix, Path, Point, Rect};
use rupdf_display::{BlendMode, Event, FillRule, Paint, StrokeStyle, Tile};

use super::drawing::{Mode, Painter, Role, State, Target, address, is_svg, region, unit_square};
use super::shapes::{Axis, Fit, Vertex, angle, outline, vertices, view_box};
use super::style::{Layer, Length, PaintSource, Style, local_id, transform};
use crate::fixed::geometry::rect_path;
use crate::fixed::gradient::{Gradient, Line, Mixing, Spread, Stop};
use crate::html::css::color::{CssColor, Rgba};
use crate::html::css::token::tokenize;

/// Most gradients or patterns that take over attributes from each other.
const MAX_CHAIN: usize = 32;

/// What to paint with, ready to be used.
pub(super) enum Ink<'a> {
    Color(Paint),
    Gradient {
        gradient: Gradient,
        /// Maps the coordinates of the gradient to page space.
        transform: Matrix,
        alpha: f32,
    },
    Pattern(Box<Pattern<'a>>),
}

/// A repeated drawing.
pub(super) struct Pattern<'a> {
    node: Node<'a>,
    style: Rc<Style>,
    /// The element whose children are the drawing.
    source: Node<'a>,
    /// Size and position of a cell.
    step: Rect,
    /// The part of the drawing that is repeated, larger than `step` if neighbors overlap.
    cell: Rect,
    /// Maps cells to page space.
    transform: Matrix,
    /// Maps the drawing to cells.
    place: Matrix,
    viewport: (f32, f32),
    alpha: f32,
}

/// What a paint is applied to.
#[derive(Debug, Clone, Copy)]
pub(super) struct Surface {
    /// Bounds in the coordinates of the element, without the stroke.
    pub(super) bounds: Rect,
    pub(super) state: State,
}

pub(super) fn solid(color: Rgba, opacity: f32) -> Paint {
    let [red, green, blue] = color.rgb;
    Paint::rgb(red, green, blue).with_alpha(color.alpha * opacity)
}

impl<'a> Painter<'a> {
    pub(super) fn shape(
        &mut self,
        node: Node<'a>,
        style: &Rc<Style>,
        state: State,
        alpha: f32,
    ) -> Result<(), Cancelled> {
        let Some(outline) = outline(node, style, state.viewport) else {
            return Ok(());
        };
        if outline.is_damaged {
            self.warn("damaged path data is drawn up to the mistake");
        }
        let path = Arc::new(outline.path);
        match &mut self.mode {
            Mode::Measure(area) => {
                *area = area.enclose(path.transformed(state.transform).bounds());
                return Ok(());
            }
            Mode::Clip => {
                if style.is_visible {
                    self.out.push(Event::FillPath {
                        path,
                        rule: style.clip_rule,
                        transform: state.transform,
                        paint: Paint::gray(0.0),
                    });
                }
                return Ok(());
            }
            Mode::Draw if !style.is_visible => return Ok(()),
            Mode::Draw => {}
        }
        let surface = Surface {
            bounds: path.bounds(),
            state,
        };
        for layer in style.paint_order {
            match layer {
                Layer::Fill if node.local_name() != "line" => {
                    self.fill_shape(&path, style, surface, alpha)?;
                }
                Layer::Fill => {}
                Layer::Stroke => self.stroke_shape(&path, style, surface, alpha)?,
                Layer::Markers => {
                    if matches!(node.local_name(), "path" | "line" | "polyline" | "polygon") {
                        self.markers(&path, style, state)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn fill_shape(
        &mut self,
        path: &Arc<Path>,
        style: &Style,
        surface: Surface,
        alpha: f32,
    ) -> Result<(), Cancelled> {
        let opacity = style.fill_opacity * alpha;
        let Some(ink) = self.ink(&style.fill, opacity, style.color, surface)? else {
            return Ok(());
        };
        let (rule, transform) = (style.fill_rule, surface.state.transform);
        let area = transform.transform_rect(surface.bounds);
        let clip = Event::ClipPath {
            path: Arc::clone(path),
            rule,
            transform,
        };
        self.paint(ink, area, surface.state, clip, |paint| Event::FillPath {
            path: Arc::clone(path),
            rule,
            transform,
            paint,
        })
    }

    fn stroke_shape(
        &mut self,
        path: &Arc<Path>,
        style: &Style,
        surface: Surface,
        alpha: f32,
    ) -> Result<(), Cancelled> {
        let Some(line) = stroke_style(style, surface.state.viewport) else {
            return Ok(());
        };
        let opacity = style.stroke_opacity * alpha;
        let Some(ink) = self.ink(&style.stroke, opacity, style.color, surface)? else {
            return Ok(());
        };
        let mut path = Arc::clone(path);
        let mut transform = surface.state.transform;
        if style.own.keeps_stroke_width
            && let Some(from_page) = self.base.invert()
        {
            // The width counts in pixels of the whole drawing.
            path = Arc::new(path.transformed(transform.concat(from_page)));
            transform = self.base;
        }
        let reach = line.reach();
        let area = transform.transform_rect(path.bounds().inset(-reach, -reach));
        let line = Arc::new(line);
        let clip = Event::ClipStrokePath {
            path: Arc::clone(&path),
            style: Arc::clone(&line),
            transform,
        };
        self.paint(ink, area, surface.state, clip, |paint| Event::StrokePath {
            path,
            style: line,
            transform,
            paint,
        })
    }

    /// Paints what `clip` leaves, or the event from `solid` if one color is enough.
    pub(super) fn paint(
        &mut self,
        ink: Ink<'a>,
        area: Rect,
        state: State,
        clip: Event,
        solid: impl FnOnce(Paint) -> Event,
    ) -> Result<(), Cancelled> {
        self.cover(area, state);
        let area = area.intersect(state.clip);
        match ink {
            Ink::Color(paint) => self.out.push(solid(paint)),
            // Nothing of it can be seen.
            _ if area.is_empty() => {}
            Ink::Gradient {
                gradient,
                transform,
                alpha,
            } => {
                self.out.push(clip);
                gradient.paint(&mut self.out, transform, area, alpha);
                self.out.push(Event::PopClip);
            }
            Ink::Pattern(pattern) => {
                self.out.push(clip);
                self.pattern_cells(&pattern, area)?;
                self.out.push(Event::PopClip);
            }
        }
        Ok(())
    }

    fn pattern_cells(&mut self, pattern: &Pattern<'a>, area: Rect) -> Result<(), Cancelled> {
        let Some(from_page) = pattern.transform.invert() else {
            return Ok(());
        };
        if !self.enter()? {
            return Ok(());
        }
        if pattern.alpha < 1.0 {
            self.begin_group(area, BlendMode::Normal, pattern.alpha);
        }
        self.out.push(Event::BeginTile(Arc::new(Tile {
            area: from_page.transform_rect(area),
            cell: pattern.cell,
            x_step: pattern.step.width(),
            y_step: pattern.step.height(),
            transform: pattern.transform,
            id: 0,
        })));
        let state = State {
            transform: pattern.place.concat(pattern.transform),
            clip: pattern.transform.transform_rect(pattern.cell),
            viewport: pattern.viewport,
        };
        self.in_resource(pattern.node, |painter| {
            painter.children(pattern.source, &pattern.style, state)
        })?;
        self.out.push(Event::EndTile);
        if pattern.alpha < 1.0 {
            self.out.push(Event::EndGroup);
        }
        self.leave();
        Ok(())
    }

    /// Finds out what to paint with; `None` for nothing.
    pub(super) fn ink(
        &mut self,
        source: &PaintSource,
        opacity: f32,
        color: Rgba,
        surface: Surface,
    ) -> Result<Option<Ink<'a>>, Cancelled> {
        let plain = |own: CssColor| {
            let own = own.or_current(color);
            (own.alpha * opacity > 0.0).then(|| Ink::Color(solid(own, opacity)))
        };
        match source {
            PaintSource::None => Ok(None),
            PaintSource::Color(own) => Ok(plain(*own)),
            PaintSource::ContextFill | PaintSource::ContextStroke => {
                let Some(context) = self.context.clone() else {
                    return Ok(None);
                };
                let source = if *source == PaintSource::ContextFill {
                    &context.fill
                } else {
                    &context.stroke
                };
                match source {
                    // The context resolved its own references, so this is only a precaution.
                    PaintSource::ContextFill | PaintSource::ContextStroke => Ok(None),
                    // shortcut: a gradient or pattern starts anew in each marker instead of
                    // running through the marked shape; pass its bounds on if that is noticed.
                    source => self.ink(source, opacity, context.color, surface),
                }
            }
            PaintSource::Server(id, fallback) => {
                let ink = match self.find(id) {
                    Some(node) if self.is_active(node) => {
                        self.warn(format!("pattern {id} refers to itself"));
                        None
                    }
                    Some(node) => match node.local_name() {
                        "linearGradient" | "radialGradient" => {
                            self.gradient(node, opacity, surface)
                        }
                        "pattern" => self.pattern(node, opacity, surface)?,
                        _ => None,
                    },
                    None => {
                        self.warn(format!("there is no paint with the id {id}"));
                        None
                    }
                };
                Ok(ink.or_else(|| fallback.and_then(plain)))
            }
        }
    }

    /// Lists a gradient or pattern and those from which it takes over what it does not set.
    fn chain(&self, node: Node<'a>) -> Vec<Node<'a>> {
        let mut chain = vec![node];
        while let Some(next) = chain
            .last()
            .and_then(|node| address(*node))
            .and_then(local_id)
            .and_then(|id| self.find(&id))
        {
            if chain.contains(&next) || chain.len() >= MAX_CHAIN {
                break;
            }
            chain.push(next);
        }
        chain
    }

    fn gradient(&mut self, node: Node<'a>, opacity: f32, surface: Surface) -> Option<Ink<'a>> {
        let chain = self.chain(node);
        let attribute = |name: &str| chain.iter().find_map(|node| node.attr(name));
        let style = self.tree_style(node);
        let has_box_units = attribute("gradientUnits") != Some("userSpaceOnUse");
        let units = if has_box_units {
            unit_square(surface.bounds)?
        } else {
            Matrix::IDENTITY
        };
        let length = |name, axis: Axis| {
            let length = Length::parse(attribute(name)?, style.font_size)?;
            Some(length.resolve(if has_box_units {
                1.0
            } else {
                axis.whole(surface.state.viewport)
            }))
        };
        let part = |part: f32, axis: Axis| {
            if has_box_units {
                part
            } else {
                part * axis.whole(surface.state.viewport)
            }
        };
        let across = |name, default| {
            length(name, Axis::Across).unwrap_or_else(|| part(default, Axis::Across))
        };
        let down =
            |name, default| length(name, Axis::Down).unwrap_or_else(|| part(default, Axis::Down));
        let line = if node.local_name() == "linearGradient" {
            Line::Linear {
                start: Point::new(across("x1", 0.0), down("y1", 0.0)),
                end: Point::new(across("x2", 1.0), down("y2", 0.0)),
            }
        } else {
            let end = Point::new(across("cx", 0.5), down("cy", 0.5));
            let radius = |name, default| {
                length(name, Axis::Both).unwrap_or_else(|| part(default, Axis::Both))
            };
            let end_radius = radius("r", 0.5);
            if end_radius < 0.0 {
                return None;
            }
            Line::Radial {
                start: Point::new(
                    length("fx", Axis::Across).unwrap_or(end.x),
                    length("fy", Axis::Down).unwrap_or(end.y),
                ),
                start_radius: radius("fr", 0.0).max(0.0),
                end,
                end_radius,
            }
        };
        let spread = match attribute("spreadMethod") {
            Some("repeat") => Spread::Repeat,
            Some("reflect") => Spread::Reflect,
            _ => Spread::Pad,
        };
        let mixing = if style.mixes_light {
            Mixing::Linear
        } else {
            Mixing::Srgb
        };
        let is_stop = |child: &Node<'a>| is_svg(*child) && child.local_name() == "stop";
        let holder = chain
            .iter()
            .copied()
            .find(|node| node.elements().any(|child| is_stop(&child)))?;
        let holder_style = self.tree_style(holder);
        let stops: Vec<Stop> = holder
            .elements()
            .filter(is_stop)
            .map(|stop| {
                let style = self.style(stop, &holder_style);
                let color = style.own.stop_color.or_current(style.color);
                let offset = stop
                    .attr("offset")
                    .and_then(|offset| Length::parse(offset, 0.0));
                Stop {
                    offset: offset.map_or(0.0, |offset| offset.resolve(1.0)),
                    color: color.rgb,
                    alpha: color.alpha * style.own.stop_opacity,
                }
            })
            .collect();
        let own = own_transform_of("gradientTransform", attribute, &style);
        Some(Ink::Gradient {
            gradient: Gradient::new(line, spread, mixing, stops),
            transform: own.concat(units).concat(surface.state.transform),
            alpha: opacity,
        })
    }

    fn pattern(
        &mut self,
        node: Node<'a>,
        opacity: f32,
        surface: Surface,
    ) -> Result<Option<Ink<'a>>, Cancelled> {
        let chain = self.chain(node);
        let attribute = |name: &str| chain.iter().find_map(|node| node.attr(name));
        let style = self.tree_style(node);
        let Some(source) = chain
            .iter()
            .copied()
            .find(|node| node.elements().next().is_some())
        else {
            return Ok(None);
        };
        let viewport = surface.state.viewport;
        let has_box_units = attribute("patternUnits") != Some("userSpaceOnUse");
        let frame = has_box_units.then_some(surface.bounds);
        let Some(step) = region(attribute, &style, frame, viewport, [0.0; 4]) else {
            return Ok(None);
        };
        // Contents start at the corner of the cell.
        let corner = Matrix::translate(step.x0, step.y0);
        let (place, viewport) = if let Some(own) = chain.iter().find_map(|node| view_box(*node)) {
            let fit = chain
                .iter()
                .find(|node| node.attr("preserveAspectRatio").is_some())
                .map_or_else(Fit::default, |node| Fit::read(*node));
            (fit.matrix(own, step), (own.width(), own.height()))
        } else if attribute("patternContentUnits") == Some("objectBoundingBox") {
            let (width, height) = (surface.bounds.width(), surface.bounds.height());
            (Matrix::scale(width, height).concat(corner), viewport)
        } else {
            (corner, viewport)
        };
        let mut cell = step;
        if style.own.shows_overflow == Some(true) {
            let state = State {
                transform: place,
                clip: Rect::INFINITE,
                viewport,
            };
            let drawn = self.in_resource(node, |painter| {
                painter.measure(|painter| painter.children(source, &style, state))
            })?;
            cell = cell.enclose(drawn);
        }
        let own = own_transform_of("patternTransform", attribute, &style);
        Ok(Some(Ink::Pattern(Box::new(Pattern {
            node,
            style,
            source,
            step,
            cell,
            transform: own.concat(surface.state.transform),
            place,
            viewport,
            alpha: opacity,
        }))))
    }

    /// Draws the arrow heads and the like of a path.
    fn markers(&mut self, path: &Path, style: &Rc<Style>, state: State) -> Result<(), Cancelled> {
        if style.markers.iter().all(Option::is_none) {
            return Ok(());
        }
        let markers = style.markers.clone().map(|id| self.marker(&id?));
        let corners = vertices(path);
        let last = corners.len().saturating_sub(1);
        let context = self.context_of(style);
        let outer = self.context.replace(context);
        let [first_marker, middle_marker, last_marker] = markers;
        for (index, corner) in corners.iter().enumerate() {
            if index == 0
                && let Some(marker) = first_marker
            {
                self.draw_marker(marker, *corner, End::Start, style, state)?;
            }
            if index != 0
                && index != last
                && let Some(marker) = middle_marker
            {
                self.draw_marker(marker, *corner, End::Other, style, state)?;
            }
            if index == last
                && let Some(marker) = last_marker
            {
                self.draw_marker(marker, *corner, End::Other, style, state)?;
            }
        }
        self.context = outer;
        Ok(())
    }

    fn marker(&mut self, id: &str) -> Option<Node<'a>> {
        let marker = self
            .find(id)
            .filter(|node| node.local_name() == "marker" && !self.is_active(*node));
        if marker.is_none() {
            self.warn(format!("there is no usable marker with the id {id}"));
        }
        marker
    }

    fn draw_marker(
        &mut self,
        marker: Node<'a>,
        corner: Vertex,
        end: End,
        shape: &Style,
        state: State,
    ) -> Result<(), Cancelled> {
        let style = self.tree_style(marker);
        if !style.own.is_displayed {
            return Ok(());
        }
        let side = |name, axis: Axis| {
            marker
                .attr(name)
                .and_then(|side| Length::parse(side, style.font_size))
                .map_or(3.0, |side| side.resolve(axis.whole(state.viewport)))
        };
        let width = side("markerWidth", Axis::Across);
        let height = side("markerHeight", Axis::Down);
        if !(width > 0.0 && height > 0.0) || !self.enter()? {
            return Ok(());
        }
        let area = Rect::new(0.0, 0.0, width, height);
        let own = view_box(marker);
        let place = own.map_or(Matrix::IDENTITY, |own| Fit::read(marker).matrix(own, area));
        let own = own.unwrap_or(area);
        let reference = |name, start: f32, size: f32| match marker.attr(name).map(str::trim) {
            Some("left" | "top") => start,
            Some("center") => start + size / 2.0,
            Some("right" | "bottom") => start + size,
            Some(position) => Length::parse(position, style.font_size)
                .map_or(0.0, |position| position.resolve(size)),
            None => 0.0,
        };
        let reference = place.transform_point(Point::new(
            reference("refX", own.x0, own.width()),
            reference("refY", own.y0, own.height()),
        ));
        let degrees = match (marker.attr("orient").map(str::trim), end) {
            (Some("auto-start-reverse"), End::Start) => corner.angle + 180.0,
            (Some("auto" | "auto-start-reverse"), _) => corner.angle,
            (Some(fixed), _) => angle(fixed).unwrap_or(0.0),
            (None, _) => 0.0,
        };
        let scale = if marker.attr("markerUnits") == Some("userSpaceOnUse") {
            1.0
        } else {
            shape.stroke_width.resolve(Axis::Both.whole(state.viewport))
        };
        let to_page = Matrix::translate(-reference.x, -reference.y)
            .concat(Matrix::scale(scale, scale))
            .concat(Matrix::rotate(degrees))
            .concat(Matrix::translate(corner.at.x, corner.at.y))
            .concat(state.transform);
        let mut inner = State {
            transform: place.concat(to_page),
            clip: state.clip,
            viewport: (own.width(), own.height()),
        };
        let mut closers = Vec::new();
        let is_seen = style.own.shows_overflow == Some(true)
            || self.clip_path(
                rect_path(area),
                FillRule::NonZero,
                to_page,
                &mut inner,
                &mut closers,
            );
        if is_seen {
            let target = Target {
                node: marker,
                style: &style,
                role: Role::Child,
            };
            self.in_resource(marker, |painter| {
                painter.children(target.node, target.style, inner)
            })?;
            self.cover(to_page.transform_rect(area), state);
        }
        for event in closers.into_iter().rev() {
            self.out.push(event);
        }
        self.leave();
        Ok(())
    }
}

/// Where on a path a marker is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Start,
    Other,
}

/// Reads the transform of a gradient or pattern.
fn own_transform_of<'a>(
    name: &str,
    attribute: impl Fn(&str) -> Option<&'a str>,
    style: &Style,
) -> Matrix {
    attribute(name)
        .and_then(|value| transform(&tokenize(value), style.font_size))
        .unwrap_or(style.own.transform)
}

/// Returns how to draw along a path, or `None` if the line has no width.
pub(super) fn stroke_style(style: &Style, viewport: (f32, f32)) -> Option<StrokeStyle> {
    let whole = Axis::Both.whole(viewport);
    let width = style.stroke_width.resolve(whole);
    if width <= 0.0 || style.stroke == PaintSource::None {
        return None;
    }
    let mut dashes: Vec<f32> = style
        .dashes
        .iter()
        .map(|dash| dash.resolve(whole))
        .collect();
    if dashes.iter().sum::<f32>() <= 0.0 {
        dashes.clear();
    }
    if dashes.len() % 2 == 1 {
        dashes.extend_from_within(..);
    }
    Some(StrokeStyle {
        width,
        start_cap: style.line_cap,
        dash_cap: style.line_cap,
        end_cap: style.line_cap,
        join: style.line_join,
        miter_limit: style.miter_limit,
        dash_phase: style.dash_offset.resolve(whole),
        dashes: dashes.into(),
        ..StrokeStyle::default()
    })
}
