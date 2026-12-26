//! The graphics state (ISO 32000-2, 8.4 and 9.3) and the operators that change it.

use std::sync::{Arc, LazyLock};

use rupdf_color::{BlackPoint, ColorParams, ColorSpace, Overprint, RenderingIntent};
use rupdf_core::{Matrix, Point};
use rupdf_display::{BlendMode, StrokeStyle};
use rupdf_font::WritingMode;

use super::operation::{Operation, PaintTarget, TextItem, TextMode, read_operation, real};
use super::read::{self, lookup, numbers};
use crate::resource::{CharCode, Function, Loader, PaintSpace, PdfFont};
use crate::syntax::{Dict, Name, Object, Stream};

/// A pattern selected as the current color.
#[derive(Debug, Clone, PartialEq)]
pub struct PatternSource {
    /// Name in the `Pattern` resources.
    pub name: Name,
    /// The pattern as the resources list it, usually a reference.
    pub object: Object,
    /// Maps the space that the matrix of the pattern leads to, to page space.
    pub(super) base: Matrix,
}

/// The current color for filling or stroking.
#[derive(Debug, Clone, PartialEq)]
pub struct CurrentColor {
    /// The current color space.
    pub space: PaintSpace,
    /// One value for each component of `space`, or of the space under a pattern space.
    pub components: Arc<[f32]>,
    /// The pattern, if the space is a pattern space and one was chosen.
    pub pattern: Option<PatternSource>,
    /// Whether the space only stands in for one that could not be read.
    is_guess: bool,
    /// Whether the color came from outside a glyph description, so it is the color of the text.
    pub(super) is_inherited: bool,
}

impl CurrentColor {
    /// Creates a plain color.
    #[must_use]
    pub fn new(space: ColorSpace, components: impl Into<Arc<[f32]>>) -> Self {
        Self {
            space: PaintSpace::Color(space),
            components: components.into(),
            pattern: None,
            is_guess: false,
            is_inherited: false,
        }
    }

    /// Returns the color space of `components`, or `None` for a pattern space with none.
    #[must_use]
    pub const fn color_space(&self) -> Option<&ColorSpace> {
        match &self.space {
            PaintSpace::Color(space) | PaintSpace::Pattern(Some(space)) => Some(space),
            PaintSpace::Pattern(None) => None,
        }
    }

    /// Selects a color space with its initial color.
    fn select(space: PaintSpace) -> Self {
        let components = match &space {
            PaintSpace::Color(space) | PaintSpace::Pattern(Some(space)) => space.default_color(),
            PaintSpace::Pattern(None) => Vec::new(),
        };
        Self {
            space,
            components: components.into(),
            pattern: None,
            is_guess: false,
            is_inherited: false,
        }
    }

    /// Changes the components, making up for a wrong count.
    fn set_components(&mut self, components: &[f32]) {
        if self.is_guess {
            let space = match components.len() {
                3 => ColorSpace::device_rgb(),
                4 => ColorSpace::device_cmyk(),
                _ => ColorSpace::device_gray(),
            };
            self.space = PaintSpace::Color(space);
        }
        let wanted = self.color_space().map_or(0, ColorSpace::components);
        self.components = if components.len() == wanted {
            components.into()
        } else {
            let mut fitted = components.to_vec();
            fitted.resize(wanted, 0.0);
            fitted.into()
        };
    }
}

impl Default for CurrentColor {
    /// Black in device gray.
    fn default() -> Self {
        Self::new(ColorSpace::device_gray(), [0.0_f32])
    }
}

/// What a soft mask takes from its group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SoftMaskKind {
    /// The opacity.
    Alpha,
    /// The brightness.
    Luminosity,
}

/// A soft mask of the graphics state (ISO 32000-2, 11.6.5.2).
#[derive(Debug, Clone)]
pub struct SoftMask {
    /// What is taken from the group.
    pub kind: SoftMaskKind,
    /// The transparency group that draws the mask.
    pub group: Arc<Stream>,
    /// The color below the group, in the color space of the group.
    pub backdrop: Option<Arc<[f32]>>,
    /// Changes the mask values.
    pub transfer: Option<Arc<Function>>,
    /// Whether `AIS` (`alpha_is_shape`) was active when the soft mask was selected.
    pub alpha_is_shape: bool,
    /// Maps the space in which the mask was selected to page space.
    pub ctm: Matrix,
    /// Resources for a group that has none.
    pub(super) resources: Arc<Dict>,
}

/// Active `ExtGState` `/TR` or `/TR2` color transfer function (ISO 32000-2, 10.4).
#[derive(Debug, Clone)]
pub(super) enum TransferFunction {
    /// A single 1-to-1 transfer function applied to every device channel.
    Single(Arc<Function>),
    /// Four channel transfer functions `[C/R, M/G, Y/B, K/Gray]`, where `None` means `/Identity`.
    Four([Option<Arc<Function>>; 4]),
}

impl TransferFunction {
    pub(super) fn same_ptr(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Single(a), Self::Single(b)) => Arc::ptr_eq(a, b),
            (Self::Four(a), Self::Four(b)) => a.iter().zip(b).all(|(fa, fb)| match (fa, fb) {
                (None, None) => true,
                (Some(x), Some(y)) => Arc::ptr_eq(x, y),
                _ => false,
            }),
            _ => false,
        }
    }

    pub(super) fn eval_gray(&self, level: f32) -> f32 {
        let fn_opt = match self {
            Self::Single(f) => Some(f),
            Self::Four([_, _, _, fk]) => fk.as_ref(),
        };
        eval_transfer_1(fn_opt, level)
    }

    pub(super) fn eval_rgb(&self, rgb: [f32; 3]) -> [f32; 3] {
        match self {
            Self::Single(f) => rgb.map(|c| eval_transfer_1(Some(f), c)),
            Self::Four([fr, fg, fb, _]) => [
                eval_transfer_1(fr.as_ref(), rgb[0]),
                eval_transfer_1(fg.as_ref(), rgb[1]),
                eval_transfer_1(fb.as_ref(), rgb[2]),
            ],
        }
    }

    pub(super) fn eval_cmyk(&self, cmyk: [f32; 4]) -> [f32; 4] {
        match self {
            Self::Single(f) => cmyk.map(|c| eval_transfer_1(Some(f), c)),
            Self::Four([fc, fm, fy, fk]) => [
                eval_transfer_1(fc.as_ref(), cmyk[0]),
                eval_transfer_1(fm.as_ref(), cmyk[1]),
                eval_transfer_1(fy.as_ref(), cmyk[2]),
                eval_transfer_1(fk.as_ref(), cmyk[3]),
            ],
        }
    }
}

fn eval_transfer_1(function: Option<&Arc<Function>>, value: f32) -> f32 {
    let clamped = value.clamp(0.0, 1.0);
    let Some(func) = function else {
        return clamped;
    };
    let mut out = [clamped];
    func.eval(&[clamped], &mut out);
    out[0].clamp(0.0, 1.0)
}

/// Settings for output devices. Drawing events do not carry them; producers of printing plates
/// can read them here.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeviceSettings {
    /// `BG2` or `BG`: how much black replaces the other inks.
    pub black_generation: Object,
    /// `UCR2` or `UCR`: how much of the other inks black replaces.
    pub undercolor_removal: Object,
    /// `TR2` or `TR`: how the device adjusts its components.
    pub transfer: Object,
    /// `HT`: the halftone.
    pub halftone: Object,
    /// `HTO`: where the halftone cells start, in device space.
    pub halftone_origin: Option<Point>,
}

/// The part of the graphics state that is about text.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TextState {
    /// `Tc`: extra distance after each glyph.
    pub char_spacing: f32,
    /// `Tw`: extra distance after each single-byte space.
    pub word_spacing: f32,
    /// `Tz` as a factor, where 1 is the normal width.
    pub horizontal_scale: f32,
    /// `TL`: distance between lines.
    pub leading: f32,
    /// The font, or `None` before the first `Tf`.
    pub font: Option<Arc<PdfFont>>,
    /// The font as the resources list it, usually a reference.
    pub font_object: Object,
    /// Font size.
    pub size: f32,
    /// Rendering mode.
    pub mode: TextMode,
    /// `Ts`: distance above the baseline.
    pub rise: f32,
    /// `TK`: whether overlapping glyphs of one text object do not show through each other.
    pub knockout: bool,
    /// The text matrix.
    pub matrix: Matrix,
    /// The matrix at the start of the line.
    pub line_matrix: Matrix,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            char_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scale: 1.0,
            leading: 0.0,
            font: None,
            font_object: Object::Null,
            size: 0.0,
            mode: TextMode::default(),
            rise: 0.0,
            knockout: true,
            matrix: Matrix::IDENTITY,
            line_matrix: Matrix::IDENTITY,
        }
    }
}

/// Everything that `q` saves and `Q` restores, except the clipping path.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GraphicsState {
    /// Maps user space to page space.
    pub ctm: Matrix,
    /// Line width, caps, joins, dashes, and stroke adjustment.
    pub line: Arc<StrokeStyle>,
    /// `FL`: how far curves may be off, in device pixels.
    pub flatness: f32,
    /// `SM`: how far shading colors may be off.
    pub smoothness: f32,
    /// Rendering intent.
    pub intent: RenderingIntent,
    /// `UseBlackPtComp`.
    pub black_point: BlackPoint,
    /// Color for filling.
    pub fill: CurrentColor,
    /// Color for stroking.
    pub stroke: CurrentColor,
    /// `ca`: opacity for everything but stroking.
    pub fill_alpha: f32,
    /// `CA`: opacity for stroking.
    pub stroke_alpha: f32,
    /// `AIS`: whether opacity and soft masks count as shape.
    pub alpha_is_shape: bool,
    /// `BM`: how colors mix with what is below.
    pub blend_mode: BlendMode,
    /// `SMask`.
    pub soft_mask: Option<Arc<SoftMask>>,
    /// `op`: whether filling overprints.
    pub overprint_fill: bool,
    /// `OP`: whether stroking overprints.
    pub overprint_stroke: bool,
    /// `OPM` 1: whether a zero in `DeviceCMYK` leaves that ink alone.
    pub overprint_preserves_zero: bool,
    /// Settings for output devices.
    pub device: Arc<DeviceSettings>,
    /// Active `/TR` or `/TR2` transfer function for painted colors.
    pub(super) transfer_fn: Option<TransferFunction>,
    /// The text state.
    pub text: TextState,
    /// Clips set in this content stream so far.
    pub(super) clips: usize,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            line: Arc::default(),
            flatness: 1.0,
            smoothness: 0.0,
            intent: RenderingIntent::default(),
            black_point: BlackPoint::default(),
            fill: CurrentColor::default(),
            stroke: CurrentColor::default(),
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            alpha_is_shape: false,
            blend_mode: BlendMode::Normal,
            soft_mask: None,
            overprint_fill: false,
            overprint_stroke: false,
            overprint_preserves_zero: false,
            device: Arc::default(),
            transfer_fn: None,
            text: TextState::default(),
            clips: 0,
        }
    }
}

/// Whether the operators for colors have an effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ColorAccess {
    #[default]
    Free,
    /// In uncolored patterns and glyphs, which are painted in the current color of the caller.
    Locked,
}

/// What operators refer to besides the state.
pub(super) struct Env<'a> {
    pub(super) loader: &'a Loader,
    pub(super) resources: &'a Arc<Dict>,
    pub(super) colors: ColorAccess,
    /// Maps the initial space of the content stream to page space.
    pub(super) base: Matrix,
}

impl GraphicsState {
    /// Creates the initial state for content whose coordinates `ctm` maps to page space.
    #[must_use]
    pub fn new(ctm: Matrix) -> Self {
        Self {
            ctm,
            ..Self::default()
        }
    }

    /// Returns the current color for `target`.
    #[must_use]
    pub const fn color(&self, target: PaintTarget) -> &CurrentColor {
        match target {
            PaintTarget::Fill => &self.fill,
            PaintTarget::Stroke => &self.stroke,
        }
    }

    const fn color_mut(&mut self, target: PaintTarget) -> &mut CurrentColor {
        match target {
            PaintTarget::Fill => &mut self.fill,
            PaintTarget::Stroke => &mut self.stroke,
        }
    }

    /// Returns the opacity for `target`.
    #[must_use]
    pub const fn alpha(&self, target: PaintTarget) -> f32 {
        match target {
            PaintTarget::Fill => self.fill_alpha,
            PaintTarget::Stroke => self.stroke_alpha,
        }
    }

    /// Returns the settings for converting the color of `target`.
    #[must_use]
    pub const fn color_params(&self, target: PaintTarget) -> ColorParams {
        let overprints = match target {
            PaintTarget::Fill => self.overprint_fill,
            PaintTarget::Stroke => self.overprint_stroke,
        };
        ColorParams {
            intent: self.intent,
            black_point: self.black_point,
            overprint: match (overprints, self.overprint_preserves_zero) {
                (false, _) => Overprint::Off,
                (true, false) => Overprint::On,
                (true, true) => Overprint::OnPreserveZero,
            },
        }
    }

    /// Returns whether content means the same from either state. Where it is drawn only counts
    /// if `with_position` is set.
    pub(super) fn is_alike(&self, other: &Self, with_position: bool) -> bool {
        let same_place = |a: Matrix, b: Matrix| !with_position || a == b;
        let same_color = |a: &CurrentColor, b: &CurrentColor| {
            let same_pattern = match (&a.pattern, &b.pattern) {
                (None, None) => true,
                (Some(a), Some(b)) => a.object == b.object && same_place(a.base, b.base),
                _ => false,
            };
            same_pattern && a.space == b.space && a.components == b.components
        };
        let same_mask = match (&self.soft_mask, &other.soft_mask) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                let same_transfer = match (&a.transfer, &b.transfer) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                };
                a.kind == b.kind
                    && a.backdrop == b.backdrop
                    && a.alpha_is_shape == b.alpha_is_shape
                    && same_transfer
                    && Arc::ptr_eq(&a.group, &b.group)
                    && same_place(a.ctm, b.ctm)
            }
            _ => false,
        };
        let same_transfer_fn = match (&self.transfer_fn, &other.transfer_fn) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_ptr(b),
            _ => false,
        };
        let same_font = match (&self.text.font, &other.text.font) {
            (None, None) => self.text.font_object == other.text.font_object,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        let numbers = |state: &Self| {
            let text = &state.text;
            [
                state.fill_alpha,
                state.stroke_alpha,
                text.char_spacing,
                text.word_spacing,
                text.horizontal_scale,
                text.leading,
                text.size,
                text.rise,
            ]
        };
        let choices = |state: &Self| {
            (
                (state.intent, state.black_point, state.blend_mode),
                (state.overprint_fill, state.overprint_stroke),
                (state.overprint_preserves_zero, state.alpha_is_shape),
                (state.text.mode, state.text.knockout),
            )
        };
        same_place(self.ctm, other.ctm)
            && same_mask
            && same_transfer_fn
            && same_font
            && numbers(self) == numbers(other)
            && choices(self) == choices(other)
            && same_color(&self.fill, &other.fill)
            && same_color(&self.stroke, &other.stroke)
            && self.line == other.line
            && self.device == other.device
    }

    /// Leaves the settings that a transparency group handles as a whole to that group.
    pub(super) fn reset_transparency(&mut self) {
        self.fill_alpha = 1.0;
        self.stroke_alpha = 1.0;
        self.alpha_is_shape = false;
        self.blend_mode = BlendMode::Normal;
        self.soft_mask = None;
    }

    /// Carries out an operator that only changes the state. Others have no effect here, except
    /// that shown text moves the text position.
    pub(super) fn apply(&mut self, operation: &Operation, env: &Env<'_>) {
        if let Some(target) = operation.color_target() {
            if env.colors == ColorAccess::Free {
                self.apply_color(target, operation, env);
            }
            return;
        }
        match operation {
            Operation::Concat(matrix) => {
                let ctm = matrix.concat(self.ctm);
                if ctm.is_finite() {
                    self.ctm = ctm;
                }
            }
            Operation::LineWidth(width) => self.change_line(|line| line.width = width.abs()),
            Operation::LineCap(cap) => self.change_line(|line| {
                line.start_cap = *cap;
                line.dash_cap = *cap;
                line.end_cap = *cap;
            }),
            Operation::LineJoin(join) => self.change_line(|line| line.join = *join),
            Operation::MiterLimit(limit) => {
                self.change_line(|line| line.miter_limit = limit.max(1.0));
            }
            Operation::Dash { lengths, phase } => self.set_dash(lengths, *phase),
            Operation::RenderingIntent(name) => {
                self.intent = RenderingIntent::from_pdf_name(&name.to_text());
            }
            Operation::Flatness(flatness) => self.flatness = *flatness,
            Operation::ExtGState(name) => {
                let found = lookup(env.loader.file(), env.resources, "ExtGState", name);
                let resolved = found.map(|object| env.loader.file().resolve(&object));
                match resolved.as_ref().and_then(Object::as_dict) {
                    Some(dict) => self.apply_dict(dict, env),
                    None => env.loader.diagnostics().warn(format!(
                        "there is no graphics state parameter dictionary {name}"
                    )),
                }
            }
            _ => self.apply_text(operation, env),
        }
    }

    fn apply_text(&mut self, operation: &Operation, env: &Env<'_>) {
        let text = &mut self.text;
        match operation {
            Operation::BeginText => {
                text.matrix = Matrix::IDENTITY;
                text.line_matrix = Matrix::IDENTITY;
            }
            Operation::CharSpacing(value) => text.char_spacing = *value,
            Operation::WordSpacing(value) => text.word_spacing = *value,
            Operation::HorizontalScale(percent) => text.horizontal_scale = percent / 100.0,
            Operation::Leading(value) => text.leading = *value,
            Operation::Font { name, size } => {
                let found = lookup(env.loader.file(), env.resources, "Font", name);
                if found.is_none() {
                    let message = format!("there is no font {name}; Helvetica replaces it");
                    env.loader.diagnostics().warn(message);
                }
                text.set_font(&found.unwrap_or_else(fallback_font), *size, env.loader);
            }
            Operation::TextMode(mode) => text.mode = *mode,
            Operation::Rise(value) => text.rise = *value,
            Operation::MoveText(by) => text.move_line(*by),
            Operation::MoveTextSetLeading(by) => {
                text.leading = -by.y;
                text.move_line(*by);
            }
            Operation::TextMatrix(matrix) => {
                if matrix.is_finite() {
                    text.matrix = *matrix;
                    text.line_matrix = *matrix;
                }
            }
            Operation::NextLine => text.next_line(),
            _ if operation.shows_text() => text.show(operation, |_, _| {}),
            _ => {}
        }
    }

    fn apply_color(&mut self, target: PaintTarget, operation: &Operation, env: &Env<'_>) {
        let color = self.color_mut(target);
        match operation {
            Operation::Gray(_, level) => {
                *color = CurrentColor::new(ColorSpace::device_gray(), [*level]);
            }
            Operation::Rgb(_, components) => {
                *color = CurrentColor::new(ColorSpace::device_rgb(), *components);
            }
            Operation::Cmyk(_, components) => {
                *color = CurrentColor::new(ColorSpace::device_cmyk(), *components);
            }
            Operation::ColorSpace(_, name) => {
                let object = Object::Name(name.clone());
                *color = match env.loader.paint_space(&object, env.resources) {
                    Ok(space) => CurrentColor::select(space),
                    Err(error) => {
                        env.loader.diagnostics().warn(error.to_string());
                        CurrentColor {
                            is_guess: true,
                            ..CurrentColor::default()
                        }
                    }
                };
            }
            Operation::Color {
                components,
                pattern,
                ..
            } => {
                let pattern = pattern.as_ref().and_then(|name| {
                    let object = lookup(env.loader.file(), env.resources, "Pattern", name)?;
                    Some(PatternSource {
                        name: name.clone(),
                        object,
                        base: env.base,
                    })
                });
                if pattern.is_some() {
                    if let PaintSpace::Color(space) = &color.space {
                        // Some writers forget to select the pattern space.
                        color.space = PaintSpace::Pattern(Some(space.clone()));
                    }
                } else if matches!(color.space, PaintSpace::Pattern(_)) {
                    env.loader
                        .diagnostics()
                        .warn("a pattern color names no pattern");
                }
                color.pattern = pattern;
                color.set_components(components);
            }
            _ => {}
        }
    }

    fn change_line(&mut self, change: impl FnOnce(&mut StrokeStyle)) {
        change(Arc::make_mut(&mut self.line));
    }

    fn set_dash(&mut self, lengths: &[f32], phase: f32) {
        // Lines are solid if a length is negative, or all are 0.
        let is_solid = lengths.iter().any(|length| *length < 0.0)
            || lengths.iter().all(|length| *length == 0.0);
        let dashes: Arc<[f32]> = if is_solid {
            Arc::default()
        } else if lengths.len() % 2 == 1 {
            // Dashes and gaps trade places each time an odd pattern repeats.
            [lengths, lengths].concat().into()
        } else {
            lengths.into()
        };
        self.change_line(|line| {
            line.dashes = dashes;
            line.dash_phase = phase;
        });
    }

    /// Applies a graphics state parameter dictionary (ISO 32000-2, table 57).
    pub(super) fn apply_dict(&mut self, dict: &Dict, env: &Env<'_>) {
        let file = env.loader.file();
        let value = |key: &str| match file.get(dict, key) {
            Object::Null => None,
            value => Some(value),
        };
        let number = |key: &str| value(key).as_ref().and_then(real);
        let flag = |key: &str| value(key).as_ref().and_then(Object::as_bool);

        let simple: [(&str, &[u8]); 6] = [
            ("LW", b"w"),
            ("LC", b"J"),
            ("LJ", b"j"),
            ("ML", b"M"),
            ("FL", b"i"),
            ("RI", b"ri"),
        ];
        for (key, operator) in simple {
            // These entries mean the same as an operator.
            if let Some(operation) = value(key).and_then(|value| read_operation(operator, &[value]))
            {
                self.apply(&operation, env);
            }
        }
        if let Some(Object::Array(dash)) = value("D") {
            let lengths = dash.first().map(|lengths| file.resolve(lengths));
            if let Some(lengths) = lengths.as_ref().and_then(Object::as_array) {
                let phase = dash.get(1).and_then(|phase| real(&file.resolve(phase)));
                self.set_dash(&numbers(file, lengths), phase.unwrap_or(0.0));
            }
        }
        if let Some(smoothness) = number("SM") {
            self.smoothness = smoothness;
        }
        if let Some(adjust) = flag("SA") {
            self.change_line(|line| line.adjust = adjust);
        }

        // `OP` alone is for both.
        if let Some(overprint) = flag("OP") {
            self.overprint_stroke = overprint;
            self.overprint_fill = overprint;
        }
        if let Some(overprint) = flag("op") {
            self.overprint_fill = overprint;
        }
        if let Some(mode) = number("OPM") {
            self.overprint_preserves_zero = mode == 1.0;
        }
        if let Some(name) = value("UseBlackPtComp").as_ref().and_then(Object::as_name) {
            self.black_point = match name.as_bytes() {
                b"ON" => BlackPoint::On,
                b"OFF" => BlackPoint::Off,
                _ => BlackPoint::default(),
            };
        }
        self.apply_device_settings(dict, env);

        if let Some(Object::Array(font)) = value("Font")
            && let [font, size] = &font[..]
        {
            let size = real(&file.resolve(size)).unwrap_or(self.text.size);
            self.text.set_font(font, size, env.loader);
        }
        if let Some(knockout) = flag("TK") {
            self.text.knockout = knockout;
        }
        if let Some(alpha) = number("CA") {
            self.stroke_alpha = alpha.clamp(0.0, 1.0);
        }
        if let Some(alpha) = number("ca") {
            self.fill_alpha = alpha.clamp(0.0, 1.0);
        }
        if let Some(is_shape) = flag("AIS") {
            self.alpha_is_shape = is_shape;
            if let Some(mask) = &mut self.soft_mask {
                Arc::make_mut(mask).alpha_is_shape = is_shape;
            }
        }
        if let Some(mode) = value("BM") {
            self.blend_mode = read_blend_mode(&mode, env.loader);
        }
        match value("SMask") {
            Some(Object::Name(_)) => self.soft_mask = None,
            Some(Object::Dict(mask)) => {
                self.soft_mask = self.read_soft_mask(&mask, env).map(Arc::new);
            }
            _ => {}
        }
    }

    fn apply_device_settings(&mut self, dict: &Dict, env: &Env<'_>) {
        let file = env.loader.file();
        // The names ending in 2 may also say `Default`, and come first.
        let either = |new: &str, old: &str| {
            let new = file.get(dict, new);
            if new.is_null() {
                file.get(dict, old)
            } else {
                new
            }
        };
        let found = DeviceSettings {
            black_generation: either("BG2", "BG"),
            undercolor_removal: either("UCR2", "UCR"),
            transfer: either("TR2", "TR"),
            halftone: file.get(dict, "HT"),
            halftone_origin: match file.get(dict, "HTO") {
                Object::Array(origin) => match numbers(file, &origin)[..] {
                    [x, y, ..] => Some(Point::new(x, y)),
                    _ => None,
                },
                _ => None,
            },
        };
        let raw_tr = dict
            .get("TR2")
            .filter(|obj| !file.resolve(obj).is_null())
            .or_else(|| dict.get("TR").filter(|obj| !file.resolve(obj).is_null()));
        if let Some(tr_obj) = raw_tr {
            self.transfer_fn = read_transfer_function(tr_obj, env.loader);
        }

        if found == DeviceSettings::default() {
            return;
        }
        let device = Arc::make_mut(&mut self.device);
        for (setting, value) in [
            (&mut device.black_generation, found.black_generation),
            (&mut device.undercolor_removal, found.undercolor_removal),
            (&mut device.transfer, found.transfer),
            (&mut device.halftone, found.halftone),
        ] {
            if !value.is_null() {
                *setting = value;
            }
        }
        device.halftone_origin = found.halftone_origin.or(device.halftone_origin);
    }

    fn read_soft_mask(&self, dict: &Dict, env: &Env<'_>) -> Option<SoftMask> {
        let file = env.loader.file();
        let Object::Stream(group) = file.get(dict, "G") else {
            env.loader.diagnostics().warn("a soft mask has no group");
            return None;
        };
        let kind = match read::name(file, dict, "S") {
            Some(name) if name == "Alpha" => SoftMaskKind::Alpha,
            _ => SoftMaskKind::Luminosity,
        };
        let transfer = match file.get(dict, "TR") {
            Object::Null | Object::Name(_) => None,
            _ => dict.get("TR").and_then(|function| {
                let loaded = env.loader.function(function);
                loaded
                    .inspect_err(|error| {
                        let message = format!("transfer function of a soft mask: {error}");
                        env.loader.diagnostics().warn(message);
                    })
                    .ok()
            }),
        };
        Some(SoftMask {
            kind,
            group,
            backdrop: read::number_array(file, dict, "BC").map(Into::into),
            transfer,
            alpha_is_shape: self.alpha_is_shape,
            ctm: self.ctm,
            resources: Arc::clone(env.resources),
        })
    }
}

/// Parses an `ExtGState` `/TR2` or `/TR` entry into a [`TransferFunction`], or `None` for
/// `/Identity` / `/Default`.
fn read_transfer_function(raw_obj: &Object, loader: &Loader) -> Option<TransferFunction> {
    let file = loader.file();
    let load_one = |item: &Object| -> Option<Arc<Function>> {
        let resolved = file.resolve(item);
        match &resolved {
            Object::Null => None,
            Object::Name(name) if name == "Identity" || name == "Default" => None,
            _ => loader
                .function(item)
                .inspect_err(|err| {
                    loader
                        .diagnostics()
                        .warn(format!("transfer function: {err}"));
                })
                .ok(),
        }
    };
    match file.resolve(raw_obj) {
        Object::Null => None,
        Object::Name(name) if name == "Identity" || name == "Default" => None,
        Object::Array(items) if items.len() == 4 => {
            let f0 = load_one(&items[0]);
            let f1 = load_one(&items[1]);
            let f2 = load_one(&items[2]);
            let f3 = load_one(&items[3]);
            if f0.is_none() && f1.is_none() && f2.is_none() && f3.is_none() {
                None
            } else {
                Some(TransferFunction::Four([f0, f1, f2, f3]))
            }
        }
        _ => load_one(raw_obj).map(TransferFunction::Single),
    }
}

/// Reads a blend mode, or the first known one of an array.
fn read_blend_mode(object: &Object, loader: &Loader) -> BlendMode {
    let mode = |object: &Object| {
        let object = loader.file().resolve(object);
        BlendMode::from_name(&object.as_name()?.to_text())
    };
    let found = match object {
        Object::Array(modes) => modes.iter().find_map(mode),
        other => mode(other),
    };
    found.unwrap_or_else(|| {
        loader.diagnostics().warn("unknown blend mode");
        BlendMode::Normal
    })
}

/// The font for text whose own font is not in the resources. All such text shares one object,
/// so the font is loaded once.
fn fallback_font() -> Object {
    static HELVETICA: LazyLock<Object> = LazyLock::new(|| {
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Font"));
        dict.set("Subtype", Object::name("Type1"));
        dict.set("BaseFont", Object::name("Helvetica"));
        dict.set("Encoding", Object::name("WinAnsiEncoding"));
        dict.into()
    });
    HELVETICA.clone()
}

impl TextState {
    /// Returns the matrix from em to user space for a glyph at the current position.
    #[must_use]
    pub fn glyph_matrix(&self) -> Matrix {
        Matrix::new(
            self.size * self.horizontal_scale,
            0.0,
            0.0,
            self.size,
            0.0,
            self.rise,
        )
        .concat(self.matrix)
    }

    pub(super) fn set_font(&mut self, font: &Object, size: f32, loader: &Loader) {
        self.size = size;
        self.font_object = font.clone();
        self.font = loader
            .font(font)
            .inspect_err(|error| loader.diagnostics().warn(format!("font: {error}")))
            .ok();
    }

    fn move_line(&mut self, by: Point) {
        let moved = Matrix::translate(by.x, by.y).concat(self.line_matrix);
        if moved.is_finite() {
            self.line_matrix = moved;
            self.matrix = moved;
        }
    }

    pub(super) fn next_line(&mut self) {
        self.move_line(Point::new(0.0, -self.leading));
    }

    fn advance(&mut self, distance: f32, mode: WritingMode) {
        let step = match mode {
            WritingMode::Horizontal => Matrix::translate(distance * self.horizontal_scale, 0.0),
            WritingMode::Vertical => Matrix::translate(0.0, distance),
        };
        let moved = step.concat(self.matrix);
        if moved.is_finite() {
            self.matrix = moved;
        }
    }

    /// Shows the text of an operator that shows text: calls `visit` with each glyph and the
    /// matrix from em to user space, and moves on.
    pub(crate) fn show(&mut self, operation: &Operation, mut visit: impl FnMut(&CharCode, Matrix)) {
        match operation {
            Operation::ShowText(text) => self.show_string(text.as_bytes(), &mut visit),
            Operation::ShowAdjusted(items) => {
                let mode = self
                    .font
                    .as_ref()
                    .map_or(WritingMode::Horizontal, |font| font.writing_mode());
                for item in items.iter() {
                    match item {
                        TextItem::Text(text) => self.show_string(text.as_bytes(), &mut visit),
                        TextItem::Adjust(by) => self.advance(-by / 1000.0 * self.size, mode),
                    }
                }
            }
            Operation::NextLineShow(text) => {
                self.next_line();
                self.show_string(text.as_bytes(), &mut visit);
            }
            Operation::NextLineShowSpaced {
                word_spacing,
                char_spacing,
                text,
            } => {
                self.word_spacing = *word_spacing;
                self.char_spacing = *char_spacing;
                self.next_line();
                self.show_string(text.as_bytes(), &mut visit);
            }
            _ => {}
        }
    }

    fn show_string(&mut self, bytes: &[u8], visit: &mut impl FnMut(&CharCode, Matrix)) {
        let Some(font) = self.font.clone() else {
            return;
        };
        let mode = font.writing_mode();
        for code in font.decode(bytes) {
            let mut matrix = Matrix::scale(code.scale_x, 1.0).concat(self.glyph_matrix());
            let mut advance = code.width;
            if let (WritingMode::Vertical, Some(vertical)) = (mode, &code.vertical) {
                let origin = vertical.origin;
                matrix = Matrix::scale(code.scale_x, 1.0)
                    .concat(Matrix::translate(-origin.x, -origin.y))
                    .concat(self.glyph_matrix());
                advance = vertical.advance;
            }
            if matrix.is_finite() {
                visit(&code, matrix);
            }
            let mut distance = advance * self.size + self.char_spacing;
            if code.is_space {
                distance += self.word_spacing;
            }
            self.advance(distance, mode);
        }
    }
}

/// The current state and the ones saved by `q`.
#[derive(Debug, Clone, Default)]
pub(super) struct StateStack {
    pub(super) current: GraphicsState,
    saved: Vec<GraphicsState>,
    /// Saves past the limit, which change nothing.
    ignored: usize,
}

/// Saved states kept. Real content needs fewer than 30.
const MAX_SAVED: usize = 1024;

impl StateStack {
    pub(super) const fn new(current: GraphicsState) -> Self {
        Self {
            current,
            saved: Vec::new(),
            ignored: 0,
        }
    }

    /// `q`
    pub(super) fn save(&mut self) {
        if self.saved.len() < MAX_SAVED {
            self.saved.push(self.current.clone());
        } else {
            self.ignored += 1;
        }
    }

    /// `Q`: returns whether there was anything to restore.
    pub(super) fn restore(&mut self) -> bool {
        if self.ignored > 0 {
            self.ignored -= 1;
            return true;
        }
        let Some(mut state) = self.saved.pop() else {
            return false;
        };
        // The text position is not part of the graphics state.
        state.text.matrix = self.current.text.matrix;
        state.text.line_matrix = self.current.text.line_matrix;
        self.current = state;
        true
    }
}
