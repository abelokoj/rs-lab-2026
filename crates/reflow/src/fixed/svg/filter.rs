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

/// Resolved `<feImage>` content: a page-space [`DisplayList`] plus optional raster `(Image, Matrix)`.
pub(super) type FeImageData = (Arc<DisplayList>, Option<(Image, Matrix)>);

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
/// Largest kernel dimension accepted by `feConvolveMatrix`.
const MAX_CONVOLVE_ORDER: usize = 64;
/// Largest octave count evaluated by `feTurbulence`.
const MAX_TURBULENCE_OCTAVES: usize = 10;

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

/// Boundary sampling mode for `feConvolveMatrix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeMode {
    Duplicate,
    Wrap,
    None,
}

/// Parameters of an `feConvolveMatrix` step.
#[derive(Debug, Clone)]
struct ConvolveSpec {
    order_x: usize,
    order_y: usize,
    kernel: Vec<f32>,
    divisor: f32,
    bias: f32,
    target_x: usize,
    target_y: usize,
    edge_mode: EdgeMode,
    preserve_alpha: bool,
    /// Optional `kernelUnitLength` mapped to page-space `(dx, dy)`.
    unit: Option<(f32, f32)>,
}

/// Parameters of an `feTurbulence` step.
#[derive(Debug, Clone)]
struct TurbulenceSpec {
    freq_x: f64,
    freq_y: f64,
    num_octaves: usize,
    seed: i32,
    stitch_tiles: bool,
    fractal_noise: bool,
    /// Maps filter primitive coordinates to page space.
    prim_to_page: Matrix,
    /// Primitive subregion in filter primitive coordinates (used for `stitchTiles="stitch"`).
    prim_tile: Rect,
}

/// Resolved content of an `feImage` step.
#[derive(Debug, Clone)]
struct FeImageSpec {
    list: Arc<DisplayList>,
    /// Present when backed directly by a raster image `(image, unit_square_to_page)`.
    raster: Option<(Image, Matrix)>,
}

/// Channel selected from `in2` by `feDisplacementMap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelSelector {
    R,
    G,
    B,
    A,
}

impl ChannelSelector {
    fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("R") => Self::R,
            Some("G") => Self::G,
            Some("B") => Self::B,
            _ => Self::A,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::R => 0,
            Self::G => 1,
            Self::B => 2,
            Self::A => 3,
        }
    }
}

/// Parameters of an `feDisplacementMap` step (SVG 1.1, section 15.15).
#[derive(Debug, Clone)]
struct DisplacementSpec {
    scale: f32,
    x_channel: ChannelSelector,
    y_channel: ChannelSelector,
    /// Maps filter primitive displacement vectors to page space.
    prim_to_page: Matrix,
    /// Maximum displacement reach in page space.
    reach: f32,
}

/// Light source child element of `feDiffuseLighting` or `feSpecularLighting`.
#[derive(Debug, Clone, Copy)]
enum LightSource {
    Distant {
        azimuth_deg: f32,
        elevation_deg: f32,
    },
    Point {
        x: f32,
        y: f32,
        z: f32,
    },
    Spot {
        x: f32,
        y: f32,
        z: f32,
        points_at_x: f32,
        points_at_y: f32,
        points_at_z: f32,
        specular_exponent: f32,
        limiting_cone_angle: Option<f32>,
    },
}

/// Whether a lighting primitive computes Lambertian diffuse or Blinn-Phong specular reflection.
#[derive(Debug, Clone, Copy)]
enum LightingKind {
    Diffuse { kd: f32 },
    Specular { ks: f32, exponent: f32 },
}

/// Parameters of an `feDiffuseLighting` or `feSpecularLighting` step (SVG 1.1, sections 15.12 & 15.22).
#[derive(Debug, Clone)]
struct LightingSpec {
    kind: LightingKind,
    surface_scale: f32,
    /// Straight `sRGB` `lighting-color` in `[0.0, 1.0]`.
    color_srgb: [f32; 3],
    light: Option<LightSource>,
    /// Maps filter primitive coordinates to page space.
    prim_to_page: Matrix,
    /// Optional `kernelUnitLength` `(dx, dy)` in filter primitive units.
    kernel_unit: Option<(f32, f32)>,
}

/// What a step computes. Distances are in page space.
#[derive(Debug, Clone)]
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
    Convolve(Box<ConvolveSpec>),
    Turbulence(Box<TurbulenceSpec>),
    Image(Box<FeImageSpec>),
    Displacement(Box<DisplacementSpec>),
    Lighting(Box<LightingSpec>),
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
        let needs_rasterizer = chain_needs_rasterizer(&chain.steps, &source);
        let has_pixel_driver = self.options.rasterizer.is_some() || !needs_rasterizer;
        let can_draw = is_complete && (is_exact || !has_pixel_driver);
        if can_draw {
            if !is_exact {
                self.warn("a filter is approximated, because nothing can draw its pixels");
            }
            for event in events {
                self.out.push(event);
            }
            return;
        }
        let rasterizer = self.options.rasterizer.clone();
        if needs_rasterizer && rasterizer.is_none() {
            self.warn("a filter is too complex and is left out");
            for event in source.events() {
                self.out.push(event.clone());
            }
            return;
        }
        let (steps, has_source_on_top) = without_source_on_top(chain.steps);
        // What the filter moves into view can come from outside of it.
        let reach: f32 = steps.iter().map(|step| step.kind.reach()).sum();
        let area = if steps.iter().any(|step| matches!(step.kind, Kind::Tile)) {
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
            let fe_image = if node.local_name() == "feImage" {
                let (step_area, _) = reader.area(node, &own);
                let prim_rect = reader.prim_area(node, &own);
                let prim_to_page = reader.units.concat(reader.state.transform);
                let vp = if reader.has_box_units {
                    (1.0, 1.0)
                } else {
                    reader.state.viewport
                };
                self.load_fe_image(node, &own, prim_rect, prim_to_page, step_area, vp)
            } else {
                None
            };
            reader.step(node, &own, fe_image);
        }
        for name in reader.unsupported {
            self.warn(format!("unsupported: {name}"));
        }
        Ok(Some(reader.chain))
    }
}

/// Returns whether evaluating `steps` in pixel space requires rasterizing vector display lists.
fn chain_needs_rasterizer(steps: &[Step], source: &DisplayList) -> bool {
    let uses_non_empty_source = !source.is_empty()
        && steps.iter().any(|step| {
            step.inputs
                .iter()
                .any(|inp| matches!(inp, Input::Source | Input::SourceAlpha))
        });
    let uses_vector_fe_image = steps.iter().any(|step| {
        matches!(
            &step.kind,
            Kind::Image(spec) if spec.raster.is_none() && !spec.list.is_empty()
        )
    });
    uses_non_empty_source || uses_vector_fe_image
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

    /// Returns the unclipped primitive subregion in filter primitive coordinates.
    fn prim_area(&self, node: Node<'a>, style: &Style) -> Rect {
        let prim_to_page = self.units.concat(self.state.transform);
        let all = prim_to_page
            .invert()
            .map_or(Rect::INVALID, |inv| inv.transform_rect(self.chain.area));
        let names = ["x", "y", "width", "height"];
        if names.iter().all(|name| node.attr(name).is_none()) {
            return all;
        }
        let side = |name, axis: Axis| {
            let length = Length::parse(node.attr(name)?, style.font_size)?;
            Some(length.resolve(if self.has_box_units {
                1.0
            } else {
                axis.whole(self.state.viewport)
            }))
        };
        let left = side("x", Axis::Across).unwrap_or(all.x0);
        let top = side("y", Axis::Down).unwrap_or(all.y0);
        let right = side("width", Axis::Across).map_or(all.x1, |w| left + w.max(0.0));
        let bottom = side("height", Axis::Down).map_or(all.y1, |h| top + h.max(0.0));
        Rect {
            x0: left,
            y0: top,
            x1: right.max(left),
            y1: bottom.max(top),
        }
    }

    fn step(&mut self, node: Node<'a>, style: &Style, fe_image: Option<FeImageData>) {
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
            "feImage" => {
                let kind = match fe_image {
                    Some((list, raster)) => Kind::Image(Box::new(FeImageSpec { list, raster })),
                    None => Kind::Flood([0.0; 3], 0.0),
                };
                add.step(self, kind, Vec::new());
                self.name(node);
                return;
            }
            "feTurbulence" => {
                let (fx, fy) = pair("baseFrequency");
                let num_octaves = number("numOctaves")
                    .map_or(1_isize, |v| v.trunc() as isize)
                    .clamp(0, MAX_TURBULENCE_OCTAVES as isize)
                    as usize;
                let seed = number("seed").map_or(0_i32, |v| {
                    v.trunc()
                        .clamp(f32::from(i16::MIN) * 65536.0, f32::from(i16::MAX) * 65536.0)
                        as i32
                });
                let stitch_tiles = node.attr("stitchTiles") == Some("stitch");
                let fractal_noise = node.attr("type") == Some("fractalNoise");
                let spec = TurbulenceSpec {
                    freq_x: f64::from(fx.max(0.0)),
                    freq_y: f64::from(fy.max(0.0)),
                    num_octaves,
                    seed,
                    stitch_tiles,
                    fractal_noise,
                    prim_to_page: self.units.concat(self.state.transform),
                    prim_tile: self.prim_area(node, style),
                };
                add.step(self, Kind::Turbulence(Box::new(spec)), Vec::new());
                self.name(node);
                return;
            }
            "feConvolveMatrix" => match self.parse_convolve(node) {
                Some(spec) => Kind::Convolve(Box::new(spec)),
                None => Kind::Pass,
            },
            "feBlend" => {
                let mode = blend_mode(node.attr("mode").unwrap_or("normal")).unwrap_or_default();
                let inputs = vec![self.input(node, "in"), self.input(node, "in2")];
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
            "feDisplacementMap" => {
                let scale = number("scale").unwrap_or(0.0);
                let x_channel = ChannelSelector::parse(node.attr("xChannelSelector"));
                let y_channel = ChannelSelector::parse(node.attr("yChannelSelector"));
                let prim_to_page = self.units.concat(self.state.transform);
                let (rx, ry) = self.sizes(scale.abs() * 0.5, scale.abs() * 0.5);
                let spec = DisplacementSpec {
                    scale,
                    x_channel,
                    y_channel,
                    prim_to_page,
                    reach: rx.hypot(ry),
                };
                let inputs = vec![self.input(node, "in"), self.input(node, "in2")];
                add.step(self, Kind::Displacement(Box::new(spec)), inputs);
                self.name(node);
                return;
            }
            "feDiffuseLighting" => {
                let surface_scale = number("surfaceScale").unwrap_or(1.0);
                let kd = number("diffuseConstant").unwrap_or(1.0).max(0.0);
                let spec = self.build_lighting_spec(
                    node,
                    style,
                    LightingKind::Diffuse { kd },
                    surface_scale,
                );
                Kind::Lighting(Box::new(spec))
            }
            "feSpecularLighting" => {
                let surface_scale = number("surfaceScale").unwrap_or(1.0);
                let ks = number("specularConstant").unwrap_or(1.0).max(0.0);
                let exponent = number("specularExponent").unwrap_or(1.0).clamp(1.0, 128.0);
                let spec = self.build_lighting_spec(
                    node,
                    style,
                    LightingKind::Specular { ks, exponent },
                    surface_scale,
                );
                Kind::Lighting(Box::new(spec))
            }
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

    fn parse_convolve(&self, node: Node<'a>) -> Option<ConvolveSpec> {
        let (ox, oy) = match *numbers(node.attr("order").unwrap_or("3")) {
            [] => (3_isize, 3_isize),
            [both] => (both.trunc() as isize, both.trunc() as isize),
            [x, y, ..] => (x.trunc() as isize, y.trunc() as isize),
        };
        if !(1..=MAX_CONVOLVE_ORDER as isize).contains(&ox)
            || !(1..=MAX_CONVOLVE_ORDER as isize).contains(&oy)
        {
            return None;
        }
        let (order_x, order_y) = (ox as usize, oy as usize);
        let kernel = numbers(node.attr("kernelMatrix")?);
        if kernel.len() != order_x * order_y {
            return None;
        }
        let sum: f32 = kernel.iter().copied().sum();
        let divisor = match node
            .attr("divisor")
            .and_then(|v| numbers(v).first().copied())
        {
            Some(d) if d.abs() > 1e-12 => d,
            Some(_) => return None,
            None => {
                if sum.abs() > 1e-7 {
                    sum
                } else {
                    1.0
                }
            }
        };
        let bias = node
            .attr("bias")
            .and_then(|v| numbers(v).first().copied())
            .unwrap_or(0.0);
        let parse_target = |attr_name: &str, limit: usize| -> Option<usize> {
            match node
                .attr(attr_name)
                .and_then(|v| numbers(v).first().copied())
            {
                None => Some(limit / 2),
                Some(v) => {
                    let t = v.trunc() as isize;
                    (0..limit as isize).contains(&t).then_some(t as usize)
                }
            }
        };
        let target_x = parse_target("targetX", order_x)?;
        let target_y = parse_target("targetY", order_y)?;
        let edge_mode = match node.attr("edgeMode").map(str::trim) {
            Some("wrap") => EdgeMode::Wrap,
            Some("none") => EdgeMode::None,
            _ => EdgeMode::Duplicate,
        };
        let preserve_alpha = node.attr("preserveAlpha").map(str::trim) == Some("true");
        let unit = node.attr("kernelUnitLength").and_then(|raw| {
            let (ux, uy) = match *numbers(raw) {
                [] => return None,
                [both] => (both, both),
                [x, y, ..] => (x, y),
            };
            (ux > 0.0 && uy > 0.0).then(|| self.sizes(ux, uy))
        });
        Some(ConvolveSpec {
            order_x,
            order_y,
            kernel,
            divisor,
            bias,
            target_x,
            target_y,
            edge_mode,
            preserve_alpha,
            unit,
        })
    }

    fn build_lighting_spec(
        &self,
        node: Node<'a>,
        style: &Style,
        kind: LightingKind,
        surface_scale: f32,
    ) -> LightingSpec {
        let light_color = style.own.lighting_color.or_current(style.color);
        let kernel_unit = node.attr("kernelUnitLength").and_then(|raw| {
            let (ux, uy) = match *numbers(raw) {
                [] => return None,
                [both] => (both, both),
                [x, y, ..] => (x, y),
            };
            (ux > 0.0 && uy > 0.0).then_some((ux, uy))
        });
        let light = node
            .elements()
            .filter(|child| is_svg(*child))
            .find_map(parse_light_source);
        LightingSpec {
            kind,
            surface_scale,
            color_srgb: light_color.rgb,
            light,
            prim_to_page: self.units.concat(self.state.transform),
            kernel_unit,
        }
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
        self.steps.iter().any(|step| {
            matches!(
                step.kind,
                Kind::Flood(..) | Kind::Turbulence(..) | Kind::Image(..)
            )
        })
    }
}

impl Kind {
    /// How far a step can move paint.
    fn reach(&self) -> f32 {
        match self {
            Self::Offset(moved) => moved.x.hypot(moved.y),
            Self::Blur(across, down) => 3.0 * across.max(*down),
            Self::Morphology(across, down) => across.max(*down).max(0.0),
            Self::Convolve(spec) => {
                let span = spec.order_x.max(spec.order_y) as f32;
                match spec.unit {
                    Some((ux, uy)) => ux.max(uy) * span,
                    None => span,
                }
            }
            Self::Displacement(spec) => spec.reach,
            _ => 0.0,
        }
    }
}

fn parse_light_source(node: Node<'_>) -> Option<LightSource> {
    let num = |name: &str, default: f32| {
        node.attr(name)
            .and_then(|v| numbers(v).first().copied())
            .unwrap_or(default)
    };
    match node.local_name() {
        "feDistantLight" => Some(LightSource::Distant {
            azimuth_deg: num("azimuth", 0.0),
            elevation_deg: num("elevation", 0.0),
        }),
        "fePointLight" => Some(LightSource::Point {
            x: num("x", 0.0),
            y: num("y", 0.0),
            z: num("z", 0.0),
        }),
        "feSpotLight" => Some(LightSource::Spot {
            x: num("x", 0.0),
            y: num("y", 0.0),
            z: num("z", 0.0),
            points_at_x: num("pointsAtX", 0.0),
            points_at_y: num("pointsAtY", 0.0),
            points_at_z: num("pointsAtZ", 0.0),
            specular_exponent: num("specularExponent", 1.0),
            limiting_cone_angle: node
                .attr("limitingConeAngle")
                .and_then(|v| numbers(v).first().copied()),
        }),
        _ => None,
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
            Kind::Image(spec) => {
                for event in spec.list.events() {
                    self.push(event.clone())?;
                }
            }
            Kind::Turbulence(_) => {
                self.is_exact = false;
            }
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
            | Kind::Morphology(..)
            | Kind::Convolve(_)
            | Kind::Displacement(_)
            | Kind::Lighting(_) => {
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
    rasterizer: Option<Arc<dyn Rasterizer>>,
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
        let source = if self.source.is_empty() {
            Rc::new(Layer {
                pixels: vec![[0.0; 4]; count],
                is_light: false,
            })
        } else if let Some(rasterizer) = &self.rasterizer {
            let to_pixels = self.to_pixels();
            let drawn = rasterizer.rasterize(&self.source, to_pixels, self.size, cancel);
            cancel.check()?;
            let drawn = drawn
                .filter(|drawn| drawn.len() == bytes)
                .ok_or(ImageSourceError::Invalid("the source of a filter"))?;
            Rc::new(Layer {
                pixels: bytes_to_layer_pixels(&drawn),
                is_light: false,
            })
        } else {
            Rc::new(Layer {
                pixels: vec![[0.0; 4]; count],
                is_light: false,
            })
        };
        let result = self.compute(&source, count, request.limit, cancel)?;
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

fn bytes_to_layer_pixels(drawn: &[u8]) -> Vec<[f32; 4]> {
    drawn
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
        .collect()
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
        limit: usize,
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
            let mut pixels = self.run(step, &inputs, &empty, limit, cancel)?;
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
        limit: usize,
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
                vec![[own(red), own(green), own(blue), *alpha]; empty.pixels.len()]
            }
            Kind::Image(spec) => {
                self.run_fe_image(spec, step.is_light, &empty.pixels, limit, cancel)?
            }
            Kind::Turbulence(spec) => self.run_turbulence(spec, cancel)?,
            Kind::Convolve(spec) => {
                let (step_x, step_y) = match spec.unit {
                    Some((ux, uy)) => (
                        (ux * scale.a).round().max(1.0) as isize,
                        (uy * scale.d).round().max(1.0) as isize,
                    ),
                    None => (1, 1),
                };
                convolve_pixels(
                    first,
                    self.size.0 as usize,
                    self.size.1 as usize,
                    spec,
                    (step_x, step_y),
                    cancel,
                )?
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
            Kind::Displacement(spec) => displace_pixels(
                first,
                second,
                self.size.0 as usize,
                self.size.1 as usize,
                spec,
                scale,
                cancel,
            )?,
            Kind::Lighting(spec) => lighting_pixels(
                first,
                self.size.0 as usize,
                self.size.1 as usize,
                spec,
                step.is_light,
                scale,
                cancel,
            )?,
            Kind::Pass => first.clone(),
        })
    }

    fn run_fe_image(
        &self,
        spec: &FeImageSpec,
        is_light: bool,
        empty: &[[f32; 4]],
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<Vec<[f32; 4]>, Cancelled> {
        if let Some((image, unit_to_page)) = &spec.raster {
            let Some(pixels_to_unit) = unit_to_page.concat(self.to_pixels()).invert() else {
                return Ok(empty.to_vec());
            };
            let req = ImageRequest { reduce: 0, limit };
            let Ok(raster) = image.decode(req, cancel) else {
                cancel.check()?;
                return Ok(empty.to_vec());
            };
            if raster.width == 0 || raster.height == 0 {
                return Ok(empty.to_vec());
            }
            let (width, height) = (self.size.0 as usize, self.size.1 as usize);
            let mut out = vec![[0.0; 4]; width * height];
            for y in 0..height {
                if y % 32 == 0 {
                    cancel.check()?;
                }
                for x in 0..width {
                    let uv =
                        pixels_to_unit.transform_point(Point::new(x as f32 + 0.5, y as f32 + 0.5));
                    if (0.0..=1.0).contains(&uv.x) && (0.0..=1.0).contains(&uv.y) {
                        let ix = ((uv.x * raster.width as f32).floor() as usize)
                            .min(raster.width as usize - 1);
                        let iy = (((1.0 - uv.y) * raster.height as f32).floor() as usize)
                            .min(raster.height as usize - 1);
                        let mut rgba = sample_raster(&raster, ix, iy);
                        if is_light {
                            rgba[0] = to_linear(rgba[0]);
                            rgba[1] = to_linear(rgba[1]);
                            rgba[2] = to_linear(rgba[2]);
                        }
                        out[y * width + x] = multiplied(rgba);
                    }
                }
            }
            return Ok(out);
        }

        if spec.list.is_empty() {
            return Ok(empty.to_vec());
        }
        let Some(rasterizer) = &self.rasterizer else {
            return Ok(empty.to_vec());
        };
        let bytes = empty.len() * 4;
        let Some(drawn) = rasterizer
            .rasterize(&spec.list, self.to_pixels(), self.size, cancel)
            .filter(|d| d.len() == bytes)
        else {
            cancel.check()?;
            return Ok(empty.to_vec());
        };
        let layer = Layer {
            pixels: bytes_to_layer_pixels(&drawn),
            is_light: false,
        };
        Ok(if is_light {
            layer.converted(true).pixels
        } else {
            layer.pixels
        })
    }

    fn run_turbulence(
        &self,
        spec: &TurbulenceSpec,
        cancel: &CancelToken,
    ) -> Result<Vec<[f32; 4]>, Cancelled> {
        let (width, height) = (self.size.0 as usize, self.size.1 as usize);
        let Some(pixels_to_prim) = spec.prim_to_page.concat(self.to_pixels()).invert() else {
            return Ok(vec![[0.0; 4]; width * height]);
        };
        let generator = PerlinGenerator::new(spec.seed);
        let mut out = Vec::with_capacity(width * height);
        for y in 0..height {
            if y % 32 == 0 {
                cancel.check()?;
            }
            for x in 0..width {
                let pt = pixels_to_prim.transform_point(Point::new(x as f32 + 0.5, y as f32 + 0.5));
                let rgba = generator.evaluate(f64::from(pt.x), f64::from(pt.y), spec);
                out.push(multiplied(rgba));
            }
        }
        Ok(out)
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

/// Extracts one straight `[r, g, b, a]` sample in `0.0..=1.0` from a decoded [`Raster`].
fn sample_raster(raster: &Raster, x: usize, y: usize) -> [f32; 4] {
    let comps = usize::from(raster.components);
    let stride = comps + usize::from(raster.has_alpha);
    if stride == 0 {
        return [0.0; 4];
    }
    let idx = (y * raster.width as usize + x) * stride;
    let get = |offset: usize| -> f32 {
        match &raster.samples {
            RasterSamples::Eight(v) => v.get(idx + offset).map_or(0.0, |&b| f32::from(b) / 255.0),
            RasterSamples::Sixteen(v) => {
                v.get(idx + offset).map_or(0.0, |&w| f32::from(w) / 65535.0)
            }
        }
    };
    let alpha = if raster.has_alpha { get(comps) } else { 1.0 };
    match comps {
        1 => {
            let g = get(0);
            [g, g, g, alpha]
        }
        3 => [get(0), get(1), get(2), alpha],
        4 => {
            let (c, m, y_ch, k) = (get(0), get(1), get(2), get(3));
            [
                (1.0 - c) * (1.0 - k),
                (1.0 - m) * (1.0 - k),
                (1.0 - y_ch) * (1.0 - k),
                alpha,
            ]
        }
        _ => [0.0, 0.0, 0.0, alpha],
    }
}

/// Evaluates `feDisplacementMap` per SVG 1.1 section 15.15.
fn displace_pixels(
    src: &[[f32; 4]],
    map: &[[f32; 4]],
    width: usize,
    height: usize,
    spec: &DisplacementSpec,
    page_to_pixels: Matrix,
    cancel: &CancelToken,
) -> Result<Vec<[f32; 4]>, Cancelled> {
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let prim_to_pixels = spec.prim_to_page.concat(page_to_pixels);
    let x_idx = spec.x_channel.index();
    let y_idx = spec.y_channel.index();
    let (w_i, h_i) = (width as isize, height as isize);
    let mut out = vec![[0.0; 4]; src.len()];

    for y in 0..height {
        if y % 32 == 0 {
            cancel.check()?;
        }
        let row_off = y * width;
        for x in 0..width {
            let disp_px = map.get(row_off + x).copied().unwrap_or_default();
            let dx_prim = spec.scale * (disp_px[x_idx] - 0.5);
            let dy_prim = spec.scale * (disp_px[y_idx] - 0.5);
            let delta = prim_to_pixels.transform_vector(Point::new(dx_prim, dy_prim));
            let sx = (x as f32 + delta.x).round() as isize;
            let sy = (y as f32 + delta.y).round() as isize;
            if (0..w_i).contains(&sx) && (0..h_i).contains(&sy) {
                out[row_off + x] = src[(sy as usize) * width + (sx as usize)];
            }
        }
    }
    Ok(out)
}

/// Evaluates `feDiffuseLighting` and `feSpecularLighting` per SVG 1.1 sections 15.12 and 15.22.
fn lighting_pixels(
    src: &[[f32; 4]],
    width: usize,
    height: usize,
    spec: &LightingSpec,
    is_light: bool,
    page_to_pixels: Matrix,
    cancel: &CancelToken,
) -> Result<Vec<[f32; 4]>, Cancelled> {
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let prim_to_pixels = spec.prim_to_page.concat(page_to_pixels);
    let Some(pixels_to_prim) = prim_to_pixels.invert() else {
        return Ok(vec![[0.0; 4]; src.len()]);
    };
    let light_rgb = if is_light {
        spec.color_srgb.map(to_linear)
    } else {
        spec.color_srgb
    };
    let Some(light_source) = spec.light else {
        let fallback = match spec.kind {
            LightingKind::Diffuse { .. } => [0.0, 0.0, 0.0, 1.0],
            LightingKind::Specular { .. } => [0.0; 4],
        };
        return Ok(vec![fallback; src.len()]);
    };

    // Pixel step in filter primitive units (used for finite-difference surface gradients and sampling).
    let px_vec_x = pixels_to_prim.transform_vector(Point::new(1.0, 0.0));
    let px_vec_y = pixels_to_prim.transform_vector(Point::new(0.0, 1.0));
    let base_dx = px_vec_x.x.hypot(px_vec_x.y).max(1e-6);
    let base_dy = px_vec_y.x.hypot(px_vec_y.y).max(1e-6);
    let (step_x, step_y, dx, dy) = match spec.kernel_unit {
        Some((ux, uy)) => {
            let sx = (ux / base_dx).round().max(1.0) as isize;
            let sy = (uy / base_dy).round().max(1.0) as isize;
            (sx, sy, sx as f32 * base_dx, sy as f32 * base_dy)
        }
        None => (1_isize, 1_isize, base_dx, base_dy),
    };

    let (w_i, h_i) = (width as isize, height as isize);
    let alpha_at = |x: isize, y: isize| -> f32 {
        let cx = x.clamp(0, w_i - 1) as usize;
        let cy = y.clamp(0, h_i - 1) as usize;
        src[cy * width + cx][3]
    };

    let mut out = vec![[0.0; 4]; src.len()];
    for y in 0..height {
        if y % 16 == 0 {
            cancel.check()?;
        }
        let yi = y as isize;
        for x in 0..width {
            let xi = x as isize;
            let normal = surface_normal(
                xi,
                yi,
                w_i,
                h_i,
                (step_x, step_y),
                (dx, dy),
                spec.surface_scale,
                &alpha_at,
            );
            let prim_pt =
                pixels_to_prim.transform_point(Point::new(x as f32 + 0.5, y as f32 + 0.5));
            let surface_z = spec.surface_scale * alpha_at(xi, yi);
            let (l_vec, spot_factor) = light_vector_and_intensity(light_source, prim_pt, surface_z);
            let eff_light = [
                light_rgb[0] * spot_factor,
                light_rgb[1] * spot_factor,
                light_rgb[2] * spot_factor,
            ];

            out[y * width + x] = match spec.kind {
                LightingKind::Diffuse { kd } => {
                    let n_dot_l = dot3(normal, l_vec).max(0.0);
                    let factor = kd * n_dot_l;
                    [
                        (factor * eff_light[0]).clamp(0.0, 1.0),
                        (factor * eff_light[1]).clamp(0.0, 1.0),
                        (factor * eff_light[2]).clamp(0.0, 1.0),
                        1.0,
                    ]
                }
                LightingKind::Specular { ks, exponent } => {
                    let h_vec = normalize3([l_vec[0], l_vec[1], l_vec[2] + 1.0]);
                    let n_dot_h = dot3(normal, h_vec).max(0.0);
                    let factor = if n_dot_h > 0.0 {
                        ks * n_dot_h.powf(exponent)
                    } else {
                        0.0
                    };
                    let rs = (factor * eff_light[0]).clamp(0.0, 1.0);
                    let gs = (factor * eff_light[1]).clamp(0.0, 1.0);
                    let bs = (factor * eff_light[2]).clamp(0.0, 1.0);
                    let a_s = rs.max(gs).max(bs);
                    [rs, gs, bs, a_s]
                }
            };
        }
    }
    Ok(out)
}

/// Computes the SVG 1.1 section 15.12 3x3 / boundary Sobel surface normal `N`.
#[expect(
    clippy::too_many_arguments,
    reason = "private pixel normal helper taking grid bounds, steps, spacing, scale, and alpha sampler"
)]
fn surface_normal(
    x: isize,
    y: isize,
    w: isize,
    h: isize,
    (sx, sy): (isize, isize),
    (dx, dy): (f32, f32),
    surface_scale: f32,
    alpha: &dyn Fn(isize, isize) -> f32,
) -> [f32; 3] {
    let has_left = x - sx >= 0;
    let has_right = x + sx < w;
    let has_top = y - sy >= 0;
    let has_bottom = y + sy < h;

    let gx = match (has_left, has_right, has_top, has_bottom) {
        (false, false, _, _) => 0.0,
        (false, true, false, true) => {
            (2.0 * (alpha(x + sx, y) - alpha(x, y)) + (alpha(x + sx, y + sy) - alpha(x, y + sy)))
                / (3.0 * dx)
        }
        (false, true, true, false) => {
            ((alpha(x + sx, y - sy) - alpha(x, y - sy)) + 2.0 * (alpha(x + sx, y) - alpha(x, y)))
                / (3.0 * dx)
        }
        (false, true, true, true) => {
            ((alpha(x + sx, y - sy) - alpha(x, y - sy))
                + 2.0 * (alpha(x + sx, y) - alpha(x, y))
                + (alpha(x + sx, y + sy) - alpha(x, y + sy)))
                / (4.0 * dx)
        }
        (true, false, false, true) => {
            (2.0 * (alpha(x, y) - alpha(x - sx, y)) + (alpha(x, y + sy) - alpha(x - sx, y + sy)))
                / (3.0 * dx)
        }
        (true, false, true, false) => {
            ((alpha(x, y - sy) - alpha(x - sx, y - sy)) + 2.0 * (alpha(x, y) - alpha(x - sx, y)))
                / (3.0 * dx)
        }
        (true, false, true, true) => {
            ((alpha(x, y - sy) - alpha(x - sx, y - sy))
                + 2.0 * (alpha(x, y) - alpha(x - sx, y))
                + (alpha(x, y + sy) - alpha(x - sx, y + sy)))
                / (4.0 * dx)
        }
        (true, true, false, true) => {
            (2.0 * (alpha(x + sx, y) - alpha(x - sx, y))
                + (alpha(x + sx, y + sy) - alpha(x - sx, y + sy)))
                / (6.0 * dx)
        }
        (true, true, true, false) => {
            ((alpha(x + sx, y - sy) - alpha(x - sx, y - sy))
                + 2.0 * (alpha(x + sx, y) - alpha(x - sx, y)))
                / (6.0 * dx)
        }
        (true, true, false, false) => (alpha(x + sx, y) - alpha(x - sx, y)) / (2.0 * dx),
        (true, true, true, true) => {
            ((alpha(x + sx, y - sy) + 2.0 * alpha(x + sx, y) + alpha(x + sx, y + sy))
                - (alpha(x - sx, y - sy) + 2.0 * alpha(x - sx, y) + alpha(x - sx, y + sy)))
                / (8.0 * dx)
        }
        (false, true, false, false) => (alpha(x + sx, y) - alpha(x, y)) / dx,
        (true, false, false, false) => (alpha(x, y) - alpha(x - sx, y)) / dx,
    };

    let gy = match (has_top, has_bottom, has_left, has_right) {
        (false, false, _, _) => 0.0,
        (false, true, false, true) => {
            (2.0 * (alpha(x, y + sy) - alpha(x, y)) + (alpha(x + sx, y + sy) - alpha(x + sx, y)))
                / (3.0 * dy)
        }
        (false, true, true, false) => {
            ((alpha(x - sx, y + sy) - alpha(x - sx, y)) + 2.0 * (alpha(x, y + sy) - alpha(x, y)))
                / (3.0 * dy)
        }
        (false, true, true, true) => {
            ((alpha(x - sx, y + sy) - alpha(x - sx, y))
                + 2.0 * (alpha(x, y + sy) - alpha(x, y))
                + (alpha(x + sx, y + sy) - alpha(x + sx, y)))
                / (4.0 * dy)
        }
        (true, false, false, true) => {
            (2.0 * (alpha(x, y) - alpha(x, y - sy)) + (alpha(x + sx, y) - alpha(x + sx, y - sy)))
                / (3.0 * dy)
        }
        (true, false, true, false) => {
            ((alpha(x - sx, y) - alpha(x - sx, y - sy)) + 2.0 * (alpha(x, y) - alpha(x, y - sy)))
                / (3.0 * dy)
        }
        (true, false, true, true) => {
            ((alpha(x - sx, y) - alpha(x - sx, y - sy))
                + 2.0 * (alpha(x, y) - alpha(x, y - sy))
                + (alpha(x + sx, y) - alpha(x + sx, y - sy)))
                / (4.0 * dy)
        }
        (true, true, false, true) => {
            (2.0 * (alpha(x, y + sy) - alpha(x, y - sy))
                + (alpha(x + sx, y + sy) - alpha(x + sx, y - sy)))
                / (6.0 * dy)
        }
        (true, true, true, false) => {
            ((alpha(x - sx, y + sy) - alpha(x - sx, y - sy))
                + 2.0 * (alpha(x, y + sy) - alpha(x, y - sy)))
                / (6.0 * dy)
        }
        (true, true, false, false) => (alpha(x, y + sy) - alpha(x, y - sy)) / (2.0 * dy),
        (true, true, true, true) => {
            ((alpha(x - sx, y + sy) + 2.0 * alpha(x, y + sy) + alpha(x + sx, y + sy))
                - (alpha(x - sx, y - sy) + 2.0 * alpha(x, y - sy) + alpha(x + sx, y - sy)))
                / (8.0 * dy)
        }
        (false, true, false, false) => (alpha(x, y + sy) - alpha(x, y)) / dy,
        (true, false, false, false) => (alpha(x, y) - alpha(x, y - sy)) / dy,
    };

    normalize3([-surface_scale * gx, -surface_scale * gy, 1.0])
}

fn light_vector_and_intensity(
    source: LightSource,
    prim_pt: Point,
    surface_z: f32,
) -> ([f32; 3], f32) {
    match source {
        LightSource::Distant {
            azimuth_deg,
            elevation_deg,
        } => {
            let (sin_az, cos_az) = azimuth_deg.to_radians().sin_cos();
            let (sin_el, cos_el) = elevation_deg.to_radians().sin_cos();
            ([cos_az * cos_el, sin_az * cos_el, sin_el], 1.0)
        }
        LightSource::Point { x, y, z } => (
            normalize3([x - prim_pt.x, y - prim_pt.y, z - surface_z]),
            1.0,
        ),
        LightSource::Spot {
            x,
            y,
            z,
            points_at_x,
            points_at_y,
            points_at_z,
            specular_exponent,
            limiting_cone_angle,
        } => {
            let l_vec = normalize3([x - prim_pt.x, y - prim_pt.y, z - surface_z]);
            let s_vec = normalize3([points_at_x - x, points_at_y - y, points_at_z - z]);
            let neg_l_dot_s = -dot3(l_vec, s_vec);
            if neg_l_dot_s <= 0.0 {
                return (l_vec, 0.0);
            }
            if let Some(cone) = limiting_cone_angle {
                let cos_limit = cone.abs().to_radians().cos();
                if neg_l_dot_s < cos_limit {
                    return (l_vec, 0.0);
                }
            }
            (l_vec, neg_l_dot_s.powf(specular_exponent.max(0.0)))
        }
    }
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-12 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 0.0, 1.0]
    }
}

/// Evaluates `feConvolveMatrix` per SVG 1.1 section 15.13.
fn convolve_pixels(
    pixels: &[[f32; 4]],
    width: usize,
    height: usize,
    spec: &ConvolveSpec,
    (step_x, step_y): (isize, isize),
    cancel: &CancelToken,
) -> Result<Vec<[f32; 4]>, Cancelled> {
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let (w_i, h_i) = (width as isize, height as isize);
    let tx = spec.target_x as isize;
    let ty = spec.target_y as isize;
    let inv_div = 1.0 / spec.divisor;

    let fetch = |sx: isize, sy: isize| -> [f32; 4] {
        let (cx, cy) = match spec.edge_mode {
            EdgeMode::Duplicate => (sx.clamp(0, w_i - 1), sy.clamp(0, h_i - 1)),
            EdgeMode::Wrap => (sx.rem_euclid(w_i), sy.rem_euclid(h_i)),
            EdgeMode::None => {
                if !(0..w_i).contains(&sx) || !(0..h_i).contains(&sy) {
                    return [0.0; 4];
                }
                (sx, sy)
            }
        };
        pixels[(cy as usize) * width + (cx as usize)]
    };

    let mut out = vec![[0.0; 4]; pixels.len()];
    for y in 0..height {
        if y % 16 == 0 {
            cancel.check()?;
        }
        let yi = y as isize;
        for x in 0..width {
            let xi = x as isize;
            if spec.preserve_alpha {
                let mut acc = [0.0_f32; 3];
                for ky in 0..spec.order_y {
                    let sy = yi + (ty - ky as isize) * step_y;
                    let row_off = ky * spec.order_x;
                    for kx in 0..spec.order_x {
                        let sx = xi + (tx - kx as isize) * step_x;
                        let weight = spec.kernel[row_off + kx];
                        let sample = straight(fetch(sx, sy));
                        acc[0] += sample[0] * weight;
                        acc[1] += sample[1] * weight;
                        acc[2] += sample[2] * weight;
                    }
                }
                let orig_a = pixels[y * width + x][3];
                let r = (acc[0] * inv_div + spec.bias).clamp(0.0, 1.0);
                let g = (acc[1] * inv_div + spec.bias).clamp(0.0, 1.0);
                let b = (acc[2] * inv_div + spec.bias).clamp(0.0, 1.0);
                out[y * width + x] = multiplied([r, g, b, orig_a]);
            } else {
                let mut acc = [0.0_f32; 4];
                for ky in 0..spec.order_y {
                    let sy = yi + (ty - ky as isize) * step_y;
                    let row_off = ky * spec.order_x;
                    for kx in 0..spec.order_x {
                        let sx = xi + (tx - kx as isize) * step_x;
                        let weight = spec.kernel[row_off + kx];
                        let sample = fetch(sx, sy);
                        acc[0] += sample[0] * weight;
                        acc[1] += sample[1] * weight;
                        acc[2] += sample[2] * weight;
                        acc[3] += sample[3] * weight;
                    }
                }
                let a = (acc[3] * inv_div + spec.bias).clamp(0.0, 1.0);
                let r = (acc[0] * inv_div + spec.bias).clamp(0.0, a);
                let g = (acc[1] * inv_div + spec.bias).clamp(0.0, a);
                let b = (acc[2] * inv_div + spec.bias).clamp(0.0, a);
                out[y * width + x] = [r, g, b, a];
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Standard SVG 1.1 section 15.24 Perlin Turbulence / Fractal Noise Generator
// ---------------------------------------------------------------------------

const PERLIN_B_SIZE: usize = 0x100;
const PERLIN_N: i64 = 0x1000;
const RAND_M: i64 = 2_147_483_647;
const RAND_A: i64 = 16_807;
const RAND_Q: i64 = 127_773;
const RAND_R: i64 = 2_836;

#[derive(Clone, Copy)]
struct StitchInfo {
    width: usize,
    height: usize,
    wrap_x: i64,
    wrap_y: i64,
}

struct PerlinGenerator {
    lattice: [usize; PERLIN_B_SIZE * 2 + 2],
    gradient: [[[f64; 2]; PERLIN_B_SIZE * 2 + 2]; 4],
}

impl PerlinGenerator {
    fn new(seed: i32) -> Self {
        let mut s = i64::from(seed);
        if s <= 0 {
            s = -(s % (RAND_M - 1)) + 1;
        }
        if s > RAND_M - 1 {
            s = RAND_M - 1;
        }
        let next_rand = |state: &mut i64| -> i64 {
            let mut res = RAND_A * (*state % RAND_Q) - RAND_R * (*state / RAND_Q);
            if res <= 0 {
                res += RAND_M;
            }
            *state = res;
            res
        };

        let mut lattice = [0_usize; PERLIN_B_SIZE * 2 + 2];
        let mut gradient = [[[0.0_f64; 2]; PERLIN_B_SIZE * 2 + 2]; 4];
        let span = 2 * PERLIN_B_SIZE as i64;
        let half = PERLIN_B_SIZE as i64;

        for (i, slot) in lattice.iter_mut().enumerate().take(PERLIN_B_SIZE) {
            *slot = i;
        }
        for channel_grad in &mut gradient {
            for entry in channel_grad.iter_mut().take(PERLIN_B_SIZE) {
                let (gx, gy, len) = loop {
                    let rx = (next_rand(&mut s) % span - half) as f64 / half as f64;
                    let ry = (next_rand(&mut s) % span - half) as f64 / half as f64;
                    let l2 = rx * rx + ry * ry;
                    if l2 > 0.0 {
                        break (rx, ry, l2.sqrt());
                    }
                };
                *entry = [gx / len, gy / len];
            }
        }
        for i in (1..PERLIN_B_SIZE).rev() {
            let j = (next_rand(&mut s) as usize) % PERLIN_B_SIZE;
            lattice.swap(i, j);
        }
        for i in 0..(PERLIN_B_SIZE + 2) {
            lattice[PERLIN_B_SIZE + i] = lattice[i];
            for ch in &mut gradient {
                ch[PERLIN_B_SIZE + i] = ch[i];
            }
        }

        Self { lattice, gradient }
    }

    fn noise2(&self, channel: usize, vec_x: f64, vec_y: f64, stitch: Option<StitchInfo>) -> f64 {
        let tx = vec_x + PERLIN_N as f64;
        let fl_x = tx.floor();
        let mut bx0 = fl_x as i64;
        let mut bx1 = bx0 + 1;
        let rx0 = tx - fl_x;
        let rx1 = rx0 - 1.0;

        let ty = vec_y + PERLIN_N as f64;
        let fl_y = ty.floor();
        let mut by0 = fl_y as i64;
        let mut by1 = by0 + 1;
        let ry0 = ty - fl_y;
        let ry1 = ry0 - 1.0;

        if let Some(st) = stitch {
            if st.width > 0 {
                let w = st.width as i64;
                let lo = st.wrap_x - w;
                bx0 = lo + (bx0 - lo).rem_euclid(w);
                bx1 = lo + (bx1 - lo).rem_euclid(w);
            }
            if st.height > 0 {
                let h = st.height as i64;
                let lo = st.wrap_y - h;
                by0 = lo + (by0 - lo).rem_euclid(h);
                by1 = lo + (by1 - lo).rem_euclid(h);
            }
        }

        let b_x0 = (bx0 & 0xff) as usize;
        let b_x1 = (bx1 & 0xff) as usize;
        let b_y0 = (by0 & 0xff) as usize;
        let b_y1 = (by1 & 0xff) as usize;

        let i = self.lattice[b_x0];
        let j = self.lattice[b_x1];
        let b00 = self.lattice[i + b_y0];
        let b10 = self.lattice[j + b_y0];
        let b01 = self.lattice[i + b_y1];
        let b11 = self.lattice[j + b_y1];

        let sx = rx0 * rx0 * (3.0 - 2.0 * rx0);
        let sy = ry0 * ry0 * (3.0 - 2.0 * ry0);
        let lerp = |t: f64, a: f64, b: f64| a + t * (b - a);

        let g = &self.gradient[channel];
        let u0 = rx0 * g[b00][0] + ry0 * g[b00][1];
        let v0 = rx1 * g[b10][0] + ry0 * g[b10][1];
        let a = lerp(sx, u0, v0);

        let u1 = rx0 * g[b01][0] + ry1 * g[b01][1];
        let v1 = rx1 * g[b11][0] + ry1 * g[b11][1];
        let b = lerp(sx, u1, v1);

        lerp(sy, a, b)
    }

    /// Evaluates straight `[r, g, b, a]` in `0.0..=1.0` at filter primitive point `(px, py)`.
    fn evaluate(&self, px: f64, py: f64, spec: &TurbulenceSpec) -> [f32; 4] {
        let mut base_fx = spec.freq_x;
        let mut base_fy = spec.freq_y;
        let tile_w = f64::from(spec.prim_tile.width());
        let tile_h = f64::from(spec.prim_tile.height());
        let tile_x = f64::from(spec.prim_tile.x0);
        let tile_y = f64::from(spec.prim_tile.y0);

        let initial_stitch = if spec.stitch_tiles && tile_w > 0.0 && tile_h > 0.0 {
            if base_fx != 0.0 {
                let lo = (tile_w * base_fx).floor() / tile_w;
                let hi = (tile_w * base_fx).ceil() / tile_w;
                base_fx = if lo > 0.0 && base_fx / lo < hi / base_fx {
                    lo
                } else {
                    hi
                };
            }
            if base_fy != 0.0 {
                let lo = (tile_h * base_fy).floor() / tile_h;
                let hi = (tile_h * base_fy).ceil() / tile_h;
                base_fy = if lo > 0.0 && base_fy / lo < hi / base_fy {
                    lo
                } else {
                    hi
                };
            }
            let w = (tile_w * base_fx + 0.5).floor().max(0.0) as usize;
            let h = (tile_h * base_fy + 0.5).floor().max(0.0) as usize;
            Some(StitchInfo {
                width: w,
                height: h,
                wrap_x: (tile_x * base_fx).floor() as i64 + PERLIN_N + w as i64,
                wrap_y: (tile_y * base_fy).floor() as i64 + PERLIN_N + h as i64,
            })
        } else {
            None
        };

        let mut out = [0.0_f32; 4];
        for (ch, slot) in out.iter_mut().enumerate() {
            let mut sum = 0.0_f64;
            let mut vx = px * base_fx;
            let mut vy = py * base_fy;
            let mut ratio = 1.0_f64;
            let mut stitch = initial_stitch;
            for _ in 0..spec.num_octaves {
                let n = self.noise2(ch, vx, vy, stitch);
                if spec.fractal_noise {
                    sum += n / ratio;
                } else {
                    sum += n.abs() / ratio;
                }
                vx *= 2.0;
                vy *= 2.0;
                ratio *= 2.0;
                if let Some(st) = &mut stitch {
                    st.width = st.width.saturating_mul(2);
                    st.height = st.height.saturating_mul(2);
                    st.wrap_x = 2 * st.wrap_x - PERLIN_N;
                    st.wrap_y = 2 * st.wrap_y - PERLIN_N;
                }
            }
            let val = if spec.fractal_noise {
                sum * 0.5 + 0.5
            } else {
                sum
            };
            *slot = (val as f32).clamp(0.0, 1.0);
        }
        out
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

/// Blends two premultiplied RGBA pixels using separable or non-separable W3C blend modes.
fn blend(mode: BlendMode, top: [f32; 4], below: [f32; 4]) -> [f32; 4] {
    let (a, b) = (straight(top), straight(below));
    let mixed_rgb = if mode.is_separable() {
        [
            blend_channel(mode, a[0], b[0]),
            blend_channel(mode, a[1], b[1]),
            blend_channel(mode, a[2], b[2]),
        ]
    } else {
        blend_non_separable(mode, [a[0], a[1], a[2]], [b[0], b[1], b[2]])
    };
    let mut result = [0.0; 4];
    for c in 0..3 {
        result[c] = (1.0 - below[3]) * top[3] * a[c]
            + (1.0 - top[3]) * below[3] * b[c]
            + top[3] * below[3] * mixed_rgb[c];
    }
    result[3] = top[3] + below[3] * (1.0 - top[3]);
    result
}

/// Non-separable HSL blend modes from W3C Compositing and Blending Level 1 section 10.2.
fn blend_non_separable(mode: BlendMode, cs: [f32; 3], cb: [f32; 3]) -> [f32; 3] {
    let lum = |c: [f32; 3]| 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
    let clip_color = |mut c: [f32; 3]| -> [f32; 3] {
        let l = lum(c);
        let n = c[0].min(c[1]).min(c[2]);
        let x = c[0].max(c[1]).max(c[2]);
        if n < 0.0 && (l - n) > 1e-7 {
            for ch in &mut c {
                *ch = l + ((*ch - l) * l) / (l - n);
            }
        }
        if x > 1.0 && (x - l) > 1e-7 {
            for ch in &mut c {
                *ch = l + ((*ch - l) * (1.0 - l)) / (x - l);
            }
        }
        c.map(|v| v.clamp(0.0, 1.0))
    };
    let set_lum = |c: [f32; 3], l: f32| -> [f32; 3] {
        let d = l - lum(c);
        clip_color([c[0] + d, c[1] + d, c[2] + d])
    };
    let sat = |c: [f32; 3]| c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2]);
    let set_sat = |c: [f32; 3], s: f32| -> [f32; 3] {
        let mut idx = [0_usize, 1, 2];
        if c[idx[0]] > c[idx[1]] {
            idx.swap(0, 1);
        }
        if c[idx[1]] > c[idx[2]] {
            idx.swap(1, 2);
        }
        if c[idx[0]] > c[idx[1]] {
            idx.swap(0, 1);
        }
        let (i_min, i_mid, i_max) = (idx[0], idx[1], idx[2]);
        let mut out = [0.0_f32; 3];
        if c[i_max] > c[i_min] + 1e-7 {
            out[i_mid] = ((c[i_mid] - c[i_min]) * s) / (c[i_max] - c[i_min]);
            out[i_max] = s;
        }
        out[i_min] = 0.0;
        out
    };

    match mode {
        BlendMode::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        BlendMode::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        BlendMode::Color => set_lum(cs, lum(cb)),
        BlendMode::Luminosity => set_lum(cb, lum(cs)),
        _ => cs,
    }
}

/// The separable blend functions of Compositing and Blending Level 1.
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
    fn hsl_non_separable_blend_modes_preserve_expected_components() {
        let lum = |p: [f32; 4]| 0.3 * p[0] + 0.59 * p[1] + 0.11 * p[2];
        let sat = |p: [f32; 4]| p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2]);

        let blue = [0.0, 0.2, 1.0, 1.0];
        let orange = [0.9, 0.5, 0.1, 1.0];
        let gray = [0.4, 0.4, 0.4, 1.0];

        // Luminosity blend takes luminosity of top (blue) and hue/saturation of backdrop (orange).
        let lum_out = blend(BlendMode::Luminosity, blue, orange);
        assert!((lum(lum_out) - lum(blue)).abs() < 1e-4, "got {lum_out:?}");
        assert!(lum_out[0] > lum_out[2], "orange hue lost: {lum_out:?}");

        // Color blend takes hue/saturation of top (blue) and luminosity of backdrop (orange).
        let col_out = blend(BlendMode::Color, blue, orange);
        assert!((lum(col_out) - lum(orange)).abs() < 1e-4, "got {col_out:?}");
        assert!(col_out[2] > col_out[0], "blue hue lost: {col_out:?}");

        // Saturation blend with a zero-saturation gray top desaturates the backdrop completely.
        let sat_out = blend(BlendMode::Saturation, gray, orange);
        assert!(sat(sat_out) < 1e-5, "expected gray, got {sat_out:?}");
        assert!((lum(sat_out) - lum(orange)).abs() < 1e-4, "got {sat_out:?}");

        // Hue blend swaps hue while preserving backdrop saturation and luminosity.
        let hue_out = blend(BlendMode::Hue, blue, orange);
        assert!((lum(hue_out) - lum(orange)).abs() < 1e-4, "got {hue_out:?}");
        assert!(hue_out[2] > hue_out[0], "blue hue expected: {hue_out:?}");
    }

    #[test]
    fn convolve_matrix_honors_edge_modes_and_preserve_alpha() {
        let cancel = CancelToken::new();
        // 3x1 image: [red@0.5 alpha, zero, blue@1.0 alpha].
        let src = vec![
            [0.5, 0.0, 0.0, 0.5],
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 1.0],
        ];

        // Shift right by 1 pixel (`kernel = [1, 0, 0]` with `targetX = 1` samples `x + 1 - 0 = x + 1`),
        // wrapping at right edge so pixel 2 gets pixel 0!
        let wrap_spec = ConvolveSpec {
            order_x: 3,
            order_y: 1,
            kernel: vec![1.0, 0.0, 0.0],
            divisor: 1.0,
            bias: 0.0,
            target_x: 1,
            target_y: 0,
            edge_mode: EdgeMode::Wrap,
            preserve_alpha: false,
            unit: None,
        };
        let wrapped = convolve_pixels(&src, 3, 1, &wrap_spec, (1, 1), &cancel).expect("convolve");
        assert_eq!(wrapped[0], [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(wrapped[1], [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(wrapped[2], [0.5, 0.0, 0.0, 0.5]);

        // With preserveAlpha=true and bias=0.25, original alpha is kept untouched.
        let pa_spec = ConvolveSpec {
            order_x: 1,
            order_y: 1,
            kernel: vec![0.5],
            divisor: 1.0,
            bias: 0.25,
            target_x: 0,
            target_y: 0,
            edge_mode: EdgeMode::None,
            preserve_alpha: true,
            unit: None,
        };
        let preserved = convolve_pixels(&src, 3, 1, &pa_spec, (1, 1), &cancel).expect("convolve");
        // Pixel 0 had straight red = 1.0, alpha = 0.5 -> new straight red = 0.5 + 0.25 = 0.75,
        // premultiplied by 0.5 -> 0.375, alpha still 0.5.
        assert!((preserved[0][0] - 0.375).abs() < 1e-5);
        assert!((preserved[0][3] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn perlin_turbulence_and_fractal_noise_stitch_cleanly() {
        let generator = PerlinGenerator::new(42);
        let turb_spec = TurbulenceSpec {
            freq_x: 0.05,
            freq_y: 0.05,
            num_octaves: 3,
            seed: 42,
            stitch_tiles: true,
            fractal_noise: false,
            prim_to_page: Matrix::IDENTITY,
            prim_tile: Rect::new(0.0, 0.0, 100.0, 100.0),
        };
        let frac_spec = TurbulenceSpec {
            fractal_noise: true,
            ..turb_spec.clone()
        };

        // Stitch invariance: f(0, y) == f(100, y) and f(x, 0) == f(x, 100).
        let left = generator.evaluate(0.0, 37.5, &turb_spec);
        let right = generator.evaluate(100.0, 37.5, &turb_spec);
        for c in 0..4 {
            assert!(
                (left[c] - right[c]).abs() < 1e-5,
                "left={left:?} right={right:?}"
            );
        }
        let top = generator.evaluate(23.0, 0.0, &frac_spec);
        let bottom = generator.evaluate(23.0, 100.0, &frac_spec);
        for c in 0..4 {
            assert!(
                (top[c] - bottom[c]).abs() < 1e-5,
                "top={top:?} bottom={bottom:?}"
            );
        }
        // Values vary across space and stay within [0, 1].
        let mid = generator.evaluate(41.2, 63.7, &frac_spec);
        assert!(mid != top, "expected spatial variation");
        assert!(mid.iter().all(|v| (0.0..=1.0).contains(v)));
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

    #[test]
    fn displacement_and_diffuse_specular_lighting_compute_expected_pixels() {
        let cancel = CancelToken::new();
        // 3x1 source: [red, green, blue], displacement map R=1.0 shifts +1 pixel (`scale = 2`).
        let src = vec![
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
        ];
        let map = vec![[1.0, 0.5, 0.5, 0.5]; 3];
        let disp = DisplacementSpec {
            scale: 2.0,
            x_channel: ChannelSelector::R,
            y_channel: ChannelSelector::G,
            prim_to_page: Matrix::IDENTITY,
            reach: 1.0,
        };
        let displaced =
            displace_pixels(&src, &map, 3, 1, &disp, Matrix::IDENTITY, &cancel).expect("displace");
        assert_eq!(displaced[0], [0.0, 1.0, 0.0, 1.0]);
        assert_eq!(displaced[1], [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(displaced[2], [0.0; 4]);

        // Flat alpha=1.0 surface (`N = (0, 0, 1)`) lit straight from overhead (`elevation = 90`).
        let flat = vec![[0.0, 0.0, 0.0, 1.0]; 9];
        let diff_spec = LightingSpec {
            kind: LightingKind::Diffuse { kd: 0.8 },
            surface_scale: 1.0,
            color_srgb: [1.0, 0.5, 0.25],
            light: Some(LightSource::Distant {
                azimuth_deg: 0.0,
                elevation_deg: 90.0,
            }),
            prim_to_page: Matrix::IDENTITY,
            kernel_unit: None,
        };
        let diff_out = lighting_pixels(&flat, 3, 3, &diff_spec, false, Matrix::IDENTITY, &cancel)
            .expect("diffuse");
        assert!((diff_out[4][0] - 0.8).abs() < 1e-5);
        assert!((diff_out[4][1] - 0.4).abs() < 1e-5);
        assert!((diff_out[4][2] - 0.2).abs() < 1e-5);
        assert!((diff_out[4][3] - 1.0).abs() < 1e-5);

        // Specular lighting with spot light directly overhead `(1.5, 1.5, 10) -> (1.5, 1.5, 0)`.
        let spec_spec = LightingSpec {
            kind: LightingKind::Specular {
                ks: 0.6,
                exponent: 8.0,
            },
            surface_scale: 1.0,
            color_srgb: [0.5, 1.0, 0.25],
            light: Some(LightSource::Spot {
                x: 1.5,
                y: 1.5,
                z: 10.0,
                points_at_x: 1.5,
                points_at_y: 1.5,
                points_at_z: 0.0,
                specular_exponent: 2.0,
                limiting_cone_angle: Some(30.0),
            }),
            prim_to_page: Matrix::IDENTITY,
            kernel_unit: None,
        };
        let spec_out = lighting_pixels(&flat, 3, 3, &spec_spec, false, Matrix::IDENTITY, &cancel)
            .expect("specular");
        // Center pixel `(1.5, 1.5)` is directly on the spot axis: `N = L = H = (0,0,1)`, `A_s = max(R_s, G_s, B_s) = 0.6`.
        assert!((spec_out[4][0] - 0.3).abs() < 1e-4);
        assert!((spec_out[4][1] - 0.6).abs() < 1e-4);
        assert!((spec_out[4][2] - 0.15).abs() < 1e-4);
        assert!((spec_out[4][3] - 0.6).abs() < 1e-4);
    }
}
