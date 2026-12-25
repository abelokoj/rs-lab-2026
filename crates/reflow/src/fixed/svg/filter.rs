//! Filters: a chain of steps that each compute a picture from earlier ones.
//!
//! Chains that only move, color, clip, and stack drawings stay drawings. Other chains become an
//! image that is computed when it is needed. The untouched source on top of a result, as in the
//! usual shadows, stays a drawing too.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use rupdf_codec::CodecError;
use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::xml::Node;
use rupdf_core::{CancelToken, Cancelled, Matrix, Point, Rect};
use rupdf_display::{
    BlendMode, DisplayList, Event, FillRule, Group, Image, ImageKind, ImageRequest, ImageSource,
    ImageSourceError, Mask, MaskKind, Paint, Raster, RasterSamples,
};

use super::Rasterizer;
use super::drawing::{Painter, State, Target, effect_area, is_svg, unit_square};
use super::shapes::Axis;
use super::style::{Length, Style, blend_mode, local_id};
use crate::fixed::geometry::{numbers, rect_path};
use crate::fixed::gradient::{to_linear, to_srgb};
use crate::html::css::token::Token;

/// Pixels of filter images for each CSS pixel, which is 216 per inch.
const DENSITY: f32 = 2.25;
/// Most pixels of a filter image; larger ones get a lower density.
const MAX_PIXELS: f32 = 4_194_304.0;
/// Most steps in a filter; further ones are left out.
const MAX_STEPS: usize = 64;
/// Most events that a filter may turn into.
const MAX_EVENTS: usize = 200_000;
/// Farthest that `feMorphology` looks, in pixels of the image.
const MAX_RADIUS: usize = 200;

/// Where a step gets a picture from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    /// The element that is filtered.
    Source,
    /// Its shape in black.
    SourceAlpha,
    /// The result of an earlier step.
    Step(usize),
    Nothing,
}

/// How `feComposite` combines two pictures.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Operator {
    Over,
    In,
    Out,
    Atop,
    Xor,
    Lighter,
    Arithmetic([f32; 4]),
}

/// How `feComponentTransfer` changes one channel.
#[derive(Debug, Clone, PartialEq)]
enum Transfer {
    Identity,
    Table(Vec<f32>),
    Discrete(Vec<f32>),
    Linear {
        slope: f32,
        intercept: f32,
    },
    Gamma {
        amplitude: f32,
        exponent: f32,
        offset: f32,
    },
}

/// What a step computes. Distances are in page space.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Offset(Point),
    /// A color with its opacity.
    Flood([f32; 3], f32),
    Blend(BlendMode),
    Merge,
    Colors(Box<[f32; 20]>),
    Composite(Operator),
    /// Standard deviation across and down.
    Blur(f32, f32),
    Transfer(Box<[Transfer; 4]>),
    Tile,
    /// Radius across and down; positive to thicken, negative to thin.
    Morphology(f32, f32),
    /// Something unsupported, which changes nothing.
    Pass,
}

#[derive(Debug, Clone)]
struct Step {
    kind: Kind,
    inputs: Vec<Input>,
    /// The area of the result, in page space.
    area: Rect,
    /// Whether the author limited the area of this step.
    is_cut: bool,
    /// Whether to compute with light instead of sRGB values.
    is_light: bool,
}

/// The steps of a filter; the last one is the result.
struct Chain {
    steps: Vec<Step>,
    area: Rect,
}

impl<'a> Painter<'a> {
    /// Draws an element through its filter.
    pub(super) fn filtered(
        &mut self,
        target: Target<'a, '_>,
        state: State,
    ) -> Result<(), Cancelled> {
        let filter = match &*target.style.own.filter {
            [Token::Url(address)] => local_id(address).and_then(|id| self.find(&id)),
            _ => None,
        };
        let Some(filter) = filter.filter(|node| node.local_name() == "filter") else {
            self.warn("only filters that are elements of the drawing are supported");
            return self.content(target, state, 1.0);
        };
        let Some(chain) = self.chain_of(filter, target, state)? else {
            // The area of the filter has no size, so nothing is shown.
            return Ok(());
        };
        let source = DisplayList::builder(chain.area);
        let outer = std::mem::replace(&mut self.out, source);
        let inner = State {
            clip: chain.area,
            ..state
        };
        let result = self.content(target, inner, 1.0);
        let source = std::mem::replace(&mut self.out, outer).finish();
        result?;
        if chain.steps.is_empty() || (source.is_empty() && !chain.has_flood()) {
            return Ok(());
        }
        self.apply(chain, Arc::new(source), state);
        Ok(())
    }

    /// Adds the result of a filter to the page.
    fn apply(&mut self, chain: Chain, source: Arc<DisplayList>, state: State) {
        let mut drawing = Drawing {
            steps: &chain.steps,
            source: &source,
            events: Vec::new(),
            visits: 0,
            is_exact: true,
        };
        let is_complete = drawing.add(drawing.last()).is_some();
        let Drawing {
            events, is_exact, ..
        } = drawing;
        let can_draw = is_complete && (is_exact || self.options.rasterizer.is_none());
        if can_draw {
            if !is_exact {
                self.warn("a filter is approximated, because nothing can draw its pixels");
            }
            for event in events {
                self.out.push(event);
            }
            return;
        }
        let Some(rasterizer) = self.options.rasterizer.clone() else {
            self.warn("a filter is too complex and is left out");
            for event in source.events() {
                self.out.push(event.clone());
            }
            return;
        };
        let (steps, has_source_on_top) = without_source_on_top(chain.steps);
        // What the filter moves into view can come from outside of it.
        let reach: f32 = steps.iter().map(|step| step.kind.reach()).sum();
        let area = if steps.iter().any(|step| step.kind == Kind::Tile) {
            chain.area
        } else {
            chain.area.intersect(state.clip.inset(-reach, -reach))
        };
        if area.is_empty() {
            return;
        }
        // Many steps can need many pictures at once.
        let most = MAX_PIXELS * 8.0 / steps.len().max(8) as f32;
        let density = (DENSITY / self.base.expansion().max(f32::MIN_POSITIVE))
            .min((most / area.width() / area.height()).sqrt());
        let side = |length: f32| (length * density).ceil().clamp(1.0, MAX_PIXELS) as u32;
        let size = (side(area.width()), side(area.height()));
        let image = Image::new(
            size,
            8,
            ImageKind::Color(ColorSpace::device_rgb()),
            Arc::new(FilterImage {
                source: Arc::clone(&source),
                steps,
                area,
                size,
                rasterizer,
            }),
        );
        let (width, height) = (area.width(), area.height());
        self.out.push(Event::FillImage {
            image,
            transform: Matrix::new(width, 0.0, 0.0, -height, area.x0, area.y1),
            alpha: 1.0,
            params: ColorParams::default(),
        });
        for event in source.events() {
            if has_source_on_top {
                self.out.push(event.clone());
                continue;
            }
            // The text inside the image can still be searched and copied.
            if let Event::FillText {
                text, transform, ..
            }
            | Event::StrokeText {
                text, transform, ..
            }
            | Event::ClipText { text, transform }
            | Event::IgnoreText { text, transform } = event
            {
                self.out.push(Event::IgnoreText {
                    text: Arc::clone(text),
                    transform: *transform,
                });
            }
        }
    }

    /// Reads the steps of a filter for one element; `None` if there is no area to draw in.
    fn chain_of(
        &mut self,
        filter: Node<'a>,
        target: Target<'a, '_>,
        state: State,
    ) -> Result<Option<Chain>, Cancelled> {
        let style = self.tree_style(filter);
        let has_box_area = filter.attr("filterUnits") != Some("userSpaceOnUse");
        let has_box_steps = filter.attr("primitiveUnits") == Some("objectBoundingBox");
        let bounds = if has_box_area || has_box_steps {
            self.bounds(target, state.viewport)?
        } else {
            Rect::INVALID
        };
        let frame = has_box_area.then_some(bounds);
        let Some(area) = effect_area(filter, &style, frame, state.viewport) else {
            return Ok(None);
        };
        let units = if has_box_steps {
            match unit_square(bounds) {
                Some(units) => units,
                None => return Ok(None),
            }
        } else {
            Matrix::IDENTITY
        };
        let mut reader = Reader {
            chain: Chain {
                steps: Vec::new(),
                area: state.transform.transform_rect(area),
            },
            names: HashMap::new(),
            units,
            has_box_units: has_box_steps,
            state,
            unsupported: Vec::new(),
        };
        for node in filter.elements().filter(|node| is_svg(*node)) {
            if reader.chain.steps.len() >= MAX_STEPS {
                self.warn("a filter has too many steps; the last ones are left out");
                break;
            }
            let own = self.style(node, &style);
            reader.step(node, &own);
        }
        for name in reader.unsupported {
            self.warn(format!("unsupported: {name}"));
        }
        Ok(Some(reader.chain))
    }
}

/// Collects the steps of a filter.
struct Reader<'a> {
    chain: Chain,
    names: HashMap<&'a str, usize>,
    /// Maps the coordinates of the steps to those of the element.
    units: Matrix,
    has_box_units: bool,
    state: State,
    unsupported: Vec<String>,
}

impl<'a> Reader<'a> {
    /// Returns the result of the step before, or the source for the first step.
    fn previous(&self) -> Input {
        match self.chain.steps.len().checked_sub(1) {
            Some(last) => Input::Step(last),
            None => Input::Source,
        }
    }

    fn input(&mut self, node: Node<'a>, name: &str) -> Input {
        match node.attr(name).map(str::trim) {
            None | Some("") => self.previous(),
            Some("SourceGraphic") => Input::Source,
            Some("SourceAlpha") => Input::SourceAlpha,
            Some(name @ ("BackgroundImage" | "BackgroundAlpha" | "FillPaint" | "StrokePaint")) => {
                self.unsupported.push(name.to_owned());
                Input::Nothing
            }
            Some(name) => match self.names.get(name) {
                Some(step) => Input::Step(*step),
                None => self.previous(),
            },
        }
    }

    /// Maps a distance in the units of the steps to page space.
    fn vector(&self, x: f32, y: f32) -> Point {
        self.units
            .concat(self.state.transform)
            .transform_vector(Point::new(x, y))
    }

    /// Maps sizes across and down, for steps that work along the sides of the page.
    fn sizes(&self, x: f32, y: f32) -> (f32, f32) {
        let (across, down) = (self.vector(x, 0.0), self.vector(0.0, y));
        // After a quarter turn, the page is crossed by what goes down in the drawing.
        (across.x.hypot(down.x), across.y.hypot(down.y))
    }

    /// Returns the area of a step, and whether the author set it.
    fn area(&self, node: Node<'a>, style: &Style) -> (Rect, bool) {
        let names = ["x", "y", "width", "height"];
        if names.iter().all(|name| node.attr(name).is_none()) {
            return (self.chain.area, false);
        }
        let all = self
            .state
            .transform
            .invert()
            .map_or(Rect::INVALID, |inverse| {
                inverse.transform_rect(self.chain.area)
            });
        let side = |name, axis: Axis| {
            let length = Length::parse(node.attr(name)?, style.font_size)?;
            Some(length.resolve(if self.has_box_units {
                1.0
            } else {
                axis.whole(self.state.viewport)
            }))
        };
        // Sides that are missing are those of the filter.
        let place = |x, y| self.units.transform_point(Point::new(x, y));
        let left = side("x", Axis::Across).map_or(all.x0, |x| place(x, 0.0).x);
        let top = side("y", Axis::Down).map_or(all.y0, |y| place(0.0, y).y);
        let right = side("width", Axis::Across)
            .map_or(all.x1, |width| left + width.max(0.0) * self.units.a);
        let bottom = side("height", Axis::Down)
            .map_or(all.y1, |height| top + height.max(0.0) * self.units.d);
        let own = Rect {
            x0: left,
            y0: top,
            x1: right.max(left),
            y1: bottom.max(top),
        };
        let area = self.state.transform.transform_rect(own);
        (area.intersect(self.chain.area), true)
    }

    fn step(&mut self, node: Node<'a>, style: &Style) {
        let number = |name| numbers(node.attr(name)?).first().copied();
        // One number stands for both directions.
        let pair = |name| match *numbers(node.attr(name).unwrap_or_default()) {
            [] => (0.0, 0.0),
            [both] => (both, both),
            [x, y, ..] => (x, y),
        };
        let flood = || {
            let color = style.own.flood_color.or_current(style.color);
            Kind::Flood(color.rgb, color.alpha * style.own.flood_opacity)
        };
        let (area, is_cut) = self.area(node, style);
        let add = Adder {
            area,
            is_cut,
            is_light: style.filters_light,
        };
        let kind = match node.local_name() {
            "feOffset" => {
                let (dx, dy) = (number("dx").unwrap_or(0.0), number("dy").unwrap_or(0.0));
                Kind::Offset(self.vector(dx, dy))
            }
            "feFlood" => {
                add.step(self, flood(), Vec::new());
                self.name(node);
                return;
            }
            "feBlend" => {
                let mode = blend_mode(node.attr("mode").unwrap_or("normal")).unwrap_or_default();
                let inputs = vec![self.input(node, "in"), self.input(node, "in2")];
                if !mode.is_separable() {
                    self.unsupported.push(format!("feBlend {}", mode.name()));
                }
                add.step(self, Kind::Blend(mode), inputs);
                self.name(node);
                return;
            }
            "feComposite" => {
                let factor = |name| number(name).unwrap_or(0.0);
                let operator = match node.attr("operator") {
                    Some("in") => Operator::In,
                    Some("out") => Operator::Out,
                    Some("atop") => Operator::Atop,
                    Some("xor") => Operator::Xor,
                    Some("lighter") => Operator::Lighter,
                    Some("arithmetic") => {
                        Operator::Arithmetic(["k1", "k2", "k3", "k4"].map(factor))
                    }
                    _ => Operator::Over,
                };
                let inputs = vec![self.input(node, "in"), self.input(node, "in2")];
                add.step(self, Kind::Composite(operator), inputs);
                self.name(node);
                return;
            }
            "feMerge" => {
                let inputs = node
                    .elements()
                    .filter(|child| is_svg(*child) && child.local_name() == "feMergeNode")
                    .map(|child| self.input(child, "in"))
                    .collect();
                add.step(self, Kind::Merge, inputs);
                self.name(node);
                return;
            }
            "feDropShadow" => {
                let source = self.input(node, "in");
                let (across, down) = match node.attr("stdDeviation") {
                    Some(_) => pair("stdDeviation"),
                    None => (2.0, 2.0),
                };
                let (across, down) = self.sizes(across.max(0.0), down.max(0.0));
                let moved = self.vector(number("dx").unwrap_or(2.0), number("dy").unwrap_or(2.0));
                let blurred = add.step(self, Kind::Blur(across, down), vec![source]);
                let shadow = add.step(self, Kind::Offset(moved), vec![blurred]);
                let color = add.step(self, flood(), Vec::new());
                let inputs = vec![color, shadow];
                let shadow = add.step(self, Kind::Composite(Operator::In), inputs);
                add.step(self, Kind::Merge, vec![shadow, source]);
                self.name(node);
                return;
            }
            "feColorMatrix" => Kind::Colors(Box::new(color_matrix(node))),
            "feGaussianBlur" => {
                let (across, down) = pair("stdDeviation");
                let (across, down) = self.sizes(across.max(0.0), down.max(0.0));
                Kind::Blur(across, down)
            }
            "feComponentTransfer" => {
                let channel = |name| node.child(name).map_or(Transfer::Identity, transfer);
                Kind::Transfer(Box::new(
                    ["feFuncR", "feFuncG", "feFuncB", "feFuncA"].map(channel),
                ))
            }
            "feMorphology" => {
                let (across, down) = pair("radius");
                let (across, down) = self.sizes(across.max(0.0), down.max(0.0));
                if node.attr("operator") == Some("dilate") {
                    Kind::Morphology(across, down)
                } else {
                    Kind::Morphology(-across, -down)
                }
            }
            "feTile" => Kind::Tile,
            name if name.starts_with("fe") => {
                self.unsupported.push(name.to_owned());
                Kind::Pass
            }
            // Descriptions and animations.
            _ => return,
        };
        let input = self.input(node, "in");
        add.step(self, kind, vec![input]);
        self.name(node);
    }

    /// Notes the name of the step that was just added.
    fn name(&mut self, node: Node<'a>) {
        let last = self.chain.steps.len().checked_sub(1);
        if let (Some(name), Some(last)) = (node.attr("result"), last) {
            self.names.insert(name.trim(), last);
        }
    }
}

/// What the steps of one element share.
#[derive(Clone, Copy)]
struct Adder {
    area: Rect,
    is_cut: bool,
    is_light: bool,
}

impl Adder {
    fn step(self, reader: &mut Reader<'_>, kind: Kind, inputs: Vec<Input>) -> Input {
        reader.chain.steps.push(Step {
            kind,
            inputs,
            area: self.area,
            is_cut: self.is_cut,
            is_light: self.is_light,
        });
        reader.previous()
    }
}

impl Chain {
    /// Whether something is painted even if the source is empty.
    fn has_flood(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step.kind, Kind::Flood(..)))
    }
}

impl Kind {
    /// How far a step can move paint.
    fn reach(&self) -> f32 {
        match self {
            Self::Offset(moved) => moved.x.hypot(moved.y),
            Self::Blur(across, down) => 3.0 * across.max(*down),
            Self::Morphology(across, down) => across.max(*down).max(0.0),
            _ => 0.0,
        }
    }
}

fn color_matrix(node: Node<'_>) -> [f32; 20] {
    /// How bright red, green, and blue look.
    const LIGHT: [f32; 3] = [0.2126, 0.7152, 0.0722];
    const IDENTITY: [f32; 20] = [
        1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0,
        1.0, 0.0,
    ];
    let values = numbers(node.attr("values").unwrap_or_default());
    let mut matrix = IDENTITY;
    // Mixes each color with gray, and `turn` adds a third part.
    let mut mix = |keep: f32, turn: f32, turned: [[f32; 3]; 3]| {
        for (row, turned) in turned.iter().enumerate() {
            for (column, (light, turned)) in LIGHT.iter().zip(turned).enumerate() {
                let own = if row == column { 1.0 } else { 0.0 };
                matrix[row * 5 + column] = light + keep * (own - light) + turn * turned;
            }
        }
    };
    match (node.attr("type").unwrap_or("matrix"), values.as_slice()) {
        ("saturate", values) => {
            mix(values.first().copied().unwrap_or(1.0), 0.0, [[0.0; 3]; 3]);
        }
        ("hueRotate", values) => {
            let (sin, cos) = values
                .first()
                .copied()
                .unwrap_or(0.0)
                .to_radians()
                .sin_cos();
            let turned = [
                [-0.2126, -0.7152, 0.9278],
                [0.143, 0.14, -0.283],
                [-0.7874, 0.7152, 0.0722],
            ];
            mix(cos, sin, turned);
        }
        ("luminanceToAlpha", _) => {
            matrix = [0.0; 20];
            matrix[15..18].copy_from_slice(&LIGHT);
        }
        (_, values) => {
            if let Ok(values) = <[f32; 20]>::try_from(values) {
                matrix = values;
            }
        }
    }
    matrix
}

fn transfer(node: Node<'_>) -> Transfer {
    let number = |name, default| {
        node.attr(name)
            .and_then(|value| numbers(value).first().copied())
            .unwrap_or(default)
    };
    let table = numbers(node.attr("tableValues").unwrap_or_default());
    match node.attr("type") {
        Some("table") if !table.is_empty() => Transfer::Table(table),
        Some("discrete") if !table.is_empty() => Transfer::Discrete(table),
        Some("linear") => Transfer::Linear {
            slope: number("slope", 1.0),
            intercept: number("intercept", 0.0),
        },
        Some("gamma") => Transfer::Gamma {
            amplitude: number("amplitude", 1.0),
            exponent: number("exponent", 1.0),
            offset: number("offset", 0.0),
        },
        _ => Transfer::Identity,
    }
}

/// Takes the source away if it lies unchanged on top of everything else.
fn without_source_on_top(mut steps: Vec<Step>) -> (Vec<Step>, bool) {
    let Some(last) = steps.last_mut().filter(|step| !step.is_cut) else {
        return (steps, false);
    };
    match (&last.kind, last.inputs.as_slice()) {
        (Kind::Merge, [.., Input::Source]) => {
            last.inputs.pop();
        }
        (
            Kind::Blend(BlendMode::Normal) | Kind::Composite(Operator::Over),
            [Input::Source, below],
        ) => {
            last.inputs = vec![*below];
            last.kind = Kind::Merge;
        }
        _ => return (steps, false),
    }
    (steps, true)
}

/// Turns a filter into drawing events.
struct Drawing<'f> {
    steps: &'f [Step],
    source: &'f DisplayList,
    events: Vec<Event>,
    /// Pictures added so far; nested steps can use one very often.
    visits: usize,
    /// Whether the events show just what the filter asks for.
    is_exact: bool,
}

impl Drawing<'_> {
    const fn last(&self) -> Input {
        Input::Step(self.steps.len() - 1)
    }

    fn push(&mut self, event: Event) -> Option<()> {
        (self.events.len() < MAX_EVENTS).then(|| self.events.push(event))
    }

    fn add_mask(&mut self, input: Input, area: Rect) -> Option<()> {
        self.push(Event::BeginMask(Arc::new(Mask {
            area,
            transform: Matrix::IDENTITY,
            kind: MaskKind::Alpha,
            transfer: None,
        })))?;
        self.add(input)?;
        self.push(Event::EndMask)
    }

    fn add_color(&mut self, color: [f32; 3], alpha: f32, area: Rect) -> Option<()> {
        let [red, green, blue] = color;
        self.push(Event::FillPath {
            path: Arc::new(rect_path(area)),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::rgb(red, green, blue).with_alpha(alpha),
        })
    }

    fn begin_group(&mut self, area: Rect, blend_mode: BlendMode) -> Option<()> {
        self.push(Event::BeginGroup(Arc::new(Group {
            area,
            transform: Matrix::IDENTITY,
            space: None,
            isolated: true,
            knockout: false,
            blend_mode,
            alpha: 1.0,
        })))
    }

    /// Adds the events of a picture. Returns `None` if there are too many.
    ///
    /// The steps only refer to earlier ones, so this ends.
    fn add(&mut self, input: Input) -> Option<()> {
        self.visits += 1;
        if self.visits > MAX_EVENTS {
            return None;
        }
        let source = self.source;
        let steps = self.steps;
        let index = match input {
            Input::Nothing => return Some(()),
            Input::Source => {
                for event in source.events() {
                    self.push(event.clone())?;
                }
                return Some(());
            }
            Input::SourceAlpha => {
                self.add_mask(Input::Source, source.bounds())?;
                self.add_color([0.0; 3], 1.0, source.bounds())?;
                return self.push(Event::PopClip);
            }
            Input::Step(index) => index,
        };
        let Some(step) = steps.get(index) else {
            return Some(());
        };
        if step.is_cut {
            self.push(Event::ClipPath {
                path: Arc::new(rect_path(step.area)),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
            })?;
        }
        let first = step.inputs.first().copied().unwrap_or(Input::Nothing);
        let second = step.inputs.get(1).copied().unwrap_or(Input::Nothing);
        match &step.kind {
            Kind::Offset(moved) => {
                let start = self.events.len();
                self.add(first)?;
                let matrix = Matrix::translate(moved.x, moved.y);
                for event in self.events.iter_mut().skip(start) {
                    *event = event.transformed(matrix);
                }
            }
            Kind::Flood(color, alpha) => self.add_color(*color, *alpha, step.area)?,
            Kind::Merge => {
                for input in &step.inputs {
                    self.add(*input)?;
                }
            }
            Kind::Blend(BlendMode::Normal) | Kind::Composite(Operator::Over) => {
                self.add(second)?;
                self.add(first)?;
            }
            Kind::Blend(mode) => {
                self.is_exact &= !step.is_light;
                self.begin_group(step.area, BlendMode::Normal)?;
                self.add(second)?;
                self.begin_group(step.area, *mode)?;
                self.add(first)?;
                self.push(Event::EndGroup)?;
                self.push(Event::EndGroup)?;
            }
            Kind::Composite(operator @ (Operator::In | Operator::Atop)) => {
                if *operator == Operator::Atop {
                    self.add(second)?;
                }
                self.add_mask(second, step.area)?;
                self.add(first)?;
                self.push(Event::PopClip)?;
            }
            Kind::Blur(across, down) => {
                self.is_exact &= *across == 0.0 && *down == 0.0;
                self.add(first)?;
            }
            Kind::Pass => self.add(first)?,
            Kind::Composite(_)
            | Kind::Colors(_)
            | Kind::Transfer(_)
            | Kind::Tile
            | Kind::Morphology(..) => {
                self.is_exact = false;
                self.add(first)?;
            }
        }
        if step.is_cut {
            self.push(Event::PopClip)?;
        }
        Some(())
    }
}

/// A picture in the making.
#[derive(Clone)]
struct Layer {
    /// Red, green, and blue, multiplied by the opacity that follows them.
    pixels: Vec<[f32; 4]>,
    /// Whether the colors are light instead of sRGB values.
    is_light: bool,
}

impl Layer {
    fn converted(&self, to_light: bool) -> Self {
        let convert: fn(f32) -> f32 = if to_light { to_linear } else { to_srgb };
        let pixels = self
            .pixels
            .iter()
            .map(|&[red, green, blue, alpha]| {
                if alpha <= 0.0 {
                    return [0.0; 4];
                }
                let own = |value: f32| convert((value / alpha).clamp(0.0, 1.0)) * alpha;
                [own(red), own(green), own(blue), alpha]
            })
            .collect();
        Self {
            pixels,
            is_light: to_light,
        }
    }
}

/// An image that is computed by a filter.
struct FilterImage {
    source: Arc<DisplayList>,
    /// Never empty.
    steps: Vec<Step>,
    /// The part of the page that the image shows.
    area: Rect,
    size: (u32, u32),
    rasterizer: Arc<dyn Rasterizer>,
}

impl ImageSource for FilterImage {
    fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        cancel.check()?;
        let count = (self.size.0 as usize)
            .checked_mul(self.size.1 as usize)
            .ok_or(CodecError::LimitExceeded)?;
        let bytes = count.checked_mul(4).ok_or(CodecError::LimitExceeded)?;
        if bytes > request.limit {
            return Err(CodecError::LimitExceeded.into());
        }
        let to_pixels = self.to_pixels();
        let drawn = self
            .rasterizer
            .rasterize(&self.source, to_pixels, self.size, cancel);
        cancel.check()?;
        let drawn = drawn
            .filter(|drawn| drawn.len() == bytes)
            .ok_or(ImageSourceError::Invalid("the source of a filter"))?;
        let source = Rc::new(Layer {
            pixels: drawn
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| {
                    let part = |index: usize| {
                        pixel
                            .get(index)
                            .map_or(0.0, |byte| f32::from(*byte) / 255.0)
                    };
                    [part(0), part(1), part(2), part(3)]
                })
                .collect(),
            is_light: false,
        });
        drop(drawn);
        let result = self.compute(&source, count, cancel)?;
        let result = if result.is_light {
            Rc::new(result.converted(false))
        } else {
            result
        };
        let samples = result
            .pixels
            .iter()
            .flat_map(|&[red, green, blue, alpha]| {
                let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                let own = |value: f32| if alpha > 0.0 { byte(value / alpha) } else { 0 };
                [own(red), own(green), own(blue), byte(alpha)]
            })
            .collect();
        Ok(Arc::new(Raster {
            width: self.size.0,
            height: self.size.1,
            components: 3,
            has_alpha: true,
            samples: RasterSamples::Eight(samples),
        }))
    }
}

impl FilterImage {
    fn to_pixels(&self) -> Matrix {
        let (across, down) = (
            self.size.0 as f32 / self.area.width(),
            self.size.1 as f32 / self.area.height(),
        );
        Matrix::translate(-self.area.x0, -self.area.y0).concat(Matrix::scale(across, down))
    }

    /// Runs all steps and returns the result of the last one.
    fn compute(
        &self,
        source: &Rc<Layer>,
        count: usize,
        cancel: &CancelToken,
    ) -> Result<Rc<Layer>, Cancelled> {
        let empty = Rc::new(Layer {
            pixels: vec![[0.0; 4]; count],
            is_light: false,
        });
        let mut results: Vec<Rc<Layer>> = Vec::with_capacity(self.steps.len());
        for (index, step) in self.steps.iter().enumerate() {
            cancel.check()?;
            let inputs: Vec<Rc<Layer>> = step
                .inputs
                .iter()
                .map(|input| {
                    let layer = match input {
                        Input::Source => Rc::clone(source),
                        Input::SourceAlpha => Rc::new(Layer {
                            pixels: source
                                .pixels
                                .iter()
                                .map(|pixel| [0.0, 0.0, 0.0, pixel[3]])
                                .collect(),
                            is_light: step.is_light,
                        }),
                        Input::Step(step) => Rc::clone(results.get(*step).unwrap_or(&empty)),
                        Input::Nothing => Rc::clone(&empty),
                    };
                    if layer.is_light == step.is_light {
                        layer
                    } else {
                        Rc::new(layer.converted(step.is_light))
                    }
                })
                .collect();
            let mut pixels = self.run(step, &inputs, &empty, cancel)?;
            self.cut(&mut pixels, step.area);
            // Results that no later step needs are given up to save memory.
            for (old, result) in results.iter_mut().enumerate() {
                let is_needed = self
                    .steps
                    .iter()
                    .skip(index + 1)
                    .any(|step| step.inputs.contains(&Input::Step(old)));
                if !is_needed {
                    *result = Rc::clone(&empty);
                }
            }
            results.push(Rc::new(Layer {
                pixels,
                is_light: step.is_light,
            }));
        }
        Ok(results.pop().unwrap_or(empty))
    }

    /// Returns columns and rows of an area, within the image.
    fn pixels_of(&self, area: Rect) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        let area = self.to_pixels().transform_rect(area);
        let range = |start: f32, end: f32, size: u32| {
            let limit = size as f32;
            let start = start.round().clamp(0.0, limit) as usize;
            start..(end.round().clamp(0.0, limit) as usize).max(start)
        };
        (
            range(area.x0, area.x1, self.size.0),
            range(area.y0, area.y1, self.size.1),
        )
    }

    /// Clears everything outside an area.
    fn cut(&self, pixels: &mut [[f32; 4]], area: Rect) {
        let (columns, rows) = self.pixels_of(area);
        for (y, row) in pixels.chunks_exact_mut(self.size.0 as usize).enumerate() {
            if !rows.contains(&y) {
                row.fill([0.0; 4]);
                continue;
            }
            for (x, pixel) in row.iter_mut().enumerate() {
                if !columns.contains(&x) {
                    *pixel = [0.0; 4];
                }
            }
        }
    }

    /// Computes one step.
    fn run(
        &self,
        step: &Step,
        inputs: &[Rc<Layer>],
        empty: &Rc<Layer>,
        cancel: &CancelToken,
    ) -> Result<Vec<[f32; 4]>, Cancelled> {
        let first = &inputs.first().unwrap_or(empty).pixels;
        let second = &inputs.get(1).unwrap_or(empty).pixels;
        let both = |combine: &dyn Fn([f32; 4], [f32; 4]) -> [f32; 4]| -> Vec<[f32; 4]> {
            first
                .iter()
                .zip(second)
                .map(|(top, below)| combine(*top, *below))
                .collect()
        };
        let scale = self.to_pixels();
        Ok(match &step.kind {
            Kind::Offset(moved) => {
                let moved = scale.transform_vector(*moved);
                self.moved(first, moved.x.round() as i64, moved.y.round() as i64)
            }
            Kind::Flood(color, alpha) => {
                let own = |value: f32| {
                    let value = if step.is_light {
                        to_linear(value)
                    } else {
                        value
                    };
                    value * alpha
                };
                let [red, green, blue] = *color;
                vec![[own(red), own(green), own(blue), *alpha]; first.len()]
            }
            Kind::Merge => {
                let mut result = empty.pixels.clone();
                for input in inputs {
                    for (below, top) in result.iter_mut().zip(&input.pixels) {
                        *below = over(*top, *below);
                    }
                }
                result
            }
            Kind::Blend(mode) => both(&|top, below| blend(*mode, top, below)),
            Kind::Composite(operator) => both(&|top, below| compose(*operator, top, below)),
            Kind::Colors(matrix) => first.iter().map(|pixel| recolor(matrix, *pixel)).collect(),
            Kind::Transfer(channels) => first
                .iter()
                .map(|pixel| {
                    let values = straight(*pixel);
                    let mut result = [0.0; 4];
                    for ((result, value), channel) in
                        result.iter_mut().zip(values).zip(channels.iter())
                    {
                        *result = channel.apply(value).clamp(0.0, 1.0);
                    }
                    multiplied(result)
                })
                .collect(),
            Kind::Blur(across, down) => {
                let mut pixels = first.clone();
                let (width, height) = (self.size.0 as usize, self.size.1 as usize);
                blur_rows(&mut pixels, width, *across * scale.a);
                cancel.check()?;
                let mut pixels = transposed(&pixels, width);
                blur_rows(&mut pixels, height, *down * scale.d);
                transposed(&pixels, height)
            }
            Kind::Morphology(across, down) => {
                let (width, height) = (self.size.0 as usize, self.size.1 as usize);
                let is_thicker = *across > 0.0 || *down > 0.0;
                let pixels = spread_rows(first, width, across.abs() * scale.a, is_thicker);
                cancel.check()?;
                let pixels = transposed(&pixels, width);
                let pixels = spread_rows(&pixels, height, down.abs() * scale.d, is_thicker);
                transposed(&pixels, height)
            }
            Kind::Tile => {
                let cell = step.inputs.first().and_then(|input| match input {
                    Input::Step(index) => self.steps.get(*index),
                    _ => None,
                });
                let (columns, rows) = self.pixels_of(cell.map_or(step.area, |step| step.area));
                self.tiled(first, &columns, &rows)
            }
            Kind::Pass => first.clone(),
        })
    }

    fn moved(&self, pixels: &[[f32; 4]], dx: i64, dy: i64) -> Vec<[f32; 4]> {
        let (width, height) = (i64::from(self.size.0), i64::from(self.size.1));
        let mut result = vec![[0.0; 4]; pixels.len()];
        for (y, row) in (0..height).zip(result.chunks_exact_mut(self.size.0 as usize)) {
            for (x, pixel) in (0..width).zip(row) {
                let (x, y) = (x.saturating_sub(dx), y.saturating_sub(dy));
                if (0..width).contains(&x) && (0..height).contains(&y) {
                    let index = usize::try_from(y * width + x).unwrap_or(usize::MAX);
                    *pixel = pixels.get(index).copied().unwrap_or_default();
                }
            }
        }
        result
    }

    fn tiled(
        &self,
        pixels: &[[f32; 4]],
        columns: &std::ops::Range<usize>,
        rows: &std::ops::Range<usize>,
    ) -> Vec<[f32; 4]> {
        let width = self.size.0 as usize;
        if columns.is_empty() || rows.is_empty() {
            return vec![[0.0; 4]; pixels.len()];
        }
        // Counts from the start of the cell, also to the left of it.
        let wrapped = |at: usize, cell: &std::ops::Range<usize>| {
            let size = cell.len();
            cell.start + (at + size - cell.start % size) % size
        };
        (0..pixels.len())
            .map(|index| {
                let (x, y) = (
                    wrapped(index % width, columns),
                    wrapped(index / width, rows),
                );
                pixels.get(y * width + x).copied().unwrap_or_default()
            })
            .collect()
    }
}

impl Transfer {
    fn apply(&self, value: f32) -> f32 {
        match self {
            Self::Identity => value,
            Self::Table(table) => {
                let at = value.clamp(0.0, 1.0) * (table.len() - 1) as f32;
                let index = at as usize;
                let from = table.get(index).copied().unwrap_or(0.0);
                let to = table.get(index + 1).copied().unwrap_or(from);
                from + (to - from) * at.fract()
            }
            Self::Discrete(table) => {
                let index = (value.clamp(0.0, 1.0) * table.len() as f32) as usize;
                table
                    .get(index.min(table.len() - 1))
                    .copied()
                    .unwrap_or(0.0)
            }
            Self::Linear { slope, intercept } => value * slope + intercept,
            Self::Gamma {
                amplitude,
                exponent,
                offset,
            } => amplitude * value.max(0.0).powf(*exponent) + offset,
        }
    }
}

/// Divides the colors by the opacity.
fn straight([red, green, blue, alpha]: [f32; 4]) -> [f32; 4] {
    if alpha <= 0.0 {
        return [0.0; 4];
    }
    [red / alpha, green / alpha, blue / alpha, alpha]
}

fn multiplied([red, green, blue, alpha]: [f32; 4]) -> [f32; 4] {
    [red * alpha, green * alpha, blue * alpha, alpha]
}

/// Combines two values of each channel.
fn zip(a: [f32; 4], b: [f32; 4], combine: impl Fn(f32, f32) -> f32) -> [f32; 4] {
    let mut result = a;
    for (result, other) in result.iter_mut().zip(b) {
        *result = combine(*result, other);
    }
    result
}

fn over(top: [f32; 4], below: [f32; 4]) -> [f32; 4] {
    zip(top, below, |a, b| a + b * (1.0 - top[3]))
}

fn compose(operator: Operator, a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    // Each operator keeps a part of both pictures.
    let (keep_a, keep_b) = match operator {
        Operator::Over => (1.0, 1.0 - a[3]),
        Operator::In => (b[3], 0.0),
        Operator::Out => (1.0 - b[3], 0.0),
        Operator::Atop => (b[3], 1.0 - a[3]),
        Operator::Xor => (1.0 - b[3], 1.0 - a[3]),
        Operator::Lighter => (1.0, 1.0),
        Operator::Arithmetic([k1, k2, k3, k4]) => {
            let mut result = zip(a, b, |a, b| {
                (k1 * a * b + k2 * a + k3 * b + k4).clamp(0.0, 1.0)
            });
            let alpha = result[3];
            // A color cannot be more than its opacity.
            for value in &mut result {
                *value = value.min(alpha);
            }
            return result;
        }
    };
    zip(a, b, |a, b| (a * keep_a + b * keep_b).min(1.0))
}

/// Blends two pictures. Modes that mix the channels count as `Normal`; the reader reported them.
fn blend(mode: BlendMode, top: [f32; 4], below: [f32; 4]) -> [f32; 4] {
    let (a, b) = (straight(top), straight(below));
    let mut result = zip(a, b, |source, backdrop| {
        let mixed = blend_channel(mode, source, backdrop);
        (1.0 - below[3]) * top[3] * source
            + (1.0 - top[3]) * below[3] * backdrop
            + top[3] * below[3] * mixed
    });
    result[3] = top[3] + below[3] * (1.0 - top[3]);
    result
}

/// The blend functions of Compositing and Blending Level 1.
fn blend_channel(mode: BlendMode, source: f32, backdrop: f32) -> f32 {
    let (s, b) = (source, backdrop);
    let hard = |s: f32, b: f32| {
        if s <= 0.5 {
            b * 2.0 * s
        } else {
            let s = 2.0 * s - 1.0;
            b + s - b * s
        }
    };
    match mode {
        BlendMode::Multiply => s * b,
        BlendMode::Screen => s + b - s * b,
        BlendMode::Overlay => hard(b, s),
        BlendMode::Darken => s.min(b),
        BlendMode::Lighten => s.max(b),
        BlendMode::ColorDodge if b <= 0.0 => 0.0,
        BlendMode::ColorDodge if s >= 1.0 => 1.0,
        BlendMode::ColorDodge => (b / (1.0 - s)).min(1.0),
        BlendMode::ColorBurn if b >= 1.0 => 1.0,
        BlendMode::ColorBurn if s <= 0.0 => 0.0,
        BlendMode::ColorBurn => 1.0 - ((1.0 - b) / s).min(1.0),
        BlendMode::HardLight => hard(s, b),
        BlendMode::SoftLight if s <= 0.5 => b - (1.0 - 2.0 * s) * b * (1.0 - b),
        BlendMode::SoftLight => {
            let root = if b <= 0.25 {
                ((16.0 * b - 12.0) * b + 4.0) * b
            } else {
                b.sqrt()
            };
            b + (2.0 * s - 1.0) * (root - b)
        }
        BlendMode::Difference => (s - b).abs(),
        BlendMode::Exclusion => s + b - 2.0 * s * b,
        _ => s,
    }
}

fn recolor(matrix: &[f32; 20], pixel: [f32; 4]) -> [f32; 4] {
    let values = straight(pixel);
    let mut result = [0.0; 4];
    for (result, row) in result.iter_mut().zip(matrix.as_chunks::<5>().0) {
        let sum: f32 = row
            .iter()
            .zip(values)
            .map(|(factor, value)| factor * value)
            .sum();
        *result = (sum + row[4]).clamp(0.0, 1.0);
    }
    multiplied(result)
}

/// Swaps rows and columns.
fn transposed(pixels: &[[f32; 4]], width: usize) -> Vec<[f32; 4]> {
    let height = pixels.len() / width.max(1);
    let mut result = Vec::with_capacity(pixels.len());
    for x in 0..width {
        result.extend((0..height).filter_map(|y| pixels.get(y * width + x)));
    }
    result
}

/// Blurs each row, whose length is `width`, with a standard deviation in pixels.
fn blur_rows(pixels: &mut [[f32; 4]], width: usize, deviation: f32) {
    if deviation <= 0.0 || width == 0 {
        return;
    }
    if deviation < 2.0 {
        // Averages would be too coarse for a small blur, so every neighbor gets its own weight.
        let reach = (deviation * 3.0).ceil() as usize;
        let weight = |distance: usize| {
            let part = distance as f32 / deviation;
            (-part * part / 2.0).exp()
        };
        let weights: Vec<f32> = (0..=2 * reach)
            .map(|index| weight(index.abs_diff(reach)))
            .collect();
        let total: f32 = weights.iter().sum();
        let mut padded = Vec::with_capacity(width + 2 * reach);
        for row in pixels.chunks_exact_mut(width) {
            pad(&mut padded, row, reach);
            for (pixel, around) in row.iter_mut().zip(padded.windows(weights.len())) {
                let mut sum = [0.0; 4];
                for (near, weight) in around.iter().zip(&weights) {
                    sum = zip(sum, *near, |sum, value| sum + value * weight);
                }
                *pixel = sum.map(|value| value / total);
            }
        }
        return;
    }
    // Three averages in a row come close to the wanted curve, as the standard describes.
    let size = (deviation * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0 + 0.5) as usize;
    let size = size.clamp(1, 2 * width + 1);
    // Averages of an even number of pixels lie half a pixel to one side, so the first two lean
    // to different sides and the third has one more pixel.
    let half = size / 2;
    let passes = if size % 2 == 1 {
        [(half, half); 3]
    } else {
        [(half, half - 1), (half - 1, half), (half, half)]
    };
    let mut padded = Vec::new();
    for row in pixels.chunks_exact_mut(width) {
        for (before, after) in passes {
            average(row, &mut padded, before, after);
        }
    }
}

/// Copies a row with empty pixels at both ends.
fn pad(padded: &mut Vec<[f32; 4]>, row: &[[f32; 4]], reach: usize) {
    padded.clear();
    padded.resize(reach, [0.0; 4]);
    padded.extend_from_slice(row);
    padded.resize(row.len() + 2 * reach, [0.0; 4]);
}

/// Replaces each pixel by the average of it and its neighbors.
fn average(row: &mut [[f32; 4]], padded: &mut Vec<[f32; 4]>, before: usize, after: usize) {
    let reach = before.max(after) + 1;
    pad(padded, row, reach);
    let size = (before + after + 1) as f64;
    let mut sum = [0.0_f64; 4];
    let mut add = |pixel: Option<&[f32; 4]>, sign: f64| {
        if let Some(pixel) = pixel {
            for (sum, value) in sum.iter_mut().zip(pixel) {
                *sum += f64::from(*value) * sign;
            }
        }
        sum
    };
    // The sum before the first pixel covers the pixels up to the one before the last neighbor.
    for index in reach - before..reach + after {
        add(padded.get(index), 1.0);
    }
    for (index, pixel) in row.iter_mut().enumerate() {
        let at = index + reach;
        let sum = add(padded.get(at + after), 1.0);
        *pixel = sum.map(|value| (value / size) as f32);
        add(padded.get(at - before), -1.0);
    }
}

/// Replaces each pixel by the largest or smallest values near it in its row.
fn spread_rows(pixels: &[[f32; 4]], width: usize, radius: f32, is_thicker: bool) -> Vec<[f32; 4]> {
    let radius = (radius.round().max(0.0) as usize).min(MAX_RADIUS);
    if radius == 0 || width == 0 {
        return pixels.to_vec();
    }
    let choose = if is_thicker { f32::max } else { f32::min };
    let mut result = Vec::with_capacity(pixels.len());
    let mut padded = Vec::with_capacity(width + 2 * radius);
    for row in pixels.chunks_exact(width) {
        pad(&mut padded, row, radius);
        result.extend(padded.windows(2 * radius + 1).map(|around| {
            around
                .iter()
                .copied()
                .reduce(|a, b| zip(a, b, choose))
                .unwrap_or_default()
        }));
    }
    result
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FilterImage>();
};

#[cfg(test)]
mod tests {
    use super::*;

    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];

    #[test]
    fn blurs_keep_the_amount_of_paint() {
        for deviation in [0.7, 1.9, 2.0, 2.7, 4.0] {
            let mut row = vec![[0.0; 4]; 101];
            row[50] = RED;
            blur_rows(&mut row, 101, deviation);
            let total: f32 = row.iter().map(|pixel| pixel[3]).sum();
            assert!((total - 1.0).abs() < 1e-3, "{deviation}: {total}");
            // The curve is symmetric around the pixel, and its spread is the one asked for.
            let center: f32 = (0_u8..)
                .zip(&row)
                .map(|(x, pixel)| f32::from(x) * pixel[3])
                .sum();
            assert!((center - 50.0).abs() < 1e-2, "{deviation}: {center}");
            let variance: f32 = (0_u8..)
                .zip(&row)
                .map(|(x, pixel)| (f32::from(x) - 50.0).powi(2) * pixel[3])
                .sum();
            assert!(
                (variance.sqrt() - deviation).abs() < 0.35,
                "{deviation}: {variance}"
            );
        }
    }

    #[test]
    fn pictures_are_combined() {
        let half = [0.0, 0.0, 0.5, 0.5];
        assert_eq!(compose(Operator::Over, half, RED), [0.5, 0.0, 0.5, 1.0]);
        assert_eq!(compose(Operator::In, RED, half), [0.5, 0.0, 0.0, 0.5]);
        assert_eq!(compose(Operator::Out, RED, RED), [0.0; 4]);
        let sum = Operator::Arithmetic([0.0, 0.5, 0.5, 0.0]);
        assert_eq!(compose(sum, RED, half), [0.5, 0.0, 0.25, 0.75]);
        assert_eq!(
            blend(BlendMode::Multiply, RED, [0.0, 1.0, 0.0, 1.0]),
            [0.0, 0.0, 0.0, 1.0]
        );
    }

    #[test]
    fn channels_are_transferred() {
        let table = Transfer::Table(vec![0.0, 1.0, 0.0]);
        assert_eq!(
            [0.0, 0.25, 0.5, 1.0].map(|v| table.apply(v)),
            [0.0, 0.5, 1.0, 0.0]
        );
        let steps = Transfer::Discrete(vec![0.0, 1.0]);
        assert_eq!([0.4, 0.6, 1.0].map(|v| steps.apply(v)), [0.0, 1.0, 1.0]);
    }

    #[test]
    fn rows_become_columns() {
        let pixel = |value: f32| [value; 4];
        let pixels: Vec<[f32; 4]> = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0].map(pixel).to_vec();
        let turned = transposed(&pixels, 3);
        assert_eq!(turned, [1.0, 4.0, 2.0, 5.0, 3.0, 6.0].map(pixel));
        assert_eq!(transposed(&turned, 2), pixels);
        let thick = spread_rows(&pixels, 3, 1.0, true);
        assert_eq!(thick, [2.0, 3.0, 3.0, 5.0, 6.0, 6.0].map(pixel));
    }
}
