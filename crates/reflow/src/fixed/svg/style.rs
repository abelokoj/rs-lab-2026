//! The properties of SVG elements.

use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

use rupdf_core::Matrix;
use rupdf_display::{BlendMode, FillRule, Interpolation, LineCap, LineJoin};

use crate::fixed::geometry::Scanner;
use crate::fixed::uri::{percent_decode, split_fragment};
use crate::html::css::color::{CssColor, Rgba, parse_color};
use crate::html::css::token::{Token, matching_close, split_commas, split_spaces, trim};
use crate::html::css::values::{Units, absolute_unit};

/// Points in one CSS pixel.
const PIXEL: f32 = 0.75;
/// Default text size in pixels.
pub(super) const FONT_SIZE: f32 = 16.0;
/// Larger text is a mistake or an attack.
const MAX_FONT_SIZE: f32 = 1e5;
/// Most custom properties that refer to each other, or fallbacks inside each other.
const MAX_VARIABLE_NESTING: usize = 32;
/// Most tokens in a value after custom properties are put in, against values that double with
/// each reference.
const MAX_VARIABLE_TOKENS: usize = 4096;

/// Custom properties by name, with references to others already replaced.
pub(super) type Variables = HashMap<Box<str>, Rc<[Token]>>;

/// A length in pixels, or as part of something that depends on where it is used.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Length {
    Px(f32),
    /// 1 stands for 100%.
    Part(f32),
}

impl Length {
    pub(super) fn resolve(self, whole: f32) -> f32 {
        match self {
            Self::Px(length) => length,
            Self::Part(part) => part * whole,
        }
    }

    /// Reads an attribute such as `10`, `2em`, or `50%`.
    pub(super) fn parse(text: &str, font_size: f32) -> Option<Self> {
        let mut scanner = Scanner::new(text);
        let number = scanner.number()?;
        Self::with_unit(number, scanner.rest().trim(), font_size)
    }

    fn with_unit(number: f32, unit: &str, font_size: f32) -> Option<Self> {
        let factor = match unit.to_ascii_lowercase().as_str() {
            "" | "px" => 1.0,
            "%" => return Some(Self::Part(number / 100.0)),
            "em" => font_size,
            "ex" | "ch" => font_size / 2.0,
            "rem" => FONT_SIZE,
            unit => absolute_unit(unit)? / PIXEL,
        };
        Some(Self::Px(number * factor))
    }

    fn from_tokens(tokens: &[Token], font_size: f32) -> Option<Self> {
        match tokens {
            [Token::Number(number)] => Some(Self::Px(*number)),
            [Token::Percent(percent)] => Some(Self::Part(percent / 100.0)),
            [Token::Dimension(number, unit)] => Self::with_unit(*number, unit, font_size),
            _ => None,
        }
    }
}

/// What a shape is filled or stroked with.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum PaintSource {
    None,
    Color(CssColor),
    /// A gradient or pattern, and the color to use if it does not exist.
    Server(Rc<str>, Option<CssColor>),
    /// The paint of the shape that a marker belongs to.
    ContextFill,
    ContextStroke,
}

/// The parts of a shape in the order in which they can be painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layer {
    Fill,
    Stroke,
    Markers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Anchor {
    Start,
    Middle,
    End,
}

/// The line that text is aligned with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Baseline {
    /// That of the element around it, or the usual one.
    Auto,
    Alphabetic,
    Middle,
    Central,
    Hanging,
    Mathematical,
    Ideographic,
    Before,
    After,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Family {
    Named(Box<str>),
    Serif,
    SansSerif,
    Monospace,
}

/// Lines along text, drawn with the paints of the element that asked for them.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Decoration {
    pub(super) has_underline: bool,
    pub(super) has_overline: bool,
    pub(super) has_strike: bool,
    pub(super) fill: PaintSource,
    pub(super) fill_opacity: f32,
    pub(super) color: Rgba,
}

/// The part of a style that child elements take over.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Style {
    pub(super) color: Rgba,
    pub(super) fill: PaintSource,
    pub(super) fill_opacity: f32,
    pub(super) fill_rule: FillRule,
    pub(super) clip_rule: FillRule,
    pub(super) stroke: PaintSource,
    pub(super) stroke_opacity: f32,
    pub(super) stroke_width: Length,
    pub(super) line_cap: LineCap,
    pub(super) line_join: LineJoin,
    pub(super) miter_limit: f32,
    pub(super) dashes: Rc<[Length]>,
    pub(super) dash_offset: Length,
    pub(super) paint_order: [Layer; 3],
    /// Ids of the markers at the start, in the middle, and at the end.
    pub(super) markers: [Option<Rc<str>>; 3],
    pub(super) is_visible: bool,
    /// Whether gradients mix light instead of sRGB values.
    pub(super) mixes_light: bool,
    /// Whether filters compute with light instead of sRGB values.
    pub(super) filters_light: bool,
    pub(super) interpolation: Interpolation,

    pub(super) font_size: f32,
    pub(super) families: Rc<[Family]>,
    pub(super) weight: u16,
    pub(super) is_italic: bool,
    pub(super) has_small_caps: bool,
    pub(super) letter_spacing: f32,
    pub(super) word_spacing: f32,
    pub(super) anchor: Anchor,
    pub(super) is_vertical: bool,
    pub(super) is_leftward: bool,
    pub(super) keeps_space: bool,
    pub(super) keeps_lines: bool,
    pub(super) dominant_baseline: Baseline,
    pub(super) decorations: Rc<[Decoration]>,
    /// Custom properties such as `--accent`, which child elements take over.
    pub(super) variables: Rc<Variables>,

    pub(super) own: Own,
}

/// The part of a style that belongs to one element.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Own {
    pub(super) is_displayed: bool,
    pub(super) opacity: f32,
    pub(super) blend_mode: BlendMode,
    pub(super) is_isolated: bool,
    pub(super) clip_path: Option<Rc<str>>,
    pub(super) mask: Option<Rc<str>>,
    pub(super) mask_uses_alpha: bool,
    /// The value of `filter`, unless it is `none`.
    pub(super) filter: Rc<[Token]>,
    pub(super) stop_color: CssColor,
    pub(super) stop_opacity: f32,
    pub(super) flood_color: CssColor,
    pub(super) flood_opacity: f32,
    pub(super) shows_overflow: Option<bool>,
    pub(super) keeps_stroke_width: bool,
    pub(super) transform: Matrix,
    pub(super) transform_origin: Option<(Length, Length)>,
    pub(super) alignment_baseline: Baseline,
    /// How far text is raised, as a part of the size of the text around it for percentages.
    pub(super) baseline_shift: f32,
    decoration: [bool; 3],
    /// Positions and sizes from style sheets, which win over attributes.
    pub(super) geometry: Vec<(Box<str>, Length)>,
    /// Features that are used but not supported.
    pub(super) unsupported: Vec<&'static str>,
}

impl Default for Own {
    fn default() -> Self {
        Self {
            is_displayed: true,
            opacity: 1.0,
            blend_mode: BlendMode::Normal,
            is_isolated: false,
            clip_path: None,
            mask: None,
            mask_uses_alpha: false,
            filter: Rc::new([]),
            stop_color: CssColor::Fixed(Rgba::BLACK),
            stop_opacity: 1.0,
            flood_color: CssColor::Fixed(Rgba::BLACK),
            flood_opacity: 1.0,
            shows_overflow: None,
            keeps_stroke_width: false,
            transform: Matrix::IDENTITY,
            transform_origin: None,
            alignment_baseline: Baseline::Auto,
            baseline_shift: 0.0,
            decoration: [false; 3],
            geometry: Vec::new(),
            unsupported: Vec::new(),
        }
    }
}

impl Default for Style {
    fn default() -> Self {
        Self {
            color: Rgba::BLACK,
            fill: PaintSource::Color(CssColor::Fixed(Rgba::BLACK)),
            fill_opacity: 1.0,
            fill_rule: FillRule::NonZero,
            clip_rule: FillRule::NonZero,
            stroke: PaintSource::None,
            stroke_opacity: 1.0,
            stroke_width: Length::Px(1.0),
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 4.0,
            dashes: Rc::new([]),
            dash_offset: Length::Px(0.0),
            paint_order: [Layer::Fill, Layer::Stroke, Layer::Markers],
            markers: [None, None, None],
            is_visible: true,
            mixes_light: false,
            filters_light: true,
            interpolation: Interpolation::Automatic,
            font_size: FONT_SIZE,
            families: Rc::new([]),
            weight: 400,
            is_italic: false,
            has_small_caps: false,
            letter_spacing: 0.0,
            word_spacing: 0.0,
            anchor: Anchor::Start,
            is_vertical: false,
            is_leftward: false,
            keeps_space: false,
            keeps_lines: false,
            dominant_baseline: Baseline::Auto,
            decorations: Rc::new([]),
            variables: Rc::default(),
            own: Own::default(),
        }
    }
}

/// Copies fields that belong to a property, for `inherit` and `initial`.
macro_rules! copy_fields {
    ($to:ident, $from:ident, $($($field:ident).+),+) => {{
        $($to.$($field).+ = $from.$($field).+.clone();)+
    }};
}

impl Style {
    /// Returns the style that a child element starts with.
    pub(super) fn for_child(&self) -> Self {
        Self {
            own: Own::default(),
            ..self.clone()
        }
    }

    /// Computes the style of an element from its declarations, the most important one last.
    pub(super) fn compute<'v>(
        parent: &Self,
        declarations: impl Iterator<Item = (&'v str, &'v [Token])> + Clone,
    ) -> Self {
        let mut style = parent.for_child();
        // Custom properties come first, because other values refer to them.
        let custom: Vec<(&str, &[Token])> = declarations
            .clone()
            .filter(|(name, _)| name.starts_with("--"))
            .collect();
        if !custom.is_empty() {
            style.variables = Rc::new(compute_variables(&parent.variables, &custom));
        }
        // Other properties depend on the size of the text and on the color.
        for (name, value) in declarations.clone() {
            if matches!(name, "font-size" | "font" | "color") {
                style.apply(name, value, parent);
            }
        }
        let font_size = style.font_size;
        for (name, value) in declarations {
            if !matches!(name, "font-size" | "color") {
                style.apply(name, value, parent);
                // `font` was read again for the other properties that it sets.
                style.font_size = font_size;
            }
        }
        if style.own.decoration.contains(&true) {
            let [has_underline, has_overline, has_strike] = style.own.decoration;
            let added = Decoration {
                has_underline,
                has_overline,
                has_strike,
                fill: style.fill.clone(),
                fill_opacity: style.fill_opacity,
                color: style.color,
            };
            style.decorations = parent.decorations.iter().cloned().chain([added]).collect();
        }
        style
    }

    fn apply(&mut self, name: &str, value: &[Token], parent: &Self) {
        if name.starts_with("--") {
            return;
        }
        // A reference to a missing custom property leaves the property as it was.
        let Some(value) = substitute(value, &mut |name| self.variables.get(name).cloned()) else {
            return;
        };
        let value = trim(&value);
        if let [Token::Ident(word)] = value {
            let source = match word.to_ascii_lowercase().as_str() {
                "inherit" => Some(parent.clone()),
                "initial" => Some(Self::default()),
                "unset" | "revert" => Some(parent.for_child()),
                _ => None,
            };
            if let Some(source) = source {
                self.copy(name, &source);
                return;
            }
        }
        // A value that is not understood leaves the property as it was.
        let _ = self.set(name, value, parent);
    }

    /// Takes a property from another style.
    fn copy(&mut self, name: &str, from: &Self) {
        match name {
            "color" => copy_fields!(self, from, color),
            "fill" => copy_fields!(self, from, fill),
            "fill-opacity" => copy_fields!(self, from, fill_opacity),
            "fill-rule" => copy_fields!(self, from, fill_rule),
            "clip-rule" => copy_fields!(self, from, clip_rule),
            "stroke" => copy_fields!(self, from, stroke),
            "stroke-opacity" => copy_fields!(self, from, stroke_opacity),
            "stroke-width" => copy_fields!(self, from, stroke_width),
            "stroke-linecap" => copy_fields!(self, from, line_cap),
            "stroke-linejoin" => copy_fields!(self, from, line_join),
            "stroke-miterlimit" => copy_fields!(self, from, miter_limit),
            "stroke-dasharray" => copy_fields!(self, from, dashes),
            "stroke-dashoffset" => copy_fields!(self, from, dash_offset),
            "paint-order" => copy_fields!(self, from, paint_order),
            "marker" | "marker-start" | "marker-mid" | "marker-end" => {
                copy_fields!(self, from, markers);
            }
            "visibility" => copy_fields!(self, from, is_visible),
            "color-interpolation" => copy_fields!(self, from, mixes_light),
            "color-interpolation-filters" => copy_fields!(self, from, filters_light),
            "image-rendering" => copy_fields!(self, from, interpolation),
            "font" => copy_fields!(
                self,
                from,
                font_size,
                families,
                weight,
                is_italic,
                has_small_caps
            ),
            "font-size" => copy_fields!(self, from, font_size),
            "font-family" => copy_fields!(self, from, families),
            "font-weight" => copy_fields!(self, from, weight),
            "font-style" => copy_fields!(self, from, is_italic),
            "font-variant" => copy_fields!(self, from, has_small_caps),
            "letter-spacing" => copy_fields!(self, from, letter_spacing),
            "word-spacing" => copy_fields!(self, from, word_spacing),
            "text-anchor" => copy_fields!(self, from, anchor),
            "writing-mode" => copy_fields!(self, from, is_vertical),
            "direction" => copy_fields!(self, from, is_leftward),
            "white-space" | "xml:space" => copy_fields!(self, from, keeps_space, keeps_lines),
            "dominant-baseline" => copy_fields!(self, from, dominant_baseline),
            "display" => copy_fields!(self, from, own.is_displayed),
            "opacity" => copy_fields!(self, from, own.opacity),
            "mix-blend-mode" => copy_fields!(self, from, own.blend_mode),
            "isolation" => copy_fields!(self, from, own.is_isolated),
            "clip-path" => copy_fields!(self, from, own.clip_path),
            "mask" => copy_fields!(self, from, own.mask),
            "mask-type" => copy_fields!(self, from, own.mask_uses_alpha),
            "filter" => copy_fields!(self, from, own.filter),
            "stop-color" => copy_fields!(self, from, own.stop_color),
            "stop-opacity" => copy_fields!(self, from, own.stop_opacity),
            "flood-color" => copy_fields!(self, from, own.flood_color),
            "flood-opacity" => copy_fields!(self, from, own.flood_opacity),
            "overflow" => copy_fields!(self, from, own.shows_overflow),
            "vector-effect" => copy_fields!(self, from, own.keeps_stroke_width),
            "transform" => copy_fields!(self, from, own.transform),
            "transform-origin" => copy_fields!(self, from, own.transform_origin),
            "alignment-baseline" => copy_fields!(self, from, own.alignment_baseline),
            "baseline-shift" => copy_fields!(self, from, own.baseline_shift),
            "text-decoration" | "text-decoration-line" => {
                copy_fields!(self, from, own.decoration);
            }
            _ => {}
        }
    }

    /// Sets a property; `None` means that the value is not understood.
    fn set(&mut self, name: &str, value: &[Token], parent: &Self) -> Option<()> {
        let font_size = self.font_size;
        let length = || Length::from_tokens(value, font_size);
        let word = match value {
            [Token::Ident(word), ..] => word.to_ascii_lowercase(),
            _ => String::new(),
        };
        let word = word.as_str();
        match name {
            "color" => {
                self.color = color(value)?.or_current(parent.color);
            }
            "fill" => self.fill = paint(value)?,
            "fill-opacity" => self.fill_opacity = opacity(value)?,
            "fill-rule" => self.fill_rule = fill_rule(word)?,
            "clip-rule" => self.clip_rule = fill_rule(word)?,
            "stroke" => self.stroke = paint(value)?,
            "stroke-opacity" => self.stroke_opacity = opacity(value)?,
            "stroke-width" => {
                self.stroke_width = length().filter(|width| width.resolve(1.0) >= 0.0)?;
            }
            "stroke-linecap" => {
                self.line_cap = match word {
                    "butt" => LineCap::Butt,
                    "round" => LineCap::Round,
                    "square" => LineCap::Square,
                    _ => return None,
                };
            }
            "stroke-linejoin" => {
                self.line_join = match word {
                    "miter" | "arcs" => LineJoin::Miter,
                    "miter-clip" => LineJoin::MiterClip,
                    "round" => LineJoin::Round,
                    "bevel" => LineJoin::Bevel,
                    _ => return None,
                };
            }
            "stroke-miterlimit" => {
                self.miter_limit = number(value).filter(|limit| *limit >= 1.0)?;
            }
            "stroke-dasharray" => self.dashes = dashes(value, font_size)?,
            "stroke-dashoffset" => self.dash_offset = length()?,
            "paint-order" => self.paint_order = paint_order(value)?,
            "marker" => {
                let marker = reference(value)?;
                self.markers = [marker.clone(), marker.clone(), marker];
            }
            "marker-start" => self.markers[0] = reference(value)?,
            "marker-mid" => self.markers[1] = reference(value)?,
            "marker-end" => self.markers[2] = reference(value)?,
            "visibility" => {
                self.is_visible = match word {
                    "visible" => true,
                    "hidden" | "collapse" => false,
                    _ => return None,
                };
            }
            "color-interpolation" => {
                self.mixes_light = match word {
                    "linearrgb" => true,
                    "srgb" | "auto" => false,
                    _ => return None,
                };
            }
            "color-interpolation-filters" => {
                self.filters_light = match word {
                    "srgb" => false,
                    "linearrgb" | "auto" => true,
                    _ => return None,
                };
            }
            "image-rendering" => {
                self.interpolation = match word {
                    "optimizespeed" | "pixelated" | "crisp-edges" => Interpolation::Nearest,
                    "optimizequality" | "smooth" | "high-quality" => Interpolation::Smooth,
                    "auto" => Interpolation::Automatic,
                    _ => return None,
                };
            }

            "font" => self.set_font(value, parent)?,
            "font-size" => self.font_size = size_of_font(value, parent.font_size)?,
            "font-family" => self.families = families(value)?,
            "font-weight" => self.weight = weight(value, parent.weight)?,
            "font-style" => {
                self.is_italic = match word {
                    "normal" => false,
                    "italic" | "oblique" => true,
                    _ => return None,
                };
            }
            "font-variant" | "font-variant-caps" => {
                self.has_small_caps = value.iter().any(|token| token.is_ident("small-caps"));
            }
            "letter-spacing" => self.letter_spacing = spacing(value, font_size)?,
            "word-spacing" => self.word_spacing = spacing(value, font_size)?,
            "text-anchor" => {
                self.anchor = match word {
                    "start" => Anchor::Start,
                    "middle" => Anchor::Middle,
                    "end" => Anchor::End,
                    _ => return None,
                };
            }
            "writing-mode" => {
                self.is_vertical = match word {
                    "tb" | "tb-rl" | "vertical-rl" | "vertical-lr" | "sideways-rl" => true,
                    "lr" | "lr-tb" | "rl" | "rl-tb" | "horizontal-tb" => false,
                    _ => return None,
                };
            }
            "direction" => {
                self.is_leftward = match word {
                    "rtl" => true,
                    "ltr" => false,
                    _ => return None,
                };
            }
            "white-space" => {
                (self.keeps_space, self.keeps_lines) = match word {
                    "pre" | "pre-wrap" | "break-spaces" => (true, true),
                    "pre-line" => (false, true),
                    "normal" | "nowrap" => (false, false),
                    _ => return None,
                };
            }
            // Unlike `pre`, the attribute turns line ends into spaces.
            "xml:space" => (self.keeps_space, self.keeps_lines) = (word == "preserve", false),
            "dominant-baseline" => self.dominant_baseline = baseline(word)?,

            "display" => {
                if word.is_empty() {
                    return None;
                }
                self.own.is_displayed = word != "none";
            }
            "opacity" => self.own.opacity = opacity(value)?,
            "mix-blend-mode" => self.own.blend_mode = blend_mode(word)?,
            "isolation" => {
                self.own.is_isolated = match word {
                    "isolate" => true,
                    "auto" => false,
                    _ => return None,
                };
            }
            "clip-path" => match reference(value) {
                Some(id) => self.own.clip_path = id,
                None => self.own.unsupported.push("shapes in clip-path"),
            },
            "mask" | "mask-image" => match reference(value) {
                Some(id) => self.own.mask = id,
                None => self.own.unsupported.push("images in mask"),
            },
            "mask-type" => {
                self.own.mask_uses_alpha = match word {
                    "alpha" => true,
                    "luminance" => false,
                    _ => return None,
                };
            }
            "filter" => {
                self.own.filter = if word == "none" {
                    Rc::new([])
                } else {
                    Rc::from(value)
                };
            }
            "stop-color" => self.own.stop_color = color(value)?,
            "stop-opacity" => self.own.stop_opacity = opacity(value)?,
            "flood-color" => self.own.flood_color = color(value)?,
            "flood-opacity" => self.own.flood_opacity = opacity(value)?,
            "overflow" => {
                self.own.shows_overflow = Some(match word {
                    "visible" | "auto" => true,
                    "hidden" | "scroll" | "clip" => false,
                    _ => return None,
                });
            }
            "vector-effect" => {
                self.own.keeps_stroke_width = match word {
                    "non-scaling-stroke" => true,
                    "none" => false,
                    _ => return None,
                };
            }
            "transform" => {
                self.own.transform = if word == "none" {
                    Matrix::IDENTITY
                } else {
                    transform(value, font_size)?
                };
            }
            "transform-origin" => self.own.transform_origin = Some(origin(value, font_size)?),
            "alignment-baseline" => self.own.alignment_baseline = baseline(word)?,
            "baseline-shift" => {
                self.own.baseline_shift = match (word, Length::from_tokens(value, font_size)) {
                    ("baseline", _) => 0.0,
                    // Common positions for index and exponent.
                    ("sub", _) => -0.2 * parent.font_size,
                    ("super", _) => 0.4 * parent.font_size,
                    (_, Some(shift)) => shift.resolve(parent.font_size),
                    _ => return None,
                };
            }
            "text-decoration" | "text-decoration-line" => {
                let has = |line| value.iter().any(|token| token.is_ident(line));
                self.own.decoration = [has("underline"), has("overline"), has("line-through")];
            }
            "x" | "y" | "width" | "height" | "cx" | "cy" | "r" | "rx" | "ry" => {
                let length = length()?;
                self.own.geometry.retain(|(own, _)| **own != *name);
                self.own.geometry.push((name.into(), length));
            }
            _ => return None,
        }
        Some(())
    }

    /// Reads `font: italic bold 12px/1.2 Arial, serif`.
    fn set_font(&mut self, value: &[Token], parent: &Self) -> Option<()> {
        let (mut is_italic, mut has_small_caps, mut bold) = (false, false, 400);
        let mut at = 0;
        let size = loop {
            let token = value.get(at)?;
            at += 1;
            let single = std::slice::from_ref(token);
            if token.is_ident("italic") || token.is_ident("oblique") {
                is_italic = true;
            } else if token.is_ident("small-caps") {
                has_small_caps = true;
            } else if token.is_ident("normal") || *token == Token::Whitespace {
            } else if let Some(size) = size_of_font(single, parent.font_size)
                .filter(|_| !matches!(token, Token::Number(_)))
            {
                break size;
            } else {
                bold = weight(single, parent.weight)?;
            }
        };
        let mut rest = trim(value.get(at..)?);
        if let [Token::Delim('/'), height @ ..] = rest {
            // Lines are placed one by one in SVG, so their height does not matter.
            let height = trim(height);
            rest = height.get(1..)?;
        }
        self.families = families(trim(rest))?;
        self.font_size = size;
        self.is_italic = is_italic;
        self.has_small_caps = has_small_caps;
        self.weight = bold;
        Some(())
    }

    /// Returns a position or size that a style sheet sets.
    pub(super) fn geometry(&self, name: &str) -> Option<Length> {
        self.own
            .geometry
            .iter()
            .find(|(own, _)| **own == *name)
            .map(|(_, length)| *length)
    }
}

/// Returns whether an attribute is also a property.
pub(super) fn is_presentation_attribute(name: &str) -> bool {
    matches!(
        name,
        "alignment-baseline"
            | "baseline-shift"
            | "clip-path"
            | "clip-rule"
            | "color"
            | "color-interpolation"
            | "color-interpolation-filters"
            | "direction"
            | "display"
            | "dominant-baseline"
            | "fill"
            | "fill-opacity"
            | "fill-rule"
            | "filter"
            | "flood-color"
            | "flood-opacity"
            | "font"
            | "font-family"
            | "font-size"
            | "font-style"
            | "font-variant"
            | "font-weight"
            | "image-rendering"
            | "isolation"
            | "letter-spacing"
            | "marker"
            | "marker-end"
            | "marker-mid"
            | "marker-start"
            | "mask"
            | "mask-type"
            | "mix-blend-mode"
            | "opacity"
            | "overflow"
            | "paint-order"
            | "stop-color"
            | "stop-opacity"
            | "stroke"
            | "stroke-dasharray"
            | "stroke-dashoffset"
            | "stroke-linecap"
            | "stroke-linejoin"
            | "stroke-miterlimit"
            | "stroke-opacity"
            | "stroke-width"
            | "text-anchor"
            | "text-decoration"
            | "transform"
            | "transform-origin"
            | "vector-effect"
            | "visibility"
            | "white-space"
            | "word-spacing"
            | "writing-mode"
            | "xml:space"
    )
}

/// Computes the custom properties of an element from its declarations, the most important last.
///
/// Properties may refer to each other in any order. Those in a cycle, and those that refer to a
/// missing property without a fallback, take the value of the parent.
fn compute_variables(parent: &Variables, declared: &[(&str, &[Token])]) -> Variables {
    let mut resolver = Resolver {
        parent,
        declared: declared.iter().copied().collect(),
        computed: HashMap::new(),
        visiting: Vec::new(),
    };
    let mut variables = parent.clone();
    for (name, _) in declared {
        match resolver.resolve(name) {
            Some(value) => variables.insert((*name).into(), value),
            None => variables.remove(*name),
        };
    }
    variables
}

/// Finds the values of custom properties that refer to each other.
struct Resolver<'v> {
    parent: &'v Variables,
    /// The last declaration of each property.
    declared: HashMap<&'v str, &'v [Token]>,
    computed: HashMap<&'v str, Option<Rc<[Token]>>>,
    /// Properties whose value is being computed, to find cycles.
    visiting: Vec<&'v str>,
}

impl<'v> Resolver<'v> {
    fn resolve(&mut self, name: &'v str) -> Option<Rc<[Token]>> {
        if let Some(known) = self.computed.get(name) {
            return known.clone();
        }
        let Some(&value) = self.declared.get(name) else {
            return self.parent.get(name).cloned();
        };
        let parent = self.parent;
        let inherited = || parent.get(name).cloned();
        let value = trim(value);
        if let [Token::Ident(word)] = value {
            match word.to_ascii_lowercase().as_str() {
                "initial" => return None,
                "inherit" | "unset" | "revert" => return inherited(),
                _ => {}
            }
        }
        if self.visiting.contains(&name) || self.visiting.len() >= MAX_VARIABLE_NESTING {
            return inherited();
        }
        self.visiting.push(name);
        let computed = substitute(value, &mut |wanted| {
            match self.declared.get_key_value(wanted).map(|(own, _)| *own) {
                Some(own) => self.resolve(own),
                // Not declared here, so the parent has the value.
                None => parent.get(wanted).cloned(),
            }
        });
        self.visiting.pop();
        let computed: Option<Rc<[Token]>> = computed.map(|tokens| Rc::from(&*tokens));
        let computed = computed.or_else(inherited);
        self.computed.insert(name, computed.clone());
        computed
    }
}

/// Replaces every `var(--name, fallback)` by the value of the custom property, or else by the
/// fallback.
///
/// Returns `None` if a property is missing and has no fallback, or if the value grows too large.
fn substitute<'t>(
    value: &'t [Token],
    lookup: &mut dyn FnMut(&str) -> Option<Rc<[Token]>>,
) -> Option<Cow<'t, [Token]>> {
    if !value.iter().any(is_variable) {
        return Some(Cow::Borrowed(value));
    }
    let mut out = Vec::new();
    expand(value, lookup, &mut out, 0)?;
    Some(Cow::Owned(trim(&out).to_vec()))
}

fn is_variable(token: &Token) -> bool {
    matches!(token, Token::Function(name) if name.eq_ignore_ascii_case("var"))
}

fn expand(
    value: &[Token],
    lookup: &mut dyn FnMut(&str) -> Option<Rc<[Token]>>,
    out: &mut Vec<Token>,
    depth: usize,
) -> Option<()> {
    if depth > MAX_VARIABLE_NESTING {
        return None;
    }
    let mut at = 0;
    while let Some(token) = value.get(at) {
        if !is_variable(token) {
            out.push(token.clone());
            at += 1;
        } else {
            let end = matching_close(value, at);
            let inside = value.get(at + 1..end).unwrap_or_default();
            let (name, fallback) = match inside.iter().position(|token| *token == Token::Comma) {
                Some(comma) => (
                    trim(inside.get(..comma).unwrap_or_default()),
                    inside.get(comma + 1..),
                ),
                None => (trim(inside), None),
            };
            let [Token::Ident(name)] = name else {
                return None;
            };
            if !name.starts_with("--") {
                return None;
            }
            match (lookup(name), fallback) {
                (Some(own), _) => out.extend_from_slice(&own),
                (None, Some(fallback)) => expand(trim(fallback), lookup, out, depth + 1)?,
                (None, None) => return None,
            }
            at = end.saturating_add(1);
        }
        if out.len() > MAX_VARIABLE_TOKENS {
            return None;
        }
    }
    Some(())
}

/// Reads a color. SVG has no lengths in colors, so any units will do.
pub(super) fn color(value: &[Token]) -> Option<CssColor> {
    let units = Units {
        font_size: FONT_SIZE * PIXEL,
        root_font_size: FONT_SIZE * PIXEL,
        line_height: FONT_SIZE * PIXEL,
        viewport: (0.0, 0.0),
    };
    parse_color(trim(value), &units)
}

fn number(value: &[Token]) -> Option<f32> {
    match value {
        [Token::Number(number)] => Some(*number),
        _ => None,
    }
}

fn opacity(value: &[Token]) -> Option<f32> {
    match value {
        [Token::Number(number)] => Some(number.clamp(0.0, 1.0)),
        [Token::Percent(percent)] => Some((percent / 100.0).clamp(0.0, 1.0)),
        _ => None,
    }
}

fn fill_rule(word: &str) -> Option<FillRule> {
    match word {
        "nonzero" => Some(FillRule::NonZero),
        "evenodd" => Some(FillRule::EvenOdd),
        _ => None,
    }
}

/// Reads `url(#id)`, or `none` as `Some(None)`.
fn reference(value: &[Token]) -> Option<Option<Rc<str>>> {
    match value {
        [token] if token.is_ident("none") => Some(None),
        [Token::Url(address)] => Some(local_id(address)),
        _ => None,
    }
}

/// Returns the id in a reference to an element of the same file.
pub(super) fn local_id(address: &str) -> Option<Rc<str>> {
    match split_fragment(address.trim()) {
        ("", Some(id)) if !id.is_empty() => Some(Rc::from(percent_decode(id))),
        _ => None,
    }
}

fn paint(value: &[Token]) -> Option<PaintSource> {
    match value {
        [token] if token.is_ident("none") => Some(PaintSource::None),
        [token] if token.is_ident("context-fill") => Some(PaintSource::ContextFill),
        [token] if token.is_ident("context-stroke") => Some(PaintSource::ContextStroke),
        [Token::Url(address), rest @ ..] => {
            let fallback = color(rest);
            Some(match local_id(address) {
                Some(id) => PaintSource::Server(id, fallback),
                None => fallback.map_or(PaintSource::None, PaintSource::Color),
            })
        }
        _ => color(value).map(PaintSource::Color),
    }
}

fn dashes(value: &[Token], font_size: f32) -> Option<Rc<[Length]>> {
    if value.iter().any(|token| token.is_ident("none")) {
        return Some(Rc::new([]));
    }
    value
        .iter()
        .filter(|token| !matches!(token, Token::Comma | Token::Whitespace))
        .map(|token| {
            Length::from_tokens(std::slice::from_ref(token), font_size)
                .filter(|dash| dash.resolve(1.0) >= 0.0)
        })
        .collect()
}

fn paint_order(value: &[Token]) -> Option<[Layer; 3]> {
    let mut order = Vec::new();
    for token in value {
        let layer = match token {
            Token::Whitespace => continue,
            token if token.is_ident("normal") => continue,
            token if token.is_ident("fill") => Layer::Fill,
            token if token.is_ident("stroke") => Layer::Stroke,
            token if token.is_ident("markers") => Layer::Markers,
            _ => return None,
        };
        order.push(layer);
    }
    for layer in [Layer::Fill, Layer::Stroke, Layer::Markers] {
        if !order.contains(&layer) {
            order.push(layer);
        }
    }
    order.try_into().ok()
}

fn size_of_font(value: &[Token], parent: f32) -> Option<f32> {
    let size = match value {
        [Token::Ident(word)] => match word.to_ascii_lowercase().as_str() {
            "xx-small" => 9.0,
            "x-small" => 10.0,
            "small" => 13.0,
            "medium" => 16.0,
            "large" => 18.0,
            "x-large" => 24.0,
            "xx-large" => 32.0,
            "xxx-large" => 48.0,
            "smaller" => parent / 1.2,
            "larger" => parent * 1.2,
            _ => return None,
        },
        _ => Length::from_tokens(value, parent)?.resolve(parent),
    };
    (size >= 0.0).then_some(size.min(MAX_FONT_SIZE))
}

fn weight(value: &[Token], parent: u16) -> Option<u16> {
    match value {
        [Token::Number(weight)] if (1.0..=1000.0).contains(weight) => Some(*weight as u16),
        [token] if token.is_ident("normal") => Some(400),
        [token] if token.is_ident("bold") => Some(700),
        [token] if token.is_ident("bolder") => Some(match parent {
            0..=349 => 400,
            350..=549 => 700,
            _ => 900,
        }),
        [token] if token.is_ident("lighter") => Some(match parent {
            0..=549 => 100,
            550..=749 => 400,
            _ => 700,
        }),
        _ => None,
    }
}

fn families(value: &[Token]) -> Option<Rc<[Family]>> {
    let families: Vec<Family> = split_commas(value)
        .into_iter()
        .filter_map(|family| {
            if let [Token::String(name)] = family {
                return Some(Family::Named(name.clone()));
            }
            let words: Vec<&str> = family
                .iter()
                .filter_map(|token| match token {
                    Token::Ident(word) => Some(&**word),
                    _ => None,
                })
                .collect();
            Some(match words.join(" ").to_ascii_lowercase().as_str() {
                "" => return None,
                "serif" | "ui-serif" => Family::Serif,
                "sans-serif" | "system-ui" | "ui-sans-serif" => Family::SansSerif,
                "monospace" | "ui-monospace" => Family::Monospace,
                _ => Family::Named(words.join(" ").into()),
            })
        })
        .collect();
    (!families.is_empty()).then(|| families.into())
}

fn spacing(value: &[Token], font_size: f32) -> Option<f32> {
    if matches!(value, [token] if token.is_ident("normal")) {
        return Some(0.0);
    }
    Some(Length::from_tokens(value, font_size)?.resolve(font_size))
}

fn baseline(word: &str) -> Option<Baseline> {
    Some(match word {
        "auto" | "baseline" | "use-script" | "no-change" | "reset-size" => Baseline::Auto,
        "alphabetic" => Baseline::Alphabetic,
        "middle" => Baseline::Middle,
        "central" | "center" => Baseline::Central,
        "hanging" => Baseline::Hanging,
        "mathematical" => Baseline::Mathematical,
        "ideographic" => Baseline::Ideographic,
        "text-before-edge" | "before-edge" | "text-top" | "top" => Baseline::Before,
        "text-after-edge" | "after-edge" | "text-bottom" | "bottom" => Baseline::After,
        _ => return None,
    })
}

pub(super) fn blend_mode(word: &str) -> Option<BlendMode> {
    Some(match word {
        "normal" => BlendMode::Normal,
        "multiply" => BlendMode::Multiply,
        "screen" => BlendMode::Screen,
        "overlay" => BlendMode::Overlay,
        "darken" => BlendMode::Darken,
        "lighten" => BlendMode::Lighten,
        "color-dodge" => BlendMode::ColorDodge,
        "color-burn" => BlendMode::ColorBurn,
        "hard-light" => BlendMode::HardLight,
        "soft-light" => BlendMode::SoftLight,
        "difference" => BlendMode::Difference,
        "exclusion" => BlendMode::Exclusion,
        "hue" => BlendMode::Hue,
        "saturation" => BlendMode::Saturation,
        "color" => BlendMode::Color,
        "luminosity" => BlendMode::Luminosity,
        _ => return None,
    })
}

/// Reads a list of transforms, in the syntax of the attribute or of the property.
pub(super) fn transform(value: &[Token], font_size: f32) -> Option<Matrix> {
    let mut whole = Matrix::IDENTITY;
    let mut at = 0;
    while let Some(token) = value.get(at) {
        let name = match token {
            Token::Whitespace | Token::Comma => {
                at += 1;
                continue;
            }
            Token::Function(name) => name,
            // The attribute allows spaces before the parenthesis.
            Token::Ident(name) => {
                at += 1;
                while value.get(at) == Some(&Token::Whitespace) {
                    at += 1;
                }
                if value.get(at) != Some(&Token::Open('(')) {
                    return None;
                }
                name
            }
            _ => return None,
        };
        let end = matching_close(value, at);
        let arguments = arguments(value.get(at + 1..end)?, font_size)?;
        whole = single_transform(&name.to_ascii_lowercase(), &arguments)?.concat(whole);
        at = end + 1;
    }
    whole.is_finite().then_some(whole)
}

fn arguments(value: &[Token], font_size: f32) -> Option<Vec<f32>> {
    value
        .iter()
        .filter(|token| !matches!(token, Token::Comma | Token::Whitespace))
        .map(|token| match token {
            Token::Number(number) => Some(*number),
            Token::Dimension(number, unit) => match unit.to_ascii_lowercase().as_str() {
                "deg" => Some(*number),
                "rad" => Some(number.to_degrees()),
                "grad" => Some(number * 0.9),
                "turn" => Some(number * 360.0),
                unit => match Length::with_unit(*number, unit, font_size)? {
                    Length::Px(length) => Some(length),
                    Length::Part(_) => None,
                },
            },
            _ => None,
        })
        .collect()
}

fn single_transform(name: &str, arguments: &[f32]) -> Option<Matrix> {
    let slant = |degrees: f32| degrees.to_radians().tan();
    Some(match (name, arguments) {
        ("matrix", &[a, b, c, d, e, f]) => Matrix::new(a, b, c, d, e, f),
        ("translate", &[x]) | ("translatex", &[x]) => Matrix::translate(x, 0.0),
        ("translate", &[x, y]) => Matrix::translate(x, y),
        ("translatey", &[y]) => Matrix::translate(0.0, y),
        ("scale", &[both]) => Matrix::scale(both, both),
        ("scale", &[x, y]) => Matrix::scale(x, y),
        ("scalex", &[x]) => Matrix::scale(x, 1.0),
        ("scaley", &[y]) => Matrix::scale(1.0, y),
        ("rotate", &[degrees]) => Matrix::rotate(degrees),
        ("rotate", &[degrees, x, y]) => Matrix::translate(-x, -y)
            .concat(Matrix::rotate(degrees))
            .concat(Matrix::translate(x, y)),
        ("skewx", &[degrees]) | ("skew", &[degrees]) => Matrix::shear(slant(degrees), 0.0),
        ("skewy", &[degrees]) => Matrix::shear(0.0, slant(degrees)),
        ("skew", &[x, y]) => Matrix::shear(slant(x), slant(y)),
        _ => return None,
    })
}

fn origin(value: &[Token], font_size: f32) -> Option<(Length, Length)> {
    let part = |tokens: &[Token]| match tokens {
        [token] if token.is_ident("left") || token.is_ident("top") => Some(Length::Part(0.0)),
        [token] if token.is_ident("center") => Some(Length::Part(0.5)),
        [token] if token.is_ident("right") || token.is_ident("bottom") => Some(Length::Part(1.0)),
        tokens => Length::from_tokens(tokens, font_size),
    };
    match *split_spaces(value) {
        [x] => Some((part(x)?, Length::Part(0.5))),
        [x, y, ..] => Some((part(x)?, part(y)?)),
        [] => None,
    }
}

#[cfg(test)]
mod tests {
    use rupdf_core::Point;

    use super::*;
    use crate::html::css::token::tokenize;

    fn style(declarations: &[(&str, &str)]) -> Style {
        let parent = Style {
            font_size: 10.0,
            ..Style::default()
        };
        let tokens: Vec<(&str, Vec<Token>)> = declarations
            .iter()
            .map(|(name, value)| (*name, tokenize(value)))
            .collect();
        Style::compute(
            &parent,
            tokens.iter().map(|(name, value)| (*name, &**value)),
        )
    }

    #[test]
    fn properties_are_read() {
        let style = style(&[
            ("font", "bold 5px serif"),
            ("stroke-width", "2em"),
            ("font-size", "200%"),
            ("fill", "url(#a) red"),
            ("fill", "nonsense"),
            ("stroke", "var(--color1, #ff0000)"),
            ("opacity", "50%"),
            ("paint-order", "stroke"),
            ("stroke-dasharray", "1, 2 3%"),
        ]);
        assert_eq!((style.font_size, style.weight), (20.0, 700));
        assert_eq!(style.stroke_width, Length::Px(40.0));
        let red = CssColor::Fixed(Rgba::opaque([1.0, 0.0, 0.0]));
        assert_eq!(style.fill, PaintSource::Server(Rc::from("a"), Some(red)));
        assert_eq!(style.stroke, PaintSource::Color(red));
        assert_eq!(style.own.opacity, 0.5);
        assert_eq!(
            style.paint_order,
            [Layer::Stroke, Layer::Fill, Layer::Markers]
        );
        assert_eq!(style.dashes.len(), 3);
        assert_eq!(style.for_child().own, Own::default());
    }

    #[test]
    fn fonts_are_read() {
        let style = style(&[("font", "italic 700 12px/1.5 'A b', Times New, serif")]);
        assert_eq!((style.font_size, style.weight), (12.0, 700));
        assert!(style.is_italic);
        assert_eq!(
            *style.families,
            [
                Family::Named("A b".into()),
                Family::Named("Times New".into()),
                Family::Serif
            ]
        );
    }

    #[test]
    fn transforms_apply_from_right_to_left() {
        let read = |text: &str| transform(&tokenize(text), 10.0);
        let matrix = read("translate(10,20) scale (2)").expect("a transform");
        let point = matrix.transform_point(Point::new(1.0, 1.0));
        assert_eq!(point, Point::new(12.0, 22.0));
        let turned = read("rotate(90 10 10)").expect("a transform");
        let point = turned.transform_point(Point::new(20.0, 10.0));
        assert!((point.x - 10.0).abs() < 1e-4 && (point.y - 20.0).abs() < 1e-4);
        assert_eq!(read("rotate(0.25turn)"), read("rotate(90)"));
        assert_eq!(read("scale(1,2,3)"), None);
        assert_eq!(read("matrix(1 0 0 1 10-20)").map(|m| m.f), Some(-20.0));
    }

    #[test]
    fn keywords_take_other_styles() {
        let style = style(&[
            ("fill", "none"),
            ("fill", "initial"),
            ("opacity", "inherit"),
        ]);
        assert_eq!(
            style,
            Style {
                font_size: 10.0,
                ..Style::default()
            }
        );
    }

    #[test]
    fn custom_properties_inherit_and_break_cycles() {
        let parent = style(&[("--accent", "#00ff00"), ("--loop", "#0000ff")]);
        let tokens: Vec<(&str, Vec<Token>)> = [
            ("--other", "var(--accent)"),
            ("--loop", "var(--cycle)"),
            ("--cycle", "var(--loop)"),
            ("fill", "var(--other)"),
            ("stroke", "var(--missing, var(--loop))"),
            ("opacity", "var(--missing)"),
        ]
        .iter()
        .map(|(name, value)| (*name, tokenize(value)))
        .collect();
        let child = Style::compute(
            &parent,
            tokens.iter().map(|(name, value)| (*name, &**value)),
        );
        let green = CssColor::Fixed(Rgba::opaque([0.0, 1.0, 0.0]));
        let blue = CssColor::Fixed(Rgba::opaque([0.0, 0.0, 1.0]));
        assert_eq!(child.fill, PaintSource::Color(green));
        assert_eq!(child.stroke, PaintSource::Color(blue));
        assert_eq!(child.own.opacity, 1.0);
    }
}
