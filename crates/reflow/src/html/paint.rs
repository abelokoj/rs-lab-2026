//! Drawing the part of a strip that is on a page.
//!
//! Positions are kept in the coordinates of the text, where `x` runs along the lines. Boxes are
//! turned to the sides of the page just before they are drawn, so that images and borders in
//! vertical text look as the style says.

mod decor;
mod gradient;

use std::sync::Arc;

use rupdf_core::{CancelToken, Matrix, Path, Point, Quad, Rect};
use rupdf_display::{
    BlendMode, DisplayList, DisplayListBuilder, Event, FillRule, Group, Interpolation, LineJoin,
    MetatextKind, Paint, StrokeStyle, StructureRole, Text, TextFont, TextSpan,
};
use rupdf_font::Font;

use super::css::{
    DecorationLines, DecorationStyle, EmptyCells, Float, ImageRendering, ObjectFit, Overflow,
    Position, Rgba, Sides, Style, TransformStep, WritingMode,
};
use super::dom::{Dom, NodeId};
use super::layout::{Columns, Fragment, FragmentKind, InlineBox, LineContent, Placed, TextRun};
use super::math::{MathItem, MathLayout};
use super::pages::{Slice, Window};
use super::resource::{Graphic, Resources};

/// Farthest that a clip along the lines reaches.
const FAR: f32 = 100_000.0;

/// Most ancestors of a text that are looked at for its meaning.
const MAX_ANCESTORS: usize = 512;

/// What is on a page.
#[derive(Debug)]
pub(super) struct Painted {
    pub(super) list: DisplayList,
    /// The areas of each `a` element.
    pub(super) links: Vec<(NodeId, Vec<Quad>)>,
}

/// Where a fragment is drawn.
#[derive(Debug, Clone, Copy)]
pub(super) struct View {
    /// Maps the coordinates of boxes to the page.
    pub(super) page: Matrix,
    pub(super) mode: WritingMode,
    /// The part of the strip that is shown.
    pub(super) window: Window,
    /// Content below this is cut off by a box around it.
    clip: f32,
}

impl View {
    /// Creates a view of a box whose content is in `area`.
    pub(super) fn new(mode: WritingMode, area: Rect, page: Matrix) -> Self {
        let corner = match mode {
            WritingMode::VerticalRl => (area.x1, area.y0),
            _ => (area.x0, area.y0),
        };
        Self {
            page: Matrix::translate(corner.0, corner.1).concat(page),
            mode,
            window: Window::whole(),
            clip: f32::INFINITY,
        }
    }

    /// Turns an area along the lines into one along the sides of the page.
    fn turned(&self, area: Rect) -> Rect {
        let Rect { x0, y0, x1, y1 } = area;
        match self.mode {
            WritingMode::Horizontal => area,
            WritingMode::VerticalRl => Rect::new(-y1, x0, -y0, x1),
            WritingMode::VerticalLr => Rect::new(y0, x0, y1, x1),
        }
    }

    /// Returns the matrix for text in a line between two heights.
    fn line(&self, top: f32, bottom: f32) -> Matrix {
        match self.mode {
            WritingMode::Horizontal => Matrix::IDENTITY,
            WritingMode::VerticalRl => Matrix::new(0.0, 1.0, -1.0, 0.0, 0.0, 0.0),
            // The letters lean to the right, also where lines pile up to the right.
            WritingMode::VerticalLr => Matrix::new(0.0, 1.0, -1.0, 0.0, top + bottom, 0.0),
        }
    }

    fn shows(&self, top: f32, bottom: f32) -> bool {
        top < self.clip && self.window.shows(top, bottom.min(self.clip))
    }
}

/// What an element means for readers.
#[derive(Debug, Default)]
struct Meaning {
    /// Elements around it that have a role, from the outside in.
    path: Vec<(NodeId, StructureRole)>,
    link: Option<NodeId>,
}

/// A box that is drawn above or below the content around it.
struct Layer<'f> {
    fragment: &'f Fragment,
    x: f32,
    y: f32,
    view: View,
}

impl Layer<'_> {
    fn order(&self) -> (i32, Option<NodeId>) {
        (self.fragment.style.z_index.unwrap_or(0), self.fragment.node)
    }
}

/// Draws fragments onto one page.
pub(super) struct Painter<'p> {
    out: DisplayListBuilder,
    /// Area of the page.
    bounds: Rect,
    dom: &'p Dom,
    resources: &'p Resources,
    cancel: &'p CancelToken,
    /// The element whose background covers the page.
    canvas: Option<NodeId>,
    steps: usize,
    links: Vec<(NodeId, Vec<Quad>)>,
    /// Structure elements that are open.
    open: Vec<NodeId>,
    known: (Option<NodeId>, Arc<Meaning>),
    /// Whether what is drawn has no meaning, such as a header that was shown before.
    is_artifact: bool,
    /// Whether text is drawn as the shape for a background.
    is_mask: bool,
}

impl<'p> Painter<'p> {
    pub(super) fn new(
        bounds: Rect,
        dom: &'p Dom,
        resources: &'p Resources,
        cancel: &'p CancelToken,
    ) -> Self {
        Self {
            out: DisplayList::builder(bounds),
            bounds,
            dom,
            resources,
            cancel,
            canvas: None,
            steps: 0,
            links: Vec::new(),
            open: Vec::new(),
            known: (None, Arc::default()),
            is_artifact: false,
            is_mask: false,
        }
    }

    pub(super) fn finish(mut self) -> Painted {
        self.close_structure();
        Painted {
            list: self.out.finish(),
            links: self.links,
        }
    }

    /// Fills the page with the background of the root element or the body.
    pub(super) fn canvas(&mut self, style: &Arc<Style>, node: Option<NodeId>) {
        self.canvas = node;
        let none = Sides::default();
        self.backgrounds(style, self.bounds, &none, &none, Matrix::IDENTITY);
    }

    /// Draws a box that is not in the strip. It is an artifact if it is not part of the text, such
    /// as one in the margin of a page.
    pub(super) fn fixed(
        &mut self,
        fragment: &Fragment,
        x: f32,
        y: f32,
        view: View,
        is_artifact: bool,
    ) {
        if is_artifact {
            self.begin_artifact();
        }
        self.layer(fragment, x, y, view, true);
        if is_artifact {
            self.end_artifact();
        }
    }

    /// Draws the background and border of the page box or a margin box.
    pub(super) fn page_box(
        &mut self,
        style: &Arc<Style>,
        area: Rect,
        border: &Sides<f32>,
        padding: &Sides<f32>,
    ) {
        self.decorate(style, area, border, padding, Matrix::IDENTITY);
    }

    /// Draws the thin separator rule above bottom-of-page footnotes.
    pub(super) fn footnote_rule(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        thickness: f32,
        color: Rgba,
        view: View,
    ) {
        let area = view.turned(Rect::new(x, y, x + width, y + thickness));
        self.begin_artifact();
        self.rule(area, super::css::BorderStyle::Solid, color, view.page);
        self.end_artifact();
    }

    fn begin_artifact(&mut self) {
        self.close_structure();
        self.out.push(Event::BeginStructure {
            role: Some(StructureRole::Artifact),
            name: Arc::from(StructureRole::Artifact.name()),
            index: 0,
        });
        self.is_artifact = true;
    }

    fn end_artifact(&mut self) {
        self.is_artifact = false;
        self.out.push(Event::EndStructure);
    }

    /// Draws a slice of a strip with its top left corner at the given place.
    pub(super) fn slice(&mut self, strip: &Fragment, slice: &Slice, x: f32, y: f32, view: View) {
        if let Some(header) = slice.header {
            let was_artifact = self.is_artifact;
            if !was_artifact {
                self.begin_artifact();
            }
            self.window(strip, header, x, y, view);
            if !was_artifact {
                self.end_artifact();
            }
        }
        self.window(strip, slice.main, x, y, view);
    }

    fn window(&mut self, strip: &Fragment, window: Window, x: f32, y: f32, view: View) {
        let top = y + window.offset - window.top;
        let view = View {
            window: window.moved(top),
            clip: f32::INFINITY,
            ..view
        };
        self.layer(strip, x, top, view, true);
    }

    fn is_stopped(&mut self) -> bool {
        self.steps += 1;
        self.steps.is_multiple_of(256) && self.cancel.is_cancelled()
    }

    /// Whether any of a fragment can be in the window.
    fn is_near(fragment: &Fragment, y: f32, view: &View) -> bool {
        let (top, bottom) = fragment.extent();
        y + top <= view.window.bottom && y + bottom >= view.window.top && y + top <= view.clip
    }

    /// Draws a fragment with everything in it. `is_context` is false if the positioned boxes
    /// inside are drawn with those around it.
    fn layer(&mut self, fragment: &Fragment, x: f32, y: f32, mut view: View, is_context: bool) {
        if self.is_stopped() || !Self::is_near(fragment, y, &view) {
            return;
        }
        let style = &fragment.style;
        let area = view.turned(Rect::new(x, y, x + fragment.width, y + fragment.height));
        if !style.transform.is_empty() {
            let matrix = transform(style, area);
            if !matrix.is_finite() {
                return;
            }
            view.page = matrix.concat(view.page);
        }
        let has_group = style.opacity < 1.0 || style.blend_mode != BlendMode::Normal;
        if has_group {
            if style.opacity <= 0.0 {
                return;
            }
            self.close_structure();
            self.out.push(Event::BeginGroup(Arc::new(Group {
                area: self.bounds,
                transform: Matrix::IDENTITY,
                space: None,
                isolated: true,
                knockout: false,
                blend_mode: style.blend_mode,
                alpha: style.opacity,
            })));
        }
        self.own_box(fragment, x, y, view);
        let is_clipped = style.overflow == Overflow::Hidden;
        if is_clipped {
            let physical = physical(style, view.mode);
            let border = fragment.border.turned_back(view.mode);
            let path = decor::rounded(area, &decor::radii(&physical, area), &border);
            self.clip(path, view.page);
            view.clip = view.clip.min(y + fragment.height);
        }
        let mut layers = Vec::new();
        if is_context {
            collect_layers(fragment, x, y, view, &mut layers);
            layers.sort_by_key(Layer::order);
        }
        let above = layers.partition_point(|layer| layer.order().0 < 0);
        let (below, above) = layers.split_at(above);
        for layer in below {
            self.positioned(layer);
        }
        self.blocks(fragment, x, y, view);
        self.floats(fragment, x, y, view);
        self.content(fragment, x, y, view);
        for layer in above {
            self.positioned(layer);
        }
        if is_clipped {
            self.unclip();
        }
        if has_group {
            self.close_structure();
            self.out.push(Event::EndGroup);
        }
    }

    fn positioned(&mut self, layer: &Layer<'_>) {
        let style = &layer.fragment.style;
        let is_context = style.is_stacking_context() || style.overflow == Overflow::Hidden;
        self.layer(layer.fragment, layer.x, layer.y, layer.view, is_context);
    }

    /// Draws the background and border of a box.
    fn own_box(&mut self, fragment: &Fragment, x: f32, y: f32, view: View) {
        let (top, bottom) = (y, y + fragment.height);
        let is_plain = matches!(fragment.kind, FragmentKind::Line(_));
        if is_plain || !fragment.style.is_visible() || !view.window.touches(top, bottom) {
            return;
        }
        if self.canvas.is_some() && fragment.node == self.canvas {
            return;
        }
        let is_unit = matches!(
            fragment.kind,
            FragmentKind::Replaced { .. }
                | FragmentKind::Math(_)
                | FragmentKind::Columns(_)
                | FragmentKind::Turned(_)
        );
        if is_unit && !view.shows(top, bottom) {
            return;
        }
        if !decor::has_decoration(&fragment.style, &fragment.border) {
            return;
        }
        let style = physical(&fragment.style, view.mode);
        let border = fragment.border.turned_back(view.mode);
        let padding = fragment.padding.turned_back(view.mode);
        let area = view.turned(Rect::new(x, y, x + fragment.width, y + fragment.height));
        let is_cut = if is_unit {
            view.window.cuts(top, bottom)
        } else {
            view.window.is_cut(top, bottom)
        };
        if is_cut {
            self.clip_window(&view, 0.0);
        }
        if style.clips_background_to_text() && !self.is_mask {
            // The text is the shape through which the background shows.
            self.close_structure();
            self.out
                .push(Event::BeginMask(Arc::new(rupdf_display::Mask {
                    area: self.bounds,
                    transform: Matrix::IDENTITY,
                    kind: rupdf_display::MaskKind::Alpha,
                    transfer: None,
                })));
            self.is_mask = true;
            self.content(fragment, x, y, view);
            self.is_mask = false;
            self.close_structure();
            self.out.push(Event::EndMask);
            self.backgrounds(&style, area, &border, &padding, view.page);
            self.out.push(Event::PopClip);
        }
        self.decorate(&style, area, &border, &padding, view.page);
        if is_cut {
            self.unclip();
        }
    }

    /// Draws the backgrounds and borders of the blocks inside a fragment.
    fn blocks(&mut self, fragment: &Fragment, x: f32, y: f32, view: View) {
        match &fragment.kind {
            FragmentKind::Flow | FragmentKind::Items => {
                for child in &fragment.children {
                    self.block(fragment, child, x, y, view);
                }
            }
            FragmentKind::Table(parts) => {
                for band in &parts.bands {
                    self.own_box(&band.fragment, x + band.x, y + band.y, view);
                }
                for child in &fragment.children {
                    let cell = &child.fragment;
                    let is_hidden = cell.style.empty_cells == EmptyCells::Hide
                        && cell.children.is_empty()
                        && parts.borders.is_empty();
                    if !is_hidden {
                        self.block(fragment, child, x, y, view);
                    }
                }
                if parts.borders.is_empty() || !fragment.style.is_visible() {
                    return;
                }
                let (top, bottom) = (y, y + fragment.height);
                let widest = parts
                    .borders
                    .iter()
                    .map(|line| line.width)
                    .fold(0.0, f32::max);
                let is_cut = view.window.is_cut(top, bottom);
                if is_cut {
                    self.clip_window(&view, widest / 2.0);
                }
                for line in &parts.borders {
                    let half = line.width / 2.0;
                    let area = Rect::new(
                        x + line.from.0.min(line.to.0) - half,
                        y + line.from.1.min(line.to.1) - half,
                        x + line.from.0.max(line.to.0) + half,
                        y + line.from.1.max(line.to.1) + half,
                    );
                    if view.window.touches(area.y0, area.y1) {
                        self.rule(view.turned(area), line.style, line.color, view.page);
                    }
                }
                if is_cut {
                    self.unclip();
                }
            }
            _ => {}
        }
    }

    fn block(&mut self, parent: &Fragment, child: &Placed, x: f32, y: f32, view: View) {
        let inner = &child.fragment;
        let (x, y) = (x + child.x, y + child.y);
        if is_layer(inner) || is_atomic(parent, inner) || !Self::is_near(inner, y, &view) {
            return;
        }
        if self.is_stopped() {
            return;
        }
        self.own_box(inner, x, y, view);
        self.blocks(inner, x, y, view);
    }

    fn floats(&mut self, fragment: &Fragment, x: f32, y: f32, view: View) {
        if !matches!(
            fragment.kind,
            FragmentKind::Flow | FragmentKind::Items | FragmentKind::Table(_)
        ) {
            return;
        }
        for child in &fragment.children {
            let inner = &child.fragment;
            let (x, y) = (x + child.x, y + child.y);
            if is_layer(inner) || !Self::is_near(inner, y, &view) {
                continue;
            }
            if inner.style.float != Float::None {
                self.layer(inner, x, y, view, true);
            } else if !is_atomic(fragment, inner) {
                self.floats(inner, x, y, view);
            }
        }
    }

    /// Draws the lines and images in a fragment.
    fn content(&mut self, fragment: &Fragment, x: f32, y: f32, view: View) {
        let (top, bottom) = (y, y + fragment.height);
        match &fragment.kind {
            FragmentKind::Flow | FragmentKind::Items | FragmentKind::Table(_) => {
                for child in &fragment.children {
                    let inner = &child.fragment;
                    let (x, y) = (x + child.x, y + child.y);
                    if is_layer(inner)
                        || inner.style.float != Float::None
                        || !Self::is_near(inner, y, &view)
                    {
                        continue;
                    }
                    if self.is_stopped() {
                        return;
                    }
                    if is_atomic(fragment, inner) {
                        self.layer(inner, x, y, view, true);
                    } else {
                        self.content(inner, x, y, view);
                    }
                }
                return;
            }
            _ if !view.shows(top, bottom) => return,
            _ => {}
        }
        let is_cut = view.window.cuts(top, bottom);
        let inner_view = unit_view(view, top, bottom);
        if is_cut {
            self.clip_window(&view, 0.0);
        }
        let edges = fragment.border.plus(&fragment.padding);
        let inner = Rect::new(
            x + edges.left,
            y + edges.top,
            x + fragment.width - edges.right,
            y + fragment.height - edges.bottom,
        );
        match &fragment.kind {
            FragmentKind::Line(line) => self.line(fragment, line, x, y, inner_view),
            FragmentKind::Replaced { graphic, alternate } => {
                if fragment.style.is_visible() {
                    let area = view.turned(inner);
                    self.image(fragment, graphic.as_deref(), alternate.as_ref(), area, view);
                }
            }
            FragmentKind::Math(math) => {
                let matrix = view.line(inner.y0, inner.y1).concat(view.page);
                self.enter(fragment.node);
                self.math(math, inner.x0, inner.y0 + math.ascent, matrix);
            }
            FragmentKind::Columns(columns) => {
                self.columns(fragment, columns, inner, inner_view);
            }
            FragmentKind::Turned(child) => {
                let own = View::new(child.style.writing_mode, view.turned(inner), view.page);
                self.layer(child, 0.0, 0.0, own, true);
            }
            FragmentKind::Flow | FragmentKind::Items | FragmentKind::Table(_) => {}
        }
        if is_cut {
            self.unclip();
        }
    }

    fn columns(&mut self, fragment: &Fragment, columns: &Columns, area: Rect, view: View) {
        for (x, slice) in &columns.slices {
            self.slice(&columns.strip, slice, area.x0 + x, area.y0, view);
        }
        let style = &fragment.style;
        if !style.column_rule_style.is_visible() || style.column_rule_width <= 0.0 {
            return;
        }
        let mut starts: Vec<f32> = columns.slices.iter().map(|(x, _)| *x).collect();
        starts.sort_by(f32::total_cmp);
        let color = style.column_rule_color.or_current(style.color);
        for &start in starts.iter().skip(1) {
            let middle = area.x0 + start - columns.gap / 2.0;
            let half = style.column_rule_width / 2.0;
            let rule = Rect::new(middle - half, area.y0, middle + half, area.y1);
            self.rule(view.turned(rule), style.column_rule_style, color, view.page);
        }
    }

    fn image(
        &mut self,
        fragment: &Fragment,
        graphic: Option<&Graphic>,
        alternate: Option<&Arc<str>>,
        area: Rect,
        view: View,
    ) {
        let style = &fragment.style;
        self.enter(fragment.node);
        self.link(area, view.page);
        let Some(graphic) = graphic else {
            return;
        };
        if self.is_mask || !(area.width() > 0.0 && area.height() > 0.0) {
            return;
        }
        let natural = graphic.natural_size();
        let whole = (area.width(), area.height());
        let ratio = natural.ratio.unwrap_or(whole.0 / whole.1);
        let own = (
            natural.width.unwrap_or(whole.0),
            natural.height.unwrap_or(whole.1),
        );
        let contained = (whole.0.min(whole.1 * ratio), whole.1.min(whole.0 / ratio));
        let size = match style.object_fit {
            ObjectFit::Fill => whole,
            ObjectFit::Contain => contained,
            ObjectFit::Cover => (whole.0.max(whole.1 * ratio), whole.1.max(whole.0 / ratio)),
            ObjectFit::None => own,
            ObjectFit::ScaleDown if own.0 < contained.0 => own,
            ObjectFit::ScaleDown => contained,
        };
        let x = area.x0 + style.object_position.0.resolve(whole.0 - size.0);
        let y = area.y0 + style.object_position.1.resolve(whole.1 - size.1);
        let place = Rect::new(x, y, x + size.0, y + size.1);
        let is_cut = size.0 > whole.0 + 0.01 || size.1 > whole.1 + 0.01;
        if is_cut {
            self.clip(rect_path(area), view.page);
        }
        let alternate = alternate.filter(|text| !text.is_empty() && !is_cut);
        if let Some(text) = alternate {
            self.out.push(Event::BeginMetatext {
                kind: MetatextKind::Alternate,
                text: Arc::clone(text),
            });
        }
        graphic.draw(&mut self.out, place, view.page, interpolation(style));
        if alternate.is_some() {
            self.out.push(Event::EndMetatext);
        }
        if is_cut {
            self.unclip();
        }
    }

    /// Draws the content of a line whose top left corner is at the given place.
    fn line(&mut self, fragment: &Fragment, line: &LineContent, x: f32, y: f32, view: View) {
        let (top, bottom) = (y, y + fragment.height);
        let turn = view.line(top, bottom);
        for own in &line.boxes {
            self.inline_box(own, x, y, turn, view);
        }
        for run in &line.runs {
            self.run(run, line, x, y, turn, view);
        }
        for child in &fragment.children {
            let inner = &child.fragment;
            if !is_layer(inner) {
                let own_y = line_child_y(fragment, child, y, &view);
                self.layer(inner, x + child.x, own_y, view, true);
            }
        }
    }

    fn inline_box(&mut self, own: &InlineBox, x: f32, y: f32, turn: Matrix, view: View) {
        if !own.style.is_visible() || !decor::has_decoration(&own.style, &own.style.border_width) {
            return;
        }
        let keep = |sides: Sides<f32>| Sides {
            left: if own.has_left { sides.left } else { 0.0 },
            right: if own.has_right { sides.right } else { 0.0 },
            ..sides
        };
        let border = keep(own.style.border_width).turned_back(view.mode);
        let padding = keep(own.style.padding.map(|side| side.resolve(0.0)));
        let padding = padding.turned_back(view.mode);
        let (x, y) = (x + own.x, y + own.y);
        let area = turn.transform_rect(Rect::new(x, y, x + own.width, y + own.height));
        let style = physical(&own.style, view.mode);
        self.decorate(&style, area, &border, &padding, view.page);
    }

    fn run(&mut self, run: &TextRun, line: &LineContent, x: f32, y: f32, turn: Matrix, view: View) {
        let style = &run.style;
        if !style.is_visible() || run.glyphs.is_empty() {
            return;
        }
        let (x, baseline) = (x + run.x, y + run.baseline);
        let size = style.font_size;
        let matrix = turn.concat(view.page);
        self.enter(run.node);
        let area = Rect::new(
            x,
            baseline - run.font.ascent() * size,
            x + run.width,
            baseline - run.font.descent() * size,
        );
        self.link(area, matrix);

        let has_own_lines = style.decoration_line != DecorationLines::default();
        let line_baseline = if has_own_lines {
            baseline
        } else {
            y + run.line_baseline
        };
        if !self.is_mask {
            self.text_lines(run, x, line_baseline, matrix, false);
        }
        let middle = baseline - (run.font.ascent() + run.font.descent()) / 2.0 * size;
        let glyphs = run.glyphs.iter().map(|glyph| {
            let text = if run.is_hyphen {
                "-"
            } else {
                let (start, end) = glyph.text;
                line.text.get(start as usize..end as usize).unwrap_or("")
            };
            let origin = if run.is_upright {
                Point::new(x + glyph.x, middle - glyph.y)
            } else {
                Point::new(x + glyph.x, baseline + glyph.y)
            };
            (glyph, origin, text)
        });
        let mut text = Text::default();
        let mut scale = f32::NAN;
        for (glyph, origin, content) in glyphs {
            if scale.to_bits() != glyph.scale.to_bits() {
                scale = glyph.scale;
                let own = size * scale;
                let (em, mode) = if run.is_upright {
                    (
                        Matrix::new(0.0, -own, -own, 0.0, 0.0, 0.0),
                        rupdf_font::WritingMode::Vertical,
                    )
                } else {
                    (
                        Matrix::scale(own, -own),
                        rupdf_font::WritingMode::Horizontal,
                    )
                };
                let mut span = TextSpan::new(TextFont::Font(run.font.clone()), em, mode);
                span.bidi_level = run.level;
                span.language.clone_from(&style.language);
                text.spans.push(span);
            }
            if let Some(span) = text.spans.last_mut() {
                let code = content.chars().next().map_or(0, u32::from);
                let advance = if size * scale > 0.0 {
                    glyph.advance / (size * scale)
                } else {
                    0.0
                };
                span.push(Some(glyph.glyph), origin, advance, code, content);
            }
        }
        if run.is_hyphen {
            self.out.push(Event::BeginMetatext {
                kind: MetatextKind::ActualText,
                text: Arc::from("\u{ad}"),
            });
        }
        self.text(&Arc::new(text), style, turn, view.page);
        if run.is_hyphen {
            self.out.push(Event::EndMetatext);
        }
        if !self.is_mask {
            self.text_lines(run, x, line_baseline, matrix, true);
        }
    }

    /// Draws text with its shadows.
    fn text(&mut self, text: &Arc<Text>, style: &Style, turn: Matrix, page: Matrix) {
        let transform = turn.concat(page);
        let stroke = (style.text_stroke_width > 0.0).then(|| {
            Arc::new(StrokeStyle {
                width: style.text_stroke_width,
                ..StrokeStyle::default()
            })
        });
        if self.is_mask {
            self.out.push(Event::FillText {
                text: Arc::clone(text),
                transform,
                paint: Paint::gray(0.0),
            });
            if let Some(stroke) = stroke {
                self.out.push(Event::StrokeText {
                    text: Arc::clone(text),
                    style: stroke,
                    transform,
                    paint: Paint::gray(0.0),
                });
            }
            return;
        }
        for shadow in style.text_shadow.iter().rev() {
            let color = shadow.color.or_current(style.color);
            if color.alpha <= 0.0 {
                continue;
            }
            // shortcut: a blurred shadow is a ring of faint copies. Use a blur in the renderer
            // once the display list has one.
            let (copies, alpha) = if shadow.blur > 0.0 {
                (8_u8, color.alpha / 5.0)
            } else {
                (1, color.alpha)
            };
            for copy in 0..copies {
                let angle = f32::from(copy) * std::f32::consts::FRAC_PI_4;
                let (sin, cos) = angle.sin_cos();
                let radius = shadow.blur / 3.0;
                let shift = Matrix::translate(
                    shadow.offset.0 + radius * cos,
                    shadow.offset.1 + radius * sin,
                );
                self.out.push(Event::FillText {
                    text: Arc::clone(text),
                    transform: turn.concat(shift).concat(page),
                    paint: paint(Rgba { alpha, ..color }),
                });
            }
        }
        let fill_color = style.text_fill_color.or_current(style.color);
        let stroke_color = style.text_stroke_color.or_current(style.color);
        let mut painted = false;
        if fill_color.alpha > 0.0 {
            self.out.push(Event::FillText {
                text: Arc::clone(text),
                transform,
                paint: paint(fill_color),
            });
            painted = true;
        }
        if let Some(stroke) = stroke
            && stroke_color.alpha > 0.0
        {
            self.out.push(Event::StrokeText {
                text: Arc::clone(text),
                style: stroke,
                transform,
                paint: paint(stroke_color),
            });
            painted = true;
        }
        if !painted {
            self.out.push(Event::IgnoreText {
                text: Arc::clone(text),
                transform,
            });
        }
    }

    /// Draws the lines along a text: those below it, or the one through it.
    fn text_lines(
        &mut self,
        run: &TextRun,
        x: f32,
        baseline: f32,
        matrix: Matrix,
        is_through: bool,
    ) {
        for decoration in run.style.decorations.iter() {
            let size = decoration.font_size;
            let metrics = run.font.metrics();
            let thickness = |own: Option<rupdf_font::Stroke>| {
                let usual = own.map_or(1.0 / 16.0, |stroke| stroke.thickness);
                decoration.thickness.unwrap_or(usual * size).max(0.1)
            };
            let mut tops: Vec<(f32, f32)> = Vec::new();
            let lines = decoration.lines;
            if is_through {
                if lines.line_through {
                    let height = metrics
                        .strikeout
                        .map_or(0.3, |stroke| stroke.position - stroke.thickness / 2.0);
                    let width = thickness(metrics.strikeout);
                    tops.push((baseline - height * size - width / 2.0, width));
                }
            } else {
                if lines.underline {
                    let below = decoration.offset.unwrap_or_else(|| {
                        -metrics.underline.map_or(-0.1, |stroke| stroke.position) * size
                    });
                    tops.push((baseline + below, thickness(metrics.underline)));
                }
                if lines.overline {
                    let width = thickness(metrics.underline);
                    tops.push((baseline - metrics.ascent * size, width));
                }
            }
            for (top, width) in tops {
                let area = Rect::new(x, top, x + run.width, top + width);
                match decoration.style {
                    DecorationStyle::Wavy => {
                        self.wave(area, decoration.color, matrix);
                    }
                    style => self.rule(
                        if style == DecorationStyle::Double {
                            Rect {
                                y1: top + 3.0 * width,
                                ..area
                            }
                        } else {
                            area
                        },
                        match style {
                            DecorationStyle::Double => super::css::BorderStyle::Double,
                            DecorationStyle::Dotted => super::css::BorderStyle::Dotted,
                            DecorationStyle::Dashed => super::css::BorderStyle::Dashed,
                            _ => super::css::BorderStyle::Solid,
                        },
                        decoration.color,
                        matrix,
                    ),
                }
            }
        }
    }

    fn wave(&mut self, area: Rect, color: Rgba, matrix: Matrix) {
        let width = area.height();
        let step = (width * 3.0).max(area.width() / 5000.0).max(0.01);
        let middle = (area.y0 + area.y1) / 2.0 + width;
        let mut path = Path::new();
        path.move_to(Point::new(area.x0, middle));
        let mut x = area.x0;
        let mut up = -2.0 * width;
        while x < area.x1 {
            let next = (x + step).min(area.x1);
            path.quad_to(
                Point::new((x + next) / 2.0, middle + up),
                Point::new(next, middle),
            );
            up = -up;
            x = next;
        }
        self.stroke(
            path,
            StrokeStyle {
                width,
                ..StrokeStyle::default()
            },
            color,
            matrix,
        );
    }

    /// Draws a formula with its origin at the given place.
    fn math(&mut self, math: &MathLayout, x: f32, y: f32, matrix: Matrix) {
        for item in &math.items {
            match item {
                MathItem::Glyphs {
                    x: own_x,
                    y: own_y,
                    font,
                    style,
                    size,
                    text,
                    glyphs,
                } => {
                    if style.is_visible() {
                        let origin = Point::new(x + own_x, y + own_y);
                        let text = math_text(font, *size, text, glyphs, origin);
                        self.text(&Arc::new(text), style, Matrix::IDENTITY, matrix);
                    }
                }
                MathItem::Rule {
                    x: own_x,
                    y: own_y,
                    width,
                    height,
                    style,
                } => {
                    let (x, y) = (x + own_x, y + own_y);
                    self.fill(
                        rect_path(Rect::new(x, y, x + width, y + height)),
                        style.color,
                        matrix,
                    );
                }
                MathItem::Stroke {
                    points,
                    width,
                    style,
                } => {
                    let mut path = Path::new();
                    for (index, point) in points.iter().enumerate() {
                        let point = Point::new(x + point.0, y + point.1);
                        if index == 0 {
                            path.move_to(point);
                        } else {
                            path.line_to(point);
                        }
                    }
                    let stroke = StrokeStyle {
                        width: *width,
                        join: LineJoin::Miter,
                        ..StrokeStyle::default()
                    };
                    self.stroke(path, stroke, style.color, matrix);
                }
            }
        }
    }

    /// Notes that something was drawn inside a link.
    fn link(&mut self, area: Rect, matrix: Matrix) {
        let Some(link) = self.known.1.link.filter(|_| !self.is_artifact) else {
            return;
        };
        let quad = matrix.transform_quad(Quad::from_rect(area));
        match self.links.last_mut() {
            Some((last, areas)) if *last == link => {
                // Join pieces of one line.
                if let Some(last) = areas.last_mut()
                    && is_joined(last, &quad)
                {
                    last.ur = quad.ur;
                    last.lr = quad.lr;
                } else {
                    areas.push(quad);
                }
            }
            _ => self.links.push((link, vec![quad])),
        }
    }

    /// Opens the structure elements around a node, and closes others.
    fn enter(&mut self, node: Option<NodeId>) {
        if self.known.0 != node {
            self.known = (node, Arc::new(self.meaning(node)));
        }
        if self.is_artifact || self.is_mask {
            return;
        }
        let meaning = Arc::clone(&self.known.1);
        let same = self
            .open
            .iter()
            .zip(&meaning.path)
            .take_while(|(open, (node, _))| *open == node)
            .count();
        while self.open.len() > same {
            self.open.pop();
            self.out.push(Event::EndStructure);
        }
        for (node, role) in meaning.path.iter().skip(same) {
            self.open.push(*node);
            self.out.push(Event::BeginStructure {
                role: Some(*role),
                name: Arc::from(role.name()),
                index: node.0,
            });
        }
    }

    /// Closes all structure elements. Clips and groups must not overlap them.
    fn close_structure(&mut self) {
        for _ in self.open.drain(..) {
            self.out.push(Event::EndStructure);
        }
    }

    fn meaning(&self, node: Option<NodeId>) -> Meaning {
        let mut meaning = Meaning::default();
        let mut next = node;
        for _ in 0..MAX_ANCESTORS {
            let Some(node) = next else {
                break;
            };
            if self.dom.is_html(node, "a") && self.dom.attribute(node, "href").is_some() {
                meaning.link.get_or_insert(node);
            }
            if let Some(role) = role(self.dom, node) {
                meaning.path.push((node, role));
            }
            next = self.dom.parent_element(node);
        }
        meaning.path.reverse();
        meaning
    }

    fn clip(&mut self, path: Path, transform: Matrix) {
        self.close_structure();
        self.out.push(Event::ClipPath {
            path: Arc::new(path),
            rule: FillRule::NonZero,
            transform,
        });
    }

    fn unclip(&mut self) {
        self.close_structure();
        self.out.push(Event::PopClip);
    }

    /// Clips to the part of the strip that is on the page.
    fn clip_window(&mut self, view: &View, extra: f32) {
        let top = view.window.top.max(-FAR) - extra;
        let bottom = view.window.bottom.min(FAR) + extra;
        let area = view.turned(Rect::new(-FAR, top, FAR, bottom));
        self.clip(rect_path(area), view.page);
    }

    fn fill(&mut self, path: Path, color: Rgba, transform: Matrix) {
        self.fill_with(path, FillRule::NonZero, color, transform);
    }

    fn fill_with(&mut self, path: Path, rule: FillRule, color: Rgba, transform: Matrix) {
        if color.alpha > 0.0 {
            self.out.push(Event::FillPath {
                path: Arc::new(path),
                rule,
                transform,
                paint: paint(color),
            });
        }
    }

    fn stroke(&mut self, path: Path, style: StrokeStyle, color: Rgba, transform: Matrix) {
        if color.alpha > 0.0 {
            self.out.push(Event::StrokePath {
                path: Arc::new(path),
                style: Arc::new(style),
                transform,
                paint: paint(color),
            });
        }
    }
}

/// Whether a box is drawn apart from the content around it.
fn is_layer(fragment: &Fragment) -> bool {
    fragment.style.position != Position::Static || fragment.style.is_stacking_context()
}

/// Whether nothing outside is drawn between the parts of a box.
fn is_atomic(parent: &Fragment, child: &Fragment) -> bool {
    matches!(parent.kind, FragmentKind::Items | FragmentKind::Line(_))
        || child.style.float != Float::None
        || child.style.overflow == Overflow::Hidden
}

/// Collects the boxes inside a fragment that are drawn apart.
fn collect_layers<'f>(
    fragment: &'f Fragment,
    x: f32,
    y: f32,
    view: View,
    layers: &mut Vec<Layer<'f>>,
) {
    let mut inner_view = view;
    if let FragmentKind::Line(_) = &fragment.kind {
        let (top, bottom) = (y, y + fragment.height);
        if fragment.children.is_empty() || !view.shows(top, bottom) {
            return;
        }
        inner_view = unit_view(view, top, bottom);
    }
    for child in &fragment.children {
        let inner = &*child.fragment;
        let own_x = x + child.x;
        let own_y = line_child_y(fragment, child, y, &view);
        if !Painter::is_near(inner, own_y, &inner_view) {
            continue;
        }
        let is_layer = is_layer(inner);
        if is_layer {
            layers.push(Layer {
                fragment: inner,
                x: own_x,
                y: own_y,
                view: inner_view,
            });
        }
        let is_closed = inner.style.overflow == Overflow::Hidden
            || inner.style.is_stacking_context()
            || !is_layer && is_atomic(fragment, inner);
        if !is_closed {
            collect_layers(inner, own_x, own_y, inner_view, layers);
        }
    }
}

/// Returns the view for what is inside a unit: everything, unless the unit is cut.
fn unit_view(view: View, top: f32, bottom: f32) -> View {
    if view.window.cuts(top, bottom) {
        view
    } else {
        View {
            window: Window::whole(),
            ..view
        }
    }
}

/// Returns the top of a box in its parent. In lines that pile up to the right the letters lean
/// the other way than the lines, and so do the boxes among them.
fn line_child_y(parent: &Fragment, child: &Placed, y: f32, view: &View) -> f32 {
    if view.mode == WritingMode::VerticalLr && matches!(parent.kind, FragmentKind::Line(_)) {
        y + parent.height - child.y - child.fragment.height
    } else {
        y + child.y
    }
}

/// Returns the style with the sides of the page.
fn physical(style: &Arc<Style>, mode: WritingMode) -> Arc<Style> {
    if mode.is_vertical() {
        Arc::new(style.turned_back())
    } else {
        Arc::clone(style)
    }
}

fn paint(color: Rgba) -> Paint {
    let [red, green, blue] = color.rgb;
    Paint::rgb(red, green, blue).with_alpha(color.alpha)
}

fn interpolation(style: &Style) -> Interpolation {
    match style.image_rendering {
        ImageRendering::Auto => Interpolation::Automatic,
        ImageRendering::Smooth => Interpolation::Smooth,
        ImageRendering::Pixelated => Interpolation::Nearest,
    }
}

fn rect_path(area: Rect) -> Path {
    let mut path = Path::new();
    path.rect(area);
    path
}

/// Returns the matrix of the `transform` property for a border box.
fn transform(style: &Style, area: Rect) -> Matrix {
    let (width, height) = (area.width(), area.height());
    let x = area.x0 + style.transform_origin.0.resolve(width);
    let y = area.y0 + style.transform_origin.1.resolve(height);
    // The last step is the first to be applied.
    let steps = style.transform.iter().rev().map(|step| match step {
        TransformStep::Translate(x, y) => Matrix::translate(x.resolve(width), y.resolve(height)),
        TransformStep::Linear([a, b, c, d]) => Matrix::new(*a, *b, *c, *d, 0.0, 0.0),
        TransformStep::Matrix([a, b, c, d, e, f]) => Matrix::new(*a, *b, *c, *d, *e, *f),
    });
    steps
        .fold(Matrix::translate(-x, -y), Matrix::concat)
        .concat(Matrix::translate(x, y))
}

fn math_text(
    font: &Font,
    size: (f32, f32),
    text: &str,
    glyphs: &[super::layout::RunGlyph],
    origin: Point,
) -> Text {
    let mut spans: Vec<TextSpan> = Vec::new();
    let mut scale = f32::NAN;
    for glyph in glyphs {
        if scale.to_bits() != glyph.scale.to_bits() {
            scale = glyph.scale;
            spans.push(TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::scale(size.0 * scale, -size.1 * scale),
                rupdf_font::WritingMode::Horizontal,
            ));
        }
        if let Some(span) = spans.last_mut() {
            let (start, end) = glyph.text;
            let content = text.get(start as usize..end as usize).unwrap_or("");
            let code = content.chars().next().map_or(0, u32::from);
            let place = Point::new(origin.x + glyph.x, origin.y + glyph.y);
            let advance = glyph.advance / (size.0 * scale).max(f32::MIN_POSITIVE);
            span.push(Some(glyph.glyph), place, advance, code, content);
        }
    }
    Text { spans }
}

/// Whether one area continues another in the same line.
fn is_joined(last: &Quad, next: &Quad) -> bool {
    let is_close =
        |a: Point, b: Point, limit: f32| (a.x - b.x).abs() < limit && (a.y - b.y).abs() < limit;
    is_close(last.ur, next.ul, 1.0) && is_close(last.lr, next.ll, 1.0)
}

/// Returns what an element means for readers.
fn role(dom: &Dom, node: NodeId) -> Option<StructureRole> {
    let element = dom.element(node)?;
    Some(match (&element.namespace, &*element.name) {
        (super::dom::Namespace::MathMl, "math") => StructureRole::Formula,
        (super::dom::Namespace::Svg, "svg") => StructureRole::Figure,
        (super::dom::Namespace::Html, name) => match name {
            "p" => StructureRole::Paragraph,
            "h1" => StructureRole::H1,
            "h2" => StructureRole::H2,
            "h3" => StructureRole::H3,
            "h4" => StructureRole::H4,
            "h5" => StructureRole::H5,
            "h6" => StructureRole::H6,
            "ul" | "ol" | "dl" | "menu" => StructureRole::List,
            "li" => StructureRole::ListItem,
            "dt" => StructureRole::Label,
            "dd" => StructureRole::ListBody,
            "table" => StructureRole::Table,
            "tr" => StructureRole::TableRow,
            "th" => StructureRole::TableHeader,
            "td" => StructureRole::TableData,
            "thead" => StructureRole::TableHead,
            "tbody" => StructureRole::TableBody,
            "tfoot" => StructureRole::TableFoot,
            "caption" | "figcaption" => StructureRole::Caption,
            "blockquote" => StructureRole::BlockQuote,
            "q" => StructureRole::Quote,
            "code" | "pre" | "kbd" | "samp" => StructureRole::Code,
            "a" if dom.attribute(node, "href").is_some() => StructureRole::Link,
            "em" | "i" => StructureRole::Em,
            "strong" | "b" => StructureRole::Strong,
            "figure" | "img" => StructureRole::Figure,
            "ruby" => StructureRole::Ruby,
            "rb" => StructureRole::RubyBase,
            "rt" => StructureRole::RubyText,
            "rp" => StructureRole::RubyPunctuation,
            "article" => StructureRole::Art,
            "section" | "nav" => StructureRole::Sect,
            "aside" => StructureRole::Aside,
            "div" | "main" | "header" | "footer" => StructureRole::Div,
            _ => return None,
        },
        _ => return None,
    })
}
