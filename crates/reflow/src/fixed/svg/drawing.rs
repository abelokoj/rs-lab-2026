//! Walks the elements of a drawing and applies what all of them share.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use rupdf_color::ColorSpace;
use rupdf_core::xml::{Document, Node, NodeId};
use rupdf_core::{Cancelled, DocumentFormat, Matrix, Path, Point, Quad, Rect};
use rupdf_display::{
    Backdrop, BlendMode, DisplayList, DisplayListBuilder, Event, FillRule, Group, Mask, MaskKind,
};

use super::cascade::Cascade;
use super::shapes::{self, Axis, Fit, is_shape, outline, view_box};
use super::style::{ClipBox, ClipPath, Length, PaintSource, Style, local_id};
use super::text::Fonts;
use super::{PIXEL, SvgOptions, parse};
use crate::fixed::geometry::rect_path;
use crate::fixed::picture::Picture;
use crate::fixed::uri;
use crate::html::css::color::Rgba;

const SVG: &str = "http://www.w3.org/2000/svg";
const XLINK: &str = "http://www.w3.org/1999/xlink";
/// Most elements drawn, counting each use of a shared one.
const MAX_ELEMENTS: usize = 1_000_000;
/// Most levels of nesting, so that drawing fits a small stack.
const MAX_DEPTH: usize = 128;
/// Most drawings inside each other through images.
const MAX_IMAGE_DEPTH: usize = 4;

/// What drawing gives.
pub(super) struct Drawn {
    pub(super) list: DisplayList,
    pub(super) links: Vec<DrawnLink>,
}

/// An area that leads somewhere.
pub(super) struct DrawnLink {
    pub(super) area: Quad,
    pub(super) address: String,
    pub(super) title: Option<String>,
}

/// Draws a document whose viewport has this size in pixels.
pub(super) fn draw(document: &Document, options: &SvgOptions, size: (f32, f32)) -> Drawn {
    let mut budget = MAX_ELEMENTS;
    draw_nested(document, options, size, MAX_IMAGE_DEPTH, &mut budget)
}

fn draw_nested(
    document: &Document,
    options: &SvgOptions,
    size: (f32, f32),
    images: usize,
    budget: &mut usize,
) -> Drawn {
    let mut painter = Painter::new(document, options, size);
    (painter.images, painter.budget) = (images, *budget);
    if painter.root(size).is_err() {
        painter.warn("the work was cancelled");
    }
    *budget = painter.budget;
    Drawn {
        list: painter.out.finish(),
        links: painter.links,
    }
}

/// Returns the size in pixels of the contents, for drawings that state none.
pub(super) fn extent(
    document: &Document,
    options: &SvgOptions,
    size: (f32, f32),
) -> Option<(f32, f32)> {
    let mut painter = Painter::new(document, options, size);
    let node = super::root(document)?;
    let style = painter.style(node, &Style::default());
    let target = Target {
        node,
        style: &style,
        role: Role::Child,
    };
    let area = painter.bounds(target, size).ok()?;
    let is_usable = area.is_valid() && area.x1 > 0.0 && area.y1 > 0.0;
    is_usable.then_some((area.x1, area.y1))
}

/// Where and within which area to draw.
#[derive(Debug, Clone, Copy)]
pub(super) struct State {
    /// Maps the coordinates of the element to page space.
    pub(super) transform: Matrix,
    /// Bounds of the current clip in page space.
    pub(super) clip: Rect,
    /// The size that percentages refer to.
    pub(super) viewport: (f32, f32),
}

/// What happens with the elements that are visited.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Draw,
    /// Shapes only add to an area, in the coordinates that the state maps to.
    Measure(Rect),
    /// Shapes only add to a mask that stands for a clip.
    Clip,
}

/// Why an element is visited.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Role {
    Child,
    /// Through `use`, or as the whole drawing, with the size that was asked for.
    Instance(Option<f32>, Option<f32>),
}

/// An element with its style.
#[derive(Clone, Copy)]
pub(super) struct Target<'a, 's> {
    pub(super) node: Node<'a>,
    pub(super) style: &'s Rc<Style>,
    pub(super) role: Role,
}

/// The contents of an `image` element.
#[derive(Clone)]
enum Content {
    Picture(Picture),
    Drawing {
        document: Rc<Document>,
        /// In pixels.
        size: (f32, f32),
        base: Rc<str>,
        /// Elements that drawing it counts for, besides its own.
        cost: usize,
    },
}

/// Draws one document.
pub(super) struct Painter<'a> {
    pub(super) options: &'a SvgOptions,
    pub(super) out: DisplayListBuilder,
    pub(super) mode: Mode,
    /// Maps the pixels of the whole drawing to page space.
    pub(super) base: Matrix,
    /// The style of the marked shape inside a marker, and of the `use` element inside its copy.
    pub(super) context: Option<Rc<Style>>,
    pub(super) fonts: Fonts,
    root: Option<Node<'a>>,
    cascade: Cascade,
    ids: HashMap<&'a str, Node<'a>>,
    /// The style that the outermost element inherits.
    initial: Rc<Style>,
    /// Styles of elements that are used through references, and of the elements around them.
    styles: HashMap<NodeId, Rc<Style>>,
    links: Vec<DrawnLink>,
    /// What the elements since the last reset cover, in page space.
    painted: Rect,
    /// Referenced elements that are being drawn.
    active: Vec<NodeId>,
    is_in_resource: bool,
    /// Levels of nesting that are left.
    depth: usize,
    /// Elements that may still be drawn.
    budget: usize,
    /// Levels of drawings inside images that are left.
    images: usize,
    contents: HashMap<String, Option<Content>>,
    warned: HashSet<String>,
}

impl<'a> Painter<'a> {
    fn new(document: &'a Document, options: &'a SvgOptions, size: (f32, f32)) -> Self {
        let base = Matrix::scale(PIXEL, PIXEL).concat(options.transform);
        let area = base.transform_rect(Rect::new(0.0, 0.0, size.0, size.1));
        let cascade = Cascade::new(document, size, &options.base);
        let mut ids = HashMap::new();
        for node in document.document_node().descendants() {
            if let Some(id) = node.attr("id").or_else(|| node.attr("xml:id")) {
                ids.entry(id).or_insert(node);
            }
        }
        let mut painter = Self {
            options,
            out: DisplayList::builder(area),
            mode: Mode::Draw,
            base,
            context: None,
            fonts: Fonts::default(),
            root: super::root(document),
            cascade,
            ids,
            initial: Rc::new(Style {
                color: Rgba::opaque(options.color),
                ..Style::default()
            }),
            styles: HashMap::new(),
            links: Vec::new(),
            painted: Rect::INVALID,
            active: Vec::new(),
            is_in_resource: false,
            depth: options.limits.max_depth.min(MAX_DEPTH),
            budget: MAX_ELEMENTS,
            images: MAX_IMAGE_DEPTH,
            contents: HashMap::new(),
            warned: HashSet::new(),
        };
        if painter.cascade.is_cut {
            painter.warn("too many style rules; the last ones are left out");
        }
        painter
    }

    /// Reports a problem, once.
    pub(super) fn warn(&mut self, message: impl Into<String>) {
        let message = message.into();
        if !self.warned.contains(&message) {
            self.options.diagnostics.warn(format!("drawing: {message}"));
            self.warned.insert(message);
        }
    }

    pub(super) fn font_faces(&self) -> &[crate::html::css::sheet::FontFace] {
        &self.cascade.fonts
    }

    fn root(&mut self, (width, height): (f32, f32)) -> Result<(), Cancelled> {
        let Some(root) = self.root else {
            return Ok(());
        };
        let initial = Rc::clone(&self.initial);
        let mut state = State {
            transform: self.base,
            clip: self.base.transform_rect(Rect::new(0.0, 0.0, width, height)),
            viewport: (width, height),
        };
        let Some(id) = &self.options.element else {
            let role = Role::Instance(Some(width), Some(height));
            return self.element(root, &initial, state, role);
        };
        let Some(node) = self.ids.get(id.as_str()).copied() else {
            return Ok(());
        };
        state.clip = Rect::INFINITE;
        if node == root {
            return self.element(node, &initial, state, Role::Child);
        }
        let mut around: Vec<Node<'a>> = ancestors(node).filter(|node| node.is_element()).collect();
        around.reverse();
        let mut parent = initial;
        for outer in around {
            parent = self.tree_style(outer);
            let own = own_transform(&parent, state.viewport);
            state.transform = own.concat(state.transform);
            if let Some(area) = view_box(outer).filter(|_| outer == root) {
                let place = Rect::new(0.0, 0.0, width, height);
                let fit = Fit::read(outer).matrix(area, place);
                state.transform = fit.concat(state.transform);
                state.viewport = (area.width(), area.height());
            }
        }
        self.element(node, &parent, state, Role::Child)
    }

    /// Computes the style of an element that inherits from `parent`.
    ///
    /// Styles are large, so this is a function of its own to keep them off the stack while the
    /// contents of the element are drawn.
    #[inline(never)]
    pub(super) fn style(&self, node: Node<'a>, parent: &Style) -> Rc<Style> {
        Rc::new(self.cascade.style(node, parent))
    }

    /// Computes the style of an element that inherits from the elements around it in the file.
    pub(super) fn tree_style(&mut self, node: Node<'a>) -> Rc<Style> {
        let mut missing = Vec::new();
        let mut style = Rc::clone(&self.initial);
        for node in std::iter::once(node).chain(ancestors(node)) {
            if let Some(known) = self.styles.get(&node.id()) {
                style = Rc::clone(known);
                break;
            }
            if node.is_element() {
                missing.push(node);
            }
        }
        for node in missing.into_iter().rev() {
            style = self.style(node, &style);
            self.styles.insert(node.id(), Rc::clone(&style));
        }
        style
    }

    /// Finds an element by its id.
    pub(super) fn find(&self, id: &str) -> Option<Node<'a>> {
        self.ids.get(id).copied()
    }

    /// Finds the element that another one refers to with `href`.
    pub(super) fn referenced(&self, node: Node<'a>) -> Option<Node<'a>> {
        self.find(&local_id(address(node)?)?)
    }

    /// Finds an element that a property refers to, unless it is being drawn already.
    fn resource(&mut self, id: &str, name: &str) -> Option<Node<'a>> {
        let found = self
            .find(id)
            .filter(|node| is_svg(*node) && node.local_name() == name);
        match found {
            None => {
                self.warn(format!("there is no {name} with the id {id}"));
                None
            }
            Some(node) if self.is_active(node) => {
                self.warn(format!("{name} {id} refers to itself"));
                None
            }
            found => found,
        }
    }

    pub(super) fn is_active(&self, node: Node<'a>) -> bool {
        self.active.contains(&node.id())
    }

    /// Draws something that belongs to a resource, such as a pattern.
    pub(super) fn in_resource<T>(
        &mut self,
        node: Node<'a>,
        draw: impl FnOnce(&mut Self) -> Result<T, Cancelled>,
    ) -> Result<T, Cancelled> {
        let painted = self.painted;
        let was_in_resource = std::mem::replace(&mut self.is_in_resource, true);
        self.active.push(node.id());
        let result = draw(self);
        self.active.pop();
        self.is_in_resource = was_in_resource;
        self.painted = painted;
        result
    }

    /// Counts an element, and says whether it may be drawn.
    ///
    /// The caller calls [`Self::leave`] afterwards if it may.
    pub(super) fn enter(&mut self) -> Result<bool, Cancelled> {
        self.options.cancel.check()?;
        if self.budget == 0 {
            self.warn("too many elements; the rest is left out");
            return Ok(false);
        }
        self.budget -= 1;
        if self.depth == 0 {
            self.warn("too deeply nested elements are left out");
            return Ok(false);
        }
        self.depth -= 1;
        Ok(true)
    }

    pub(super) fn leave(&mut self) {
        self.depth += 1;
    }

    pub(super) fn element(
        &mut self,
        node: Node<'a>,
        parent: &Style,
        state: State,
        role: Role,
    ) -> Result<(), Cancelled> {
        if !is_svg(node) || !conditions_hold(node) || !self.enter()? {
            return Ok(());
        }
        let style = self.style(node, parent);
        let target = Target {
            node,
            style: &style,
            role,
        };
        let result = if style.own.is_displayed {
            self.displayed(target, state)
        } else {
            Ok(())
        };
        self.leave();
        result
    }

    pub(super) fn children(
        &mut self,
        node: Node<'a>,
        style: &Style,
        state: State,
    ) -> Result<(), Cancelled> {
        for child in node.elements() {
            self.element(child, style, state, Role::Child)?;
        }
        Ok(())
    }

    fn displayed(&mut self, target: Target<'a, '_>, mut state: State) -> Result<(), Cancelled> {
        let Target { node, style, .. } = target;
        for feature in &style.own.unsupported {
            self.warn(format!("unsupported: {feature}"));
        }
        state.transform = own_transform(style, state.viewport).concat(state.transform);
        if self.mode != Mode::Draw {
            return self.clipped(target, state);
        }
        if state.transform.invert().is_none() {
            return Ok(());
        }
        let outside = std::mem::replace(&mut self.painted, Rect::INVALID);
        self.with_effects(target, state)?;
        if node.local_name() == "a" && self.painted.is_valid() {
            self.add_link(node, Quad::from_rect(self.painted));
        }
        self.painted = self.painted.enclose(outside);
        Ok(())
    }

    /// Notes that an area leads to the target of an `a` element.
    pub(super) fn add_link(&mut self, node: Node<'a>, area: Quad) {
        let Some(address) = address(node).map(str::trim) else {
            return;
        };
        if address.is_empty() || self.is_in_resource {
            return;
        }
        let title = node
            .attr("title")
            .or_else(|| node.attr_ns(XLINK, "title"))
            .map(str::to_owned)
            .or_else(|| node.child("title").map(Node::text));
        self.links.push(DrawnLink {
            area,
            address: address.to_owned(),
            title,
        });
    }

    /// Notes that something covers an area of the page.
    pub(super) fn cover(&mut self, area: Rect, state: State) {
        let visible = area.intersect(state.clip);
        // The default stands for areas that do not meet.
        if visible != Rect::default() {
            self.painted = self.painted.enclose(visible);
        }
    }

    /// Visits an element for a clip, where only its own clip matters, or to measure it.
    fn clipped(&mut self, target: Target<'a, '_>, mut state: State) -> Result<(), Cancelled> {
        let mut closers = Vec::new();
        if self.mode != Mode::Clip || self.clip(target, &mut state, &mut closers)? {
            self.content(target, state, 1.0)?;
        }
        self.close(closers);
        Ok(())
    }

    fn close(&mut self, closers: Vec<Event>) {
        for event in closers.into_iter().rev() {
            self.out.push(event);
        }
    }

    /// Draws an element with its opacity, blending, clip, mask, and filter.
    fn with_effects(&mut self, target: Target<'a, '_>, mut state: State) -> Result<(), Cancelled> {
        let own = &target.style.own;
        let mut alpha = own.opacity;
        if alpha <= 0.0 {
            return Ok(());
        }
        let mut closers = Vec::new();
        let needs_group = own.blend_mode != BlendMode::Normal
            || own.is_isolated
            || (alpha < 1.0 && !has_one_paint(target));
        if needs_group {
            self.begin_group(state.clip, own.blend_mode, alpha);
            closers.push(Event::EndGroup);
            alpha = 1.0;
        }
        if self.clip(target, &mut state, &mut closers)?
            && self.mask(target, &mut state, &mut closers)?
        {
            if own.filter.is_empty() {
                self.content(target, state, alpha)?;
            } else {
                self.filtered(target, state)?;
            }
        }
        self.close(closers);
        Ok(())
    }

    pub(super) fn begin_group(&mut self, area: Rect, blend_mode: BlendMode, alpha: f32) {
        self.out.push(Event::BeginGroup(Arc::new(Group {
            area,
            transform: Matrix::IDENTITY,
            space: None,
            isolated: true,
            knockout: false,
            blend_mode,
            alpha,
        })));
    }

    /// Clips to a path until `closers` run. Returns false if nothing is left.
    pub(super) fn clip_path(
        &mut self,
        path: Path,
        rule: FillRule,
        transform: Matrix,
        state: &mut State,
        closers: &mut Vec<Event>,
    ) -> bool {
        state.clip = state
            .clip
            .intersect(transform.transform_rect(path.bounds()));
        if state.clip.is_empty() {
            return false;
        }
        self.out.push(Event::ClipPath {
            path: Arc::new(path),
            rule,
            transform,
        });
        closers.push(Event::PopClip);
        true
    }

    /// Applies the property `clip-path`. Returns false if nothing can be seen.
    fn clip(
        &mut self,
        target: Target<'a, '_>,
        state: &mut State,
        closers: &mut Vec<Event>,
    ) -> Result<bool, Cancelled> {
        let Some(spec) = &target.style.own.clip_path else {
            return Ok(true);
        };
        self.apply_clip_spec(spec, target, state, closers)
    }

    fn apply_clip_spec(
        &mut self,
        spec: &ClipPath,
        target: Target<'a, '_>,
        state: &mut State,
        closers: &mut Vec<Event>,
    ) -> Result<bool, Cancelled> {
        match spec {
            ClipPath::Url(id) => match self.resource(id, "clipPath") {
                Some(clip) => self.clip_to(clip, target, state, closers),
                None => Ok(true),
            },
            ClipPath::Shape {
                shape,
                reference_box,
            } => {
                let ref_area = match reference_box {
                    ClipBox::ObjectBounds => self.bounds(target, state.viewport)?,
                    ClipBox::ViewBox => Rect::new(0.0, 0.0, state.viewport.0, state.viewport.1),
                };
                let Some((path, rule)) = shape.to_path(ref_area) else {
                    return Ok(false);
                };
                Ok(self.clip_path(path, rule, state.transform, state, closers))
            }
        }
    }

    fn clip_to(
        &mut self,
        clip: Node<'a>,
        target: Target<'a, '_>,
        state: &mut State,
        closers: &mut Vec<Event>,
    ) -> Result<bool, Cancelled> {
        if !self.enter()? {
            return Ok(true);
        }
        let result = self.in_resource(clip, |painter| {
            painter.clip_to_entered(clip, target, state, closers)
        });
        self.leave();
        result
    }

    fn clip_to_entered(
        &mut self,
        clip: Node<'a>,
        target: Target<'a, '_>,
        state: &mut State,
        closers: &mut Vec<Event>,
    ) -> Result<bool, Cancelled> {
        let clip_style = self.tree_style(clip);
        let mut inner = *state;
        if clip.attr("clipPathUnits") == Some("objectBoundingBox") {
            match unit_square(self.bounds(target, state.viewport)?) {
                Some(units) => inner.transform = units.concat(inner.transform),
                None => return Ok(false),
            }
        }
        inner.transform = own_transform(&clip_style, state.viewport).concat(inner.transform);
        if let Some(spec) = &clip_style.own.clip_path
            && !self.apply_clip_spec(spec, target, state, closers)?
        {
            return Ok(false);
        }
        let parts: Vec<(Node<'a>, Rc<Style>)> = clip
            .elements()
            .filter(|part| {
                is_svg(*part)
                    && conditions_hold(*part)
                    && (is_shape(part.local_name()) || matches!(part.local_name(), "text" | "use"))
            })
            .map(|part| (part, self.style(part, &clip_style)))
            .filter(|(_, style)| style.own.is_displayed)
            .collect();
        match parts.as_slice() {
            [] => Ok(false),
            [(part, style)] if is_shape(part.local_name()) && style.own.clip_path.is_none() => {
                let Some(outline) =
                    outline(*part, style, inner.viewport).filter(|_| style.is_visible)
                else {
                    return Ok(false);
                };
                let transform = own_transform(style, inner.viewport).concat(inner.transform);
                Ok(self.clip_path(outline.path, style.clip_rule, transform, state, closers))
            }
            parts => {
                // Several shapes that may overlap or cut each other are one clip only as a mask.
                self.out.push(Event::BeginMask(Arc::new(Mask {
                    area: state.clip,
                    transform: Matrix::IDENTITY,
                    kind: MaskKind::Alpha,
                    transfer: None,
                })));
                inner.clip = state.clip;
                let mode = std::mem::replace(&mut self.mode, Mode::Clip);
                for (part, _) in parts {
                    self.element(*part, &clip_style, inner, Role::Child)?;
                }
                self.mode = mode;
                self.out.push(Event::EndMask);
                closers.push(Event::PopClip);
                Ok(true)
            }
        }
    }

    /// Applies the property `mask`. Returns false if nothing can be seen.
    fn mask(
        &mut self,
        target: Target<'a, '_>,
        state: &mut State,
        closers: &mut Vec<Event>,
    ) -> Result<bool, Cancelled> {
        let Some(id) = &target.style.own.mask else {
            return Ok(true);
        };
        match self.resource(id, "mask") {
            Some(mask) => self.mask_with(mask, target, state, closers),
            None => Ok(true),
        }
    }

    fn mask_with(
        &mut self,
        mask: Node<'a>,
        target: Target<'a, '_>,
        state: &mut State,
        closers: &mut Vec<Event>,
    ) -> Result<bool, Cancelled> {
        if !self.enter()? {
            return Ok(true);
        }
        let result = self.in_resource(mask, |painter| {
            painter.mask_with_entered(mask, target, state, closers)
        });
        self.leave();
        result
    }

    fn mask_with_entered(
        &mut self,
        mask: Node<'a>,
        target: Target<'a, '_>,
        state: &mut State,
        closers: &mut Vec<Event>,
    ) -> Result<bool, Cancelled> {
        let mask_style = self.tree_style(mask);
        let has_box_area = mask.attr("maskUnits") != Some("userSpaceOnUse");
        let has_box_content = mask.attr("maskContentUnits") == Some("objectBoundingBox");
        let bounds = if has_box_area || has_box_content {
            self.bounds(target, state.viewport)?
        } else {
            Rect::INVALID
        };
        let mut inner = *state;
        if has_box_content {
            match unit_square(bounds) {
                Some(units) => inner.transform = units.concat(inner.transform),
                None => return Ok(false),
            }
        }
        let frame = has_box_area.then_some(bounds);
        let area = effect_area(mask, &mask_style, frame, state.viewport);
        let Some(area) = area else {
            return Ok(false);
        };
        state.clip = state.clip.intersect(state.transform.transform_rect(area));
        if state.clip.is_empty() {
            return Ok(false);
        }
        let kind = if mask_style.own.mask_uses_alpha {
            MaskKind::Alpha
        } else {
            MaskKind::Luminosity(Some(Backdrop {
                space: ColorSpace::device_rgb(),
                components: Arc::new([0.0; 3]),
            }))
        };
        self.out.push(Event::BeginMask(Arc::new(Mask {
            area,
            transform: state.transform,
            kind,
            transfer: None,
        })));
        // The mask can have a clip and a mask of its own, for the same element.
        let mut own = *state;
        let mut own_closers = Vec::new();
        let mut is_seen = true;
        if let Some(spec) = &mask_style.own.clip_path {
            is_seen = self.apply_clip_spec(spec, target, &mut own, &mut own_closers)?;
        }
        if let Some(id) = mask_style.own.mask.as_ref().filter(|_| is_seen)
            && let Some(outer) = self.resource(id, "mask")
        {
            is_seen = self.mask_with(outer, target, &mut own, &mut own_closers)?;
        }
        if is_seen {
            inner.clip = own.clip;
            self.children(mask, &mask_style, inner)?;
        }
        self.close(own_closers);
        self.out.push(Event::EndMask);
        closers.push(Event::PopClip);
        Ok(true)
    }

    /// Returns the area that an element covers in its own coordinates, without strokes, clips,
    /// and effects. It is invalid if the element is empty.
    pub(super) fn bounds(
        &mut self,
        target: Target<'a, '_>,
        viewport: (f32, f32),
    ) -> Result<Rect, Cancelled> {
        let state = State {
            transform: Matrix::IDENTITY,
            clip: Rect::INFINITE,
            viewport,
        };
        self.measure(|painter| painter.content(target, state, 1.0))
    }

    /// Returns the area of what a function would draw.
    pub(super) fn measure(
        &mut self,
        draw: impl FnOnce(&mut Self) -> Result<(), Cancelled>,
    ) -> Result<Rect, Cancelled> {
        let mode = std::mem::replace(&mut self.mode, Mode::Measure(Rect::INVALID));
        let result = draw(self);
        let measured = std::mem::replace(&mut self.mode, mode);
        result?;
        Ok(match measured {
            Mode::Measure(area) => area,
            Mode::Draw | Mode::Clip => Rect::INVALID,
        })
    }

    /// Draws what is inside an element. The caller has applied everything around it but `alpha`.
    pub(super) fn content(
        &mut self,
        target: Target<'a, '_>,
        state: State,
        alpha: f32,
    ) -> Result<(), Cancelled> {
        let Target { node, style, role } = target;
        match node.local_name() {
            "g" | "a" => self.children(node, style, state),
            "svg" => self.viewport(target, state),
            "symbol" if role != Role::Child => self.viewport(target, state),
            "switch" => {
                let chosen = node.elements().find(|child| {
                    is_svg(*child)
                        && conditions_hold(*child)
                        && child.local_name() != "foreignObject"
                });
                match chosen {
                    Some(child) => self.element(child, style, state, Role::Child),
                    None => Ok(()),
                }
            }
            "use" => self.instance(node, style, state),
            "text" => self.text(node, style, state),
            "image" => {
                self.image(node, style, state, alpha);
                Ok(())
            }
            "foreignObject" => {
                self.warn("unsupported: foreignObject");
                Ok(())
            }
            name if is_shape(name) => self.shape(node, style, state, alpha),
            // Definitions, descriptions, and elements of the future.
            _ => Ok(()),
        }
    }

    /// Draws an `svg` or `symbol` element, which has its own coordinates.
    fn viewport(&mut self, target: Target<'a, '_>, mut state: State) -> Result<(), Cancelled> {
        let Target { node, style, role } = target;
        let length = |name, axis| shapes::length(node, style, state.viewport, name, axis);
        let (x, y) = if Some(node) == self.root {
            (0.0, 0.0)
        } else {
            (
                length("x", Axis::Across).unwrap_or(0.0),
                length("y", Axis::Down).unwrap_or(0.0),
            )
        };
        let (width, height) = match role {
            Role::Instance(width, height) => (width, height),
            Role::Child => (None, None),
        };
        let width = width
            .or_else(|| length("width", Axis::Across))
            .unwrap_or(state.viewport.0);
        let height = height
            .or_else(|| length("height", Axis::Down))
            .unwrap_or(state.viewport.1);
        if !(width > 0.0 && height > 0.0) {
            return Ok(());
        }
        let area = Rect::new(x, y, x + width, y + height);
        let mut closers = Vec::new();
        let is_open = style.own.shows_overflow == Some(true) || self.mode != Mode::Draw;
        if !is_open {
            let transform = state.transform;
            let path = rect_path(area);
            if !self.clip_path(path, FillRule::NonZero, transform, &mut state, &mut closers) {
                return Ok(());
            }
        }
        let place = match view_box(node) {
            Some(own) => {
                state.viewport = (own.width(), own.height());
                Fit::read(node).matrix(own, area)
            }
            None => {
                state.viewport = (width, height);
                Matrix::translate(x, y)
            }
        };
        state.transform = place.concat(state.transform);
        self.children(node, style, state)?;
        self.close(closers);
        Ok(())
    }

    /// Draws the element that `use` refers to.
    fn instance(
        &mut self,
        node: Node<'a>,
        style: &Rc<Style>,
        mut state: State,
    ) -> Result<(), Cancelled> {
        let Some(used) = self.referenced(node) else {
            if let Some(address) = address(node) {
                self.warn(format!("use refers to {address}, which is not here"));
            }
            return Ok(());
        };
        if self.is_active(used) || used == node || ancestors(node).any(|outer| outer == used) {
            self.warn("use refers to itself");
            return Ok(());
        }
        let length = |name, axis| shapes::length(node, style, state.viewport, name, axis);
        let place = Matrix::translate(
            length("x", Axis::Across).unwrap_or(0.0),
            length("y", Axis::Down).unwrap_or(0.0),
        );
        let role = Role::Instance(length("width", Axis::Across), length("height", Axis::Down));
        state.transform = place.concat(state.transform);
        let context = self.context_of(style);
        let outer = self.context.replace(context);
        self.active.push(used.id());
        let result = self.element(used, style, state, role);
        self.active.pop();
        self.context = outer;
        result
    }

    /// Returns a style whose paints stand on their own, for use as [`Self::context`].
    pub(super) fn context_of(&self, style: &Rc<Style>) -> Rc<Style> {
        let refers = |paint: &PaintSource| {
            matches!(paint, PaintSource::ContextFill | PaintSource::ContextStroke)
        };
        if !refers(&style.fill) && !refers(&style.stroke) {
            return Rc::clone(style);
        }
        let resolved = |paint: &PaintSource| match (paint, &self.context) {
            (PaintSource::ContextFill, Some(context)) => context.fill.clone(),
            (PaintSource::ContextStroke, Some(context)) => context.stroke.clone(),
            (PaintSource::ContextFill | PaintSource::ContextStroke, None) => PaintSource::None,
            (paint, _) => paint.clone(),
        };
        Rc::new(Style {
            fill: resolved(&style.fill),
            stroke: resolved(&style.stroke),
            ..(**style).clone()
        })
    }

    fn image(&mut self, node: Node<'a>, style: &Style, mut state: State, alpha: f32) {
        let length = |name, axis| {
            shapes::length(node, style, state.viewport, name, axis).filter(|side| *side >= 0.0)
        };
        let position =
            |name, axis| shapes::length(node, style, state.viewport, name, axis).unwrap_or(0.0);
        let (x, y) = (position("x", Axis::Across), position("y", Axis::Down));
        let (width, height) = (length("width", Axis::Across), length("height", Axis::Down));
        let content = self.image_content(node);
        let natural = match &content {
            Some(Content::Picture(picture)) => picture.size(),
            Some(Content::Drawing { size, .. }) => *size,
            None => (0.0, 0.0),
        };
        let (width, height) = match (width, height) {
            (Some(width), Some(height)) => (width, height),
            (Some(width), None) => (width, width * natural.1 / natural.0.max(1.0)),
            (None, Some(height)) => (height * natural.0 / natural.1.max(1.0), height),
            (None, None) => natural,
        };
        let area = Rect::new(x, y, x + width, y + height);
        if let Mode::Measure(measured) = &mut self.mode {
            *measured = measured.enclose(state.transform.transform_rect(area));
            return;
        }
        let Some(content) = content else {
            return;
        };
        let is_drawn = style.is_visible && self.mode == Mode::Draw;
        if !is_drawn || area.is_empty() || !(natural.0 > 0.0 && natural.1 > 0.0) {
            return;
        }
        self.cover(state.transform.transform_rect(area), state);
        let own = Rect::new(0.0, 0.0, natural.0, natural.1);
        let fit = Fit::read(node);
        let mut closers = Vec::new();
        if matches!(fit, Fit::Keep { covers: true, .. }) {
            let (path, transform) = (rect_path(area), state.transform);
            if !self.clip_path(path, FillRule::NonZero, transform, &mut state, &mut closers) {
                return;
            }
        }
        let place = fit.matrix(own, area).concat(state.transform);
        match content {
            Content::Picture(picture) => {
                self.out
                    .push(picture.event(own, place, alpha, style.interpolation));
            }
            Content::Drawing {
                document,
                size,
                base,
                cost,
            } => {
                let options = SvgOptions {
                    size: None,
                    element: None,
                    transform: Matrix::scale(1.0 / PIXEL, 1.0 / PIXEL).concat(place),
                    base: base.to_string(),
                    color: [0.0; 3],
                    ..self.options.clone()
                };
                self.budget = self.budget.saturating_sub(cost);
                let mut budget = self.budget;
                let images = self.images.saturating_sub(1);
                let drawn = draw_nested(&document, &options, size, images, &mut budget);
                self.budget = budget;
                self.begin_group(state.clip, BlendMode::Normal, alpha);
                for event in drawn.list.events() {
                    self.out.push(event.clone());
                }
                self.out.push(Event::EndGroup);
            }
        }
        self.close(closers);
    }

    /// Resolves an `feImage` reference (either an internal `#id` element or an embedded/archive
    /// image) into a page-space [`DisplayList`] and optional raster `(Image, Matrix)`.
    pub(super) fn load_fe_image(
        &mut self,
        node: Node<'a>,
        style: &Style,
        prim_rect: Rect,
        prim_to_page: Matrix,
        clip_area: Rect,
        viewport: (f32, f32),
    ) -> Option<super::filter::FeImageData> {
        let raw_addr = address(node)?.trim();
        if raw_addr.is_empty() {
            return None;
        }
        if raw_addr.starts_with('#') {
            let target_node = self.referenced(node)?;
            if self.is_active(target_node) || ancestors(node).any(|outer| outer == target_node) {
                self.warn("feImage refers to an active element");
                return None;
            }
            let parent_style = target_node
                .parent()
                .filter(|p| p.is_element())
                .map(|p| self.tree_style(p))
                .unwrap_or_else(|| Rc::clone(&self.initial));
            let (role, transform) = if matches!(target_node.local_name(), "svg" | "symbol") {
                (
                    Role::Instance(Some(prim_rect.width()), Some(prim_rect.height())),
                    Matrix::translate(prim_rect.x0, prim_rect.y0).concat(prim_to_page),
                )
            } else {
                (Role::Child, prim_to_page)
            };
            let ref_state = State {
                transform,
                clip: clip_area,
                viewport,
            };
            let sub = DisplayList::builder(clip_area);
            let outer_out = std::mem::replace(&mut self.out, sub);
            let outer_mode = std::mem::replace(&mut self.mode, Mode::Draw);
            let res = self.in_resource(target_node, |painter| {
                painter.element(target_node, &parent_style, ref_state, role)
            });
            self.mode = outer_mode;
            let list = std::mem::replace(&mut self.out, outer_out).finish();
            if res.is_err() {
                return None;
            }
            return Some((Arc::new(list), None));
        }

        let content = self.image_content(node)?;
        let natural = match &content {
            Content::Picture(picture) => picture.size(),
            Content::Drawing { size, .. } => *size,
        };
        if prim_rect.is_empty() || !(natural.0 > 0.0 && natural.1 > 0.0) {
            return None;
        }
        let own = Rect::new(0.0, 0.0, natural.0, natural.1);
        let fit = Fit::read(node);
        let place = fit.matrix(own, prim_rect).concat(prim_to_page);
        let mut sub = DisplayList::builder(clip_area);
        let needs_slice_clip = matches!(fit, Fit::Keep { covers: true, .. });
        if needs_slice_clip {
            sub.push(Event::ClipPath {
                path: Arc::new(rect_path(prim_to_page.transform_rect(prim_rect))),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
            });
        }
        let mut raster_pair = None;
        match content {
            Content::Picture(picture) => {
                let ev = picture.event(own, place, 1.0, style.interpolation);
                if let Event::FillImage {
                    image, transform, ..
                } = &ev
                {
                    raster_pair = Some((image.clone(), *transform));
                }
                sub.push(ev);
            }
            Content::Drawing {
                document,
                size,
                base,
                cost,
            } => {
                let options = SvgOptions {
                    size: None,
                    element: None,
                    transform: Matrix::scale(1.0 / PIXEL, 1.0 / PIXEL).concat(place),
                    base: base.to_string(),
                    color: [0.0; 3],
                    ..self.options.clone()
                };
                self.budget = self.budget.saturating_sub(cost);
                let mut budget = self.budget;
                let images = self.images.saturating_sub(1);
                let drawn = draw_nested(&document, &options, size, images, &mut budget);
                self.budget = budget;
                for event in drawn.list.events() {
                    sub.push(event.clone());
                }
            }
        }
        if needs_slice_clip {
            sub.push(Event::PopClip);
        }
        Some((Arc::new(sub.finish()), raster_pair))
    }

    /// Loads the contents of an `image` element, once for each address.
    fn image_content(&mut self, node: Node<'a>) -> Option<Content> {
        let address = address(node)?.trim();
        if address.is_empty() {
            return None;
        }
        if let Some(known) = self.contents.get(address) {
            return known.clone();
        }
        let content = self.read(address).and_then(|data| {
            let is_drawing = crate::fixed::is_gzip(&data)
                || DocumentFormat::detect(&data, None) == Some(DocumentFormat::Svg);
            if !is_drawing {
                return match Picture::load(Arc::from(data), 0, None, &self.options.diagnostics) {
                    Ok(picture) => Some(Content::Picture(picture)),
                    Err(error) => {
                        self.warn(format!("unreadable image: {error}"));
                        None
                    }
                };
            }
            if self.images == 0 {
                self.warn("too many drawings inside each other");
                return None;
            }
            match parse(&data, self.options.limits.max_decoded_stream) {
                Ok(document) => Some(Content::Drawing {
                    size: super::pixel_size(
                        &document,
                        &SvgOptions {
                            size: None,
                            ..self.options.clone()
                        },
                    ),
                    document: Rc::new(document),
                    base: uri::resolve(&self.options.base, address)
                        .unwrap_or_default()
                        .into(),
                    cost: data.len() / 256 + 1,
                }),
                Err(error) => {
                    self.warn(format!("unreadable drawing: {error}"));
                    None
                }
            }
        });
        self.contents.insert(address.to_owned(), content.clone());
        content
    }

    /// Reads a file that the drawing refers to.
    pub(super) fn read(&mut self, address: &str) -> Option<Vec<u8>> {
        if let Some(data) = uri::data_uri(address) {
            return Some(data);
        }
        let limit = self.options.limits.max_decoded_stream;
        let data = uri::resolve(&self.options.base, address).and_then(|path| {
            match self.options.resources.as_ref()?.read(&path, limit) {
                Ok(data) => Some(data),
                Err(error) => error.into_partial().filter(|data| !data.is_empty()),
            }
        });
        if data.is_none() {
            let shown: String = address.chars().take(200).collect();
            self.warn(format!("missing file: {shown}"));
        }
        data
    }
}

/// Whether an element paints only once, so that its paint can have its opacity.
fn has_one_paint(target: Target<'_, '_>) -> bool {
    let Target { node, style, .. } = target;
    let has_no_markers = style.markers.iter().all(Option::is_none);
    let has_no_filter = style.own.filter.is_empty();
    let is_single = match node.local_name() {
        "image" => true,
        name if is_shape(name) => {
            has_no_markers && (style.fill == PaintSource::None || style.stroke == PaintSource::None)
        }
        _ => false,
    };
    is_single && has_no_filter
}

/// Lists the elements around a node, from the inside.
fn ancestors(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(node.parent(), |node| node.parent())
}

/// Whether an element belongs to SVG; files often forget to say so.
pub(super) fn is_svg(node: Node<'_>) -> bool {
    node.is_element()
        && node
            .namespace()
            .is_none_or(|name| name.is_empty() || name == SVG)
}

/// Returns the address in `href`, with or without its old namespace.
pub(super) fn address(node: Node<'_>) -> Option<&str> {
    node.attr("href")
        .or_else(|| node.attr_ns(XLINK, "href"))
        .or_else(|| node.attr("xlink:href"))
}

/// Checks the attributes that choose between alternatives.
///
/// shortcut: the reader is taken to speak English; add an option once a program knows better.
fn conditions_hold(node: Node<'_>) -> bool {
    let speaks = |languages: &str| {
        languages.split(',').any(|language| {
            let language = language.trim().split('-').next().unwrap_or_default();
            language.eq_ignore_ascii_case("en")
        })
    };
    // No extensions are known, so asking for any fails.
    node.attr("requiredExtensions").is_none() && node.attr("systemLanguage").is_none_or(speaks)
}

/// Returns the transform of an element around its origin.
pub(super) fn own_transform(style: &Style, viewport: (f32, f32)) -> Matrix {
    let Some((x, y)) = style.own.transform_origin else {
        return style.own.transform;
    };
    let origin = Point::new(x.resolve(viewport.0), y.resolve(viewport.1));
    Matrix::translate(-origin.x, -origin.y)
        .concat(style.own.transform)
        .concat(Matrix::translate(origin.x, origin.y))
}

/// Returns the matrix that maps the unit square to an area, or `None` if that has no size.
pub(super) fn unit_square(area: Rect) -> Option<Matrix> {
    (!area.is_empty()).then(|| Matrix::new(area.width(), 0.0, 0.0, area.height(), area.x0, area.y0))
}

/// Reads `x`, `y`, `width`, and `height`, which are parts of `frame` if there is one.
///
/// Returns `None` if the area has no size.
pub(super) fn region<'a>(
    attribute: impl Fn(&str) -> Option<&'a str>,
    style: &Style,
    frame: Option<Rect>,
    viewport: (f32, f32),
    defaults: [f32; 4],
) -> Option<Rect> {
    let value = |name: &str, axis: Axis, default: f32| {
        let length = style
            .geometry(name)
            .or_else(|| Length::parse(attribute(name)?, style.font_size))
            .unwrap_or(Length::Part(default));
        length.resolve(if frame.is_some() {
            1.0
        } else {
            axis.whole(viewport)
        })
    };
    let [left, top, wide, high] = defaults;
    let (x, y) = (value("x", Axis::Across, left), value("y", Axis::Down, top));
    let width = value("width", Axis::Across, wide);
    let height = value("height", Axis::Down, high);
    if !(width > 0.0 && height > 0.0) {
        return None;
    }
    let area = Rect::new(x, y, x + width, y + height);
    match frame {
        Some(frame) => Some(unit_square(frame)?.transform_rect(area)),
        None => Some(area),
    }
}

/// Reads the area of a mask or filter, which reaches a little beyond the element by default.
pub(super) fn effect_area(
    node: Node<'_>,
    style: &Style,
    frame: Option<Rect>,
    viewport: (f32, f32),
) -> Option<Rect> {
    region(
        |name| node.attr(name),
        style,
        frame,
        viewport,
        [-0.1, -0.1, 1.2, 1.2],
    )
}
