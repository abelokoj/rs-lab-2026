//! Runs content streams and records what they draw.

use std::collections::{HashMap, HashSet};
use std::mem;
use std::sync::Arc;

use rupdf_color::{ColorSpace, DefaultColorSpaces};
use rupdf_core::{CancelToken, Matrix, Path, Point, Rect};
use rupdf_display::{BlendMode, Event, FillRule, Group};

use super::layers::ActiveLayers;
use super::marked::Tags;
use super::operation::{Operation, OperationParser, PathPainting};
use super::paint::{GlyphColors, RecordedCell, RecordedMask, Shape};
use super::read::{self, lookup};
use super::state::{ColorAccess, Env, GraphicsState, SoftMask, StateStack};
use super::text::{Run, TextClip, TextGroup};
use super::type3::Programs;
use crate::resource::Loader;
use crate::syntax::{Dict, File, Name, Object, Stream};

/// Forms, patterns, masks, and glyphs inside one another. Real pages need fewer than 10.
pub(super) const MAX_NESTING: usize = 32;

/// Operations carried out for one page, including those of repeated forms.
pub(super) const MAX_STEPS: usize = 20_000_000;

/// Events recorded for one page.
const MAX_EVENTS: usize = 8_000_000;

/// Operations of forms kept for the next time the form is drawn.
const MAX_KEPT_OPERATIONS: usize = 500_000;

/// How often a cancelled token is noticed, in operations.
const CANCEL_INTERVAL: usize = 64;

/// Why drawing ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    Cancelled,
    LimitExceeded,
}

/// Identifies the data of a stream while the file it belongs to is open.
pub(super) type StreamKey = (usize, usize);

pub(super) fn stream_key(stream: &Stream) -> StreamKey {
    let data = stream.data.stored();
    (data.as_ptr() as usize, data.len())
}

/// The state of one content stream while it is drawn.
#[derive(Default)]
pub(super) struct Frame {
    pub(super) states: StateStack,
    pub(super) resources: Arc<Dict>,
    /// Maps the initial space of the stream to page space.
    pub(super) base: Matrix,
    pub(super) colors: ColorAccess,
    /// The current path, in the user space given by `path_ctm`.
    path: Path,
    path_ctm: Matrix,
    /// Set by `W`; the next painting operator clips to its path.
    clip_rule: Option<FillRule>,
    /// Glyphs shown but not yet recorded.
    pub(super) run: Option<Run>,
    pub(super) text_clips: Vec<TextClip>,
    pub(super) text_group: Option<TextGroup>,
    /// The soft mask in force as the innermost clip.
    pub(super) open_mask: Option<Arc<SoftMask>>,
    /// Marked content that began outside this stream.
    outer_marks: usize,
    /// Key of the stream in the parent tree of the structure.
    pub(super) struct_parents: Option<i64>,
    /// Open `BX` operators.
    compatibility: usize,
}

impl Frame {
    pub(super) fn new(state: GraphicsState, resources: Arc<Dict>) -> Self {
        Self {
            base: state.ctm,
            states: StateStack::new(state),
            resources,
            ..Self::default()
        }
    }
}

/// Draws the content of one page.
pub(super) struct Interpreter<'a> {
    pub(super) loader: &'a Loader,
    pub(super) programs: &'a Programs,
    cancel: &'a CancelToken,
    pub(super) layers: ActiveLayers,
    /// Area that is seen, in page space.
    pub(super) visible: Rect,
    pub(super) events: Vec<Event>,
    pub(super) frame: Frame,
    /// Open marked content that belongs to hidden layers.
    pub(super) hidden: usize,
    pub(super) tags: Tags,
    pub(super) glyph_colors: GlyphColors,
    defaults: DefaultColorSpaces,
    pub(super) masks: Vec<RecordedMask>,
    pub(super) cells: Vec<RecordedCell>,
    /// Whether anything needs compositing in the color space of the page group.
    pub(super) uses_transparency: bool,
    pub(super) stopped: Option<Stop>,
    /// The streams being drawn, outermost first.
    active: Vec<StreamKey>,
    contents: HashMap<StreamKey, Arc<[Operation]>>,
    /// Streams from outside the file, kept because their addresses serve as keys.
    kept_streams: Vec<Arc<Stream>>,
    kept_operations: usize,
    unknown: HashSet<Name>,
    steps: usize,
    recorded: usize,
}

impl<'a> Interpreter<'a> {
    pub(super) fn new(
        loader: &'a Loader,
        programs: &'a Programs,
        layers: ActiveLayers,
        cancel: &'a CancelToken,
        visible: Rect,
    ) -> Self {
        Self {
            loader,
            programs,
            cancel,
            layers,
            visible,
            events: Vec::new(),
            frame: Frame::default(),
            hidden: 0,
            tags: Tags::new(loader.file()),
            glyph_colors: GlyphColors::default(),
            defaults: DefaultColorSpaces::default(),
            masks: Vec::new(),
            cells: Vec::new(),
            uses_transparency: false,
            stopped: None,
            active: Vec::new(),
            contents: HashMap::new(),
            kept_streams: Vec::new(),
            kept_operations: 0,
            unknown: HashSet::new(),
            steps: 0,
            recorded: 0,
        }
    }

    pub(super) const fn file(&self) -> &'a File {
        self.loader.file()
    }

    pub(super) fn warn(&self, message: impl Into<String>) {
        self.loader.diagnostics().warn(message);
    }

    pub(super) const fn state(&self) -> &GraphicsState {
        &self.frame.states.current
    }

    pub(super) const fn state_mut(&mut self) -> &mut GraphicsState {
        &mut self.frame.states.current
    }

    pub(super) fn emit(&mut self, event: Event) {
        self.recorded += 1;
        if self.recorded > MAX_EVENTS {
            self.stop(Stop::LimitExceeded);
        }
        self.events.push(event);
    }

    /// Repeats recorded events.
    pub(super) fn emit_all(&mut self, events: &[Event]) {
        for event in events {
            if self.stopped.is_some() {
                return;
            }
            self.emit(event.clone());
        }
    }

    /// Keeps a stream that is not in the file until the page is done.
    pub(super) fn keep(&mut self, stream: Arc<Stream>) {
        self.kept_streams.push(stream);
    }

    fn stop(&mut self, reason: Stop) {
        if self.stopped.is_none() {
            if reason == Stop::LimitExceeded {
                self.warn("the page draws too much; the rest is left out");
            }
            self.stopped = Some(reason);
        }
    }

    /// Runs the content of a page, which is decoded already.
    pub(super) fn run_page(&mut self, content: &[u8], frame: Frame) {
        self.frame = frame;
        self.frame.outer_marks = self.tags.depth();
        let max_depth = self.loader.limits().max_depth;
        for operation in OperationParser::new(content, max_depth) {
            if !self.proceed() {
                break;
            }
            self.step(&operation);
        }
        self.end_frame();
        self.sync_tags();
    }

    /// Counts one operation. Returns `false` when drawing has to end.
    fn proceed(&mut self) -> bool {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            self.stop(Stop::LimitExceeded);
        }
        if self.steps.is_multiple_of(CANCEL_INTERVAL) && self.cancel.is_cancelled() {
            self.stop(Stop::Cancelled);
        }
        self.stopped.is_none()
    }

    /// Returns the operations of a form, pattern, or glyph.
    fn operations(&mut self, key: StreamKey, stream: &Stream) -> Arc<[Operation]> {
        if let Some(known) = self.contents.get(&key) {
            return Arc::clone(known);
        }
        let decoded = self.file().stream_bytes(stream);
        if let Some(error) = decoded.error {
            self.warn(format!("content of a form: {error}"));
        }
        let max_depth = self.loader.limits().max_depth;
        let operations: Arc<[Operation]> = OperationParser::new(&decoded.data, max_depth)
            .take(MAX_STEPS.saturating_sub(self.steps))
            .collect();
        if self.kept_operations + operations.len() <= MAX_KEPT_OPERATIONS {
            self.kept_operations += operations.len();
            self.contents.insert(key, Arc::clone(&operations));
        }
        operations
    }

    /// Draws a stream in a frame of its own, clipped to `bbox`.
    pub(super) fn draw_stream(&mut self, stream: &Stream, frame: Frame, bbox: Option<Rect>) {
        if self.stopped.is_some() {
            return;
        }
        let key = stream_key(stream);
        let limit = MAX_NESTING.min(self.loader.limits().max_depth);
        if self.active.contains(&key) || self.active.len() >= limit {
            self.warn("a form, pattern, mask, or glyph contains itself or is nested too deeply");
            return;
        }
        let operations = self.operations(key, stream);
        self.active.push(key);
        let outer = mem::replace(&mut self.frame, frame);
        let ignored = mem::take(&mut self.tags.ignored);
        self.frame.outer_marks = self.tags.depth();
        if let Some(bbox) = bbox {
            let transform = self.state().ctm;
            self.push_clip(rect_clip(bbox, transform));
        }
        for operation in operations.iter() {
            if !self.proceed() {
                break;
            }
            self.step(operation);
        }
        self.end_frame();
        self.tags.ignored = ignored;
        self.frame = outer;
        self.active.pop();
    }

    /// Closes everything the stream left open.
    fn end_frame(&mut self) {
        self.flush_text();
        self.end_text_group();
        self.close_mask();
        for _ in 0..self.state().clips {
            self.emit(Event::PopClip);
        }
        self.end_marks(self.frame.outer_marks);
    }

    /// Records what a stream draws instead of drawing it, as far as `visible` shows it.
    pub(super) fn record(
        &mut self,
        stream: &Stream,
        frame: Frame,
        bbox: Option<Rect>,
        visible: Rect,
    ) -> Arc<[Event]> {
        let events = mem::take(&mut self.events);
        let outer_visible = mem::replace(&mut self.visible, visible);
        let hidden = mem::take(&mut self.hidden);
        self.tags.muted += 1;
        self.draw_stream(stream, frame, bbox);
        self.tags.muted -= 1;
        self.hidden = hidden;
        self.visible = outer_visible;
        mem::replace(&mut self.events, events).into()
    }

    pub(super) fn push_clip(&mut self, clip: Event) {
        self.end_text_group();
        self.close_mask();
        self.emit(clip);
        self.state_mut().clips += 1;
    }

    pub(super) fn close_mask(&mut self) {
        if self.frame.open_mask.take().is_some() {
            self.emit(Event::PopClip);
        }
    }

    fn step(&mut self, operation: &Operation) {
        if !continues_text(operation) {
            self.flush_text();
        }
        match operation {
            Operation::Save => {
                self.end_text_group();
                self.frame.states.save();
            }
            Operation::Restore => self.restore(),
            Operation::PaintPath(painting) => self.paint_path(*painting),
            Operation::Clip(rule) => self.frame.clip_rule = Some(*rule),
            _ if operation.builds_path() => self.build_path(operation),
            _ if operation.shows_text() => self.show_text(operation),
            Operation::BeginText => {
                // The last text object may lack its end.
                self.end_text();
                self.apply(operation);
            }
            Operation::EndText => self.end_text(),
            Operation::Shading(name) => self.paint_shading(name),
            Operation::InlineImage(image) => self.draw_image(image),
            Operation::XObject(name) => self.draw_object(name),
            Operation::BeginMarked { tag, properties } => {
                self.begin_marked(tag, properties.as_ref());
            }
            Operation::EndMarked => {
                let depth = self.tags.depth();
                if self.tags.ignored > 0 {
                    self.tags.ignored -= 1;
                } else if depth > self.frame.outer_marks {
                    self.end_marks(depth - 1);
                }
            }
            Operation::GlyphShape { .. } => self.frame.colors = ColorAccess::Locked,
            Operation::GlyphWidth(_) | Operation::MarkPoint { .. } => {}
            Operation::BeginCompatibility => self.frame.compatibility += 1,
            Operation::EndCompatibility => {
                self.frame.compatibility = self.frame.compatibility.saturating_sub(1);
            }
            Operation::Other { operator, .. } => {
                if self.frame.compatibility == 0 && self.unknown.insert(operator.clone()) {
                    self.warn(format!("operator {operator} is unknown or lacks operands"));
                }
            }
            _ => self.apply(operation),
        }
    }

    fn apply(&mut self, operation: &Operation) {
        let frame = &mut self.frame;
        let env = Env {
            loader: self.loader,
            resources: &frame.resources,
            colors: frame.colors,
            base: frame.base,
        };
        frame.states.current.apply(operation, &env);
    }

    fn restore(&mut self) {
        self.end_text_group();
        self.close_mask();
        let before = self.state().clips;
        if !self.frame.states.restore() {
            self.warn("Q without q");
        }
        for _ in self.state().clips..before {
            self.emit(Event::PopClip);
        }
    }

    /// Expresses the current path in the current user space, if that changed meanwhile.
    fn rebase_path(&mut self) {
        let ctm = self.state().ctm;
        let frame = &mut self.frame;
        if frame.path_ctm == ctm {
            return;
        }
        if !frame.path.is_empty()
            && let Some(inverse) = ctm.invert()
        {
            frame.path = frame.path.transformed(frame.path_ctm.concat(inverse));
        }
        frame.path_ctm = ctm;
    }

    fn build_path(&mut self, operation: &Operation) {
        self.rebase_path();
        extend_path(&mut self.frame.path, operation);
    }

    fn paint_path(&mut self, painting: PathPainting) {
        self.end_text_group();
        self.rebase_path();
        let mut path = mem::take(&mut self.frame.path);
        let clip = self.frame.clip_rule.take();
        if path.is_empty() {
            return;
        }
        if painting.closes() {
            path.close();
        }
        let path = Arc::new(path);
        let transform = self.state().ctm;
        let fill = painting.fill().map(|rule| Shape::Path {
            path: Arc::clone(&path),
            rule,
        });
        let stroke = painting.strokes().then(|| Shape::Stroke {
            path: Arc::clone(&path),
            style: Arc::clone(&self.state().line),
        });
        self.paint_shapes(fill.as_ref(), stroke.as_ref(), transform);
        if let Some(rule) = clip {
            self.push_clip(Event::ClipPath {
                path,
                rule,
                transform,
            });
        }
    }

    fn draw_object(&mut self, name: &Name) {
        self.end_text_group();
        let object = lookup(self.file(), &self.frame.resources, "XObject", name);
        let resolved = object.map(|object| self.file().resolve(&object));
        let Some(Object::Stream(stream)) = resolved else {
            self.warn(format!("there is no external object {name}"));
            return;
        };
        let depth = self.tags.depth();
        self.begin_object(&stream.dict);
        match read::name(self.file(), &stream.dict, "Subtype") {
            Some(kind) if kind == "Image" => self.draw_image(&stream),
            Some(kind) if kind == "PS" => {}
            // Some writers leave the subtype out.
            _ => self.draw_form(&stream),
        }
        self.end_marks(depth);
    }

    /// Returns the frame of a form: `state` moved into its space, and its own resources.
    pub(super) fn form_frame(&self, stream: &Stream, mut state: GraphicsState) -> Frame {
        let file = self.file();
        if let Some(matrix) = read::matrix(file, &stream.dict, "Matrix") {
            state.ctm = matrix.concat(state.ctm);
        }
        state.clips = 0;
        let resources = match file.get(&stream.dict, "Resources") {
            Object::Dict(own) => own,
            _ => Arc::clone(&self.frame.resources),
        };
        Frame {
            colors: self.frame.colors,
            struct_parents: file.get(&stream.dict, "StructParents").as_int(),
            ..Frame::new(state, resources)
        }
    }

    /// Draws a form in the current user space.
    pub(super) fn draw_form(&mut self, stream: &Stream) {
        if self.hidden > 0 {
            return;
        }
        let file = self.file();
        let mut frame = self.form_frame(stream, self.state().clone());
        let bbox = read::rect(file, &stream.dict, "BBox");
        let group = transparency_group(file, stream);
        let defaults = self.enter_resources(&frame.resources);

        let state = self.state();
        let (alpha, blend_mode) = (state.fill_alpha, state.blend_mode);
        let is_plain = alpha >= 1.0 && blend_mode == BlendMode::Normal && state.soft_mask.is_none();
        let flag = |key: &str| {
            let value = group.as_ref().map(|group| file.get(group, key));
            value.and_then(|value| value.as_bool()) == Some(true)
        };
        let (isolated, knockout) = (flag("I"), flag("K"));
        if let Some(group) = &group
            && !(is_plain && !isolated && !knockout)
        {
            let space = if isolated {
                self.group_space(group, &frame.resources)
            } else {
                None
            };
            let transform = frame.states.current.ctm;
            frame.states.current.reset_transparency();
            self.sync_tags();
            self.sync_mask();
            self.begin_group(Group {
                area: bbox.unwrap_or(Rect::INFINITE),
                transform,
                space,
                isolated,
                knockout,
                blend_mode,
                alpha,
            });
            self.draw_stream(stream, frame, bbox);
            self.emit(Event::EndGroup);
        } else {
            // Each object of the form gets the mask by itself.
            self.close_mask();
            self.draw_stream(stream, frame, bbox);
        }
        if let Some(defaults) = defaults {
            self.set_defaults(defaults);
        }
    }

    /// Returns the color space in which a group blends.
    pub(super) fn group_space(&self, group: &Dict, resources: &Dict) -> Option<ColorSpace> {
        self.loader
            .color_space(group.get("CS")?, resources)
            .inspect_err(|error| self.warn(format!("color space of a group: {error}")))
            .ok()
    }

    pub(super) fn begin_group(&mut self, group: Group) {
        self.uses_transparency = true;
        self.emit(Event::BeginGroup(Arc::new(group)));
    }

    /// Switches to the default color spaces of a form. Returns the ones to go back to, if they
    /// differ.
    fn enter_resources(&mut self, resources: &Arc<Dict>) -> Option<DefaultColorSpaces> {
        if Arc::ptr_eq(resources, &self.frame.resources) {
            return None;
        }
        let own = DefaultColorSpaces {
            // The output intent may be that of the page.
            output_intent: self.defaults.output_intent.clone(),
            ..self.loader.default_color_spaces(resources)
        };
        (own != self.defaults).then(|| self.set_defaults(own))
    }

    /// Replaces the default color spaces and returns the ones before.
    pub(super) fn set_defaults(&mut self, defaults: DefaultColorSpaces) -> DefaultColorSpaces {
        self.emit(Event::SetDefaultColorSpaces(Arc::new(defaults.clone())));
        mem::replace(&mut self.defaults, defaults)
    }
}

/// Returns the group dictionary of a form that is a transparency group.
pub(super) fn transparency_group(file: &File, form: &Stream) -> Option<Arc<Dict>> {
    match file.get(&form.dict, "Group") {
        Object::Dict(group)
            if read::name(file, &group, "S").is_some_and(|kind| kind == "Transparency") =>
        {
            Some(group)
        }
        _ => None,
    }
}

pub(super) fn rect_clip(area: Rect, transform: Matrix) -> Event {
    let mut path = Path::new();
    path.rect(area);
    Event::ClipPath {
        path: Arc::new(path),
        rule: FillRule::NonZero,
        transform,
    }
}

/// Adds what an operator that builds paths describes. Others do nothing.
pub(super) fn extend_path(path: &mut Path, operation: &Operation) {
    match operation {
        Operation::MoveTo(to) => {
            path.move_to(*to);
        }
        Operation::LineTo(to) => {
            path.line_to(*to);
        }
        Operation::CurveTo(first, second, to) => {
            path.curve_to(*first, *second, *to);
        }
        Operation::CurveFromCurrent(second, to) => {
            let current = path.current_point().unwrap_or(*second);
            path.curve_to(current, *second, *to);
        }
        Operation::CurveToFinal(first, to) => {
            path.curve_to(*first, *to, *to);
        }
        Operation::ClosePath => {
            path.close();
        }
        Operation::Rectangle {
            origin,
            width,
            height,
        } => {
            // Unlike `Path::rect`, this keeps the direction, which matters for winding.
            let (right, top) = (origin.x + width, origin.y + height);
            if right.is_finite() && top.is_finite() {
                path.move_to(*origin)
                    .line_to(Point::new(right, origin.y))
                    .line_to(Point::new(right, top))
                    .line_to(Point::new(origin.x, top))
                    .close();
            }
        }
        _ => {}
    }
}

/// Returns whether shown glyphs can wait for more after this operation.
const fn continues_text(operation: &Operation) -> bool {
    operation.shows_text()
        || matches!(
            operation,
            Operation::MoveText(_)
                | Operation::MoveTextSetLeading(_)
                | Operation::TextMatrix(_)
                | Operation::NextLine
                | Operation::Font { .. }
                | Operation::CharSpacing(_)
                | Operation::WordSpacing(_)
                | Operation::HorizontalScale(_)
                | Operation::Leading(_)
                | Operation::Rise(_)
                | Operation::MarkPoint { .. }
        )
}
