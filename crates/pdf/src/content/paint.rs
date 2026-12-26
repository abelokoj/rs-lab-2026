//! Painting shapes with colors, patterns, shadings, images, and soft masks.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind, Converter};
use rupdf_core::{Matrix, Path, Point, Rect};
use rupdf_display::{
    Backdrop, BlendMode, ColorFunction, Event, FillRule, Group, Image, ImageKind, Mask, MaskKind,
    Paint, StrokeStyle, Text, Tile,
};

use super::interpret::{Frame, Interpreter, StreamKey, rect_clip, stream_key, transparency_group};
use super::operation::PaintTarget;
use super::read::{self, lookup};
use super::state::{
    ColorAccess, CurrentColor, Env, GraphicsState, PatternSource, SoftMask, SoftMaskKind,
    TransferFunction,
};
use crate::resource::PaintSpace;
use crate::syntax::{Name, Object, Stream};

/// Recorded masks and pattern cells kept for one page.
const MAX_KEPT: usize = 32;

/// Something that can be painted or clipped to.
pub(super) enum Shape {
    Path {
        path: Arc<Path>,
        rule: FillRule,
    },
    Stroke {
        path: Arc<Path>,
        style: Arc<StrokeStyle>,
    },
    Text(Arc<Text>),
    StrokeText {
        text: Arc<Text>,
        style: Arc<StrokeStyle>,
    },
    Stencil(Image),
}

impl Shape {
    fn paint(&self, transform: Matrix, paint: Paint) -> Event {
        match self {
            Self::Path { path, rule } => Event::FillPath {
                path: Arc::clone(path),
                rule: *rule,
                transform,
                paint,
            },
            Self::Stroke { path, style } => Event::StrokePath {
                path: Arc::clone(path),
                style: Arc::clone(style),
                transform,
                paint,
            },
            Self::Text(text) => Event::FillText {
                text: Arc::clone(text),
                transform,
                paint,
            },
            Self::StrokeText { text, style } => Event::StrokeText {
                text: Arc::clone(text),
                style: Arc::clone(style),
                transform,
                paint,
            },
            Self::Stencil(image) => Event::FillStencil {
                image: image.clone(),
                transform,
                paint,
            },
        }
    }

    pub(super) fn clip(&self, transform: Matrix) -> Event {
        match self {
            Self::Path { path, rule } => Event::ClipPath {
                path: Arc::clone(path),
                rule: *rule,
                transform,
            },
            Self::Stroke { path, style } => Event::ClipStrokePath {
                path: Arc::clone(path),
                style: Arc::clone(style),
                transform,
            },
            Self::Text(text) => Event::ClipText {
                text: Arc::clone(text),
                transform,
            },
            Self::StrokeText { text, style } => Event::ClipStrokeText {
                text: Arc::clone(text),
                style: Arc::clone(style),
                transform,
            },
            Self::Stencil(image) => Event::ClipStencil {
                image: image.clone(),
                transform,
            },
        }
    }
}

/// Which colors a glyph description has used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct GlyphColors {
    /// The color of the text.
    pub(super) inherited: bool,
    /// Colors that the description sets itself.
    pub(super) own: bool,
}

/// A soft mask with its drawing.
pub(super) struct RecordedMask {
    source: Arc<SoftMask>,
    visible: Rect,
    mask: Arc<Mask>,
    events: Arc<[Event]>,
}

/// A pattern cell that was drawn before.
pub(super) struct RecordedCell {
    key: StreamKey,
    matrix: Matrix,
    /// The color of an uncolored pattern.
    color: Option<CurrentColor>,
    events: Arc<[Event]>,
    id: u64,
}

/// How a finished object goes onto the page.
#[derive(Clone, Copy)]
struct Blending {
    mode: BlendMode,
    alpha: f32,
}

impl SoftMask {
    /// Returns whether two masks draw the same.
    fn is_same(&self, other: &Self) -> bool {
        let same_transfer = match (&self.transfer, &other.transfer) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        same_transfer
            && self.kind == other.kind
            && self.alpha_is_shape == other.alpha_is_shape
            && stream_key(&self.group) == stream_key(&other.group)
            && self.backdrop == other.backdrop
            && self.ctm == other.ctm
    }
}

impl Interpreter<'_> {
    /// Paints a path or text: filled, stroked, or both.
    pub(super) fn paint_shapes(
        &mut self,
        fill: Option<&Shape>,
        stroke: Option<&Shape>,
        transform: Matrix,
    ) {
        if self.hidden > 0 || (fill.is_none() && stroke.is_none()) {
            return;
        }
        self.sync_tags();
        self.sync_mask();
        let state = self.state();
        let mode = state.blend_mode;
        let (fill_alpha, stroke_alpha) = (state.fill_alpha, state.stroke_alpha);
        let overprints = state.overprint_fill || state.overprint_stroke;
        let (Some(fill), Some(stroke)) = (fill, stroke) else {
            let blending = |alpha| Blending { mode, alpha };
            if let Some(shape) = fill {
                self.paint_shape(shape, PaintTarget::Fill, transform, blending(fill_alpha));
            } else if let Some(shape) = stroke {
                self.paint_shape(
                    shape,
                    PaintTarget::Stroke,
                    transform,
                    blending(stroke_alpha),
                );
            }
            return;
        };

        // Filling and stroking at once is one object: where both overlap, only the stroke shows.
        let is_plain = mode == BlendMode::Normal
            && fill_alpha >= 1.0
            && stroke_alpha >= 1.0
            && state.soft_mask.is_none();
        let blends_as_one = overprints && fill_alpha == stroke_alpha;
        if !is_plain {
            let area = stroke
                .clip(transform)
                .bounds()
                .enclose(fill.clip(transform).bounds());
            self.begin_group(Group {
                area: self.group_area(area),
                transform: Matrix::IDENTITY,
                space: None,
                isolated: !overprints,
                knockout: !blends_as_one,
                blend_mode: mode,
                alpha: if blends_as_one { fill_alpha } else { 1.0 },
            });
        }
        let blending = |alpha| Blending {
            mode: BlendMode::Normal,
            alpha: if blends_as_one { 1.0 } else { alpha },
        };
        self.paint_shape(fill, PaintTarget::Fill, transform, blending(fill_alpha));
        self.paint_shape(
            stroke,
            PaintTarget::Stroke,
            transform,
            blending(stroke_alpha),
        );
        if !is_plain {
            self.emit(Event::EndGroup);
        }
    }

    /// Returns the area for a group that holds an object. Thin lines still touch whole pixels.
    pub(super) fn group_area(&self, object: Rect) -> Rect {
        if object.is_valid() {
            object.inset(-1.0, -1.0).intersect(self.visible)
        } else {
            Rect::default()
        }
    }

    /// Draws one object, in a group if it does not simply cover what is below.
    fn blend(&mut self, area: Rect, blending: Blending, draw: impl FnOnce(&mut Self)) {
        if blending.mode == BlendMode::Normal && blending.alpha >= 1.0 {
            draw(self);
            return;
        }
        // Overprinting needs to know the inks below.
        let isolated = !self.state().overprint_fill && !self.state().overprint_stroke;
        self.begin_group(Group {
            area: self.group_area(area),
            transform: Matrix::IDENTITY,
            space: None,
            isolated,
            knockout: false,
            blend_mode: blending.mode,
            alpha: blending.alpha,
        });
        draw(self);
        self.emit(Event::EndGroup);
    }

    fn paint_shape(
        &mut self,
        shape: &Shape,
        target: PaintTarget,
        transform: Matrix,
        blending: Blending,
    ) {
        let color = self.state().color(target).clone();
        let params = self.state().color_params(target);
        if color.is_inherited {
            self.glyph_colors.inherited = true;
        } else {
            self.glyph_colors.own = true;
        }
        let mode_only = Blending {
            alpha: 1.0,
            ..blending
        };
        let clip = shape.clip(transform);
        if let Some(pattern) = &color.pattern {
            let area = clip.bounds();
            self.blend(area, mode_only, |this| {
                this.emit(clip);
                this.fill_pattern(pattern, &color, target, area, blending.alpha);
                this.emit(Event::PopClip);
            });
        } else if let PaintSpace::Color(space) = &color.space {
            if blending.alpha < 1.0 {
                self.uses_transparency = true;
            }
            let (paint_space, paint_components) = match &self.state().transfer_fn {
                Some(tf) => apply_transfer_to_color(space, &color.components, params, tf),
                None => (space.clone(), Arc::clone(&color.components)),
            };
            let paint = Paint {
                space: paint_space,
                components: paint_components,
                alpha: blending.alpha,
                params,
            };
            let area = if blending.mode == BlendMode::Normal {
                Rect::INVALID
            } else {
                clip.bounds()
            };
            self.blend(area, mode_only, |this| {
                this.emit(shape.paint(transform, paint));
            });
        }
        // A pattern space without a pattern paints nothing.
    }

    /// Fills the current clip, which lies in `area`, with a pattern.
    fn fill_pattern(
        &mut self,
        pattern: &PatternSource,
        color: &CurrentColor,
        target: PaintTarget,
        area: Rect,
        mut alpha: f32,
    ) {
        let file = self.file();
        let resolved = file.resolve(&pattern.object);
        let Some(dict) = resolved.as_dict() else {
            self.warn(format!("pattern {} is not a dictionary", pattern.name));
            return;
        };
        let matrix = read::matrix(file, dict, "Matrix")
            .unwrap_or_default()
            .concat(pattern.base);
        if let Object::Stream(cell) = &resolved {
            let blending = Blending {
                mode: BlendMode::Normal,
                alpha,
            };
            self.blend(area, blending, |this| {
                this.fill_tiles(cell, pattern, color, matrix, area);
            });
            return;
        }
        let mut params = self.state().color_params(target);
        let mut mode = BlendMode::Normal;
        if let Object::Dict(settings) = file.get(dict, "ExtGState") {
            let mut state = self.state().clone();
            state.fill_alpha = alpha;
            state.stroke_alpha = alpha;
            state.blend_mode = BlendMode::Normal;
            state.apply_dict(
                &settings,
                &Env {
                    loader: self.loader,
                    resources: &self.frame.resources,
                    colors: ColorAccess::Free,
                    base: pattern.base,
                },
            );
            params = state.color_params(target);
            alpha = state.alpha(target);
            mode = state.blend_mode;
        }
        let shading = dict.get("Shading").cloned().unwrap_or_default();
        match self.loader.shading(&shading, &self.frame.resources) {
            Ok(shading) => {
                if alpha < 1.0 {
                    self.uses_transparency = true;
                }
                let blending = Blending { mode, alpha: 1.0 };
                self.blend(area, blending, |this| {
                    this.emit(Event::FillShading {
                        shading,
                        transform: matrix,
                        alpha,
                        params,
                    });
                });
            }
            Err(error) => self.warn(format!("shading pattern {}: {error}", pattern.name)),
        }
    }

    fn fill_tiles(
        &mut self,
        stream: &Arc<Stream>,
        pattern: &PatternSource,
        color: &CurrentColor,
        matrix: Matrix,
        area: Rect,
    ) {
        let file = self.file();
        let dict = &stream.dict;
        let cell = read::rect(file, dict, "BBox").unwrap_or_default();
        let (Some(inverse), false) = (matrix.invert(), cell.is_empty()) else {
            self.warn(format!("tiling pattern {} has no area", pattern.name));
            return;
        };
        let step = |key: &str, size: f32| {
            let step = read::number(file, dict, key).map_or(0.0, f32::abs);
            // A step that is too small would mean endless cells.
            if step > size * 1e-4 { step } else { size }
        };
        let x_step = step("XStep", cell.width());
        let y_step = step("YStep", cell.height());
        let seen = area.intersect(self.visible);
        if seen.is_empty() {
            return;
        }
        let wanted = inverse.transform_rect(seen);
        let columns = repeats(cell.x0, cell.x1, wanted.x0, wanted.x1, x_step);
        let rows = repeats(cell.y0, cell.y1, wanted.y0, wanted.y1, y_step);
        let (Some(columns), Some(rows)) = (columns, rows) else {
            return;
        };

        let is_colored = !matches!(file.get(dict, "PaintType"), Object::Int(2));
        if is_colored {
            self.glyph_colors.own = true;
        }
        let (events, id) = self.record_cell(stream, pattern, color, matrix, cell, is_colored);
        if columns.0 == columns.1 && rows.0 == rows.1 {
            // Without repeats, the cell is ordinary content.
            let by = matrix.transform_vector(Point::new(columns.0 * x_step, rows.0 * y_step));
            let shift = Matrix::translate(by.x, by.y);
            self.emit(rect_clip(cell, matrix.concat(shift)));
            if by.x == 0.0 && by.y == 0.0 {
                self.emit_all(&events);
            } else {
                let moved: Vec<Event> = events
                    .iter()
                    .map(|event| event.transformed(shift))
                    .collect();
                self.emit_all(&moved);
            }
            self.emit(Event::PopClip);
            return;
        }
        self.emit(Event::BeginTile(Arc::new(Tile {
            area: wanted,
            cell,
            x_step,
            y_step,
            transform: matrix,
            id,
        })));
        self.emit_all(&events);
        self.emit(Event::EndTile);
    }

    fn record_cell(
        &mut self,
        stream: &Arc<Stream>,
        pattern: &PatternSource,
        color: &CurrentColor,
        matrix: Matrix,
        cell: Rect,
        is_colored: bool,
    ) -> (Arc<[Event]>, u64) {
        let color = (!is_colored).then(|| match color.color_space() {
            Some(space) => CurrentColor::new(space.clone(), Arc::clone(&color.components)),
            None => CurrentColor::default(),
        });
        let key = stream_key(stream);
        let known = self
            .cells
            .iter()
            .find(|known| known.key == key && known.matrix == matrix && known.color == color);
        if let Some(known) = known {
            return (Arc::clone(&known.events), known.id);
        }

        let mut state = GraphicsState::new(matrix);
        if let Some(color) = &color {
            state.fill = color.clone();
            state.stroke = color.clone();
        }
        let own_resources = self.file().get(&stream.dict, "Resources");
        let resources = match &own_resources {
            Object::Dict(own) => Arc::clone(own),
            _ => Arc::clone(&self.frame.resources),
        };
        let mut frame = Frame::new(state, resources);
        if !is_colored {
            frame.colors = ColorAccess::Locked;
        }
        let events = self.record(stream, frame, None, matrix.transform_rect(cell));
        let id = if own_resources.is_null() {
            // The same cell looks different on a page with other resources.
            0
        } else {
            self.cell_id(stream, pattern, color.as_ref())
        };
        if self.cells.len() == MAX_KEPT {
            self.cells.remove(0);
        }
        self.cells.push(RecordedCell {
            key,
            matrix,
            color,
            events: Arc::clone(&events),
            id,
        });
        (events, id)
    }

    /// Returns a number that stands for the look of a pattern cell, or 0 if the file was changed.
    fn cell_id(
        &self,
        stream: &Stream,
        pattern: &PatternSource,
        color: Option<&CurrentColor>,
    ) -> u64 {
        let file = self.file();
        let Some(reference) = pattern.object.as_reference().filter(|_| !file.is_changed()) else {
            return 0;
        };
        let mut hasher = DefaultHasher::new();
        // Tells files apart that are open at the same time.
        (Arc::as_ptr(file.source()).cast::<u8>() as usize).hash(&mut hasher);
        reference.number.hash(&mut hasher);
        stream.data.stored().hash(&mut hasher);
        if let Some(color) = color {
            color.color_space().hash(&mut hasher);
            for component in color.components.iter() {
                component.to_bits().hash(&mut hasher);
            }
        }
        hasher.finish().max(1)
    }

    /// `sh`: fills the current clip.
    pub(super) fn paint_shading(&mut self, name: &Name) {
        self.end_text_group();
        if self.hidden > 0 || self.frame.colors == ColorAccess::Locked {
            return;
        }
        let file = self.file();
        let Some(object) = lookup(file, &self.frame.resources, "Shading", name) else {
            self.warn(format!("there is no shading {name}"));
            return;
        };
        let mut shading = match self.loader.shading(&object, &self.frame.resources) {
            Ok(shading) => shading,
            Err(error) => {
                self.warn(format!("shading {name}: {error}"));
                return;
            }
        };
        if shading.background.is_some() {
            // The background is only for shading patterns.
            Arc::make_mut(&mut shading).background = None;
        }
        self.sync_tags();
        self.sync_mask();
        self.glyph_colors.own = true;
        let state = self.state();
        let fill_alpha = state.fill_alpha;
        let event = Event::FillShading {
            shading,
            transform: state.ctm,
            alpha: fill_alpha,
            params: state.color_params(PaintTarget::Fill),
        };
        let blending = Blending {
            mode: state.blend_mode,
            alpha: 1.0,
        };
        if fill_alpha < 1.0 {
            self.uses_transparency = true;
        }
        self.blend(event.bounds(), blending, |this| this.emit(event));
    }

    /// Draws an image on the unit square.
    pub(super) fn draw_image(&mut self, stream: &Arc<Stream>) {
        self.end_text_group();
        if self.hidden > 0 {
            return;
        }
        let image = match self.loader.image(stream, &self.frame.resources) {
            Ok(image) => image,
            Err(error) => {
                self.warn(format!("image: {error}"));
                return;
            }
        };
        let transform = self.state().ctm;
        if matches!(image.kind(), ImageKind::Stencil) {
            self.paint_shapes(Some(&Shape::Stencil(image)), None, transform);
            return;
        }
        if self.frame.colors == ColorAccess::Locked {
            self.warn("an image with colors in an uncolored pattern or glyph is left out");
            return;
        }
        self.sync_tags();
        let file = self.file();
        let mask_in_data = file.get(&stream.dict, "SMaskInData").as_int();
        if file.get(&stream.dict, "SMask").as_stream().is_some()
            || mask_in_data.is_some_and(|kind| kind != 0)
        {
            // The soft mask of an image replaces the one of the graphics state.
            self.close_mask();
        } else {
            self.sync_mask();
        }
        self.glyph_colors.own = true;
        let has_mask = image.soft_mask().is_some();
        let state = self.state();
        let fill_alpha = state.fill_alpha;
        let event = Event::FillImage {
            image,
            transform,
            alpha: fill_alpha,
            params: state.color_params(PaintTarget::Fill),
        };
        let blending = Blending {
            mode: state.blend_mode,
            alpha: 1.0,
        };
        if fill_alpha < 1.0 || has_mask {
            self.uses_transparency = true;
        }
        self.blend(event.bounds(), blending, |this| this.emit(event));
    }

    /// Puts the soft mask of the graphics state in force as the innermost clip.
    ///
    /// It stays there for the objects that follow, until something changes the clips.
    pub(super) fn sync_mask(&mut self) {
        let is_open = match (&self.state().soft_mask, &self.frame.open_mask) {
            (None, None) => true,
            (Some(wanted), Some(open)) => Arc::ptr_eq(wanted, open),
            _ => false,
        };
        if is_open {
            return;
        }
        self.close_mask();
        let Some(wanted) = self.state().soft_mask.clone() else {
            return;
        };
        let (mask, events) = self.record_mask(&wanted);
        self.uses_transparency = true;
        self.emit(Event::BeginMask(mask));
        self.emit_all(&events);
        self.emit(Event::EndMask);
        self.frame.open_mask = Some(wanted);
    }

    fn record_mask(&mut self, source: &Arc<SoftMask>) -> (Arc<Mask>, Arc<[Event]>) {
        let visible = self.visible;
        let known = self
            .masks
            .iter()
            .find(|known| known.visible == visible && known.source.is_same(source));
        if let Some(known) = known {
            return (Arc::clone(&known.mask), Arc::clone(&known.events));
        }

        let file = self.file();
        let stream = &source.group;
        let mut frame = self.form_frame(stream, GraphicsState::new(source.ctm));
        frame.colors = ColorAccess::Free;
        if file.get(&stream.dict, "Resources").as_dict().is_none() {
            frame.resources = Arc::clone(&source.resources);
        }
        let transform = frame.states.current.ctm;
        let bbox = read::rect(file, &stream.dict, "BBox");
        let space = transparency_group(file, stream)
            .and_then(|group| self.group_space(&group, &frame.resources))
            .or_else(|| space_by_count(source.backdrop.as_ref()?.len()));
        let backdrop = space.map(|space| {
            let components = match &source.backdrop {
                Some(components) if components.len() == space.components() => {
                    Arc::clone(components)
                }
                _ => space.default_color().into(),
            };
            Backdrop { space, components }
        });

        // Where the group draws nothing, the mask has this value.
        let mut outside = [match (&source.kind, &backdrop) {
            (SoftMaskKind::Luminosity, Some(backdrop)) => luminosity(backdrop),
            _ => 0.0,
        }];
        if let Some(transfer) = &source.transfer {
            let input = outside;
            transfer.eval(&input, &mut outside);
        }
        let (area, area_transform) = match bbox {
            Some(bbox) if outside[0] <= 0.0 => (bbox, transform),
            // The area is a clip, so it has to include whatever shows outside the group.
            _ => (visible, Matrix::IDENTITY),
        };
        let mask = Arc::new(Mask {
            area,
            transform: area_transform,
            kind: match source.kind {
                SoftMaskKind::Alpha => MaskKind::Alpha,
                SoftMaskKind::Luminosity => MaskKind::Luminosity(backdrop),
            },
            transfer: source
                .transfer
                .clone()
                .map(|transfer| transfer as Arc<dyn ColorFunction>),
        });
        let events = self.record(stream, frame, bbox, visible);
        if self.masks.len() == MAX_KEPT {
            self.masks.remove(0);
        }
        self.masks.push(RecordedMask {
            source: Arc::clone(source),
            visible,
            mask: Arc::clone(&mask),
            events: Arc::clone(&events),
        });
        (mask, events)
    }
}

/// Returns the first and last repeat of `low..high` that touches `from..to`, or `None`.
fn repeats(low: f32, high: f32, from: f32, to: f32, step: f32) -> Option<(f32, f32)> {
    let first = ((from - high) / step).ceil();
    let last = ((to - low) / step).floor();
    // Cells that only share an edge with the area do not count.
    let first = if high + first * step <= from {
        first + 1.0
    } else {
        first
    };
    let last = if low + last * step >= to {
        last - 1.0
    } else {
        last
    };
    (first <= last).then_some((first, last))
}

fn space_by_count(components: usize) -> Option<ColorSpace> {
    match components {
        1 => Some(ColorSpace::device_gray()),
        3 => Some(ColorSpace::device_rgb()),
        4 => Some(ColorSpace::device_cmyk()),
        _ => None,
    }
}

fn luminosity(backdrop: &Backdrop) -> f32 {
    let gray = ColorSpace::device_gray();
    let mut level = [0.0];
    if let Ok(converter) = Converter::new(&backdrop.space, &gray, ColorParams::default()) {
        converter.convert(&backdrop.components, &mut level);
    }
    level[0]
}

fn apply_transfer_to_color(
    space: &ColorSpace,
    components: &Arc<[f32]>,
    params: ColorParams,
    tf: &TransferFunction,
) -> (ColorSpace, Arc<[f32]>) {
    match (space.kind(), components.as_ref()) {
        (ColorSpaceKind::Gray, &[g]) => (ColorSpace::device_gray(), Arc::from([tf.eval_gray(g)])),
        (ColorSpaceKind::Rgb, &[r, g, b]) => {
            (ColorSpace::device_rgb(), Arc::from(tf.eval_rgb([r, g, b])))
        }
        (ColorSpaceKind::Cmyk, &[c, m, y, k]) => (
            ColorSpace::device_cmyk(),
            Arc::from(tf.eval_cmyk([c, m, y, k])),
        ),
        _ => {
            let rgb = ColorSpace::device_rgb();
            let mut converted = [0.0_f32; 3];
            if let Ok(converter) = Converter::new(space, &rgb, params) {
                converter.convert(components, &mut converted);
                (rgb, Arc::from(tf.eval_rgb(converted)))
            } else {
                (space.clone(), Arc::clone(components))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::repeats;

    #[test]
    fn repeats_cover_the_area_and_no_more() {
        assert_eq!(repeats(0.0, 10.0, 0.0, 10.0, 10.0), Some((0.0, 0.0)));
        assert_eq!(repeats(0.0, 10.0, 5.0, 25.0, 10.0), Some((0.0, 2.0)));
        assert_eq!(repeats(0.0, 10.0, -5.0, 5.0, 10.0), Some((-1.0, 0.0)));
        // Cells larger than the step overlap.
        assert_eq!(repeats(0.0, 20.0, 0.0, 10.0, 10.0), Some((-1.0, 0.0)));
        // An area in the gap between two cells.
        assert_eq!(repeats(0.0, 2.0, 4.0, 6.0, 10.0), None);
    }
}
